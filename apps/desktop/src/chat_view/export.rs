//! Exporting a conversation: copied or saved, as Markdown to read or as JSON with
//! its full context and history.

use std::{
    ffi::OsString,
    fs,
    io::{self, Write as _},
    path::{Path, PathBuf},
};

use gpui_kit::{AppContext as _, ClipboardItem, Context, SharedString, Window};
use halfstep_core::{Role, SessionSnapshot};

use super::{ChatView, in_transcript, timestamps};

/// What an export holds.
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
            let images = halfstep_core::describe_attachments(&message.images)
                .map(|attached| format!("\n\n_{attached} attached_"))
                .unwrap_or_default();

            format!(
                "**{author}** · {at}\n\n{}{images}",
                message.content.trim_end()
            )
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
            this.show_toast("Copied", cx);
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
        let picked = cx.prompt_for_new_path(&directory, Some(&file_name(&session.title, format)));

        cx.spawn_in(window, async move |view, cx| {
            let Ok(Ok(Some(path))) = picked.await else {
                return;
            };
            let _ = view.update_in(cx, |this, window, cx| {
                this.export(format, window, cx, move |_, text, _, cx| {
                    cx.spawn(async move |view, cx| {
                        let written = cx
                            .background_spawn(async move { write_replacing(&path, &text) })
                            .await;
                        let _ = view.update(cx, |this, cx| match written {
                            Ok(()) => this.show_toast("Downloaded", cx),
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

/// Writes `text` to a sibling file first, so a failed write leaves an existing file
/// at `path` untouched.
fn write_replacing(path: &Path, text: &str) -> io::Result<()> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no file name"))?;
    let mut pending_name = OsString::from(".");
    pending_name.push(name);
    pending_name.push(".partial");
    let pending = path.with_file_name(pending_name);
    let written = fs::File::create(&pending).and_then(|mut file| {
        file.write_all(text.as_bytes())?;
        file.sync_all()
    });

    match written.and_then(|()| fs::rename(&pending, path)) {
        Ok(()) => Ok(()),
        Err(error) => {
            let _ = fs::remove_file(&pending);

            Err(error)
        }
    }
}

/// A brief confirmation at the bottom left, such as "Copied".
#[derive(Clone)]
pub(super) struct Toast {
    pub text: SharedString,
    /// Counts toasts, so each one's entrance plays and only the latest hides.
    pub key: usize,
    /// Set while it animates out, just before it is removed.
    pub leaving: bool,
}

impl ChatView {
    /// Shows `text` as a small confirmation at the bottom left for a moment, then
    /// lets it sink away.
    pub(super) fn show_toast(&mut self, text: &'static str, cx: &mut Context<Self>) {
        let key = self.toast.as_ref().map_or(0, |toast| toast.key + 1);
        self.toast = Some(Toast {
            text: text.into(),
            key,
            leaving: false,
        });
        self.toast_task = Some(cx.spawn(async move |view, cx| {
            let latest =
                |this: &ChatView| this.toast.as_ref().is_some_and(|toast| toast.key == key);

            cx.background_executor().timer(TOAST_FOR).await;
            let _ = view.update(cx, |this, cx| {
                if latest(this) {
                    if let Some(toast) = this.toast.as_mut() {
                        toast.leaving = true;
                    }
                    cx.notify();
                }
            });

            cx.background_executor().timer(crate::ui_kit::LEAVE).await;
            let _ = view.update(cx, |this, cx| {
                if latest(this) {
                    this.toast = None;
                    cx.notify();
                }
            });
        }));
        cx.notify();
    }
}

/// How long a confirmation stays: long enough to read one word.
const TOAST_FOR: std::time::Duration = std::time::Duration::from_millis(1600);

#[cfg(test)]
mod tests {
    use super::{ExportFormat, file_name, markdown, write_replacing};
    use halfstep_core::SessionSnapshot;

    #[test]
    fn saving_over_an_export_replaces_it_and_leaves_no_partial_file() {
        let directory = std::env::temp_dir().join(format!(
            "halfstep-export-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("time after epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&directory).expect("create test directory");
        let path = directory.join("chat.json");
        std::fs::write(&path, "old").expect("write earlier export");

        write_replacing(&path, "new").expect("replace export");

        assert_eq!(std::fs::read_to_string(&path).expect("read export"), "new");
        assert_eq!(
            std::fs::read_dir(&directory)
                .expect("list directory")
                .count(),
            1,
            "only the export remains"
        );

        assert!(write_replacing(&directory.join("missing/chat.json"), "new").is_err());
        assert_eq!(std::fs::read_to_string(&path).expect("read export"), "new");
        std::fs::remove_dir_all(&directory).expect("test cleanup");
    }

    #[test]
    fn markdown_lists_the_transcript_with_authors_and_rules() {
        let session: SessionSnapshot = serde_json::from_value(serde_json::json!({
            "id": "00000000-0000-0000-0000-000000000001",
            "title": "Glossary",
            "created_at_ms": 0,
            "updated_at_ms": 0,
            "paused": false,
            "last_error": null,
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
            "pending": [], "runs": [], "working_state": []
        }))
        .expect("valid conversation fixture");

        let text = markdown(&session, true);

        assert!(text.starts_with("# Glossary\n\n**You** · "));
        assert!(text.contains("What is SGML?\n\n---\n\n**Halfstep** · "));
        assert!(text.ends_with("A **markup** language.\n"));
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
