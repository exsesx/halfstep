//! The problems the panel reports under its content, shown one at a time.

use halfstep_core::MAX_INSTRUCTIONS_BYTES;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PanelError {
    /// The settings file could not be read at startup, or only in part.
    SettingsLoad(String),
    /// Instructions over the size limit, left unsaved.
    InstructionsTooLong,
    /// A setting that could not be read or applied.
    Settings(String),
    /// The settings file could not be written; only saving sets or clears it.
    SettingsSave(String),
    /// A native window, panel or menu bar call failed.
    Shell(String),
}

impl PanelError {
    /// Lower ranks show first. Errors at the same rank show in arrival order.
    fn rank(&self) -> u8 {
        match self {
            Self::SettingsLoad(_) => 0,
            Self::InstructionsTooLong | Self::Settings(_) => 1,
            Self::SettingsSave(_) => 2,
            Self::Shell(_) => 3,
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::InstructionsTooLong => format!(
                "Instructions are limited to {} KB and were not saved.",
                MAX_INSTRUCTIONS_BYTES / 1024
            ),
            Self::SettingsLoad(message)
            | Self::Settings(message)
            | Self::SettingsSave(message)
            | Self::Shell(message) => message.clone(),
        }
    }
}

/// The panel's errors, in the order they show; dismissing removes the one shown.
#[derive(Debug, Default)]
pub(crate) struct PanelErrors(Vec<PanelError>);

impl PanelErrors {
    pub(crate) fn show(&mut self, error: PanelError) {
        if matches!(error, PanelError::SettingsSave(_)) {
            self.clear_save();
        } else if self.0.contains(&error) {
            return;
        }

        let rank = error.rank();
        let at = self.0.partition_point(|shown| shown.rank() <= rank);
        self.0.insert(at, error);
    }

    /// Returns whether `error` was removed from the queue.
    pub(crate) fn clear(&mut self, error: &PanelError) -> bool {
        let before = self.0.len();
        self.0.retain(|shown| shown != error);

        self.0.len() != before
    }

    pub(crate) fn clear_save(&mut self) {
        self.0
            .retain(|shown| !matches!(shown, PanelError::SettingsSave(_)));
    }

    pub(crate) fn shown(&self) -> Option<&PanelError> {
        self.0.first()
    }

    pub(crate) fn dismiss(&mut self) {
        if !self.0.is_empty() {
            self.0.remove(0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{PanelError, PanelErrors};

    #[test]
    fn settings_errors_show_before_save_errors_and_save_errors_before_shell_errors() {
        let mut errors = PanelErrors::default();

        errors.show(PanelError::Shell("menu bar".to_owned()));
        errors.show(PanelError::SettingsSave("disk".to_owned()));
        errors.show(PanelError::Settings("shortcut".to_owned()));

        assert_eq!(
            errors.shown(),
            Some(&PanelError::Settings("shortcut".to_owned()))
        );

        errors.dismiss();

        assert_eq!(
            errors.shown(),
            Some(&PanelError::SettingsSave("disk".to_owned()))
        );

        errors.dismiss();

        assert_eq!(
            errors.shown(),
            Some(&PanelError::Shell("menu bar".to_owned()))
        );

        errors.dismiss();

        assert_eq!(errors.shown(), None);
    }

    #[test]
    fn distinct_shell_errors_show_once_in_arrival_order() {
        let mut errors = PanelErrors::default();
        let menu = PanelError::Shell("menu bar".to_owned());
        let shortcut = PanelError::Shell("shortcut".to_owned());

        errors.show(menu.clone());
        errors.show(shortcut.clone());
        errors.show(menu.clone());

        assert_eq!(errors.shown(), Some(&menu));
        errors.dismiss();
        assert_eq!(errors.shown(), Some(&shortcut));
        errors.dismiss();
        assert_eq!(errors.shown(), None);
    }

    #[test]
    fn only_the_last_save_failure_is_current() {
        let mut errors = PanelErrors::default();
        let latest = PanelError::SettingsSave("disk full".to_owned());

        errors.show(PanelError::SettingsSave("permission denied".to_owned()));
        errors.show(latest.clone());

        assert_eq!(errors.shown(), Some(&latest));
        errors.dismiss();
        assert_eq!(errors.shown(), None);
    }

    #[test]
    fn a_settings_error_does_not_replace_the_settings_load_problem() {
        let mut errors = PanelErrors::default();

        errors.show(PanelError::SettingsLoad(
            "kept as settings.json.unreadable".to_owned(),
        ));
        errors.show(PanelError::Settings("shortcut".to_owned()));

        assert_eq!(
            errors.shown(),
            Some(&PanelError::SettingsLoad(
                "kept as settings.json.unreadable".to_owned()
            ))
        );

        errors.dismiss();

        assert_eq!(
            errors.shown(),
            Some(&PanelError::Settings("shortcut".to_owned()))
        );
    }

    #[test]
    fn clearing_removes_only_a_matching_error() {
        let mut errors = PanelErrors::default();

        errors.show(PanelError::Settings("shortcut".to_owned()));
        errors.show(PanelError::SettingsSave("disk".to_owned()));
        errors.clear(&PanelError::InstructionsTooLong);

        assert_eq!(
            errors.shown(),
            Some(&PanelError::Settings("shortcut".to_owned()))
        );

        errors.show(PanelError::InstructionsTooLong);
        assert!(errors.clear(&PanelError::InstructionsTooLong));
        errors.clear_save();

        assert_eq!(
            errors.shown(),
            Some(&PanelError::Settings("shortcut".to_owned()))
        );
        errors.dismiss();
        assert_eq!(errors.shown(), None);
    }

    #[test]
    fn the_size_limit_message_names_kilobytes() {
        assert_eq!(
            PanelError::InstructionsTooLong.message(),
            "Instructions are limited to 32 KB and were not saved."
        );
    }
}
