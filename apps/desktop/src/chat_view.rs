use std::{
    borrow::Cow,
    cell::{OnceCell, RefCell},
    future::Future,
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui_kit::base::motion::{Transition, transition};
use gpui_kit::component::ThemeStyled as _;
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, Sizable,
    bubble::{Bubble, BubbleContent, BubbleVariant},
    button::{Button, ButtonVariants},
    h_flex,
    input::{Textarea, TextareaState},
    label::Label,
    marker::{Marker, MarkerContent, MarkerLoadingStyle},
    menu::{DropdownMenu, PopupMenu, PopupMenuItem},
    message::{Message as MessageRow, MessageAlignment, MessageContent, MessageFooter},
    message_scroller::{MessageScroller, MessageScrollerState},
    popover::Popover,
    progress::{Progress, ProgressCircle},
    speech::SpeechState,
    text::{TextView, TextViewState, TextViewStyle},
    v_flex,
};
use gpui_kit::http_client::Url;
use gpui_kit::{
    AnyElement, App, Context, ElementId, Entity, EventEmitter, ExternalPaths, FocusHandle,
    FontWeight, MouseButton, Pixels, Render, SharedString, StyleRefinement, Task, Window, assets,
    div, prelude::*, px, relative,
};
use halfstep_core::{
    BYTES_PER_TOKEN, Backend, ChatEngine, ChatError, ContextUsage, EngineConfig, EngineEvent,
    EngineSettings, InputMode, MAX_IMAGES_PER_MESSAGE, Message, MessageId, MessageStatus,
    ModelSelection, Provider, ReasoningEffort, Role, RunId, RunStatus, SessionId, SessionSnapshot,
    SessionSummary, WebAccess, WorkingStateKind, compose_message, split_message,
};
use halfstep_providers::Connections;
use tokio::runtime::Handle;

use crate::{
    AcceptSuggestion, DismissSuggestion, Hide, SendAlternate, SendMessage, Stop,
    appearance::UiMetrics,
    code_blocks::CodeBlocks,
    composer_keys::{self, ChordRole, ComposerAction, HintItem, ReplyState},
    icon_button,
    model_picker::{self, EffortChoice, FastModels, ModelChoices, ReasoningEfforts},
    settings::{ComposerMode, Density, SendMode, Settings},
    tooltips::tooltip,
    ui_kit,
};

mod attachments;
mod chat_context;
mod context_info;
mod dictation;
mod export;
mod favicons;
mod history;
mod image_intake;
mod outline;
mod pending_tray;
mod reveal;
mod screen_ask;
mod screen_permission;
mod suggestion;
mod timestamps;
mod web;

use attachments::{PendingImage, PendingText};
use chat_context::ChatContextEditor;
use dictation::Dictation;
use pending_tray::QueuedEdit;
use screen_permission::{Retry, ScreenPermission};
use suggestion::Suggestions;

/// A message's actions fade in this quickly when the pointer reaches it.
const ACTIONS_FADE: Duration = Duration::from_millis(150);
/// The longest a screen capture may take before it is given up.
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(15);
/// A capture running this long may be replaced by a new one; most finish in a
/// fraction of a second.
const CAPTURE_STUCK_AFTER: Duration = Duration::from_secs(5);

/// What the conversation puts in the panel header; see [`ChatView::header`].
pub(crate) struct ChatHeader {
    pub title: SharedString,
    pub actions: AnyElement,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReplyCue {
    Running,
    Finished,
    Failed,
}

pub(crate) enum ChatEvent {
    ReplyChanged(SessionId, Option<ReplyCue>),
    ConversationDeleted(SessionId),
    OpenConnections,
    /// Settings' Shortcuts tab, to set the shortcut that opens Halfstep.
    OpenShortcuts,
    /// A model chosen from the composer's menu, without opening Connections.
    ModelPicked(ModelSelection),
    /// Fast mode was turned on or off for a model from the composer.
    FastModelsChanged(FastModels),
    /// A model's thinking effort was chosen from the composer's model menu.
    ReasoningEffortsChanged(ReasoningEfforts),
    /// A screen capture could not be done; the panel has to be in view to say why.
    CaptureFailed,
}

#[derive(Clone)]
enum Screen {
    Conversation,
    History,
    Context,
    ConfirmDelete(SessionSummary),
}

/// What a message's text view holds: what was typed, without attached text, which
/// shows as cards; for a reply, also without the parentheses around citations.
fn displayed(role: Role, content: &str, more: bool) -> Cow<'_, str> {
    let typed = split_message(content).typed;

    match role {
        Role::Assistant => web::without_citation_parens(typed, more),
        Role::User | Role::System => Cow::Borrowed(typed),
    }
}

struct MessageView {
    id: MessageId,
    /// Only replies carry citations; what the user wrote shows as written.
    role: Role,
    /// Whether the transcript shows this message; queued input waits in the tray.
    visible: bool,
    /// The text shown so far; while `revealing`, a prefix of the message's content.
    content: String,
    /// Whether received text is still being released into `content` (see `reveal`).
    revealing: bool,
    /// The diagram or view the reveal is waiting on, which shows as a status meanwhile.
    held: Option<reveal::HeldBlock>,
    /// What `text` holds: `content` without attached text or the parentheses around citations.
    displayed: String,
    /// Made when the row is first drawn, since the transcript draws only the rows in
    /// view and each state parses its text and keeps tasks of its own.
    text: OnceCell<Entity<TextViewState>>,
    code_blocks: CodeBlocks,
    /// When the message was added while the conversation was open, so its row
    /// settles in once; history opened with the conversation shows at once.
    appeared: Option<std::time::Instant>,
    /// Focuses the message's Copy button, whose row shows while it holds focus.
    actions_focus: FocusHandle,
    /// The outline's preview of the message, made on first use and forgotten
    /// when the message's text or attachments change.
    preview: OnceCell<Option<SharedString>>,
}

impl MessageView {
    fn new(
        id: MessageId,
        role: Role,
        visible: bool,
        content: &str,
        more: bool,
        cx: &mut App,
    ) -> Self {
        let displayed = displayed(role, content, more).into_owned();

        Self {
            id,
            role,
            visible,
            content: content.to_owned(),
            revealing: false,
            held: None,
            text: OnceCell::new(),
            displayed,
            code_blocks: CodeBlocks::new(|_| {}),
            appeared: None,
            actions_focus: cx.focus_handle().tab_stop(true),
            preview: OnceCell::new(),
        }
    }

    /// The message's text state, made now if the row was never drawn.
    fn text(&self, cx: &mut App) -> &Entity<TextViewState> {
        self.text
            .get_or_init(|| cx.new(|cx| TextViewState::markdown(&self.displayed, cx)))
    }

    /// Shows `content`, a prefix of the message when `more` text is to come.
    fn show(&mut self, content: &str, more: bool, cx: &mut App) {
        let displayed = displayed(self.role, content, more);
        let suffix = displayed.strip_prefix(self.displayed.as_str());
        let extends = suffix.is_some();

        if let Some(text) = self.text.get() {
            match suffix {
                Some("") => {}
                Some(suffix) => text.update(cx, |state, cx| state.push_str(suffix, cx)),
                None => text.update(cx, |state, cx| state.set_text(&displayed, cx)),
            }
        }

        if !extends {
            self.code_blocks.retain_in(&displayed);
        }

        match suffix {
            Some("") => {}
            Some(suffix) => self.displayed.push_str(suffix),
            None => self.displayed = displayed.into_owned(),
        }
        if let Some(rest) = content.strip_prefix(self.content.as_str()) {
            if !rest.is_empty() {
                self.content.push_str(rest);
            }
        } else {
            self.content.clear();
            self.content.push_str(content);
        }
    }
}

/// The composer's context readout and what it was counted from. Counting walks the
/// retained conversation, so frames that change none of it, such as those releasing
/// streamed words, reuse the last count, and streamed text is added to it.
struct CachedUsage {
    window_tokens: Option<usize>,
    compact_at_percent: u8,
    instructions: String,
    usage: ContextUsage,
    /// Reply text streamed since the count, which a recount would include.
    streamed_bytes: usize,
}

pub(crate) struct ChatView {
    input: Entity<TextareaState>,
    send_mode: SendMode,
    /// Whether no global shortcut opens Halfstep yet, so the empty state offers one.
    needs_toggle_shortcut: bool,
    selection: Option<ModelSelection>,
    model_choices: ModelChoices,
    /// Models whose replies run in the provider's faster, pricier mode.
    fast_models: FastModels,
    /// The thinking effort replies use, per model.
    reasoning_efforts: ReasoningEfforts,
    /// Read for the current model's catalog details, such as its effort levels.
    connections: Connections,
    composer_mode: ComposerMode,
    /// Percent of the model's context at which earlier messages are summarized.
    compact_at_percent: u8,
    /// Provider web tools attached to replies.
    web: WebAccess,
    /// Standing instructions sent before every reply and with suggestions.
    instructions: String,
    engine: Option<ChatEngine>,
    snapshot: Option<SessionSnapshot>,
    /// The open conversation's context usage, until the snapshot or a setting it
    /// counts changes. Cleared whenever `snapshot` is replaced.
    context_usage: RefCell<Option<CachedUsage>>,
    /// Cached summary of the open conversation for the Context screen, cleared with `snapshot`.
    context_info: RefCell<Option<context_info::ConversationInfo>>,
    sessions: Vec<SessionSummary>,
    message_views: Vec<MessageView>,
    /// The transcript's rows: one per message, hidden ones drawn empty.
    scroller: Entity<MessageScrollerState>,
    outline: outline::Outline,
    /// The transcript row under the pointer, whose actions show.
    message_hover: Option<usize>,
    /// The link URL currently hovered in a message's Markdown view, shown as a
    /// browser-style preview pill in the transcript's bottom corner.
    hovered_link: Option<SharedString>,
    history: history::History,
    /// The last transient toast message pushed, inspected by unit tests.
    #[cfg(test)]
    pub(super) last_toast: Option<SharedString>,
    /// Whether times use the 24-hour clock, as the system shows them; read again
    /// each time the window becomes active, since the setting is changed elsewhere.
    clock_24h: bool,
    events_task: Option<Task<()>>,
    /// Releases streamed text on `reveal::TICK`; only alive while text is held back.
    reveal_task: Option<Task<()>>,
    screen: Screen,
    busy: bool,
    error: Option<String>,
    /// The conversation's saved error once dismissed, hidden until it changes.
    dismissed_error: Option<String>,
    notice: Option<String>,
    running_reply: Option<SessionId>,
    capture: screen_ask::Capture,
    screen_permission: ScreenPermission,
    pending_images: Vec<PendingImage>,
    /// Long pasted or dropped text, sent ahead of what is typed.
    pending_texts: Vec<PendingText>,
    queued_edit: Option<QueuedEdit>,
    dictation: Dictation,
    suggestions: Suggestions,
    chat_context: ChatContextEditor,
    /// Whether the composer's text was empty at the last check, so the view
    /// redraws (for the send button) only when that changes, not per keystroke.
    draft_empty: bool,
}

impl EventEmitter<ChatEvent> for ChatView {}

impl ChatView {
    pub(crate) fn refresh_layout(&mut self, cx: &mut Context<Self>) {
        self.scroller
            .update(cx, |scroller, cx| scroller.remeasure(cx));
        cx.notify();
    }

    /// The transcript's scroll state, which follows new text until the reader
    /// scrolls up. Scrolling redraws the view, so the outline tracks the turn read.
    fn new_scroller(count: usize, cx: &mut Context<Self>) -> Entity<MessageScrollerState> {
        let scroller = cx.new(|cx| MessageScrollerState::new(count, cx));
        cx.observe(&scroller, |_, _, cx| cx.notify()).detach();

        scroller
    }

    pub(crate) fn new(
        path: Option<PathBuf>,
        connections: Connections,
        runtime: Handle,
        settings: &Settings,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        favicons::install(runtime.clone(), cx);
        let input =
            cx.new(|cx| TextareaState::new(window, cx).placeholder(suggestion::PLACEHOLDER));
        let dictation = Dictation::new(cx.new(SpeechState::new), &input, window, cx);
        let scroller = Self::new_scroller(0, cx);
        let history = history::new_state(window, cx);
        let mut view = Self {
            input,
            send_mode: settings.send_mode,
            needs_toggle_shortcut: settings.toggle_shortcut.is_none(),
            selection: settings.model_selection.clone(),
            model_choices: ModelChoices {
                favorites: settings.favorite_models.clone(),
                disabled: settings.disabled_providers.clone(),
            },
            fast_models: FastModels(settings.fast_models.clone()),
            reasoning_efforts: ReasoningEfforts(settings.reasoning_efforts.clone()),
            connections: connections.clone(),
            composer_mode: settings.composer_mode,
            compact_at_percent: settings.compact_at_percent,
            web: web_access(settings.web_search),
            instructions: settings.instructions.clone(),
            engine: None,
            snapshot: None,
            context_usage: RefCell::default(),
            context_info: RefCell::default(),
            sessions: Vec::new(),
            message_views: Vec::new(),
            scroller,
            outline: outline::Outline::new(cx),
            message_hover: None,
            hovered_link: None,
            history,
            #[cfg(test)]
            last_toast: None,
            clock_24h: halfstep_macos::uses_24_hour_clock(),
            events_task: None,
            reveal_task: None,
            screen: Screen::Conversation,
            busy: true,
            error: None,
            dismissed_error: None,
            notice: None,
            running_reply: None,
            capture: screen_ask::Capture::default(),
            screen_permission: ScreenPermission::default(),
            pending_images: Vec::new(),
            pending_texts: Vec::new(),
            queued_edit: None,
            dictation,
            suggestions: Suggestions::new(
                settings.suggest_next_message,
                settings.suggestion_model,
                Some(suggestion::Source {
                    connections: connections.clone(),
                    runtime: runtime.clone(),
                }),
            ),
            chat_context: ChatContextEditor::new(window, cx),
            draft_empty: true,
        };
        // The send button reflects whether there is anything to send; redraw only
        // when that changes, not on every keystroke.
        cx.observe(&view.input, |this, input, cx| {
            let empty = ui_kit::rope_is_blank(input.read(cx).text());
            if empty != this.draft_empty {
                this.draft_empty = empty;
                cx.notify();
            }
        })
        .detach();
        cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                return;
            }

            let clock_24h = halfstep_macos::uses_24_hour_clock();
            if clock_24h != this.clock_24h {
                this.clock_24h = clock_24h;
                cx.notify();
            }
        })
        .detach();
        cx.on_blur(&view.outline.focus, window, |this, _, cx| {
            this.outline.cursor = None;
            cx.notify();
        })
        .detach();
        view.open_history(path, connections, runtime, cx);

        view
    }

    fn open_history(
        &mut self,
        path: Option<PathBuf>,
        connections: Connections,
        runtime: Handle,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = path else {
            self.busy = false;
            self.error =
                Some("The local conversation storage directory is unavailable.".to_owned());

            return;
        };
        let compact_at_percent = self.compact_at_percent;
        let web = self.web;
        let settings = self.engine_settings();
        self.events_task = Some(cx.spawn(async move |view, cx| {
            let result = async {
                let config = EngineConfig {
                    compact_at_percent,
                    web,
                    ..EngineConfig::default()
                };
                let engine =
                    ChatEngine::open_with_config(path, Arc::new(connections), &runtime, config)
                        .await?;
                engine.configure(settings).await?;
                let events = engine.subscribe().await?;
                let sessions = engine.list_sessions().await?;
                let (snapshot, unreadable) = open_newest(&engine, &sessions).await?;

                Ok::<_, ChatError>((engine, events, sessions, snapshot, unreadable))
            }
            .await;
            let (engine, events, sessions, snapshot, unreadable) = match result {
                Ok(ready) => ready,
                Err(error) => {
                    let _ = view.update(cx, |this, cx| {
                        this.busy = false;
                        this.error = Some(error.to_string());
                        cx.notify();
                    });

                    return;
                }
            };
            if view
                .update(cx, |this, cx| {
                    this.engine = Some(engine);
                    this.sessions = sessions;
                    this.busy = false;
                    this.apply_snapshot(snapshot, cx);
                    this.error = unreadable;
                })
                .is_err()
            {
                return;
            }

            while let Ok(first) = events.recv().await {
                let mut batch = vec![first];
                while let Ok(next) = events.try_recv() {
                    batch.push(next);
                }
                if view
                    .update(cx, |this, cx| {
                        for event in batch {
                            this.handle_event(event, cx);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    pub(crate) fn set_needs_toggle_shortcut(&mut self, needed: bool, cx: &mut Context<Self>) {
        self.needs_toggle_shortcut = needed;
        cx.notify();
    }

    pub(crate) fn set_send_mode(&mut self, mode: SendMode, cx: &mut Context<Self>) {
        self.send_mode = mode;
        cx.notify();
    }

    /// What the engine takes from this view's settings.
    fn engine_settings(&self) -> EngineSettings {
        EngineSettings {
            compact_at_percent: self.compact_at_percent,
            web: self.web,
            instructions: self.instructions.clone(),
            fast_models: self.fast_models.0.clone(),
            reasoning_efforts: self.reasoning_efforts.0.clone(),
        }
    }

    /// Hands the engine the current settings, from its next request.
    fn configure_engine(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        let settings = self.engine_settings();

        self.report_failure(async move { engine.configure(settings).await }, cx);
    }

    /// Summarizes earlier messages once a request fills `percent` of the model's context.
    pub(crate) fn set_compact_at_percent(&mut self, percent: u8, cx: &mut Context<Self>) {
        self.compact_at_percent = percent;
        self.configure_engine(cx);
        cx.notify();
    }

    /// Lets replies use the provider's own web search and page reading, from the next reply.
    pub(crate) fn set_web_search(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.web = web_access(enabled);
        self.configure_engine(cx);
    }

    /// Sends `text` before every later reply in every conversation, and with suggestions.
    pub(crate) fn set_instructions(&mut self, text: String, cx: &mut Context<Self>) {
        if self.instructions != text {
            self.instructions = text;
            self.configure_engine(cx);
        }
    }

    pub(crate) fn pause_for_connection_change(
        &mut self,
        provider: Provider,
        reply: async_channel::Sender<Result<(), ChatError>>,
        cx: &mut Context<Self>,
    ) {
        if self.connections.credential_id(provider).is_some() {
            self.suggestions.cancel_pending(provider);
        }

        let engine = self.engine.clone();
        let id = self
            .snapshot
            .as_ref()
            .filter(|session| unfinished_work_uses(session, provider))
            .map(|session| session.id);
        cx.spawn(async move |_, _| {
            let result = match (engine, id) {
                (Some(engine), Some(id)) => engine.stop(id).await.map(|_| ()),
                _ => Ok(()),
            };
            let _ = reply.send(result).await;
        })
        .detach();
    }

    pub(crate) fn set_selection(
        &mut self,
        selection: Option<ModelSelection>,
        cx: &mut Context<Self>,
    ) {
        self.selection = selection;
        cx.notify();
    }

    pub(crate) fn set_model_choices(&mut self, choices: ModelChoices, cx: &mut Context<Self>) {
        for &provider in &choices.disabled {
            self.suggestions.cancel_pending(provider);
        }

        self.model_choices = choices;
        cx.notify();
    }

    /// Turns fast mode on or off for the current model, from its next reply.
    fn toggle_fast_mode(&mut self, cx: &mut Context<Self>) {
        let Some(selection) = self.selection.clone() else {
            return;
        };
        let on = !self.fast_models.is_on(&selection);
        self.fast_models.set(&selection, on);
        cx.emit(ChatEvent::FastModelsChanged(self.fast_models.clone()));
        self.configure_engine(cx);
        cx.notify();
    }

    /// The current model's effort levels and the level in effect; `None` when the
    /// model takes no effort level.
    fn effort_choice(&self) -> Option<EffortChoice> {
        let selection = self.selection.as_ref()?;
        let metadata = self.connections.model_metadata(selection);
        let levels = halfstep_providers::reasoning_levels(selection, &metadata)?;

        Some(EffortChoice::new(
            levels,
            self.reasoning_efforts.get(selection),
        ))
    }

    /// Chooses the current model's thinking effort, from its next reply; `None`
    /// returns it to the provider's default.
    fn set_reasoning_effort(&mut self, effort: Option<ReasoningEffort>, cx: &mut Context<Self>) {
        let Some(selection) = self.selection.clone() else {
            return;
        };

        self.reasoning_efforts.set(&selection, effort);
        cx.emit(ChatEvent::ReasoningEffortsChanged(
            self.reasoning_efforts.clone(),
        ));
        self.configure_engine(cx);
        cx.notify();
    }

    fn pick_model(&mut self, selection: ModelSelection, cx: &mut Context<Self>) {
        self.selection = Some(selection.clone());
        self.error = None;
        cx.emit(ChatEvent::ModelPicked(selection));
        cx.notify();
    }

    fn model_menu(
        &self,
        effort: Option<EffortChoice>,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let groups = self.model_choices.menu_groups(self.selection.as_ref());
        let current = self.selection.clone();
        let picker = cx.weak_entity();
        let effort_picker = cx.weak_entity();
        let actions = model_picker::MenuActions {
            pick_model: Rc::new(move |selection, _: &mut Window, cx: &mut App| {
                let _ = picker.update(cx, |this, cx| this.pick_model(selection, cx));
            }),
            pick_effort: Rc::new(move |effort, _: &mut Window, cx: &mut App| {
                let _ = effort_picker.update(cx, |this, cx| this.set_reasoning_effort(effort, cx));
            }),
        };

        move |menu, window, cx| {
            model_picker::build_menu(
                menu,
                &groups,
                current.as_ref(),
                effort.as_ref(),
                &actions,
                window,
                cx,
            )
        }
    }

    pub(crate) fn focus_input(&self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.screen, Screen::Conversation) {
            self.input.update(cx, |input, cx| input.focus(window, cx));
        }
    }

    pub(crate) fn shows_conversation(&self, id: SessionId) -> bool {
        matches!(self.screen, Screen::Conversation)
            && self
                .snapshot
                .as_ref()
                .is_some_and(|session| session.id == id)
    }

    fn handle_event(&mut self, event: EngineEvent, cx: &mut Context<Self>) {
        match event {
            EngineEvent::SessionChanged(snapshot) => {
                if let Some(current) = self
                    .snapshot
                    .as_ref()
                    .filter(|current| current.id == snapshot.id)
                {
                    let before = current
                        .runs
                        .last()
                        .filter(|run| run.status == RunStatus::Complete)
                        .map(|run| run.assistant_id);
                    self.offer_suggestion(before, &snapshot);
                    self.apply_snapshot(snapshot, cx);
                } else {
                    self.update_summary(&snapshot);
                    if matches!(self.screen, Screen::History) {
                        cx.notify();
                    }
                }
            }
            EngineEvent::ReplyStatus { session, status } => {
                let cue = match status {
                    RunStatus::Running if self.running_reply == Some(session) => return,
                    RunStatus::Running => Some(ReplyCue::Running),
                    RunStatus::Complete => Some(ReplyCue::Finished),
                    RunStatus::Failed | RunStatus::Interrupted => Some(ReplyCue::Failed),
                    RunStatus::Stopped => None,
                };
                self.running_reply = (status == RunStatus::Running).then_some(session);
                cx.emit(ChatEvent::ReplyChanged(session, cue));
                cx.notify();
            }
            EngineEvent::ReplyStreamed {
                session,
                run,
                from,
                text,
            } => self.apply_streamed(session, run, from, &text, cx),
            EngineEvent::SessionDeleted(id) => {
                self.sessions.retain(|session| session.id != id);
                self.forget_chat_context(id);
                if self.running_reply == Some(id) {
                    self.running_reply = None;
                }
                cx.emit(ChatEvent::ConversationDeleted(id));

                if self
                    .snapshot
                    .as_ref()
                    .is_some_and(|current| current.id == id)
                {
                    self.snapshot = None;
                    self.context_usage.get_mut().take();
                    self.context_info.get_mut().take();
                    self.message_views.clear();
                    self.scroller
                        .update(cx, |scroller, cx| scroller.reset(0, cx));
                }
                cx.notify();
            }
            EngineEvent::StorageFailed(error) => {
                self.error = Some(error.to_string());
                cx.notify();
            }
        }
    }

    fn update_summary(&mut self, snapshot: &SessionSnapshot) {
        let summary = SessionSummary {
            id: snapshot.id,
            title: snapshot.title.clone(),
            updated_at_ms: snapshot.updated_at_ms,
            paused: snapshot.paused,
            pending_count: snapshot.pending.len(),
            message_count: snapshot.messages.len(),
            has_chat_context: snapshot.chat_context.is_some(),
        };
        match self
            .sessions
            .iter_mut()
            .find(|session| session.id == snapshot.id)
        {
            Some(existing) => *existing = summary,
            None => self.sessions.push(summary),
        }
        self.sessions
            .sort_by_key(|session| std::cmp::Reverse(session.updated_at_ms));
    }

    fn apply_snapshot(&mut self, snapshot: SessionSnapshot, cx: &mut Context<Self>) {
        if snapshot.last_error != self.dismissed_error {
            self.dismissed_error = None;
        }
        let switched = self
            .snapshot
            .as_ref()
            .is_none_or(|current| current.id != snapshot.id);
        if switched {
            self.message_views.clear();
            self.outline.hover = None;
            self.outline.cursor = None;
            self.message_hover = None;
            self.hovered_link = None;
            self.outline.rows.borrow_mut().forget_overflow();
            self.scroller
                .update(cx, |scroller, cx| scroller.reset(0, cx));
        }
        // Withdrawn queued messages leave the transcript; rebuild from the first change.
        let retained = self
            .message_views
            .iter()
            .zip(&snapshot.messages)
            .take_while(|(view, message)| view.id == message.id)
            .count();
        if retained < self.message_views.len() {
            let removed = self.message_views.len() - retained;
            self.message_views.truncate(retained);
            self.scroller.update(cx, |scroller, cx| {
                scroller.splice(retained..retained + removed, 0, cx)
            });
        }
        let previous_count = self.message_views.len();

        let mut reveal = false;

        for (index, message) in snapshot.messages.iter().enumerate() {
            let visible = in_transcript(&snapshot, message);
            if let Some(view) = self.message_views.get_mut(index) {
                // A message leaving the tray, or a reply hidden when stopped empty,
                // changes height without changing text.
                if view.visible != visible {
                    view.visible = visible;
                    self.scroller
                        .update(cx, |scroller, cx| scroller.splice(index..index + 1, 1, cx));
                }
                let previous = self
                    .snapshot
                    .as_ref()
                    .and_then(|session| session.messages.get(index))
                    .filter(|previous| previous.id == message.id);
                let rewritten = previous.is_none_or(|previous| {
                    previous.content != message.content || previous.images != message.images
                });
                if rewritten {
                    view.preview.take();
                }
                // A reply that stops or fails gains its note without new text.
                let restated = previous.is_some_and(|previous| previous.status != message.status);
                if restated {
                    self.scroller.update(cx, |scroller, cx| {
                        scroller.remeasure_items(index..index + 1, cx)
                    });
                }
                if view.id != message.id || view.content == message.content {
                    let settled = view.revealing && !paces(message) && view.id == message.id;
                    view.revealing &= paces(message);
                    // Everything was shown while more was expected, which held back
                    // an unfinished citation group or treated a lone backtick as code.
                    if settled {
                        view.show(&message.content, false, cx);
                        self.scroller.update(cx, |scroller, cx| {
                            scroller.remeasure_items(index..index + 1, cx)
                        });
                    }
                    continue;
                }

                // A finished reply drains what is held; Stop and failure show it at once.
                let extends = message.content.starts_with(&view.content);
                let draining = view.revealing && message.status == MessageStatus::Complete;
                if extends && (paces(message) || draining) {
                    view.revealing = true;
                    reveal = true;
                    continue;
                }

                view.revealing = false;
                view.show(
                    &message.content,
                    message.status == MessageStatus::Streaming,
                    cx,
                );
                // Unlike a splice, this keeps a reader scrolled inside the message in place.
                self.scroller.update(cx, |scroller, cx| {
                    scroller.remeasure_items(index..index + 1, cx)
                });
            } else {
                // A reply that starts streaming here is revealed from its first word; one
                // already under way when its conversation opens shows what has arrived.
                let revealing = paces(message);
                let shown = if revealing && !switched {
                    ""
                } else {
                    message.content.as_str()
                };
                reveal |= revealing;
                let owner = cx.weak_entity();
                let more = message.status == MessageStatus::Streaming || revealing;
                self.message_views.push(MessageView {
                    revealing,
                    appeared: (!switched).then(std::time::Instant::now),
                    code_blocks: CodeBlocks::new(move |cx| {
                        let _ = owner.update(cx, |this, cx| {
                            this.scroller.update(cx, |scroller, cx| {
                                scroller.remeasure_items(index..index + 1, cx)
                            });
                            cx.notify();
                        });
                    }),
                    ..MessageView::new(message.id, message.role, visible, shown, more, cx)
                });
            }
        }

        let added = self.message_views.len() - previous_count;
        if added > 0 {
            self.scroller.update(cx, |scroller, cx| {
                scroller.splice(previous_count..previous_count, added, cx)
            });
        }
        self.update_summary(&snapshot);
        self.snapshot = Some(snapshot);
        self.context_usage.get_mut().take();
        self.context_info.get_mut().take();
        if reveal {
            self.start_reveal(cx);
        }
        if switched {
            self.scroller
                .update(cx, |scroller, cx| scroller.scroll_to_end(cx));
        }
        cx.notify();
    }

    /// Appends streamed reply text to the open conversation, touching only the
    /// reply's row. Text an applied snapshot already holds is skipped; a gap means an
    /// event was missed, so the conversation is loaded again.
    fn apply_streamed(
        &mut self,
        id: SessionId,
        run: RunId,
        from: usize,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.snapshot.as_mut().filter(|session| session.id == id) else {
            return;
        };
        let Some(index) = session
            .messages
            .iter()
            .rposition(|message| message.run_id == Some(run) && message.role == Role::Assistant)
        else {
            self.reload(id, cx);

            return;
        };
        let held = session.messages[index].content.len();

        if from + text.len() <= held {
            return;
        }

        let Some(rest) = (from <= held).then(|| text.get(held - from..)).flatten() else {
            self.reload(id, cx);

            return;
        };

        session.append_streamed(run, held, rest);
        if let Some(cached) = self.context_usage.get_mut() {
            cached.streamed_bytes += rest.len();
        }

        let message = &session.messages[index];
        let Some(view) = self
            .message_views
            .get_mut(index)
            .filter(|view| view.id == message.id)
        else {
            self.reload(id, cx);

            return;
        };
        // The outline preview only uses the opening lines (~240 chars); stop invalidating it
        // on every streamed token once the reply is already well past that prefix.
        if held < 1024 {
            view.preview.take();
        }
        let was_revealing = view.revealing;
        let paced = paces(message) && (was_revealing || view.content.len() == held);

        if paced {
            view.revealing = true;
            let ticker_running = self.reveal_task.is_some();
            self.start_reveal(cx);
            // When text is buffered behind an already-running 33 ms reveal ticker, the
            // visible text has not changed yet; let the next tick drive the repaint.
            if !was_revealing || !ticker_running {
                cx.notify();
            }
        } else {
            view.revealing = false;
            view.show(
                &message.content,
                message.status == MessageStatus::Streaming,
                cx,
            );
            self.scroller.update(cx, |scroller, cx| {
                scroller.remeasure_items(index..index + 1, cx)
            });
            cx.notify();
        }
    }

    /// Loads the open conversation again, after a missed event left it behind.
    fn reload(&mut self, id: SessionId, cx: &mut Context<Self>) {
        let Some(engine) = self.engine.clone() else {
            return;
        };

        cx.spawn(async move |view, cx| {
            let Ok(snapshot) = engine.session(id).await else {
                return;
            };
            let _ = view.update(cx, |this, cx| {
                if this.snapshot.as_ref().is_some_and(|open| open.id == id) {
                    this.apply_snapshot(snapshot, cx);
                }
            });
        })
        .detach();
    }

    /// Starts the release ticker unless it is running; it stops itself once nothing
    /// received is held back, so an idle conversation has no timer.
    fn start_reveal(&mut self, cx: &mut Context<Self>) {
        if self.reveal_task.is_some() {
            return;
        }

        let executor = cx.background_executor().clone();
        self.reveal_task = Some(cx.spawn(async move |view, cx| {
            let mut last = executor.now();
            loop {
                executor.timer(reveal::TICK).await;
                let now = executor.now();
                let elapsed = now.saturating_duration_since(last);
                last = now;

                let more = view.update(cx, |this, cx| {
                    let more = this.advance_reveal(elapsed, cx);
                    if !more {
                        this.reveal_task = None;
                    }

                    more
                });
                if !matches!(more, Ok(true)) {
                    break;
                }
            }
        }));
    }

    /// Releases the text due after `elapsed`. Returns whether more is already waiting.
    fn advance_reveal(&mut self, elapsed: Duration, cx: &mut Context<Self>) -> bool {
        let Some(session) = &self.snapshot else {
            return false;
        };
        let scroller = self.scroller.clone();
        let mut waiting = false;
        let mut changed = false;

        for (index, view) in self.message_views.iter_mut().enumerate() {
            if !view.revealing {
                continue;
            }
            let Some(message) = session
                .messages
                .get(index)
                .filter(|message| message.id == view.id)
            else {
                view.revealing = false;
                continue;
            };

            let streaming = message.status == MessageStatus::Streaming;
            let shown = view.content.len();
            let (end, stable) = reveal::advance(&message.content, shown, streaming, elapsed);
            let mut resized = end > shown;
            if resized {
                view.show(
                    &message.content[..end],
                    streaming || end < message.content.len(),
                    cx,
                );
            }

            if !streaming && end == message.content.len() {
                view.revealing = false;
                changed = true;
            }

            let held = (view.revealing && stable <= end)
                .then(|| reveal::held_block(&message.content, end))
                .flatten();
            if held != view.held {
                view.held = held;
                resized = true;
            }
            if resized {
                scroller.update(cx, |scroller, cx| {
                    scroller.remeasure_items(index..index + 1, cx)
                });
                changed = true;
            }
            waiting |= view.revealing && stable > end;
        }
        if changed {
            cx.notify();
        }

        waiting
    }

    /// The date shown above a message: on the first message the transcript shows,
    /// and on the first of each later day.
    fn day_marker(&self, session: &SessionSnapshot, index: usize) -> Option<String> {
        let message = session.messages.get(index)?;
        let at = halfstep_macos::local_time(message.created_at_ms);
        let previous = session.messages[..index]
            .iter()
            .zip(&self.message_views)
            .rev()
            .find(|(_, view)| view.visible)
            .map(|(earlier, _)| earlier);
        if previous.is_some_and(|earlier| {
            timestamps::same_day(halfstep_macos::local_time(earlier.created_at_ms), at)
        }) {
            return None;
        }

        Some(timestamps::day_label(
            at,
            halfstep_macos::local_time(now_ms()),
        ))
    }

    fn is_streaming(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(SessionSnapshot::is_running)
    }

    fn is_compacting(&self) -> bool {
        self.snapshot
            .as_ref()
            .is_some_and(|session| session.compacting)
    }

    fn is_paused(&self) -> bool {
        self.snapshot.as_ref().is_some_and(|session| session.paused)
    }

    fn reply_state(&self) -> ReplyState {
        let waiting = self
            .snapshot
            .as_ref()
            .is_some_and(|session| !session.pending.is_empty());

        if self.is_streaming() || waiting {
            ReplyState::Working
        } else {
            ReplyState::Idle
        }
    }

    /// What Return does while a reply runs; the other mode stays on the alternate
    /// chord. Chosen in Settings.
    pub(crate) fn set_composer_mode(&mut self, mode: ComposerMode, cx: &mut Context<Self>) {
        self.composer_mode = mode;
        cx.notify();
    }

    /// Sends the composer text with the mode the chord stands for.
    pub(crate) fn submit(&mut self, role: ChordRole, window: &mut Window, cx: &mut Context<Self>) {
        let mode = match composer_keys::role_action(role, self.composer_mode, self.reply_state()) {
            ComposerAction::Newline => return,
            ComposerAction::Send => InputMode::from(self.composer_mode),
            ComposerAction::Queue => InputMode::Queue,
            ComposerAction::Steer => InputMode::Steer,
        };
        if self.busy || self.capture.running {
            return;
        }
        let text = self.input.read(cx).value().to_string();
        if text.trim().is_empty() && self.pending_images.is_empty() && self.pending_texts.is_empty()
        {
            return;
        }
        let Some(selection) = self.selection.clone() else {
            self.error = Some("Connect a provider and choose a model before sending.".to_owned());
            cx.emit(ChatEvent::OpenConnections);
            cx.notify();

            return;
        };
        let Some((engine, session_id)) = self.open_session() else {
            return;
        };
        let images = self
            .pending_images
            .iter()
            .map(|image| image.input.clone())
            .collect();
        let typed = if text.trim().is_empty() { "" } else { &text };
        let content = compose_message(
            self.pending_texts
                .iter()
                .map(|draft| (draft.name.as_str(), draft.text.as_str())),
            typed,
        );
        let paused = self.reply_paused_by(session_id);
        self.busy = true;
        self.error = None;
        self.notice = None;
        cx.notify();
        cx.spawn_in(window, async move |view, cx| {
            let result = engine
                .submit_with_images(session_id, content, mode, selection, images)
                .await;
            let _ = view.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(_) => {
                        this.note_paused_reply(paused, window, cx);
                        attachments::release_drafts(std::mem::take(&mut this.pending_images), cx);
                        this.pending_texts.clear();
                        if this.input.read(cx).value().as_ref() == text {
                            this.input
                                .update(cx, |input, cx| input.set_value("", window, cx));
                        }
                        this.scroller
                            .update(cx, |scroller, cx| scroller.scroll_to_end(cx));
                    }
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The title of the conversation whose reply a send to `id` pauses, if another
    /// one is replying.
    fn reply_paused_by(&self, id: SessionId) -> Option<String> {
        let replying = self.running_reply.filter(|replying| *replying != id)?;
        self.sessions
            .iter()
            .find(|session| session.id == replying)
            .map(|session| session.title.clone())
    }

    /// Says which conversation's reply a send just paused, since it happened out
    /// of sight.
    fn note_paused_reply(
        &mut self,
        title: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(title) = title {
            self.show_notice(
                format!("Paused the reply in “{title}”. Resume it there."),
                window,
                cx,
            );
        }
    }

    /// [`Self::session_command`] for a command that starts a reply here, which
    /// pauses one running in another conversation.
    fn replying_command(
        &mut self,
        id: SessionId,
        operation: impl Future<Output = Result<SessionSnapshot, ChatError>> + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let paused = self.reply_paused_by(id);
        self.error = None;
        cx.spawn_in(window, async move |view, cx| {
            let result = operation.await;
            let _ = view.update_in(cx, |this, window, cx| {
                match result {
                    Ok(_) => this.note_paused_reply(paused, window, cx),
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn session_command(
        &mut self,
        operation: impl Future<Output = Result<SessionSnapshot, ChatError>> + 'static,
        cx: &mut Context<Self>,
    ) {
        self.error = None;
        self.report_failure(operation, cx);
    }

    /// Runs `operation` and shows its error, if it fails, under the composer.
    fn report_failure<T: 'static>(
        &mut self,
        operation: impl Future<Output = Result<T, ChatError>> + 'static,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |view, cx| {
            if let Err(error) = operation.await {
                let _ = view.update(cx, |this, cx| {
                    this.error = Some(error.to_string());
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// The engine and the open conversation, once both are ready.
    fn open_session(&self) -> Option<(ChatEngine, SessionId)> {
        Some((self.engine.clone()?, self.snapshot.as_ref()?.id))
    }

    pub(crate) fn stop(&mut self, cx: &mut Context<Self>) {
        let Some((engine, id)) = self.open_session() else {
            return;
        };
        if !self.snapshot.as_ref().is_some_and(has_unfinished_work) {
            return;
        }
        self.session_command(async move { engine.stop(id).await }, cx);
    }

    fn resume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = self.selection.clone() else {
            self.error = Some("Connect a provider and choose a model before resuming.".to_owned());
            cx.emit(ChatEvent::OpenConnections);
            cx.notify();

            return;
        };
        let Some((engine, id)) = self.open_session() else {
            return;
        };
        self.replying_command(
            id,
            async move { engine.resume_with_selection(id, selection).await },
            window,
            cx,
        );
    }

    fn steer_now(&mut self, message: MessageId, window: &mut Window, cx: &mut Context<Self>) {
        let Some((engine, id)) = self.open_session() else {
            return;
        };
        self.replying_command(
            id,
            async move { engine.steer_now(id, message).await },
            window,
            cx,
        );
    }

    fn remove_queued(&mut self, message: MessageId, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(engine), Some(session)) = (self.engine.clone(), self.snapshot.as_ref()) else {
            return;
        };
        let id = session.id;
        // Removing the row being edited also ends its hold in the engine.
        if self
            .queued_edit
            .as_ref()
            .is_some_and(|edit| edit.message() == message)
        {
            self.queued_edit = None;
        }
        self.error = None;
        cx.spawn_in(window, async move |view, cx| {
            let result = engine.remove_queued(id, message).await;
            let _ = view.update_in(cx, |this, _, cx| match result {
                Ok(_) => {}
                Err(error) => {
                    this.error = Some(error.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Unpins every source of one pinned text, so duplicates leave together.
    fn unpin(&mut self, sources: Vec<MessageId>, cx: &mut Context<Self>) {
        let Some((engine, id)) = self.open_session() else {
            return;
        };
        self.session_command(
            async move {
                let mut latest = engine.session(id).await?;

                for source in sources {
                    latest = engine.unpin(id, source).await?;
                }

                Ok(latest)
            },
            cx,
        );
    }

    /// Whether the open conversation is still a new one, with no messages and no chat
    /// context, saved or not, so New conversation can stay in it.
    fn open_conversation_is_new(&self, cx: &App) -> bool {
        self.snapshot.as_ref().is_some_and(|session| {
            session.messages.is_empty()
                && session.pending.is_empty()
                && session.chat_context.is_none()
                && !self.unsaved_context_sessions(cx).contains(&session.id)
        })
    }

    pub(crate) fn new_conversation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        if self.busy {
            return;
        }
        self.leave_queued_edit(window, cx);
        if self.open_conversation_is_new(cx) {
            self.back_to_conversation(window, cx);

            return;
        }
        self.busy = true;
        cx.spawn_in(window, async move |view, cx| {
            let result = engine.create_session(history::UNTITLED.to_owned()).await;
            let _ = view.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(snapshot) => {
                        this.screen = Screen::Conversation;
                        this.error = None;
                        this.notice = None;
                        this.apply_snapshot(snapshot, cx);
                        this.focus_input(window, cx);
                    }
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn select_conversation(&mut self, id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        if self.busy {
            return;
        }
        self.leave_queued_edit(window, cx);
        self.busy = true;
        // A reply keeps running in the conversation left behind; only sending here
        // pauses it.
        cx.spawn_in(window, async move |view, cx| {
            let result = engine.session(id).await;
            let _ = view.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(snapshot) => {
                        this.screen = Screen::Conversation;
                        this.error = None;
                        this.notice = None;
                        this.apply_snapshot(snapshot, cx);
                        this.focus_input(window, cx);
                    }
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn delete_conversation(&mut self, id: SessionId, window: &mut Window, cx: &mut Context<Self>) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        if self.busy {
            return;
        }
        self.cancel_queued_edit(cx);
        let selected = self.snapshot.as_ref().map(|session| session.id);
        self.busy = true;
        cx.spawn_in(window, async move |view, cx| {
            let result = async {
                engine.delete_session(id).await?;
                let sessions = engine.list_sessions().await?;
                let replacement = if selected == Some(id) {
                    Some(open_newest(&engine, &sessions).await?)
                } else {
                    None
                };

                Ok::<_, ChatError>((sessions, replacement))
            }
            .await;
            let _ = view.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok((sessions, replacement)) => {
                        this.sessions = sessions;
                        this.error = None;
                        if let Some((snapshot, unreadable)) = replacement {
                            this.apply_snapshot(snapshot, cx);
                            this.error = unreadable;
                        }
                        if matches!(this.screen, Screen::ConfirmDelete(_)) {
                            this.finish_delete(window, cx);
                        }
                    }
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Whether a capture is under way and still within the time a capture takes.
    /// One running longer is treated as stuck, so a new capture can replace it.
    fn capture_in_flight(&self) -> bool {
        self.capture.running
            && self
                .capture
                .started
                .is_some_and(|started| started.elapsed() < CAPTURE_STUCK_AFTER)
    }

    /// Captures `display_id`, giving up after [`CAPTURE_TIMEOUT`]: macOS may never
    /// answer, and a capture under way holds back sending. Replacing
    /// `capture_task` drops a stuck capture's result.
    fn begin_capture(
        &mut self,
        display_id: u32,
        cx: &mut Context<Self>,
    ) -> impl Future<Output = Result<halfstep_macos::CapturedImage, halfstep_macos::CaptureError>> + use<>
    {
        self.capture.running = true;
        self.capture.started = Some(Instant::now());

        #[cfg(not(test))]
        let capture = halfstep_macos::capture_display(display_id);
        #[cfg(test)]
        let capture = {
            self.capture.requested_displays.push(display_id);
            std::future::ready(Err(halfstep_macos::CaptureError::PermissionDenied))
        };

        let (sender, receiver) = async_channel::bounded(1);
        let captured = sender.clone();
        cx.spawn(async move |_, _| {
            let _ = captured.try_send(capture.await);
        })
        .detach();
        let timer = cx.background_executor().timer(CAPTURE_TIMEOUT);
        cx.background_spawn(async move {
            timer.await;
            let _ = sender.try_send(Err(halfstep_macos::CaptureError::TimedOut));
        })
        .detach();

        async move {
            receiver
                .recv()
                .await
                .unwrap_or(Err(halfstep_macos::CaptureError::CompletionDropped))
        }
    }

    /// Captures `display_id` into the draft.
    fn capture_screen(&mut self, display_id: u32, cx: &mut Context<Self>) -> bool {
        if self.capture_in_flight()
            || self.busy
            || self.pending_images.len() >= MAX_IMAGES_PER_MESSAGE
        {
            return false;
        }
        self.error = None;
        let capture = self.begin_capture(display_id, cx);
        self.capture.task = Some(cx.spawn(async move |view, cx| {
            let result = capture.await;
            let thumbnail = match &result {
                Ok(capture) => {
                    let jpeg = capture.jpeg.clone();
                    cx.background_spawn(async move { image_intake::thumbnail(&jpeg, "image/jpeg") })
                        .await
                }
                Err(_) => None,
            };
            let _ = view.update(cx, |this, cx| {
                this.capture.running = false;
                this.notice = None;
                let failed = result.is_err();

                match result {
                    Ok(capture) => {
                        this.screen_permission.captured();
                        this.pending_images
                            .push(PendingImage::from_capture(capture, thumbnail));
                    }
                    Err(halfstep_macos::CaptureError::PermissionDenied) => {
                        this.screen_permission.denied(Retry::Draft { display_id })
                    }
                    Err(error) => {
                        this.screen_permission.failed(error.to_string());
                        this.error = Some(error.to_string());
                    }
                }

                if failed {
                    this.screen = Screen::Conversation;
                    cx.emit(ChatEvent::CaptureFailed);
                }
                cx.notify();
            });
        }));
        cx.notify();

        true
    }

    /// Returns from Conversations or the context view to the conversation.
    pub(crate) fn back_to_conversation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.screen = Screen::Conversation;
        self.focus_input(window, cx);
        cx.notify();
    }

    /// Opens Conversations, or goes back from them.
    pub(crate) fn toggle_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }

        if matches!(self.screen, Screen::History | Screen::ConfirmDelete(_)) {
            self.back_to_conversation(window, cx);
        } else {
            self.show_history(window, cx);
        }
    }

    /// Escape in the conversation cancels one thing at a time: the suggestion,
    /// then dictation, then collapses the panel.
    fn escape_conversation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.visible_suggestion(cx).is_some() {
            self.dismiss_suggestion(cx);
        } else if self.dictation.state.read(cx).status().is_active() {
            self.stop_dictation(cx);
        } else {
            window.dispatch_action(Box::new(Hide), cx);
        }
    }

    /// The conversation's part of the panel header, which shares one row with the
    /// logo and the window buttons: the screen's title, a way back from the other
    /// screens, and the conversation's buttons.
    pub(crate) fn header(&self, cx: &mut Context<Self>) -> ChatHeader {
        let metrics = UiMetrics::read(cx);
        let title = match self.screen {
            Screen::Conversation => self
                .snapshot
                .as_ref()
                .map_or("Conversation", |session| session.title.as_str()),
            Screen::History | Screen::ConfirmDelete(_) => "Conversations",
            Screen::Context => "Context",
        };
        // No back button moves the title: the button that opened a screen stays
        // selected on it, and a second click in the same place goes back, as the
        // Settings button does. Escape goes back too.
        let in_history = matches!(self.screen, Screen::History | Screen::ConfirmDelete(_));
        let in_context = matches!(self.screen, Screen::Context);
        let actions = h_flex()
            .debug_selector(|| "chat-header-actions".to_owned())
            .flex_shrink_0()
            .gap(metrics.text(4.))
            .child(
                icon_button(
                    "history",
                    assets::IconName::Clock,
                    if in_history {
                        "Back to conversation"
                    } else {
                        "Conversations"
                    },
                )
                .shortcut("cmd-y")
                .selected(in_history)
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, window, cx| this.toggle_history(window, cx))),
            )
            .child(
                icon_button(
                    "new-conversation",
                    assets::IconName::SquarePen,
                    "New conversation",
                )
                .shortcut("cmd-n")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, window, cx| this.new_conversation(window, cx))),
            )
            .child(
                div()
                    .relative()
                    .child(
                        icon_button(
                            "context",
                            assets::IconName::ListTree,
                            if in_context {
                                "Back to conversation"
                            } else {
                                "Context"
                            },
                        )
                        .selected(in_context)
                        .disabled(self.snapshot.is_none())
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if in_context {
                                    this.back_to_conversation(window, cx);
                                } else {
                                    this.leave_queued_edit(window, cx);
                                    this.open_context(window, cx);
                                }
                            },
                        )),
                    )
                    .when(self.has_chat_context(), |this| {
                        this.child(
                            div()
                                .absolute()
                                .top(metrics.spacing(3.))
                                .right(metrics.spacing(3.))
                                .size(metrics.spacing(6.))
                                .rounded_full()
                                .bg(cx.theme().primary),
                        )
                    }),
            )
            .into_any_element();

        ChatHeader {
            title: SharedString::from(title.to_owned()),
            actions,
        }
    }

    /// How full the next request's context is, counted again only when the
    /// conversation, the model's window, the compaction threshold or the
    /// instructions changed since the last count.
    fn context_usage(&self) -> ContextUsage {
        let Some(session) = &self.snapshot else {
            return ContextUsage::default();
        };
        let window_tokens = self
            .selection
            .as_ref()
            .and_then(halfstep_providers::context_window);
        let mut cached = self.context_usage.borrow_mut();

        if let Some(cached) = cached.as_ref().filter(|cached| {
            cached.window_tokens == window_tokens
                && cached.compact_at_percent == self.compact_at_percent
                && cached.instructions == self.instructions
        }) {
            let mut usage = cached.usage;
            usage.estimated_tokens += cached.streamed_bytes.div_ceil(BYTES_PER_TOKEN);

            return usage;
        }

        let usage =
            session.context_usage(window_tokens, self.compact_at_percent, &self.instructions);
        *cached = Some(CachedUsage {
            window_tokens,
            compact_at_percent: self.compact_at_percent,
            instructions: self.instructions.clone(),
            usage,
            streamed_bytes: 0,
        });

        usage
    }

    /// Whether a message's Copy and time show. They fade in while the pointer is
    /// over the message, never while a reply is still being written; their row is
    /// always laid out, so nothing shifts. A message with a status note, such as
    /// Stopped, keeps them shown beside it, since there is something to act on.
    /// Copy stays a tab stop while hidden, so the row also shows while Copy holds
    /// focus, and focus never sits on something unseen.
    fn shows_actions(&self, index: usize, noted: bool, writing: bool, window: &Window) -> bool {
        let pointed = (self.message_hover == Some(index) || noted) && !writing;

        pointed || self.message_views[index].actions_focus.is_focused(window)
    }

    /// The error under the composer: this view's own, or else the conversation's
    /// saved one unless it was dismissed.
    fn visible_error(&self) -> Option<String> {
        let saved = self
            .snapshot
            .as_ref()
            .and_then(|session| session.last_error.as_ref())
            .filter(|saved| self.dismissed_error.as_ref() != Some(*saved));

        self.error.as_ref().or(saved).cloned()
    }

    /// Shows `text` as a non-closable Kit notification that autohides, so it never
    /// moves the composer. Notices asking for an action are set directly and stay.
    fn show_notice(
        &mut self,
        text: impl Into<SharedString>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.show_toast(text, export::ToastKind::Info, window, cx);
    }

    fn dismiss_notice(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        cx.notify();
    }

    fn dismiss_error(&mut self, cx: &mut Context<Self>) {
        self.error = None;
        self.dismissed_error = self
            .snapshot
            .as_ref()
            .and_then(|session| session.last_error.clone());
        cx.notify();
    }

    fn typed_text(&self, id: MessageId) -> Option<String> {
        let message = self
            .snapshot
            .as_ref()?
            .messages
            .iter()
            .find(|message| message.id == id)?;

        Some(split_message(&message.content).typed.to_owned())
    }

    /// One transcript row, laid out like a messaging app: what you sent in a
    /// bubble at the trailing edge, replies as plain text across the column.
    fn render_message(
        &self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let Some(session) = &self.snapshot else {
            return div().into_any_element();
        };
        let message = &session.messages[index];
        if !self.message_views[index].visible {
            return div().into_any_element();
        }
        let user = message.role == Role::User;
        // A finished reply still draining held text reads as writing until it is all shown.
        let writing =
            message.status == MessageStatus::Streaming || self.message_views[index].revealing;
        let held = self.message_views[index]
            .held
            .filter(|_| self.message_views[index].revealing);
        // Before the first word shows, the reply shows a shimmering placeholder instead.
        // Words can arrive before they show: the reveal releases them gradually and
        // Kit parses Markdown off the main thread. Until the first parse lands the
        // text view is empty, and swapping the placeholder for it then would
        // collapse the row for a frame and jolt the transcript.
        let thinking = message.role == Role::Assistant
            && (message.status == MessageStatus::Streaming && message.content.is_empty()
                || writing
                    && held.is_none()
                    && self.message_views[index]
                        .text(cx)
                        .read(cx)
                        .rendered_text()
                        .is_empty());
        let run = message
            .run_id
            .and_then(|id| session.runs.iter().rfind(|run| run.id == id));
        let web_step = run
            .filter(|_| message.status == MessageStatus::Streaming)
            .and_then(|run| run.web_activity.as_ref())
            .map(web::status);
        let cited = run
            .filter(|run| message.role == Role::Assistant && !run.sources.is_empty())
            .map(|run| run.sources.as_slice());
        let sources =
            cited.and_then(|cited| web::sources(index, cited, &message.content, metrics, cx));
        let citations = cited.map(|cited| web::Citations::new(index, cited));
        let note = match (message.role, message.status) {
            (Role::System, _) => Some("System message"),
            (Role::Assistant, MessageStatus::Interrupted) => Some("Stopped"),
            (Role::Assistant, MessageStatus::Failed) => Some("Failed"),
            _ => None,
        };
        let alignment = if user {
            MessageAlignment::End
        } else {
            MessageAlignment::Start
        };
        let parts = split_message(&message.content);
        let gap = metrics.spacing(8.);
        // A sent bubble hugs its text, but a code block fills its parent, so a bubble
        // with code takes the full width.
        let has_code = user && has_fenced_code(parts.typed);
        let body = self.message_bubble(index, user, parts.typed, has_code, citations, cx);
        let images = self.render_message_attachments(
            session.id,
            message.id,
            &message.images,
            &parts.attachments,
            cx,
        );
        let (leading_images, trailing_images) = if user { (images, None) } else { (None, images) };

        let actions =
            self.message_actions(index, message, !parts.typed.is_empty(), note, window, cx);
        let (column, reply_actions) = if user {
            let sent = v_flex()
                .max_w(relative(0.8))
                // The column hugs its bubble; with code it takes its full share, or
                // the bubble's full width would resolve against nothing.
                .when(has_code, |sent| sent.w(relative(0.8)))
                .min_w_0()
                .items_end()
                .gap(metrics.spacing(4.))
                .children(leading_images)
                .children(body)
                .child(actions);

            (sent, None)
        } else {
            let reply = v_flex()
                .w_full()
                .gap(gap)
                .children(body)
                .children(trailing_images)
                .children(sources);

            (reply, Some(actions))
        };

        let content = MessageContent::new()
            .gap(gap)
            .when(thinking, |this| {
                let label = web_step.clone().unwrap_or_else(|| "Thinking…".to_owned());

                this.child(status_marker(index, "thinking", label, metrics))
            })
            .when(!thinking, |this| {
                this.child(column)
                    .when_some(held, |this, held| {
                        this.child(status_marker(
                            index,
                            "held",
                            held.label().to_owned(),
                            metrics,
                        ))
                    })
                    .when_some(web_step, |this, label| {
                        this.child(status_marker(index, "web-step", label, metrics))
                    })
            });
        let footer =
            reply_actions.map(|actions| MessageFooter::new().content_inset(false).child(actions));

        let day_marker = self
            .day_marker(session, index)
            .map(|label| day_rule(index, label, metrics, cx));
        let entering = self.message_views[index]
            .appeared
            .is_some_and(|appeared| appeared.elapsed() < ui_kit::MESSAGE_ENTER);
        let row = div()
            .id(("message-row", index))
            .debug_selector(move || format!("message-{index}"))
            .relative()
            .w_full()
            .py(metrics.spacing(6.))
            .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                this.hover_message(index, *hovered, cx)
            }))
            .child(outline::track_row(self.outline.rows.clone(), index))
            .children(day_marker)
            .child(
                MessageRow::new()
                    .id(("message", index))
                    .role(gpui_kit::Role::ListItem)
                    .alignment(alignment)
                    .gap(metrics.spacing(4.))
                    .with_stack_style(StyleRefinement::default().gap(gap))
                    .content(content)
                    .when_some(footer, |this, footer| this.footer(footer)),
            );

        if entering {
            ui_kit::message_enter(("message-enter", index), row, cx)
        } else {
            row.into_any_element()
        }
    }

    /// A message's text: in a filled bubble for what you sent, plain across the
    /// column for a reply or for a sent message that is only code.
    fn message_bubble(
        &self,
        index: usize,
        user: bool,
        typed: &str,
        has_code: bool,
        citations: Option<web::Citations>,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if typed.is_empty() {
            return None;
        }

        let metrics = UiMetrics::read(cx);
        let link_owner = cx.weak_entity();
        let hover_owner = cx.weak_entity();
        let text = TextView::new(self.message_views[index].text(cx))
            .plugin(self.message_views[index].code_blocks.clone())
            .when_some(citations, |text, citations| text.plugin(citations))
            .selectable(true)
            .stream_fade(true)
            .on_link_hover(move |link, _, cx| {
                let _ = hover_owner.update(cx, |this, cx| this.hover_link(link.cloned(), cx));
            })
            .on_link_click(move |link, _, window, cx| {
                if let Some(url) = conversation_web_link(link.as_ref()) {
                    cx.open_url(url.as_str());
                } else {
                    let _ = link_owner.update(cx, |this, cx| {
                        this.show_notice(
                            "Only valid HTTP and HTTPS links can be opened from a conversation.",
                            window,
                            cx,
                        );
                    });
                }
            })
            .style(TextViewStyle::default().heading_font_size(move |level, _| {
                metrics.text(match level {
                    1 => 21.,
                    2 => 18.,
                    _ => 15.,
                })
            }));
        // A message that is only code shows the code block as its bubble, without a
        // second box around it.
        let only_code = user && is_only_fenced_code(typed);
        let surface = if user && !only_code {
            BubbleContent::new()
                .px(metrics.spacing(14.))
                .py(metrics.spacing(9.))
        } else {
            BubbleContent::new()
        };

        let bubble = Bubble::new()
            .with_variant(if user && !only_code {
                BubbleVariant::Secondary
            } else {
                BubbleVariant::Ghost
            })
            .max_w_full()
            .when(has_code, |bubble| bubble.w_full())
            .content(
                surface
                    .text_size(px(metrics.body_font_size))
                    .line_height(px(metrics.body_line_height)),
            )
            .child(
                div()
                    .debug_selector(move || format!("message-{index}-body"))
                    .when(has_code, |body| body.w_full())
                    .child(text),
            );

        Some(bubble.into_any_element())
    }

    /// The row under a message: its status note, then its time and Copy, which fade
    /// in as [`Self::shows_actions`] decides.
    fn message_actions(
        &self,
        index: usize,
        message: &Message,
        copyable: bool,
        note: Option<&'static str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Div {
        let metrics = UiMetrics::read(cx);
        let user = message.role == Role::User;
        let writing =
            message.status == MessageStatus::Streaming || self.message_views[index].revealing;
        let reveal = transition(
            ElementId::from(("message-actions", index)),
            if self.shows_actions(index, note.is_some(), writing, window) {
                1.
            } else {
                0.
            },
            Transition::new(ACTIONS_FADE).ease(ui_kit::ease_out()),
            window,
            cx,
        );
        let sent_at = timestamps::message_time(
            halfstep_macos::local_time(message.created_at_ms),
            halfstep_macos::local_time(now_ms()),
            self.clock_24h,
        );
        let time = div()
            .debug_selector(move || format!("message-{index}-time"))
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(sent_at);
        let message_id = message.id;
        let copy_owner = cx.weak_entity();
        let copy = copyable.then(|| {
            ui_kit::copy_button(("copy", index), "Copy message", "Copied", move |cx| {
                copy_owner
                    .upgrade()
                    .and_then(|view| view.read(cx).typed_text(message_id))
                    .unwrap_or_default()
            })
            .track_focus(&self.message_views[index].actions_focus)
        });
        // The time sits on the outer side, away from the text, as the bubble does.
        let hover_actions = h_flex()
            .gap(metrics.spacing(6.))
            .opacity(reveal)
            .map(|row| {
                if user {
                    row.child(time).children(copy)
                } else {
                    row.children(copy).child(time)
                }
            });

        // As tall as the copy button even before a reply has text to copy, so the
        // row does not grow, and the transcript jump, when its first words arrive.
        // The note leads, so it starts where the text does.
        h_flex()
            .min_h(ui_kit::icon_button_size(metrics))
            .gap(metrics.spacing(6.))
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .when_some(note, |this, note| {
                this.child(
                    div()
                        .debug_selector(move || format!("message-{index}-note"))
                        .child(note),
                )
            })
            .child(hover_actions)
    }

    fn hover_message(&mut self, index: usize, hovered: bool, cx: &mut Context<Self>) {
        let next = if hovered {
            Some(index)
        } else if self.message_hover == Some(index) {
            None
        } else {
            return;
        };
        if next != self.message_hover {
            self.message_hover = next;
            cx.notify();
        }
    }

    fn hover_link(&mut self, link: Option<SharedString>, cx: &mut Context<Self>) {
        if self.hovered_link != link {
            self.hovered_link = link;
            cx.notify();
        }
    }

    fn render_conversation(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let has_messages = self
            .snapshot
            .as_ref()
            .is_some_and(|session| !session.messages.is_empty());
        let control_size = metrics.control_size();
        let jump_surface = cx.theme().secondary.opacity(0.94);
        let rail = self.snapshot.as_ref().is_some_and(outline::has_rail_turns);

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .relative()
            .overflow_hidden()
            .child(outline::track_viewport(self.outline.rows.clone()))
            .when(has_messages, |this| {
                this.child(
                    MessageScroller::new(
                        "transcript",
                        self.scroller.clone(),
                        cx.processor(|this, index, window, cx| {
                            this.render_message(index, window, cx)
                        }),
                    )
                    // The outline rail moves through a transcript with turns to jump
                    // between; a single turn gets the scrollbar.
                    .scrollbar(!rail)
                    // Each visible row spaces itself, so hidden rows take no room.
                    .with_list_style(StyleRefinement::default().py_0())
                    // Text keeps the panel margin; the outline's column is at the trailing edge.
                    .with_row_style(
                        StyleRefinement::default()
                            .pl(outline::transcript_leading(metrics))
                            .pr(outline::transcript_trailing(metrics))
                            .pb_0(),
                    )
                    // The composer's surface and a shadow, so the button reads as
                    // floating over the text that scrolls under it.
                    .with_jump_button_renderer(move |button| {
                        button
                            .debug_selector(|| "jump-to-latest".to_owned())
                            .with_size(control_size)
                            .bg(jump_surface)
                            .shadow_sm()
                    }),
                )
            })
            .children(self.render_outline(window, cx))
            .child(outline::settle_rows(
                self.outline.rows.clone(),
                self.scroller.clone(),
                cx.weak_entity(),
            ))
            .when_some(self.hovered_link.clone(), |this, url| {
                this.child(
                    div()
                        .debug_selector(|| "hovered-link".to_owned())
                        .absolute()
                        .left(metrics.panel_gutter())
                        .bottom(metrics.spacing(6.))
                        .max_w(relative(0.85))
                        .popover_style(cx)
                        .rounded(cx.theme().radius)
                        .px(metrics.spacing(8.))
                        .py(metrics.spacing(3.))
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .truncate()
                        .child(url),
                )
            })
            .when(!has_messages, |this| {
                this.child(
                    v_flex()
                        .size_full()
                        .justify_center()
                        .px(metrics.spacing(24.))
                        .gap(metrics.spacing(12.))
                        .child(
                            div()
                                .text_size(metrics.text(24.))
                                .font_weight(FontWeight::MEDIUM)
                                .child(if self.engine.is_none() && self.busy {
                                    "Opening local history…"
                                } else {
                                    "Room for your next thought."
                                }),
                        )
                        .child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(
                                    "Your conversations stay on this Mac until you delete them.",
                                ),
                        )
                        .child(
                            h_flex()
                                .mt_2()
                                .flex_wrap()
                                .gap(metrics.spacing(8.))
                                .when(self.selection.is_none(), |this| {
                                    this.child(
                                        Button::new("connect-provider")
                                            .outline()
                                            .with_size(metrics.control_size())
                                            .label("Connect a provider")
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(ChatEvent::OpenConnections)
                                            })),
                                    )
                                })
                                .when(self.needs_toggle_shortcut, |this| {
                                    this.child(
                                        Button::new("set-toggle-shortcut")
                                            .outline()
                                            .with_size(metrics.control_size())
                                            .label("Set a shortcut to open Halfstep")
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(ChatEvent::OpenShortcuts)
                                            })),
                                    )
                                }),
                        ),
                )
            })
            .into_any_element()
    }

    fn render_composer(&self, cx: &mut Context<Self>) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let attachments = self.render_pending_attachments(cx);
        let inset = ComposerInset::new(metrics, attachments.is_some());
        let paste_target = cx.weak_entity();
        let streaming = self.is_streaming();
        let paused = self.is_paused();
        let reply_state = self.reply_state();
        let tray = self.render_pending_tray(cx);
        let has_pending = self
            .snapshot
            .as_ref()
            .is_some_and(|session| !session.pending.is_empty());
        let model = self
            .selection
            .as_ref()
            .map(|selection| {
                format!(
                    "{} · {}",
                    selection.provider.display_name(),
                    crate::model_names::display_name(selection)
                )
            })
            .unwrap_or_else(|| "Choose a model".to_owned());
        let model_label = self
            .selection
            .as_ref()
            .map(crate::model_names::display_name)
            .unwrap_or_else(|| model.clone());
        let effort = self.effort_choice();
        let effort_label = effort
            .as_ref()
            .and_then(|effort| effort.chosen)
            .map(ReasoningEffort::label);
        let model_button_label = match effort_label {
            Some(level) => format!("Model: {model}, {level} effort. Choose a model"),
            None => format!("Model: {model}. Choose a model"),
        };
        let model_menu = self.model_menu(effort, cx);
        let fast_mode = self.selection.as_ref().and_then(|selection| {
            let view = cx.weak_entity();
            model_picker::fast_mode_button(
                selection,
                self.fast_models.is_on(selection),
                move |_, cx| {
                    let _ = view.update(cx, |this, cx| this.toggle_fast_mode(cx));
                },
                cx,
            )
        });
        let mut hint_items = composer_keys::hint(self.send_mode, self.composer_mode, reply_state);
        let keys = hint_tooltip(&hint_items, cx);
        let suggestion = self.visible_suggestion(cx);
        if suggestion.is_some() {
            Self::push_accept_hint(&mut hint_items);
        }
        let ghost = suggestion
            .as_ref()
            .and_then(|text| self.render_suggestion_text(text.clone(), cx));
        let input_label = match suggestion {
            Some(text) => format!("Message to Halfstep. Suggested: {text}. Tab to accept."),
            None => "Message to Halfstep".to_owned(),
        };
        // The pending tray shows queued messages, so the hint does not count them.
        let hint = if self.is_compacting() {
            self.render_key_hint(
                "composer-hint",
                &[],
                Some("Summarizing earlier messages to make room…"),
                cx,
            )
        } else if paused && has_pending {
            self.render_key_hint("composer-hint", &hint_items, Some("Paused"), cx)
        } else {
            self.render_key_hint("composer-hint", &hint_items, None, cx)
        };
        let usage = self.context_usage();
        let context = ContextReadout::new(&usage);
        let send_label = match (reply_state, self.composer_mode) {
            (ReplyState::Idle, _) => "Send message",
            (ReplyState::Working, ComposerMode::Queue) => "Queue message",
            (ReplyState::Working, ComposerMode::Steer) => "Steer reply",
        };
        // Beside Send: the menu groups models by provider, so the button names only
        // the model and truncates when the row is short.
        let model_picker = tooltip(
            "choose-model-tooltip",
            model.clone(),
            model_picker::shrinkable_dropdown(
                "choose-model-menu",
                gpui_kit::Anchor::BottomRight,
                ui_kit::sized_like_icon_row(
                    Button::new("choose-model")
                        .debug_selector(|| "composer-model-button".to_owned())
                        .ghost()
                        .with_size(metrics.control_size())
                        .when(metrics.density == Density::Compact, |button| {
                            button.compact()
                        }),
                    metrics,
                )
                // Snug padding, so a lightning beside it reads as part of the group
                // even when no hover fill shows the buttons' edges.
                .px(metrics.spacing(8.))
                .max_w_full()
                .min_w_0()
                .child(
                    h_flex()
                        .min_w_0()
                        .gap(metrics.spacing(4.))
                        .child(
                            div()
                                .debug_selector(|| "composer-model-label".to_owned())
                                .min_w_0()
                                .truncate()
                                .child(model_label),
                        )
                        .children(effort_label.map(|level| {
                            div()
                                .debug_selector(|| "composer-effort-label".to_owned())
                                .flex_none()
                                .whitespace_nowrap()
                                .text_color(cx.theme().muted_foreground)
                                .child(level)
                        }))
                        .child(
                            Icon::new(assets::IconName::ChevronDown)
                                .xsmall()
                                .flex_none()
                                .text_color(cx.theme().muted_foreground),
                        ),
                )
                .accessibility_id("composer.model")
                .accessibility_label(model_button_label),
                model_menu,
            ),
        )
        // Hugs the button, so the tooltip centers on it; it still shrinks and
        // truncates the name when the row is short.
        .flex()
        .min_w_0();

        v_flex()
            .w_full()
            .px(metrics.panel_gutter())
            .pb(metrics.spacing(12.))
            // As much room above the composer as below its hint, so the transcript
            // does not seem to run into it.
            .pt(metrics.spacing(12.))
            .gap(metrics.spacing(8.))
            .children(tray)
            .child(
                v_flex()
                    .debug_selector(|| "composer-border".to_owned())
                    .w_full()
                    .px(inset.horizontal)
                    .py(inset.vertical)
                    .rounded_lg()
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(cx.theme().secondary.opacity(0.94))
                    .drag_over::<ExternalPaths>(|style, _, _, cx| {
                        style.border_color(cx.theme().ring)
                    })
                    .children(attachments)
                    .child(
                        div()
                            .debug_selector(|| "composer-input".to_owned())
                            .mx(-inset.editor_horizontal)
                            .mt(inset.editor_top)
                            .capture_any_mouse_down(|event, window, _| {
                                if event.button == MouseButton::Left {
                                    // Editor focus alone does not make a nonactivating NSPanel key.
                                    window.activate_window();
                                }
                            })
                            .key_context(match self.send_mode {
                                SendMode::CommandEnter => "SendOnCommand",
                                SendMode::Enter => "SendOnEnter",
                            })
                            .relative()
                            .child(
                                // Tab and Escape act on the suggestion only while it shows.
                                div()
                                    .when(ghost.is_some(), |this| this.key_context("Suggesting"))
                                    .child(
                                        Textarea::new(&self.input)
                                            .with_size(metrics.control_size())
                                            .text_size(px(metrics.body_font_size))
                                            .line_height(px(metrics.body_line_height))
                                            .h(composer_editor_height(metrics))
                                            .appearance(false)
                                            .bordered(false)
                                            .accessibility_id("composer.input")
                                            .aria_label(input_label)
                                            .on_paste(move |item, window, cx| {
                                                paste_target
                                                    .update(cx, |this, cx| {
                                                        this.paste_attachments(item, window, cx)
                                                    })
                                                    .unwrap_or(false)
                                            }),
                                    ),
                            )
                            .children(ghost),
                    )
                    .child(
                        h_flex()
                            .w_full()
                            .mt(inset.toolbar_top)
                            .justify_between()
                            .gap(metrics.spacing(8.))
                            .child(
                                h_flex()
                                    .debug_selector(|| "composer-tools".to_owned())
                                    .flex_none()
                                    // Optical alignment: the first glyph, not its
                                    // ghost button, lines up with the text.
                                    .ml(inset.glyph_shift)
                                    .child(
                                        icon_button(
                                            "attach-image",
                                            assets::IconName::Paperclip,
                                            "Attach images, PDFs or text files",
                                        )
                                        // Text files attach past the image limit.
                                        .disabled(self.busy || self.capture.running)
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.choose_images(window, cx)
                                            }),
                                        ),
                                    )
                                    .child(
                                        icon_button(
                                            "capture-screen",
                                            assets::IconName::Scan,
                                            "Attach a screenshot of this display",
                                        )
                                        .disabled(!self.can_attach())
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                let display =
                                                    halfstep_macos::display_of_window(window);
                                                this.capture_screen(display, cx);
                                            }),
                                        ),
                                    )
                                    .children(self.dictation_button(cx)),
                            )
                            .child(
                                h_flex()
                                    .debug_selector(|| "composer-actions".to_owned())
                                    .min_w_0()
                                    .gap(metrics.spacing(4.))
                                    .child(
                                        h_flex().min_w_0().children(fast_mode).child(model_picker),
                                    )
                                    .when(paused && has_pending, |this| {
                                        this.child(
                                            Button::new("resume")
                                                .ghost()
                                                .with_size(metrics.control_size())
                                                .label("Resume")
                                                .accessibility_id("composer.resume")
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.resume(window, cx)
                                                })),
                                        )
                                    })
                                    .when(streaming, |this| {
                                        this.child(
                                            icon_button(
                                                "stop",
                                                assets::IconName::Square,
                                                "Stop reply",
                                            )
                                            .shortcut("cmd-.")
                                            .on_click(cx.listener(|this, _, _, cx| this.stop(cx))),
                                        )
                                    })
                                    .child(tooltip(
                                        "send-tooltip",
                                        keys,
                                        ui_kit::sized_like_icon_button(
                                            Button::new("send")
                                                .debug_selector(|| "composer-send".to_owned())
                                                .primary()
                                                .icon(assets::IconName::ArrowUp),
                                            metrics,
                                        )
                                        .disabled(
                                            self.busy
                                                || self.capture.running
                                                || self.engine.is_none()
                                                || !self.has_draft(cx),
                                        )
                                        .accessibility_id("composer.send")
                                        .accessibility_label(send_label)
                                        .on_click(
                                            cx.listener(|this, _, window, cx| {
                                                this.submit(ChordRole::Primary, window, cx)
                                            }),
                                        ),
                                    )),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .gap(metrics.spacing(8.))
                    .child(hint)
                    .child(context_ring(context, metrics, cx)),
            )
            .into_any_element()
    }

    /// The key hint under the composer, with an optional status before it. Keys are
    /// drawn by the UI kit, as keycaps or text per the user's setting.
    fn render_key_hint(
        &self,
        id: &'static str,
        items: &[HintItem],
        status: Option<&str>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let entries = items.iter().enumerate().map(|(index, item)| {
            h_flex()
                .flex_none()
                .gap(metrics.spacing(4.))
                .when(index > 0 || status.is_some(), |this| this.child("·"))
                .child(ui_kit::key_hint(item.keystroke, cx))
                .child(item.label)
        });

        let spoken = match (status, items.is_empty()) {
            (Some(status), true) => status.to_owned(),
            (Some(status), false) => format!("{status} · {}", composer_keys::hint_text(items)),
            (None, _) => composer_keys::hint_text(items),
        };

        h_flex()
            .id(id)
            .debug_selector(move || id.to_owned())
            .aria_label(spoken)
            .min_w_0()
            .overflow_hidden()
            .gap(metrics.spacing(4.))
            .text_size(metrics.text(11.))
            .text_color(cx.theme().muted_foreground)
            .when_some(status, |this, status| this.child(status.to_owned()))
            .children(entries)
            .into_any_element()
    }

    fn render_delete(&self, target: &SessionSummary, cx: &mut Context<Self>) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let id = target.id;

        v_flex().flex_1().justify_center().px(metrics.spacing(24.)).gap(metrics.spacing(12.))
            .child(div().font_weight(FontWeight::SEMIBOLD).child(format!("Delete “{}”?", short_title(&target.title))))
            .child(div().text_sm().text_color(cx.theme().muted_foreground).child("Deletes the saved conversation, messages, and chat context. This cannot be undone."))
            .child(h_flex().gap(metrics.spacing(8.))
                .child(Button::new("cancel-delete").outline().with_size(metrics.control_size()).label("Cancel").disabled(self.busy)
                    .track_focus(&self.history.cancel_delete)
                    .on_click(cx.listener(|this, _, window, cx| this.return_to_history(window, cx))))
                .child(Button::new("confirm-delete").danger().with_size(metrics.control_size()).label("Delete conversation").disabled(self.busy)
                    .track_focus(&self.history.confirm_delete)
                    .on_click(cx.listener(move |this, _, window, cx| this.delete_conversation(id, window, cx)))))
            .into_any_element()
    }

    fn render_context(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let metrics = UiMetrics::read(cx);
        let Some(session) = &self.snapshot else {
            return div().into_any_element();
        };
        // Retired Correction records are no longer sent, so they are not listed either.
        // Pins with the same text, which older builds could create, show once, as
        // the request sends them.
        let mut pins: Vec<(&str, Vec<MessageId>)> = Vec::new();

        for item in session
            .working_state
            .iter()
            .filter(|item| item.kind == WorkingStateKind::Pin)
        {
            match pins.iter_mut().find(|(text, _)| *text == item.content) {
                Some((_, sources)) => sources.push(item.source_message_id),
                None => pins.push((&item.content, vec![item.source_message_id])),
            }
        }

        let has_pins = !pins.is_empty();
        let state_rows = pins
            .into_iter()
            .enumerate()
            .map(|(index, (text, sources))| {
                h_flex()
                    .id(("working-state", index))
                    .w_full()
                    .justify_between()
                    .gap(metrics.spacing(12.))
                    .py(metrics.spacing(8.))
                    .child(div().flex_1().min_w_0().text_sm().child(text.to_owned()))
                    .child(
                        Button::new(("unpin", index))
                            .ghost()
                            .with_size(metrics.control_size())
                            .label("Unpin")
                            .accessibility_id(format!("context.unpin-{index}"))
                            .accessibility_label("Unpin message, keep it in conversation history")
                            .disabled(self.busy)
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.unpin(sources.clone(), cx)),
                            ),
                    )
            })
            .collect::<Vec<_>>();
        let latest = session.runs.last();
        let summary = session.compactions.last();
        let summarized_count: usize = session
            .compactions
            .iter()
            .map(|compaction| compaction.message_ids.len())
            .sum();
        let intro = if summary.is_some() {
            "Earlier exchanges are included automatically. The oldest no longer fit, so they are sent as the summary below; the originals stay in your history."
        } else {
            "Earlier exchanges are included automatically, so there is nothing to select. When the context fills, the oldest are summarized."
        };
        let mut request_rows = Vec::new();
        if let Some(run) = latest {
            if let Some(layers) = included_layers(&run.context) {
                request_rows.push(("Also sent", layers.to_owned()));
            }
            if run.context.summarized_through.is_some() {
                request_rows.push(("Earlier messages", "Included as a summary".to_owned()));
            }
            if run.context.resumed_partial {
                request_rows.push(("Continued", "From a retained partial answer".to_owned()));
            }
        }
        let info_ref = self.context_info.borrow();
        let cached_info = if info_ref.is_some() {
            info_ref
        } else {
            drop(info_ref);
            *self.context_info.borrow_mut() = Some(context_info::ConversationInfo::new(session));
            self.context_info.borrow()
        };
        let info = ui_kit::settings_section(
            "Conversation Info",
            [context_info::render(
                cached_info
                    .as_ref()
                    .expect("conversation info cached above"),
                request_rows,
                cx,
            )],
            cx,
        );
        let summary_section = summary.map(|summary| {
            ui_kit::settings_section(
                "Summary of Earlier Messages",
                [
                    ui_kit::detail_row(
                        "Covers",
                        counted(summarized_count, "message", "messages"),
                        cx,
                    ),
                    ui_kit::detail_row(
                        "Written by",
                        crate::model_names::display_name(&summary.selection),
                        cx,
                    ),
                    Label::new(summary.summary.clone())
                        .id("context-summary")
                        .selectable(true)
                        .py(metrics.spacing(8.))
                        .text_sm()
                        .into_any_element(),
                ],
                cx,
            )
        });
        let export_menu = |id: &'static str, label: &'static str, save: bool| {
            let view = cx.weak_entity();

            Button::new(id)
                .outline()
                .with_size(metrics.control_size())
                .label(label)
                .dropdown_caret(true)
                .dropdown_menu(move |mut menu, _, _| {
                    for format in export::ExportFormat::ALL {
                        let view = view.clone();
                        menu = menu.item(PopupMenuItem::new(format.label()).on_click(
                            move |_, window, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    if save {
                                        this.save_export(format, window, cx)
                                    } else {
                                        this.copy_export(format, window, cx)
                                    }
                                });
                            },
                        ));
                    }

                    menu
                })
        };
        let export = ui_kit::setting_row(
            "Conversation export",
            "Markdown to read or share; JSON with the full context and history. Save writes only where you choose.",
            Some(
                h_flex()
                    .gap(metrics.spacing(8.))
                    .child(export_menu("export-copy", "Copy", false))
                    .child(export_menu("export-save", "Save…", true))
                    .into_any_element(),
            ),
            cx,
        );

        v_flex()
            .id("context-inspector")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(
                v_flex()
                    .w_full()
                    .flex_shrink_0()
                    .px(metrics.panel_gutter())
                    .pt(metrics.spacing(8.))
                    .pb(metrics.spacing(20.))
                    .gap(metrics.spacing(20.))
                    .child(ui_kit::caption(intro, cx))
                    .child(ui_kit::settings_section(
                        "This Conversation",
                        [self.render_chat_context(window, cx)],
                        cx,
                    ))
                    .child(info)
                    .children(summary_section)
                    .when(has_pins, |this| {
                        this.child(ui_kit::settings_section("Pinned Messages", state_rows, cx))
                    })
                    .child(ui_kit::settings_section("Export", [export], cx)),
            )
            .into_any_element()
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let metrics = UiMetrics::read(cx);
        self.sync_suggestion(window, cx);
        let menu_request = self.history.menu_request.take();
        let error = self.visible_error().map(|error| ui_kit::sentence(&error));

        v_flex()
            .size_full()
            .min_h_0()
            .on_action(cx.listener(|this, _: &SendMessage, window, cx| {
                this.submit(ChordRole::Primary, window, cx)
            }))
            .on_action(cx.listener(|this, _: &SendAlternate, window, cx| {
                this.submit(ChordRole::Alternate, window, cx)
            }))
            .on_action(cx.listener(|this, _: &Stop, _, cx| this.stop(cx)))
            .capture_key_down(
                cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if event.keystroke.key != "escape" || event.keystroke.modifiers.modified() {
                        return;
                    }
                    match this.screen {
                        Screen::Conversation => return,
                        Screen::ConfirmDelete(_) => this.return_to_history(window, cx),
                        Screen::History if this.history.query.read(cx).text().len() > 0 => {
                            this.history
                                .query
                                .update(cx, |query, cx| query.set_value("", window, cx));
                            this.history.search.update(cx, |list, cx| {
                                list.set_query("", window, cx);
                                list.set_selected_index(None, window, cx);
                            });
                        }
                        Screen::History | Screen::Context => this.back_to_conversation(window, cx),
                    }
                    cx.stop_propagation();
                }),
            )
            .on_key_down(
                cx.listener(|this, event: &gpui_kit::KeyDownEvent, window, cx| {
                    if matches!(this.screen, Screen::Conversation)
                        && event.keystroke.key == "escape"
                        && !event.keystroke.modifiers.modified()
                    {
                        this.escape_conversation(window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .on_action(cx.listener(|this, _: &AcceptSuggestion, window, cx| {
                this.accept_suggestion(window, cx)
            }))
            .on_action(
                cx.listener(|this, _: &DismissSuggestion, _, cx| this.dismiss_suggestion(cx)),
            )
            .child(match &self.screen {
                Screen::Conversation => ui_kit::screen_enter(
                    "screen-conversation",
                    v_flex()
                        .flex_1()
                        .min_h_0()
                        .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                            this.attach_paths(paths.paths().to_vec(), window, cx)
                        }))
                        .child(self.render_conversation(window, cx))
                        .child(self.render_composer(cx)),
                    cx,
                ),
                Screen::History => ui_kit::screen_enter_from(
                    "screen-history",
                    ui_kit::EnterFrom::InPlace,
                    self.render_history(menu_request, window, cx),
                    cx,
                ),
                Screen::Context => {
                    ui_kit::screen_enter("screen-context", self.render_context(window, cx), cx)
                }
                Screen::ConfirmDelete(target) => {
                    ui_kit::screen_enter("screen-delete", self.render_delete(target, cx), cx)
                }
            })
            .when_some(error, |this, error| {
                this.child(
                    h_flex()
                        .id("chat-error")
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
                                .child(error),
                        )
                        .child(
                            icon_button("dismiss-chat-error", assets::IconName::Close, "Dismiss")
                                .on_click(cx.listener(|this, _, _, cx| this.dismiss_error(cx))),
                        ),
                )
            })
            .children(self.render_screen_permission(cx))
            .when_some(self.notice.clone(), |this, notice| {
                let needs_speech_access = notice == dictation::PERMISSION_NOTICE;

                this.child(
                    h_flex()
                        .id("chat-notice")
                        .role(gpui_kit::Role::Status)
                        .items_start()
                        .gap(metrics.spacing(8.))
                        .px(metrics.spacing(16.))
                        .pb(metrics.spacing(8.))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child(notice),
                        )
                        .when(needs_speech_access, |row| {
                            row.child(
                                Button::new("open-speech-settings")
                                    .ghost()
                                    .small()
                                    .label("Open System Settings")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Err(error) =
                                            halfstep_macos::open_speech_recognition_settings()
                                        {
                                            this.error = Some(error.to_string());
                                            cx.notify();
                                        }
                                    })),
                            )
                        })
                        .child(
                            icon_button("dismiss-chat-notice", assets::IconName::Close, "Dismiss")
                                .on_click(cx.listener(|this, _, _, cx| this.dismiss_notice(cx))),
                        ),
                )
            })
    }
}

/// A shimmering status line in a message, such as "Thinking…" or a web search.
fn status_marker(
    index: usize,
    id: &'static str,
    label: String,
    metrics: UiMetrics,
) -> impl IntoElement {
    let selector = format!("message-{index}-{id}");

    div().debug_selector(move || selector.clone()).child(
        Marker::new()
            .id((id, index))
            .role(gpui_kit::Role::Status)
            .loading(true)
            .with_loading_style(MarkerLoadingStyle::Shimmer)
            .text_size(px(metrics.body_font_size))
            .line_height(px(metrics.body_line_height))
            .content(MarkerContent::new().text(label)),
    )
}

/// The date above the first message of a day, between two rules. Kit's labeled
/// Separator paints an opaque box behind its label, which would show as a block on
/// the glass panel.
fn day_rule(index: usize, label: String, metrics: UiMetrics, cx: &App) -> impl IntoElement {
    let rule = || div().flex_1().h(px(1.)).bg(cx.theme().border);

    h_flex()
        .debug_selector(move || format!("message-{index}-day"))
        .id(("day", index))
        .role(gpui_kit::Role::Heading)
        .aria_label(label.clone())
        .w_full()
        .items_center()
        .gap(metrics.spacing(10.))
        .pt(metrics.spacing(6.))
        .pb(metrics.spacing(12.))
        .child(rule())
        .child(
            div()
                .flex_shrink_0()
                .text_xs()
                .font_weight(FontWeight::MEDIUM)
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(rule())
}

/// The key hint as one line, with keys named per the user's setting, for the send
/// button's tooltip.
fn hint_tooltip(items: &[HintItem], cx: &App) -> String {
    items
        .iter()
        .map(|item| format!("{} {}", ui_kit::key_label(item.keystroke, cx), item.label))
        .collect::<Vec<_>>()
        .join(" · ")
}

fn is_only_fenced_code(text: &str) -> bool {
    let is_fence = |line: &str| line.starts_with("```") || line.starts_with("~~~");
    let mut lines = text.trim().lines().map(str::trim_start);
    let Some(first) = lines.next() else {
        return false;
    };
    if !is_fence(first) {
        return false;
    }

    let mut fences = 1usize;
    let mut last = first;
    for line in lines {
        if is_fence(line) {
            fences += 1;
            if fences > 2 {
                return false;
            }
        }
        last = line;
    }

    fences == 2 && is_fence(last)
}

/// Whether Markdown text has a fenced code block (``` or ~~~ opening a line).
fn has_fenced_code(text: &str) -> bool {
    text.lines().any(|line| {
        let line = line.trim_start();

        line.starts_with("```") || line.starts_with("~~~")
    })
}

fn short_title(title: &str) -> String {
    let mut chars = title.chars();
    let prefix: String = chars.by_ref().take(34).collect();

    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
    }
}

/// Waiting for its turn: pending, and no run has started answering it yet. Started
/// but unfinished inputs belong to Stop and Resume instead.
fn is_queued(session: &SessionSnapshot, message: MessageId) -> bool {
    session.is_queued(message)
}

/// Whether the transcript shows this message. Queued input waits in the pending
/// tray until a run starts answering it.
fn in_transcript(session: &SessionSnapshot, message: &Message) -> bool {
    !is_queued(session, message.id) && !is_empty_stopped_reply(message)
}

/// Whether new text in this message is paced in rather than shown as it arrives.
fn paces(message: &Message) -> bool {
    message.role == Role::Assistant && message.status == MessageStatus::Streaming
}

/// A reply stopped before its first word, as steering in quick succession leaves.
fn is_empty_stopped_reply(message: &Message) -> bool {
    message.role == Role::Assistant
        && message.status == MessageStatus::Interrupted
        && message.content.is_empty()
        && message.images.is_empty()
}

/// Milliseconds since the Unix epoch, as messages record when they were sent.
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Opens the newest conversation that can be read, or a new one when none can, so
/// one damaged conversation leaves the rest usable; it stays listed for deletion.
/// Also returns a message naming the first one that could not be read.
async fn open_newest(
    engine: &ChatEngine,
    sessions: &[SessionSummary],
) -> Result<(SessionSnapshot, Option<String>), ChatError> {
    let mut unreadable = None;

    for session in sessions {
        match engine.session(session.id).await {
            Ok(snapshot) => return Ok((snapshot, unreadable)),
            Err(error @ (ChatError::Serialization(_) | ChatError::Inconsistent(_))) => {
                unreadable.get_or_insert_with(|| {
                    format!("“{}” could not be opened: {error}.", session.title)
                });
            }
            Err(error) => return Err(error),
        }
    }
    let snapshot = engine.create_session(history::UNTITLED.to_owned()).await?;

    Ok((snapshot, unreadable))
}

fn has_unfinished_work(session: &SessionSnapshot) -> bool {
    !session.pending.is_empty()
        || session
            .runs
            .iter()
            .any(|run| run.status == RunStatus::Running)
}

/// Whether a running reply or a queued message of `session` uses `provider`.
fn unfinished_work_uses(session: &SessionSnapshot, provider: Provider) -> bool {
    let running = session
        .runs
        .iter()
        .filter(|run| run.status == RunStatus::Running)
        .map(|run| &run.selection);
    let queued = session.pending.iter().map(|pending| &pending.selection);

    running
        .chain(queued)
        .any(|selection| selection.provider == provider)
}

/// Which of the user's standing instructions and chat context a request carried.
fn included_layers(context: &halfstep_core::ContextManifest) -> Option<&'static str> {
    match (
        context.instructions_bytes > 0,
        context.chat_context_bytes > 0,
    ) {
        (true, true) => Some("Your instructions and chat context included"),
        (true, false) => Some("Your instructions included"),
        (false, true) => Some("Chat context included"),
        (false, false) => None,
    }
}

fn web_access(enabled: bool) -> WebAccess {
    if enabled {
        WebAccess::Search
    } else {
        WebAccess::Off
    }
}

fn conversation_web_link(link: &str) -> Option<Url> {
    if link
        .chars()
        .any(|character| character.is_whitespace() || character.is_control() || character == '\\')
    {
        return None;
    }

    let (scheme, authority_and_path) = link.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return None;
    }

    if authority_and_path.is_empty() || authority_and_path.starts_with('/') {
        return None;
    }

    let url = Url::parse(link).ok()?;
    // "https://bank.com@evil.tld" reads as one site and opens another.
    let has_userinfo = !url.username().is_empty() || url.password().is_some();

    (matches!(url.scheme(), "http" | "https") && !has_userinfo)
        .then_some(url)
        .filter(Url::has_host)
}

/// Where the composer's contents sit: the text, the first card and the first
/// toolbar glyph share one leading edge, with a little more room at the sides
/// than above and below.
struct ComposerInset {
    horizontal: Pixels,
    vertical: Pixels,
    /// The editor's own inset, which Kit sets from the control size; the
    /// editor is pulled out by this much so its text starts at `horizontal`.
    editor_horizontal: Pixels,
    /// Offset of the editor box, so its text starts `vertical` below the edge
    /// or a fixed gap below the attachment strip.
    editor_top: Pixels,
    toolbar_top: Pixels,
    /// Pulls the toolbar back by how far an icon button's glyph sits inside it.
    glyph_shift: Pixels,
}

impl ComposerInset {
    fn new(metrics: UiMetrics, has_attachments: bool) -> Self {
        let size = metrics.control_size();
        let editor_top = if has_attachments {
            (metrics.spacing(6.) - size.input_py()).max(px(0.))
        } else {
            -size.input_py()
        };

        Self {
            horizontal: metrics.spacing(12.),
            vertical: metrics.spacing(10.),
            editor_horizontal: size.input_px(),
            editor_top,
            toolbar_top: (metrics.spacing(4.) - size.input_py()).max(px(0.)),
            glyph_shift: -(crate::ui_kit::icon_button_size(metrics)
                - crate::ui_kit::icon_glyph_size(metrics))
                / 2.,
        }
    }
}

/// Room for three lines of typed text, two when compact, plus the editor's inset.
fn composer_editor_height(metrics: UiMetrics) -> Pixels {
    let lines = match metrics.density {
        Density::Comfortable => 3.,
        Density::Compact => 2.,
    };

    px(metrics.body_line_height) * lines + metrics.control_size().input_py() * 2.
}

/// Percent full at which the context ring switches from secondary to primary text color.
const CONTEXT_NEARLY_FULL: f32 = 80.;

/// What the context ring shows, says to VoiceOver, and details in its popover.
#[derive(Debug, Clone, PartialEq)]
struct ContextReadout {
    /// Estimated tokens over the model's input limit, 0 to 100.
    percent: f32,
    label: String,
    /// "42% full".
    headline: String,
    /// "≈54K of 922K tokens used".
    tokens: String,
    /// Shown only when images use at least half of their separate per-request limit.
    images: Option<String>,
}

impl ContextReadout {
    fn new(usage: &ContextUsage) -> Self {
        let ratio = |used: usize, limit: usize| match limit {
            0 => 0.,
            // A display ratio needs no more than f32 precision.
            limit => used as f32 / limit as f32,
        };
        let percent = (ratio(usage.estimated_tokens, usage.window_tokens) * 100.).clamp(0., 100.);
        let headline = format!("{percent:.0}% full");
        let label = if usage.summarized {
            format!("Context {headline}, including a summary of earlier messages")
        } else {
            format!("Context {headline}")
        };
        let images = (ratio(usage.image_bytes, usage.image_budget_bytes) >= 0.5).then(|| {
            format!(
                "Images use {} of the {} MB allowed per request",
                usage.image_bytes.div_ceil(1024 * 1024),
                usage.image_budget_bytes / (1024 * 1024)
            )
        });

        Self {
            percent,
            label,
            headline,
            tokens: format!(
                "≈{} of {} tokens used",
                compact_count(usage.estimated_tokens),
                compact_count(usage.window_tokens)
            ),
            images,
        }
    }
}

/// The ring at the trailing end of the hint row, opening a popover with the details.
fn context_ring(readout: ContextReadout, metrics: UiMetrics, cx: &App) -> impl IntoElement {
    let color = if readout.percent >= CONTEXT_NEARLY_FULL {
        cx.theme().foreground
    } else {
        cx.theme().muted_foreground
    };
    // A larger target than the ring, with margins that keep the hint row's height
    // and the ring where it was.
    let trigger = Button::new("context-usage")
        .ghost()
        .size(metrics.text(28.))
        .m(-metrics.text(4.))
        .p(metrics.text(4.))
        .accessibility_id("composer.context")
        .accessibility_label(readout.label.clone())
        .child(
            div()
                .debug_selector(|| "composer-context".to_owned())
                .size(metrics.text(20.))
                .flex()
                .items_center()
                .justify_center()
                .child(
                    ProgressCircle::new("context-usage-ring")
                        .value(readout.percent)
                        .color(color)
                        .size(metrics.text(12.)),
                ),
        );

    Popover::new("context-usage-popover")
        // Opens above the ring, right-aligned, so it stays inside the panel's edge.
        .anchor(gpui_kit::Anchor::BottomRight)
        .trigger(trigger)
        .content(move |_, _, cx| {
            v_flex()
                .debug_selector(|| "context-popover".to_owned())
                .w(metrics.text(240.))
                .gap(metrics.spacing(6.))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("Context window"),
                )
                .child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(readout.headline.clone()),
                )
                .child(Progress::new("context-usage-bar").value(readout.percent))
                .child(div().text_xs().child(readout.tokens.clone()))
                .when_some(readout.images.clone(), |this, images| {
                    this.child(div().text_xs().child(images))
                })
        })
}

/// A count with its noun, such as "1 image" or "3 images".
fn counted(count: usize, singular: &str, plural: &str) -> String {
    format!("{count} {}", if count == 1 { singular } else { plural })
}

/// A token count abbreviated for a narrow readout: 850, 42K, 1M, 1.05M.
fn compact_count(count: usize) -> String {
    let scaled = |value: usize, unit: usize, suffix: &str| {
        let whole = value / unit;
        let hundredths = (value % unit) * 100 / unit;

        match hundredths {
            0 => format!("{whole}{suffix}"),
            _ if hundredths.is_multiple_of(10) => format!("{whole}.{}{suffix}", hundredths / 10),
            _ => format!("{whole}.{hundredths:02}{suffix}"),
        }
    };

    match count {
        0..1_000 => count.to_string(),
        1_000..=999_000 => format!("{}K", count.div_ceil(1_000)),
        _ => scaled(count.max(1_000_000), 1_000_000, "M"),
    }
}

#[cfg(test)]
mod fixtures {
    use super::*;

    pub(super) fn fixture(window: &mut Window, cx: &mut Context<ChatView>) -> ChatView {
        let session: SessionSnapshot = crate::test_support::snapshot(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "title": "Alignment fixture",
            "messages": [{
                "id": "00000000-0000-0000-0000-000000000002",
                "role": "Assistant",
                "content": "A plain answer.",
                "status": "Complete",
                "created_at_ms": 0,
                "run_id": null
            }],
        }));

        fixture_with(session, window, cx)
    }

    pub(super) fn fixture_with(
        session: SessionSnapshot,
        window: &mut Window,
        cx: &mut Context<ChatView>,
    ) -> ChatView {
        let message_views = session
            .messages
            .iter()
            .map(|message| {
                MessageView::new(
                    message.id,
                    message.role,
                    in_transcript(&session, message),
                    &message.content,
                    false,
                    cx,
                )
            })
            .collect::<Vec<_>>();
        let input = cx.new(|cx| TextareaState::new(window, cx));
        let dictation = Dictation::new(cx.new(SpeechState::new), &input, window, cx);
        let history = history::new_state(window, cx);

        ChatView {
            input,
            send_mode: SendMode::Enter,
            needs_toggle_shortcut: false,
            selection: Some(ModelSelection {
                model: "gpt-6.1-sol".to_owned(),
                ..ModelSelection::default()
            }),
            model_choices: ModelChoices::default(),
            fast_models: FastModels::default(),
            reasoning_efforts: ReasoningEfforts::default(),
            connections: Connections::new().expect("connections need no credentials"),
            composer_mode: ComposerMode::Steer,
            compact_at_percent: halfstep_core::DEFAULT_COMPACT_AT_PERCENT,
            web: WebAccess::Off,
            instructions: String::new(),
            engine: None,
            snapshot: Some(session),
            context_usage: RefCell::default(),
            context_info: RefCell::default(),
            sessions: Vec::new(),
            scroller: ChatView::new_scroller(message_views.len(), cx),
            outline: outline::Outline::new(cx),
            message_hover: None,
            hovered_link: None,
            history,
            #[cfg(test)]
            last_toast: None,
            clock_24h: true,
            message_views,
            events_task: None,
            reveal_task: None,
            screen: Screen::Conversation,
            busy: false,
            error: None,
            dismissed_error: None,
            notice: None,
            running_reply: None,
            capture: screen_ask::Capture::default(),
            screen_permission: ScreenPermission::default(),
            pending_images: Vec::new(),
            pending_texts: Vec::new(),
            queued_edit: None,
            dictation,
            suggestions: Suggestions::new(false, crate::settings::SuggestionModel::Fast, None),
            chat_context: ChatContextEditor::new(window, cx),
            draft_empty: true,
        }
    }
}

#[cfg(test)]
mod alignment_tests {
    use super::fixtures::{fixture, fixture_with};
    use super::*;
    use gpui_kit::component::{Theme, WindowExt as _};
    use gpui_kit::{Bounds, ClipboardItem, Focusable, TestAppContext, VisualTestContext, size};

    #[gpui::test]
    fn the_transcript_is_dated_once_per_day(cx: &mut TestAppContext) {
        crate::test_support::init(cx);

        let day = 86_400_000_i64;
        let message = |id: u8, role: &str, at: i64| {
            serde_json::json!({
                "id": format!("00000000-0000-0000-0000-0000000000{id:02}"),
                "role": role,
                "content": "Hello.",
                "status": "Complete",
                "created_at_ms": at,
                "run_id": null
            })
        };
        let session: SessionSnapshot = crate::test_support::snapshot(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "title": "Dated fixture",
            "messages": [
                message(2, "User", 10 * day),
                message(3, "Assistant", 10 * day + 60_000),
                message(4, "User", 12 * day),
            ],
        }));

        let (window, _) =
            crate::test_support::open_window(cx, Some(size(px(520.), px(900.))), |window, cx| {
                fixture_with(session, window, cx)
            });
        let mut window_cx = VisualTestContext::from_window(window, cx);
        for _ in 0..3 {
            window_cx.update(|window, cx| window.draw(cx).clear(cx));
        }

        assert!(
            window_cx.debug_bounds("message-0-day").is_some(),
            "the first message is dated"
        );
        assert!(
            window_cx.debug_bounds("message-1-day").is_none(),
            "a reply the same day is not"
        );
        assert!(
            window_cx.debug_bounds("message-2-day").is_some(),
            "a later day is"
        );
    }

    #[gpui::test]
    fn context_usage_is_counted_again_when_what_it_counts_changes(cx: &mut TestAppContext) {
        crate::test_support::init(cx);
        let (window, view) = crate::test_support::open_window(cx, None, fixture);
        let mut window_cx = VisualTestContext::from_window(window, cx);

        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                let first = chat.context_usage();
                assert_eq!(chat.context_usage(), first, "kept while nothing changes");

                let mut longer = chat.snapshot.clone().expect("fixture conversation");
                longer.chat_context = Some("Some context. ".repeat(100));
                chat.apply_snapshot(longer, cx);
                let grown = chat.context_usage();
                assert!(grown.estimated_tokens > first.estimated_tokens);

                chat.instructions = "Answer briefly. ".repeat(100);
                let instructed = chat.context_usage();
                assert!(instructed.estimated_tokens > grown.estimated_tokens);

                chat.compact_at_percent = 50;
                assert_ne!(chat.context_usage(), instructed);
            })
        });
    }

    #[gpui::test]
    fn a_dismissed_error_stays_hidden_until_it_changes(cx: &mut TestAppContext) {
        crate::test_support::init(cx);
        let (window, view) = crate::test_support::open_window(cx, None, fixture);
        let mut window_cx = VisualTestContext::from_window(window, cx);
        let receive = |window_cx: &mut VisualTestContext, error: Option<&str>| {
            window_cx.update(|_, cx| {
                view.update(cx, |chat, cx| {
                    let mut snapshot = chat.snapshot.clone().expect("a conversation");
                    snapshot.last_error = error.map(str::to_owned);
                    chat.apply_snapshot(snapshot, cx);

                    chat.visible_error()
                })
            })
        };

        assert_eq!(
            receive(&mut window_cx, Some("Rate limited")).as_deref(),
            Some("Rate limited")
        );

        window_cx.update(|_, cx| view.update(cx, |chat, cx| chat.dismiss_error(cx)));
        assert_eq!(receive(&mut window_cx, Some("Rate limited")), None);

        assert_eq!(receive(&mut window_cx, None), None);
        assert_eq!(
            receive(&mut window_cx, Some("Rate limited")).as_deref(),
            Some("Rate limited"),
            "the same error after a cleared one is new"
        );
    }

    #[gpui::test]
    fn tabbing_to_a_hidden_copy_button_shows_its_row(cx: &mut TestAppContext) {
        crate::test_support::init(cx);
        let (window, view) =
            crate::test_support::open_window(cx, Some(size(px(440.), px(900.))), fixture);
        let mut window_cx = VisualTestContext::from_window(window, cx);
        let draw = |window_cx: &mut VisualTestContext| {
            for _ in 0..3 {
                window_cx.update(|window, cx| window.draw(cx).clear(cx));
            }
        };
        let shown = |window_cx: &mut VisualTestContext| {
            window_cx.update(|window, cx| view.read(cx).shows_actions(0, false, false, window))
        };
        draw(&mut window_cx);
        assert!(!shown(&mut window_cx), "hidden until pointed at or focused");

        let mut stops = 0;
        while !shown(&mut window_cx) {
            assert!(stops < 50, "Tab never reached the reply's Copy");
            window_cx.update(|window, cx| window.focus_next(cx));
            draw(&mut window_cx);
            stops += 1;
        }

        window_cx.update(|window, cx| window.focus_next(cx));
        draw(&mut window_cx);
        assert!(
            !shown(&mut window_cx),
            "the row hides again once focus moves on"
        );
    }

    #[gpui::test]
    fn a_stopped_reply_leads_its_footer_with_the_status(cx: &mut TestAppContext) {
        crate::test_support::init(cx);

        let session: SessionSnapshot = crate::test_support::snapshot(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "title": "Stopped fixture",
            "created_at_ms": 0, "updated_at_ms": 0, "paused": false, "last_error": null,
            "messages": [
                {"id": "00000000-0000-0000-0000-000000000002", "role": "User", "content": "Hi",
                 "status": "Complete", "created_at_ms": 0, "run_id": null},
                {"id": "00000000-0000-0000-0000-000000000003", "role": "Assistant", "content": "Hey!",
                 "status": "Interrupted", "created_at_ms": 0, "run_id": null}
            ],
        }));

        let (window, _) =
            crate::test_support::open_window(cx, Some(size(px(520.), px(640.))), |window, cx| {
                fixture_with(session, window, cx)
            });
        let mut window_cx = VisualTestContext::from_window(window, cx);
        for _ in 0..3 {
            window_cx.update(|window, cx| window.draw(cx).clear(cx));
        }

        let body = window_cx
            .debug_bounds("message-1-body")
            .expect("reply rendered");
        let note = window_cx
            .debug_bounds("message-1-note")
            .expect("status rendered");
        let time = window_cx
            .debug_bounds("message-1-time")
            .expect("time rendered");

        assert!(
            (note.left() - body.left()).abs() <= px(0.5),
            "Stopped starts where the reply's text does: {note:?} {body:?}"
        );
        assert!(time.left() > note.right(), "then the actions: {time:?}");
    }

    #[gpui::test]
    fn a_sent_message_with_code_gets_a_wide_bubble(cx: &mut TestAppContext) {
        crate::test_support::init(cx);

        let session: SessionSnapshot = crate::test_support::snapshot(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "title": "Code bubble fixture",
            "messages": [{
                "id": "00000000-0000-0000-0000-000000000002",
                "role": "User",
                "content": "test\n```json\n{\"a\": 1}\n```",
                "status": "Complete",
                "created_at_ms": 0,
                "run_id": null
            }],
        }));

        let (window, _) =
            crate::test_support::open_window(cx, Some(size(px(520.), px(640.))), |window, cx| {
                fixture_with(session, window, cx)
            });
        let mut window_cx = VisualTestContext::from_window(window, cx);
        for _ in 0..3 {
            window_cx.update(|window, cx| window.draw(cx).clear(cx));
        }

        let row = window_cx.debug_bounds("message-0").expect("row rendered");
        let body = window_cx
            .debug_bounds("message-0-body")
            .expect("bubble body rendered");

        assert!(
            body.size.width > row.size.width * 0.6,
            "the bubble takes most of the row instead of squeezing the code: {body:?} in {row:?}"
        );
    }

    #[gpui::test]
    fn chat_readouts_share_one_rendered_left_edge(cx: &mut TestAppContext) {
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
                let (window, _view) =
                    crate::test_support::open_window(cx, Some(size(px(440.), px(1200.))), fixture);
                let mut window_cx = VisualTestContext::from_window(window, cx);
                for _ in 0..3 {
                    window_cx.update(|window, cx| window.draw(cx).clear(cx));
                }
                let metrics = UiMetrics {
                    density,
                    body_font_size,
                    ..UiMetrics::default()
                };
                let reply = window_cx
                    .debug_bounds("message-0-body")
                    .expect("assistant reply rendered");

                for selector in ["composer-border", "composer-hint"] {
                    let bounds = window_cx
                        .debug_bounds(selector)
                        .unwrap_or_else(|| panic!("{selector} rendered"));

                    assert_eq!(
                        bounds.left(),
                        metrics.panel_gutter(),
                        "{selector} must sit at the panel margin in {density:?} at {body_font_size}pt"
                    );
                }

                // The fast mode toggle, the model and Send share the composer's
                // tool row, in that order, centered on one line; the toggle and
                // the model touch, so they read as one group. The model button
                // hugs the name, so the tooltip centers on it.
                let composer = window_cx
                    .debug_bounds("composer-border")
                    .expect("composer rendered");
                let button = window_cx
                    .debug_bounds("composer-model-button")
                    .expect("model button rendered");
                let fast = window_cx
                    .debug_bounds("composer-fast-mode")
                    .expect("the fixture's model offers fast mode");
                let send = window_cx
                    .debug_bounds("composer-send")
                    .expect("send rendered");
                assert!(
                    fast.right() <= button.left() && button.right() < send.left(),
                    "lightning, model, then Send: {fast:?} {button:?} {send:?}"
                );
                assert!(
                    button.left() - fast.right() <= px(0.5),
                    "the lightning sits against the model, one group: {fast:?} {button:?}"
                );
                for (name, bounds) in [("lightning", fast), ("model", button)] {
                    assert!(
                        (bounds.center().y - send.center().y).abs() <= px(0.5),
                        "the {name} is centered on Send's line: {bounds:?} {send:?}"
                    );
                }
                assert!(
                    button.size.width < composer.size.width / 2.,
                    "the model button hugs its name: {button:?}"
                );

                // The transcript starts at the panel margin; layout snaps it to the
                // pixel grid.
                assert!(
                    (reply.left() - outline::transcript_leading(metrics)).abs() <= px(0.5),
                    "the reply starts at the panel margin in {density:?} at {body_font_size}pt: {reply:?}"
                );

                let button = window_cx
                    .debug_bounds("composer-model-button")
                    .expect("model button rendered");
                let label = window_cx
                    .debug_bounds("composer-model-label")
                    .expect("model label rendered");

                assert!(
                    label.left() > button.left(),
                    "model label needs left padding"
                );
                assert!(
                    label.right() < button.right(),
                    "model label needs right padding"
                );

                let composer = window_cx
                    .debug_bounds("composer-border")
                    .expect("composer rendered");
                let context = window_cx
                    .debug_bounds("composer-context")
                    .expect("context ring rendered");

                assert!(
                    (context.right() - composer.right()).abs() <= px(0.5),
                    "context ring must align with the composer's trailing edge: {context:?} {composer:?}"
                );
            }
        }
    }

    /// Draws the composer with `display_name` selected at `effort`, checks that its
    /// row stays one line, and returns the label's width and the effort's bounds.
    fn model_label_layout(
        display_name: &str,
        effort: Option<ReasoningEffort>,
        cx: &mut TestAppContext,
    ) -> (f32, Option<Bounds<Pixels>>) {
        let display_name = display_name.to_owned();

        let (window, _view) =
            crate::test_support::open_window(cx, Some(size(px(440.), px(800.))), |window, cx| {
                let mut view = fixture(window, cx);
                let selection = ModelSelection {
                    provider: Provider::Anthropic,
                    model: "claude-opus-5-5".to_owned(),
                    display_name: Some(display_name.clone()),
                    account_id: None,
                };
                view.reasoning_efforts.set(&selection, effort);
                view.selection = Some(selection);

                view
            });
        let mut window_cx = VisualTestContext::from_window(window, cx);
        for _ in 0..3 {
            window_cx.update(|window, cx| window.draw(cx).clear(cx));
        }
        let button = window_cx
            .debug_bounds("composer-model-button")
            .expect("model button rendered");
        let label = window_cx
            .debug_bounds("composer-model-label")
            .expect("model label rendered");
        let send = window_cx
            .debug_bounds("composer-send")
            .expect("send rendered");
        let tools = window_cx
            .debug_bounds("composer-tools")
            .expect("composer tools rendered");

        assert!(
            label.right() < button.right(),
            "label stays inside its button"
        );
        assert!(
            tools.right() < button.left() && button.right() <= send.left(),
            "the model button fits between the tools and Send: {tools:?} {button:?} {send:?}"
        );
        assert!(
            (button.center().y - send.center().y).abs() <= px(0.5),
            "the model stays on Send's line"
        );

        let effort = window_cx.debug_bounds("composer-effort-label");
        if let Some(effort) = effort {
            assert!(
                label.right() <= effort.left() && effort.right() < button.right(),
                "the effort follows the name inside the button: {label:?} {effort:?} {button:?}"
            );
            assert!(
                (effort.center().y - label.center().y).abs() <= px(0.5)
                    && effort.size.height <= label.size.height + px(0.5),
                "the effort stays on the name's line: {label:?} {effort:?}"
            );
        }

        (f32::from(label.size.width), effort)
    }

    #[gpui::test]
    fn the_model_label_uses_the_room_its_row_has(cx: &mut TestAppContext) {
        crate::test_support::init(cx);

        let (cut_before, _) = model_label_layout("Claude Opus 5.5 Extended", None, cx);
        let (longer, _) = model_label_layout("Claude Opus 5.5 Extended Thinking", None, cx);
        let (too_long, _) = model_label_layout(
            "Claude Opus 5.5 Extended Thinking Preview with a very long provider suffix",
            None,
            cx,
        );

        assert!(
            longer > cut_before,
            "a name past 24 characters must not be cut while there is room"
        );
        assert!(
            too_long >= longer,
            "a name with no room left is truncated, not wrapped"
        );
    }

    #[gpui::test]
    fn a_chosen_effort_shows_whole_beside_a_truncated_model_name(cx: &mut TestAppContext) {
        crate::test_support::init(cx);

        let (_, unchosen) = model_label_layout("Claude Opus 5.5", None, cx);
        let (_, short) = model_label_layout("Claude Opus 5.5", Some(ReasoningEffort::XHigh), cx);
        let (_, long) = model_label_layout(
            "Claude Opus 5.5 Extended Thinking Preview with a very long provider suffix",
            Some(ReasoningEffort::XHigh),
            cx,
        );
        let (_, stale) = model_label_layout("Claude Opus 5.5", Some(ReasoningEffort::Minimal), cx);

        assert!(unchosen.is_none(), "Default shows the model name only");
        assert!(
            stale.is_none(),
            "a level the model does not accept shows as Default"
        );

        let short = short.expect("a chosen effort shows beside the model");
        let long = long.expect("a long name keeps the effort");

        assert!(
            (long.size.width - short.size.width).abs() <= px(0.5),
            "the effort never shrinks: {short:?} {long:?}"
        );
    }

    /// Opens the 520 pt composer with `selection`, and records the view's events.
    fn effort_fixture(
        selection: ModelSelection,
        cx: &mut TestAppContext,
    ) -> (
        VisualTestContext,
        Entity<ChatView>,
        Rc<RefCell<Vec<String>>>,
    ) {
        let (mut window_cx, view, _) = composer_layout(cx, false);
        let events = Rc::new(RefCell::new(Vec::new()));

        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| chat.set_selection(Some(selection), cx));
            let events = events.clone();
            cx.subscribe(&view, move |_, event: &ChatEvent, _| {
                let name = match event {
                    ChatEvent::ReasoningEffortsChanged(efforts) => {
                        let levels: Vec<_> = efforts.0.iter().map(|entry| entry.effort).collect();
                        format!("effort {levels:?}")
                    }
                    ChatEvent::ModelPicked(selection) => format!("model {}", selection.model),
                    _ => "other".to_owned(),
                };
                events.borrow_mut().push(name);
            })
            .detach();
        });
        draw(&mut window_cx);

        (window_cx, view, events)
    }

    fn open_model_menu(window_cx: &mut VisualTestContext) {
        let button = window_cx
            .debug_bounds("composer-model-button")
            .expect("model button rendered");

        window_cx.simulate_click(button.center(), Default::default());
        window_cx.run_until_parked();
        draw(window_cx);

        assert!(
            window_cx.debug_bounds("model-menu-group").is_some(),
            "clicking the model opens its menu"
        );
    }

    /// Presses each key with a frame between, as the menu lays out its submenu.
    fn press(window_cx: &mut VisualTestContext, keys: &[&str]) {
        for key in keys {
            window_cx.simulate_keystrokes(key);
            window_cx.run_until_parked();
            draw(window_cx);
        }
    }

    fn anthropic(model: &str) -> ModelSelection {
        ModelSelection {
            provider: Provider::Anthropic,
            model: model.to_owned(),
            display_name: None,
            account_id: None,
        }
    }

    #[gpui::test]
    fn picking_an_effort_from_the_model_menu_saves_it_and_names_it(cx: &mut TestAppContext) {
        let (mut window_cx, view, events) = effort_fixture(anthropic("claude-opus-5-5"), cx);

        assert!(window_cx.debug_bounds("composer-effort-label").is_none());

        // The Effort row is the menu's last. The menu sits at the window's right
        // edge, so its submenu opens to the left, where Left enters it; Default
        // comes first, then Low, Medium and High.
        open_model_menu(&mut window_cx);
        press(
            &mut window_cx,
            &["up", "left", "down", "down", "down", "enter"],
        );

        let sent: Vec<_> = view.read_with(&window_cx, |chat, _| {
            chat.engine_settings()
                .reasoning_efforts
                .into_iter()
                .map(|entry| (entry.model.model, entry.effort))
                .collect()
        });

        assert_eq!(*events.borrow(), ["effort [High]"]);
        assert_eq!(
            sent,
            [("claude-opus-5-5".to_owned(), ReasoningEffort::High)],
            "the engine gets the choice for the next reply"
        );
        assert!(
            window_cx.debug_bounds("model-menu-group").is_none(),
            "picking a level closes the menu with its submenu"
        );
        assert!(
            window_cx.debug_bounds("composer-effort-label").is_some(),
            "the model button names the level"
        );

        open_model_menu(&mut window_cx);
        press(&mut window_cx, &["up", "left", "enter"]);

        assert_eq!(*events.borrow(), ["effort [High]", "effort []"]);
        assert!(
            window_cx.debug_bounds("composer-effort-label").is_none(),
            "Default names no level"
        );
    }

    #[gpui::test]
    fn a_model_without_effort_levels_has_no_effort_row(cx: &mut TestAppContext) {
        let selection = ModelSelection {
            provider: Provider::OpenAi,
            model: "gpt-4.1".to_owned(),
            display_name: None,
            account_id: None,
        };
        let (mut window_cx, view, events) = effort_fixture(selection, cx);

        assert!(view.read_with(&window_cx, |chat, _| chat.effort_choice().is_none()));

        // The model is the menu's last row.
        open_model_menu(&mut window_cx);
        press(&mut window_cx, &["up", "enter"]);

        assert_eq!(*events.borrow(), ["model gpt-4.1"]);
    }

    #[gpui::test]
    fn context_ring_opens_its_details_inside_the_panel(cx: &mut TestAppContext) {
        let (mut window_cx, _view) = open_queue_fixture(cx);
        draw(&mut window_cx);
        let ring = window_cx
            .debug_bounds("composer-context")
            .expect("context ring rendered");
        assert!(window_cx.debug_bounds("context-popover").is_none());

        window_cx.simulate_click(ring.center(), Default::default());
        window_cx.run_until_parked();
        draw(&mut window_cx);
        let popover = window_cx
            .debug_bounds("context-popover")
            .expect("clicking the ring opens its details");

        assert!(
            popover.bottom() <= ring.top(),
            "details open above the ring"
        );
        assert!(
            popover.right() <= ring.right() + px(1.) && popover.left() >= px(0.),
            "details stay inside the panel: {popover:?} for ring {ring:?}"
        );
    }

    #[test]
    fn context_readout_reports_model_tokens_and_mentions_images_only_when_close() {
        let text = ContextReadout::new(&ContextUsage {
            estimated_tokens: 42_100,
            window_tokens: 922_000,
            compact_at_tokens: 829_800,
            image_bytes: 1024 * 1024,
            image_budget_bytes: 20 * 1024 * 1024,
            summarized: false,
        });
        let images = ContextReadout::new(&ContextUsage {
            estimated_tokens: 1_000,
            window_tokens: 128_000,
            compact_at_tokens: 115_200,
            image_bytes: 18 * 1024 * 1024,
            image_budget_bytes: 20 * 1024 * 1024,
            summarized: true,
        });
        let empty = ContextReadout::new(&ContextUsage::default());

        assert_eq!(text.label, "Context 5% full");
        assert_eq!(text.tokens, "≈43K of 922K tokens used");
        assert_eq!(text.images, None, "a small screenshot is not worth a line");
        assert_eq!(images.percent.round(), 1.);
        assert_eq!(
            images.images.as_deref(),
            Some("Images use 18 of the 20 MB allowed per request")
        );
        assert_eq!(
            images.label,
            "Context 1% full, including a summary of earlier messages"
        );
        assert_eq!(empty.percent, 0.);
    }

    #[test]
    fn counts_and_token_amounts_read_naturally() {
        assert_eq!(counted(1, "image", "images"), "1 image");
        assert_eq!(counted(0, "image", "images"), "0 images");
        assert_eq!(counted(2, "message", "messages"), "2 messages");
        assert_eq!(compact_count(850), "850");
        assert_eq!(compact_count(42_100), "43K");
        assert_eq!(compact_count(999_000), "999K");
        assert_eq!(compact_count(999_001), "1M", "never 1000K");
        assert_eq!(compact_count(1_000_000), "1M");
        assert_eq!(compact_count(1_050_000), "1.05M");
        assert_eq!(compact_count(1_500_000), "1.5M");
    }

    fn open_queue_fixture(cx: &mut TestAppContext) -> (VisualTestContext, Entity<ChatView>) {
        crate::test_support::init(cx);
        let (window, view) =
            crate::test_support::open_window(cx, Some(size(px(440.), px(1200.))), |window, cx| {
                fixture_with(pending_tray::tests::queued_session(), window, cx)
            });

        (VisualTestContext::from_window(window, cx), view)
    }

    fn draw(window_cx: &mut VisualTestContext) {
        for _ in 0..3 {
            window_cx.update(|window, cx| window.draw(cx).clear(cx));
        }
    }

    #[gpui::test]
    fn queued_messages_wait_in_the_tray_until_their_run_starts(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_queue_fixture(cx);
        draw(&mut window_cx);

        assert!(window_cx.debug_bounds("message-0").is_some());
        for hidden in ["message-2", "message-3"] {
            assert!(
                window_cx.debug_bounds(hidden).is_none(),
                "{hidden} is queued, not sent"
            );
        }
        assert!(window_cx.debug_bounds("pending-tray").is_some());
        assert!(window_cx.debug_bounds("queued-row-0").is_some());
        assert!(window_cx.debug_bounds("queued-row-1").is_some());

        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                let mut session = chat.snapshot.clone().expect("fixture session");
                pending_tray::tests::start_run(&mut session, 2);
                chat.apply_snapshot(session, cx);
            })
        });
        draw(&mut window_cx);

        assert!(
            window_cx.debug_bounds("message-2").is_some(),
            "the first queued message moves into the transcript when its run starts"
        );
        assert!(window_cx.debug_bounds("message-3").is_none());
        assert!(window_cx.debug_bounds("queued-row-0").is_some());
        assert!(
            window_cx.debug_bounds("queued-row-1").is_none(),
            "only the started message leaves the tray"
        );
    }

    #[gpui::test]
    fn sent_messages_sit_in_trailing_bubbles_and_replies_span_the_column(cx: &mut TestAppContext) {
        let (mut window_cx, _view) = open_queue_fixture(cx);
        draw(&mut window_cx);
        let composer = window_cx
            .debug_bounds("composer-border")
            .expect("composer rendered");
        let sent = window_cx
            .debug_bounds("message-0-body")
            .expect("sent message rendered");
        let reply = window_cx
            .debug_bounds("message-1-body")
            .expect("reply rendered");

        assert!(
            sent.left() > composer.left() + composer.size.width / 2.,
            "a short message hugs the trailing edge: {sent:?}"
        );
        assert!(
            sent.right() < composer.right(),
            "its text sits inside the bubble's padding"
        );
        assert!(
            (reply.left() - outline::transcript_leading(UiMetrics::default())).abs() <= px(0.5),
            "a reply starts at the transcript column's leading edge: {reply:?}"
        );
    }

    #[gpui::test]
    fn a_message_shows_its_actions_while_the_pointer_is_over_it(cx: &mut TestAppContext) {
        use gpui_kit::Modifiers;

        let (mut window_cx, view) = open_queue_fixture(cx);
        draw(&mut window_cx);
        let sent = window_cx
            .debug_bounds("message-0")
            .expect("sent message rendered");
        let time = window_cx
            .debug_bounds("message-0-time")
            .expect("its time is laid out before it shows");
        let composer = window_cx
            .debug_bounds("composer-border")
            .expect("composer rendered");

        assert!(
            time.right() <= sent.right() && time.top() > sent.top(),
            "the time sits under the bubble"
        );

        window_cx.simulate_mouse_move(sent.center(), None, Modifiers::default());
        draw(&mut window_cx);
        assert_eq!(
            view.read_with(&window_cx, |chat, _| chat.message_hover),
            Some(0)
        );

        window_cx.simulate_mouse_move(composer.center(), None, Modifiers::default());
        draw(&mut window_cx);
        assert_eq!(
            view.read_with(&window_cx, |chat, _| chat.message_hover),
            None
        );
    }

    #[gpui::test]
    fn queued_messages_edit_in_place_and_late_edits_are_kept(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_queue_fixture(cx);
        let third = view.read_with(&window_cx, |chat, _| {
            chat.snapshot.as_ref().expect("fixture session").messages[2].id
        });

        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| chat.begin_queued_edit(third, window, cx))
        });
        draw(&mut window_cx);
        assert!(window_cx.debug_bounds("queued-edit").is_some());
        assert_eq!(
            view.read_with(&window_cx, |chat, cx| {
                let edit = chat.queued_edit.as_ref().expect("editing");
                (edit.message(), chat.has_draft(cx))
            }),
            (third, false),
            "editing happens in the row, not in the composer"
        );

        window_cx.update(|_, cx| view.update(cx, |chat, cx| chat.cancel_queued_edit(cx)));
        draw(&mut window_cx);
        assert!(window_cx.debug_bounds("queued-edit").is_none());

        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                chat.keep_unsent_edit("Late edit", window, cx)
            })
        });
        let (draft, notice) = view.read_with(&window_cx, |chat, cx| {
            (
                chat.input.read(cx).value().to_string(),
                chat.last_toast.as_ref().map(ToString::to_string),
            )
        });
        assert_eq!(
            window_cx.update(|window, cx| window.notifications(cx).len()),
            1
        );
        assert_eq!(
            draft, "Late edit",
            "an empty composer receives the late edit"
        );
        assert_eq!(
            notice.as_deref(),
            Some("Already sent; your edit is in the composer.")
        );

        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                chat.keep_unsent_edit("Second late edit", window, cx)
            })
        });
        let (draft, notice) = view.read_with(&window_cx, |chat, cx| {
            (
                chat.input.read(cx).value().to_string(),
                chat.last_toast.as_ref().map(ToString::to_string),
            )
        });
        assert_eq!(
            window_cx.update(|window, cx| window.notifications(cx).len()),
            1,
            "a second toast replaces the previous one rather than stacking"
        );
        assert_eq!(draft, "Late edit", "an existing draft is never overwritten");
        assert_eq!(
            notice.as_deref(),
            Some("Already sent; your edit was copied.")
        );
        assert_eq!(
            window_cx
                .update(|_, cx| cx.read_from_clipboard())
                .and_then(|item| item.text()),
            Some("Second late edit".to_owned())
        );
    }

    #[gpui::test]
    fn leaving_a_queued_edit_keeps_changed_text_and_ends_an_unchanged_one(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_queue_fixture(cx);
        let third = view.read_with(&window_cx, |chat, _| {
            chat.snapshot.as_ref().expect("fixture session").messages[2].id
        });
        let begin = |window_cx: &mut VisualTestContext| {
            window_cx.update(|window, cx| {
                view.update(cx, |chat, cx| chat.begin_queued_edit(third, window, cx))
            });
        };
        let leave = |window_cx: &mut VisualTestContext| {
            window_cx.update(|window, cx| {
                view.update(cx, |chat, cx| chat.leave_queued_edit(window, cx))
            });
        };

        begin(&mut window_cx);
        leave(&mut window_cx);

        assert!(
            view.read_with(&window_cx, |chat, _| chat.queued_edit.is_none()),
            "an unchanged edit just ends"
        );

        begin(&mut window_cx);
        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                let input = chat.queued_edit.as_ref().expect("editing").input.clone();
                input.update(cx, |input, cx| input.set_value("Changed", window, cx));
            })
        });
        leave(&mut window_cx);

        assert!(
            view.read_with(&window_cx, |chat, _| chat.queued_edit.is_some()),
            "a changed edit is saved, not discarded"
        );
    }

    #[gpui::test]
    fn opening_conversations_keeps_a_changed_queued_edit(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_queue_fixture(cx);
        let third = view.read_with(&window_cx, |chat, _| {
            chat.snapshot.as_ref().expect("fixture session").messages[2].id
        });

        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                chat.begin_queued_edit(third, window, cx);
                let input = chat.queued_edit.as_ref().expect("editing").input.clone();
                input.update(cx, |input, cx| input.set_value("Changed", window, cx));
                chat.show_history(window, cx);
            })
        });

        assert!(
            view.read_with(&window_cx, |chat, _| chat.queued_edit.is_some()),
            "Cmd-Y saves the changed text instead of dropping it"
        );
    }

    fn reply_status(session: SessionId, status: RunStatus) -> EngineEvent {
        EngineEvent::ReplyStatus { session, status }
    }

    fn record_cues(
        window_cx: &mut VisualTestContext,
        view: &Entity<ChatView>,
    ) -> Rc<RefCell<Vec<Option<ReplyCue>>>> {
        let events = Rc::new(RefCell::new(Vec::new()));
        window_cx.update(|_, cx| {
            let events = events.clone();
            cx.subscribe(view, move |_, event: &ChatEvent, _| {
                if let ChatEvent::ReplyChanged(_, cue) = event {
                    events.borrow_mut().push(*cue);
                }
            })
            .detach();
        });
        events
    }

    #[gpui::test]
    fn pill_reports_only_reply_transitions_to_the_panel(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_queue_fixture(cx);
        let events = record_cues(&mut window_cx, &view);
        let mut session = pending_tray::tests::queued_session();
        session.pending.truncate(1);
        session.messages.truncate(2);
        session.messages[1].run_id = Some(session.runs[0].id);
        view.update(&mut window_cx, |chat, cx| {
            chat.handle_event(EngineEvent::SessionChanged(session.clone()), cx);
            chat.handle_event(reply_status(session.id, RunStatus::Running), cx);
            chat.handle_event(
                EngineEvent::ReplyStreamed {
                    session: session.id,
                    run: session.runs[0].id,
                    from: session.messages[1].content.len(),
                    text: " answer".to_owned(),
                },
                cx,
            );
            session.messages[1].content.push_str(" answer");
            chat.handle_event(EngineEvent::SessionChanged(session.clone()), cx);
        });
        assert_eq!(
            *events.borrow(),
            [Some(ReplyCue::Running)],
            "only the start, not streamed text"
        );

        session.runs[0].status = RunStatus::Complete;
        session.messages[1].status = MessageStatus::Complete;
        session.pending.clear();
        view.update(&mut window_cx, |chat, cx| {
            chat.handle_event(EngineEvent::SessionChanged(session.clone()), cx);
            chat.handle_event(reply_status(session.id, RunStatus::Complete), cx);
            session.title = "Late title".to_owned();
            chat.handle_event(EngineEvent::SessionChanged(session), cx);
        });
        assert_eq!(
            *events.borrow(),
            [Some(ReplyCue::Running), Some(ReplyCue::Finished)],
            "one completion, not the title"
        );
    }

    #[gpui::test]
    fn pill_waits_for_the_matching_conversation_after_settings(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_queue_fixture(cx);
        let session = pending_tray::tests::queued_session();
        let other = crate::test_support::snapshot(serde_json::json!({}));
        window_cx.update(|window, cx| {
            for outcome in [ReplyCue::Finished, ReplyCue::Failed] {
                let mut reply = crate::PillReply::default();
                let mut layout = crate::PanelLayout::Expanded;
                assert!(!reply.update(session.id, Some(ReplyCue::Running), layout));
                assert!(!reply.update(session.id, Some(outcome), layout));
                let bounds = layout.collapse(window.bounds());
                assert_eq!(reply.cue(), None, "no outcome from an expanded panel");
                assert!(reply.update(session.id, Some(outcome), layout));
                layout.expand(bounds);
                crate::expanded_body(
                    Some(div().into_any_element()),
                    &view,
                    &mut reply,
                    window,
                    cx,
                );
                layout.collapse(window.bounds());
                assert_eq!(
                    reply.cue(),
                    Some(outcome),
                    "Settings did not acknowledge the reply"
                );
                layout.expand(bounds);
                for screen in [Screen::History, Screen::Context] {
                    view.update(cx, |chat, _| chat.screen = screen);
                    crate::expanded_body(None, &view, &mut reply, window, cx);
                    assert_eq!(reply.cue(), Some(outcome));
                }
                view.update(cx, |chat, cx| {
                    chat.screen = Screen::Conversation;
                    chat.apply_snapshot(other.clone(), cx);
                });
                crate::expanded_body(None, &view, &mut reply, window, cx);
                assert_eq!(reply.cue(), Some(outcome), "other conversation");

                reply.update(other.id, Some(ReplyCue::Running), layout);
                assert_eq!(reply.cue(), Some(ReplyCue::Running));
                reply.update(other.id, Some(ReplyCue::Finished), layout);
                layout.collapse(window.bounds());
                assert_eq!(
                    reply.cue(),
                    Some(outcome),
                    "the first reply is still unseen"
                );

                reply.update(other.id, Some(ReplyCue::Finished), layout);
                assert_eq!(reply.cue(), Some(ReplyCue::Finished));
                layout.expand(bounds);
                crate::expanded_body(None, &view, &mut reply, window, cx);
                assert_eq!(reply.cue(), Some(outcome), "only the second reply was seen");

                view.update(cx, |chat, cx| chat.apply_snapshot(session.clone(), cx));
                crate::expanded_body(None, &view, &mut reply, window, cx);
                assert_eq!(reply.cue(), None);
            }
        });
    }

    #[gpui::test]
    fn pill_tracks_background_work_through_compaction_and_queued_turns(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_queue_fixture(cx);
        let mut session = pending_tray::tests::queued_session();
        let other = crate::test_support::snapshot(serde_json::json!({}));
        let mut layout = crate::PanelLayout::Expanded;
        layout.collapse(Bounds::default());
        let reply = Rc::new(RefCell::new(crate::PillReply::default()));
        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| chat.apply_snapshot(other.clone(), cx));
            let reply = reply.clone();
            cx.subscribe(&view, move |_, event: &ChatEvent, _| match event {
                ChatEvent::ReplyChanged(id, cue) => {
                    reply.borrow_mut().update(*id, *cue, layout);
                }
                ChatEvent::ConversationDeleted(id) => {
                    reply.borrow_mut().forget(*id);
                }
                _ => {}
            })
            .detach();
        });
        let mut send = |event, expected| {
            view.update(&mut window_cx, |chat, cx| chat.handle_event(event, cx));
            assert_eq!(reply.borrow().cue(), expected);
        };
        let running = Some(ReplyCue::Running);
        let failed = Some(ReplyCue::Failed);
        let id = session.id;
        send(reply_status(other.id, RunStatus::Running), running);
        send(reply_status(other.id, RunStatus::Stopped), None);
        send(reply_status(other.id, RunStatus::Running), running);
        send(reply_status(id, RunStatus::Stopped), None);

        send(EngineEvent::SessionChanged(session.clone()), None);
        send(reply_status(id, RunStatus::Running), running);

        session.runs[0].status = RunStatus::Complete;
        session.pending.remove(0);
        send(EngineEvent::SessionChanged(session.clone()), running);
        session.compacting = true;
        send(EngineEvent::SessionChanged(session.clone()), running);
        session.compacting = false;
        session.paused = true;
        session.last_error = Some("Could not summarize".to_owned());
        send(EngineEvent::SessionChanged(session), running);
        send(reply_status(id, RunStatus::Failed), failed);

        send(reply_status(other.id, RunStatus::Running), running);
        send(reply_status(other.id, RunStatus::Stopped), failed);
        send(reply_status(other.id, RunStatus::Running), running);
        send(EngineEvent::SessionDeleted(id), running);
        send(reply_status(other.id, RunStatus::Stopped), None);

        send(reply_status(other.id, RunStatus::Running), running);
        send(reply_status(other.id, RunStatus::Interrupted), failed);
        let third = crate::test_support::snapshot(serde_json::json!({
            "id": "00000000-0000-0000-0000-0000000000ff"
        }));
        send(reply_status(third.id, RunStatus::Running), running);
        send(EngineEvent::SessionDeleted(third.id), failed);
        send(EngineEvent::SessionDeleted(other.id), None);
    }

    #[gpui::test]
    fn pill_does_not_count_an_edit_hold_as_an_active_reply(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_queue_fixture(cx);
        let events = record_cues(&mut window_cx, &view);
        let mut session = pending_tray::tests::queued_session();
        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                chat.handle_event(EngineEvent::SessionChanged(session.clone()), cx);
                chat.handle_event(reply_status(session.id, RunStatus::Running), cx);
                chat.begin_queued_edit(session.pending[1].message_id, window, cx);
                session.runs[0].status = RunStatus::Complete;
                session.pending.remove(0);
                chat.handle_event(reply_status(session.id, RunStatus::Stopped), cx);
                chat.handle_event(EngineEvent::SessionChanged(session), cx);
            });
        });
        assert_eq!(*events.borrow(), [Some(ReplyCue::Running), None]);
    }

    #[gpui::test]
    fn pill_handles_coalesced_outcomes_but_not_saved_or_retitled_sessions(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_queue_fixture(cx);
        let events = record_cues(&mut window_cx, &view);
        let mut session = pending_tray::tests::queued_session();
        session.pending.clear();
        session.messages.truncate(2);
        session.runs[0].status = RunStatus::Complete;
        session.messages[1].status = MessageStatus::Complete;
        view.update(&mut window_cx, |chat, cx| {
            let mut empty = session.clone();
            empty.messages.clear();
            empty.runs.clear();
            chat.apply_snapshot(session.clone(), cx);
            chat.handle_event(EngineEvent::SessionChanged(session.clone()), cx);
            chat.apply_snapshot(empty, cx);
            chat.handle_event(EngineEvent::SessionChanged(session.clone()), cx);
            chat.handle_event(reply_status(session.id, RunStatus::Complete), cx);
            let mut blocked = pending_tray::tests::queued_session();
            blocked.runs = session.runs;
            blocked.paused = true;
            blocked.last_error = Some("Blocked".to_owned());
            chat.handle_event(EngineEvent::SessionChanged(blocked.clone()), cx);
            chat.handle_event(reply_status(blocked.id, RunStatus::Failed), cx);
            blocked.title = "Late title".to_owned();
            chat.handle_event(EngineEvent::SessionChanged(blocked), cx);
        });
        assert_eq!(
            *events.borrow(),
            [Some(ReplyCue::Finished), Some(ReplyCue::Failed)]
        );
    }

    struct PendingBackend;

    impl halfstep_core::Backend for PendingBackend {
        fn stream(&self, _: halfstep_core::ChatRequest) -> halfstep_core::BackendFuture<'_> {
            Box::pin(std::future::pending())
        }
    }

    fn pill_engine(
        backend: Arc<dyn halfstep_core::Backend>,
    ) -> (tokio::runtime::Runtime, ChatEngine) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let engine = runtime
            .block_on(ChatEngine::open_with_config(
                ":memory:",
                backend,
                runtime.handle(),
                EngineConfig {
                    context_budget_bytes: Some(256),
                    ..EngineConfig::default()
                },
            ))
            .expect("in-memory engine");

        (runtime, engine)
    }

    async fn submit(engine: &ChatEngine, id: SessionId, text: String) {
        let model = ModelSelection {
            model: "fixture".to_owned(),
            ..ModelSelection::default()
        };
        engine
            .submit(id, text, InputMode::Queue, model)
            .await
            .expect("accepted input");
    }

    #[gpui::test]
    fn pill_reports_a_coalesced_identical_resume_failure_once(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_queue_fixture(cx);
        let cues = record_cues(&mut window_cx, &view);
        let (runtime, engine) = pill_engine(Arc::new(PendingBackend));
        runtime.block_on(async {
            let id = engine.create_session("A".into()).await.expect("A").id;
            submit(&engine, id, "x".repeat(300)).await;
            let paused = engine.session(id).await.expect("blocked");
            assert!(paused.paused && paused.last_failure.is_some());
            let events = engine.subscribe().await.expect("events");
            let retry = engine.resume(id).await.expect("retry");
            assert_eq!(retry, paused);
            assert_eq!(events.len(), 2, "one snapshot and one transition");

            view.update(&mut window_cx, |chat, cx| {
                chat.apply_snapshot(paused, cx);
                while let Ok(event) = events.try_recv() {
                    chat.handle_event(event, cx);
                }
            });
            assert_eq!(*cues.borrow(), [Some(ReplyCue::Failed)]);

            engine
                .rename_session(id, "Late title".into())
                .await
                .expect("title");
            view.update(&mut window_cx, |chat, cx| {
                while let Ok(event) = events.try_recv() {
                    chat.handle_event(event, cx);
                }
            });
            assert_eq!(*cues.borrow(), [Some(ReplyCue::Failed)], "no replay");
            engine.close().await.expect("close");
        });
    }

    fn check_late_title(
        cx: &mut TestAppContext,
        backend: Arc<dyn halfstep_core::Backend>,
        expected: ReplyCue,
    ) {
        let (mut window_cx, view) = open_queue_fixture(cx);
        let cues = record_cues(&mut window_cx, &view);
        let (runtime, engine) = pill_engine(backend);
        runtime.block_on(async {
            let first = engine.create_session("A".into()).await.expect("A");
            let second = engine.create_session("B".into()).await.expect("B");
            engine
                .rename_session(second.id, "Manual title".into())
                .await
                .expect("only A gets a late title");

            let events = engine.subscribe().await.expect("events");
            let progress = engine.subscribe().await.expect("progress");
            submit(&engine, first.id, "x".repeat(300)).await;
            submit(&engine, second.id, "short".into()).await;

            if expected == ReplyCue::Finished {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while let Ok(event) = progress.recv().await {
                        if event == reply_status(second.id, RunStatus::Complete) {
                            return;
                        }
                    }
                    panic!("engine closed before B completed");
                })
                .await
                .expect("B completed");
            }

            engine
                .rename_session(first.id, "Late title".into())
                .await
                .expect("title");
            let mut snapshots = Vec::new();
            view.update(&mut window_cx, |chat, cx| {
                chat.update_summary(&first);
                chat.update_summary(&second);
                while let Ok(event) = events.try_recv() {
                    if let EngineEvent::SessionChanged(snapshot) = &event {
                        snapshots.push(snapshot.id);
                    }
                    chat.handle_event(event, cx);
                }
            });
            assert_eq!(snapshots, [second.id, first.id]);
            assert_eq!(*cues.borrow(), [Some(expected)], "A must not replace B");
            engine.close().await.expect("close");
        });
    }

    #[gpui::test]
    fn pill_keeps_the_newer_running_reply_after_a_late_title(cx: &mut TestAppContext) {
        check_late_title(cx, Arc::new(PendingBackend), ReplyCue::Running);
    }

    #[gpui::test]
    fn pill_keeps_the_newer_coalesced_completion_after_a_late_title(cx: &mut TestAppContext) {
        check_late_title(cx, Arc::new(HiBackend), ReplyCue::Finished);
    }

    #[gpui::test]
    fn deleting_the_replying_conversation_forgets_its_reply(cx: &mut TestAppContext) {
        let (window_cx, view) = open_queue_fixture(cx);
        let here = view.read_with(&window_cx, |chat, _| {
            chat.snapshot.as_ref().expect("fixture session").id
        });
        let deleted: SessionId =
            serde_json::from_value(serde_json::json!("00000000-0000-0000-0000-0000000000ff"))
                .expect("session id");

        view.update(&mut window_cx.clone(), |chat, cx| {
            let mut session = pending_tray::tests::queued_session();
            session.id = deleted;
            chat.handle_event(EngineEvent::SessionChanged(session), cx);
            chat.handle_event(reply_status(deleted, RunStatus::Running), cx);
            chat.handle_event(EngineEvent::SessionDeleted(deleted), cx);
        });

        assert_eq!(
            view.read_with(&window_cx, |chat, _| chat.reply_paused_by(here)),
            None,
            "no notice about a conversation that is gone"
        );
    }

    /// Answers every request with "Hi." at once.
    struct HiBackend;

    impl halfstep_core::Backend for HiBackend {
        fn title_model(&self, chat: &ModelSelection) -> Option<ModelSelection> {
            Some(chat.clone())
        }

        fn stream(&self, _: halfstep_core::ChatRequest) -> halfstep_core::BackendFuture<'_> {
            Box::pin(async {
                let (events, stream) = async_channel::unbounded();
                let _ = events.try_send(Ok(halfstep_core::StreamEvent::TextDelta("Hi.".into())));
                let _ = events.try_send(Ok(halfstep_core::StreamEvent::Completed {
                    finish_reason: None,
                }));

                Ok(Box::pin(stream) as halfstep_core::ChatStream)
            })
        }
    }

    /// The window holds an engine clone. Close its blocking worker before Tokio
    /// waits for it, including when a keyboard assertion panics.
    struct TestEngine {
        runtime: tokio::runtime::Runtime,
        engine: ChatEngine,
    }

    impl Drop for TestEngine {
        fn drop(&mut self) {
            let _ = self.runtime.block_on(self.engine.close());
        }
    }

    #[gpui::test]
    async fn sends_switches_retitles_and_deletes_through_a_real_engine(cx: &mut TestAppContext) {
        // The engine wakes the view from its own threads.
        cx.executor().allow_parking();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let directory = tempfile::tempdir().expect("database directory");
        let database = directory.path().join("chat.sqlite");
        let engine = ChatEngine::open(&database, Arc::new(HiBackend), runtime.handle())
            .await
            .expect("open engine");
        let fixture = TestEngine { runtime, engine };
        let engine = &fixture.engine;
        let first = engine
            .create_session("First".to_owned())
            .await
            .expect("first conversation");
        let first_id = first.id;
        let first = engine
            .rename_session(first_id, "Pinned title".into())
            .await
            .expect("manual title prevents automatic retitling");
        let events = engine.subscribe().await.expect("events");

        crate::test_support::init(cx);
        let (window, view) = crate::test_support::open_window(cx, None, |window, cx| {
            let mut chat = fixture_with(first, window, cx);
            chat.engine = Some(engine.clone());
            chat.events_task = Some(cx.spawn(async move |view, cx| {
                while let Ok(event) = events.recv().await {
                    let _ = view.update(cx, |this, cx| this.handle_event(event, cx));
                }
            }));
            chat
        });
        let mut window_cx = VisualTestContext::from_window(window, cx);

        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                chat.input
                    .update(cx, |input, cx| input.set_value("Hello", window, cx));
                chat.submit(ChordRole::Primary, window, cx);
            })
        });
        cx.condition(&view, |chat, _| {
            !chat.busy
                && chat.snapshot.as_ref().is_some_and(|session| {
                    session.messages.len() == 2
                        && session.messages[1].content == "Hi."
                        && session.messages[1].status == MessageStatus::Complete
                })
        })
        .await;

        let second = engine
            .create_session("Second".to_owned())
            .await
            .expect("second conversation")
            .id;
        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| chat.select_conversation(second, window, cx))
        });
        cx.condition(&view, |chat, _| {
            !chat.busy && chat.snapshot.as_ref().is_some_and(|open| open.id == second)
        })
        .await;

        let listed = engine.list_sessions().await.expect("conversations");
        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                chat.sessions = listed;
                chat.show_history(window, cx);
            })
        });
        window_cx.simulate_input("Pinned");
        history::tests::press(&mut window_cx, "shift-f10 down down enter");
        cx.condition(&view, |chat, _| {
            chat.sessions
                .iter()
                .any(|session| session.id == first_id && session.title == "Hi")
        })
        .await;

        history::tests::press(&mut window_cx, "escape");
        window_cx.simulate_input("Second");
        history::tests::press(&mut window_cx, "shift-f10 down down down enter tab enter");
        cx.condition(&view, |chat, _| {
            !chat.busy
                && chat
                    .snapshot
                    .as_ref()
                    .is_some_and(|open| open.id == first_id)
                && chat.sessions.iter().all(|session| session.id != second)
        })
        .await;
        assert!(
            window_cx.update(|window, cx| {
                let chat = view.read(cx);
                matches!(chat.screen, Screen::History)
                    && chat.history.query.focus_handle(cx).is_focused(window)
            }),
            "the keyboard that deleted the conversation is back in the search field"
        );

        history::tests::press(&mut window_cx, "escape down shift-f10 down down down enter");
        let elsewhere = window_cx.update(|window, cx| {
            let elsewhere = cx.focus_handle();
            view.update(cx, |chat, cx| {
                assert!(
                    matches!(&chat.screen, Screen::ConfirmDelete(target) if target.id == first_id)
                );
                chat.delete_conversation(first_id, window, cx);
                window.focus(&elsewhere, cx);
            });

            elsewhere
        });
        cx.condition(&view, |chat, _| {
            !chat.busy && matches!(chat.screen, Screen::History)
        })
        .await;
        assert!(
            window_cx.update(|window, _| elsewhere.is_focused(window)),
            "finishing a deletion must not steal focus from another screen"
        );
    }

    #[gpui::test]
    fn a_send_names_the_other_conversation_whose_reply_it_pauses(cx: &mut TestAppContext) {
        let (window_cx, view) = open_queue_fixture(cx);
        let mut elsewhere = pending_tray::tests::queued_session();
        elsewhere.id =
            serde_json::from_value(serde_json::json!("00000000-0000-0000-0000-0000000000ff"))
                .expect("session id");
        elsewhere.title = "Trip plans".to_owned();
        pending_tray::tests::start_run(&mut elsewhere, 2);
        let here = view.read_with(&window_cx, |chat, _| {
            chat.snapshot.as_ref().expect("fixture session").id
        });

        view.update(&mut window_cx.clone(), |chat, cx| {
            chat.handle_event(EngineEvent::SessionChanged(elsewhere.clone()), cx);
            chat.handle_event(reply_status(elsewhere.id, RunStatus::Running), cx);
        });

        view.read_with(&window_cx, |chat, _| {
            assert_eq!(chat.reply_paused_by(here), Some("Trip plans".to_owned()));
            assert_eq!(
                chat.reply_paused_by(elsewhere.id),
                None,
                "sending there steers"
            );
        });

        elsewhere.runs.last_mut().expect("run").status = RunStatus::Stopped;
        elsewhere.paused = true;
        view.update(&mut window_cx.clone(), |chat, cx| {
            chat.handle_event(EngineEvent::SessionChanged(elsewhere.clone()), cx);
            chat.handle_event(reply_status(elsewhere.id, RunStatus::Stopped), cx);
        });

        assert_eq!(
            view.read_with(&window_cx, |chat, _| chat.reply_paused_by(here)),
            None
        );
    }

    /// Draws the composer at the default metrics, with or without one draft card.
    fn composer_layout(
        cx: &mut TestAppContext,
        with_card: bool,
    ) -> (VisualTestContext, Entity<ChatView>, Bounds<Pixels>) {
        crate::test_support::init(cx);
        let (window, view) =
            crate::test_support::open_window(cx, Some(size(px(520.), px(900.))), fixture);
        let mut window_cx = VisualTestContext::from_window(window, cx);

        if with_card {
            window_cx.update(|_, cx| {
                view.update(cx, |chat, cx| {
                    chat.pending_images.push(PendingImage::sample(2048, 1324));
                    cx.notify();
                })
            });
        }
        for _ in 0..3 {
            window_cx.update(|window, cx| window.draw(cx).clear(cx));
        }

        let composer = window_cx
            .debug_bounds("composer-border")
            .expect("composer rendered");

        (window_cx, view, composer)
    }

    #[gpui::test]
    fn multiline_paste_keeps_draft_lines_and_separates_search_words(cx: &mut TestAppContext) {
        let (mut window_cx, view, _) = composer_layout(cx, false);
        cx.write_to_clipboard(ClipboardItem::new_string("release\nnotes".into()));

        window_cx.update(|window, cx| view.update(cx, |chat, cx| chat.focus_input(window, cx)));
        window_cx.simulate_keystrokes("cmd-v");

        window_cx.update(|window, cx| view.update(cx, |chat, cx| chat.show_history(window, cx)));
        draw(&mut window_cx);
        window_cx.simulate_keystrokes("cmd-v");

        view.read_with(&window_cx, |chat, cx| {
            assert_eq!(chat.input.read(cx).value().as_ref(), "release\nnotes");
            assert_eq!(
                chat.history.query.read(cx).value().as_ref(),
                "release notes"
            );
        });
    }

    #[gpui::test]
    fn pasting_images_adds_drafts_and_text_falls_through(cx: &mut TestAppContext) {
        let (mut window_cx, view, _) = composer_layout(cx, false);
        let png = gpui_kit::Image::from_bytes(
            gpui_kit::ImageFormat::Png,
            include_bytes!("../tests/fixtures/image_context.png").to_vec(),
        );
        let tiff = gpui_kit::Image::from_bytes(gpui_kit::ImageFormat::Tiff, b"II*\0".to_vec());

        let paste = |item: ClipboardItem, window_cx: &mut VisualTestContext| {
            window_cx.update(|window, cx| {
                view.update(cx, |chat, cx| chat.paste_attachments(&item, window, cx))
            })
        };
        let consumed_png = paste(ClipboardItem::new_image(&png), &mut window_cx);
        let consumed_tiff = paste(ClipboardItem::new_image(&tiff), &mut window_cx);
        let consumed_text = paste(ClipboardItem::new_string("hello".into()), &mut window_cx);
        let decoded_inline = view.read_with(&window_cx, |chat, _| chat.pending_images.len());
        window_cx.run_until_parked();
        let drafts = view.read_with(&window_cx, |chat, _| chat.pending_images.len());

        assert_eq!(
            decoded_inline, 0,
            "pasted images decode off the main thread"
        );
        assert!(
            consumed_png && consumed_tiff,
            "image pastes never insert text"
        );
        assert!(!consumed_text, "plain text goes to the editor");
        assert_eq!(drafts, 1, "only the PNG becomes a draft");
    }

    #[gpui::test]
    fn pasting_long_text_adds_a_card_that_opens_its_preview(cx: &mut TestAppContext) {
        use gpui_kit::{Modifiers, component::WindowExt as _};

        let (mut window_cx, view, _) = composer_layout(cx, false);
        let long = "let x = 1;\n".repeat(400);

        let consumed = window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| {
                chat.paste_attachments(&ClipboardItem::new_string(long.clone()), window, cx)
            })
        });
        draw(&mut window_cx);
        let (cards, typed, has_draft) = view.read_with(&window_cx, |chat, cx| {
            (
                chat.pending_texts.len(),
                chat.input.read(cx).value().to_string(),
                chat.has_draft(cx),
            )
        });

        assert!(consumed, "long text never reaches the editor");
        assert_eq!((cards, typed.as_str(), has_draft), (1, "", true));

        let card = window_cx
            .debug_bounds("draft-card-0")
            .expect("text card rendered");
        window_cx.simulate_click(card.center(), Modifiers::default());
        window_cx.run_until_parked();

        assert!(window_cx.update(|window, cx| window.has_active_dialog(cx)));
    }

    #[gpui::test]
    fn text_and_image_cards_share_one_strip(cx: &mut TestAppContext) {
        let (mut window_cx, view, _) = composer_layout(cx, true);

        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                chat.pending_texts
                    .push(PendingText::sample("fn main() {}\n"));
                cx.notify();
            })
        });
        draw(&mut window_cx);
        let image = window_cx.debug_bounds("draft-card-0").expect("image card");
        let text = window_cx.debug_bounds("draft-card-1").expect("text card");

        assert_eq!(text.top(), image.top(), "one row");
        assert_eq!(text.size.height, image.size.height, "same card height");
        assert!(text.left() > image.right(), "text follows the image");
    }

    #[gpui::test]
    fn a_late_edit_with_attached_text_restores_its_card(cx: &mut TestAppContext) {
        let (mut window_cx, view) = open_queue_fixture(cx);
        let edit = compose_message([("notes.md", "# Notes")], "What changed?");

        window_cx.update(|window, cx| {
            view.update(cx, |chat, cx| chat.keep_unsent_edit(&edit, window, cx))
        });
        let (typed, cards) = view.read_with(&window_cx, |chat, cx| {
            (
                chat.input.read(cx).value().to_string(),
                chat.pending_texts
                    .iter()
                    .map(|draft| (draft.name.clone(), draft.text.clone()))
                    .collect::<Vec<_>>(),
            )
        });

        assert_eq!(typed, "What changed?");
        assert_eq!(cards, vec![("notes.md".to_owned(), "# Notes".to_owned())]);
    }

    #[gpui::test]
    fn removing_a_draft_never_opens_its_preview(cx: &mut TestAppContext) {
        use gpui_kit::{Modifiers, component::WindowExt as _, point};

        let (mut window_cx, view, _) = composer_layout(cx, true);
        let card = window_cx
            .debug_bounds("draft-card-0")
            .expect("draft card rendered");
        // Near the lower edge of the 20 pt remove disc, over the card, where Kit's
        // disc alone would pass the click through to the card's preview.
        let overlap = point(card.right() - px(12.), card.top() + px(19.));

        window_cx.simulate_mouse_move(overlap, None, Modifiers::default());
        window_cx.update(|window, cx| window.draw(cx).clear(cx));
        window_cx.simulate_click(overlap, Modifiers::default());
        window_cx.run_until_parked();
        let drafts = view.read_with(&window_cx, |chat, _| chat.pending_images.len());
        let previewing = window_cx.update(|window, cx| window.has_active_dialog(cx));

        assert_eq!(drafts, 0, "the click removed the draft");
        assert!(!previewing, "and did not also open its preview");
    }

    #[gpui::test]
    fn hovering_a_draft_repaints_its_highlight_and_remove_control(cx: &mut TestAppContext) {
        use std::{cell::Cell, rc::Rc};

        use gpui_kit::{Modifiers, point};

        let (mut window_cx, view, _) = composer_layout(cx, true);
        let card = window_cx
            .debug_bounds("draft-card-0")
            .expect("draft card rendered");
        let repaints = Rc::new(Cell::new(0));
        let seen = repaints.clone();
        window_cx.update(|_, cx| {
            cx.observe(&view, move |_, _| seen.set(seen.get() + 1))
                .detach();
        });
        let mut repaints_moving_to = |at| {
            window_cx.simulate_mouse_move(at, None, Modifiers::default());
            window_cx.update(|window, cx| window.draw(cx).clear(cx));

            repaints.replace(0)
        };
        // The remove control shows for the whole card, including the 6 pt band
        // above it that the control rides in; the highlight is the chip's alone.
        let band = point(card.left() + px(10.), card.top() + px(2.));
        let chip = point(card.left() + px(10.), card.center().y);
        let away = point(card.right() + px(40.), card.center().y);

        repaints_moving_to(away);

        assert!(repaints_moving_to(band) > 0, "entering shows the control");
        assert!(
            repaints_moving_to(chip) > 0,
            "reaching the chip highlights it"
        );
        assert!(repaints_moving_to(band) > 0, "leaving the chip clears it");
        assert!(repaints_moving_to(away) > 0, "leaving hides the control");
    }

    #[gpui::test]
    fn a_draft_chip_hugs_a_short_title(cx: &mut TestAppContext) {
        let (mut window_cx, _, _) = composer_layout(cx, true);
        let rem = window_cx.update(|window, _| window.rem_size());

        let card = window_cx
            .debug_bounds("draft-card-0")
            .expect("draft card rendered");
        // Kit's chip is 14.5 rem wide; the 6 pt remove overhang is outside it.
        let chip = card.size.width - px(6.);

        assert!(chip < rem * 14.5 - px(16.), "chip is {chip:?} wide");
        assert!(chip > rem * 5., "chip still fits its title: {chip:?}");
    }

    #[gpui::test]
    fn composer_text_card_and_first_glyph_share_one_leading_edge(cx: &mut TestAppContext) {
        let (mut window_cx, _, composer) = composer_layout(cx, true);
        let metrics = UiMetrics::default();
        let inset = ComposerInset::new(metrics, true);
        let border = px(1.);
        let leading = composer.left() + border + inset.horizontal;

        let attachments = window_cx
            .debug_bounds("composer-attachments")
            .expect("attachment row rendered");
        let editor = window_cx
            .debug_bounds("composer-input")
            .expect("editor rendered");
        let tools = window_cx
            .debug_bounds("composer-tools")
            .expect("toolbar rendered");
        // Kit's editor insets its text by `input_px`.
        let text_left = editor.left() + inset.editor_horizontal;
        let glyph_left = tools.left()
            + (crate::ui_kit::icon_button_size(metrics) - crate::ui_kit::icon_glyph_size(metrics))
                / 2.;

        assert!(
            (attachments.left() - leading).abs() < px(0.5),
            "card {attachments:?}"
        );
        assert!(
            (text_left - leading).abs() < px(0.5),
            "text at {text_left:?}"
        );
        assert!(
            (glyph_left - leading).abs() < px(0.5),
            "glyph at {glyph_left:?}"
        );
    }

    #[gpui::test]
    fn the_first_line_or_draft_card_starts_at_the_composer_top_inset(cx: &mut TestAppContext) {
        let metrics = UiMetrics::default();
        let border = px(1.);

        let (mut window_cx, _, composer) = composer_layout(cx, false);
        let inset = ComposerInset::new(metrics, false);
        let editor = window_cx
            .debug_bounds("composer-input")
            .expect("editor rendered");
        let text_top = editor.top() + metrics.control_size().input_py();
        let top = text_top - composer.top() - border;

        assert!(
            (top - inset.vertical).abs() < px(0.5),
            "text {top:?} below the edge"
        );

        let (mut window_cx, _, composer) = composer_layout(cx, true);
        let inset = ComposerInset::new(metrics, true);

        let attachments = window_cx
            .debug_bounds("composer-attachments")
            .expect("attachment row rendered");
        let editor = window_cx
            .debug_bounds("composer-input")
            .expect("editor rendered");
        // The strip starts at the remove control's overhang, then the card.
        let card_top = attachments.top() + px(6.) - composer.top() - border;
        let gap = editor.top() + metrics.control_size().input_py() - attachments.bottom();

        assert!(
            (card_top - inset.vertical).abs() < px(0.5),
            "card at {card_top:?}"
        );
        // Only the editor's own inset separates them.
        assert!(
            gap <= metrics.control_size().input_py() + px(0.5),
            "card to text {gap:?}"
        );
    }

    #[gpui::test]
    fn hovering_a_link_shows_and_clears_the_url_preview_pill(cx: &mut TestAppContext) {
        crate::test_support::init(cx);
        let (window, view) =
            crate::test_support::open_window(cx, Some(size(px(520.), px(600.))), |window, cx| {
                fixture(window, cx)
            });
        let mut window_cx = VisualTestContext::from_window(window, cx);

        draw(&mut window_cx);
        assert!(window_cx.debug_bounds("hovered-link").is_none());

        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| {
                chat.hover_link(Some("https://example.com/docs".into()), cx)
            });
        });
        draw(&mut window_cx);
        assert!(window_cx.debug_bounds("hovered-link").is_some());

        window_cx.update(|_, cx| {
            view.update(cx, |chat, cx| chat.hover_link(None, cx));
        });
        draw(&mut window_cx);
        assert!(window_cx.debug_bounds("hovered-link").is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::conversation_web_link;

    #[test]
    fn only_code_means_one_fence_and_nothing_around_it() {
        assert!(super::is_only_fenced_code("```json\n{}\n```"));
        assert!(super::is_only_fenced_code("\n~~~\na\n~~~\n"));
        assert!(!super::is_only_fenced_code("look:\n```json\n{}\n```"));
        assert!(!super::is_only_fenced_code("```a\n1\n```\n```b\n2\n```"));
    }

    #[test]
    fn fenced_code_is_found_at_any_indent_but_not_inline() {
        assert!(super::has_fenced_code("look:\n```json\n{}\n```"));
        assert!(super::has_fenced_code("  ~~~\ncode\n~~~"));
        assert!(!super::has_fenced_code("use `inline` code"));
        assert!(!super::has_fenced_code("plain text"));
    }

    #[test]
    fn web_links_accept_explicit_http_schemes_and_normalize_case() {
        let link = conversation_web_link("HTTPS://Example.COM/docs?q=one%20two#section")
            .expect("explicit HTTPS URL is allowed");

        assert_eq!(
            link.as_str(),
            "https://example.com/docs?q=one%20two#section"
        );
        assert!(conversation_web_link("http://localhost:3000/docs").is_some());
        assert!(conversation_web_link("https://[::1]/").is_some());
    }

    #[test]
    fn other_schemes_and_malformed_links_are_refused_not_repaired() {
        for link in [
            "file:///Users/example/secret.txt",
            "FiLe:///tmp/example",
            "vscode://file/tmp/example",
            "shortcuts://run-shortcut?name=Example",
            "mailto:person@example.com",
            "javascript:alert(1)",
            "data:text/html,example",
            "",
            "example.com",
            "//example.com/path",
            "/relative/path",
            "#section",
            "https:example.com",
            "https://",
            "https:///example.com",
            "https://example.com:invalid",
            "https://[broken]/",
            " https://example.com",
            "https://example.com ",
            "https://exa mple.com",
            "https://example.com/line\nbreak",
            "https://example.com/\u{0000}",
            "https://example.com/\u{2003}",
            "https://example.com\\path",
            "http%3A//example.com",
            "https://bank.example@evil.example/login",
            "https://user:pass@example.com/",
            "https://:pass@example.com/",
        ] {
            assert!(
                conversation_web_link(link).is_none(),
                "must reject {link:?}"
            );
        }
    }
}
