use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use gpui_kit::component::{
    ActiveTheme, Icon, Sizable, WindowExt,
    attachment::{
        Attachment, AttachmentContent, AttachmentDescription, AttachmentGroup, AttachmentMedia,
        AttachmentTitle,
    },
    button::Button,
    h_flex,
    notification::Notification,
};
use gpui_kit::{
    AnyElement, App, ClipboardEntry, ClipboardItem, Context, Div, Image, ImageFormat, MouseButton,
    PathPromptOptions, Pixels, RenderImage, SharedString, Size, Stateful, Window, assets, div,
    prelude::*, px, rems, size,
};
use halfstep_core::{
    AttachedText, ImageAttachment, ImageId, ImageInput, MAX_IMAGES_PER_MESSAGE,
    MAX_TEXT_ATTACHMENT_BYTES, MessageId, PDF_MIME_TYPE, SessionId,
};
use halfstep_macos::CapturedImage;

use super::{
    ChatView,
    image_intake::{self, ImageIntake, Intake, Rejection, TextIntake, Thumbnail},
};
use crate::{appearance::UiMetrics, settings::Density, text_preview, tooltips::tooltip};

/// Text longer than this attaches as a card instead of filling the composer,
/// which slows down as it holds more. ChatGPT and Claude switch at a few
/// thousand characters; lines count too, since each one grows the editor.
const LONG_TEXT_CHARACTERS: usize = 4_000;
const LONG_TEXT_LINES: usize = 100;

/// The name pasted text is shown and sent under.
const PASTED_TEXT_NAME: &str = "Pasted text";

/// How much of a paste's first line titles its card.
const TITLE_CHARACTERS: usize = 40;

/// How far GPUI Kit's remove control rides above a removable card; the strip
/// pulls up by this much so the card itself starts at the composer's inset.
const REMOVE_OVERHANG: Pixels = px(6.);

/// The remove control's hit square at a card's upper trailing corner: the
/// 20 pt disc plus a margin, so a click on the disc's edge never reaches the card.
const REMOVE_TARGET: Pixels = px(28.);

/// Keys the rejection toast, so a second drop replaces it instead of stacking.
struct AttachmentRejected;

/// Gives each draft a stable identity, so removing one never hands its click
/// or hover state to the card that slides into its place.
fn next_draft_key() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);

    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Whether text is long enough to attach as a card rather than inline.
pub(super) fn is_long_text(text: &str) -> bool {
    text.lines().nth(LONG_TEXT_LINES).is_some() || text.chars().nth(LONG_TEXT_CHARACTERS).is_some()
}

/// A size as people read it: bytes, then KB, then MB with one decimal.
fn readable_size(bytes: usize) -> String {
    const KB: usize = 1024;

    match bytes {
        bytes if bytes < KB => format!("{bytes} bytes"),
        bytes if bytes <= (KB - 1) * KB => format!("{} KB", bytes.div_ceil(KB)),
        bytes => format!("{:.1} MB", bytes as f64 / (KB * KB) as f64),
    }
}

/// Code and structured files keep their shape in a message: a fenced block
/// tagged with the language. Prose, and pasted text that is neither JSON nor
/// markup, goes in as it is.
fn as_message_text(name: &str, text: &str) -> String {
    let Some(language) = code_language(name, text) else {
        return text.to_owned();
    };

    // A fence one backtick longer than any inside the text cannot close early.
    let longest = text
        .lines()
        .map(|line| line.trim_start().chars().take_while(|c| *c == '`').count())
        .max()
        .unwrap_or(0);
    let fence = "`".repeat(longest.max(2) + 1);
    let body = text.strip_suffix('\n').unwrap_or(text);

    format!("{fence}{language}\n{body}\n{fence}")
}

/// What attached text is, for the context screen's counts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TextKind {
    Pasted,
    Code,
    Prose,
}

pub(super) fn text_kind(name: &str, text: &str) -> TextKind {
    if name == PASTED_TEXT_NAME {
        TextKind::Pasted
    } else if code_language(name, text).is_some() {
        TextKind::Code
    } else {
        TextKind::Prose
    }
}

/// The fence tag for a file: its extension, which Markdown readers (Kit's
/// highlighter and the models alike) already know as a language name, `rs` and
/// `yml` included. Pasted or extensionless text is guessed from its content.
/// `None` is prose.
fn code_language(name: &str, text: &str) -> Option<String> {
    const PROSE: &[&str] = &["txt", "text"];

    let extension = std::path::Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase);

    match extension {
        Some(extension) if PROSE.contains(&extension.as_str()) => None,
        Some(extension) => Some(extension),
        None => guess_language(text),
    }
}

/// Recognizes a script by its `#!` line, and JSON and markup by their first
/// and last characters.
fn guess_language(text: &str) -> Option<String> {
    let trimmed = text.trim();

    if let Some(shebang) = trimmed.lines().next()?.strip_prefix("#!") {
        // `#!/usr/bin/env python3.12` names python; `#!/bin/zsh -e` names zsh.
        let mut words = shebang.split_whitespace();
        let program = words.next()?.rsplit('/').next()?;
        let program = if program == "env" {
            words.next()?
        } else {
            program
        };
        let language = program.trim_end_matches(|c: char| c.is_ascii_digit() || c == '.');

        return Some(language.to_owned()).filter(|language| !language.is_empty());
    }

    let first = trimmed.chars().next()?;
    let last = trimmed.chars().last()?;

    match (first, last) {
        ('{', '}') | ('[', ']') => Some("json".to_owned()),
        ('<', '>') => Some("xml".to_owned()),
        _ => None,
    }
}

/// Text to insert between `before` and `after` so it starts and ends a line.
fn on_own_lines(before: &str, text: &str, after: &str) -> String {
    let lead = if before.is_empty() || before.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    let trail = if after.is_empty() || after.starts_with('\n') {
        ""
    } else {
        "\n"
    };

    format!("{lead}{text}{trail}")
}

/// A PDF card's second line: its pages and size.
fn pdf_description(pages: Option<u32>, bytes: usize) -> String {
    match pages {
        Some(1) => format!("1 page · {}", readable_size(bytes)),
        Some(pages) => format!("{pages} pages · {}", readable_size(bytes)),
        None => readable_size(bytes),
    }
}

/// A card's second line: how long the text is.
fn text_description(text: &str) -> String {
    let lines = text.lines().count();
    let noun = if lines == 1 { "line" } else { "lines" };

    format!("{lines} {noun} · {}", readable_size(text.len()))
}

pub(super) struct PendingImage {
    pub input: ImageInput,
    key: u64,
    label: String,
    /// The card's picture: the image made small, or a PDF's first page. A PDF that
    /// could not be drawn has none and shows a file icon. Released by
    /// [`release_drafts`].
    thumbnail: Option<Arc<RenderImage>>,
    width: usize,
    height: usize,
}

impl PendingImage {
    /// A screenshot, with its card picture made off the main thread.
    pub fn from_capture(capture: CapturedImage, thumbnail: Option<Thumbnail>) -> Self {
        Self {
            thumbnail: thumbnail.and_then(card_picture),
            input: ImageInput {
                mime_type: "image/jpeg".into(),
                data: capture.jpeg,
                name: Some("Screenshot".to_owned()),
                pages: None,
            },
            label: "Screenshot".into(),
            key: next_draft_key(),
            width: capture.metadata.width,
            height: capture.metadata.height,
        }
    }

    fn from_intake(intake: ImageIntake) -> Self {
        Self {
            thumbnail: intake.thumbnail.and_then(card_picture),
            input: intake.input,
            label: intake.label,
            key: next_draft_key(),
            width: intake.width as usize,
            height: intake.height as usize,
        }
    }

    /// A draft card without real image bytes, for layout tests.
    #[cfg(test)]
    pub fn sample(width: usize, height: usize) -> Self {
        Self {
            input: ImageInput {
                mime_type: "image/jpeg".into(),
                data: Vec::new(),
                name: None,
                pages: None,
            },
            label: "Screenshot".into(),
            key: next_draft_key(),
            thumbnail: crate::image_preview::bgra_image(vec![u8::MAX; 4], 1, 1),
            width,
            height,
        }
    }
}

fn card_picture(thumbnail: Thumbnail) -> Option<Arc<RenderImage>> {
    crate::image_preview::bgra_image(thumbnail.bgra, thumbnail.width, thumbnail.height)
}

/// Removes the pictures of draft cards that are gone, removed or sent, from the
/// sprite atlas.
pub(super) fn release_drafts(images: Vec<PendingImage>, cx: &mut App) {
    let pictures = images
        .into_iter()
        .filter_map(|image| image.thumbnail)
        .collect();

    crate::image_preview::release(pictures, cx);
}

/// Long text waiting to be sent with the message, as a card.
pub(super) struct PendingText {
    key: u64,
    /// What the message calls it: the file's name, or "Pasted text".
    pub name: String,
    /// What the card calls it: the file's name, or the paste's first line.
    title: String,
    /// Precomputed byte/line summary so rendering never rescans large attachments.
    description: SharedString,
    pub text: String,
}

impl PendingText {
    fn new(name: String, title: String, text: String) -> Self {
        let description = SharedString::from(text_description(&text));

        Self {
            key: next_draft_key(),
            name,
            title,
            description,
            text,
        }
    }

    fn pasted(text: String) -> Self {
        let title = text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map_or_else(
                || PASTED_TEXT_NAME.to_owned(),
                |line| match line.char_indices().nth(TITLE_CHARACTERS) {
                    Some((end, _)) => format!("{}…", &line[..end]),
                    None => line.to_owned(),
                },
            );

        Self::new(PASTED_TEXT_NAME.to_owned(), title, text)
    }

    fn from_intake(intake: TextIntake) -> Self {
        Self::new(intake.name.clone(), intake.name, intake.text)
    }

    /// Restores a queued message's attachment as a draft.
    pub fn restored(attachment: &AttachedText<'_>) -> Self {
        let name = attachment.name.clone().into_owned();
        if name == PASTED_TEXT_NAME {
            return Self::pasted(attachment.text.to_owned());
        }

        Self::new(name.clone(), name, attachment.text.to_owned())
    }

    /// A draft card for layout tests.
    #[cfg(test)]
    pub fn sample(text: &str) -> Self {
        Self::pasted(text.to_owned())
    }
}

impl ChatView {
    /// Whether a new draft image would be accepted now; capture uses this gate.
    pub(super) fn can_attach(&self) -> bool {
        !self.busy
            && !self.capture_in_flight()
            && self.pending_images.len() < MAX_IMAGES_PER_MESSAGE
    }

    /// Handles a paste into the composer. Images and copied files are always
    /// consumed, so a file never lands as its path text, and so is long text,
    /// which becomes a card; other text returns `false` and the editor inserts it.
    pub(super) fn paste_attachments(
        &mut self,
        item: &ClipboardItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let mut images = Vec::new();
        let mut paths = Vec::new();
        for entry in item.entries() {
            match entry {
                ClipboardEntry::Image(image) => images.push(image.clone()),
                ClipboardEntry::ExternalPaths(external) => {
                    paths.extend(external.paths().iter().cloned())
                }
                ClipboardEntry::String(_) => {}
            }
        }
        if images.is_empty() && paths.is_empty() {
            return self.paste_long_text(item, window, cx);
        }

        self.read_attachments(images, paths, window, cx);

        true
    }

    fn paste_long_text(
        &mut self,
        item: &ClipboardItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(text) = item.text().filter(|text| is_long_text(text)) else {
            return false;
        };

        // Sending clears the drafts, so a card added now would be lost; the
        // editor keeps the paste instead.
        if self.busy {
            return false;
        }
        if text.len() > MAX_TEXT_ATTACHMENT_BYTES {
            let rejection = Rejection::TextTooLarge("The pasted text".to_owned());
            self.notify_rejections(&[rejection], window, cx);
        } else {
            self.pending_texts.push(PendingText::pasted(text));
        }
        cx.notify();

        true
    }

    /// Reads dropped, pasted or picked files off the main thread, then adds them.
    pub(super) fn attach_paths(
        &mut self,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.read_attachments(Vec::new(), paths, window, cx);
    }

    /// Decodes pasted images and reads files off the main thread, then adds
    /// them in that order.
    fn read_attachments(
        &mut self,
        images: Vec<Image>,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if (images.is_empty() && paths.is_empty()) || self.busy {
            return;
        }

        let reading = cx.background_spawn(async move {
            images
                .iter()
                .map(image_intake::from_clipboard)
                .chain(paths.iter().map(|path| image_intake::read_file(path)))
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |view, cx| {
            let results = reading.await;
            let _ = view.update_in(cx, |this, window, cx| {
                this.accept_intakes(results, window, cx)
            });
        })
        .detach();
    }

    /// Opens the system file picker for images and text files.
    pub(super) fn choose_images(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || self.capture.running {
            return;
        }

        // The nonactivating panel leaves another app active, and the open panel
        // would come up behind it.
        cx.activate(true);
        window.activate_window();
        lower_for_system_panel(window, true);
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach".into()),
        });
        cx.spawn_in(window, async move |view, cx| {
            let picked = picked.await;
            let _ = view.update_in(cx, |this, window, cx| {
                lower_for_system_panel(window, false);
                if let Ok(Ok(Some(paths))) = picked {
                    this.attach_paths(paths, window, cx);
                }
            });
        })
        .detach();
    }

    fn accept_intakes(
        &mut self,
        results: Vec<Result<Intake, Rejection>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Sending clears the drafts, so files read while it started are dropped silently.
        if self.busy {
            return;
        }

        let mut rejections = Vec::new();
        let mut overflow = 0;
        let mut inline = Vec::new();
        for result in results {
            match result {
                Ok(Intake::Image(_)) if self.pending_images.len() >= MAX_IMAGES_PER_MESSAGE => {
                    overflow += 1
                }
                Ok(Intake::Image(intake)) => {
                    self.pending_images.push(PendingImage::from_intake(intake))
                }
                Ok(Intake::Text(intake)) if is_long_text(&intake.text) => {
                    self.pending_texts.push(PendingText::from_intake(intake))
                }
                Ok(Intake::Text(intake)) => {
                    inline.push(as_message_text(&intake.name, &intake.text))
                }
                Err(rejection) => rejections.push(rejection),
            }
        }
        if overflow > 0 {
            rejections.push(Rejection::Overflow(overflow));
        }

        // Short text files read like a paste.
        if !inline.is_empty() {
            self.insert_in_composer(&inline.join("\n\n"), window, cx);
        }
        self.notify_rejections(&rejections, window, cx);
        cx.notify();
    }

    fn notify_rejections(
        &mut self,
        rejections: &[Rejection],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(message) = image_intake::summary(rejections) {
            window.push_notification(
                Notification::error(message)
                    .title("Not attached")
                    .id::<AttachmentRejected>(),
                cx,
            );
        }
    }

    /// Puts text in the composer at the cursor, on lines of its own.
    fn insert_in_composer(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            let value = input.value();
            let selection = input.selected_range();
            let before = value.get(..selection.start).unwrap_or_default();
            let after = value.get(selection.end..).unwrap_or_default();
            let text = on_own_lines(before, text, after);

            input.replace(text, window, cx)
        });
    }

    fn remove_draft(&mut self, key: u64, cx: &mut Context<Self>) {
        let (removed, kept) = std::mem::take(&mut self.pending_images)
            .into_iter()
            .partition(|image| image.key == key);
        self.pending_images = kept;
        release_drafts(removed, cx);
        self.pending_texts.retain(|text| text.key != key);
        cx.notify();
    }

    /// Previews a draft image at full size, decoded for the preview alone.
    fn preview_draft_image(&mut self, key: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(image) = self.pending_images.iter().find(|image| image.key == key) else {
            return;
        };
        let format = match image.input.mime_type.as_str() {
            "image/png" => ImageFormat::Png,
            _ => ImageFormat::Jpeg,
        };

        crate::image_preview::show(
            SharedString::from(image.label.clone()),
            Arc::new(Image::from_bytes(format, image.input.data.clone())),
            size(px(image.width as f32), px(image.height as f32)),
            window,
            cx,
        );
    }

    /// Replaces a text card with its text in the composer.
    fn inline_draft(&mut self, key: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(position) = self.pending_texts.iter().position(|text| text.key == key) else {
            return;
        };

        let draft = self.pending_texts.remove(position);
        self.insert_in_composer(&as_message_text(&draft.name, &draft.text), window, cx);
        cx.notify();
    }

    fn preview_draft_text(&self, key: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = self.pending_texts.iter().find(|text| text.key == key) else {
            return;
        };

        let owner = cx.weak_entity();
        let insert: text_preview::Insert = std::rc::Rc::new(move |window, cx| {
            let _ = owner.update(cx, |this, cx| this.inline_draft(key, window, cx));
        });
        text_preview::show(
            draft.title.clone().into(),
            text_description(&draft.text).into(),
            draft.text.clone().into(),
            (!self.busy).then_some(insert),
            window,
            cx,
        );
    }

    /// Opens a sent message's attached text, read back from the conversation.
    fn preview_sent_text(
        &self,
        message: MessageId,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(content) = self.snapshot.as_ref().and_then(|session| {
            session
                .messages
                .iter()
                .find(|candidate| candidate.id == message)
                .map(|message| message.content.as_str())
        }) else {
            return;
        };
        let parts = halfstep_core::split_message(content);
        let Some(attachment) = parts.attachments.get(index) else {
            return;
        };

        let name: SharedString = attachment.name.clone().into_owned().into();
        text_preview::show(
            name,
            text_description(attachment.text).into(),
            attachment.text.to_owned().into(),
            None,
            window,
            cx,
        );
    }

    pub(super) fn render_pending_attachments(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.pending_images.is_empty() && self.pending_texts.is_empty() {
            return None;
        }
        let metrics = UiMetrics::read(cx);
        let removable = !self.busy;
        // Kit gives a chip a fixed width; let it hug a short title instead,
        // up to that width, so it leaves no empty band on the right.
        let chip_width = rems(match metrics.density {
            Density::Comfortable => 14.5,
            Density::Compact => 12.5,
        });
        let chip = |id: (&'static str, usize)| {
            Attachment::new()
                .id(id)
                .with_size(metrics.control_size())
                .w_auto()
                .max_w(chip_width)
        };

        let images = self.pending_images.iter().map(|image| {
            let key = image.key;
            if image.input.mime_type == PDF_MIME_TYPE {
                let media = match image.thumbnail.clone() {
                    Some(page) => AttachmentMedia::new().src(page),
                    None => AttachmentMedia::new().child(Icon::new(assets::IconName::FileText)),
                };
                let card = chip(("pending-pdf", key as usize))
                    .media(media)
                    .content(
                        AttachmentContent::new()
                            .title(AttachmentTitle::new(image.label.clone()))
                            .description(AttachmentDescription::new(pdf_description(
                                image.input.pages,
                                image.input.data.len(),
                            ))),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.preview_draft_pdf(key, window, cx)
                    }));

                return (key, card, Some("Open preview"));
            }
            let Some(thumbnail) = image.thumbnail.clone() else {
                return (key, chip(("pending-image", key as usize)), None);
            };

            let card = chip(("pending-image", key as usize))
                .media(AttachmentMedia::new().src(thumbnail))
                .content(
                    AttachmentContent::new()
                        .title(AttachmentTitle::new(image.label.clone()))
                        .description(AttachmentDescription::new(format!(
                            "{} × {}",
                            image.width, image.height
                        ))),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.preview_draft_image(key, window, cx)
                }));

            (key, card, Some("Open preview"))
        });
        let texts = self.pending_texts.iter().map(|text| {
            let key = text.key;

            let card =
                chip(("pending-text", key as usize))
                    .media(AttachmentMedia::new().child(Icon::new(assets::IconName::FileText)))
                    .content(
                        AttachmentContent::new()
                            .title(AttachmentTitle::new(text.title.clone()))
                            .description(AttachmentDescription::new(text.description.clone())),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.preview_draft_text(key, window, cx)
                    }));

            (key, card, Some("Open preview"))
        });
        let cards: Vec<_> = images.chain(texts).collect();
        let cards = cards
            .into_iter()
            .enumerate()
            .map(|(index, (key, card, hint))| {
                let card = card.when(removable, |card| {
                    card.on_remove(cx.listener(move |this, _, _, cx| this.remove_draft(key, cx)))
                });

                self.draft_card(index, key, card, hint, removable, cx)
            })
            .collect::<Vec<_>>();

        Some(
            // The composer's padding places the cards like its buttons; the
            // remove control's overhang rides into that padding instead.
            div()
                .debug_selector(|| "composer-attachments".to_owned())
                .w_full()
                .when(removable, |strip| strip.mt(-REMOVE_OVERHANG))
                .child(
                    AttachmentGroup::new("draft-attachments")
                        .py_0()
                        // The remove control's overhang already spaces removable cards.
                        .gap(metrics.spacing(if removable { 2. } else { 8. }))
                        .with_edge_fade(cx.theme().secondary.opacity(0.94))
                        .children(cards),
                )
                .into_any_element(),
        )
    }

    /// One draft in the strip: its card, the preview tooltip if it opens one, and the
    /// remove target.
    fn draft_card(
        &self,
        index: usize,
        key: u64,
        card: Attachment,
        hint: Option<&'static str>,
        removable: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let card = match hint {
            Some(hint) => {
                tooltip(("pending-attachment-tooltip", key as usize), hint, card).into_any_element()
            }
            None => card.into_any_element(),
        };
        // Kit's chip and its remove control have hover styles but no element id,
        // and without one a hover change asks for no repaint. Ask for them: here
        // for the control, which shows for the whole card, and on the layer below
        // for the chip's highlight.
        let repaint = || cx.listener(|_, _: &bool, _, cx| cx.notify());
        let overhang = if removable { REMOVE_OVERHANG } else { px(0.) };

        div()
            .id(("draft-card", key as usize))
            .debug_selector(move || format!("draft-card-{index}"))
            .relative()
            .flex_none()
            .on_hover(repaint())
            .child(card)
            .child(
                div()
                    .id(("draft-chip-hover", key as usize))
                    .absolute()
                    .top(overhang)
                    .right(overhang)
                    .bottom_0()
                    .left_0()
                    .on_hover(repaint()),
            )
            .when(removable, |wrapper| {
                // Kit's disc does not claim its whole drawn square: near its
                // lower edge a click would fall through to the card and open
                // the preview. This layer owns the square and a margin around it;
                // it does not occlude, so the disc keeps its hover.
                wrapper.child(
                    div()
                        .id(("remove-draft", key as usize))
                        .absolute()
                        .top_0()
                        .right_0()
                        .size(REMOVE_TARGET)
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.remove_draft(key, cx);
                        })),
                )
            })
    }

    /// What a message carries besides its text: images, then attached text.
    pub(super) fn render_message_attachments(
        &self,
        session: SessionId,
        message: MessageId,
        images: &[ImageAttachment],
        texts: &[AttachedText<'_>],
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if images.is_empty() && texts.is_empty() {
            return None;
        }
        let metrics = UiMetrics::read(cx);
        let image_cards = images.iter().enumerate().map(|(index, image)| {
            if image.is_pdf() {
                let pdf = image.clone();
                let name = image.name.clone().unwrap_or_else(|| "PDF".to_owned());
                let label = format!("{name} · {}", pdf_description(image.pages, image.byte_len));

                return Button::new(("saved-image", index))
                    .outline()
                    .with_size(metrics.control_size())
                    .icon(Icon::new(assets::IconName::FileText))
                    .label(label)
                    .accessibility_id(format!("attachment.image-{index}"))
                    .accessibility_label(format!("Preview {name}"))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.preview_sent_pdf(session, &pdf, window, cx);
                    }));
            }

            let id = image.id;
            let dimensions = size(px(image.width as f32), px(image.height as f32));
            let title =
                SharedString::from(image.name.clone().unwrap_or_else(|| "Image".to_owned()));
            // Attached before images kept their names, an image is just "Image".
            let name = title.clone();
            Button::new(("saved-image", index))
                .outline()
                .with_size(metrics.control_size())
                .label(format!("{name} · {} × {}", image.width, image.height))
                .accessibility_id(format!("attachment.image-{index}"))
                .accessibility_label(format!("Preview {name}"))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.preview_image(session, id, title.clone(), dimensions, window, cx);
                }))
        });
        let text_cards = texts.iter().enumerate().map(|(index, text)| {
            Button::new(("saved-text", index))
                .outline()
                .with_size(metrics.control_size())
                .icon(Icon::new(assets::IconName::FileText))
                .label(format!(
                    "{} · {}",
                    text.name,
                    readable_size(text.text.len())
                ))
                .accessibility_id(format!("attachment.text-{index}"))
                .accessibility_label("Preview attached text")
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.preview_sent_text(message, index, window, cx);
                }))
        });

        Some(
            h_flex()
                .flex_wrap()
                .gap(metrics.spacing(8.))
                .children(image_cards)
                .children(text_cards)
                .into_any_element(),
        )
    }

    fn preview_draft_pdf(&mut self, key: u64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(pdf) = self.pending_images.iter().find(|image| image.key == key) else {
            return;
        };
        let pages = pdf.input.pages.unwrap_or(1) as usize;

        crate::image_preview::show_pdf(
            pdf.label.clone().into(),
            Arc::new(pdf.input.data.clone()),
            pages,
            window,
            cx,
        );
    }

    fn preview_sent_pdf(
        &mut self,
        session: SessionId,
        pdf: &ImageAttachment,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        let id = pdf.id;
        let title = SharedString::from(pdf.name.clone().unwrap_or_else(|| "PDF".to_owned()));
        let pages = pdf.pages.unwrap_or(1) as usize;
        cx.spawn_in(window, async move |view, cx| {
            let result = engine.image(session, id).await;
            let _ = view.update_in(cx, |this, window, cx| match result {
                Ok(pdf) => {
                    crate::image_preview::show_pdf(title, Arc::new(pdf.data), pages, window, cx)
                }
                Err(error) => {
                    this.error = Some(error.to_string());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn preview_image(
        &mut self,
        session: SessionId,
        id: ImageId,
        title: SharedString,
        dimensions: Size<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        cx.spawn_in(window, async move |view, cx| {
            let result = engine.image(session, id).await;
            let _ = view.update_in(cx, |this, window, cx| {
                match result {
                    Ok(image) => {
                        let format = match image.mime_type.as_str() {
                            "image/jpeg" => ImageFormat::Jpeg,
                            "image/png" => ImageFormat::Png,
                            _ => {
                                this.error = Some("This image format cannot be previewed.".into());
                                cx.notify();

                                return;
                            }
                        };
                        crate::image_preview::show(
                            title,
                            Arc::new(Image::from_bytes(format, image.data)),
                            dimensions,
                            window,
                            cx,
                        );
                    }
                    Err(error) => this.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

/// Keeps a system open or save panel above the pop-up panel while it shows; see
/// [`halfstep_macos::set_panel_lowered_for_system_panel`]. A failure only leaves
/// the picker where macOS put it, so it is not reported.
pub(super) fn lower_for_system_panel(window: &Window, lowered: bool) {
    let _ = halfstep_macos::set_panel_lowered_for_system_panel(window, lowered);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_is_long_past_four_thousand_characters_or_a_hundred_lines() {
        assert!(!is_long_text(&"a".repeat(LONG_TEXT_CHARACTERS)));
        assert!(is_long_text(&"a".repeat(LONG_TEXT_CHARACTERS + 1)));
        // Characters, not bytes: 4,000 Cyrillic letters are 8,000 bytes.
        assert!(!is_long_text(&"ж".repeat(LONG_TEXT_CHARACTERS)));
        assert!(!is_long_text(&"x\n".repeat(LONG_TEXT_LINES)));
        assert!(is_long_text(&"x\n".repeat(LONG_TEXT_LINES + 1)));
    }

    #[test]
    fn sizes_read_in_bytes_kilobytes_and_megabytes() {
        assert_eq!(readable_size(900), "900 bytes");
        assert_eq!(readable_size(1_023), "1023 bytes");
        assert_eq!(readable_size(1_024), "1 KB");
        assert_eq!(readable_size(4_097), "5 KB");
        assert_eq!(readable_size(1_047_552), "1023 KB");
        assert_eq!(readable_size(1_047_553), "1.0 MB");
        assert_eq!(readable_size(1_048_576), "1.0 MB");
        assert_eq!(readable_size(1_572_864), "1.5 MB");

        assert_eq!(pdf_description(Some(2), 1_048_575), "2 pages · 1.0 MB");
        assert_eq!(text_description("one"), "1 line · 3 bytes");
        assert_eq!(text_description("a\nb\n"), "2 lines · 4 bytes");
    }

    #[test]
    fn a_paste_is_titled_by_its_first_line_and_sent_as_pasted_text() {
        let long_line = format!("  {}", "word ".repeat(20));

        let short = PendingText::pasted("\n\n  fn main() {\n}".to_owned());
        let long = PendingText::pasted(long_line);
        let blank = PendingText::pasted("   ".to_owned());

        assert_eq!(short.name, PASTED_TEXT_NAME);
        assert_eq!(short.title, "fn main() {");
        assert_eq!(long.title.chars().count(), TITLE_CHARACTERS + 1);
        assert!(long.title.ends_with('…'));
        assert_eq!(blank.title, PASTED_TEXT_NAME);
    }

    #[test]
    fn code_and_structured_text_is_fenced_and_prose_is_not() {
        assert_eq!(
            as_message_text("data.json", "{\"a\": 1}\n"),
            "```json\n{\"a\": 1}\n```"
        );
        assert_eq!(as_message_text("Pasted text", "<a/>"), "```xml\n<a/>\n```");
        assert_eq!(
            as_message_text("Pasted text", "[1, 2]"),
            "```json\n[1, 2]\n```"
        );
        assert_eq!(as_message_text("notes.txt", "{not json}"), "{not json}");
        assert_eq!(
            as_message_text("Pasted text", "Just some words."),
            "Just some words."
        );
        assert_eq!(as_message_text("Makefile", "all:\n"), "all:\n");
        assert_eq!(as_message_text("run.weird", "x"), "```weird\nx\n```");
        assert_eq!(
            as_message_text("README.MD", "# Title"),
            "```md\n# Title\n```"
        );
    }

    #[test]
    fn a_fence_outlasts_backticks_inside_the_text() {
        let text = "Use:\n```rust\nfn main() {}\n```";

        assert_eq!(
            as_message_text("notes.md", text),
            format!("````md\n{text}\n````")
        );
    }

    #[test]
    fn scripts_are_guessed_from_their_first_line() {
        let guess = |text: &str| guess_language(text);

        assert_eq!(
            guess("#!/usr/bin/env python3.12\nprint(1)").as_deref(),
            Some("python")
        );
        assert_eq!(guess("#!/bin/zsh -e\necho").as_deref(), Some("zsh"));
        assert_eq!(guess("#!/usr/bin/env node\n").as_deref(), Some("node"));
        assert_eq!(guess("#!\n"), None);
        assert_eq!(guess("plain words"), None);
    }

    #[test]
    fn inserted_text_starts_and_ends_its_own_lines() {
        assert_eq!(on_own_lines("", "x", ""), "x");
        assert_eq!(on_own_lines("asdf asdf", "x", ""), "\nx");
        assert_eq!(on_own_lines("asdf\n", "x", "more"), "x\n");
        assert_eq!(on_own_lines("a", "x", "\nb"), "\nx");
    }

    #[test]
    fn a_restored_attachment_keeps_its_name() {
        let file = AttachedText {
            name: "notes.md".into(),
            text: "# Notes",
        };
        let paste = AttachedText {
            name: PASTED_TEXT_NAME.into(),
            text: "first line\nsecond",
        };

        assert_eq!(PendingText::restored(&file).title, "notes.md");
        assert_eq!(PendingText::restored(&paste).name, PASTED_TEXT_NAME);
        assert_eq!(PendingText::restored(&paste).title, "first line");
    }
}
