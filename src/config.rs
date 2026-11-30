//! TOML config in `%APPDATA%\wisp\config.toml`.

use std::path::PathBuf;
use std::time::SystemTime;

use serde::Deserialize;

use crate::util;

use crate::config_write as write;

/// Created once `window_list` moved from "multiple" to previews, so a later
/// choice of "multiple" stays.
const PREVIEWS_MARKER: &str = "window-list-previews";

/// Native Settings uses the same defaults.
const DEFAULT_CONFIG: &str = include_str!("default-config.toml");
/// Values for missing keys that differ from the default config, shared with native Settings.
const MISSING_KEYS: &str = include_str!("config-0.3.toml");

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    System,
    Dark,
    Light,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backdrop {
    Acrylic,
    Mica,
    Solid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Position {
    #[serde(alias = "top")]
    Center,
    /// The query box sits at the bottom of the screen, where the dock is.
    Bottom,
}

/// When hovering an app shows its window list.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum WindowListMode {
    Multiple,
    Always,
    #[default]
    Thumbnails,
    Off,
}

/// Keys missing from the user's file take their value from `config-0.3.toml`,
/// then from the default config, as in native Settings, so both readers agree on
/// what an old config means.
#[derive(Debug, Deserialize)]
pub struct Config {
    pub check_for_updates: bool,
    pub hide_taskbar: bool,
    pub dock: bool,
    pub dock_autohide: bool,
    pub dock_margin: u32,
    pub dock_dodge_windows: bool,
    pub dock_search_button: bool,
    pub dock_icon_size: usize,
    pub dock_order: Vec<String>,
    pub dock_status_group: Vec<String>,
    pub dock_status_icons: Vec<String>,
    /// `#RRGGBB` or `#RRGGBBAA`, or empty for the theme's colors.
    pub dock_color: String,
    /// `"pointer"`, `"main"`, or a screen's ID from Settings.
    pub dock_screen: String,
    pub hotkey: String,
    pub win_key: bool,
    pub max_results: usize,
    pub theme: Theme,
    pub backdrop: Backdrop,
    pub position: Position,
    pub show_recent: bool,
    pub search_url: String,
    pub file_search: bool,
    pub file_search_exclude: Vec<String>,
    pub file_search_everything: bool,
    pub window_list: WindowListMode,
}

impl Default for Config {
    fn default() -> Self {
        Self::parse(DEFAULT_CONFIG).expect("valid default config")
    }
}

impl Config {
    /// The dock's color, or `None` for the theme's colors.
    pub fn dock_tint(&self) -> Option<crate::theme::Tint> {
        crate::theme::Tint::parse(&self.dock_color)
    }

    pub fn path() -> PathBuf {
        util::data_dir().join("config.toml")
    }

    pub fn modified() -> Option<SystemTime> {
        std::fs::metadata(Self::path()).and_then(|m| m.modified()).ok()
    }

    /// Creates the default config on first run. Returns defaults and an error
    /// if the file cannot be read or parsed.
    pub fn load() -> (Config, Option<String>) {
        Self::read().unwrap_or_else(|error| (Config::default(), Some(error)))
    }

    /// Reads the config, creating the default one on first run. `Err` means
    /// the file cannot be read or parsed. A warning comes with a config that
    /// is usable, where one value fell back to its default.
    pub fn read() -> Result<(Config, Option<String>), String> {
        let path = Self::path();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                let _ = std::fs::write(&path, DEFAULT_CONFIG);
                DEFAULT_CONFIG.to_string()
            }
            // Preserve unreadable files, including locked files and invalid UTF-8.
            Err(e) => return Err(format!("config.toml: {e}")),
        };
        let mut config = Self::parse(&text).map_err(|e| format!("config.toml: {}", e.message()))?;
        config.max_results = config.max_results.clamp(1, 20);
        config.dock_icon_size = config.dock_icon_size.clamp(24, 40);
        let warning = config.drop_unusable_color();
        Ok((config, warning))
    }

    /// Clears a `dock_color` that is not a color, which returns the dock to
    /// the theme's colors, and says what was wrong with it.
    fn drop_unusable_color(&mut self) -> Option<String> {
        if self.dock_color.trim().is_empty() || self.dock_tint().is_some() {
            return None;
        }
        let warning = format!(
            "config.toml: dock_color \"{}\" must look like #1E3A8A or #1E3A8AC0. Using the theme's colors.",
            self.dock_color
        );
        self.dock_color.clear();
        Some(warning)
    }

    /// Reads a config, taking each missing key from `config-0.3.toml` or the
    /// default config.
    fn parse(text: &str) -> Result<Config, toml::de::Error> {
        let mut table: toml::Table = toml::from_str(DEFAULT_CONFIG)?;
        table.extend(toml::from_str::<toml::Table>(MISSING_KEYS)?);
        table.extend(toml::from_str::<toml::Table>(text)?);
        let names = table
            .get("dock_order")
            .and_then(toml::Value::as_array)
            .map(|values| values.iter().filter_map(toml::Value::as_str).collect::<Vec<_>>())
            .unwrap_or_default();
        let order = crate::dock::logic::section_order(names);
        table.insert(
            "dock_order".into(),
            toml::Value::Array(
                order
                    .iter()
                    .map(|section| toml::Value::String(section.name().into()))
                    .collect(),
            ),
        );
        let mut config: Config = table.try_into()?;
        let placement = crate::dock::logic::StatusPlacement::new(&config.dock_status_group, &config.dock_status_icons);
        config.dock_status_group = placement.names(true);
        config.dock_status_icons = placement.names(false);
        Ok(config)
    }

    /// Moves a config still on the old default window list, "multiple", to
    /// previews. Runs once per install; comments are kept.
    pub fn adopt_previews() -> Result<(), String> {
        Self::adopt_previews_at(&Self::path(), &util::data_dir().join(PREVIEWS_MARKER))
    }

    fn adopt_previews_at(path: &std::path::Path, marker: &std::path::Path) -> Result<(), String> {
        if marker.exists() {
            return Ok(());
        }
        match std::fs::read_to_string(path) {
            Ok(text) => {
                let mut doc: toml_edit::DocumentMut =
                    text.parse().map_err(|error: toml_edit::TomlError| error.to_string())?;
                if doc.get("window_list").and_then(|value| value.as_str()) == Some("multiple") {
                    write::replace(&mut doc, "window_list", "thumbnails".into());
                    write::save(path, &doc)?;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("Cannot read config.toml: {error}")),
        }
        std::fs::write(marker, "").map_err(|error| error.to_string())
    }

    /// Rereads the user's file and edits only the row order, preserving comments.
    pub fn save_order(names: &[&str]) -> Result<(), String> {
        Self::write_order(&Self::path(), names)
    }

    fn write_order(path: &std::path::Path, names: &[&str]) -> Result<(), String> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => DEFAULT_CONFIG.into(),
            Err(error) => return Err(format!("Cannot read config.toml: {error}")),
        };
        Self::parse(&text).map_err(|error| error.to_string())?;
        let mut doc: toml_edit::DocumentMut = text.parse().map_err(|error: toml_edit::TomlError| error.to_string())?;
        let order = crate::dock::logic::section_order(names.iter().copied());
        let array: toml_edit::Array = order.iter().map(|section| section.name()).collect();
        write::replace(&mut doc, "dock_order", array.into());
        write::save(path, &doc)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_dodging_is_opt_in_and_keeps_autohide_compatible() {
        assert!(!Config::parse("").unwrap().dock_dodge_windows);
        let config = Config::parse("dock_autohide = false\ndock_dodge_windows = true").unwrap();
        assert!(!config.dock_autohide);
        assert!(config.dock_dodge_windows);
    }

    #[test]
    fn order_defaults_normalizes_and_preserves_other_config_edits() {
        let default = [
            "launcher",
            "apps",
            "tray",
            "status",
            "sound",
            "battery",
            "wifi",
            "bluetooth",
            "clock",
        ];
        assert_eq!(Config::parse("").unwrap().dock_order, default);
        assert_eq!(
            Config::parse("dock_order = ['clock', 'unknown', 'clock', 'apps']")
                .unwrap()
                .dock_order,
            [
                "launcher",
                "clock",
                "apps",
                "tray",
                "status",
                "sound",
                "battery",
                "wifi",
                "bluetooth"
            ]
        );
        assert_eq!(Config::parse("dock_order = 3").unwrap().dock_order, default);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let text = "# My config\nhotkey = 'Ctrl+Space' # Keep me\ndock_order = ['clock', 'apps'] # My row\n[extra]\nvalue = 42\n";
        std::fs::write(&path, text).unwrap();
        Config::write_order(&path, &["status", "clock"]).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.contains("hotkey = 'Ctrl+Space' # Keep me"));
        assert!(saved.contains("# My row"));
        assert!(saved.contains("[extra]\nvalue = 42"));
        assert_eq!(
            Config::parse(&saved).unwrap().dock_order,
            [
                "launcher",
                "apps",
                "tray",
                "status",
                "sound",
                "battery",
                "wifi",
                "bluetooth",
                "clock"
            ]
        );
        std::fs::write(&path, "hotkey = [").unwrap();
        assert!(Config::write_order(&path, &["apps"]).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "hotkey = [");
    }

    #[test]
    fn configs_with_removed_settings_still_load() {
        let config = Config::parse("dock = true\ndock_apps = ['old.app']").unwrap();
        assert!(config.dock);
        assert_eq!(config.window_list, super::WindowListMode::Thumbnails);
    }

    #[test]
    fn window_list_modes_deserialize_and_older_config_defaults_to_previews() {
        for (value, expected) in [
            ("multiple", super::WindowListMode::Multiple),
            ("always", super::WindowListMode::Always),
            ("thumbnails", super::WindowListMode::Thumbnails),
            ("off", super::WindowListMode::Off),
        ] {
            let config = Config::parse(&format!("window_list = '{value}'")).unwrap();
            assert_eq!(config.window_list, expected);
        }
    }

    #[test]
    fn the_old_default_window_list_moves_to_previews_once() {
        let dir = tempfile::tempdir().unwrap();
        let (path, marker) = (dir.path().join("config.toml"), dir.path().join("marker"));
        std::fs::write(
            &path,
            "# mine
window_list = \"multiple\" # titles
",
        )
        .unwrap();
        Config::adopt_previews_at(&path, &marker).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("# mine") && text.contains("window_list = \"thumbnails\""));
        // Choosing titles again afterwards sticks.
        std::fs::write(
            &path,
            "window_list = \"multiple\"
",
        )
        .unwrap();
        Config::adopt_previews_at(&path, &marker).unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "window_list = \"multiple\"
"
        );
        // Other choices are left alone.
        let other = dir.path().join("other.toml");
        std::fs::write(
            &other,
            "window_list = \"off\"
",
        )
        .unwrap();
        Config::adopt_previews_at(&other, &dir.path().join("marker2")).unwrap();
        assert_eq!(
            std::fs::read_to_string(&other).unwrap(),
            "window_list = \"off\"
"
        );
    }

    #[test]
    fn missing_keys_keep_a_config_from_before_the_dock() {
        // A Wisp 0.3 config has none of the dock's keys and keeps the taskbar.
        let config = Config::parse("hotkey = \"Ctrl+Space\"").unwrap();
        assert_eq!((config.hotkey.as_str(), config.max_results), ("Ctrl+Space", 8));
        assert!(!config.dock && !config.hide_taskbar);
        assert!(!config.win_key);
        assert_eq!(config.position, Position::Center);
        // A new config has them all.
        let default = Config::default();
        assert!(default.dock && default.hide_taskbar);
        assert_eq!(default.dock_icon_size, 32);
        assert_eq!(default.dock_tint(), None);
        assert_eq!(config.dock_color, "");
        assert_eq!(default.position, Position::Bottom);
        assert!(Config::parse("dock = \"yes\"").is_err());
    }

    #[test]
    fn win_key_is_opt_in_and_requires_a_boolean() {
        assert!(!Config::default().win_key);
        assert!(Config::parse("win_key = true").unwrap().win_key);
        assert!(Config::parse("win_key = 'true'").is_err());
    }

    #[test]
    fn an_unusable_dock_color_falls_back_to_the_theme() {
        for bad in ["#12345", "blue"] {
            let mut config = Config::parse(&format!("dock_color = '{bad}'\nmax_results = 5")).unwrap();
            assert!(config.drop_unusable_color().unwrap().contains(bad));
            // The rest of the config still applies.
            assert_eq!((config.dock_tint(), config.max_results), (None, 5));
        }
        let mut config = Config::parse("dock_color = '#1E3A8AC0'").unwrap();
        assert_eq!(config.drop_unusable_color(), None);
        assert!(config.dock_tint().is_some());
    }
}
