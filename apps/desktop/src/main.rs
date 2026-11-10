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
mod settings;
mod shortcut_recorder;
mod text_preview;
mod tooltips;
mod ui_kit;

use appearance::UiMetrics;
use chat_view::{ChatEvent, ChatView};
use composer_keys::ChordRole;
use connections_view::{CatalogCache, ConnectionsEvent, ConnectionsView};
use gpui_kit::Focusable as _;
use gpui_kit::component::{
    ActiveTheme, Disableable, FocusableExt, Icon, Selectable, Sizable,
    button::{Button, ButtonCustomVariant, ButtonGroup, ButtonVariants},
    h_flex,
    input::{InputEvent, Textarea, TextareaState},
    menu::{DropdownMenu, PopupMenuItem},
    slider::{Slider, SliderEvent, SliderState},
    switch::Switch,
    tab::{Tab, TabBar},
    v_flex,
};
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, CursorStyle, Entity, FocusHandle, FontWeight, Global,
    KeyBinding, Menu, MenuItem, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, Point, Render,
    ScrollHandle, Task, TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds,
    WindowKind, WindowOptions, WindowingRequest, actions, application, assets, div, open_window,
    prelude::*, px, size, transparent_black,
};
use halfstep_core::{
    ChatError, DEFAULT_COMPACT_AT_PERCENT, MAX_COMPACT_AT_PERCENT, MAX_INSTRUCTIONS_BYTES,
    MIN_COMPACT_AT_PERCENT,
};
use halfstep_macos::{
    MenuBar, MenuBarAction, NativeShellError, PanelAppearance, PanelMaterial, PanelPresentation,
    PanelSize, WindowVisibility,
};
use halfstep_providers::Connections;
use panel::PanelLayout;
use settings::{
    Appearance, ComposerMode, Density, KeyLabels, MAX_OPACITY, MIN_OPACITY, SendMode, Settings,
    SettingsStore, SuggestionModel,
};
use shortcut_recorder::{ShortcutRecorder, ShortcutRecorderEvent};
use tokio::runtime::Handle;
use ui_kit::{caption, icon_button, segmented, setting_row, settings_section};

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

async fn stop_for_committed_quit(stop: impl Future<Output = Result<(), ChatError>>) {
    match tokio::time::timeout(STOP_ENGINE_FOR, stop).await {
        Ok(Ok(())) => {}
        Ok(Err(_)) => {
            tracing::warn!(target: "halfstep::diagnostics", "conversation saving failed during committed quit");
        }
        Err(_) => {
            tracing::warn!(target: "halfstep::diagnostics", "engine stop timed out during committed quit");
        }
    }
}

/// The version as the Settings footer names it, major and minor only.
fn short_version() -> String {
    let version = env!("CARGO_PKG_VERSION");
    let mut parts = version.split('.');

    match (parts.next(), parts.next()) {
        (Some(major), Some(minor)) => format!("{major}.{minor}"),
        _ => version.to_owned(),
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

    // Only while a suggestion shows; otherwise the editor keeps Tab and Escape.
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

/// The two global shortcuts Settings can assign.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GlobalShortcut {
    Toggle,
    AskScreen,
}

impl GlobalShortcut {
    const ALL: [Self; 2] = [Self::Toggle, Self::AskScreen];

    /// The recorder field's and Clear button's element ids.
    fn element_ids(self) -> (&'static str, &'static str) {
        match self {
            Self::Toggle => ("record-shortcut", "clear-shortcut"),
            Self::AskScreen => ("record-ask-screen-shortcut", "clear-ask-screen-shortcut"),
        }
    }

    /// The recorder's VoiceOver name.
    fn name(self) -> &'static str {
        match self {
            Self::Toggle => "Global shortcut",
            Self::AskScreen => "Ask about screen shortcut",
        }
    }

    /// The line under an idle recorder.
    fn caption(self, assigned: bool) -> &'static str {
        match (self, assigned) {
            (_, false) => "Not assigned. Nothing is registered by default.",
            (Self::Toggle, true) => "Click the field to record a different shortcut.",
            (Self::AskScreen, true) => "Halfstep's own windows are left out of the screenshot.",
        }
    }

    fn register(
        self,
        menu_bar: &mut MenuBar,
        shortcut: Option<&str>,
    ) -> Result<(), NativeShellError> {
        match self {
            Self::Toggle => menu_bar.set_toggle_shortcut(shortcut),
            Self::AskScreen => menu_bar.set_ask_about_screen_shortcut(shortcut),
        }
    }

    fn saved(self, settings: &Settings) -> Option<&String> {
        match self {
            Self::Toggle => settings.toggle_shortcut.as_ref(),
            Self::AskScreen => settings.ask_screen_shortcut.as_ref(),
        }
    }

    fn set(self, settings: &mut Settings, shortcut: Option<String>) {
        match self {
            Self::Toggle => settings.toggle_shortcut = shortcut,
            Self::AskScreen => settings.ask_screen_shortcut = shortcut,
        }
    }
}

struct Desktop(Entity<Halfstep>);
impl Global for Desktop {}

/// The tabs of the Settings screen, in order. Connections is the Providers tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SettingsTab {
    General,
    Chat,
    Shortcuts,
    Providers,
    Advanced,
}

impl SettingsTab {
    const ALL: [Self; 5] = [
        Self::General,
        Self::Chat,
        Self::Shortcuts,
        Self::Providers,
        Self::Advanced,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Chat => "Chat",
            Self::Shortcuts => "Shortcuts",
            Self::Providers => "Providers",
            Self::Advanced => "Advanced",
        }
    }

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|tab| *tab == self)
            .unwrap_or_default()
    }
}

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
    shortcut_recorder: Entity<ShortcutRecorder>,
    ask_screen_shortcut_recorder: Entity<ShortcutRecorder>,
    /// Both global shortcuts are unregistered while either recorder records.
    global_shortcuts_paused: bool,
    opacity_slider: Entity<SliderState>,
    /// The standing instructions, saved to `settings` on blur and on quit.
    instructions_input: Entity<TextareaState>,
    opacity_focus: FocusHandle,
    opacity_drag_start: Option<u8>,
    pill_pointer: Entity<PillPointerState>,
    settings: Settings,
    settings_store: Option<SettingsStore>,
    settings_error: Option<String>,
    /// Why the settings file was not saved; only saving sets or clears it.
    settings_save_error: Option<String>,
    shell_error: Option<String>,
    settings_open: bool,
    /// The Settings tab shown; kept while the app runs, so Settings reopens on it.
    settings_tab: SettingsTab,
    /// Which way the shown tab's content entered: sideways, toward the tab's place
    /// in the bar, when switching tabs; rising when Settings opens.
    settings_tab_enter: ui_kit::EnterFrom,
    /// The tab bar's scroll, read to show its overflow menu only when tabs overflow.
    settings_tabs_scroll: ScrollHandle,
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
}

impl Halfstep {
    fn new(
        connections: Connections,
        runtime: Handle,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let (settings_store, settings, settings_error) = match SettingsStore::for_user() {
            Ok(mut store) => match store.load() {
                Ok(loaded) => (Some(store), loaded.settings, loaded.problem),
                Err(error) => (
                    Some(store),
                    Settings::default(),
                    Some(format!(
                        "Could not read settings: {error}. Defaults are active until you quit."
                    )),
                ),
            },
            Err(error) => (
                None,
                Settings::default(),
                Some(format!("Settings unavailable: {error}")),
            ),
        };
        cx.set_global(UiMetrics {
            density: settings.density,
            key_labels: settings.key_labels,
            ..UiMetrics::default()
        });
        appearance::apply(settings.appearance, window, cx);
        let chat = cx.new(|cx| {
            ChatView::new(
                settings_store.as_ref().map(SettingsStore::history_path),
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
                settings_store
                    .as_ref()
                    .map(|store| CatalogCache::new(store.catalog_cache_path())),
                window,
                cx,
            )
        });
        cx.subscribe_in(&chat, window, |this, _, event, window, cx| match event {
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
            if let Some(Err(_)) = this.settings_store.as_ref().and_then(SettingsStore::write_queued)
            {
                tracing::warn!(target: "halfstep::diagnostics", "settings saving failed during quit");
            }
            this.connections_view.read(cx).write_queued_catalogs();
            if !this.shutdown_finished {
                this.connections_view
                    .update(cx, |view, cx| view.cancel_pending(cx));
                let stop = this.chat.read(cx).stop_engine(true, cx);
                let connections = this.connections.clone();
                // GPUI invokes this body before its 200 ms async-hook deadline. The
                // committed OS quit must wait for independent Tokio/Keychain work.
                this.runtime
                    .block_on(shut_down(stop_for_committed_quit(stop), connections));
                this.shutdown_finished = true;
            }

            async {}
        })
        .detach();
        let [shortcut_recorder, ask_screen_shortcut_recorder] =
            GlobalShortcut::ALL.map(|shortcut| {
                let recorder = cx.new(|cx| {
                    ShortcutRecorder::new(shortcut.element_ids(), shortcut.name(), window, cx)
                });
                cx.subscribe_in(&recorder, window, move |this, _, event, window, cx| {
                    this.handle_shortcut_recorder(shortcut, event, window, cx);
                })
                .detach();

                recorder
            });
        let opacity_slider = cx.new(|_| {
            SliderState::new()
                .min(f32::from(MIN_OPACITY))
                .max(f32::from(MAX_OPACITY))
                .step(1.)
                .default_value(f32::from(settings.opacity))
        });
        cx.subscribe_in(
            &opacity_slider,
            window,
            |this, _, event, window, cx| match event {
                SliderEvent::Change(value) => {
                    this.opacity_drag_start.get_or_insert(this.settings.opacity);
                    this.preview_opacity(value.end().round() as u8, window, cx);
                }
                SliderEvent::Release(value) => {
                    this.preview_opacity(value.end().round() as u8, window, cx);
                    if let Some(initial) = this.opacity_drag_start.take()
                        && initial != this.settings.opacity
                    {
                        this.persist_settings(cx);
                    }
                }
            },
        )
        .detach();
        cx.observe_in(&opacity_slider, window, |this, slider, window, cx| {
            // Accessibility and keyboard changes notify without a drag/release event.
            if this.opacity_drag_start.is_none()
                && this.preview_opacity(slider.read(cx).value().end().round() as u8, window, cx)
            {
                this.persist_settings(cx);
            }
        })
        .detach();
        let mut shell_error =
            halfstep_macos::configure_panel(window, f64::from(settings.opacity) / 100.)
                .err()
                .map(|error| error.to_string());
        if let Err(error) = halfstep_macos::set_hidden_from_screen_sharing(
            window,
            settings.hide_from_screen_sharing,
        ) {
            shell_error = Some(error.to_string());
        }
        let panel_text_input = match halfstep_macos::PanelTextInput::install(window) {
            Ok(text_input) => Some(text_input),
            Err(error) => {
                shell_error = Some(format!("Typing setup unavailable: {error}"));

                None
            }
        };
        let panel_material = match halfstep_macos::install_panel_material(window) {
            Ok(material) => Some(material),
            Err(error) => {
                shell_error = Some(format!("Native material unavailable: {error}"));

                None
            }
        };
        if let Err(error) =
            halfstep_macos::set_panel_appearance(window, native_appearance(settings.appearance))
        {
            shell_error = Some(error.to_string());
        }
        cx.observe_window_appearance(window, |this, window, cx| {
            if this.settings.appearance == Appearance::System {
                appearance::apply(Appearance::System, window, cx);
            }
        })
        .detach();

        let instructions_input = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx)
                .auto_grow(3, 10)
                // Kit draws a placeholder without wrapping, so it breaks its own lines.
                .placeholder("For example: Never use em or en dashes.\nUse metric units.");
            state.set_value(settings.instructions.clone(), window, cx);

            state
        });
        cx.subscribe_in(&instructions_input, window, |this, _, event, _, cx| {
            if let InputEvent::Blur = event {
                this.commit_instructions(cx);
            }
        })
        .detach();

        // Keep the bounds observer in its own entity: bounds_changed is also
        // called while Halfstep itself is being updated during collapse/reveal.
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
            shortcut_recorder,
            ask_screen_shortcut_recorder,
            global_shortcuts_paused: false,
            opacity_slider,
            instructions_input,
            opacity_focus: cx.focus_handle(),
            opacity_drag_start: None,
            pill_pointer,
            settings,
            settings_store,
            settings_error,
            settings_save_error: None,
            shell_error,
            settings_open: false,
            settings_tab: SettingsTab::General,
            settings_tab_enter: ui_kit::EnterFrom::Below,
            settings_tabs_scroll: ScrollHandle::new(),
            key_task: None,
            menu_bar: None,
            menu_task: None,
            panel_layout: PanelLayout::default(),
            panel_material,
            _panel_text_input: panel_text_input,
            reduced_transparency: true,
        };
        view.sync_shortcut_recorders(cx);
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
                    self.settings_error =
                        Some(format!("Could not enable global shortcut: {error}"));
                }
                if let Err(error) = menu_bar
                    .set_ask_about_screen_shortcut(self.settings.ask_screen_shortcut.as_deref())
                {
                    self.settings_error =
                        Some(format!("Could not enable the screen shortcut: {error}"));
                }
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
            Err(error) => self.shell_error = Some(format!("Menu bar unavailable: {error}")),
        }
    }

    fn reveal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.expand(window, cx) {
            return;
        }
        // Key, not active: activating Halfstep would hand it the menu bar, which then
        // shows only the Apple menu in place of the frontmost app's menus. The
        // nonactivating panel takes keystrokes while that app stays active.
        if let Err(error) = halfstep_macos::show_panel_without_activation(window) {
            self.shell_error = Some(error.to_string());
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
            self.shell_error = Some(error.to_string());

            return;
        }

        self.key_task = Some(cx.spawn_in(window, async move |view, cx| {
            for delay in KEY_RECHECK_DELAYS {
                cx.background_executor().timer(delay).await;
                let still_open = view.update_in(cx, |this, window, _| {
                    if this.panel_layout.is_collapsed() {
                        return false;
                    }
                    // A failed native call already reported itself on reveal.
                    let _ = halfstep_macos::make_panel_key(window);

                    true
                });
                if !matches!(still_open, Ok(true)) {
                    break;
                }
            }
        }));
    }

    /// Captures the display under the pointer and asks about it in the open
    /// conversation. The panel shows the reply without taking focus from the
    /// app in front.
    fn ask_about_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Read before the panel moves: the pointer is where the user is working.
        let display_id = halfstep_macos::display_under_pointer();
        self.settings_open = false;
        // Send nothing the user could not see answered.
        if !self.expand(window, cx) {
            return;
        }
        if let Err(error) = halfstep_macos::show_panel_without_activation(window) {
            self.shell_error = Some(error.to_string());
            cx.notify();

            return;
        }
        self.chat
            .update(cx, |chat, cx| chat.ask_about_screen(display_id, cx));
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
                self.shell_error = Some(error.to_string());
                cx.notify();

                return false;
            }
            self.panel_layout = layout;
            self.scale_minimum_size(window, cx);
            // Native resizing occurs inside this window's update, so its reentrant
            // GPUI callback cannot update the borrowed window. Synchronize it here.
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
            self.shell_error = Some(error.to_string());
            cx.notify();

            return;
        }
        self.panel_layout = layout;
        window.bounds_changed(cx);
        window.blur(cx);
        // The pill takes no text: hand typing back to the field the user was in.
        if let Err(error) = halfstep_macos::release_panel_key(window) {
            self.shell_error = Some(error.to_string());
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
            self.shell_error = Some(error.to_string());
        }
    }

    fn shortcut_recorder(&self, shortcut: GlobalShortcut) -> &Entity<ShortcutRecorder> {
        match shortcut {
            GlobalShortcut::Toggle => &self.shortcut_recorder,
            GlobalShortcut::AskScreen => &self.ask_screen_shortcut_recorder,
        }
    }

    fn handle_shortcut_recorder(
        &mut self,
        shortcut: GlobalShortcut,
        event: &ShortcutRecorderEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Restore registrations before committing, so the native check sees
        // the other shortcut when it looks for a conflict.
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
        let recording = GlobalShortcut::ALL
            .iter()
            .any(|shortcut| self.shortcut_recorder(*shortcut).read(cx).is_recording());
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
                self.settings_error = Some(if recording {
                    format!("Could not pause global shortcuts for recording: {error}")
                } else {
                    format!("Could not restore a global shortcut: {error}")
                });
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
            Err(notice) => self
                .shortcut_recorder(shortcut)
                .update(cx, |recorder, cx| recorder.reject(notice, window, cx)),
        }
        self.sync_shortcut_recorders(cx);
    }

    fn sync_shortcut_recorders(&self, cx: &mut Context<Self>) {
        for shortcut in GlobalShortcut::ALL {
            let saved = shortcut.saved(&self.settings).cloned();
            let caption = shortcut.caption(saved.is_some());
            self.shortcut_recorder(shortcut)
                .update(cx, |recorder, cx| recorder.set_shortcut(saved, caption, cx));
        }
    }

    fn update_settings(&mut self, settings: Settings, window: &mut Window, cx: &mut Context<Self>) {
        if settings.opacity != self.settings.opacity
            && let Err(error) = halfstep_macos::set_panel_opacity(
                window,
                effective_opacity(settings.opacity, self.requires_opaque_window(cx)),
            )
        {
            self.settings_error = Some(error.to_string());
            cx.notify();

            return;
        }

        if settings.toggle_shortcut != self.settings.toggle_shortcut {
            let Some(menu_bar) = &mut self.menu_bar else {
                self.settings_error = Some(
                    "The menu bar must be available to register a global shortcut.".to_owned(),
                );
                cx.notify();

                return;
            };
            if let Err(error) = menu_bar.set_toggle_shortcut(settings.toggle_shortcut.as_deref()) {
                self.settings_error = Some(format!("Could not enable global shortcut: {error}"));
                cx.notify();

                return;
            }
            let needed = settings.toggle_shortcut.is_none();
            self.chat
                .update(cx, |chat, cx| chat.set_needs_toggle_shortcut(needed, cx));
        }

        if settings.ask_screen_shortcut != self.settings.ask_screen_shortcut {
            let Some(menu_bar) = &mut self.menu_bar else {
                self.settings_error = Some(
                    "The menu bar must be available to register a global shortcut.".to_owned(),
                );
                cx.notify();

                return;
            };
            if let Err(error) =
                menu_bar.set_ask_about_screen_shortcut(settings.ask_screen_shortcut.as_deref())
            {
                self.settings_error =
                    Some(format!("Could not enable the screen shortcut: {error}"));
                cx.notify();

                return;
            }
        }

        if settings.appearance != self.settings.appearance {
            if let Err(error) =
                halfstep_macos::set_panel_appearance(window, native_appearance(settings.appearance))
            {
                self.settings_error = Some(error.to_string());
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
            self.settings_error = Some(error.to_string());
            cx.notify();

            return;
        }
        if settings.instructions != self.settings.instructions {
            let text = settings.instructions.clone();
            self.chat
                .update(cx, |chat, cx| chat.set_instructions(text, cx));
        }
        self.settings = settings;
        self.persist_settings(cx);
    }

    /// Keeps the expanded panel's minimum size in step with the text size, which
    /// scales every control in it.
    fn scale_minimum_size(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let scale = f64::from(UiMetrics::read(cx).text_scale());
        if let Err(error) = halfstep_macos::set_expanded_panel_scale(window, scale) {
            self.shell_error = Some(error.to_string());
        }
    }

    fn refresh_accessibility(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match halfstep_macos::accessibility_preferences() {
            Ok(preferences) => {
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
                    self.shell_error = Some(error.to_string());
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
                        Err(error) => self.shell_error = Some(error.to_string()),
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
                self.reduced_transparency = true;
                self.shell_error = Some(error.to_string());
            }
        }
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
            self.settings_error = Some(error.to_string());
            self.opacity_slider.update(cx, |slider, cx| {
                slider.set_value(f32::from(self.settings.opacity), window, cx);
            });
            cx.notify();

            return false;
        }

        self.settings.opacity = opacity;
        cx.notify();

        true
    }

    /// Saves the instructions field when it differs from the saved instructions.
    fn commit_instructions(&mut self, cx: &mut Context<Self>) {
        let text = self.instructions_input.read(cx).value().trim().to_owned();
        let too_long = instructions_too_long();

        if text.len() > MAX_INSTRUCTIONS_BYTES {
            self.settings_error = Some(too_long);
            cx.notify();

            return;
        }
        if self.settings_error.as_ref() == Some(&too_long) {
            self.settings_error = None;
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
            self.instructions_input.read(cx).value().trim().len() > MAX_INSTRUCTIONS_BYTES;
        let context = self.chat.read(cx).chat_context_too_long(cx);

        too_long_to_quit(instructions, context.as_deref())
    }

    /// Queues the settings and writes them on a background thread; quitting writes
    /// any still waiting.
    fn persist_settings(&mut self, cx: &mut Context<Self>) {
        fn unsaved(error: &std::io::Error) -> String {
            format!("Could not save settings: {error}. Changes apply until you quit.")
        }

        let Some(store) = self.settings_store.clone() else {
            self.settings_save_error = Some(
                "Settings cannot be saved because the home directory is unavailable.".to_owned(),
            );
            cx.notify();

            return;
        };
        if let Err(error) = store.queue(&self.settings) {
            self.settings_save_error = Some(unsaved(&error));
            cx.notify();

            return;
        }

        cx.spawn(async move |view, cx| {
            let written = cx
                .background_spawn(async move { store.write_queued() })
                .await;
            // None: another task already wrote these settings and reports the result.
            let Some(written) = written else {
                return;
            };
            let _ = view.update(cx, |this, cx| {
                this.settings_save_error = written.err().map(|error| unsaved(&error));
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
        self.select_settings_tab(tab.unwrap_or(self.settings_tab), window, cx);
        if !was_open {
            self.settings_tab_enter = ui_kit::EnterFrom::Below;
        }
        self.reveal(window, cx);
    }

    fn select_settings_tab(
        &mut self,
        tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if tab == SettingsTab::Providers {
            self.connections_view
                .update(cx, |view, cx| view.refresh(window, cx));
        }
        self.settings_tab_enter =
            ui_kit::EnterFrom::between(self.settings_tab.index(), tab.index());
        self.settings_tab = tab;
        cx.notify();
    }

    /// Keeps a pending sign-in waiting on the browser; only its Cancel or quitting
    /// stops it.
    fn close_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_open = false;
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
        // Quitting from the menu bar or with Command-Q does not blur the field. While
        // an edit is too long to save, Instructions wait, so the limit row does not
        // replace another error; they are committed on the next blur or Quit.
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
            // The quit message says it instead of the limit rows a blur left.
            if self.settings_error == Some(instructions_too_long()) {
                self.settings_error = None;
            }
            self.chat
                .update(cx, |chat, cx| chat.clear_context_limit_error(cx));
            self.quit_error = Some(message);
            self.reveal(window, cx);

            return;
        }
        self.quitting = true;
        self.quit_error = None;
        let settings = self.settings_store.clone();
        let stop = self.chat.read(cx).stop_engine(discard, cx);
        let connections = self.connections.clone();
        let runtime = self.runtime.clone();
        self.quit_task = Some(cx.spawn_in(window, async move |view, cx| {
            // Settings first, while a failure can still keep Halfstep open; the
            // quit hook retries them when quitting without saving.
            let settings_saved = match settings {
                Some(store) => cx.background_spawn(async move { store.write_queued() }).await,
                None => None,
            };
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
                .spawn(shut_down(stop, connections))
                .await
                .unwrap_or(Err(ChatError::Closed));
            let _ = view.update_in(cx, |this, window, cx| match result {
                // A pending sign-in is cancelled only once quitting goes ahead, so
                // "Keep working" keeps it going.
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
                // The engine stays open with the unsaved text, so freeing space and
                // quitting again can still save it.
                Err(error) => {
                    this.quitting = false;
                    this.quit_error = Some(if matches!(&error, ChatError::Storage(failure) if failure.is_full()) {
                        format!(
                            "Could not save the conversation: {error}. Free up space and quit again, or quit without saving."
                        )
                    } else {
                        format!("Could not save before quitting: {error}. Quit without saving to close anyway.")
                    });
                    // Quitting from the menu bar leaves the panel collapsed, where
                    // the error would not show.
                    this.reveal(window, cx);
                }
            });
        }));
        cx.notify();
    }

    fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        // Settings names itself; otherwise the conversation's title, back button and
        // buttons share the row, so there is one bar instead of two.
        let chat = (!self.settings_open).then(|| self.chat.update(cx, |chat, cx| chat.header(cx)));
        // Settings' way back sits where the Settings button was, so a second click
        // in the same spot returns to the conversation.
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
                chat.back,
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

        collapsed_pill(open, cx)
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

    fn render_settings(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        // Like the text fields, the slider shows its ring only when Tab focused it.
        let opacity_ring =
            ui_kit::keyboard_focused("opacity-focus", &self.opacity_focus, window, cx);
        let instructions_ring = ui_kit::keyboard_focused(
            "instructions-focus",
            &self.instructions_input.focus_handle(cx),
            window,
            cx,
        );
        // Built first: the option lists below borrow `cx` until the tree is assembled.
        let density_options = [
            ("density-comfortable", "Comfortable", Density::Comfortable),
            ("density-compact", "Compact", Density::Compact),
        ]
        .into_iter()
        .map(|(id, label, density)| {
            Button::new(id)
                .outline()
                .with_size(metrics.control_size())
                .label(label)
                .selected(self.settings.density == density)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let mut settings = this.settings.clone();
                    settings.density = density;
                    this.update_settings(settings, window, cx);
                }))
        });
        let appearance_options = [
            ("theme-system", "System", Appearance::System),
            ("theme-light", "Light", Appearance::Light),
            ("theme-dark", "Dark", Appearance::Dark),
        ]
        .into_iter()
        .map(|(id, label, appearance)| {
            Button::new(id)
                .outline()
                .with_size(metrics.control_size())
                .label(label)
                .selected(self.settings.appearance == appearance)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let mut settings = this.settings.clone();
                    settings.appearance = appearance;
                    this.update_settings(settings, window, cx);
                }))
        });
        let composer_mode_options = [
            ("composer-mode-steer", "Steer", ComposerMode::Steer),
            ("composer-mode-queue", "Queue", ComposerMode::Queue),
        ]
        .into_iter()
        .map(|(id, label, mode)| {
            Button::new(id)
                .outline()
                .with_size(metrics.control_size())
                .label(label)
                .selected(self.settings.composer_mode == mode)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let mut settings = this.settings.clone();
                    settings.composer_mode = mode;
                    this.update_settings(settings, window, cx);
                }))
        });
        let key_label_options = [
            ("key-labels-symbols", "Symbols", KeyLabels::Symbols),
            ("key-labels-text", "Text", KeyLabels::Text),
        ]
        .into_iter()
        .map(|(id, label, key_labels)| {
            Button::new(id)
                .outline()
                .with_size(metrics.control_size())
                .label(label)
                .selected(self.settings.key_labels == key_labels)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let mut settings = this.settings.clone();
                    settings.key_labels = key_labels;
                    this.update_settings(settings, window, cx);
                }))
        });
        let opacity_control = h_flex()
            .w_full()
            .gap(metrics.spacing(12.))
            .child(
                div()
                    .id("opacity-control")
                    .flex_1()
                    .px(metrics.spacing(8.))
                    .py(metrics.spacing(4.))
                    .rounded_md()
                    .border_1()
                    .border_color(if opacity_ring {
                        cx.theme().ring
                    } else {
                        cx.theme().transparent
                    })
                    .track_focus(&self.opacity_focus)
                    .tab_index(0)
                    .capture_any_mouse_down(cx.listener(|this, _, window, cx| {
                        this.opacity_focus.focus(window, cx);
                    }))
                    .on_key_down(
                        cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                            if this.requires_opaque_window(cx) {
                                return;
                            }

                            let Some(opacity) = opacity_after_key(
                                this.settings.opacity,
                                event.keystroke.key.as_str(),
                            ) else {
                                return;
                            };
                            this.opacity_slider.update(cx, |slider, cx| {
                                slider.set_value(f32::from(opacity), window, cx);
                            });
                            cx.stop_propagation();
                        }),
                    )
                    .child(
                        Slider::new(&self.opacity_slider)
                            .w_full()
                            .disabled(self.requires_opaque_window(cx))
                            .accessibility_label("Window opacity, percent"),
                    ),
            )
            .child(
                div()
                    .min_w(metrics.text(40.))
                    .text_sm()
                    .text_right()
                    .child(format!("{}%", self.settings.opacity)),
            );
        let suggest_next_message = Switch::new("suggest-next-message")
            .with_size(metrics.control_size())
            .accessibility_label("Suggest my next message")
            .checked(self.settings.suggest_next_message)
            .on_click(cx.listener(|this, enabled, window, cx| {
                let mut settings = this.settings.clone();
                settings.suggest_next_message = *enabled;
                this.update_settings(settings, window, cx);
            }));
        let standard_pointer = Switch::new("standard-pointer")
            .with_size(metrics.control_size())
            .accessibility_label("Keep the standard pointer")
            .checked(self.settings.standard_pointer)
            .on_click(cx.listener(|this, enabled, window, cx| {
                let mut settings = this.settings.clone();
                settings.standard_pointer = *enabled;
                this.update_settings(settings, window, cx);
            }));
        let hide_from_screen_sharing = Switch::new("hide-from-screen-sharing")
            .with_size(metrics.control_size())
            .accessibility_label("Hide from screen sharing")
            .checked(self.settings.hide_from_screen_sharing)
            .on_click(cx.listener(|this, enabled, window, cx| {
                let mut settings = this.settings.clone();
                settings.hide_from_screen_sharing = *enabled;
                this.update_settings(settings, window, cx);
            }));
        let web_search = Switch::new("web-search")
            .with_size(metrics.control_size())
            .accessibility_label("Search the web")
            .checked(self.settings.web_search)
            .on_click(cx.listener(|this, enabled, window, cx| {
                let mut settings = this.settings.clone();
                settings.web_search = *enabled;
                this.update_settings(settings, window, cx);
            }));
        let suggestion_model_options = [
            ("suggestion-model-fast", "Fast model", SuggestionModel::Fast),
            (
                "suggestion-model-chat",
                "Same as chat",
                SuggestionModel::Chat,
            ),
        ]
        .into_iter()
        .map(|(id, label, model)| {
            Button::new(id)
                .outline()
                .with_size(metrics.control_size())
                .label(label)
                .selected(self.settings.suggestion_model == model)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let mut settings = this.settings.clone();
                    settings.suggestion_model = model;
                    this.update_settings(settings, window, cx);
                }))
        });
        let compact_at_steps = [
            (
                "compact-at-lower",
                assets::IconName::Minus,
                "Summarize sooner",
                -i16::from(COMPACT_AT_STEP),
            ),
            (
                "compact-at-higher",
                assets::IconName::Plus,
                "Summarize later",
                i16::from(COMPACT_AT_STEP),
            ),
        ]
        .map(|(id, icon, label, delta)| {
            let current = self.settings.compact_at_percent;

            Button::new(id)
                .outline()
                .with_size(metrics.control_size())
                .icon(icon)
                .accessibility_label(label)
                .disabled(stepped_compact_at(current, delta) == current)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let mut settings = this.settings.clone();
                    settings.compact_at_percent =
                        stepped_compact_at(settings.compact_at_percent, delta);
                    this.update_settings(settings, window, cx);
                }))
        });
        let [compact_at_lower, compact_at_higher] = compact_at_steps;
        let compact_at_control = h_flex()
            .flex_shrink_0()
            .gap(metrics.spacing(8.))
            .child(compact_at_lower)
            .child(
                div()
                    .min_w(metrics.text(40.))
                    .text_sm()
                    .text_center()
                    .child(format!("{}%", self.settings.compact_at_percent)),
            )
            .child(compact_at_higher);
        let send_with_enter = Switch::new("send-with-enter")
            .with_size(metrics.control_size())
            .accessibility_label("Send with Enter")
            .checked(self.settings.send_mode == SendMode::Enter)
            .on_click(cx.listener(|this, enabled, window, cx| {
                let mut settings = this.settings.clone();
                settings.send_mode = if *enabled {
                    SendMode::Enter
                } else {
                    SendMode::CommandEnter
                };
                this.update_settings(settings, window, cx);
            }));

        let shortcut_labels_description = h_flex()
            .flex_wrap()
            .gap(metrics.spacing(6.))
            .child("How keys appear in hints and tooltips, for example")
            .child(ui_kit::key_hint("shift-cmd-enter", cx));
        let opaque_note = self.requires_opaque_window(cx).then(|| {
            caption(
                "macOS accessibility keeps this window fully opaque. Your saved opacity returns when Reduce Transparency and Increase Contrast are off.",
                cx,
            )
        });
        let suggestion_extra = self.settings.suggest_next_message.then(|| {
            v_flex()
                .gap(metrics.spacing(8.))
                .child(
                    ButtonGroup::new("suggestion-model-options")
                        .max_w_full()
                        .flex_wrap()
                        .outline()
                        .with_size(metrics.control_size())
                        .children(suggestion_model_options),
                )
                .child(caption(suggestion_caption(&self.settings), cx))
        });
        let web_search_description = if self.settings.web_search {
            "Replies can search and read pages, with sources. ChatGPT, OpenAI and Anthropic only. The provider runs the search, not this Mac; API searches cost about $10 per 1,000, ChatGPT uses your plan."
        } else {
            "Replies can search and read pages, with sources. ChatGPT, OpenAI and Anthropic only."
        };

        let tab = self.settings_tab;
        // Kit shows the overflow menu whenever it is enabled, so enable it only
        // while the tabs scroll. The measurement is the last frame's; recheck after
        // this one so a change (a narrower panel, larger text) shows at once.
        let overflows = self.settings_tabs_scroll.max_offset().x > px(0.);
        let scroll = self.settings_tabs_scroll.clone();
        let entity = cx.entity().downgrade();
        window.on_next_frame(move |_, cx| {
            if (scroll.max_offset().x > px(0.)) != overflows {
                let _ = entity.update(cx, |_, cx| cx.notify());
            }
        });
        let view = cx.entity().downgrade();
        // Kit's own overflow button is extra small; this one matches the other icons.
        let more_tabs = overflows.then(|| {
            let view = cx.entity().downgrade();

            tooltips::tooltip(
                "settings-tabs-more-tooltip",
                "More tabs",
                ui_kit::menu_trigger(
                    "settings-tabs-more",
                    assets::IconName::ChevronDown,
                    "More tabs",
                    cx,
                )
                .dropdown_menu_with_anchor(
                    gpui_kit::Anchor::TopRight,
                    move |mut menu, _, _| {
                        for item in SettingsTab::ALL {
                            let view = view.clone();
                            menu = menu.item(
                                PopupMenuItem::new(item.label())
                                    .checked(item == tab)
                                    .on_click(move |_, window, cx| {
                                        let _ = view.update(cx, |this, cx| {
                                            this.select_settings_tab(item, window, cx)
                                        });
                                    }),
                            );
                        }

                        menu
                    },
                ),
            )
        });
        let tab_bar = TabBar::new("settings-tabs")
            .underline()
            .track_scroll(&self.settings_tabs_scroll)
            .when_some(more_tabs, |bar, more| bar.suffix(more))
            .with_size(metrics.control_size())
            .selected_index(tab.index())
            .on_click(move |index, window, cx| {
                let Some(&tab) = SettingsTab::ALL.get(*index) else {
                    return;
                };
                let _ = view.update(cx, |this, cx| this.select_settings_tab(tab, window, cx));
            })
            .children(SettingsTab::ALL.map(|tab| Tab::new().label(tab.label())));
        let sections: Vec<AnyElement> = match tab {
            SettingsTab::General => vec![
                settings_section(
                    "Appearance",
                    [
                        setting_row(
                            "Theme",
                            "Follow your Mac or choose a look.",
                            Some(segmented("appearance-options", appearance_options, metrics)),
                            cx,
                        ),
                        setting_row(
                            "Density",
                            "More breathing room or a tighter layout.",
                            Some(segmented("density-options", density_options, metrics)),
                            cx,
                        ),
                        setting_row(
                            "Window opacity",
                            "Applies to the whole window, including text.",
                            None,
                            cx,
                        )
                        .child(opacity_control)
                        .children(opaque_note),
                    ],
                    cx,
                ),
                settings_section(
                    "Privacy",
                    [
                        screen_sharing_setting(hide_from_screen_sharing, cx),
                        setting_row(
                            "Keep the standard pointer",
                            "The pointer stays an arrow over Halfstep instead of a hand, text or drag cursor, to avoid cursor shape changes during screen shares and recordings.",
                            Some(standard_pointer.into_any_element()),
                            cx,
                        )
                        .into_any_element(),
                    ],
                    cx,
                ),
            ],
            SettingsTab::Chat => vec![
                settings_section(
                    "Composer",
                    [
                        setting_row(
                            "Send with Enter",
                            "Shift Enter adds a new line. Command Enter always sends.",
                            Some(send_with_enter.into_any_element()),
                            cx,
                        ),
                        setting_row(
                            "While a reply is running",
                            composer_keys::mode_description(
                                self.settings.send_mode,
                                self.settings.composer_mode,
                            ),
                            Some(segmented("composer-mode-options", composer_mode_options, metrics)),
                            cx,
                        ),
                        setting_row(
                            "Suggest my next message",
                            "After a reply, a guess appears in the empty composer. Tab fills it in without sending.",
                            Some(suggest_next_message.into_any_element()),
                            cx,
                        )
                        .children(suggestion_extra),
                        setting_row(
                            "Search the web",
                            web_search_description,
                            Some(web_search.into_any_element()),
                            cx,
                        ),
                    ],
                    cx,
                ),
                settings_section(
                    "Instructions",
                    [setting_row(
                        "Instructions for every reply",
                        "Sent with every reply in every conversation, and with suggestions. Saved when you leave the field.",
                        None,
                        cx,
                    )
                    .child(ui_kit::framed_field(
                        Textarea::new(&self.instructions_input)
                            .with_size(metrics.control_size())
                            .bordered(false)
                            .aria_label("Instructions"),
                        instructions_ring,
                        cx,
                    ))],
                    cx,
                ),
            ],
            SettingsTab::Shortcuts => vec![
                settings_section(
                    "Global Shortcuts",
                    [
                        setting_row(
                            "Open or collapse",
                            "Optional. Expand or collapse Halfstep from any app.",
                            None,
                            cx,
                        )
                        .child(self.shortcut_recorder.clone()),
                        setting_row(
                            "Ask about screen",
                            "Optional. From any app, sends a screenshot of the display under the pointer and shows the answer.",
                            None,
                            cx,
                        )
                        .child(self.ask_screen_shortcut_recorder.clone()),
                    ],
                    cx,
                ),
                settings_section(
                    "Hints",
                    [setting_row(
                        "Shortcut labels",
                        shortcut_labels_description,
                        Some(segmented("key-label-options", key_label_options, metrics)),
                        cx,
                    )],
                    cx,
                ),
            ],
            SettingsTab::Providers => Vec::new(),
            SettingsTab::Advanced => vec![settings_section(
                "Context",
                [compaction_setting(compact_at_control.into_any_element(), cx)],
                cx,
            )],
        };
        let body = if tab == SettingsTab::Providers {
            // Connections lays out and scrolls its own content.
            self.connections_view.clone().into_any_element()
        } else {
            v_flex()
                .id(("settings-body", tab.index()))
                .flex_1()
                .min_h_0()
                .min_w_0()
                .overflow_y_scroll()
                .child(
                    v_flex()
                        .w_full()
                        .flex_shrink_0()
                        .px(metrics.spacing(20.))
                        .pt(metrics.spacing(8.))
                        .pb(metrics.spacing(20.))
                        .gap(metrics.spacing(20.))
                        .children(sections)
                        .child(
                            div()
                                .text_size(metrics.text(11.))
                                .text_color(cx.theme().muted_foreground)
                                .child(format!(
                                    "Halfstep {} · Settings save automatically on this Mac.",
                                    short_version()
                                )),
                        ),
                )
                .into_any_element()
        };

        v_flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(
                div()
                    .flex_shrink_0()
                    .px(metrics.spacing(20.))
                    .pb(metrics.spacing(8.))
                    .child(tab_bar),
            )
            .child(ui_kit::screen_enter_from(
                ("settings-tab", tab.index()),
                self.settings_tab_enter,
                body,
                cx,
            ))
            .into_any_element()
    }
}

fn instructions_too_long() -> String {
    format!(
        "Instructions are limited to {} KB and were not saved.",
        MAX_INSTRUCTIONS_BYTES / 1024
    )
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

/// Which model writes suggestions, and what each one sends.
fn suggestion_caption(settings: &Settings) -> String {
    let Some(chat) = &settings.model_selection else {
        return "Suggestions use your chat model's connection once you choose a model.".to_owned();
    };
    let model = match settings.suggestion_model {
        SuggestionModel::Fast => {
            "an available fast model, falling back to your chat model".to_owned()
        }
        SuggestionModel::Chat => model_names::display_name(chat),
    };

    format!(
        "Uses {model} on your {} connection. Each suggestion sends the last few messages, as Send does.",
        chat.provider.display_name(),
    )
}

fn panel_header(title: Option<&'static str>, actions: [AnyElement; 2], cx: &App) -> AnyElement {
    panel_header_with(
        title.map(gpui_kit::SharedString::from),
        None,
        None,
        actions,
        cx,
    )
}

/// The panel's header row: the logo and a title, which drag the window, then
/// `chat_actions` and the window's own two buttons at the trailing end. `back`
/// sits between the logo and the title.
fn panel_header_with(
    title: Option<gpui_kit::SharedString>,
    back: Option<AnyElement>,
    chat_actions: Option<AnyElement>,
    actions: [AnyElement; 2],
    cx: &App,
) -> AnyElement {
    let metrics = UiMetrics::read(cx);
    let [primary_action, collapse_action] = actions;
    // Beside the chat's buttons, a wider gap groups the window's own two.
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
                                .data(include_bytes!(
                                    "../../../assets/brand/halfstep-mark-mono.svg"
                                ))
                                .text_color(cx.theme().primary)
                                .size(metrics.text(20.))
                                .flex_shrink_0(),
                        ),
                )
                .children(back)
                // Fills the rest of the leading side, so the empty space drags too.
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

// The overlay is only a drag grip and the logo; the open action's name lives in its
// accessibility label. Sizes follow text scale because the native overlay does.
fn collapsed_pill(open: Button, cx: &App) -> gpui_kit::Div {
    let metrics = UiMetrics::read(cx);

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
                    // Any mouse down focuses a Kit button, and the overlay clips the focus
                    // ring drawn outside it, so a right click would leave a cut-off ring.
                    open.custom(ButtonCustomVariant::new(cx))
                        .focus_ring(false)
                        .small()
                        .size_full()
                        .accessibility_label("Open Halfstep")
                        .child(
                            Icon::default()
                                .data(include_bytes!(
                                    "../../../assets/brand/halfstep-mark-mono.svg"
                                ))
                                .text_color(cx.theme().primary)
                                .size(metrics.text(18.)),
                        ),
                ),
        )
}

#[cfg(test)]
mod advanced_layout_tests {
    use super::{UiMetrics, compaction_setting};
    use gpui_kit::component::{button::Button, h_flex, v_flex};
    use gpui_kit::{
        AppContext, Bounds, Context, Point, Render, TestAppContext, VisualTestContext, Window,
        WindowBounds, WindowOptions, assets, div, prelude::*, px, size,
    };

    struct AdvancedHarness;

    impl Render for AdvancedHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let threshold = h_flex()
                .flex_shrink_0()
                .child(Button::new("lower").outline().icon(assets::IconName::Minus))
                .child(div().w(px(40.)).child("90%"))
                .child(Button::new("higher").outline().icon(assets::IconName::Plus))
                .into_any_element();

            v_flex()
                .id("settings-body")
                .size_full()
                .overflow_y_scroll()
                .child(
                    v_flex()
                        .w_full()
                        .flex_shrink_0()
                        .px(px(20.))
                        .child(compaction_setting(threshold, cx)),
                )
        }
    }

    #[gpui::test]
    fn the_compaction_row_shows_the_whole_threshold_control(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _) = cx
            .update(|cx| {
                cx.set_global(UiMetrics::default());
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds {
                            origin: Point::default(),
                            size: size(px(380.), px(600.)),
                        })),
                        ..Default::default()
                    },
                    cx,
                    |_, cx| cx.new(|_| AdvancedHarness),
                )
            })
            .expect("open advanced layout fixture");
        let mut cx = VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let row = cx
            .debug_bounds("advanced-threshold-row")
            .expect("row laid out");
        let control = cx
            .debug_bounds("advanced-threshold-control")
            .expect("control laid out");

        assert!(
            control.right() <= row.right() + px(0.5) && control.size.width > px(80.),
            "the stepper fits beside its label: {control:?} in {row:?}"
        );
        assert!(
            row.size.height > control.size.height,
            "the help text wraps instead of running off the panel: {row:?}"
        );
    }
}

#[cfg(test)]
mod setting_row_layout_tests {
    use super::UiMetrics;
    use crate::settings::Density;
    use crate::ui_kit::{segmented, setting_row};
    use gpui_kit::component::{button::Button, v_flex};
    use gpui_kit::{
        AppContext, Bounds, Context, Point, Render, TestAppContext, VisualTestContext, Window,
        WindowBounds, WindowOptions, div, prelude::*, px, size,
    };

    struct RowHarness;

    impl Render for RowHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let metrics = UiMetrics::read(cx);
            let options = ["System", "Light", "Dark"].map(|label| Button::new(label).label(label));

            v_flex().size_full().px(px(20.)).child(
                setting_row(
                    "Theme",
                    "Follow your Mac or choose a look.",
                    Some(
                        div()
                            .debug_selector(|| "row-control".to_owned())
                            .child(segmented("theme", options, metrics))
                            .into_any_element(),
                    ),
                    cx,
                )
                .debug_selector(|| "row".to_owned()),
            )
        }
    }

    #[gpui::test]
    fn a_wide_control_moves_under_its_label_instead_of_clipping(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);

        for (density, width) in [
            (Density::Comfortable, 380.),
            (Density::Comfortable, 520.),
            (Density::Compact, 380.),
            (Density::Compact, 520.),
        ] {
            let (window, _) = cx
                .update(|cx| {
                    cx.set_global(UiMetrics {
                        density,
                        ..UiMetrics::default()
                    });
                    gpui_kit::open_window(
                        WindowOptions {
                            window_bounds: Some(WindowBounds::Windowed(Bounds {
                                origin: Point::default(),
                                size: size(px(width), px(400.)),
                            })),
                            ..Default::default()
                        },
                        cx,
                        |_, cx| cx.new(|_| RowHarness),
                    )
                })
                .expect("open setting row fixture");
            let mut cx = VisualTestContext::from_window(window, cx);
            cx.update(|window, cx| window.draw(cx).clear(cx));

            let row = cx.debug_bounds("row").expect("row laid out");
            let control = cx.debug_bounds("row-control").expect("control laid out");

            assert!(
                row.right() <= px(width - 20.) + px(0.5),
                "the row keeps to the panel at {width}: {row:?}"
            );
            assert!(
                control.right() <= row.right() + px(0.5) && control.left() >= row.left(),
                "the control stays inside its row at {width}: {control:?} in {row:?}"
            );
            if width == 520. {
                assert!(
                    row.size.height <= px(60.),
                    "a one-line row stays compact, not double-spaced: {row:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod screen_sharing_layout_tests {
    use super::{UiMetrics, screen_sharing_setting};
    use gpui_kit::component::{Sizable, switch::Switch, v_flex};
    use gpui_kit::{
        AppContext, Bounds, Context, Point, Render, TestAppContext, VisualTestContext, Window,
        WindowBounds, WindowOptions, prelude::*, px, size,
    };

    struct ScreenSharingHarness;

    impl Render for ScreenSharingHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let metrics = UiMetrics::read(cx);
            let switch = Switch::new("hide-from-screen-sharing")
                .with_size(metrics.control_size())
                .checked(true);

            v_flex()
                .id("settings-body")
                .size_full()
                .overflow_y_scroll()
                .child(
                    v_flex()
                        .w_full()
                        .flex_shrink_0()
                        .px(px(20.))
                        .child(screen_sharing_setting(switch, cx)),
                )
        }
    }

    #[gpui::test]
    fn screen_sharing_switch_stays_inside_the_panel(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let (window, _) = cx
            .update(|cx| {
                cx.set_global(UiMetrics::default());
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds {
                            origin: Point::default(),
                            size: size(px(380.), px(600.)),
                        })),
                        ..Default::default()
                    },
                    cx,
                    |_, cx| cx.new(|_| ScreenSharingHarness),
                )
            })
            .expect("open screen sharing layout fixture");
        let mut cx = VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| window.draw(cx).clear(cx));

        let row = cx.debug_bounds("screen-sharing-row").expect("row laid out");
        let switch = cx
            .debug_bounds("screen-sharing-switch")
            .expect("switch laid out");

        assert!(
            row.right() <= px(380.) - px(20.) + px(0.5),
            "the row keeps to the panel: {row:?}"
        );
        assert!(
            switch.right() <= row.right() + px(0.5) && switch.size.width > px(20.),
            "the switch fits beside its label: {switch:?} in {row:?}"
        );
        assert!(
            row.size.height > switch.size.height,
            "the help text wraps instead of running off the panel: {row:?}"
        );
    }
}

#[cfg(test)]
mod header_layout_tests {
    use super::{UiMetrics, icon_button, panel_header};
    use crate::settings::Density;
    use gpui_kit::component::{Theme, v_flex};
    use gpui_kit::{
        AppContext, Bounds, Context, FontWeight, Pixels, Point, Render, TestAppContext,
        VisualTestContext, Window, WindowBounds, WindowOptions, assets, div, prelude::*, px, size,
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
                let (window, view) = cx.update(|cx| {
                    cx.set_global(UiMetrics {
                        density,
                        body_font_size,
                        ..UiMetrics::default()
                    });
                    Theme::update(cx, |theme| theme.font_size = px(body_font_size));
                    gpui_kit::open_window(
                        WindowOptions {
                            window_bounds: Some(WindowBounds::Windowed(Bounds {
                                origin: Point::default(),
                                size: size(px(440.), px(460.)),
                            })),
                            ..Default::default()
                        },
                        cx,
                        |_, cx| {
                            cx.new(|_| HeaderHarness {
                                title: None,
                                content_height: px(80.),
                                surrounding_font_size: px(14.),
                            })
                        },
                    )
                    .expect("open header layout fixture")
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
    use super::{UiMetrics, collapsed_pill};
    use gpui_kit::component::button::Button;
    use gpui_kit::{
        AppContext, Bounds, Context, Point, Render, TestAppContext, VisualTestContext, Window,
        WindowBounds, WindowOptions, prelude::*, px, size,
    };
    use halfstep_macos::PanelSize;

    struct PillHarness;

    impl Render for PillHarness {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            collapsed_pill(Button::new("expand-overlay"), cx)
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
            let (window, _) = cx.update(|cx| {
                cx.set_global(metrics);
                gpui_kit::open_window(
                    WindowOptions {
                        window_bounds: Some(WindowBounds::Windowed(Bounds {
                            origin: Point::default(),
                            size: overlay,
                        })),
                        ..Default::default()
                    },
                    cx,
                    |_, cx| cx.new(|_| PillHarness),
                )
                .expect("open pill layout fixture")
            });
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
        }
    }
}

fn compaction_setting(threshold: AnyElement, cx: &App) -> AnyElement {
    setting_row(
        "Summarize long conversations",
        "When a conversation fills this much of the model's context window, earlier messages are summarized automatically. The originals stay in your history.",
        Some(
            h_flex()
                .debug_selector(|| "advanced-threshold-control".to_owned())
                .child(threshold)
                .into_any_element(),
        ),
        cx,
    )
    .debug_selector(|| "advanced-threshold-row".to_owned())
    .into_any_element()
}

fn screen_sharing_setting(switch: impl IntoElement, cx: &App) -> AnyElement {
    setting_row(
        "Hide from screen sharing",
        "Keeps Halfstep out of screen shares, recordings and screenshots. Turn off to take a screenshot of it. Some apps may still capture it.",
        Some(
            h_flex()
                .debug_selector(|| "screen-sharing-switch".to_owned())
                .child(switch)
                .into_any_element(),
        ),
        cx,
    )
    .debug_selector(|| "screen-sharing-row".to_owned())
    .into_any_element()
}

/// Percent the summarizing threshold moves per press of its stepper.
const COMPACT_AT_STEP: u8 = 5;

/// The summarizing threshold moved by `delta` percent, kept within the accepted range.
fn stepped_compact_at(percent: u8, delta: i16) -> u8 {
    let stepped = (i16::from(percent) + delta).clamp(
        i16::from(MIN_COMPACT_AT_PERCENT),
        i16::from(MAX_COMPACT_AT_PERCENT),
    );

    u8::try_from(stepped).unwrap_or(DEFAULT_COMPACT_AT_PERCENT)
}

fn effective_opacity(opacity: u8, requires_opaque: bool) -> f64 {
    if requires_opaque {
        1.
    } else {
        f64::from(opacity) / 100.
    }
}

fn opacity_after_key(opacity: u8, key: &str) -> Option<u8> {
    let value = match key {
        "left" | "down" => opacity.saturating_sub(1),
        "right" | "up" => opacity.saturating_add(1),
        "pagedown" => opacity.saturating_sub(10),
        "pageup" => opacity.saturating_add(10),
        "home" => MIN_OPACITY,
        "end" => MAX_OPACITY,
        _ => return None,
    };

    Some(value.clamp(MIN_OPACITY, MAX_OPACITY))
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
        // The overlay keeps a light tint so the native glass reads through it; the
        // panel keeps more for text legibility.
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
        // Match the native material's shape, so the tint never paints past the
        // glass edge as a darker outline.
        let corner_radius = if collapsed {
            window.bounds().size.height / 2.
        } else {
            px(PANEL_CORNER_RADIUS)
        };
        // Liquid Glass draws its own edge; the older vibrancy material needs one.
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
            // The menu bar item and the app menu always open Settings; in the panel,
            // the same shortcut goes back.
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
            // Escape leaves Settings, as it leaves Conversations; a field or recorder
            // that uses Escape handles it first.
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
                    .when(!self.quitting && self.settings_open, |this| {
                        this.child(ui_kit::screen_enter(
                            "screen-settings",
                            self.render_settings(window, cx),
                            cx,
                        ))
                    })
                    .when(!self.quitting && !self.settings_open, |this| {
                        // Every dialog redraw re-renders the window. While a modal covers
                        // the chat (the screenshot preview redraws per scroll and pinch
                        // event), reuse the chat's last frame until the chat notifies.
                        if gpui_kit::component::WindowExt::has_active_dialog(window, cx) {
                            this.child(
                                self.chat.clone().cached(
                                    gpui_kit::StyleRefinement::default().size_full().min_h_0(),
                                ),
                            )
                        } else {
                            this.child(self.chat.clone())
                        }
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
                    .then_some(
                        self.settings_error
                            .as_ref()
                            .or(self.settings_save_error.as_ref())
                            .or(self.shell_error.as_ref()),
                    )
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
                                    .child(ui_kit::sentence(error)),
                            )
                            .child(
                                icon_button(
                                    "dismiss-panel-error",
                                    assets::IconName::Close,
                                    "Dismiss",
                                )
                                .on_click(cx.listener(
                                    |this, _, _, cx| {
                                        if this.settings_error.take().is_none()
                                            && this.settings_save_error.take().is_none()
                                        {
                                            this.shell_error = None;
                                        }
                                        cx.notify();
                                    },
                                )),
                            ),
                    )
                },
            )
            // A window-wide cursor request outranks every element's, so links, text
            // fields and drag handles keep the arrow. Edge resize cursors are AppKit's.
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

fn main() {
    diagnostics::init();

    let _instance = match halfstep_macos::InstanceGuard::acquire_for_user() {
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
    // Halfstep lives in the menu bar: no Dock icon, application menu, or switcher entry.
    // On macOS, a headless start selects the accessory activation policy before the run
    // loop, so the Dock never registers the app; windows still open and draw normally.
    let app = application()
        .with_windowing(WindowingRequest::Headless)
        .with_assets(app_assets::AppAssets);
    app.on_reopen(show);
    app.run(move |cx| {
        gpui_kit::init(cx);
        cx.bind_keys([
            KeyBinding::new("cmd-q", Quit, None),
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
        // Accessory apps never display the menu bar. The menu stays as AppKit's
        // key-equivalent fallback for the shortcuts bound above.
        cx.set_menus([Menu::new("Halfstep").items([
            MenuItem::action("Open Halfstep", Show),
            MenuItem::action("Settings…", ShowSettings),
            MenuItem::separator(),
            MenuItem::action("Collapse Halfstep", Hide),
            MenuItem::action("Quit Halfstep", Quit),
        ])]);

        let result = open_window(
            WindowOptions {
                kind: WindowKind::PopUp,
                window_background: WindowBackgroundAppearance::Transparent,
                focus: false,
                window_bounds: Some(WindowBounds::centered(
                    size(px(PANEL_WIDTH), px(PANEL_HEIGHT)),
                    cx,
                )),
                window_min_size: Some(size(px(440.), px(460.))),
                // The titlebar is drawn by the app; AppKit retains the resizable
                // window style.
                titlebar: Some(TitlebarOptions {
                    title: Some("Halfstep".into()),
                    appears_transparent: true,
                    ..Default::default()
                }),
                is_minimizable: false,
                // AppKit would otherwise drag the window from anywhere in the hidden
                // titlebar, header buttons included, and click them on release. The
                // logo and title start the move themselves (`panel_header_with`).
                app_owns_titlebar_drag: true,
                app_id: Some("dev.exsesx.halfstep".to_owned()),
                ..Default::default()
            },
            cx,
            |window, cx| {
                window.set_window_title("Halfstep");
                window.on_window_should_close(cx, |window, cx| {
                    if let Some(desktop) = cx.try_global::<Desktop>() {
                        let view = desktop.0.clone();
                        view.update(cx, |view, cx| view.collapse(window, cx));
                    }

                    false
                });
                cx.new(|cx| Halfstep::new(connections.clone(), runtime_handle.clone(), window, cx))
            },
        );

        match result {
            Ok((window, view)) => {
                let result = window.update(cx, |_, window, cx| {
                    gpui_kit::base::Root::update(window, cx, |root, _, cx| {
                        // Kit's default root surface would otherwise cover the native material.
                        root.style().background = Some(transparent_black().into());
                        cx.notify();
                    });
                });
                if let Err(error) = result {
                    view.update(cx, |view, cx| {
                        view.shell_error =
                            Some(format!("Could not prepare the panel surface: {error}"));
                        cx.notify();
                    });
                }
                cx.set_global(Desktop(view));
            }
            Err(_) => {
                tracing::error!(target: "halfstep::diagnostics", "main window startup failed");
                halfstep_macos::show_startup_error(
                    "Halfstep could not open its panel. Quit and try again, or restart your Mac.",
                );
                cx.quit();
            }
        }
    });
    // A timed-out engine or Keychain task must not block Runtime's Drop forever.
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
        PillPointerState, SendAlternate, SendMessage, Stop, composer_bindings, opacity_after_key,
        stepped_compact_at, too_long_to_quit,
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
    fn summarizing_threshold_steps_by_five_within_its_range() {
        assert_eq!(stepped_compact_at(90, -5), 85);
        assert_eq!(stepped_compact_at(90, 5), 95);

        assert_eq!(
            stepped_compact_at(95, 5),
            95,
            "stays at the highest threshold"
        );
        assert_eq!(
            stepped_compact_at(50, -5),
            50,
            "stays at the lowest threshold"
        );
    }

    #[test]
    fn quit_names_the_edit_too_long_to_save() {
        let instructions = too_long_to_quit(true, Some("Trip")).expect("instructions block quit");
        let context = too_long_to_quit(false, Some("Trip")).expect("context blocks quit");

        assert!(
            instructions.starts_with("Instructions are over 8 KB"),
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
    fn opacity_keyboard_adjustments_preserve_limits_and_leave_other_keys_alone() {
        assert_eq!(opacity_after_key(50, "left"), Some(50));
        assert_eq!(opacity_after_key(100, "up"), Some(100));
        assert_eq!(opacity_after_key(76, "right"), Some(77));
        assert_eq!(opacity_after_key(76, "pagedown"), Some(66));
        assert_eq!(opacity_after_key(76, "home"), Some(50));
        assert_eq!(opacity_after_key(76, "end"), Some(100));
        assert_eq!(opacity_after_key(76, "enter"), None);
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
