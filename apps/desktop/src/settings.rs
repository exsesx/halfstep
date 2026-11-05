use std::{env, fs, io, path::PathBuf};

use halfstep_core::{
    DEFAULT_COMPACT_AT_PERCENT, InputMode, MAX_COMPACT_AT_PERCENT, MAX_INSTRUCTIONS_BYTES,
    MIN_COMPACT_AT_PERCENT, ModelSelection, Provider,
};
use serde::{Deserialize, Serialize};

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
    /// Global shortcut that captures the screen and sends it with a generic prompt.
    pub ask_screen_shortcut: Option<String>,
    pub model_selection: Option<ModelSelection>,
    /// Starred models offered by the composer's model menu.
    pub favorite_models: Vec<ModelSelection>,
    /// Providers switched off in Connections; their saved credentials are kept.
    pub disabled_providers: Vec<Provider>,
    /// Models whose replies run in the provider's faster, pricier mode.
    pub fast_models: Vec<ModelSelection>,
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
    /// text or drag cursor, to avoid cursor shape changes during screen shares and recordings.
    pub standard_pointer: bool,
}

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
            key_labels: KeyLabels::default(),
            suggest_next_message: false,
            suggestion_model: SuggestionModel::default(),
            web_search: false,
            compact_at_percent: DEFAULT_COMPACT_AT_PERCENT,
            instructions: String::new(),
            hide_from_screen_sharing: true,
            standard_pointer: false,
        }
    }
}

impl Settings {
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

#[derive(Debug)]
pub(crate) struct SettingsStore {
    path: PathBuf,
}

impl SettingsStore {
    pub fn history_path(&self) -> PathBuf {
        self.path.with_file_name("conversations.sqlite3")
    }

    /// Where Connections saves loaded model catalogs; see
    /// [`CatalogCache`](crate::connections_view::CatalogCache).
    pub fn catalog_cache_path(&self) -> PathBuf {
        self.path.with_file_name("model-catalogs.json")
    }

    pub fn for_user() -> io::Result<Self> {
        let home = env::var_os("HOME").ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, "home directory is unavailable")
        })?;

        Ok(Self {
            path: PathBuf::from(home).join("Library/Application Support/Halfstep/settings.json"),
        })
    }

    pub fn load(&self) -> io::Result<Settings> {
        let bytes = match fs::read(&self.path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Settings::default()),
            Err(error) => return Err(error),
        };
        let settings: Settings = serde_json::from_slice(&bytes)?;
        settings.validate()?;

        Ok(settings)
    }

    pub fn save(&self, settings: &Settings) -> io::Result<()> {
        settings.validate()?;
        let bytes = serde_json::to_vec_pretty(settings)?;
        let parent = self.path.parent().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "settings path has no directory",
            )
        })?;
        fs::create_dir_all(parent)?;
        let pending_path = self.path.with_extension("json.tmp");
        fs::write(&pending_path, bytes)?;
        fs::rename(pending_path, &self.path)?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Appearance, ComposerMode, Density, KeyLabels, SendMode, Settings, SettingsStore,
        SuggestionModel,
    };
    use halfstep_core::{ModelSelection, Provider};
    use std::{
        fs, io,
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
            path: std::env::temp_dir().join(format!(
                "halfstep-settings-{process}-{nonce}-{sequence}/settings.json"
            )),
        }
    }

    #[test]
    fn missing_settings_use_deliberate_defaults_and_round_trip_changes() {
        let store = test_store();
        let defaults = store.load().expect("missing file uses defaults");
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
            key_labels: KeyLabels::Text,
            suggest_next_message: true,
            suggestion_model: SuggestionModel::Chat,
            web_search: true,
            compact_at_percent: 80,
            instructions: "Never use em dashes.".to_owned(),
            hide_from_screen_sharing: false,
            standard_pointer: true,
        };
        store.save(&settings).expect("settings save");

        assert_eq!(store.load().expect("settings reload"), settings);
        fs::remove_dir_all(store.path.parent().expect("test directory")).expect("test cleanup");
    }

    #[test]
    fn settings_saved_with_the_retired_dock_option_still_load() {
        let store = test_store();
        store.save(&Settings::default()).expect("create settings");
        fs::write(&store.path, r#"{"opacity":80,"show_in_dock":false}"#)
            .expect("write legacy settings");

        let settings = store.load().expect("legacy settings load");

        assert_eq!(settings.opacity, 80);
        fs::remove_dir_all(store.path.parent().expect("test directory")).expect("test cleanup");
    }

    #[test]
    fn malformed_settings_and_invalid_opacity_are_reported() {
        let store = test_store();
        store.save(&Settings::default()).expect("create settings");
        fs::write(&store.path, "{broken").expect("write malformed settings");

        assert!(store.load().is_err());
        assert_eq!(
            fs::read_to_string(&store.path).expect("read malformed file"),
            "{broken",
            "loading defaults must never overwrite an unreadable settings file"
        );

        fs::write(&store.path, r#"{"opacity":40}"#).expect("write invalid setting");

        assert_eq!(
            store.load().expect_err("reject invalid opacity").kind(),
            io::ErrorKind::InvalidData
        );
        let invalid = Settings {
            opacity: 49,
            ..Settings::default()
        };
        assert!(store.save(&invalid).is_err());

        fs::write(&store.path, r#"{"compact_at_percent":99}"#).expect("write invalid threshold");

        assert_eq!(
            store.load().expect_err("reject invalid threshold").kind(),
            io::ErrorKind::InvalidData
        );
        fs::remove_dir_all(store.path.parent().expect("test directory")).expect("test cleanup");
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
    }
}
