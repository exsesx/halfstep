//! The Settings screen: its tabs, their controls, and the fields that keep state
//! between frames. The panel applies and saves what the controls change.

use std::path::PathBuf;

use gpui_kit::Focusable as _;
use gpui_kit::component::{
    ActiveTheme, Disableable, Selectable, Sizable,
    button::{Button, ButtonGroup},
    h_flex,
    input::{InputEvent, Textarea, TextareaState},
    menu::{DropdownMenu, PopupMenuItem},
    slider::{Slider, SliderEvent, SliderState},
    switch::Switch,
    tab::{Tab, TabBar},
    v_flex,
};
use gpui_kit::{
    AnyElement, App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Render, ScrollHandle,
    Window, assets, div, prelude::*, px,
};
use halfstep_core::{
    DEFAULT_COMPACT_AT_PERCENT, MAX_COMPACT_AT_PERCENT, MAX_INSTRUCTIONS_BYTES,
    MIN_COMPACT_AT_PERCENT,
};
use halfstep_macos::{MenuBar, NativeShellError};

use crate::{
    about::{self, AboutInfo},
    appearance::UiMetrics,
    composer_keys,
    connections_view::ConnectionsView,
    model_names,
    settings::{
        Appearance, ComposerMode, Density, KeyLabels, MAX_OPACITY, MIN_OPACITY, SendMode, Settings,
        SuggestionModel,
    },
    shortcut_recorder::{ShortcutRecorder, ShortcutRecorderEvent},
    tooltips,
    ui_kit::{self, caption, segmented, setting_row, settings_section},
};

/// Percent the summarizing threshold moves per press of its stepper.
const COMPACT_AT_STEP: u8 = 5;

/// The two global shortcuts Settings can assign.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum GlobalShortcut {
    Toggle,
    AskScreen,
}

impl GlobalShortcut {
    pub(crate) const ALL: [Self; 2] = [Self::Toggle, Self::AskScreen];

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

    pub(crate) fn register(
        self,
        menu_bar: &mut MenuBar,
        shortcut: Option<&str>,
    ) -> Result<(), NativeShellError> {
        match self {
            Self::Toggle => menu_bar.set_toggle_shortcut(shortcut),
            Self::AskScreen => menu_bar.set_ask_about_screen_shortcut(shortcut),
        }
    }

    pub(crate) fn saved(self, settings: &Settings) -> Option<&String> {
        match self {
            Self::Toggle => settings.toggle_shortcut.as_ref(),
            Self::AskScreen => settings.ask_screen_shortcut.as_ref(),
        }
    }

    pub(crate) fn set(self, settings: &mut Settings, shortcut: Option<String>) {
        match self {
            Self::Toggle => settings.toggle_shortcut = shortcut,
            Self::AskScreen => settings.ask_screen_shortcut = shortcut,
        }
    }
}

/// The tabs of the Settings screen, in order. Connections is the Providers tab.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SettingsTab {
    General,
    Chat,
    Shortcuts,
    Providers,
    Advanced,
    About,
}

impl SettingsTab {
    const ALL: [Self; 6] = [
        Self::General,
        Self::Chat,
        Self::Shortcuts,
        Self::Providers,
        Self::Advanced,
        Self::About,
    ];

    fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Chat => "Chat",
            Self::Shortcuts => "Shortcuts",
            Self::Providers => "Providers",
            Self::Advanced => "Advanced",
            Self::About => "About",
        }
    }

    fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|tab| *tab == self)
            .unwrap_or_default()
    }
}

/// What the Settings screen asks the panel to do; the panel applies, saves and
/// reports back with [`SettingsView::show_settings`].
pub(crate) enum SettingsEvent {
    /// A control changed these settings.
    Change(Box<Settings>),
    /// The opacity slider is being dragged to this percent; nothing is saved yet.
    PreviewOpacity(u8),
    /// The opacity slider was let go at `value`, after a drag that started at `from`.
    ReleaseOpacity { value: u8, from: Option<u8> },
    /// The keyboard or accessibility moved the opacity slider, without a drag.
    AdjustOpacity(u8),
    /// The instructions field lost focus, so its text is saved.
    CommitInstructions,
    /// A shortcut field started or stopped recording, or recorded or cleared a shortcut.
    Shortcut(GlobalShortcut, ShortcutRecorderEvent),
    /// The Quit button was pressed; the panel quits as the menu bar item's Quit does.
    Quit,
}

pub(crate) struct SettingsView {
    /// What the panel last applied; controls change a copy of it.
    settings: Settings,
    /// Whether macOS accessibility keeps the window fully opaque.
    opaque_window: bool,
    connections_view: Entity<ConnectionsView>,
    shortcut_recorder: Entity<ShortcutRecorder>,
    ask_screen_shortcut_recorder: Entity<ShortcutRecorder>,
    opacity_slider: Entity<SliderState>,
    opacity_focus: FocusHandle,
    opacity_drag_start: Option<u8>,
    /// The standing instructions, saved to the settings on blur and on quit.
    instructions_input: Entity<TextareaState>,
    /// The tab shown; kept while the app runs, so Settings reopens on it.
    tab: SettingsTab,
    /// Which way the shown tab's content entered: sideways, toward the tab's place
    /// in the bar, when switching tabs; rising when Settings opens.
    tab_enter: ui_kit::EnterFrom,
    /// The tab bar's scroll, read to show its overflow menu only when tabs overflow.
    tabs_scroll: ScrollHandle,
    about: AboutInfo,
}

impl EventEmitter<SettingsEvent> for SettingsView {}

impl SettingsView {
    /// `data_dir` is the folder holding the settings file, which About can reveal.
    pub(crate) fn new(
        settings: &Settings,
        connections_view: Entity<ConnectionsView>,
        data_dir: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let [shortcut_recorder, ask_screen_shortcut_recorder] =
            GlobalShortcut::ALL.map(|shortcut| {
                let recorder = cx.new(|cx| {
                    ShortcutRecorder::new(shortcut.element_ids(), shortcut.name(), window, cx)
                });
                cx.subscribe_in(&recorder, window, move |_, _, event, _, cx| {
                    cx.emit(SettingsEvent::Shortcut(shortcut, event.clone()));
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
            |this, _, event, _, cx| match event {
                SliderEvent::Change(value) => {
                    this.opacity_drag_start.get_or_insert(this.settings.opacity);
                    cx.emit(SettingsEvent::PreviewOpacity(value.end().round() as u8));
                }
                SliderEvent::Release(value) => {
                    cx.emit(SettingsEvent::ReleaseOpacity {
                        value: value.end().round() as u8,
                        from: this.opacity_drag_start.take(),
                    });
                }
            },
        )
        .detach();
        cx.observe_in(&opacity_slider, window, |this, slider, _, cx| {
            // Accessibility and keyboard changes notify without a drag/release event.
            if this.opacity_drag_start.is_none() {
                cx.emit(SettingsEvent::AdjustOpacity(
                    slider.read(cx).value().end().round() as u8,
                ));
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
        cx.subscribe_in(
            &instructions_input,
            window,
            |_, _, event, _, cx| match event {
                InputEvent::Blur => cx.emit(SettingsEvent::CommitInstructions),
                InputEvent::Change => cx.notify(),
                _ => {}
            },
        )
        .detach();

        let view = Self {
            settings: settings.clone(),
            opaque_window: true,
            connections_view,
            shortcut_recorder,
            ask_screen_shortcut_recorder,
            opacity_slider,
            opacity_focus: cx.focus_handle(),
            opacity_drag_start: None,
            instructions_input,
            tab: SettingsTab::General,
            tab_enter: ui_kit::EnterFrom::Below,
            tabs_scroll: ScrollHandle::new(),
            about: AboutInfo::current(data_dir),
        };
        view.sync_shortcut_recorders(settings, cx);

        view
    }

    /// Shows `settings` as applied, and whether the window must stay opaque.
    pub(crate) fn show_settings(
        &mut self,
        settings: &Settings,
        opaque_window: bool,
        cx: &mut Context<Self>,
    ) {
        self.settings.clone_from(settings);
        self.opaque_window = opaque_window;
        cx.notify();
    }

    /// Updates only the displayed opacity value while dragging the slider, without
    /// deep-cloning the rest of `Settings`.
    pub(crate) fn set_opacity(&mut self, opacity: u8, cx: &mut Context<Self>) {
        if self.settings.opacity != opacity {
            self.settings.opacity = opacity;
            cx.notify();
        }
    }

    /// Moves the opacity slider back to `opacity`, after the panel refused a change.
    pub(crate) fn reset_opacity(&self, opacity: u8, window: &mut Window, cx: &mut App) {
        self.opacity_slider.update(cx, |slider, cx| {
            slider.set_value(f32::from(opacity), window, cx);
        });
    }

    /// The instructions field's text as it would be saved.
    pub(crate) fn instructions(&self, cx: &App) -> String {
        self.instructions_input.read(cx).value().trim().to_owned()
    }

    fn shortcut_recorder(&self, shortcut: GlobalShortcut) -> &Entity<ShortcutRecorder> {
        match shortcut {
            GlobalShortcut::Toggle => &self.shortcut_recorder,
            GlobalShortcut::AskScreen => &self.ask_screen_shortcut_recorder,
        }
    }

    pub(crate) fn is_recording(&self, cx: &App) -> bool {
        GlobalShortcut::ALL
            .iter()
            .any(|shortcut| self.shortcut_recorder(*shortcut).read(cx).is_recording())
    }

    /// Shows why `shortcut` was refused and records again.
    pub(crate) fn reject_shortcut(
        &self,
        shortcut: GlobalShortcut,
        notice: String,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.shortcut_recorder(shortcut)
            .update(cx, |recorder, cx| recorder.reject(notice, window, cx));
    }

    /// Shows the shortcuts saved in `settings` in their fields.
    pub(crate) fn sync_shortcut_recorders(&self, settings: &Settings, cx: &mut App) {
        for shortcut in GlobalShortcut::ALL {
            let saved = shortcut.saved(settings).cloned();
            let caption = shortcut.caption(saved.is_some());
            self.shortcut_recorder(shortcut)
                .update(cx, |recorder, cx| recorder.set_shortcut(saved, caption, cx));
        }
    }

    /// Opens on `tab`, or else the tab last used. A screen that was closed rises in.
    pub(crate) fn open(
        &mut self,
        tab: Option<SettingsTab>,
        was_open: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.select_tab(tab.unwrap_or(self.tab), window, cx);
        if !was_open {
            self.tab_enter = ui_kit::EnterFrom::Below;
        }
    }

    fn select_tab(&mut self, tab: SettingsTab, window: &mut Window, cx: &mut Context<Self>) {
        if tab == SettingsTab::Providers {
            self.connections_view
                .update(cx, |view, cx| view.refresh(window, cx));
        } else if self.tab == SettingsTab::Providers {
            self.connections_view
                .update(cx, |view, cx| view.clear_unsaved_key(window, cx));
        }
        self.tab_enter = ui_kit::EnterFrom::between(self.tab.index(), tab.index());
        self.tab = tab;
        cx.notify();
    }

    /// Asks the panel to apply `change` to the settings shown.
    fn change(&mut self, change: impl FnOnce(&mut Settings), cx: &mut Context<Self>) {
        let mut settings = self.settings.clone();
        change(&mut settings);
        cx.emit(SettingsEvent::Change(Box::new(settings)));
    }

    /// One segmented control's buttons, each setting `set` to its value.
    fn options<T: Copy + PartialEq + 'static>(
        &self,
        options: impl IntoIterator<Item = (&'static str, &'static str, T)>,
        current: T,
        set: fn(&mut Settings, T),
        cx: &mut Context<Self>,
    ) -> Vec<Button> {
        let metrics = UiMetrics::read(cx);

        options
            .into_iter()
            .map(|(id, label, value)| {
                Button::new(id)
                    .outline()
                    .with_size(metrics.control_size())
                    .label(label)
                    .selected(current == value)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.change(|settings| set(settings, value), cx);
                    }))
            })
            .collect()
    }

    fn switch(
        &self,
        id: &'static str,
        label: &'static str,
        checked: bool,
        set: fn(&mut Settings, bool),
        cx: &mut Context<Self>,
    ) -> Switch {
        Switch::new(id)
            .with_size(UiMetrics::read(cx).control_size())
            .accessibility_id(id)
            .accessibility_label(label)
            .checked(checked)
            .on_click(cx.listener(move |this, enabled: &bool, _, cx| {
                let enabled = *enabled;
                this.change(|settings| set(settings, enabled), cx);
            }))
    }

    fn render_general(&self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let metrics = UiMetrics::read(cx);
        // Like the text fields, the slider shows its ring only when Tab focused it.
        let opacity_ring =
            ui_kit::keyboard_focused("opacity-focus", &self.opacity_focus, window, cx);
        let appearance_options = self.options(
            [
                ("theme-system", "System", Appearance::System),
                ("theme-light", "Light", Appearance::Light),
                ("theme-dark", "Dark", Appearance::Dark),
            ],
            self.settings.appearance,
            |settings, appearance| settings.appearance = appearance,
            cx,
        );
        let density_options = self.options(
            [
                ("density-comfortable", "Comfortable", Density::Comfortable),
                ("density-compact", "Compact", Density::Compact),
            ],
            self.settings.density,
            |settings, density| settings.density = density,
            cx,
        );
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
                            if this.opaque_window {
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
                            .disabled(self.opaque_window)
                            .accessibility_id("settings.opacity")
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
        let opaque_note = self.opaque_window.then(|| {
            caption(
                "macOS accessibility keeps this window fully opaque. Your saved opacity returns when Reduce Transparency and Increase Contrast are off.",
                cx,
            )
        });
        let hide_from_screen_sharing = self.switch(
            "hide-from-screen-sharing",
            "Hide from screen sharing",
            self.settings.hide_from_screen_sharing,
            |settings, enabled| settings.hide_from_screen_sharing = enabled,
            cx,
        );
        let hide_from_menu_bar = self.switch(
            "hide-from-menu-bar",
            "Hide from the menu bar",
            self.settings.hide_from_menu_bar,
            |settings, enabled| settings.hide_from_menu_bar = enabled,
            cx,
        );
        let quit = Button::new("quit-halfstep")
            .outline()
            .with_size(metrics.control_size())
            .label("Quit")
            .accessibility_id("settings.quit")
            .accessibility_label("Quit Halfstep")
            .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.emit(SettingsEvent::Quit)));

        vec![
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
                "Screen sharing",
                [screen_sharing_setting(hide_from_screen_sharing, cx)],
                cx,
            ),
            settings_section(
                "App",
                [
                    setting_row(
                        "Hide from the menu bar",
                        "Hide the menu bar icon if you prefer opening Halfstep with a global shortcut or by launching it again. Quit it below.",
                        Some(hide_from_menu_bar.into_any_element()),
                        cx,
                    )
                    .into_any_element(),
                    setting_row(
                        "Quit Halfstep",
                        "Closes Halfstep. Conversations are saved first.",
                        Some(quit.into_any_element()),
                        cx,
                    )
                    .debug_selector(|| "quit-row".to_owned())
                    .into_any_element(),
                ],
                cx,
            ),
        ]
    }

    fn render_chat(&self, window: &mut Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let metrics = UiMetrics::read(cx);
        let instructions_ring = ui_kit::keyboard_focused(
            "instructions-focus",
            &self.instructions_input.focus_handle(cx),
            window,
            cx,
        );
        let send_with_enter = self.switch(
            "send-with-enter",
            "Send with Enter",
            self.settings.send_mode == SendMode::Enter,
            |settings, enabled| {
                settings.send_mode = if enabled {
                    SendMode::Enter
                } else {
                    SendMode::CommandEnter
                };
            },
            cx,
        );
        let composer_mode_options = self.options(
            [
                ("composer-mode-steer", "Steer", ComposerMode::Steer),
                ("composer-mode-queue", "Queue", ComposerMode::Queue),
            ],
            self.settings.composer_mode,
            |settings, mode| settings.composer_mode = mode,
            cx,
        );
        let suggest_next_message = self.switch(
            "suggest-next-message",
            "Suggest my next message",
            self.settings.suggest_next_message,
            |settings, enabled| settings.suggest_next_message = enabled,
            cx,
        );
        let suggestion_extra = self.settings.suggest_next_message.then(|| {
            let suggestion_model_options = self.options(
                [
                    ("suggestion-model-fast", "Fast model", SuggestionModel::Fast),
                    (
                        "suggestion-model-chat",
                        "Same as chat",
                        SuggestionModel::Chat,
                    ),
                ],
                self.settings.suggestion_model,
                |settings, model| settings.suggestion_model = model,
                cx,
            );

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
        let web_search = self.switch(
            "web-search",
            "Search the web",
            self.settings.web_search,
            |settings, enabled| settings.web_search = enabled,
            cx,
        );
        let web_search_description = if self.settings.web_search {
            "Replies can search and read pages, with sources. ChatGPT, OpenAI, Anthropic and Gemini only. The provider runs the search, not this Mac; API searches cost about $10–$14 per 1,000, ChatGPT uses your plan."
        } else {
            "Replies can search and read pages, with sources. ChatGPT, OpenAI, Anthropic and Gemini only."
        };

        vec![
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
                        Some(segmented(
                            "composer-mode-options",
                            composer_mode_options,
                            metrics,
                        )),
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
                    Some(ui_kit::size_counter(
                        ui_kit::rope_trimmed_len(self.instructions_input.read(cx).text()),
                        MAX_INSTRUCTIONS_BYTES,
                        cx,
                    )),
                    cx,
                )
                .child(ui_kit::framed_field(
                    Textarea::new(&self.instructions_input)
                        .with_size(metrics.control_size())
                        .bordered(false)
                        .accessibility_id("settings.instructions")
                        .aria_label("Instructions"),
                    instructions_ring,
                    cx,
                ))],
                cx,
            ),
        ]
    }

    fn render_shortcuts(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let metrics = UiMetrics::read(cx);
        let key_label_options = self.options(
            [
                ("key-labels-symbols", "Symbols", KeyLabels::Symbols),
                ("key-labels-text", "Text", KeyLabels::Text),
            ],
            self.settings.key_labels,
            |settings, key_labels| settings.key_labels = key_labels,
            cx,
        );
        let shortcut_labels_description = h_flex()
            .flex_wrap()
            .gap(metrics.spacing(6.))
            .child("How keys appear in hints and tooltips, for example")
            .child(ui_kit::key_hint("shift-cmd-enter", cx));

        vec![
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
                        "Optional. From any app, attaches a screenshot of the display under the pointer to the draft without sending.",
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
        ]
    }

    fn render_advanced(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let metrics = UiMetrics::read(cx);
        let current = self.settings.compact_at_percent;
        let [compact_at_lower, compact_at_higher] = [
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
            Button::new(id)
                .outline()
                .with_size(metrics.control_size())
                .icon(icon)
                .accessibility_id(id)
                .accessibility_label(label)
                .disabled(stepped_compact_at(current, delta) == current)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.change(
                        |settings| {
                            settings.compact_at_percent =
                                stepped_compact_at(settings.compact_at_percent, delta);
                        },
                        cx,
                    );
                }))
        });
        let compact_at_control = h_flex()
            .flex_shrink_0()
            .gap(metrics.spacing(8.))
            .child(compact_at_lower)
            .child(
                div()
                    .min_w(metrics.text(40.))
                    .text_sm()
                    .text_center()
                    .child(format!("{current}%")),
            )
            .child(compact_at_higher);

        let standard_pointer = self.switch(
            "standard-pointer",
            "Keep the standard pointer",
            self.settings.standard_pointer,
            |settings, enabled| settings.standard_pointer = enabled,
            cx,
        );
        let zero_data_retention = self.switch(
            "openrouter-zero-data-retention",
            "Zero data retention on OpenRouter",
            self.settings.openrouter_zero_data_retention,
            |settings, enabled| settings.openrouter_zero_data_retention = enabled,
            cx,
        );

        vec![
            settings_section(
                "Context",
                [compaction_setting(
                    compact_at_control.into_any_element(),
                    cx,
                )],
                cx,
            ),
            settings_section(
                "Data retention",
                [
                    setting_row(
                        "Zero data retention on OpenRouter",
                        "Use only providers OpenRouter lists as zero data retention for replies, titles, summaries and suggestions. Requests fail if none qualify. PDFs require a model that can read them directly.",
                        Some(
                            div()
                                .debug_selector(|| "zero-data-retention-switch".to_owned())
                                .child(zero_data_retention)
                                .into_any_element(),
                        ),
                        cx,
                    )
                    .child(caption(
                        "Some providers may still keep data for safety checks. To exclude them, choose ZDR only in your OpenRouter privacy settings.",
                        cx,
                    )),
                    setting_row(
                        "OpenAI and Anthropic API keys",
                        "Zero data retention requires an agreement with the provider. Halfstep can’t enable or verify it.",
                        None,
                        cx,
                    ),
                ],
                cx,
            ),
            settings_section(
                "Pointer",
                [setting_row(
                    "Keep the standard pointer",
                    "Keep the arrow cursor over Halfstep to avoid cursor shape changes during screen shares and recordings.",
                    Some(standard_pointer.into_any_element()),
                    cx,
                )],
                cx,
            ),
        ]
    }

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let metrics = UiMetrics::read(cx);
        let tab = self.tab;
        // Kit shows the overflow menu whenever it is enabled, so enable it only
        // while the tabs scroll. A prepaint canvas checks whether this frame's
        // layout changed overflow, scheduling a follow-up frame only when it did.
        let overflows = self.tabs_scroll.max_offset().x > px(0.);
        let scroll = self.tabs_scroll.clone();
        let entity = cx.entity().downgrade();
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
                                            this.select_tab(item, window, cx)
                                        });
                                    }),
                            );
                        }

                        menu
                    },
                ),
            )
        });

        div()
            .relative()
            .w_full()
            .child(
                TabBar::new("settings-tabs")
                    .underline()
                    .track_scroll(&self.tabs_scroll)
                    .when_some(more_tabs, |bar, more| bar.suffix(more))
                    .with_size(metrics.control_size())
                    .selected_index(tab.index())
                    .on_click(move |index, window, cx| {
                        let Some(&tab) = SettingsTab::ALL.get(*index) else {
                            return;
                        };
                        let _ = view.update(cx, |this, cx| this.select_tab(tab, window, cx));
                    })
                    .children(SettingsTab::ALL.map(|tab| Tab::new().label(tab.label()))),
            )
            .child(
                gpui_kit::canvas(
                    move |_, window, _| {
                        if (scroll.max_offset().x > px(0.)) != overflows {
                            let entity = entity.clone();
                            window.on_next_frame(move |_, cx| {
                                let _ = entity.update(cx, |_, cx| cx.notify());
                            });
                        }
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .top_0()
                .left_0()
                .size_full(),
            )
    }
}

impl Render for SettingsView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let metrics = UiMetrics::read(cx);
        let tab = self.tab;
        let tab_bar = self.render_tab_bar(cx);
        let sections = match tab {
            SettingsTab::General => self.render_general(window, cx),
            SettingsTab::Chat => self.render_chat(window, cx),
            SettingsTab::Shortcuts => self.render_shortcuts(cx),
            SettingsTab::Providers => Vec::new(),
            SettingsTab::Advanced => self.render_advanced(cx),
            SettingsTab::About => about::about_sections(&self.about, cx),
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
                        .children(sections),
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
                self.tab_enter,
                body,
                cx,
            ))
    }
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
        "Keep personal chats out of screen shares, demos, and recordings. Turn off to take a screenshot of Halfstep. Best effort; some capture apps still include it.",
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

/// The summarizing threshold moved by `delta` percent, kept within the accepted range.
fn stepped_compact_at(percent: u8, delta: i16) -> u8 {
    let stepped = (i16::from(percent) + delta).clamp(
        i16::from(MIN_COMPACT_AT_PERCENT),
        i16::from(MAX_COMPACT_AT_PERCENT),
    );

    u8::try_from(stepped).unwrap_or(DEFAULT_COMPACT_AT_PERCENT)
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

#[cfg(test)]
mod advanced_layout_tests {
    use super::{UiMetrics, compaction_setting};
    use gpui_kit::component::{button::Button, h_flex, v_flex};
    use gpui_kit::{
        Context, Render, TestAppContext, VisualTestContext, Window, assets, div, prelude::*, px,
        size,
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
        cx.set_global(UiMetrics::default());
        let (window, _) =
            crate::test_support::open_window(cx, Some(size(px(380.), px(600.))), |_, _| {
                AdvancedHarness
            });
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
        Context, Render, TestAppContext, VisualTestContext, Window, div, prelude::*, px, size,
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
            cx.set_global(UiMetrics {
                density,
                ..UiMetrics::default()
            });
            let (window, _) =
                crate::test_support::open_window(cx, Some(size(px(width), px(400.))), |_, _| {
                    RowHarness
                });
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
        Context, Render, TestAppContext, VisualTestContext, Window, prelude::*, px, size,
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
        cx.set_global(UiMetrics::default());
        let (window, _) =
            crate::test_support::open_window(cx, Some(size(px(380.), px(600.))), |_, _| {
                ScreenSharingHarness
            });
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
mod data_retention_tests {
    use std::{cell::Cell, rc::Rc, time::Duration};

    use gpui_kit::{AppContext as _, TestAppContext, VisualTestContext, px, size};
    use halfstep_providers::Connections;

    use super::{SettingsEvent, SettingsTab, SettingsView, UiMetrics};
    use crate::{
        connections_view::ConnectionsView, model_picker::ModelChoices, settings::Settings,
    };

    #[gpui::test]
    fn advanced_offers_openrouter_zero_data_retention(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        cx.set_global(UiMetrics::default());
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        let (window, view) =
            crate::test_support::open_window(cx, Some(size(px(440.), px(800.))), |window, cx| {
                let connections_view = cx.new(|cx| {
                    ConnectionsView::new(
                        Connections::new().expect("connections need no credentials"),
                        runtime.handle().clone(),
                        None,
                        ModelChoices::default(),
                        None,
                        window,
                        cx,
                    )
                });

                SettingsView::new(&Settings::default(), connections_view, None, window, cx)
            });
        let change = Rc::new(Cell::new(None));
        let mut cx = VisualTestContext::from_window(window, cx);
        cx.update(|window, cx| {
            let change = Rc::clone(&change);
            cx.subscribe(&view, move |_, event, _| {
                if let SettingsEvent::Change(settings) = event {
                    change.set(Some(settings.openrouter_zero_data_retention));
                }
            })
            .detach();
            view.update(cx, |view, cx| {
                view.open(Some(SettingsTab::Advanced), true, window, cx);
            });
            window.draw(cx).clear(cx);
        });

        cx.executor().advance_clock(Duration::from_millis(250));
        cx.update(|window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        });

        for enabled in [true, false] {
            let switch = cx
                .debug_bounds("zero-data-retention-switch")
                .expect("switch laid out");
            let gutter = UiMetrics::default().spacing(20.);
            assert!(switch.right() <= px(440.) - gutter + px(0.5), "{switch:?}");

            cx.simulate_click(switch.center(), Default::default());
            assert_eq!(change.take(), Some(enabled));

            cx.update(|window, cx| {
                view.update(cx, |view, cx| {
                    let settings = Settings {
                        openrouter_zero_data_retention: enabled,
                        ..Settings::default()
                    };
                    view.show_settings(&settings, true, cx);
                });
                window.draw(cx).clear(cx);
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SettingsTab, opacity_after_key, stepped_compact_at};

    #[test]
    fn tabs_run_in_order_with_about_last() {
        let labels = SettingsTab::ALL.map(SettingsTab::label);

        assert_eq!(
            labels,
            [
                "General",
                "Chat",
                "Shortcuts",
                "Providers",
                "Advanced",
                "About"
            ]
        );

        for (index, tab) in SettingsTab::ALL.into_iter().enumerate() {
            assert_eq!(tab.index(), index, "{tab:?}");
        }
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
    fn opacity_keyboard_adjustments_preserve_limits_and_leave_other_keys_alone() {
        assert_eq!(opacity_after_key(50, "left"), Some(50));
        assert_eq!(opacity_after_key(100, "up"), Some(100));
        assert_eq!(opacity_after_key(76, "right"), Some(77));
        assert_eq!(opacity_after_key(76, "pagedown"), Some(66));
        assert_eq!(opacity_after_key(76, "home"), Some(50));
        assert_eq!(opacity_after_key(76, "end"), Some(100));
        assert_eq!(opacity_after_key(76, "enter"), None);
    }
}
