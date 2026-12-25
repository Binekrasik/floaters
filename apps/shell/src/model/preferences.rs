//! The shell-owned settings file: parsing, validation and saving.
//!
//! `shell.toml` lives in the XDG Floaters configuration directory. Parsing converts untrusted TOML
//! into the validated [`Preferences`], so the rest of the shell trusts its fields. Every list and
//! string is bounded. A file that fails validation changes nothing, and [`save_atomically`] writes
//! through a synced temporary file, so a crash never leaves a torn file behind.
use anyhow::{Context as _, Result, ensure};
use floaters_ui::appearance::{self, DEFAULT_ACCENT};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read as _, Write as _},
    net::{IpAddr, Ipv4Addr},
    ops::RangeInclusive,
    path::{Path, PathBuf},
    time::Duration,
};
use thornyui::{Accent, Direction, ThemeOptions, Transparency};

/// Schema version this shell reads and writes.
pub(crate) const SCHEMA_VERSION: u32 = 1;
/// Largest accepted file, in bytes.
pub(crate) const MAX_FILE_BYTES: usize = appearance::MAX_FILE_BYTES;
pub(crate) const MAX_PINS: usize = 128;
/// Tray icons remembered in each of the taskbar's and the drawer's orders.
pub(crate) const MAX_TRAY_ITEMS: usize = 128;
pub(crate) const MAX_TILE_GROUPS: usize = 32;
pub(crate) const MAX_TILES_PER_GROUP: usize = 128;
const MAX_ID_LENGTH: usize = 512;
pub(crate) const MAX_NAME_LENGTH: usize = 128;
const MAX_PATH_LENGTH: usize = 4096;
const MAX_WALLPAPER_OUTPUTS: usize = 32;
const MAX_CHECK_SERVERS: usize = 32;
/// Seconds between two checks for internet access.
const CHECK_INTERVALS: RangeInclusive<u32> = 5..=86_400;
/// Seconds a check waits for an answer.
const CHECK_TIMEOUTS: RangeInclusive<u32> = 1..=60;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TransparencyPreference {
    #[default]
    Translucent,
    Strong,
    Opaque,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TaskbarScope {
    /// Each taskbar shows its own output's windows.
    #[default]
    Output,
    /// Every taskbar shows every window on the workspace.
    All,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum HourCycle {
    /// Follow `LC_TIME`.
    #[default]
    Locale,
    Twelve,
    TwentyFour,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum TileSize {
    Small,
    Medium,
    Wide,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WallpaperFit {
    #[default]
    Fill,
    Fit,
}

/// One output's background.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct WallpaperSpec {
    /// Fallback color as `#RRGGBB`.
    #[serde(default = "default_wallpaper_color")]
    pub(crate) color: String,
    /// Image path; absent uses the solid color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) image: Option<PathBuf>,
    #[serde(default)]
    pub(crate) fit: WallpaperFit,
}

impl Default for WallpaperSpec {
    fn default() -> Self {
        Self {
            color: default_wallpaper_color(),
            image: None,
            fit: WallpaperFit::Fill,
        }
    }
}

fn default_wallpaper_color() -> String {
    "#101828".to_owned()
}

/// A static Start tile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Tile {
    /// Desktop-file ID without `.desktop`, never a session window ID or command.
    pub(crate) desktop_id: String,
    pub(crate) size: TileSize,
}

/// A named group of Start tiles.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct TileGroup {
    pub(crate) name: String,
    #[serde(default)]
    pub(crate) tiles: Vec<Tile>,
}

/// How the network indicators check for internet access.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct NetworkCheck {
    /// The servers to ping, at least one.
    pub(crate) servers: Vec<IpAddr>,
    /// From the end of one check to the next; whole seconds.
    pub(crate) interval: Duration,
    /// How long a check waits for an answer; whole seconds.
    pub(crate) timeout: Duration,
}

impl Default for NetworkCheck {
    /// Cloudflare, Google and Quad9.
    fn default() -> Self {
        let servers = [
            Ipv4Addr::new(1, 1, 1, 1),
            Ipv4Addr::new(1, 0, 0, 1),
            Ipv4Addr::new(8, 8, 8, 8),
            Ipv4Addr::new(8, 8, 4, 4),
            Ipv4Addr::new(9, 9, 9, 9),
        ];
        Self {
            servers: servers.map(IpAddr::V4).to_vec(),
            interval: Duration::from_secs(30),
            timeout: Duration::from_secs(5),
        }
    }
}

/// Validated shell preferences, the shell's single source of truth for these settings.
#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "independent user preferences"
)]
pub(crate) struct Preferences {
    pub(crate) taskbar_pins: Vec<String>,
    /// Tray icons shown on the taskbar beside the drawer's chevron, in order, by tray key.
    pub(crate) tray_pins: Vec<String>,
    /// The order of icons inside the tray drawer, by tray key. Icons not listed follow in the
    /// order they appeared.
    pub(crate) tray_order: Vec<String>,
    pub(crate) tile_groups: Vec<TileGroup>,
    pub(crate) transparency: TransparencyPreference,
    pub(crate) high_contrast: bool,
    pub(crate) reduced_motion: bool,
    pub(crate) large_targets: bool,
    /// Text size in percent, 100 to 200.
    pub(crate) text_percent: u16,
    /// Accent as `0xRRGGBB`.
    pub(crate) accent: u32,
    /// `auto` or a language tag such as `cs` or `ar_EG`.
    pub(crate) language: String,
    pub(crate) taskbar_scope: TaskbarScope,
    pub(crate) hour_cycle: HourCycle,
    pub(crate) show_seconds: bool,
    pub(crate) compact_taskbar: bool,
    pub(crate) wallpaper: WallpaperSpec,
    /// Per-output overrides keyed by connector name.
    pub(crate) wallpaper_outputs: BTreeMap<String, WallpaperSpec>,
    pub(crate) network_check: NetworkCheck,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            taskbar_pins: Vec::new(),
            tray_pins: Vec::new(),
            tray_order: Vec::new(),
            tile_groups: Vec::new(),
            transparency: TransparencyPreference::Translucent,
            high_contrast: false,
            reduced_motion: false,
            large_targets: false,
            text_percent: 100,
            accent: DEFAULT_ACCENT,
            language: "auto".to_owned(),
            taskbar_scope: TaskbarScope::Output,
            hour_cycle: HourCycle::Locale,
            show_seconds: false,
            compact_taskbar: false,
            wallpaper: WallpaperSpec::default(),
            wallpaper_outputs: BTreeMap::new(),
            network_check: NetworkCheck::default(),
        }
    }
}

impl Preferences {
    /// The accent preference and appearance options this file selects.
    pub(crate) fn theme_options(&self, direction: Direction) -> ThemeOptions {
        ThemeOptions {
            transparency: match self.transparency {
                TransparencyPreference::Translucent => Transparency::Translucent,
                TransparencyPreference::Strong => Transparency::Strong,
                TransparencyPreference::Opaque => Transparency::Opaque,
            },
            high_contrast: self.high_contrast,
            accent: Accent(self.accent),
            large_targets: self.large_targets,
            text_percent: self.text_percent,
            direction,
            ..ThemeOptions::default()
        }
    }
}

/// The file's on-disk shape.
#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Document {
    schema_version: u32,
    #[serde(default)]
    taskbar: TaskbarSection,
    #[serde(default)]
    tray: TraySection,
    #[serde(default)]
    start: StartSection,
    #[serde(default)]
    appearance: AppearanceSection,
    #[serde(default)]
    clock: ClockSection,
    #[serde(default)]
    wallpaper: WallpaperSection,
    #[serde(default)]
    network: NetworkSection,
    #[serde(default)]
    experimental: ExperimentalSection,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct NetworkSection {
    #[serde(rename = "check_servers")]
    servers: Vec<IpAddr>,
    /// In seconds, as is the timeout.
    #[serde(rename = "check_interval")]
    interval: u32,
    #[serde(rename = "check_timeout")]
    timeout: u32,
}

impl Default for NetworkSection {
    fn default() -> Self {
        Self::from(&NetworkCheck::default())
    }
}

impl From<&NetworkCheck> for NetworkSection {
    fn from(check: &NetworkCheck) -> Self {
        let seconds = |duration: Duration| u32::try_from(duration.as_secs()).unwrap_or(u32::MAX);
        Self {
            servers: check.servers.clone(),
            interval: seconds(check.interval),
            timeout: seconds(check.timeout),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ExperimentalSection {
    compact_taskbar: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskbarSection {
    #[serde(default)]
    pins: Vec<String>,
    #[serde(default)]
    scope: TaskbarScope,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct TraySection {
    pins: Vec<String>,
    order: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StartSection {
    #[serde(default)]
    groups: Vec<TileGroup>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct AppearanceSection {
    transparency: TransparencyPreference,
    high_contrast: bool,
    reduced_motion: bool,
    large_targets: bool,
    text_percent: u16,
    accent: String,
    language: String,
}

impl Default for AppearanceSection {
    fn default() -> Self {
        Self {
            transparency: TransparencyPreference::Translucent,
            high_contrast: false,
            reduced_motion: false,
            large_targets: false,
            text_percent: 100,
            accent: color_text(DEFAULT_ACCENT),
            language: "auto".to_owned(),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ClockSection {
    format: HourCycle,
    seconds: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct WallpaperSection {
    #[serde(flatten)]
    default: WallpaperSpec,
    outputs: BTreeMap<String, WallpaperSpec>,
}

/// Parses and validates a whole file.
///
/// # Errors
/// When the text is too large, not TOML, has unknown fields or a wrong schema version, or any
/// value is out of range. Nothing partial is ever returned.
pub(crate) fn parse(text: &str) -> Result<Preferences> {
    ensure!(text.len() <= MAX_FILE_BYTES, "shell.toml exceeds 256 KiB");
    let document: Document = toml_edit::de::from_str(text).context("parse shell.toml")?;
    ensure!(
        document.schema_version == SCHEMA_VERSION,
        "unsupported shell.toml schema version {}",
        document.schema_version
    );
    validate(document)
}

fn validate(document: Document) -> Result<Preferences> {
    let Document {
        schema_version: _,
        taskbar,
        tray,
        start,
        appearance,
        clock,
        wallpaper,
        network,
        experimental,
    } = document;
    let tray_pins = tray_keys(tray.pins)?;
    let tray_order = tray_keys(tray.order)?;
    ensure!(taskbar.pins.len() <= MAX_PINS, "too many taskbar pins");
    let mut pins = Vec::with_capacity(taskbar.pins.len());
    for pin in taskbar.pins {
        let pin = desktop_id(pin)?;
        if !pins.contains(&pin) {
            pins.push(pin);
        }
    }
    ensure!(
        start.groups.len() <= MAX_TILE_GROUPS,
        "too many tile groups"
    );
    let mut tile_groups = Vec::with_capacity(start.groups.len());
    for group in start.groups {
        tile_groups.push(tile_group(group)?);
    }
    ensure!(
        (100..=200).contains(&appearance.text_percent),
        "appearance.text_percent must be 100 to 200"
    );
    ensure!(
        wallpaper.outputs.len() <= MAX_WALLPAPER_OUTPUTS,
        "too many wallpaper outputs"
    );
    let default_wallpaper = wallpaper_spec(wallpaper.default)?;
    let mut wallpaper_outputs = BTreeMap::new();
    for (name, spec) in wallpaper.outputs {
        ensure!(
            !name.is_empty() && name.len() <= MAX_NAME_LENGTH,
            "invalid wallpaper output name"
        );
        wallpaper_outputs.insert(name, wallpaper_spec(spec)?);
    }
    Ok(Preferences {
        taskbar_pins: pins,
        tray_pins,
        tray_order,
        tile_groups,
        transparency: appearance.transparency,
        high_contrast: appearance.high_contrast,
        reduced_motion: appearance.reduced_motion,
        large_targets: appearance.large_targets,
        text_percent: appearance.text_percent,
        accent: parse_color(&appearance.accent)?,
        language: language_tag(appearance.language)?,
        taskbar_scope: taskbar.scope,
        hour_cycle: clock.format,
        show_seconds: clock.seconds,
        compact_taskbar: experimental.compact_taskbar,
        wallpaper: default_wallpaper,
        wallpaper_outputs,
        network_check: network_check(network)?,
    })
}

fn network_check(section: NetworkSection) -> Result<NetworkCheck> {
    ensure!(
        (1..=MAX_CHECK_SERVERS).contains(&section.servers.len()),
        "network.check_servers must list 1 to {MAX_CHECK_SERVERS} addresses"
    );
    let mut servers = Vec::with_capacity(section.servers.len());
    for server in section.servers {
        if !servers.contains(&server) {
            servers.push(server);
        }
    }
    let seconds = |name: &str, value: u32, range: RangeInclusive<u32>| {
        ensure!(
            range.contains(&value),
            "network.{name} must be {} to {} seconds",
            range.start(),
            range.end()
        );
        Ok(Duration::from_secs(value.into()))
    };
    Ok(NetworkCheck {
        servers,
        interval: seconds("check_interval", section.interval, CHECK_INTERVALS)?,
        timeout: seconds("check_timeout", section.timeout, CHECK_TIMEOUTS)?,
    })
}

/// Accepts `auto` or a tag of letters, digits and `_`/`-` separators, starting with a language.
fn language_tag(tag: String) -> Result<String> {
    let valid = tag == "auto"
        || (tag.len() <= 32
            && tag
                .split(['_', '-'])
                .all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_alphanumeric()))
            && tag.starts_with(|c: char| c.is_ascii_alphabetic()));
    ensure!(valid, "appearance.language must be auto or a language tag");
    Ok(tag)
}

/// Validates a list of tray keys and drops repeats, keeping the first.
fn tray_keys(keys: Vec<String>) -> Result<Vec<String>> {
    ensure!(keys.len() <= MAX_TRAY_ITEMS, "too many tray icons");
    let mut valid = Vec::with_capacity(keys.len());
    for key in keys {
        ensure!(
            !key.is_empty()
                && key.chars().count() <= MAX_NAME_LENGTH
                && !key.chars().any(char::is_control),
            "invalid tray key"
        );
        if !valid.contains(&key) {
            valid.push(key);
        }
    }
    Ok(valid)
}

fn desktop_id(id: String) -> Result<String> {
    ensure!(
        !id.is_empty()
            && id.len() <= MAX_ID_LENGTH
            && !id.chars().any(|c| c.is_control() || c == '/'),
        "invalid desktop-entry ID"
    );
    Ok(id)
}

fn tile_group(group: TileGroup) -> Result<TileGroup> {
    ensure!(
        group.name.chars().count() <= MAX_NAME_LENGTH && !group.name.chars().any(char::is_control),
        "invalid tile group name"
    );
    ensure!(
        group.tiles.len() <= MAX_TILES_PER_GROUP,
        "too many tiles in one group"
    );
    let mut tiles = Vec::with_capacity(group.tiles.len());
    for tile in group.tiles {
        tiles.push(Tile {
            desktop_id: desktop_id(tile.desktop_id)?,
            size: tile.size,
        });
    }
    Ok(TileGroup {
        name: group.name,
        tiles,
    })
}

fn wallpaper_spec(spec: WallpaperSpec) -> Result<WallpaperSpec> {
    parse_color(&spec.color)?;
    if let Some(image) = &spec.image {
        let path = image.as_os_str().len();
        ensure!(
            (1..=MAX_PATH_LENGTH).contains(&path),
            "invalid wallpaper image path"
        );
    }
    Ok(spec)
}

/// Parses `#RRGGBB`.
///
/// # Errors
/// When `text` has another form.
pub(crate) fn parse_color(text: &str) -> Result<u32> {
    appearance::parse_color(text).context("colors use the form #RRGGBB")
}

/// `color` as [`parse_color`] reads it.
fn color_text(color: u32) -> String {
    format!("#{:06x}", color & 0xff_ffff)
}

/// Serializes valid preferences to the file's text.
///
/// # Errors
/// When TOML serialization fails, which validated preferences never cause.
pub(crate) fn to_text(preferences: &Preferences) -> Result<String> {
    let document = Document {
        schema_version: SCHEMA_VERSION,
        taskbar: TaskbarSection {
            pins: preferences.taskbar_pins.clone(),
            scope: preferences.taskbar_scope,
        },
        tray: TraySection {
            pins: preferences.tray_pins.clone(),
            order: preferences.tray_order.clone(),
        },
        start: StartSection {
            groups: preferences.tile_groups.clone(),
        },
        appearance: AppearanceSection {
            transparency: preferences.transparency,
            high_contrast: preferences.high_contrast,
            reduced_motion: preferences.reduced_motion,
            large_targets: preferences.large_targets,
            text_percent: preferences.text_percent,
            accent: color_text(preferences.accent),
            language: preferences.language.clone(),
        },
        clock: ClockSection {
            format: preferences.hour_cycle,
            seconds: preferences.show_seconds,
        },
        wallpaper: WallpaperSection {
            default: preferences.wallpaper.clone(),
            outputs: preferences.wallpaper_outputs.clone(),
        },
        network: NetworkSection::from(&preferences.network_check),
        experimental: ExperimentalSection {
            compact_taskbar: preferences.compact_taskbar,
        },
    };
    let text = toml_edit::ser::to_string_pretty(&document).context("serialize shell.toml")?;
    parse(&text).context("validate settings before saving")?;
    Ok(text)
}

/// `$XDG_CONFIG_HOME/floaters/shell.toml`, or under `~/.config`.
///
/// # Errors
/// When neither `XDG_CONFIG_HOME` nor `HOME` is an absolute path.
pub(crate) fn config_path() -> Result<PathBuf> {
    floaters_desktop::dirs::shell_settings()
        .context("neither XDG_CONFIG_HOME nor HOME is an absolute path")
}

/// Writes `text` to `path` through a synced temporary file in the same directory.
///
/// # Errors
/// When the directory cannot be created or any file operation fails; `path` is then untouched.
pub(crate) fn save_atomically(path: &Path, text: &str) -> Result<()> {
    let directory = path.parent().context("settings path has a directory")?;
    fs::create_dir_all(directory).context("create the settings directory")?;
    let temporary = directory.join(format!("shell.toml.{}.tmp", std::process::id()));
    let mut file = fs::File::create(&temporary).context("create temporary settings file")?;
    file.write_all(text.as_bytes()).context("write settings")?;
    file.sync_all().context("sync settings")?;
    drop(file);
    fs::rename(&temporary, path).context("replace settings file")?;
    fs::File::open(directory)
        .and_then(|directory| directory.sync_all())
        .context("sync settings directory")?;
    Ok(())
}

/// Fingerprint of the settings file: modification time and length.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileStamp(Option<(u128, u64)>);

impl FileStamp {
    /// Reads the fingerprint of `path`. Blocks on file metadata.
    pub(crate) fn read(path: &Path) -> Self {
        Self(fs::metadata(path).ok().map(|metadata| {
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |elapsed| elapsed.as_nanos());
            (modified, metadata.len())
        }))
    }
}

/// Reads and parses the file. `Ok(None)` means it does not exist.
///
/// # Errors
/// When the file exists but cannot be read or fails validation.
pub(crate) fn load(path: &Path) -> Result<Option<Preferences>> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("open shell.toml"),
    };
    ensure!(
        file.metadata()?.is_file(),
        "shell.toml is not a regular file"
    );
    let mut text = String::new();
    file.take(u64::try_from(MAX_FILE_BYTES)? + 1)
        .read_to_string(&mut text)
        .context("read shell.toml")?;
    parse(&text).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FULL: &str = r##"
schema_version = 1

[taskbar]
pins = ["org.gnome.Calculator", "firefox"]
scope = "all"

[tray]
pins = ["steam", "Discord"]
order = ["nm-applet"]

[[start.groups]]
name = "Tools"
tiles = [{ desktop_id = "firefox", size = "wide" }, { desktop_id = "calc", size = "small" }]

[appearance]
transparency = "strong"
high_contrast = true
reduced_motion = true
large_targets = true
text_percent = 150
accent = "#102030"

[clock]
format = "twenty_four"
seconds = true

[wallpaper]
color = "#000000"
image = "/tmp/w.png"
fit = "fit"

[wallpaper.outputs.DP-1]
color = "#ffffff"

[network]
check_servers = ["9.9.9.9", "2620:fe::fe", "9.9.9.9"]
check_interval = 60
check_timeout = 3

[experimental]
compact_taskbar = true
"##;

    #[test]
    fn edits_cannot_serialize_settings_that_would_fail_on_restart() {
        let too_large = Preferences {
            tile_groups: (0..5)
                .map(|_| TileGroup {
                    name: "Group".into(),
                    tiles: (0..MAX_TILES_PER_GROUP)
                        .map(|_| Tile {
                            desktop_id: "x".repeat(MAX_ID_LENGTH),
                            size: TileSize::Small,
                        })
                        .collect(),
                })
                .collect(),
            ..Preferences::default()
        };
        assert!(to_text(&too_large).is_err());
        let invalid_name = Preferences {
            tile_groups: vec![TileGroup {
                name: "invalid\nname".into(),
                tiles: vec![],
            }],
            ..Preferences::default()
        };
        assert!(to_text(&invalid_name).is_err());
        let valid = Preferences::default();
        assert_eq!(
            parse(&to_text(&valid).expect("valid settings")).expect("reload"),
            valid
        );
    }

    #[test]
    fn a_complete_file_round_trips() {
        let parsed = parse(FULL).expect("valid file");
        assert_eq!(parsed.taskbar_pins, ["org.gnome.Calculator", "firefox"]);
        assert_eq!(parsed.taskbar_scope, TaskbarScope::All);
        assert_eq!(parsed.tray_pins, ["steam", "Discord"]);
        assert_eq!(parsed.tray_order, ["nm-applet"]);
        assert_eq!(parsed.tile_groups[0].tiles[0].size, TileSize::Wide);
        assert_eq!(parsed.accent, 0x10_2030);
        assert_eq!(parsed.hour_cycle, HourCycle::TwentyFour);
        assert!(parsed.show_seconds && parsed.high_contrast && parsed.large_targets);
        assert!(parsed.compact_taskbar);
        assert_eq!(parsed.wallpaper.fit, WallpaperFit::Fit);
        assert_eq!(parsed.wallpaper_outputs["DP-1"].color, "#ffffff");
        let check = &parsed.network_check;
        assert_eq!(check.servers.len(), 2, "repeats collapse");
        assert_eq!((check.interval.as_secs(), check.timeout.as_secs()), (60, 3));
        let text = to_text(&parsed).expect("serializes");
        assert_eq!(parse(&text).expect("round trip"), parsed);
    }

    #[test]
    fn duplicate_pins_collapse_and_the_defaults_are_a_valid_file() {
        let parsed =
            parse("schema_version = 1\n[taskbar]\npins = [\"a\", \"a\", \"b\"]\n").expect("valid");
        assert_eq!(parsed.taskbar_pins, ["a", "b"]);
        assert_eq!(parsed.text_percent, 100);
        assert!(!parsed.compact_taskbar);
        let text = to_text(&parse("schema_version = 1\n").expect("minimal")).expect("serializes");
        assert!(parse(&text).is_ok());
    }

    #[test]
    fn malformed_files_are_rejected_whole() {
        for text in [
            "not = [toml",
            "schema_version = 2\n",
            "schema_version = 1\nunknown = 1\n",
            "schema_version = 1\n[appearance]\ntext_percent = 300\n",
            "schema_version = 1\n[appearance]\naccent = \"red\"\n",
            "schema_version = 1\n[taskbar]\npins = [\"\"]\n",
            "schema_version = 1\n[taskbar]\npins = [\"a/b\"]\n",
            "schema_version = 1\n[clock]\nformat = \"bogus\"\n",
            "schema_version = 1\n[experimental]\nunknown = true\n",
            "schema_version = 1\n[tray]\npins = [\"\"]\n",
            "schema_version = 1\n[tray]\nhidden = []\n",
            "schema_version = 1\n[network]\ncheck_servers = []\n",
            "schema_version = 1\n[network]\ncheck_servers = [\"dns.example\"]\n",
            "schema_version = 1\n[network]\ncheck_interval = 4\n",
            "schema_version = 1\n[network]\ncheck_timeout = 0\n",
            "schema_version = 1\n[network]\ncheck_timeout = 61\n",
        ] {
            assert!(parse(text).is_err(), "{text}");
        }
        let mut large = String::from("schema_version = 1\n");
        large.push_str(&"#".repeat(MAX_FILE_BYTES));
        assert!(parse(&large).is_err());
        let pins: Vec<String> = (0..=MAX_PINS)
            .map(|index| format!("\"p{index}\""))
            .collect();
        let text = format!(
            "schema_version = 1\n[taskbar]\npins = [{}]\n",
            pins.join(",")
        );
        assert!(parse(&text).is_err());
    }

    #[test]
    fn a_save_is_atomic_and_keeps_the_last_valid_state() {
        let directory = std::env::temp_dir().join(format!("floaters-prefs-{}", std::process::id()));
        fs::create_dir_all(&directory).expect("test directory");
        let path = directory.join("shell.toml");
        let first = parse("schema_version = 1\n[taskbar]\npins = [\"a\"]\n").expect("valid");
        save_atomically(&path, &to_text(&first).expect("text")).expect("saved");
        assert_eq!(load(&path).expect("loads"), Some(first.clone()));
        fs::write(&path, "broken ==").expect("corrupt");
        assert!(load(&path).is_err());
        fs::write(&path, to_text(&first).expect("text")).expect("restore");
        let stamp = FileStamp::read(&path);
        std::thread::sleep(std::time::Duration::from_millis(5));
        fs::write(&path, "schema_version = 1\n").expect("rewrite");
        assert_ne!(FileStamp::read(&path), stamp);
        assert_eq!(FileStamp::read(&directory.join("missing")), FileStamp(None));
        assert_eq!(fs::read_dir(&directory).expect("listing").count(), 1);
        fs::remove_dir_all(directory).expect("cleanup");
    }
}
