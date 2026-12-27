use std::{
    env, fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use halfstep_core::{
    DEFAULT_COMPACT_AT_PERCENT, InputMode, MAX_COMPACT_AT_PERCENT, MAX_INSTRUCTIONS_BYTES,
    MIN_COMPACT_AT_PERCENT, ModelEffort, ModelSelection, Provider,
};
use serde::{Deserialize, Serialize};

use crate::files::QueuedFile;

pub(crate) const MIN_OPACITY: u8 = 50;
pub(crate) const MAX_OPACITY: u8 = 100;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SendMode {
    CommandEnter,
    #[default]
    Enter,
}

/// The composer's sticky default for messages sent while a reply is running.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ComposerMode {
    Queue,
    #[default]
    Steer,
}

impl ComposerMode {
    pub(crate) fn other(self) -> Self {
        match self {
            Self::Queue => Self::Steer,
            Self::Steer => Self::Queue,
        }
    }
}

impl From<ComposerMode> for InputMode {
    fn from(mode: ComposerMode) -> Self {
        match mode {
            ComposerMode::Queue => Self::Queue,
            ComposerMode::Steer => Self::Steer,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Density {
    #[default]
    Comfortable,
    Compact,
}

/// How keyboard shortcuts are spelled in hints: `⌘⇧⏎` or `Cmd Shift Enter`.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum KeyLabels {
    #[default]
    Symbols,
    Text,
}

/// Which model writes next-message suggestions. Both stay on the chat model's
/// connection and account.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SuggestionModel {
    /// The connection's fastest, cheapest model, such as Claude Haiku or GPT Luna.
    #[default]
    Fast,
    /// The model selected for the conversation.
    Chat,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(default)]
pub(crate) struct Settings {
    pub appearance: Appearance,
    pub density: Density,
    pub send_mode: SendMode,
    pub composer_mode: ComposerMode,
    pub opacity: u8,
    pub toggle_shortcut: Option<String>,
    /// Global shortcut that captures the display under the pointer and attaches it to the draft.
    pub ask_screen_shortcut: Option<String>,
    pub model_selection: Option<ModelSelection>,
    /// Starred models offered by the composer's model menu.
    pub favorite_models: Vec<ModelSelection>,
    /// Providers switched off in Providers; their saved credentials are kept.
    pub disabled_providers: Vec<Provider>,
    /// Models whose replies run in the provider's faster, pricier mode.
    pub fast_models: Vec<ModelSelection>,
    /// The thinking effort chosen per model; a model without one uses the
    /// provider's default.
    pub reasoning_efforts: Vec<ModelEffort>,
    pub key_labels: KeyLabels,
    /// Whether a finished reply is followed by a suggested next message in the
    /// composer. Off by default: it sends the conversation without a Send.
    pub suggest_next_message: bool,
    pub suggestion_model: SuggestionModel,
    /// Whether replies may use the provider's own web search and page reading.
    /// Off by default: the provider then sees queries and opens pages.
    pub web_search: bool,
    /// Percent of the model's context a conversation fills before earlier messages
    /// are summarized.
    pub compact_at_percent: u8,
    /// Standing instructions sent before every reply in every conversation, and
    /// with next-message suggestions. Empty sends nothing.
    pub instructions: String,
    /// Whether Halfstep's windows ask screen sharing, recordings and screenshots
    /// to leave them out. On by default; best effort only.
    pub hide_from_screen_sharing: bool,
    /// Whether the pointer stays the standard arrow over Halfstep, never a hand,
    /// text or drag cursor, to avoid cursor shape changes during screen shares
    /// and recordings.
    pub standard_pointer: bool,
    /// Whether Halfstep's menu bar item is hidden. Off by default; the panel,
    /// global shortcuts and relaunching still open Halfstep, and Settings can quit it.
    pub hide_from_menu_bar: bool,
    /// Whether OpenRouter requests go only to zero data retention providers. Off by
    /// default, but on when the saved choice cannot be read.
    pub openrouter_zero_data_retention: bool,
    /// Keys this build does not know, such as a newer build's, kept so a save
    /// writes them back.
    #[serde(flatten)]
    pub unknown: serde_json::Map<String, serde_json::Value>,
}

/// Keys earlier builds wrote that no build reads any more, so they are not kept.
const RETIRED_KEYS: [&str; 1] = ["show_in_dock"];

impl Default for Settings {
    fn default() -> Self {
        Self {
            appearance: Appearance::System,
            density: Density::Comfortable,
            send_mode: SendMode::default(),
            composer_mode: ComposerMode::default(),
            opacity: MAX_OPACITY,
            toggle_shortcut: None,
            ask_screen_shortcut: None,
            model_selection: None,
            favorite_models: Vec::new(),
            disabled_providers: Vec::new(),
            fast_models: Vec::new(),
            reasoning_efforts: Vec::new(),
            key_labels: KeyLabels::default(),
            suggest_next_message: false,
            suggestion_model: SuggestionModel::default(),
            web_search: false,
            compact_at_percent: DEFAULT_COMPACT_AT_PERCENT,
            instructions: String::new(),
            hide_from_screen_sharing: true,
            standard_pointer: false,
            hide_from_menu_bar: false,
            openrouter_zero_data_retention: false,
            unknown: serde_json::Map::new(),
        }
    }
}

impl Settings {
    /// Defaults for a file that exists but cannot be read. It may have limited where
    /// OpenRouter sends prompts, so that limit stays on.
    pub(crate) fn for_unreadable_file() -> Self {
        Self {
            openrouter_zero_data_retention: true,
            ..Self::default()
        }
    }

    fn without_retired(mut self) -> Self {
        for key in RETIRED_KEYS {
            self.unknown.remove(key);
        }

        self
    }

    fn validate(&self) -> io::Result<()> {
        if !(MIN_OPACITY..=MAX_OPACITY).contains(&self.opacity) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "opacity must be between 50 and 100",
            ));
        }

        if !(MIN_COMPACT_AT_PERCENT..=MAX_COMPACT_AT_PERCENT).contains(&self.compact_at_percent) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "compact_at_percent must be between {MIN_COMPACT_AT_PERCENT} and {MAX_COMPACT_AT_PERCENT}"
                ),
            ));
        }

        if self.instructions.len() > MAX_INSTRUCTIONS_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("instructions must be at most {MAX_INSTRUCTIONS_BYTES} bytes"),
            ));
        }

        Ok(())
    }
}

/// Cheap to clone; clones share one queue, so saves stay in order.
#[derive(Clone, Debug)]
pub(crate) struct SettingsStore {
    file: Arc<QueuedFile>,
    /// False after a read failed for a reason other than a missing file, so a save
    /// cannot replace a file this run never managed to read.
    writable: bool,
}

/// Settings read from disk, with a note when part of the file could not be used.
#[derive(Debug)]
pub(crate) struct LoadedSettings {
    pub settings: Settings,
    pub problem: Option<String>,
}

impl SettingsStore {
    /// The folder that holds the settings file and Halfstep's other data.
    pub fn data_dir(&self) -> Option<PathBuf> {
        self.file.path().parent().map(Path::to_path_buf)
    }

    pub fn history_path(&self) -> PathBuf {
        self.file.path().with_file_name("conversations.sqlite3")
    }

    /// Where Connections saves loaded model catalogs; see
    /// [`CatalogCache`](crate::connections_view::CatalogCache).
    pub fn catalog_cache_path(&self) -> PathBuf {
        self.file.path().with_file_name("model-catalogs.json")
    }

    pub fn for_user() -> io::Result<Self> {
        let home = env::var_os("HOME").ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "home directory is unavailable")
        })?;

        Ok(Self {
            file: Arc::new(QueuedFile::new(
                PathBuf::from(home).join("Library/Application Support/Halfstep/settings.json"),
            )),
            writable: true,
        })
    }

    /// Where the original file is kept when some of its settings could not be read.
    pub fn unreadable_path(&self) -> PathBuf {
        self.file.path().with_extension("json.unreadable")
    }

    /// Reads settings, keeping every field that still parses and validates.
    ///
    /// When a field is rejected (bad JSON, a value from a newer build, an out-of-range
    /// number), the original bytes are copied to [`Self::unreadable_path`] before the
    /// salvaged settings are returned, so the next save cannot lose them.
    pub fn load(&mut self) -> io::Result<LoadedSettings> {
        let bytes = match fs::read(self.file.path()) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(LoadedSettings {
                    settings: Settings::default(),
                    problem: None,
                });
            }
            Err(error) => {
                self.writable = false;

                return Err(error);
            }
        };
        if let Ok(settings) = serde_json::from_slice::<Settings>(&bytes)
            && settings.validate().is_ok()
        {
            return Ok(LoadedSettings {
                settings: settings.without_retired(),
                problem: None,
            });
        }

        if let Err(error) = fs::write(self.unreadable_path(), &bytes) {
            self.writable = false;

            return Err(error);
        }

        let settings = salvage(&bytes).without_retired();
        let retention = if settings.openrouter_zero_data_retention {
            " Zero data retention on OpenRouter is on; check it in Settings > Advanced."
        } else {
            ""
        };

        Ok(LoadedSettings {
            settings,
            problem: Some(format!(
                "Some settings could not be read, so their defaults are active. The original file was kept as {}.{retention}",
                self.unreadable_path().display()
            )),
        })
    }

    /// Checks `settings` and queues them for [`Self::write_queued`].
    pub fn queue(&self, settings: &Settings) -> io::Result<()> {
        if !self.writable {
            return Err(io::Error::other(
                "settings.json could not be read, so it is left untouched",
            ));
        }
        settings.validate()?;
        self.file.queue(serde_json::to_vec_pretty(settings)?);

        Ok(())
    }

    /// Writes the newest queued settings; see [`QueuedFile::write_queued`].
    pub fn write_queued(&self) -> Option<io::Result<()>> {
        self.file.write_queued()
    }

    #[cfg(test)]
    pub fn save(&self, settings: &Settings) -> io::Result<()> {
        self.queue(settings)?;

        self.write_queued().unwrap_or(Ok(()))
    }
}

/// Rebuilds settings from the fields of `bytes` that parse and validate on their own.
/// An unreadable zero data retention choice counts as on.
fn salvage(bytes: &[u8]) -> Settings {
    #[derive(Deserialize)]
    struct RetentionChoice {
        #[serde(default)]
        openrouter_zero_data_retention: bool,
    }

    let Ok(serde_json::Value::Object(fields)) = serde_json::from_slice(bytes) else {
        return Settings::for_unreadable_file();
    };
    let mut kept = serde_json::Map::new();
    let mut settings = Settings::default();

    for (key, value) in fields {
        let mut candidate = kept.clone();
        candidate.insert(key, value);
        if let Ok(parsed) = serde_json::from_value::<Settings>(candidate.clone().into())
            && parsed.validate().is_ok()
        {
            kept = candidate;
            settings = parsed;
        }
    }

    settings.openrouter_zero_data_retention = serde_json::from_slice::<RetentionChoice>(bytes)
        .map_or(true, |choice| choice.openrouter_zero_data_retention);

    settings
}

#[cfg(test)]
mod tests {
    use super::{
        Appearance, ComposerMode, Density, KeyLabels, SendMode, Settings, SettingsStore,
        SuggestionModel,
    };
    use halfstep_core::{ModelEffort, ModelSelection, Provider, ReasoningEffort};
    use std::{
        fs,
        sync::atomic::{AtomicU64, Ordering},
        time::SystemTime,
    };

    static NEXT_TEST_STORE: AtomicU64 = AtomicU64::new(0);

    fn test_store() -> SettingsStore {
        let nonce = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .expect("test time is after Unix epoch")
            .as_nanos();
        let sequence = NEXT_TEST_STORE.fetch_add(1, Ordering::Relaxed);
        let process = std::process::id();

        SettingsStore {
            file: std::sync::Arc::new(crate::files::QueuedFile::new(std::env::temp_dir().join(
                format!("halfstep-settings-{process}-{nonce}-{sequence}/settings.json"),
            ))),
            writable: true,
        }
    }

    #[test]
    fn missing_settings_use_deliberate_defaults_and_round_trip_changes() {
        let mut store = test_store();
        let defaults = store.load().expect("missing file uses defaults").settings;
        assert_eq!(defaults.appearance, Appearance::System);
        assert_eq!(defaults.density, Density::Comfortable);
        assert_eq!(defaults.send_mode, SendMode::Enter);
        assert_eq!(defaults.composer_mode, ComposerMode::Steer);
        assert_eq!(defaults.opacity, 100);
        assert!(defaults.toggle_shortcut.is_none());
        assert!(defaults.ask_screen_shortcut.is_none());
        assert_eq!(defaults.key_labels, KeyLabels::Symbols);
        assert!(!defaults.suggest_next_message);
        assert!(!defaults.web_search);
        assert_eq!(defaults.suggestion_model, SuggestionModel::Fast);
        assert_eq!(defaults.compact_at_percent, 90);
        assert!(defaults.instructions.is_empty());
        assert!(defaults.hide_from_screen_sharing);
        assert!(!defaults.hide_from_menu_bar);
        assert!(!defaults.openrouter_zero_data_retention);

        let settings = Settings {
            appearance: Appearance::Dark,
            density: Density::Compact,
            send_mode: SendMode::CommandEnter,
            composer_mode: ComposerMode::Queue,
            opacity: 90,
            toggle_shortcut: Some("F8".to_owned()),
            ask_screen_shortcut: Some("Control+Option+S".to_owned()),
            model_selection: None,
            favorite_models: vec![ModelSelection {
                provider: Provider::Anthropic,
                model: "claude-test".to_owned(),
                display_name: Some("Claude Test".to_owned()),
                account_id: None,
            }],
            disabled_providers: vec![Provider::OpenRouter],
            fast_models: vec![ModelSelection {
                provider: Provider::ChatGpt,
                model: "gpt-6.1-sol".to_owned(),
                display_name: None,
                account_id: Some("account-a".to_owned()),
            }],
            reasoning_efforts: vec![ModelEffort {
                model: ModelSelection {
                    provider: Provider::Anthropic,
                    model: "claude-opus-5-5".to_owned(),
                    display_name: None,
                    account_id: None,
                },
                effort: ReasoningEffort::XHigh,
            }],
            key_labels: KeyLabels::Text,
            suggest_next_message: true,
            suggestion_model: SuggestionModel::Chat,
            web_search: true,
            compact_at_percent: 80,
            instructions: "Never use em dashes.".to_owned(),
            hide_from_screen_sharing: false,
            standard_pointer: true,
            hide_from_menu_bar: true,
            openrouter_zero_data_retention: true,
            unknown: serde_json::Map::new(),
        };
        store.save(&settings).expect("settings save");

        assert_eq!(store.load().expect("settings reload").settings, settings);
        fs::remove_dir_all(store.file.path().parent().expect("test directory"))
            .expect("test cleanup");
    }

    #[test]
    fn the_saved_file_format_is_unchanged() {
        let saved = r#"{
  "appearance": "dark",
  "density": "compact",
  "send_mode": "command_enter",
  "composer_mode": "queue",
  "opacity": 90,
  "toggle_shortcut": "F8",
  "ask_screen_shortcut": null,
  "model_selection": {
    "provider": "Anthropic",
    "model": "claude-test",
    "display_name": "Claude Test",
    "account_id": null
  },
  "favorite_models": [
    {
      "provider": "ChatGpt",
      "model": "gpt-test",
      "account_id": "account-a"
    }
  ],
  "disabled_providers": [
    "OpenRouter"
  ],
  "fast_models": [],
  "reasoning_efforts": [
    {
      "model": {
        "provider": "Anthropic",
        "model": "claude-opus-5-5",
        "account_id": null
      },
      "effort": "xhigh"
    }
  ],
  "key_labels": "text",
  "suggest_next_message": true,
  "suggestion_model": "chat",
  "web_search": true,
  "compact_at_percent": 80,
  "instructions": "Use metric units.",
  "hide_from_screen_sharing": false,
  "standard_pointer": true,
  "hide_from_menu_bar": true,
  "openrouter_zero_data_retention": true
}"#;

        let settings: Settings = serde_json::from_str(saved).expect("saved settings parse");
        let written = serde_json::to_string_pretty(&settings).expect("settings serialize");

        assert_eq!(written, saved);
    }

    #[test]
    fn settings_saved_with_the_retired_dock_option_still_load() {
        let mut store = test_store();
        store.save(&Settings::default()).expect("create settings");
        fs::write(store.file.path(), r#"{"opacity":80,"show_in_dock":false}"#)
            .expect("write legacy settings");

        let loaded = store.load().expect("legacy settings load");

        assert_eq!(loaded.settings.opacity, 80);
        assert!(loaded.problem.is_none(), "unknown fields are not an error");
        assert!(
            loaded.settings.unknown.is_empty(),
            "the retired option is not written back"
        );
        fs::remove_dir_all(store.file.path().parent().expect("test directory"))
            .expect("test cleanup");
    }

    #[test]
    fn a_save_keeps_settings_from_a_newer_build() {
        let mut store = test_store();
        store.save(&Settings::default()).expect("create settings");
        fs::write(
            store.file.path(),
            r#"{"opacity":80,"newer_option":{"on":true}}"#,
        )
        .expect("write newer settings");

        let mut settings = store.load().expect("newer settings load").settings;
        settings.opacity = 90;
        store.save(&settings).expect("save a change");
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(store.file.path()).expect("read saved settings"))
                .expect("saved settings parse");

        assert_eq!(saved["opacity"], 90);
        assert_eq!(saved["newer_option"], serde_json::json!({"on": true}));
        fs::remove_dir_all(store.file.path().parent().expect("test directory"))
            .expect("test cleanup");
    }

    #[test]
    fn unreadable_settings_keep_valid_fields_and_a_copy_of_the_original() {
        let mut store = test_store();
        store.save(&Settings::default()).expect("create settings");
        let original = r#"{"instructions":"Answer briefly.","opacity":40,"appearance":"sepia"}"#;
        fs::write(store.file.path(), original).expect("write partly invalid settings");

        let loaded = store.load().expect("salvage settings");

        assert_eq!(loaded.settings.instructions, "Answer briefly.");
        assert_eq!(loaded.settings.opacity, Settings::default().opacity);
        assert_eq!(loaded.settings.appearance, Settings::default().appearance);
        assert!(
            !loaded.settings.openrouter_zero_data_retention,
            "a file without the choice never turned it on"
        );
        assert!(loaded.problem.is_some());
        assert_eq!(
            fs::read_to_string(store.unreadable_path()).expect("read kept original"),
            original
        );

        store
            .save(&loaded.settings)
            .expect("save salvaged settings");

        assert_eq!(
            fs::read_to_string(store.unreadable_path()).expect("original survives a save"),
            original
        );

        fs::write(store.file.path(), "{broken").expect("write malformed settings");

        assert_eq!(
            store.load().expect("malformed file").settings,
            Settings::for_unreadable_file()
        );
        assert_eq!(
            fs::read_to_string(store.unreadable_path()).expect("read kept malformed file"),
            "{broken"
        );

        let invalid = Settings {
            opacity: 49,
            ..Settings::default()
        };
        assert!(store.save(&invalid).is_err());
        fs::remove_dir_all(store.file.path().parent().expect("test directory"))
            .expect("test cleanup");
    }

    #[test]
    fn an_unreadable_zero_data_retention_choice_stays_on() {
        let mut store = test_store();
        store.save(&Settings::default()).expect("create settings");

        for (saved, on) in [
            (
                r#"{"openrouter_zero_data_retention":true,"openrouter_zero_data_retention":false,"opacity":80}"#,
                true,
            ),
            (
                r#"{"openrouter_zero_data_retention":"yes","opacity":80}"#,
                true,
            ),
            (
                r#"{"openrouter_zero_data_retention":null,"opacity":80}"#,
                true,
            ),
            (
                r#"{"openrouter_zero_data_retention":true,"appearance":"sepia","opacity":80}"#,
                true,
            ),
            (
                r#"{"openrouter_zero_data_retention":false,"appearance":"sepia","opacity":80}"#,
                false,
            ),
            (r#"{"appearance":"sepia","opacity":80}"#, false),
        ] {
            fs::write(store.file.path(), saved).expect("write partly invalid settings");

            let loaded = store.load().expect("salvage settings");
            let problem = loaded.problem.expect("the problem is reported");

            assert_eq!(loaded.settings.opacity, 80, "{saved}");
            assert_eq!(
                fs::read_to_string(store.unreadable_path()).expect("read kept original"),
                saved
            );
            assert_eq!(
                loaded.settings.openrouter_zero_data_retention, on,
                "{saved}"
            );
            assert_eq!(
                problem.contains("Zero data retention on OpenRouter is on"),
                on,
                "{problem}"
            );
        }
        fs::remove_dir_all(store.file.path().parent().expect("test directory"))
            .expect("test cleanup");
    }

    #[test]
    fn new_settings_fields_can_be_absent() {
        let settings: Settings = serde_json::from_str(r#"{"send_mode":"command_enter"}"#)
            .expect("older settings can omit newer fields");

        assert_eq!(
            settings,
            Settings {
                send_mode: SendMode::CommandEnter,
                ..Settings::default()
            },
            "missing fields take the same values as a fresh install"
        );
        assert!(
            settings.reasoning_efforts.is_empty(),
            "a file saved before effort levels chooses none"
        );
    }
}
