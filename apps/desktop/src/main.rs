mod about;
mod app_assets;
mod appearance;
mod chat_view;
mod code_blocks;
mod composer_keys;
mod connections_view;
mod diagnostics;
mod files;
mod image_preview;
mod model_names;
mod model_picker;
mod panel;
mod panel_errors;
mod settings;
mod settings_view;
mod shortcut_recorder;
#[cfg(test)]
mod test_support;
mod text_preview;
mod tooltips;
mod ui_kit;

use appearance::UiMetrics;
use chat_view::{ChatEvent, ChatView, ReplyCue};
use composer_keys::ChordRole;
use connections_view::{CatalogCache, ConnectionsEvent, ConnectionsView};
use gpui_kit::component::{
    ActiveTheme, FocusableExt, Icon, Sizable,
    button::{Button, ButtonCustomVariant, ButtonVariants},
    h_flex, v_flex,
};
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, CursorStyle, Entity, FontWeight, Global, KeyBinding,
    Menu, MenuItem, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, Render, Task,
    TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds, WindowKind, WindowOptions,
    WindowingRequest, actions, application, assets, div, open_window, prelude::*, px, size,
    transparent_black,
};
use halfstep_core::{ChatError, MAX_INSTRUCTIONS_BYTES, SessionId};
use halfstep_macos::{
    MenuBar, MenuBarAction, PanelAppearance, PanelMaterial, PanelPresentation, PanelSize,
    WindowVisibility,
};
use halfstep_providers::Connections;
use panel::PanelLayout;
use panel_errors::{PanelError, PanelErrors};
use settings::{Appearance, Density, SendMode, Settings, SettingsStore};
use settings_view::{GlobalShortcut, SettingsEvent, SettingsTab, SettingsView};
use shortcut_recorder::ShortcutRecorderEvent;
use tokio::runtime::Handle;
use ui_kit::icon_button;

const PANEL_WIDTH: f32 = 520.;
const PANEL_HEIGHT: f32 = 640.;
/// The expanded native material's corner radius (`halfstep_macos` material).
const PANEL_CORNER_RADIUS: f32 = 18.;
/// When to check again that the opened panel is still key, after AppKit settles.
const KEY_RECHECK_DELAYS: [std::time::Duration; 2] = [
    std::time::Duration::from_millis(60),
    std::time::Duration::from_millis(250),
];
/// Matches GPUI's two-point drag threshold while also accounting for window movement.
const PILL_DRAG_THRESHOLD: f64 = 2.;
/// How long quitting waits for credential writes and token renewal, so a stuck
/// Keychain call cannot keep Halfstep from closing.
const SETTLE_CREDENTIALS_FOR: std::time::Duration = std::time::Duration::from_secs(10);
const STOP_ENGINE_FOR: std::time::Duration = std::time::Duration::from_secs(5);

/// Waits for started credential work, up to [`SETTLE_CREDENTIALS_FOR`]. Must run
/// on the Tokio runtime.
async fn settle_credentials(connections: &Connections) {
    let settled = tokio::time::timeout(SETTLE_CREDENTIALS_FOR, connections.settle_credentials());

    if settled.await.is_err() {
        tracing::warn!(target: "halfstep::diagnostics", "credential settling timed out during quit");
    }
}

/// What both ways of quitting do once they go ahead: stop the engine with `stop`,
/// then wait for started credential work. Returns how the engine stopped. Must run
/// on the Tokio runtime.
async fn shut_down<T>(stop: impl Future<Output = T>, connections: Connections) -> T {
    let stopped = stop.await;
    settle_credentials(&connections).await;

    stopped
}

/// Stops the engine with `stop`, up to [`STOP_ENGINE_FOR`]; a stalled engine
/// reads as closed, so quitting can still offer to close without saving.
async fn stop_engine_in_time(
    stop: impl Future<Output = Result<(), ChatError>>,
) -> Result<(), ChatError> {
    let Ok(stopped) = tokio::time::timeout(STOP_ENGINE_FOR, stop).await else {
        tracing::warn!(target: "halfstep::diagnostics", "engine stop timed out during quit");

        return Err(ChatError::Closed);
    };

    stopped
}

async fn stop_for_committed_quit(stop: impl Future<Output = Result<(), ChatError>>) {
    if stop_engine_in_time(stop).await.is_err() {
        tracing::warn!(target: "halfstep::diagnostics", "conversation saving failed during committed quit");
    }
}

#[derive(Default)]
struct PillReply {
    running: Option<SessionId>,
    /// One unseen outcome per conversation, newest last.
    unseen: Vec<(SessionId, ReplyCue)>,
}

impl PillReply {
    fn cue(&self) -> Option<ReplyCue> {
        if self.running.is_some() {
            return Some(ReplyCue::Running);
        }

        self.unseen.last().map(|(_, cue)| *cue)
    }

    fn update(&mut self, id: SessionId, cue: Option<ReplyCue>, layout: PanelLayout) -> bool {
        let before = self.cue();
        self.running = (cue == Some(ReplyCue::Running)).then_some(id);

        if layout.is_collapsed()
            && let Some(outcome @ (ReplyCue::Finished | ReplyCue::Failed)) = cue
        {
            self.unseen.retain(|(session, _)| *session != id);
            self.unseen.push((id, outcome));
        }

        layout.is_collapsed() && self.cue() != before
    }

    fn forget(&mut self, id: SessionId) -> bool {
        let before = self.cue();
        if self.running == Some(id) {
            self.running = None;
        }
        self.unseen.retain(|(session, _)| *session != id);

        self.cue() != before
    }

    fn acknowledge(&mut self, chat: &ChatView) {
        self.unseen.retain(|(id, _)| !chat.shows_conversation(*id));
    }
}

#[derive(Default)]
struct PillPointerState {
    press: Option<PillPress>,
}

struct PillPress {
    window_origin: Point<Pixels>,
    pointer_position: Point<Pixels>,
    dragged: bool,
    /// Whether this press already handed the drag to the window.
    moving: bool,
}

impl PillPointerState {
    fn begin(&mut self, window_origin: Point<Pixels>, pointer_position: Point<Pixels>) {
        self.press = Some(PillPress {
            window_origin,
            pointer_position,
            dragged: false,
            moving: false,
        });
    }

    /// Records a drag on the overlay and says, once per press, when it has moved
    /// far enough to start moving the window. The borderless overlay has no title
    /// bar for AppKit to drag, so the logo starts the move itself; a press that
    /// never moves stays a click.
    fn begin_window_move(&mut self, pointer_position: Point<Pixels>) -> bool {
        self.observe_pointer(pointer_position);
        let Some(press) = &mut self.press else {
            return false;
        };
        let start = press.dragged && !press.moving;
        press.moving |= start;

        start
    }

    fn observe_window_origin(&mut self, window_origin: Point<Pixels>) {
        if let Some(press) = &mut self.press {
            press.dragged |=
                (window_origin - press.window_origin).magnitude() > PILL_DRAG_THRESHOLD;
        }
    }

    fn observe_pointer(&mut self, pointer_position: Point<Pixels>) {
        if let Some(press) = &mut self.press {
            press.dragged |=
                (pointer_position - press.pointer_position).magnitude() > PILL_DRAG_THRESHOLD;
        }
    }

    fn finish_click(&mut self, event: &ClickEvent, window_origin: Point<Pixels>) -> bool {
        let ClickEvent::Mouse(event) = event else {
            self.press = None;

            return true;
        };
        self.observe_window_origin(window_origin);
        self.observe_pointer(event.up.position);

        self.press.take().is_some_and(|press| !press.dragged)
    }
}

actions!(
    halfstep,
    [
        Quit,
        Hide,
        Show,
        ShowSettings,
        NewConversation,
        ToggleConversations,
        SendMessage,
        SendAlternate,
        Stop,
        AcceptSuggestion,
        DismissSuggestion
    ]
);

/// Return-key bindings follow [`composer_keys::chord_role`]; newline chords stay with the input.
fn composer_bindings() -> Vec<KeyBinding> {
    let mut bindings = Vec::new();

    for send in [SendMode::CommandEnter, SendMode::Enter] {
        let context = match send {
            SendMode::CommandEnter => "Halfstep > SendOnCommand > Input",
            SendMode::Enter => "Halfstep > SendOnEnter > Input",
        };

        for chord in composer_keys::Chord::ALL {
            match composer_keys::chord_role(send, chord) {
                ChordRole::Primary => {
                    bindings.push(KeyBinding::new(
                        chord.keystroke(),
                        SendMessage,
                        Some(context),
                    ));
                }
                ChordRole::Alternate => {
                    bindings.push(KeyBinding::new(
                        chord.keystroke(),
                        SendAlternate,
                        Some(context),
                    ));
                }
                ChordRole::Newline => {}
            }
        }

        bindings.push(KeyBinding::new("cmd-.", Stop, Some(context)));
    }

    bindings.push(KeyBinding::new(
        "tab",
        AcceptSuggestion,
        Some("Suggesting > Input"),
    ));
    bindings.push(KeyBinding::new(
        "escape",
        DismissSuggestion,
        Some("Suggesting > Input"),
    ));

    bindings
}

struct Desktop(Entity<Halfstep>);
impl Global for Desktop {}

struct Halfstep {
    chat: Entity<ChatView>,
    connections_view: Entity<ConnectionsView>,
    connections: Connections,
    runtime: Handle,
    quitting: bool,
    shutdown_finished: bool,
    /// Why the last Quit could not save; the panel offers to quit without saving.
    quit_error: Option<String>,
    quit_task: Option<Task<()>>,
    settings_view: Entity<SettingsView>,
    /// Both global shortcuts are unregistered while either recorder records.
    global_shortcuts_paused: bool,
    pill_pointer: Entity<PillPointerState>,
    pill_reply: PillReply,
    settings: Settings,
    settings_store: SettingsStore,
    errors: PanelErrors,
    settings_open: bool,
    /// Rechecks that the panel stayed key after opening.
    key_task: Option<Task<()>>,
    menu_bar: Option<MenuBar>,
    menu_task: Option<Task<()>>,
    panel_layout: PanelLayout,
    panel_material: Option<PanelMaterial>,
    /// Activates the panel's text input whenever it becomes key, since Halfstep
    /// stays inactive while the panel takes keystrokes.
    _panel_text_input: Option<halfstep_macos::PanelTextInput>,
    reduced_transparency: bool,
    /// Last applied macOS accessibility snapshot so window activations do not redo
    /// work or cancel `fade_in_panel` when nothing changed.
    last_accessibility: Option<halfstep_macos::AccessibilityPreferences>,
}

impl Halfstep {
    fn new(
        connections: Connections,
        runtime: Handle,
        mut settings_store: SettingsStore,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (settings, settings_error) = match settings_store.load() {
            Ok(loaded) => (loaded.settings, loaded.problem),
            Err(error) => (
                Settings::for_unreadable_file(),
                Some(format!(
                    "Could not read settings: {error}. Defaults are active until you quit, with zero data retention on OpenRouter turned on."
                )),
            ),
        };
        connections.set_openrouter_zero_data_retention(settings.openrouter_zero_data_retention);
        cx.set_global(UiMetrics {
            density: settings.density,
            key_labels: settings.key_labels,
            ..UiMetrics::default()
        });
        appearance::apply(settings.appearance, window, cx);
        let chat = cx.new(|cx| {
            ChatView::new(
                Some(settings_store.history_path()),
                connections.clone(),
                runtime.clone(),
                &settings,
                window,
                cx,
            )
        });
        let connections_view = cx.new(|cx| {
            ConnectionsView::new(
                connections.clone(),
                runtime.clone(),
                settings.model_selection.clone(),
                model_picker::ModelChoices {
                    favorites: settings.favorite_models.clone(),
                    disabled: settings.disabled_providers.clone(),
                },
                Some(CatalogCache::new(settings_store.catalog_cache_path())),
                window,
                cx,
            )
        });
        cx.subscribe_in(&chat, window, |this, _, event, window, cx| match event {
            ChatEvent::ReplyChanged(id, cue) => {
                if this.pill_reply.update(*id, *cue, this.panel_layout) {
                    cx.notify();
                }
            }
            ChatEvent::ConversationDeleted(id) => {
                if this.pill_reply.forget(*id) && this.panel_layout.is_collapsed() {
                    cx.notify();
                }
            }
            ChatEvent::OpenConnections => this.open_connections(window, cx),
            ChatEvent::OpenShortcuts => {
                this.open_settings(Some(SettingsTab::Shortcuts), window, cx)
            }
            ChatEvent::ModelPicked(selection) => {
                this.settings.model_selection = Some(selection.clone());
                this.connections_view.update(cx, |view, cx| {
                    view.set_selection(Some(selection.clone()), cx)
                });
                this.persist_settings(cx);
            }
            ChatEvent::FastModelsChanged(models) => {
                this.settings.fast_models.clone_from(&models.0);
                this.persist_settings(cx);
            }
            ChatEvent::ReasoningEffortsChanged(efforts) => {
                this.settings.reasoning_efforts.clone_from(&efforts.0);
                this.persist_settings(cx);
            }
            ChatEvent::CaptureFailed => this.show_capture_problem(window, cx),
        })
        .detach();
        cx.subscribe_in(
            &connections_view,
            window,
            |this, _, event, _, cx| match event {
                ConnectionsEvent::ModelSelected(selection) => {
                    this.settings.model_selection = Some(selection.clone());
                    this.chat.update(cx, |chat, cx| {
                        chat.set_selection(Some(selection.clone()), cx)
                    });
                    this.persist_settings(cx);
                }
                ConnectionsEvent::SelectionCleared => {
                    this.settings.model_selection = None;
                    this.chat
                        .update(cx, |chat, cx| chat.set_selection(None, cx));
                    this.persist_settings(cx);
                }
                ConnectionsEvent::ChoicesChanged { saved, menu } => {
                    this.settings.favorite_models = saved.favorites.clone();
                    this.settings.disabled_providers = saved.disabled.clone();
                    this.chat
                        .update(cx, |chat, cx| chat.set_model_choices(menu.clone(), cx));
                    this.persist_settings(cx);
                }
                ConnectionsEvent::PauseRequested { provider, reply } => {
                    this.chat.update(cx, |chat, cx| {
                        chat.pause_for_connection_change(*provider, reply.clone(), cx)
                    });
                }
            },
        )
        .detach();
        cx.on_app_quit(|this, cx| {
            this.commit_instructions(cx);
            if let Some(Err(_)) = this.settings_store.write_queued() {
                tracing::warn!(target: "halfstep::diagnostics", "settings saving failed during quit");
            }
            this.connections_view.read(cx).write_queued_catalogs();
            if !this.shutdown_finished {
                this.connections_view
                    .update(cx, |view, cx| view.cancel_pending(cx));
                let stop = this.chat.read(cx).stop_engine(true, cx);
                let connections = this.connections.clone();
                this.runtime
                    .block_on(shut_down(stop_for_committed_quit(stop), connections));
                this.shutdown_finished = true;
            }

            async {}
        })
        .detach();
        let data_dir = settings_store.data_dir();
        let settings_view = cx
            .new(|cx| SettingsView::new(&settings, connections_view.clone(), data_dir, window, cx));
        cx.subscribe_in(&settings_view, window, |this, _, event, window, cx| {
            this.handle_settings_event(event, window, cx);
        })
        .detach();
        let mut errors = PanelErrors::default();
        if let Some(problem) = settings_error {
            errors.show(PanelError::SettingsLoad(problem));
        }
        if let Err(error) =
            halfstep_macos::configure_panel(window, f64::from(settings.opacity) / 100.)
        {
            errors.show(PanelError::Shell(error.to_string()));
        }
        if let Err(error) = halfstep_macos::set_hidden_from_screen_sharing(
            window,
            settings.hide_from_screen_sharing,
        ) {
            errors.show(PanelError::Shell(error.to_string()));
        }
        let panel_text_input = match halfstep_macos::PanelTextInput::install(window) {
            Ok(text_input) => Some(text_input),
            Err(error) => {
                errors.show(PanelError::Shell(format!(
                    "Typing setup unavailable: {error}"
                )));

                None
            }
        };
        let panel_material = match halfstep_macos::install_panel_material(window) {
            Ok(material) => Some(material),
            Err(error) => {
                errors.show(PanelError::Shell(format!(
                    "Native material unavailable: {error}"
                )));

                None
            }
        };
        if let Err(error) =
            halfstep_macos::set_panel_appearance(window, native_appearance(settings.appearance))
        {
            errors.show(PanelError::Shell(error.to_string()));
        }
        cx.observe_window_appearance(window, |this, window, cx| {
            if this.settings.appearance == Appearance::System {
                appearance::apply(Appearance::System, window, cx);
            }
        })
        .detach();

        let pill_pointer = cx.new(|cx| {
            cx.observe_window_bounds(window, |state: &mut PillPointerState, window, _| {
                state.observe_window_origin(window.bounds().origin);
            })
            .detach();

            PillPointerState::default()
        });

        let mut view = Self {
            chat,
            connections_view,
            connections,
            runtime,
            quitting: false,
            shutdown_finished: false,
            quit_error: None,
            quit_task: None,
            settings_view,
            global_shortcuts_paused: false,
            pill_pointer,
            pill_reply: PillReply::default(),
            settings,
            settings_store,
            errors,
            settings_open: false,
            key_task: None,
            menu_bar: None,
            menu_task: None,
            panel_layout: PanelLayout::default(),
            panel_material,
            _panel_text_input: panel_text_input,
            reduced_transparency: true,
            last_accessibility: None,
        };
        view.refresh_accessibility(window, cx);
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() {
                this.refresh_accessibility(window, cx);
            }
        })
        .detach();
        view.install_menu(window, cx);

        view
    }

    fn install_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match MenuBar::new() {
            Ok((mut menu_bar, receiver)) => {
                if let Err(error) =
                    menu_bar.set_toggle_shortcut(self.settings.toggle_shortcut.as_deref())
                {
                    self.errors.show(PanelError::Settings(format!(
                        "Could not enable global shortcut: {error}"
                    )));
                }
                if let Err(error) = menu_bar
                    .set_ask_about_screen_shortcut(self.settings.ask_screen_shortcut.as_deref())
                {
                    self.errors.show(PanelError::Settings(format!(
                        "Could not enable the screen shortcut: {error}"
                    )));
                }
                menu_bar.set_status_item_visible(!self.settings.hide_from_menu_bar);
                self.menu_bar = Some(menu_bar);
                self.menu_task = Some(cx.spawn_in(window, async move |view, cx| {
                    while let Ok(action) = receiver.recv().await {
                        if view
                            .update_in(cx, |this, window, cx| match action {
                                MenuBarAction::Show => this.reveal(window, cx),
                                MenuBarAction::Hide => this.collapse(window, cx),
                                MenuBarAction::Settings => this.open_settings(None, window, cx),
                                MenuBarAction::ToggleWindow => {
                                    if !this.panel_layout.is_collapsed()
                                        && this.menu_bar.as_ref().is_some_and(|menu_bar| {
                                            menu_bar.window_visibility()
                                                == WindowVisibility::Visible
                                        })
                                    {
                                        this.collapse(window, cx);
                                    } else {
                                        this.reveal(window, cx);
                                    }
                                }
                                MenuBarAction::AskAboutScreen => this.ask_about_screen(window, cx),
                                MenuBarAction::Quit => this.request_quit(window, cx),
                                MenuBarAction::AccessibilityChanged => {
                                    this.refresh_accessibility(window, cx)
                                }
                            })
                            .is_err()
                        {
                            break;
                        }
                    }
                }));
            }
            Err(error) => self
                .errors
                .show(PanelError::Shell(format!("Menu bar unavailable: {error}"))),
        }
    }

    fn reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.expand(window, cx) {
            return;
        }
        if let Err(error) = halfstep_macos::show_panel_without_activation(window) {
            self.errors.show(PanelError::Shell(error.to_string()));
        }
        self.make_key(window, cx);
        if !self.settings_open {
            self.chat
                .update(cx, |chat, cx| chat.focus_input(window, cx));
        }
        cx.notify();
    }

    /// Makes the panel key now and checks twice more shortly after. Without
    /// activation, AppKit can hand key status back to the app in front (as a menu
    /// closes, or when the key change races the order-front), which left the
    /// composer drawn focused while keystrokes went elsewhere.
    fn make_key(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(error) = halfstep_macos::make_panel_key(window) {
            self.errors.show(PanelError::Shell(error.to_string()));

            return;
        }

        self.key_task = Some(cx.spawn_in(window, async move |view, cx| {
            for delay in KEY_RECHECK_DELAYS {
                cx.background_executor().timer(delay).await;
                let still_open = view.update_in(cx, |this, window, _| {
                    if this.panel_layout.is_collapsed() {
                        return false;
                    }
                    let _ = halfstep_macos::make_panel_key(window);

                    true
                });
                if !matches!(still_open, Ok(true)) {
                    break;
                }
            }
        }));
    }

    /// Captures the display under the pointer into the draft of the open
    /// conversation. Nothing else changes: the panel stays as it is, shown or
    /// not, and the app in front keeps the keyboard.
    fn ask_about_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let display_id = halfstep_macos::display_under_pointer();
        let started = self
            .chat
            .update(cx, |chat, cx| chat.ask_about_screen(display_id, window, cx));

        if !started {
            self.show_capture_problem(window, cx);
        }
    }

    /// Brings the conversation into view, without taking the keyboard, to say why
    /// a capture was not done.
    fn show_capture_problem(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = false;
        self.connections_view
            .update(cx, |view, cx| view.clear_unsaved_key(window, cx));
        if !self.expand(window, cx) {
            return;
        }
        if let Err(error) = halfstep_macos::show_panel_without_activation(window) {
            self.errors.show(PanelError::Shell(error.to_string()));
        }
        cx.notify();
    }

    /// Opens the collapsed overlay into the full panel without changing focus.
    /// Returns `false` when the native resize failed and the error is shown.
    fn expand(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.panel_layout.is_collapsed() {
            let mut layout = self.panel_layout;
            let bounds = layout.expand(window.bounds());
            if let Err(error) = halfstep_macos::set_panel_presentation(
                window,
                PanelPresentation::Expanded,
                PanelSize {
                    width: bounds.size.width.to_f64(),
                    height: bounds.size.height.to_f64(),
                },
            ) {
                self.errors.show(PanelError::Shell(error.to_string()));
                cx.notify();

                return false;
            }
            self.panel_layout = layout;
            self.scale_minimum_size(window, cx);
            window.bounds_changed(cx);
            self.fade_in_presentation(window, cx);
        }
        if let Some(menu_bar) = &self.menu_bar {
            menu_bar.set_presentation(PanelPresentation::Expanded);
        }

        true
    }

    fn collapse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.panel_layout.is_collapsed() {
            return;
        }
        self.chat.update(cx, |chat, cx| chat.stop_dictation(cx));

        let mut layout = self.panel_layout;
        let bounds = layout.collapse(window.bounds());
        let text_scale = f64::from(UiMetrics::read(cx).text_scale());
        if let Err(error) = halfstep_macos::set_panel_presentation(
            window,
            PanelPresentation::Collapsed,
            PanelSize {
                width: bounds.size.width.to_f64() * text_scale,
                height: bounds.size.height.to_f64() * text_scale,
            },
        ) {
            self.errors.show(PanelError::Shell(error.to_string()));
            cx.notify();

            return;
        }
        self.panel_layout = layout;
        window.bounds_changed(cx);
        window.blur(cx);
        if let Err(error) = halfstep_macos::release_panel_key(window) {
            self.errors.show(PanelError::Shell(error.to_string()));
        }
        self.fade_in_presentation(window, cx);
        if let Some(menu_bar) = &self.menu_bar {
            menu_bar.set_presentation(PanelPresentation::Collapsed);
        }
        cx.notify();
    }

    /// Fades the panel's new form in after collapsing or opening, so the frame
    /// change reads as one surface appearing rather than a jump. Reduce Motion
    /// keeps the instant change.
    fn fade_in_presentation(&mut self, window: &Window, cx: &App) {
        if cx.reduce_motion() {
            return;
        }

        let opacity = effective_opacity(self.settings.opacity, self.requires_opaque_window(cx));
        if let Err(error) = halfstep_macos::fade_in_panel(window, opacity) {
            self.errors.show(PanelError::Shell(error.to_string()));
        }
    }

    fn handle_settings_event(
        &mut self,
        event: &SettingsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            SettingsEvent::Change(settings) => {
                self.update_settings(settings.as_ref().clone(), window, cx);
            }
            SettingsEvent::PreviewOpacity(opacity) => {
                self.preview_opacity(*opacity, window, cx);
            }
            SettingsEvent::ReleaseOpacity { value, from } => {
                self.preview_opacity(*value, window, cx);
                if from.is_some_and(|initial| initial != self.settings.opacity) {
                    self.persist_settings(cx);
                }
            }
            SettingsEvent::AdjustOpacity(opacity) => {
                if self.preview_opacity(*opacity, window, cx) {
                    self.persist_settings(cx);
                }
            }
            SettingsEvent::CommitInstructions => self.commit_instructions(cx),
            SettingsEvent::Shortcut(shortcut, event) => {
                self.handle_shortcut_recorder(*shortcut, event, window, cx);
            }
            SettingsEvent::Quit => self.request_quit(window, cx),
        }
    }

    /// Shows the applied settings, and whether the window must stay opaque, in Settings.
    fn show_settings(&self, cx: &mut Context<Self>) {
        let opaque_window = self.requires_opaque_window(cx);
        self.settings_view.update(cx, |view, cx| {
            view.show_settings(&self.settings, opaque_window, cx)
        });
    }

    fn handle_shortcut_recorder(
        &mut self,
        shortcut: GlobalShortcut,
        event: &ShortcutRecorderEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.sync_global_shortcut_pause(cx);

        match event {
            ShortcutRecorderEvent::RecordingChanged => {}
            ShortcutRecorderEvent::Recorded(text) => {
                self.commit_shortcut(shortcut, Some(text.clone()), window, cx);
            }
            ShortcutRecorderEvent::Cleared => self.commit_shortcut(shortcut, None, window, cx),
        }
    }

    /// macOS delivers a registered combination to its action, never to the
    /// window, so both shortcuts are unregistered while either field records.
    /// Otherwise pressing an assigned combination would fire it instead of
    /// recording it. Recorders stop on blur, which restores them.
    fn sync_global_shortcut_pause(&mut self, cx: &mut Context<Self>) {
        let recording = self.settings_view.read(cx).is_recording(cx);
        if recording == self.global_shortcuts_paused {
            return;
        }

        let Some(menu_bar) = &mut self.menu_bar else {
            return;
        };
        self.global_shortcuts_paused = recording;

        for shortcut in GlobalShortcut::ALL {
            let saved = (!recording)
                .then(|| shortcut.saved(&self.settings).map(String::as_str))
                .flatten();
            if let Err(error) = shortcut.register(menu_bar, saved) {
                self.errors.show(PanelError::Settings(if recording {
                    format!("Could not pause global shortcuts for recording: {error}")
                } else {
                    format!("Could not restore a global shortcut: {error}")
                }));
            }
        }
        cx.notify();
    }

    /// Registers a recorded or cleared shortcut and saves it. A refusal (no
    /// Command, Control, or Option; the other shortcut's combination; one
    /// macOS will not register) shows under the field, which records again.
    fn commit_shortcut(
        &mut self,
        shortcut: GlobalShortcut,
        value: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let registered = match &mut self.menu_bar {
            Some(menu_bar) => shortcut
                .register(menu_bar, value.as_deref())
                .map_err(|error| ui_kit::sentence(&error.to_string())),
            None => Err("The menu bar must be available to register a global shortcut.".to_owned()),
        };

        match registered {
            Ok(()) => {
                let mut settings = self.settings.clone();
                shortcut.set(&mut settings, value);
                self.update_settings(settings, window, cx);
            }
            Err(notice) => self.settings_view.update(cx, |view, cx| {
                view.reject_shortcut(shortcut, notice, window, cx)
            }),
        }
        self.sync_shortcut_recorders(cx);
    }

    fn sync_shortcut_recorders(&self, cx: &mut Context<Self>) {
        self.settings_view.update(cx, |view, cx| {
            view.sync_shortcut_recorders(&self.settings, cx)
        });
    }

    fn update_settings(&mut self, settings: Settings, window: &mut Window, cx: &mut Context<Self>) {
        if settings.opacity != self.settings.opacity
            && let Err(error) = halfstep_macos::set_panel_opacity(
                window,
                effective_opacity(settings.opacity, self.requires_opaque_window(cx)),
            )
        {
            self.errors.show(PanelError::Settings(error.to_string()));
            cx.notify();

            return;
        }

        if settings.toggle_shortcut != self.settings.toggle_shortcut {
            let Some(menu_bar) = &mut self.menu_bar else {
                self.errors.show(PanelError::Settings(
                    "The menu bar must be available to register a global shortcut.".to_owned(),
                ));
                cx.notify();

                return;
            };
            if let Err(error) = menu_bar.set_toggle_shortcut(settings.toggle_shortcut.as_deref()) {
                self.errors.show(PanelError::Settings(format!(
                    "Could not enable global shortcut: {error}"
                )));
                cx.notify();

                return;
            }
            let needed = settings.toggle_shortcut.is_none();
            self.chat
                .update(cx, |chat, cx| chat.set_needs_toggle_shortcut(needed, cx));
        }

        if settings.ask_screen_shortcut != self.settings.ask_screen_shortcut {
            let Some(menu_bar) = &mut self.menu_bar else {
                self.errors.show(PanelError::Settings(
                    "The menu bar must be available to register a global shortcut.".to_owned(),
                ));
                cx.notify();

                return;
            };
            if let Err(error) =
                menu_bar.set_ask_about_screen_shortcut(settings.ask_screen_shortcut.as_deref())
            {
                self.errors.show(PanelError::Settings(format!(
                    "Could not enable the screen shortcut: {error}"
                )));
                cx.notify();

                return;
            }
        }

        if settings.appearance != self.settings.appearance {
            if let Err(error) =
                halfstep_macos::set_panel_appearance(window, native_appearance(settings.appearance))
            {
                self.errors.show(PanelError::Settings(error.to_string()));
                cx.notify();

                return;
            }
            appearance::apply(settings.appearance, window, cx);
        }
        if settings.send_mode != self.settings.send_mode {
            self.chat
                .update(cx, |chat, cx| chat.set_send_mode(settings.send_mode, cx));
        }
        if settings.composer_mode != self.settings.composer_mode {
            self.chat.update(cx, |chat, cx| {
                chat.set_composer_mode(settings.composer_mode, cx)
            });
        }
        if settings.density != self.settings.density {
            let mut metrics = UiMetrics::read(cx);
            metrics.density = settings.density;
            cx.set_global(metrics);
            self.chat.update(cx, |chat, cx| chat.refresh_layout(cx));
            cx.refresh_windows();
        }
        if settings.key_labels != self.settings.key_labels {
            let mut metrics = UiMetrics::read(cx);
            metrics.key_labels = settings.key_labels;
            cx.set_global(metrics);
            cx.refresh_windows();
        }
        if (settings.suggest_next_message, settings.suggestion_model)
            != (
                self.settings.suggest_next_message,
                self.settings.suggestion_model,
            )
        {
            self.chat.update(cx, |chat, cx| {
                chat.set_suggestions(settings.suggest_next_message, settings.suggestion_model, cx)
            });
        }
        if settings.compact_at_percent != self.settings.compact_at_percent {
            self.chat.update(cx, |chat, cx| {
                chat.set_compact_at_percent(settings.compact_at_percent, cx)
            });
        }
        if settings.web_search != self.settings.web_search {
            self.chat
                .update(cx, |chat, cx| chat.set_web_search(settings.web_search, cx));
        }
        if settings.hide_from_screen_sharing != self.settings.hide_from_screen_sharing
            && let Err(error) = halfstep_macos::set_hidden_from_screen_sharing(
                window,
                settings.hide_from_screen_sharing,
            )
        {
            self.errors.show(PanelError::Settings(error.to_string()));
            cx.notify();

            return;
        }
        if settings.hide_from_menu_bar != self.settings.hide_from_menu_bar
            && let Some(menu_bar) = &self.menu_bar
        {
            menu_bar.set_status_item_visible(!settings.hide_from_menu_bar);
        }
        if settings.instructions != self.settings.instructions {
            let text = settings.instructions.clone();
            self.chat
                .update(cx, |chat, cx| chat.set_instructions(text, cx));
        }
        self.connections
            .set_openrouter_zero_data_retention(settings.openrouter_zero_data_retention);
        self.settings = settings;
        self.persist_settings(cx);
    }

    /// Keeps the expanded panel's minimum size in step with the text size, which
    /// scales every control in it.
    fn scale_minimum_size(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let scale = f64::from(UiMetrics::read(cx).text_scale());
        if let Err(error) = halfstep_macos::set_expanded_panel_scale(window, scale) {
            self.errors.show(PanelError::Shell(error.to_string()));
        }
    }

    fn refresh_accessibility(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match halfstep_macos::accessibility_preferences() {
            Ok(preferences) => {
                if self.last_accessibility == Some(preferences) {
                    return;
                }
                self.last_accessibility = Some(preferences);
                self.reduced_transparency = preferences.reduce_transparency;
                cx.set_reduce_motion(preferences.reduce_motion);
                let previous = UiMetrics::read(cx);
                let mut metrics = previous;
                metrics.update_accessibility(preferences);
                cx.set_global(metrics);
                if let Err(error) = halfstep_macos::set_panel_opacity(
                    window,
                    effective_opacity(self.settings.opacity, self.requires_opaque_window(cx)),
                ) {
                    self.errors.show(PanelError::Shell(error.to_string()));
                }
                if self.panel_layout.is_collapsed()
                    && metrics.body_font_size != previous.body_font_size
                {
                    let text_scale = f64::from(metrics.text_scale());
                    let result = halfstep_macos::set_panel_presentation(
                        window,
                        PanelPresentation::Collapsed,
                        PanelSize {
                            width: PanelSize::COLLAPSED.width * text_scale,
                            height: PanelSize::COLLAPSED.height * text_scale,
                        },
                    );
                    match result {
                        Ok(()) => window.bounds_changed(cx),
                        Err(error) => self.errors.show(PanelError::Shell(error.to_string())),
                    }
                }
                if !self.panel_layout.is_collapsed()
                    && metrics.body_font_size != previous.body_font_size
                {
                    self.scale_minimum_size(window, cx);
                    window.bounds_changed(cx);
                }
                if metrics.body_font_size != previous.body_font_size
                    || metrics.body_line_height != previous.body_line_height
                    || metrics.increase_contrast != previous.increase_contrast
                {
                    appearance::apply(self.settings.appearance, window, cx);
                    self.chat.update(cx, |chat, cx| chat.refresh_layout(cx));
                    cx.refresh_windows();
                }
            }
            Err(error) => {
                self.last_accessibility = None;
                self.reduced_transparency = true;
                self.errors.show(PanelError::Shell(error.to_string()));
            }
        }
        self.show_settings(cx);
        cx.notify();
    }

    fn uses_translucency(&self) -> bool {
        self.panel_material.is_some() && !self.reduced_transparency
    }

    fn requires_opaque_window(&self, cx: &App) -> bool {
        self.reduced_transparency || UiMetrics::read(cx).increase_contrast
    }

    fn preview_opacity(
        &mut self,
        opacity: u8,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if opacity == self.settings.opacity {
            return false;
        }

        if let Err(error) = halfstep_macos::set_panel_opacity(
            window,
            effective_opacity(opacity, self.requires_opaque_window(cx)),
        ) {
            self.errors.show(PanelError::Settings(error.to_string()));
            let saved = self.settings.opacity;
            self.settings_view
                .update(cx, |view, cx| view.reset_opacity(saved, window, cx));
            cx.notify();

            return false;
        }

        self.settings.opacity = opacity;
        self.settings_view
            .update(cx, |view, cx| view.set_opacity(opacity, cx));
        cx.notify();

        true
    }

    /// Saves the instructions field when it differs from the saved instructions.
    fn commit_instructions(&mut self, cx: &mut Context<Self>) {
        let text = self.settings_view.read(cx).instructions(cx);

        if text.len() > MAX_INSTRUCTIONS_BYTES {
            self.errors.show(PanelError::InstructionsTooLong);
            cx.notify();

            return;
        }
        if self.errors.clear(&PanelError::InstructionsTooLong) {
            cx.notify();
        }

        if text == self.settings.instructions {
            return;
        }

        self.chat
            .update(cx, |chat, cx| chat.set_instructions(text.clone(), cx));
        self.settings.instructions = text;
        self.persist_settings(cx);
    }

    /// Why Quit stops for an edit too long to save, which it must not drop.
    fn edit_too_long_to_save(&self, cx: &App) -> Option<String> {
        let instructions =
            self.settings_view.read(cx).instructions(cx).len() > MAX_INSTRUCTIONS_BYTES;
        let context = self.chat.read(cx).chat_context_too_long(cx);

        too_long_to_quit(instructions, context.as_deref())
    }

    /// Queues the settings and writes them on a background thread; quitting writes
    /// any still waiting.
    fn persist_settings(&mut self, cx: &mut Context<Self>) {
        fn unsaved(error: &std::io::Error) -> String {
            format!("Could not save settings: {error}. Changes apply until you quit.")
        }

        self.show_settings(cx);
        let store = self.settings_store.clone();
        if let Err(error) = store.queue(&self.settings) {
            self.errors.show(PanelError::SettingsSave(unsaved(&error)));
            cx.notify();

            return;
        }

        cx.spawn(async move |view, cx| {
            let written = cx
                .background_spawn(async move { store.write_queued() })
                .await;
            let Some(written) = written else {
                return;
            };
            let _ = view.update(cx, |this, cx| {
                match written {
                    Ok(()) => this.errors.clear_save(),
                    Err(error) => this.errors.show(PanelError::SettingsSave(unsaved(&error))),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Shows Settings, on `tab` or else the tab last used, and opens the panel.
    fn open_settings(
        &mut self,
        tab: Option<SettingsTab>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_open = self.settings_open;
        self.settings_open = true;
        self.chat.update(cx, |chat, cx| chat.stop_dictation(cx));
        self.settings_view
            .update(cx, |view, cx| view.open(tab, was_open, window, cx));
        self.reveal(window, cx);
    }

    /// Keeps a pending sign-in waiting on the browser; only its Cancel or quitting
    /// stops it.
    fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = false;
        self.connections_view
            .update(cx, |view, cx| view.clear_unsaved_key(window, cx));
        self.chat
            .update(cx, |chat, cx| chat.focus_input(window, cx));
        cx.notify();
    }

    fn open_connections(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_settings(Some(SettingsTab::Providers), window, cx);
    }

    fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.quit(false, window, cx);
    }

    /// Saves and closes. Without `discard`, a failed save keeps Halfstep open with
    /// the unsaved text; with it, Halfstep saves what it can and closes regardless.
    fn quit(&mut self, discard: bool, window: &mut Window, cx: &mut Context<Self>) {
        let too_long = (!discard).then(|| self.edit_too_long_to_save(cx)).flatten();
        if too_long.is_none() {
            self.commit_instructions(cx);
        }
        if self.quitting {
            return;
        }
        if self.shutdown_finished {
            cx.quit();

            return;
        }
        if let Some(message) = too_long {
            self.errors.clear(&PanelError::InstructionsTooLong);
            self.chat
                .update(cx, |chat, cx| chat.clear_context_limit_error(cx));
            self.quit_error = Some(message);
            self.reveal(window, cx);

            return;
        }
        self.quitting = true;
        self.quit_error = None;
        if cx.has_global::<InstanceState>()
            && let Some(guard) = cx.global_mut::<InstanceState>().0.as_mut()
        {
            guard.mark_closing();
        }
        let settings = self.settings_store.clone();
        let stop = self.chat.read(cx).stop_engine(discard, cx);
        let connections = self.connections.clone();
        let runtime = self.runtime.clone();
        self.quit_task = Some(cx.spawn_in(window, async move |view, cx| {
            let settings_saved = cx
                .background_spawn(async move { settings.write_queued() })
                .await;
            if !discard && let Some(Err(error)) = settings_saved {
                let _ = view.update_in(cx, |this, window, cx| {
                    this.quitting = false;
                    this.quit_error = Some(if out_of_space(&error) {
                        format!(
                            "Could not save settings: {error}. Free up space and quit again, or quit without saving."
                        )
                    } else {
                        format!("Could not save settings: {error}. Quit without saving to close anyway.")
                    });
                    this.reveal(window, cx);
                });

                return;
            }
            let result = runtime
                .spawn(shut_down(stop_engine_in_time(stop), connections))
                .await
                .unwrap_or(Err(ChatError::Closed));
            let _ = view.update_in(cx, |this, window, cx| match result {
                Ok(()) => {
                    this.shutdown_finished = true;
                    this.connections_view
                        .update(cx, |view, cx| view.cancel_pending(cx));
                    cx.quit();
                }
                Err(_) if discard => {
                    tracing::warn!(target: "halfstep::diagnostics", "conversation saving failed before discard and quit");
                    this.shutdown_finished = true;
                    this.connections_view
                        .update(cx, |view, cx| view.cancel_pending(cx));
                    cx.quit();
                }
                Err(error) => {
                    this.quitting = false;
                    this.quit_error = Some(if matches!(&error, ChatError::Storage(failure) if failure.is_full()) {
                        format!(
                            "Could not save the conversation: {error}. Free up space and quit again, or quit without saving."
                        )
                    } else {
                        format!("Could not save before quitting: {error}. Quit without saving to close anyway.")
                    });
                    this.reveal(window, cx);
                }
            });
        }));
        cx.notify();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let chat = (!self.settings_open).then(|| self.chat.update(cx, |chat, cx| chat.header(cx)));
        let primary_action = if self.settings_open {
            icon_button(
                "close-settings",
                assets::IconName::MessageSquare,
                "Back to conversation",
            )
            .shortcut("cmd-,")
            .on_click(cx.listener(|this, _, window, cx| this.close_settings(window, cx)))
            .into_any_element()
        } else {
            icon_button("settings", assets::IconName::Settings2, "Settings")
                .shortcut("cmd-,")
                .on_click(cx.listener(|this, _, window, cx| this.open_settings(None, window, cx)))
                .into_any_element()
        };
        let collapse_action = icon_button("hide", assets::IconName::Minus, "Collapse to overlay")
            .shortcut("cmd-h")
            .on_click(cx.listener(|this, _, window, cx| this.collapse(window, cx)))
            .into_any_element();

        match chat {
            Some(chat) => panel_header_with(
                Some(chat.title),
                Some(chat.actions),
                [primary_action, collapse_action],
                cx,
            ),
            None => panel_header(Some("Settings"), [primary_action, collapse_action], cx),
        }
    }

    fn render_pill(&self, cx: &mut Context<Self>) -> AnyElement {
        let open =
            Button::new("expand-overlay").on_click(cx.listener(|this, event, window, cx| {
                let activate = this.pill_pointer.update(cx, |state, _| {
                    state.finish_click(event, window.bounds().origin)
                });

                if activate {
                    this.reveal(window, cx);
                }
            }));

        collapsed_pill(open, self.pill_reply.cue(), cx)
            .capture_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, window, cx| {
                if event.button != MouseButton::Left {
                    return;
                }

                this.pill_pointer.update(cx, |state, _| {
                    state.begin(window.bounds().origin, event.position);
                });
            }))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, window, cx| {
                if !event.dragging() {
                    return;
                }

                let start_move = this.pill_pointer.update(cx, |state, _| {
                    state.observe_window_origin(window.bounds().origin);
                    state.begin_window_move(event.position)
                });
                if start_move {
                    window.start_window_move();
                }
            }))
            .into_any_element()
    }
}

/// Why Quit stops for an edit too long to save: over-limit Instructions, or the
/// chat context of the conversation titled `context`.
fn too_long_to_quit(instructions: bool, context: Option<&str>) -> Option<String> {
    let kilobytes = MAX_INSTRUCTIONS_BYTES / 1024;

    if instructions {
        return Some(format!(
            "Instructions are over {kilobytes} KB and were not saved. Shorten them in Settings and quit again, or quit without saving."
        ));
    }

    context.map(|title| {
        format!(
            "The chat context of “{title}” is over {kilobytes} KB and was not saved. Shorten it on that conversation's Context screen and quit again, or quit without saving."
        )
    })
}

fn out_of_space(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded
    )
}

fn panel_header(title: Option<&'static str>, actions: [AnyElement; 2], cx: &App) -> AnyElement {
    panel_header_with(title.map(gpui_kit::SharedString::from), None, actions, cx)
}

/// The panel's header row: the logo and a title, which drag the window, then
/// `chat_actions` and the window's own two buttons at the trailing end.
fn panel_header_with(
    title: Option<gpui_kit::SharedString>,
    chat_actions: Option<AnyElement>,
    actions: [AnyElement; 2],
    cx: &App,
) -> AnyElement {
    let metrics = UiMetrics::read(cx);
    let [primary_action, collapse_action] = actions;
    let has_chat_actions = chat_actions.is_some();
    let start_move =
        |_: &gpui_kit::MouseDownEvent, window: &mut Window, _: &mut App| window.start_window_move();

    h_flex()
        .debug_selector(|| "panel-header".to_owned())
        .h(metrics.text(if metrics.density == Density::Compact {
            38.
        } else {
            44.
        }))
        .flex_shrink_0()
        .w_full()
        .px(metrics.panel_gutter())
        .gap(metrics.spacing(8.))
        .font_family(cx.theme().font_family.clone())
        .text_size(metrics.text(14.))
        .line_height(metrics.text(20.))
        .text_color(cx.theme().foreground)
        .child(
            h_flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .gap(metrics.spacing(8.))
                .child(
                    div()
                        .flex_shrink_0()
                        .on_mouse_down(MouseButton::Left, start_move)
                        .child(
                            gpui_kit::svg()
                                .debug_selector(|| "panel-header-logo".to_owned())
                                .path(app_assets::BRAND_MARK)
                                .text_color(cx.theme().primary)
                                .size(metrics.text(20.))
                                .flex_shrink_0(),
                        ),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .flex()
                        .items_center()
                        .on_mouse_down(MouseButton::Left, start_move)
                        .children(title.map(|title| {
                            div()
                                .debug_selector(|| "panel-header-title".to_owned())
                                .min_w_0()
                                .whitespace_nowrap()
                                .overflow_hidden()
                                .text_ellipsis()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(title)
                        })),
                ),
        )
        .children(chat_actions)
        .child(
            h_flex()
                .debug_selector(|| "panel-header-actions".to_owned())
                .h_full()
                .flex_shrink_0()
                .gap(metrics.text(4.))
                .justify_end()
                .child(
                    h_flex()
                        .debug_selector(|| "panel-header-primary".to_owned())
                        .when(has_chat_actions, |slot| slot.ml(metrics.spacing(12.)))
                        .h_full()
                        .flex_shrink_0()
                        .justify_end()
                        .child(primary_action),
                )
                .child(
                    h_flex()
                        .debug_selector(|| "panel-header-collapse".to_owned())
                        .h_full()
                        .flex_shrink_0()
                        .child(collapse_action),
                ),
        )
        .into_any_element()
}

fn expanded_body(
    settings: Option<AnyElement>,
    chat: &Entity<ChatView>,
    reply: &mut PillReply,
    window: &mut Window,
    cx: &mut App,
) -> AnyElement {
    if let Some(settings) = settings {
        return ui_kit::screen_enter("screen-settings", settings, cx);
    }

    reply.acknowledge(chat.read(cx));
    if gpui_kit::component::WindowExt::has_active_dialog(window, cx) {
        chat.clone()
            .cached(gpui_kit::StyleRefinement::default().size_full().min_h_0())
            .into_any_element()
    } else {
        chat.clone().into_any_element()
    }
}

fn collapsed_pill(open: Button, cue: Option<ReplyCue>, cx: &App) -> gpui_kit::Div {
    let metrics = UiMetrics::read(cx);
    let (label, badge) = match cue {
        None => ("Open Halfstep", None),
        Some(ReplyCue::Running) => (
            "Open Halfstep, reply in progress",
            Some(assets::IconName::CircleEllipsis),
        ),
        Some(ReplyCue::Finished) => (
            "Open Halfstep, reply finished",
            Some(assets::IconName::CircleCheck),
        ),
        Some(ReplyCue::Failed) => (
            "Open Halfstep, reply failed",
            Some(assets::IconName::CircleAlert),
        ),
    };
    let logo = div()
        .debug_selector(|| "pill-logo".to_owned())
        .relative()
        .size(metrics.text(18.))
        .flex_shrink_0()
        .child(
            Icon::default()
                .path(app_assets::BRAND_MARK)
                .text_color(cx.theme().primary)
                .size(metrics.text(18.)),
        )
        .when_some(badge, |logo, glyph| {
            let color = if cue == Some(ReplyCue::Failed) {
                cx.theme().danger
            } else {
                cx.theme().foreground
            };
            logo.child(
                h_flex()
                    .debug_selector(|| "pill-badge".to_owned())
                    .absolute()
                    .right(-metrics.text(5.))
                    .bottom(-metrics.text(5.))
                    .size(metrics.text(14.))
                    .justify_center()
                    .rounded_full()
                    .bg(cx.theme().background)
                    .child(Icon::new(glyph).text_color(color).size(metrics.text(12.))),
            )
        });

    h_flex()
        .size_full()
        .px(metrics.text(4.))
        .child(
            h_flex()
                .debug_selector(|| "pill-grip".to_owned())
                .w(metrics.text(20.))
                .h_full()
                .flex_shrink_0()
                .justify_center()
                .cursor_move()
                .on_mouse_down(MouseButton::Left, |_, window, _| {
                    window.start_window_move();
                })
                .child(
                    Icon::new(assets::IconName::GripVertical)
                        .text_color(cx.theme().muted_foreground)
                        .size(metrics.text(14.)),
                ),
        )
        .child(
            h_flex()
                .debug_selector(|| "pill-open".to_owned())
                .flex_1()
                .h_full()
                .child(
                    open.custom(ButtonCustomVariant::new(cx))
                        .focus_ring(false)
                        .small()
                        .size_full()
                        .accessibility_id("pill.open")
                        .accessibility_label(label)
                        .child(logo),
                ),
        )
}

fn effective_opacity(opacity: u8, requires_opaque: bool) -> f64 {
    if requires_opaque {
        1.
    } else {
        f64::from(opacity) / 100.
    }
}

fn native_appearance(appearance: Appearance) -> PanelAppearance {
    match appearance {
        Appearance::System => PanelAppearance::System,
        Appearance::Light => PanelAppearance::Light,
        Appearance::Dark => PanelAppearance::Dark,
    }
}

impl Render for Halfstep {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let metrics = UiMetrics::read(cx);
        let collapsed = self.panel_layout.is_collapsed();
        let background_alpha = match (
            !self.uses_translucency() || metrics.increase_contrast,
            collapsed,
            cx.theme().is_dark(),
        ) {
            (true, _, _) => 1.,
            (false, true, true) => 0.45,
            (false, true, false) => 0.35,
            (false, false, true) => 0.72,
            (false, false, false) => 0.60,
        };
        let corner_radius = if collapsed {
            window.bounds().size.height / 2.
        } else {
            px(PANEL_CORNER_RADIUS)
        };
        let hairline = collapsed && self.panel_material == Some(PanelMaterial::Vibrancy);

        v_flex()
            .id("halfstep")
            .key_context("Halfstep")
            .size_full()
            .rounded(corner_radius)
            .bg(cx.theme().background.opacity(background_alpha))
            .when(hairline, |this| {
                this.border(px(0.5))
                    .border_color(ui_kit::veil(0.16, 0.10, cx))
            })
            .text_color(cx.theme().foreground)
            .line_height(px(metrics.body_line_height))
            .on_action(cx.listener(|this, _: &SendMessage, window, cx| {
                this.chat
                    .update(cx, |chat, cx| chat.submit(ChordRole::Primary, window, cx))
            }))
            .on_action(cx.listener(|this, _: &SendAlternate, window, cx| {
                this.chat
                    .update(cx, |chat, cx| chat.submit(ChordRole::Alternate, window, cx))
            }))
            .on_action(
                cx.listener(|this, _: &Stop, _, cx| this.chat.update(cx, |chat, cx| chat.stop(cx))),
            )
            .on_action(cx.listener(|this, _: &Hide, window, cx| this.collapse(window, cx)))
            .on_action(cx.listener(|this, _: &ShowSettings, window, cx| {
                if this.settings_open && !this.panel_layout.is_collapsed() {
                    this.close_settings(window, cx);
                } else {
                    this.open_settings(None, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NewConversation, window, cx| {
                this.close_settings(window, cx);
                this.chat
                    .update(cx, |chat, cx| chat.new_conversation(window, cx));
            }))
            .on_action(cx.listener(|this, _: &ToggleConversations, window, cx| {
                this.close_settings(window, cx);
                this.chat
                    .update(cx, |chat, cx| chat.toggle_history(window, cx));
            }))
            .on_key_down(
                cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if this.settings_open
                        && event.keystroke.key == "escape"
                        && !event.keystroke.modifiers.modified()
                    {
                        this.close_settings(window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .child(tooltips::overlay(window, cx))
            .when(self.panel_layout.is_collapsed(), |this| {
                this.child(self.render_pill(cx))
            })
            .when(!self.panel_layout.is_collapsed(), |this| {
                this.child(self.render_header(cx))
                    .when(self.quitting, |this| {
                        this.child(div().p(metrics.spacing(20.)).child("Saving and closing…"))
                    })
                    .when(!self.quitting, |this| {
                        this.child(expanded_body(
                            self.settings_open
                                .then(|| self.settings_view.clone().into_any_element()),
                            &self.chat,
                            &mut self.pill_reply,
                            window,
                            cx,
                        ))
                    })
            })
            .when_some(
                (!self.panel_layout.is_collapsed())
                    .then_some(self.quit_error.as_ref())
                    .flatten(),
                |this, error| {
                    this.child(
                        v_flex()
                            .id("quit-error")
                            .role(gpui_kit::Role::Alert)
                            .items_start()
                            .gap(metrics.spacing(8.))
                            .px(metrics.spacing(16.))
                            .pb(metrics.spacing(12.))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().danger)
                                    .child(error.clone()),
                            )
                            .child(
                                h_flex()
                                    .gap(metrics.spacing(8.))
                                    .child(
                                        Button::new("quit-without-saving")
                                            .outline()
                                            .small()
                                            .label("Quit without saving")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.quit(true, window, cx)
                                            })),
                                    )
                                    .child(
                                        Button::new("dismiss-quit-error")
                                            .ghost()
                                            .small()
                                            .label("Keep working")
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.quit_error = None;
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                },
            )
            .when_some(
                (!self.panel_layout.is_collapsed())
                    .then(|| self.errors.shown())
                    .flatten(),
                |this, error| {
                    this.child(
                        h_flex()
                            .id("panel-error")
                            .role(gpui_kit::Role::Alert)
                            .items_start()
                            .gap(metrics.spacing(8.))
                            .px(metrics.spacing(16.))
                            .pb(metrics.spacing(12.))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .text_xs()
                                    .text_color(cx.theme().danger)
                                    .child(ui_kit::sentence(&error.message())),
                            )
                            .child(
                                icon_button(
                                    "dismiss-panel-error",
                                    assets::IconName::Close,
                                    "Dismiss",
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        this.errors.dismiss();
                                        cx.notify();
                                    },
                                )),
                            ),
                    )
                },
            )
            .when(self.settings.standard_pointer, |this| {
                this.child(
                    gpui_kit::canvas(
                        |_, _, _| {},
                        |_, _, window, _| window.set_window_cursor_style(CursorStyle::Arrow),
                    )
                    .absolute()
                    .size_full(),
                )
            })
    }
}

fn with_main_window(
    cx: &mut App,
    update: impl FnOnce(&mut Halfstep, &mut Window, &mut Context<Halfstep>),
) {
    let Some(desktop) = cx.try_global::<Desktop>() else {
        return;
    };
    let view = desktop.0.clone();
    if let Some(window) = cx.windows().first().copied() {
        let _ = window.update(cx, |_, window, cx| {
            view.update(cx, |view, cx| update(view, window, cx))
        });
    }
}

fn show(cx: &mut App) {
    with_main_window(cx, |view, window, cx| view.reveal(window, cx));
}

struct InstanceState(Option<halfstep_macos::InstanceGuard>);

impl gpui_kit::Global for InstanceState {}

fn main() {
    diagnostics::init();

    let instance = match halfstep_macos::InstanceGuard::acquire_for_user() {
        Ok(Some(instance)) => instance,
        Ok(None) => {
            halfstep_macos::request_existing_instance_open();

            return;
        }
        Err(error) => {
            tracing::error!(target: "halfstep::diagnostics", os_error = error.raw_os_error(), "instance lock failed");
            halfstep_macos::show_startup_error(
                "Halfstep could not access its application data. Check that your home folder is available and writable, then try again.",
            );

            return;
        }
    };
    let mut instance = Some(instance);
    let Ok(settings_store) = SettingsStore::for_user() else {
        tracing::error!(target: "halfstep::diagnostics", "settings location unavailable");
        halfstep_macos::show_startup_error(
            "Halfstep could not access its application data. Check that your home folder is available and writable, then try again.",
        );

        return;
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(target: "halfstep::diagnostics", os_error = error.raw_os_error(), "background runtime startup failed");
            halfstep_macos::show_startup_error(
                "Halfstep could not start its background tasks. Close other applications and try again, or restart your Mac.",
            );

            return;
        }
    };
    let connections = {
        let _entered = runtime.enter();
        match Connections::new() {
            Ok(connections) => connections,
            Err(_) => {
                tracing::error!(target: "halfstep::diagnostics", "provider connections startup failed");
                halfstep_macos::show_startup_error(
                    "Halfstep could not prepare its provider connections. Quit and try again. If the problem continues, reinstall Halfstep.",
                );

                return;
            }
        }
    };
    let runtime_handle = runtime.handle().clone();
    let app = application()
        .with_windowing(WindowingRequest::Headless)
        .with_assets(app_assets::AppAssets);
    app.on_reopen(show);
    app.run(move |cx| {
        gpui_kit::init(cx);
        gpui_kit::base::set_popups_beyond_window(false, cx);
        cx.bind_keys([
            KeyBinding::new("cmd-h", Hide, None),
            KeyBinding::new("cmd-,", ShowSettings, None),
            KeyBinding::new("cmd-.", Stop, Some("Halfstep")),
            KeyBinding::new("cmd-n", NewConversation, Some("Halfstep")),
            KeyBinding::new("cmd-y", ToggleConversations, Some("Halfstep")),
        ]);
        cx.bind_keys(composer_bindings());
        cx.on_action(|_: &Quit, cx| {
            with_main_window(cx, |view, window, cx| view.request_quit(window, cx))
        });
        cx.on_action(|_: &Hide, cx| {
            with_main_window(cx, |view, window, cx| view.collapse(window, cx))
        });
        cx.on_action(|_: &Show, cx| show(cx));
        cx.on_action(|_: &ShowSettings, cx| {
            with_main_window(cx, |view, window, cx| view.open_settings(None, window, cx))
        });
        cx.set_menus([Menu::new("Halfstep").items([
            MenuItem::action("Open Halfstep", Show),
            MenuItem::action("Settings…", ShowSettings),
            MenuItem::separator(),
            MenuItem::action("Collapse Halfstep", Hide),
            MenuItem::action("Quit Halfstep", Quit),
        ])]);

        let opening = open_window(
            WindowOptions {
                kind: WindowKind::PopUp,
                window_background: WindowBackgroundAppearance::Transparent,
                focus: false,
                window_bounds: Some(WindowBounds::centered(
                    None,
                    size(px(PANEL_WIDTH), px(PANEL_HEIGHT)),
                    cx,
                )),
                window_min_size: Some(size(px(440.), px(460.))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Halfstep".into()),
                    appears_transparent: true,
                    ..Default::default()
                }),
                is_minimizable: false,
                app_owns_titlebar_drag: true,
                app_id: Some("dev.exsesx.halfstep".to_owned()),
                ..Default::default()
            },
            cx,
            move |window, cx| {
                window.set_window_title("Halfstep");
                window.on_window_should_close(cx, |window, cx| {
                    if let Some(desktop) = cx.try_global::<Desktop>() {
                        let view = desktop.0.clone();
                        view.update(cx, |view, cx| view.collapse(window, cx));
                    }

                    false
                });
                cx.new(|cx| Halfstep::new(connections, runtime_handle, settings_store, window, cx))
            },
        );

        cx.spawn(async move |cx| {
            let Ok((window, view)) = opening.await else {
                tracing::error!(target: "halfstep::diagnostics", "main window startup failed");
                halfstep_macos::show_startup_error(
                    "Halfstep could not open its panel. Quit and try again, or restart your Mac.",
                );
                cx.update(|cx| cx.quit());

                return;
            };

            let result = window.update(cx, |_, window, cx| {
                gpui_kit::base::Root::update(window, cx, |root, _, cx| {
                    root.style().background = Some(transparent_black().into());
                    cx.notify();
                });
            });

            if let Err(error) = result {
                view.update(cx, |view, cx| {
                    view.errors.show(PanelError::Shell(format!(
                        "Could not prepare the panel surface: {error}"
                    )));
                    cx.notify();
                });
            }

            cx.update(|cx| {
                cx.set_global(Desktop(view));
                if let Some(guard) = instance.as_mut() {
                    guard.mark_ready();
                }
                cx.set_global(InstanceState(instance));
            });
        })
        .detach();
    });
    runtime.shutdown_timeout(std::time::Duration::from_secs(1));
}

#[cfg(test)]
mod tests {
    use gpui_kit::component::Rope;
    use gpui_kit::component::highlighter::{HighlightTheme, LanguageRegistry, SyntaxHighlighter};
    use gpui_kit::component::input::{Enter, ToggleCodeActions};
    use gpui_kit::{
        ClickEvent, KeyBinding, KeyContext, Keymap, Keystroke, MouseClickEvent, MouseDownEvent,
        MouseUpEvent, point, px,
    };

    use super::{
        PillPointerState, SendAlternate, SendMessage, Stop, composer_bindings, too_long_to_quit,
    };
    use crate::composer_keys::{Chord, ChordRole, chord_role};
    use crate::settings::SendMode;

    #[tokio::test]
    async fn committed_quit_does_not_wait_forever_for_a_stalled_engine() {
        let stop = super::stop_for_committed_quit(std::future::pending());

        tokio::time::timeout(std::time::Duration::from_secs(6), stop)
            .await
            .expect("committed quit must stop waiting after five seconds");
    }

    #[tokio::test]
    async fn quit_reports_a_stalled_engine_as_a_failed_save() {
        let stop = super::stop_engine_in_time(std::future::pending());

        let stopped = tokio::time::timeout(std::time::Duration::from_secs(6), stop)
            .await
            .expect("quit must stop waiting after five seconds");

        assert!(matches!(stopped, Err(halfstep_core::ChatError::Closed)));
    }

    #[tokio::test]
    async fn committed_quit_accepts_a_finished_or_failed_engine_without_waiting() {
        let stop = async {
            super::stop_for_committed_quit(async { Ok(()) }).await;
            super::stop_for_committed_quit(async { Err(halfstep_core::ChatError::Closed) }).await;
        };

        tokio::time::timeout(std::time::Duration::from_millis(100), stop)
            .await
            .expect("a finished engine must not consume the shutdown deadline");
    }

    fn pill_mouse_click() -> ClickEvent {
        let position = point(px(20.), px(15.));

        ClickEvent::Mouse(MouseClickEvent {
            down: MouseDownEvent {
                position,
                ..Default::default()
            },
            up: MouseUpEvent {
                position,
                ..Default::default()
            },
        })
    }

    #[test]
    fn quit_names_the_edit_too_long_to_save() {
        let instructions = too_long_to_quit(true, Some("Trip")).expect("instructions block quit");
        let context = too_long_to_quit(false, Some("Trip")).expect("context blocks quit");

        assert!(
            instructions.starts_with("Instructions are over 32 KB"),
            "{instructions}"
        );
        assert!(context.contains("“Trip”"), "{context}");
        assert_eq!(too_long_to_quit(false, None), None);
    }

    #[test]
    fn pill_window_drag_is_not_a_click_when_local_pointer_stays_still() {
        let origin = point(px(100.), px(100.));
        let position = point(px(20.), px(15.));
        let mut pointer = PillPointerState::default();
        pointer.begin(origin, position);

        let moved = origin + point(px(80.), px(30.));

        assert!(!pointer.finish_click(&pill_mouse_click(), moved));
    }

    #[test]
    fn dragging_the_logo_starts_one_window_move_after_the_threshold() {
        let mut pointer = PillPointerState::default();
        pointer.begin(point(px(10.), px(10.)), point(px(30.), px(20.)));

        assert!(!pointer.begin_window_move(point(px(31.), px(20.))));
        assert!(pointer.begin_window_move(point(px(36.), px(20.))));
        assert!(!pointer.begin_window_move(point(px(50.), px(24.))));
        assert!(!pointer.finish_click(&pill_mouse_click(), point(px(10.), px(10.))));
    }

    #[test]
    fn pill_drag_latches_out_and_back_but_next_click_and_keyboard_can_open() {
        let origin = point(px(100.), px(100.));
        let position = point(px(20.), px(15.));
        let mut pointer = PillPointerState::default();
        pointer.begin(origin, position);

        pointer.observe_window_origin(origin + point(px(40.), px(0.)));
        pointer.observe_window_origin(origin);

        assert!(!pointer.finish_click(&pill_mouse_click(), origin));

        pointer.begin(origin, position);

        assert!(pointer.finish_click(&pill_mouse_click(), origin));

        pointer.begin(origin, position);
        pointer.observe_window_origin(origin + point(px(40.), px(0.)));

        assert!(pointer.finish_click(&ClickEvent::default(), origin));

        pointer.begin(origin, position);
        let moved = origin + point(px(40.), px(0.));
        pointer.observe_window_origin(moved);
        // AppKit may consume the drag's mouse-up, leaving the press active.
        pointer.begin(moved, position);

        assert!(pointer.finish_click(&pill_mouse_click(), moved));
    }

    #[test]
    fn configured_languages_produce_colored_syntax_tokens() {
        let samples = [
            ("rust", "fn main() { let answer = 42; }"),
            ("typescript", "const answer: number = 42;"),
            ("tsx", "const view = <Button enabled={true} />;"),
            ("javascript", "const answer = 42;"),
            ("python", "def answer():\n    return 42"),
            ("go", "package main\nfunc main() { println(42) }"),
            ("bash", "echo \"hello\""),
            ("json", "{\"answer\": 42}"),
        ];

        for (language, code) in samples {
            assert!(
                LanguageRegistry::singleton().language(language).is_some(),
                "{language} must be registered"
            );
            let mut highlighter = SyntaxHighlighter::new(language);
            assert!(highlighter.update(None, &Rope::from_str(code), None));
            let styles =
                highlighter.styles(&(0..code.len()), HighlightTheme::default_light().as_ref());

            assert!(
                styles.iter().any(|(_, style)| style.color.is_some()),
                "{language} must have real token colors"
            );
        }
    }

    fn keymap() -> Keymap {
        let mut keymap = Keymap::default();
        keymap.add_bindings([
            KeyBinding::new(
                "cmd-enter",
                Enter {
                    secondary: true,
                    shift: false,
                },
                Some("Input"),
            ),
            KeyBinding::new("cmd-.", ToggleCodeActions, Some("Input")),
            KeyBinding::new(
                "enter",
                Enter {
                    secondary: false,
                    shift: false,
                },
                Some("Input"),
            ),
            KeyBinding::new(
                "shift-enter",
                Enter {
                    secondary: false,
                    shift: true,
                },
                Some("Input"),
            ),
        ]);
        keymap.add_bindings(composer_bindings());

        keymap
    }

    #[test]
    fn return_chords_dispatch_the_role_the_pure_mapping_gives_them() {
        let keymap = keymap();

        for (send, mode) in [
            (SendMode::CommandEnter, "SendOnCommand"),
            (SendMode::Enter, "SendOnEnter"),
        ] {
            let contexts = [
                KeyContext::parse("Halfstep").expect("app context"),
                KeyContext::parse(mode).expect("mode context"),
                KeyContext::parse("Input").expect("input context"),
            ];

            for chord in Chord::ALL {
                let (bound, _) = keymap.bindings_for_input(
                    &[Keystroke::parse(chord.keystroke()).expect("chord")],
                    &contexts,
                );
                let action = bound.first().map(|binding| binding.action());
                let sends = action.is_some_and(|action| action.partial_eq(&SendMessage));
                let alternates = action.is_some_and(|action| action.partial_eq(&SendAlternate));

                match chord_role(send, chord) {
                    ChordRole::Primary => assert!(sends, "{mode} {chord:?}"),
                    ChordRole::Alternate => assert!(alternates, "{mode} {chord:?}"),
                    ChordRole::Newline => assert!(
                        !sends && !alternates,
                        "{mode} {chord:?} must stay with the input"
                    ),
                }
            }

            let (stop, _) = keymap
                .bindings_for_input(&[Keystroke::parse("cmd-.").expect("shortcut")], &contexts);
            assert!(stop[0].action().partial_eq(&Stop));
        }

        let contexts = [
            KeyContext::parse("Halfstep").expect("app context"),
            KeyContext::parse("SendOnEnter").expect("mode context"),
            KeyContext::parse("Input").expect("input context"),
        ];
        let (newline, _) = keymap.bindings_for_input(
            &[Keystroke::parse("shift-enter").expect("newline shortcut")],
            &contexts,
        );
        assert!(newline[0].action().partial_eq(&Enter {
            secondary: false,
            shift: true
        }));

        let contexts = [KeyContext::parse("Input").expect("input context")];
        let (outside, _) = keymap.bindings_for_input(
            &[Keystroke::parse("cmd-enter").expect("shortcut")],
            &contexts,
        );
        assert!(outside[0].action().partial_eq(&Enter {
            secondary: true,
            shift: false
        }));
    }
}

#[cfg(test)]
mod header_layout_tests {
    use super::{UiMetrics, icon_button, panel_header};
    use crate::settings::Density;
    use gpui_kit::component::{Theme, v_flex};
    use gpui_kit::{
        Bounds, Context, FontWeight, Pixels, Render, TestAppContext, VisualTestContext, Window,
        assets, div, prelude::*, px, size,
    };

    struct HeaderHarness {
        title: Option<&'static str>,
        content_height: Pixels,
        surrounding_font_size: Pixels,
    }

    impl Render for HeaderHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let primary = if self.title.is_none() {
                icon_button("settings", assets::IconName::Settings2, "Settings").into_any_element()
            } else {
                icon_button("done", assets::IconName::MessageSquare, "Back").into_any_element()
            };

            v_flex()
                .size_full()
                .text_size(self.surrounding_font_size)
                .line_height(self.surrounding_font_size * 2.)
                .font_weight(FontWeight::BOLD)
                .child(panel_header(
                    self.title,
                    [
                        primary,
                        icon_button("collapse", assets::IconName::Minus, "Collapse")
                            .into_any_element(),
                    ],
                    cx,
                ))
                .child(
                    v_flex()
                        .id("scrolling-content")
                        .debug_selector(|| "header-test-viewport".to_owned())
                        .flex_1()
                        .min_h_0()
                        .overflow_y_scroll()
                        .child(
                            div()
                                .debug_selector(|| "header-test-content".to_owned())
                                .h(self.content_height)
                                .flex_shrink_0(),
                        ),
                )
        }
    }

    fn bounds(cx: &mut VisualTestContext, selector: &'static str) -> Bounds<Pixels> {
        cx.debug_bounds(selector).expect("header element laid out")
    }

    #[gpui::test]
    fn header_geometry_stays_fixed_across_screens_and_overflow(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);

        for density in [Density::Comfortable, Density::Compact] {
            for body_font_size in [14., 32.] {
                cx.update(|cx| {
                    cx.set_global(UiMetrics {
                        density,
                        body_font_size,
                        ..UiMetrics::default()
                    });
                    Theme::update(cx, |theme| theme.font_size = px(body_font_size));
                });
                let (window, view) =
                    crate::test_support::open_window(cx, Some(size(px(440.), px(460.))), |_, _| {
                        HeaderHarness {
                            title: None,
                            content_height: px(80.),
                            surrounding_font_size: px(14.),
                        }
                    });
                let mut window_cx = VisualTestContext::from_window(window, cx);
                window_cx.update(|window, cx| window.draw(cx).clear(cx));
                let header = bounds(&mut window_cx, "panel-header");
                let logo = bounds(&mut window_cx, "panel-header-logo");
                assert!(
                    window_cx.debug_bounds("panel-header-title").is_none(),
                    "the conversation header shows only the mark"
                );
                let primary = bounds(&mut window_cx, "panel-header-primary");
                let collapse = bounds(&mut window_cx, "panel-header-collapse");
                let actions = bounds(&mut window_cx, "panel-header-actions");
                let action_gap = collapse.left() - primary.right();
                let scale = body_font_size / 14.;
                assert!(
                    (px(4. * scale).round()..=px(6. * scale).round()).contains(&action_gap),
                    "rendered header controls must remain closely spaced: {action_gap:?}"
                );

                let mut title: Option<Bounds<Pixels>> = None;
                for (screen, ambient_size) in [("Settings", 22.), ("Connections", 12.)] {
                    window_cx.update(|_, cx| {
                        view.update(cx, |view, cx| {
                            view.title = Some(screen);
                            view.content_height = px(2000.);
                            view.surrounding_font_size = px(ambient_size);
                            cx.notify();
                        });
                    });
                    window_cx.update(|window, cx| window.draw(cx).clear(cx));

                    assert_eq!(bounds(&mut window_cx, "panel-header"), header);
                    assert_eq!(bounds(&mut window_cx, "panel-header-logo"), logo);
                    assert_eq!(bounds(&mut window_cx, "panel-header-primary"), primary);
                    assert_eq!(bounds(&mut window_cx, "panel-header-collapse"), collapse);
                    assert_eq!(bounds(&mut window_cx, "panel-header-actions"), actions);
                    let next_title = bounds(&mut window_cx, "panel-header-title");
                    assert!(
                        next_title.left() > logo.right(),
                        "the title follows the mark"
                    );
                    if let Some(title) = title {
                        assert_eq!(next_title.origin, title.origin);
                        assert_eq!(next_title.size.height, title.size.height);
                    }
                    title = Some(next_title);
                    assert!(
                        bounds(&mut window_cx, "header-test-content").size.height
                            > bounds(&mut window_cx, "header-test-viewport").size.height
                    );
                }
            }
        }
    }
}

#[cfg(test)]
mod pill_layout_tests {
    use super::{ReplyCue, UiMetrics, collapsed_pill};
    use gpui_kit::component::button::Button;
    use gpui_kit::{
        Context, Render, TestAppContext, VisualTestContext, Window, prelude::*, px, size,
    };
    use halfstep_macos::PanelSize;

    #[derive(Default)]
    struct PillHarness {
        cue: Option<ReplyCue>,
        opens: usize,
    }

    impl Render for PillHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let open = Button::new("expand-overlay")
                .on_click(cx.listener(|this, _, _, _| this.opens += 1));
            collapsed_pill(open, self.cue, cx)
        }
    }

    #[gpui::test]
    fn collapsed_pill_fits_grip_and_logo_inside_the_scaled_overlay(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);

        for body_font_size in [14., 32.] {
            let metrics = UiMetrics {
                body_font_size,
                ..UiMetrics::default()
            };
            let scale = metrics.text_scale();
            let overlay = size(
                px(PanelSize::COLLAPSED.width as f32 * scale),
                px(PanelSize::COLLAPSED.height as f32 * scale),
            );
            cx.set_global(metrics);
            let (window, view) =
                crate::test_support::open_window(cx, Some(overlay), |_, _| PillHarness::default());
            let mut window_cx = VisualTestContext::from_window(window, cx);
            window_cx.update(|window, cx| window.draw(cx).clear(cx));

            let grip = window_cx.debug_bounds("pill-grip").expect("grip laid out");
            let open = window_cx.debug_bounds("pill-open").expect("open laid out");

            assert!(grip.left() > px(0.), "grip keeps an inset: {grip:?}");
            assert!(
                grip.right() <= open.left(),
                "grip and open must not overlap"
            );
            assert!(
                open.right() < overlay.width,
                "open action must fit inside the overlay: {open:?} in {overlay:?}"
            );
            // The window snaps fractional scaled sizes to device pixels.
            let full_height = overlay.height - px(1.)..=overlay.height + px(1.);
            assert!(
                full_height.contains(&grip.size.height),
                "grip fills height: {grip:?}"
            );
            assert!(
                full_height.contains(&open.size.height),
                "open fills height: {open:?}"
            );
            assert!(
                open.size.width >= px(36. * scale),
                "open action keeps a comfortable hit area: {open:?}"
            );
            let logo = window_cx.debug_bounds("pill-logo").expect("logo laid out");
            assert!(window_cx.debug_bounds("pill-badge").is_none());
            for cue in [ReplyCue::Running, ReplyCue::Finished, ReplyCue::Failed] {
                let before = window_cx.update(|window, cx| window.focused(cx));
                view.update(&mut window_cx, |view, cx| {
                    view.cue = Some(cue);
                    cx.notify();
                });
                window_cx.update(|window, cx| window.draw(cx).clear(cx));
                assert_eq!(window_cx.debug_bounds("pill-grip"), Some(grip));
                assert_eq!(window_cx.debug_bounds("pill-open"), Some(open));
                assert_eq!(window_cx.debug_bounds("pill-logo"), Some(logo));
                let badge = window_cx
                    .debug_bounds("pill-badge")
                    .expect("badge laid out");
                assert!(badge.left() < logo.right() && badge.right() > logo.right());
                assert!(badge.top() < logo.bottom() && badge.bottom() > logo.bottom());
                assert!(badge.right() < open.right() && badge.bottom() < open.bottom());
                assert_eq!(window_cx.update(|window, cx| window.focused(cx)), before);
                window_cx.simulate_click(badge.center(), Default::default());
            }
            assert_eq!(view.read_with(&window_cx, |view, _| view.opens), 3);
        }
    }
}
