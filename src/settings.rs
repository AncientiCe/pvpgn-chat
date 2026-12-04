//! User preferences, kept in `settings.json` next to `accounts.json`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

const SETTINGS_FILE: &str = "settings.json";
/// Older builds kept only the dark-mode flag here.
const LEGACY_THEME_FILE: &str = "theme.json";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub dark: bool,
    /// Compact transcript: no avatars, one line per message.
    pub compact: bool,
    /// Extra words that highlight a line, besides our own name.
    pub highlight_words: Vec<String>,
    /// System notifications for whispers and mentions while in the background.
    pub notifications: bool,
    /// Show join/leave lines in the transcript.
    pub show_join_leave: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            dark: true,
            compact: false,
            highlight_words: Vec::new(),
            notifications: true,
            show_join_leave: true,
        }
    }
}

impl Settings {
    fn dir() -> PathBuf {
        PathBuf::from(".")
    }

    /// Load from `settings.json`, falling back to the legacy `theme.json`.
    pub fn load() -> Self {
        Self::load_from(&Self::dir())
    }

    pub fn load_from(dir: &std::path::Path) -> Self {
        if let Some(s) = std::fs::read_to_string(dir.join(SETTINGS_FILE))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
        {
            return s;
        }
        let dark = std::fs::read_to_string(dir.join(LEGACY_THEME_FILE))
            .ok()
            .and_then(|s| serde_json::from_str::<bool>(&s).ok())
            .unwrap_or(true);
        Settings {
            dark,
            ..Settings::default()
        }
    }

    pub fn save(&self) -> Result<(), String> {
        self.save_to(&Self::dir())
    }

    pub fn save_to(&self, dir: &std::path::Path) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(dir.join(SETTINGS_FILE), json)
            .map_err(|e| format!("Could not save settings: {e}"))?;
        // The legacy file is superseded once settings are saved.
        let _ = std::fs::remove_file(dir.join(LEGACY_THEME_FILE));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migrates_theme_json_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("pvpgn-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(dir.join(LEGACY_THEME_FILE), "false").unwrap();
        let mut s = Settings::load_from(&dir);
        assert!(!s.dark);
        assert!(s.notifications);

        s.compact = true;
        s.highlight_words = vec!["ice".into()];
        s.save_to(&dir).unwrap();
        assert!(!dir.join(LEGACY_THEME_FILE).exists());
        assert_eq!(Settings::load_from(&dir), s);

        // Missing fields take defaults.
        std::fs::write(dir.join(SETTINGS_FILE), r#"{"dark":false}"#).unwrap();
        let s = Settings::load_from(&dir);
        assert!(!s.dark && s.show_join_leave);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
