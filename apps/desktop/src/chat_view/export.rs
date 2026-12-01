//! Exporting a conversation: copied or saved, as Markdown to read or as JSON with
//! its full context and history.

use std::path::PathBuf;

use gpui_kit::{AppContext as _, ClipboardItem, Context, SharedString, Window};
use halfstep_core::{Role, SessionSnapshot, split_message};

use super::{ChatView, in_transcript, timestamps};
use crate::files::write_replacing;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExportFormat {
    /// The transcript, readable anywhere.
    Markdown,
    /// Everything stored for the conversation, including its context and journal.
    Json,
}

impl ExportFormat {
    pub(super) const ALL: [Self; 2] = [Self::Markdown, Self::Json];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Markdown => "Markdown",
            Self::Json => "JSON",
        }
    }

    fn extension(self) -> &'static str {
        match self {
            Self::Markdown => "md",
            Self::Json => "json",
        }
    }
}

/// The transcript as Markdown: the title, then each message shown with who sent it
/// and when, separated by rules. Messages waiting in the queue are left out, as the
/// transcript leaves them out.
pub(super) fn markdown(session: &SessionSnapshot, clock_24h: bool) -> String {
    let messages = session
        .messages
        .iter()
        .filter(|message| in_transcript(session, message))
        .map(|message| {
            let author = match message.role {
                Role::User => "You",
                Role::Assistant => "Halfstep",
                Role::System => "System",
            };
            let at = timestamps::export_time(
                halfstep_macos::local_time(message.created_at_ms),
                clock_24h,
            );
            let parts = split_message(&message.content);
            let mut body = parts
                .attachments
                .iter()
                .map(|attachment| {
                    // Longer than any backtick run inside, so the text cannot close it.
                    let longest = attachment
                        .text
                        .split(|c| c != '`')
                        .map(str::len)
                        .max()
                        .unwrap_or(0);
                    let fence = "`".repeat(longest.max(2) + 1);

                    format!(
                        "_{} attached_\n\n{fence}\n{}\n{fence}",
                        attachment.name,
                        attachment.text.trim_end()
                    )
                })
                .collect::<Vec<_>>();
            let typed = parts.typed.trim_end();
            if !typed.is_empty() {
                body.push(typed.to_owned());
            }
            body.extend(
                halfstep_core::describe_attachments(&message.images)
                    .map(|attached| format!("_{attached} attached_")),
            );

            format!("**{author}** · {at}\n\n{}", body.join("\n\n"))
        })
        .collect::<Vec<_>>();

    format!("# {}\n\n{}\n", session.title, messages.join("\n\n---\n\n"))
}

/// A file name from the title, without characters Finder or the shell trip over.
fn file_name(title: &str, format: ExportFormat) -> String {
    let stem: String = title
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '-',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let stem = stem.trim();
    let stem = if stem.is_empty() {
        "Conversation"
    } else {
        stem
    };

    format!("{stem}.{}", format.extension())
}

impl ChatView {
    /// Builds the export off the main thread when it needs the store, then hands it to `done`.
    fn export(
        &mut self,
        format: ExportFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
        done: impl FnOnce(&mut Self, String, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let Some(session) = self.snapshot.as_ref() else {
            return;
        };

        match format {
            ExportFormat::Markdown => {
                let text = markdown(session, self.clock_24h);
                done(self, text, window, cx);
            }
            ExportFormat::Json => {
                let Some(engine) = self.engine.clone() else {
                    return;
                };
                let id = session.id;
                cx.spawn_in(window, async move |view, cx| {
                    let result = engine.export_session(id).await;
                    let _ = view.update_in(cx, |this, window, cx| match result {
                        Ok(text) => done(this, text, window, cx),
                        Err(error) => {
                            this.error = Some(error.to_string());
                            cx.notify();
                        }
                    });
                })
                .detach();
            }
        }
    }

    pub(super) fn copy_export(
        &mut self,
        format: ExportFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.export(format, window, cx, move |this, text, _, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            this.show_toast("Copied", ToastKind::Done, cx);
        });
    }

    /// Asks where to save, with the system's save panel, then writes the file there.
    /// Nothing is written anywhere the user did not pick.
    pub(super) fn save_export(
        &mut self,
        format: ExportFormat,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.snapshot.as_ref() else {
            return;
        };
        let directory = std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join("Documents"))
            .unwrap_or_else(|| PathBuf::from("/"));
        // Like the file picker: the nonactivating panel would leave the save panel
        // behind the app in front.
        cx.activate(true);
        window.activate_window();
        super::attachments::lower_for_system_panel(window, true);
        let picked = cx.prompt_for_new_path(&directory, Some(&file_name(&session.title, format)));

        cx.spawn_in(window, async move |view, cx| {
            let picked = picked.await;
            let _ = view.update_in(cx, |this, window, cx| {
                super::attachments::lower_for_system_panel(window, false);
                let Ok(Ok(Some(path))) = picked else {
                    return;
                };
                this.export(format, window, cx, move |_, text, _, cx| {
                    cx.spawn(async move |view, cx| {
                        let written = cx
                            .background_spawn(async move { write_replacing(&path, &text) })
                            .await;
                        let _ = view.update(cx, |this, cx| match written {
                            Ok(()) => this.show_toast("Saved", ToastKind::Done, cx),
                            Err(error) => {
                                this.error = Some(format!("Could not save the export: {error}."));
                                cx.notify();
                            }
                        });
                    })
                    .detach();
                });
            });
        })
        .detach();
    }
}

/// Whether a toast confirms something done, with a check, or only informs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ToastKind {
    Done,
    Info,
}

/// A brief message at the bottom left, such as "Copied".
#[derive(Clone)]
pub(super) struct Toast {
    pub text: SharedString,
    pub kind: ToastKind,
    /// Counts toasts, so each one's entrance plays and only the latest hides.
    pub key: usize,
    /// Set while it animates out, just before it is removed.
    pub leaving: bool,
}

/// The toast shown, if any, and the task that hides it.
#[derive(Default)]
pub(super) struct Toasts {
    pub shown: Option<Toast>,
    pub task: Option<gpui_kit::Task<()>>,
}

impl ChatView {
    /// Shows `text` at the bottom left for as long as it takes to read, then lets
    /// it sink away.
    pub(super) fn show_toast(
        &mut self,
        text: impl Into<SharedString>,
        kind: ToastKind,
        cx: &mut Context<Self>,
    ) {
        let text = text.into();
        let key = self.toasts.shown.as_ref().map_or(0, |toast| toast.key + 1);
        let shown_for = super::reading_time(&text);
        self.toasts.shown = Some(Toast {
            text,
            kind,
            key,
            leaving: false,
        });
        self.toasts.task = Some(cx.spawn(async move |view, cx| {
            let latest = |this: &ChatView| {
                this.toasts
                    .shown
                    .as_ref()
                    .is_some_and(|toast| toast.key == key)
            };

            cx.background_executor().timer(shown_for).await;
            let _ = view.update(cx, |this, cx| {
                if latest(this) {
                    if let Some(toast) = this.toasts.shown.as_mut() {
                        toast.leaving = true;
                    }
                    cx.notify();
                }
            });

            cx.background_executor().timer(crate::ui_kit::LEAVE).await;
            let _ = view.update(cx, |this, cx| {
                if latest(this) {
                    this.toasts.shown = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::{ExportFormat, file_name, markdown};
    use halfstep_core::SessionSnapshot;

    #[test]
    fn markdown_lists_the_transcript_with_authors_and_rules() {
        let session: SessionSnapshot = crate::test_support::snapshot(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "title": "Glossary",
            "messages": [
                {
                    "id": "00000000-0000-0000-0000-000000000002",
                    "role": "User",
                    "content": "What is SGML?",
                    "status": "Complete",
                    "created_at_ms": 0,
                    "run_id": null
                },
                {
                    "id": "00000000-0000-0000-0000-000000000003",
                    "role": "Assistant",
                    "content": "A **markup** language.\n",
                    "status": "Complete",
                    "created_at_ms": 0,
                    "run_id": null
                }
            ],
        }));

        let text = markdown(&session, true);

        assert!(text.starts_with("# Glossary\n\n**You** · "));
        assert!(text.contains("What is SGML?\n\n---\n\n**Halfstep** · "));
        assert!(text.ends_with("A **markup** language.\n"));
    }

    #[test]
    fn markdown_fences_attached_text_ahead_of_what_was_typed() {
        let content = halfstep_core::compose_message(
            [("notes.md", "# Notes\n\n```sh\nls\n```\n")],
            "Sum it up",
        );
        let session: SessionSnapshot = crate::test_support::snapshot(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "title": "Notes",
            "messages": [{
                "id": "00000000-0000-0000-0000-000000000002",
                "role": "User",
                "content": content,
                "status": "Complete",
                "created_at_ms": 0,
                "run_id": null
            }],
        }));

        let text = markdown(&session, true);

        assert!(!text.contains("<attachment"), "no internal framing: {text}");
        assert!(text.ends_with(
            "_notes.md attached_\n\n````\n# Notes\n\n```sh\nls\n```\n````\n\nSum it up\n"
        ));
    }

    #[test]
    fn file_names_come_from_the_title_without_path_characters() {
        assert_eq!(
            file_name("Go / Rust: notes?", ExportFormat::Markdown),
            "Go - Rust- notes-.md"
        );
        assert_eq!(file_name("  ", ExportFormat::Json), "Conversation.json");
    }
}
