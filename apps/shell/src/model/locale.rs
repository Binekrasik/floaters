//! Shell language, text direction and date formatting locale.
//!
//! Labels come from the TOML files in `locale/`, compiled in so the shell shows text before any
//! disk access. [`Strings`] rejects unknown and missing keys, so a translation is complete or is
//! not used. Date and time formatting uses GNU libc's `LC_TIME` data through `pure-rust-locales`.
//! Language tags are `ll`, `ll_CC` or `ll-CC`; encoding and modifier suffixes are ignored.
use serde::Deserialize;
use std::sync::Arc;
use thornyui::Direction;

/// Shell-chrome labels in one language. Application names and window titles are not here.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct Strings {
    direction: TextDirection,
    pub(crate) start: String,
    pub(crate) search: String,
    pub(crate) more_applications: String,
    pub(crate) show_desktop: String,
    pub(crate) show_hidden_icons: String,
    pub(crate) compact_taskbar: String,
    pub(crate) display_settings: String,
    pub(crate) launch: String,
    pub(crate) new_window: String,
    pub(crate) pin_to_taskbar: String,
    pub(crate) unpin_from_taskbar: String,
    pub(crate) replace_missing: String,
    pub(crate) remove_missing: String,
    pub(crate) minimize: String,
    pub(crate) maximize: String,
    pub(crate) restore: String,
    pub(crate) untile: String,
    pub(crate) close: String,
    pub(crate) close_all: String,
    pub(crate) always_on_top: String,
    pub(crate) windows_count: String,
    pub(crate) open_app: String,
    pub(crate) open: String,
    pub(crate) pin_to_start: String,
    pub(crate) unpin_from_start: String,
    pub(crate) remove_from_start: String,
    pub(crate) tile_small: String,
    pub(crate) tile_medium: String,
    pub(crate) tile_wide: String,
    pub(crate) move_tile: String,
    pub(crate) move_to_group: String,
    pub(crate) move_to_new_group: String,
    pub(crate) rename_group: String,
    pub(crate) replace_application: String,
    pub(crate) search_placeholder: String,
    pub(crate) tab_apps: String,
    pub(crate) tab_pinned: String,
    pub(crate) no_matches: String,
    pub(crate) clear_search: String,
    pub(crate) loading_apps: String,
    pub(crate) no_pins: String,
    pub(crate) pin_hint: String,
    pub(crate) missing: String,
    pub(crate) choose_for_tile: String,
    pub(crate) no_longer_installed: String,
    pub(crate) busy: String,
    pub(crate) action_not_sent: String,
    pub(crate) default_group: String,
    pub(crate) new_group: String,
    pub(crate) close_window: String,
    pub(crate) unavailable_window: String,
    pub(crate) a11y_taskbar: String,
    pub(crate) a11y_start: String,
    pub(crate) a11y_applications: String,
    pub(crate) a11y_tiles: String,
    pub(crate) a11y_menu: String,
    pub(crate) a11y_picker: String,
    pub(crate) a11y_clock: String,
    pub(crate) a11y_launching: String,
    pub(crate) a11y_window_count: String,
    pub(crate) a11y_group_running: String,
    pub(crate) a11y_desktop: String,
    pub(crate) a11y_switcher: String,
    pub(crate) a11y_layouts: String,
    pub(crate) a11y_tray: String,
    pub(crate) a11y_status: String,
    /// A percentage; `{value}` is the number.
    pub(crate) percent: String,
    pub(crate) battery_charging: String,
    pub(crate) battery_discharging: String,
    pub(crate) battery_full: String,
    pub(crate) battery_plugged: String,
    /// The power profiles the battery names after its charge.
    pub(crate) power_saver: String,
    pub(crate) power_performance: String,
    pub(crate) volume_level: String,
    pub(crate) volume_muted: String,
    pub(crate) microphone_level: String,
    pub(crate) microphone_muted: String,
    pub(crate) volume: String,
    pub(crate) microphone: String,
    pub(crate) mute_output: String,
    pub(crate) unmute_output: String,
    pub(crate) mute_microphone: String,
    pub(crate) unmute_microphone: String,
    /// What an application's button in the sound panel does; `{app}` is its name.
    pub(crate) mute_app: String,
    pub(crate) unmute_app: String,
    pub(crate) apps_playing: String,
    pub(crate) apps_recording: String,
    pub(crate) no_apps_playing: String,
    pub(crate) no_apps_recording: String,
    pub(crate) back: String,
    pub(crate) a11y_sound: String,
    /// The names of the network media.
    pub(crate) network_wired: String,
    pub(crate) network_wifi: String,
    pub(crate) network_none: String,
    /// The internet access of a connection; `{network}` is its medium.
    pub(crate) network_checking: String,
    pub(crate) network_online: String,
    pub(crate) network_offline: String,
    pub(crate) network_portal: String,
    pub(crate) hotspot_starting: String,
    pub(crate) hotspot_active: String,
    pub(crate) hotspot_failed: String,
    pub(crate) bluetooth_off: String,
    pub(crate) bluetooth_on: String,
    pub(crate) bluetooth_connected: String,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum TextDirection {
    Ltr,
    Rtl,
}

impl Strings {
    fn parse(source: &str) -> Result<Self, toml_edit::de::Error> {
        toml_edit::de::from_str(source)
    }

    /// `template` with `{name}` replaced by each paired value.
    pub(crate) fn fill(template: &str, values: &[(&str, &str)]) -> String {
        let mut text = template.to_owned();
        for (name, value) in values {
            text = text.replace(&format!("{{{name}}}"), value);
        }
        text
    }
}

/// The language bundled for each language subtag; English is the fallback.
const BUNDLED: [(&str, &str); 6] = [
    ("en", include_str!("../../locale/en.toml")),
    ("cs", include_str!("../../locale/cs.toml")),
    ("de", include_str!("../../locale/de.toml")),
    ("fr", include_str!("../../locale/fr.toml")),
    ("ar", include_str!("../../locale/ar.toml")),
    ("he", include_str!("../../locale/he.toml")),
];

/// A region for each bundled language when the setting names only a language.
const DEFAULT_REGION: [(&str, &str); 6] = [
    ("en", "en_US"),
    ("cs", "cs_CZ"),
    ("de", "de_DE"),
    ("fr", "fr_FR"),
    ("ar", "ar_SA"),
    ("he", "he_IL"),
];

/// The resolved language and formatting of the running shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Locale {
    /// The setting this came from, to detect a change.
    setting: String,
    pub(crate) direction: Direction,
    pub(crate) strings: Arc<Strings>,
    /// Date and time formatting data.
    pub(crate) time: chrono::Locale,
}

impl Locale {
    /// Resolves the `appearance.language` setting; `auto` follows the environment.
    pub(crate) fn resolve(setting: &str) -> Self {
        Self::from_environment(setting, &|name| std::env::var(name).ok())
    }

    fn from_environment(setting: &str, read: &dyn Fn(&str) -> Option<String>) -> Self {
        let auto = setting == "auto";
        let message_tag = if auto {
            first_set(&["LC_ALL", "LC_MESSAGES", "LANG"], read)
        } else {
            setting.to_owned()
        };
        let time_tag = if auto {
            first_set(&["LC_ALL", "LC_TIME", "LANG"], read)
        } else {
            setting.to_owned()
        };
        let strings = bundled_strings(&language_of(&message_tag));
        let direction = match strings.direction {
            TextDirection::Ltr => Direction::LeftToRight,
            TextDirection::Rtl => Direction::RightToLeft,
        };
        Self {
            setting: setting.to_owned(),
            direction,
            strings: Arc::new(strings),
            time: time_locale(&time_tag),
        }
    }

    /// Whether this locale was resolved from `setting`.
    pub(crate) fn is_for(&self, setting: &str) -> bool {
        self.setting == setting
    }
}

fn first_set(names: &[&str], read: &dyn Fn(&str) -> Option<String>) -> String {
    names
        .iter()
        .find_map(|name| read(name).filter(|value| !value.is_empty()))
        .unwrap_or_default()
}

/// The lowercase language subtag of `tag`, such as `cs` for `cs_CZ.UTF-8`.
fn language_of(tag: &str) -> String {
    tag.split(['_', '-', '.', '@'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn bundled_strings(language: &str) -> Strings {
    let source = BUNDLED
        .iter()
        .find(|(code, _)| *code == language)
        .map_or(BUNDLED[0].1, |(_, source)| source);
    match Strings::parse(source) {
        Ok(strings) => strings,
        Err(error) => {
            eprintln!("floaters-shell: bundled translation {language} is invalid: {error}");
            Strings::parse(BUNDLED[0].1).expect("the English translation is valid")
        }
    }
}

/// The `LC_TIME` data for `tag`, falling back to POSIX when there is none.
fn time_locale(tag: &str) -> chrono::Locale {
    let tag = tag.split(['.', '@']).next().unwrap_or_default();
    if tag.is_empty() || tag == "C" || tag == "POSIX" {
        return chrono::Locale::POSIX;
    }
    let underscored = tag.replace('-', "_");
    chrono::Locale::try_from(underscored.as_str())
        .or_else(|_| {
            let language = language_of(&underscored);
            let region = DEFAULT_REGION
                .iter()
                .find(|(code, _)| *code == language)
                .map_or(underscored.as_str(), |(_, region)| region);
            chrono::Locale::try_from(region)
        })
        .unwrap_or(chrono::Locale::POSIX)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The file's key and string pairs, which the typed [`Strings`] parse cannot enumerate.
    fn table_of(source: &str) -> std::collections::BTreeMap<String, String> {
        source
            .parse::<toml_edit::DocumentMut>()
            .expect("the file parses")
            .iter()
            .filter_map(|(key, item)| Some((key.to_owned(), item.as_str()?.to_owned())))
            .collect()
    }

    fn placeholders(text: &str) -> Vec<&str> {
        text.split('{')
            .skip(1)
            .filter_map(|part| part.split_once('}').map(|(name, _)| name))
            .collect()
    }

    #[test]
    fn every_translation_is_complete_and_keeps_its_placeholders() {
        let english = table_of(BUNDLED[0].1);
        for (code, source) in BUNDLED {
            Strings::parse(source).unwrap_or_else(|error| panic!("{code}: {error}"));
            let table = table_of(source);
            for (key, expected) in &english {
                let found = table.get(key).expect("Strings requires every key");
                assert_eq!(placeholders(expected), placeholders(found), "{code}:{key}");
            }
        }
    }

    #[test]
    fn languages_select_translations_and_direction() {
        let locale = Locale::resolve("ar");
        assert_eq!(locale.direction, Direction::RightToLeft);
        assert_eq!(locale.strings.start, "ابدأ");
        assert_eq!(Locale::resolve("he_IL").direction, Direction::RightToLeft);
        assert_eq!(Locale::resolve("de").strings.close, "Schließen");
        assert_eq!(Locale::resolve("de").direction, Direction::LeftToRight);
        // A language without a translation shows English.
        assert_eq!(Locale::resolve("xx").strings.start, "Start");
    }

    #[test]
    fn auto_reads_messages_and_time_from_the_environment() {
        let env = |name: &str| match name {
            "LC_MESSAGES" => Some("de_AT.UTF-8".to_owned()),
            "LC_TIME" => Some("cs_CZ.UTF-8".to_owned()),
            _ => None,
        };
        let locale = Locale::from_environment("auto", &env);
        assert_eq!(locale.strings.close, "Schließen");
        assert_eq!(locale.time, chrono::Locale::cs_CZ);
        assert!(locale.is_for("auto"));
        let none = Locale::from_environment("auto", &|_| None);
        assert_eq!(none.time, chrono::Locale::POSIX);
        assert_eq!(none.strings.start, "Start");
    }

    #[test]
    fn a_bare_language_uses_its_regional_time_data() {
        assert_eq!(time_locale("cs"), chrono::Locale::cs_CZ);
        assert_eq!(time_locale("de-AT"), chrono::Locale::de_AT);
        assert_eq!(time_locale("en_GB.UTF-8"), chrono::Locale::en_GB);
        assert_eq!(time_locale("C"), chrono::Locale::POSIX);
        assert_eq!(time_locale("nosuch"), chrono::Locale::POSIX);
    }

    #[test]
    fn templates_fill_named_placeholders() {
        assert_eq!(
            Strings::fill("Windows ({count})", &[("count", "3")]),
            "Windows (3)"
        );
    }
}
