//! Bounded, pure configuration parsing. Values remain private to the coordinator until validated.
#![warn(
    clippy::indexing_slicing,
    clippy::arithmetic_side_effects,
    clippy::as_conversions
)]
use floaters_ipc::config::{Diagnostic, Edit};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use toml_edit::{DocumentMut, Item};

pub(super) const MAX_FILE: usize = 65_536;
pub(super) const MAX_EXPANDED: usize = 262_144;
const MAX_DIAGNOSTIC_FIELD_BYTES: usize = 128;
const MAX_DIAGNOSTIC_MESSAGE_BYTES: usize = 256;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Document {
    pub(crate) schema_version: u32,
    pub(crate) pointer: Pointer,
    pub(crate) stylus: Stylus,
    pub(crate) cursor: Cursor,
    pub(crate) keyboard: Keyboard,
    pub(crate) decorations: Decorations,
    pub(crate) animations: Animations,
    pub(crate) layer_blur: LayerBlur,
    pub(crate) lock: Lock,
    pub(crate) bindings: Vec<Binding>,
    pub(crate) outputs: Outputs,
}
impl Default for Document {
    fn default() -> Self {
        Self {
            schema_version: 1,
            pointer: Pointer::default(),
            stylus: Stylus::default(),
            cursor: Cursor::default(),
            keyboard: Keyboard::default(),
            decorations: Decorations::default(),
            animations: Animations::default(),
            layer_blur: LayerBlur::default(),
            lock: Lock::default(),
            bindings: Vec::new(),
            outputs: Outputs::default(),
        }
    }
}
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Pointer {
    pub(crate) profile: Option<Profile>,
    pub(crate) speed: Option<f64>,
}
/// Artist-mode stylus preferences.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Stylus {
    pub(crate) acceleration: StylusAcceleration,
}
/// The gain curve that slows the stylus cursor while the pen moves slowly.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct StylusAcceleration {
    /// Whether slow pen motion moves the cursor less than the pen.
    pub(crate) enabled: bool,
    /// Pen speed, in logical pixels per second, from which the cursor follows the pen one to one.
    pub(crate) threshold: f64,
    /// Pen speed, in logical pixels per second, at and below which the gain is `min_gain`.
    pub(crate) floor: f64,
    /// The share of the pen's motion the cursor covers at `floor` and slower.
    pub(crate) min_gain: f64,
    /// Time constant, in milliseconds, of the exponential smoothing on the pen's speed.
    pub(crate) smoothing_ms: f64,
}
impl Default for StylusAcceleration {
    fn default() -> Self {
        Self {
            enabled: false,
            threshold: 240.0,
            floor: 30.0,
            min_gain: 0.7,
            smoothing_ms: 10.0,
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Profile {
    Flat,
    Adaptive,
}
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Cursor {
    pub(crate) theme: Option<String>,
    pub(crate) size: Option<u32>,
}
/// Runs hyprlock on the user's own configuration, or a plain one without it. hyprlock crashes at
/// startup on a compositor without wlr-screencopy unless `disable_screencopy` is set, so a small
/// configuration that sources the user's adds it. `exec` keeps hyprlock the process that inherits
/// the compositor's connection.
const HYPRLOCK: &str = r#"user=${XDG_CONFIG_HOME:-$HOME/.config}/hypr/hyprlock.conf
config=$XDG_RUNTIME_DIR/floaters-hyprlock-$WAYLAND_DISPLAY.conf
{
  if [ -f "$user" ] && [ -r "$user" ]; then printf 'source = %s\n' "$user"; else printf '%s\n' 'background {' '}' 'input-field {' '}'; fi
  printf '%s\n' 'general {' 'disable_screencopy = true' '}'
} >"$config"
exec hyprlock --config "$config""#;
/// The lock screen started for Super+L and logind's `Lock`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Lock {
    /// The program and its arguments. It must be the `ext-session-lock-v1` client itself or
    /// `exec` it.
    pub(crate) command: Vec<String>,
}
impl Default for Lock {
    fn default() -> Self {
        Self {
            command: ["sh", "-c", HYPRLOCK].map(Into::into).into(),
        }
    }
}
/// Most entries in `lock.command`, and the longest of them in bytes.
const MAX_LOCK_COMMAND: usize = 32;
const MAX_LOCK_ARGUMENT: usize = 1024;
/// XKB keymap names. Unset fields come from the system's layout configuration.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Keyboard {
    /// Layouts Super+Space switches between, as `layout` or `layout(variant)`.
    pub(crate) layouts: Option<Vec<String>>,
    pub(crate) model: Option<String>,
    /// Comma-separated XKB options such as `ctrl:nocaps,compose:ralt`.
    pub(crate) options: Option<String>,
}
/// XKB keymaps hold at most four layout groups.
pub(crate) const MAX_KEYBOARD_LAYOUTS: usize = 4;
impl Keyboard {
    /// The layout names and variants, split from `layout(variant)` entries.
    pub(crate) fn layout_names(&self) -> Vec<(&str, &str)> {
        self.layouts
            .iter()
            .flatten()
            .map(|entry| split_layout(entry))
            .collect()
    }
    /// The keymap these names select; unset fields use the `XKB_DEFAULT_*` variables.
    pub(crate) fn compile(
        &self,
        context: &smithay::input::keyboard::xkb::Context,
    ) -> Option<smithay::input::keyboard::xkb::Keymap> {
        let names = self.layout_names();
        let layout = names.iter().map(|(layout, _)| *layout).collect::<Vec<_>>();
        let variant = names
            .iter()
            .map(|(_, variant)| *variant)
            .collect::<Vec<_>>();
        smithay::input::keyboard::xkb::Keymap::new_from_names(
            context,
            "",
            self.model.as_deref().unwrap_or(""),
            &layout.join(","),
            &variant.join(","),
            self.options.clone(),
            smithay::input::keyboard::xkb::KEYMAP_COMPILE_NO_FLAGS,
        )
    }
}
/// Splits `layout(variant)` into its parts; a plain layout has an empty variant.
pub(crate) fn split_layout(entry: &str) -> (&str, &str) {
    entry
        .strip_suffix(')')
        .and_then(|rest| rest.split_once('('))
        .unwrap_or((entry, ""))
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Decorations {
    pub(crate) title_active: [f32; 4],
    pub(crate) title_inactive: [f32; 4],
    pub(crate) border_active: [f32; 4],
    pub(crate) border_inactive: [f32; 4],
    pub(crate) border_width: u32,
    pub(crate) title_height: u32,
    pub(crate) shadow_radius: u32,
}
/// `#242424`, the title bar of a `ThornyUI` window in the dark theme.
const TITLE_FILL: [f32; 4] = [36.0 / 255.0, 36.0 / 255.0, 36.0 / 255.0, 1.0];
/// `#333333`, a solid grey outline.
const OUTLINE: [f32; 4] = [51.0 / 255.0, 51.0 / 255.0, 51.0 / 255.0, 1.0];
impl Default for Decorations {
    fn default() -> Self {
        Self {
            // ThornyUI's dark title bar: its faint fill over the opaque window background.
            title_active: TITLE_FILL,
            title_inactive: TITLE_FILL,
            border_active: OUTLINE,
            border_inactive: OUTLINE,
            border_width: 1,
            title_height: 34,
            shadow_radius: 20,
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct LayerBlur {
    pub(crate) enabled: bool,
    pub(crate) namespaces: Vec<String>,
    pub(crate) size: f32,
    pub(crate) passes: u32,
    pub(crate) saturation: f32,
    pub(crate) contrast: f32,
    pub(crate) color_bias: [f32; 3],
}
impl Default for LayerBlur {
    fn default() -> Self {
        Self {
            enabled: true,
            namespaces: vec![
                "floaters-taskbar".into(),
                "floaters-launcher".into(),
                "floaters-menu".into(),
                "floaters-picker".into(),
                "floaters-layouts".into(),
                "floaters-volume".into(),
                "floaters-sound".into(),
            ],
            size: 12.0,
            passes: 3,
            saturation: 1.0,
            contrast: 1.0,
            color_bias: [0.0; 3],
        }
    }
}
/// The layer blur of a compositor running without a configuration.
pub(crate) static DEFAULT_LAYER_BLUR: std::sync::LazyLock<LayerBlur> =
    std::sync::LazyLock::new(LayerBlur::default);
impl LayerBlur {
    pub(crate) fn settings(&self) -> Option<floaters_vulkan::BlurSettings> {
        self.enabled.then(|| {
            floaters_vulkan::BlurSettings::new(
                self.size,
                self.passes,
                self.saturation,
                self.contrast,
                self.color_bias,
            )
            .expect("configuration validates blur settings")
        })
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Animations {
    pub(crate) enabled: bool,
    pub(crate) duration_scale: f64,
    pub(crate) curve: [f64; 4],
}
impl Default for Animations {
    fn default() -> Self {
        Self {
            enabled: true,
            duration_scale: 1.0,
            curve: [0.143, 0.737, 0.397, 1.0],
        }
    }
}
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    chord: String,
    action: BindingAction,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum BindingAction {
    Close,
    Minimize,
    Maximize,
    Restore,
    Fullscreen,
    SnapLeft,
    SnapRight,
    Cycle,
    ShowDesktop,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Outputs {
    pub(crate) policy: OutputPolicy,
    pub(crate) primary: Option<Identity>,
    pub(crate) rules: Vec<OutputRule>,
}
impl Default for Outputs {
    fn default() -> Self {
        Self {
            policy: OutputPolicy::Preferred,
            primary: None,
            rules: Vec::new(),
        }
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum OutputPolicy {
    Preferred,
    MaxRefreshRate,
}
pub(crate) use floaters_ipc::outputs::{Identity, Transform};
/// Settings for one output, matched by identity. Fields after `position` default to the
/// output's unchanged behaviour and are left out of saved documents while at their default.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct OutputRule {
    pub(crate) identity: Identity,
    pub(crate) enabled: bool,
    pub(crate) mode: Option<String>,
    pub(crate) position: [i32; 2],
    #[serde(default, skip_serializing_if = "Scale::is_one")]
    pub(crate) scale: Scale,
    #[serde(default, skip_serializing_if = "is_normal")]
    pub(crate) transform: Transform,
    /// Inset on every edge, in percent of the mode size.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub(crate) overscan: u8,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) vrr: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub(crate) hdr: bool,
    /// Absolute path of an ICC profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) color_profile: Option<String>,
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_normal(transform: &Transform) -> bool {
    *transform == Transform::Normal
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_zero(value: &u8) -> bool {
    *value == 0
}
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde's skip_serializing_if passes a reference"
)]
fn is_false(value: &bool) -> bool {
    !*value
}
/// Largest overscan inset, in percent of the mode size on each edge.
pub(crate) const MAX_OVERSCAN: u8 = 10;
/// Longest accepted colour profile path in bytes.
pub(crate) const MAX_PROFILE_PATH: usize = 4096;

/// An output scale factor in 1/120 steps, the unit of `wp_fractional_scale_v1`.
///
/// Every multiple of 1/120 from 1 to 3 parses, so values are exact and comparisons need no
/// tolerance. Whether a scale suits an output depends on its mode: [`crate::outputs::resolve`]
/// accepts only scales that divide the drawn area into whole logical pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "f64", into = "f64")]
pub(crate) struct Scale(u16);
impl Scale {
    pub(crate) const ONE: Self = Self(120);
    #[expect(
        clippy::trivially_copy_pass_by_ref,
        reason = "serde's skip_serializing_if passes a reference"
    )]
    fn is_one(&self) -> bool {
        *self == Self::ONE
    }
    /// The scale in 1/120 units.
    pub(crate) fn units(self) -> u16 {
        self.0
    }
    pub(crate) fn from_units(units: u16) -> Option<Self> {
        (floaters_ipc::outputs::MIN_SCALE_UNITS..=floaters_ipc::outputs::MAX_SCALE_UNITS)
            .contains(&units)
            .then_some(Self(units))
    }
    pub(crate) fn factor(self) -> f64 {
        f64::from(self.0) / 120.0
    }
}
impl Default for Scale {
    fn default() -> Self {
        Self::ONE
    }
}
impl TryFrom<f64> for Scale {
    type Error = String;
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::as_conversions,
        reason = "the value is finite and checked to lie in 1..=3 before conversion"
    )]
    fn try_from(value: f64) -> Result<Self, Self::Error> {
        let message = || "scale must be a multiple of 1/120 from 1 to 3".to_owned();
        if !value.is_finite() || !(1.0..=3.0).contains(&value) {
            return Err(message());
        }
        let units = (value * 120.0).round();
        if (value * 120.0 - units).abs() > 1e-6 {
            return Err(message());
        }
        Self::from_units(units as u16).ok_or_else(message)
    }
}
impl From<Scale> for f64 {
    fn from(scale: Scale) -> Self {
        scale.factor()
    }
}

pub(crate) fn error(code: &str, field: &str, message: impl Into<String>) -> Diagnostic {
    Diagnostic {
        code: code.into(),
        field: diagnostic_text(field, MAX_DIAGNOSTIC_FIELD_BYTES),
        span: None,
        message: diagnostic_text(&message.into(), MAX_DIAGNOSTIC_MESSAGE_BYTES),
    }
}

fn diagnostic_text(text: &str, limit: usize) -> String {
    let mut bounded = String::with_capacity(text.len().min(limit));
    for character in text.chars() {
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        if bounded.len().saturating_add(character.len_utf8()) > limit {
            break;
        }
        bounded.push(character);
    }
    bounded
}

pub(super) fn parse(text: &str) -> Result<Document, Diagnostic> {
    if text.len() > MAX_FILE {
        return Err(error("document_too_large", "", "TOML exceeds 64 KiB"));
    }
    let syntax: toml_edit::Document<String> =
        text.parse().map_err(|e: toml_edit::TomlError| Diagnostic {
            code: "invalid_toml".into(),
            field: String::new(),
            span: e.span().map(|s| [s.start, s.end]),
            message: diagnostic_text(e.message(), MAX_DIAGNOSTIC_MESSAGE_BYTES),
        })?;
    bound_item(syntax.as_item(), 0)?;
    for (path, limit) in [
        ("bindings", 256),
        ("keyboard.layouts", MAX_KEYBOARD_LAYOUTS),
        ("outputs.rules", 32),
        ("layer_blur.namespaces", 64),
        ("lock.command", MAX_LOCK_COMMAND),
    ] {
        if let Some(item) = path
            .split('.')
            .try_fold(syntax.as_item(), |item, key| item.get(key))
        {
            let count = item
                .as_array()
                .map(toml_edit::Array::len)
                .or_else(|| item.as_array_of_tables().map(toml_edit::ArrayOfTables::len));
            if count.is_some_and(|count| count > limit) {
                return Err(error(
                    "resource_limit",
                    path,
                    format!("At most {limit} entries are permitted"),
                ));
            }
        }
    }
    if !syntax.contains_key("schema_version") {
        return Err(error(
            "missing_schema_version",
            "schema_version",
            "A configuration document must declare schema_version = 1",
        ));
    }
    let deserializer = toml_edit::de::Deserializer::from(syntax.clone());
    let document: Document =
        serde_path_to_error::deserialize(deserializer).map_err(|e| Diagnostic {
            code: if e.inner().message().contains("unknown field") {
                "unknown_field"
            } else {
                "invalid_value"
            }
            .into(),
            field: diagnostic_text(&e.path().to_string(), MAX_DIAGNOSTIC_FIELD_BYTES),
            span: e.inner().span().map(|s| [s.start, s.end]),
            message: diagnostic_text(e.inner().message(), MAX_DIAGNOSTIC_MESSAGE_BYTES),
        })?;
    validate(&document).map_err(|mut diagnostic| {
        let item = diagnostic
            .field
            .split('.')
            .try_fold(syntax.as_item(), |item, part| item.get(part));
        diagnostic.span = item.and_then(Item::span).map(|span| [span.start, span.end]);
        diagnostic
    })?;
    Ok(document)
}

fn bound_item(item: &Item, depth: usize) -> Result<(), Diagnostic> {
    if depth > 16 {
        return Err(error("nesting_limit", "", "TOML nesting exceeds 16"));
    }
    if let Some(table) = item.as_table_like() {
        for (key, child) in table.iter() {
            if key.len() > 128 {
                return Err(error("invalid_key", key, "Key exceeds 128 bytes"));
            }
            bound_item(child, depth.saturating_add(1))?;
        }
    } else if let Some(array) = item.as_array_of_tables() {
        for table in array {
            for (_, child) in table {
                bound_item(child, depth.saturating_add(1))?;
            }
        }
    } else if let Some(value) = item.as_value() {
        bound_value(value, depth)?;
    }
    Ok(())
}
fn bound_value(value: &toml_edit::Value, depth: usize) -> Result<(), Diagnostic> {
    if depth > 16 {
        return Err(error("nesting_limit", "", "TOML nesting exceeds 16"));
    }
    match value {
        toml_edit::Value::Array(array) => {
            for value in array {
                bound_value(value, depth.saturating_add(1))?;
            }
        }
        toml_edit::Value::InlineTable(table) => {
            for (_, value) in table {
                bound_value(value, depth.saturating_add(1))?;
            }
        }
        _ => {}
    }
    Ok(())
}

pub(super) fn validate(document: &Document) -> Result<(), Diagnostic> {
    if document.schema_version != 1 {
        return Err(error(
            "unsupported_schema",
            "schema_version",
            "Only schema version 1 is supported",
        ));
    }
    if document
        .pointer
        .speed
        .is_some_and(|s| !s.is_finite() || !(-1.0..=1.0).contains(&s))
    {
        return Err(error(
            "out_of_range",
            "pointer.speed",
            "Speed must be finite and between -1 and 1",
        ));
    }
    if let Some(theme) = &document.cursor.theme {
        bounded_name(theme, "cursor.theme", 128)?;
    }
    if document
        .cursor
        .size
        .is_some_and(|size| !(16..=96).contains(&size))
    {
        return Err(error(
            "out_of_range",
            "cursor.size",
            "Cursor size must be 16 through 96 logical pixels",
        ));
    }
    validate_keyboard(&document.keyboard)?;
    validate_stylus_acceleration(&document.stylus.acceleration)?;
    validate_visuals(document)?;
    validate_layer_blur(&document.layer_blur)?;
    validate_lock(&document.lock)?;
    validate_bindings(document)?;
    if document.outputs.rules.len() > 32 {
        return Err(error(
            "resource_limit",
            "outputs.rules",
            "At most 32 output rules are permitted",
        ));
    }
    let mut identities = BTreeSet::new();
    for rule in &document.outputs.rules {
        validate_identity(&rule.identity)?;
        let identity = serde_json::to_string(&rule.identity).expect("identity serializes");
        if !identities.insert(identity) {
            return Err(error(
                "ambiguous_output",
                "outputs.rules",
                "Duplicate output identity",
            ));
        }
        if let Some(mode) = &rule.mode {
            bounded_name(mode, "outputs.rules.mode", 256)?;
        }
        if rule
            .position
            .into_iter()
            .any(|v| !(-32_768..=32_767).contains(&v))
        {
            return Err(error(
                "out_of_range",
                "outputs.rules.position",
                "Output origins must be -32768 through 32767",
            ));
        }
        if rule.overscan > MAX_OVERSCAN {
            return Err(error(
                "out_of_range",
                "outputs.rules.overscan",
                "Overscan must be 0 through 10 percent",
            ));
        }
        if let Some(path) = &rule.color_profile {
            validate_profile_path(path)?;
        }
    }
    if let Some(primary) = &document.outputs.primary {
        validate_identity(primary)?;
    }
    if serde_json::to_vec(document)
        .expect("finite validated document serializes")
        .len()
        > MAX_EXPANDED
    {
        return Err(error(
            "expanded_limit",
            "",
            "Resolved document exceeds 256 KiB",
        ));
    }
    Ok(())
}

pub(crate) fn validate_keyboard(keyboard: &Keyboard) -> Result<(), Diagnostic> {
    let xkb_name = |name: &str, extra: &[char]| {
        !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-') || extra.contains(&c))
    };
    if let Some(layouts) = &keyboard.layouts {
        if layouts.is_empty() || layouts.len() > MAX_KEYBOARD_LAYOUTS {
            return Err(error(
                "out_of_range",
                "keyboard.layouts",
                format!("List 1 through {MAX_KEYBOARD_LAYOUTS} layouts"),
            ));
        }
        let mut seen = BTreeSet::new();
        for entry in layouts {
            bounded_name(entry, "keyboard.layouts", 64)?;
            let (layout, variant) = split_layout(entry);
            let variant_valid = !entry.contains('(') || xkb_name(variant, &[]);
            if !xkb_name(layout, &[]) || !variant_valid {
                return Err(error(
                    "invalid_value",
                    "keyboard.layouts",
                    "Layouts are XKB names such as \"us\" or \"cz(qwerty)\"",
                ));
            }
            if !seen.insert(entry.as_str()) {
                return Err(error(
                    "invalid_value",
                    "keyboard.layouts",
                    "A layout is listed twice",
                ));
            }
        }
    }
    if let Some(model) = &keyboard.model {
        bounded_name(model, "keyboard.model", 64)?;
        if !xkb_name(model, &[]) {
            return Err(error(
                "invalid_value",
                "keyboard.model",
                "The model is an XKB name such as \"pc105\"",
            ));
        }
    }
    if let Some(options) = &keyboard.options {
        // An empty string selects no options, overriding the system's.
        if !options.is_empty() {
            bounded_name(options, "keyboard.options", 256)?;
            if !options
                .split(',')
                .all(|option| xkb_name(option, &[':', '+']))
            {
                return Err(error(
                    "invalid_value",
                    "keyboard.options",
                    "Options are comma-separated XKB names such as \"ctrl:nocaps\"",
                ));
            }
        }
    }
    if *keyboard != Keyboard::default() {
        let context = smithay::input::keyboard::xkb::Context::new(
            smithay::input::keyboard::xkb::CONTEXT_NO_FLAGS,
        );
        if keyboard.compile(&context).is_none() {
            let field = if keyboard.layouts.is_some() {
                "keyboard.layouts"
            } else if keyboard.model.is_some() {
                "keyboard.model"
            } else {
                "keyboard.options"
            };
            return Err(error(
                "invalid_value",
                field,
                "The installed XKB data cannot build a keymap from these names",
            ));
        }
    }
    Ok(())
}

fn validate_layer_blur(blur: &LayerBlur) -> Result<(), Diagnostic> {
    for (field, value, min, max) in [
        ("size", blur.size, 1.0, 32.0),
        ("saturation", blur.saturation, 0.0, 2.0),
        ("contrast", blur.contrast, 0.0, 2.0),
    ] {
        if !value.is_finite() || !(min..=max).contains(&value) {
            return Err(error(
                "out_of_range",
                &format!("layer_blur.{field}"),
                format!("Value must be finite and between {min} and {max}"),
            ));
        }
    }
    if !(1..=8).contains(&blur.passes) {
        return Err(error(
            "out_of_range",
            "layer_blur.passes",
            "Passes must be 1 through 8",
        ));
    }
    if blur
        .color_bias
        .into_iter()
        .any(|v| !v.is_finite() || !(-1.0..=1.0).contains(&v))
    {
        return Err(error(
            "out_of_range",
            "layer_blur.color_bias",
            "RGB bias must contain three finite components between -1 and 1",
        ));
    }
    if blur.namespaces.len() > 64 {
        return Err(error(
            "resource_limit",
            "layer_blur.namespaces",
            "At most 64 layer namespaces are permitted",
        ));
    }
    for namespace in &blur.namespaces {
        bounded_name(namespace, "layer_blur.namespaces", 128)?;
    }
    Ok(())
}

fn validate_stylus_acceleration(curve: &StylusAcceleration) -> Result<(), Diagnostic> {
    for (field, value, min, max) in [
        ("threshold", curve.threshold, 1.0, 10_000.0),
        ("floor", curve.floor, 0.0, 10_000.0),
        ("min_gain", curve.min_gain, 0.1, 1.0),
        ("smoothing_ms", curve.smoothing_ms, 0.0, 100.0),
    ] {
        if !value.is_finite() || !(min..=max).contains(&value) {
            return Err(error(
                "out_of_range",
                &format!("stylus.acceleration.{field}"),
                format!("Value must be finite and between {min} and {max}"),
            ));
        }
    }
    if curve.floor >= curve.threshold {
        return Err(error(
            "out_of_range",
            "stylus.acceleration.floor",
            "Floor must be below threshold",
        ));
    }
    Ok(())
}

fn validate_visuals(document: &Document) -> Result<(), Diagnostic> {
    let d = &document.decorations;
    for (field, color, opaque) in [
        ("title_active", d.title_active, true),
        ("title_inactive", d.title_inactive, true),
        ("border_active", d.border_active, false),
        ("border_inactive", d.border_inactive, false),
    ] {
        if color
            .into_iter()
            .any(|v| !v.is_finite() || !(0.0..=1.0).contains(&v))
            || (opaque && color[3].to_bits() != 1.0f32.to_bits())
        {
            return Err(error(
                "out_of_range",
                &format!("decorations.{field}"),
                if opaque {
                    "Colors are four finite components in [0, 1], with opaque alpha 1"
                } else {
                    "Colors are four finite components in [0, 1]"
                },
            ));
        }
    }
    for (field, value, min, max) in [
        ("border_width", d.border_width, 0, 16),
        ("title_height", d.title_height, 16, 64),
        ("shadow_radius", d.shadow_radius, 0, 64),
    ] {
        if !(min..=max).contains(&value) {
            return Err(error(
                "out_of_range",
                &format!("decorations.{field}"),
                format!("Value must be {min} through {max} logical pixels"),
            ));
        }
    }
    if !document.animations.duration_scale.is_finite()
        || !(0.0..=2.0).contains(&document.animations.duration_scale)
    {
        return Err(error(
            "out_of_range",
            "animations.duration_scale",
            "Scale must be finite and between 0 and 2",
        ));
    }
    if document
        .animations
        .curve
        .into_iter()
        .any(|v| !v.is_finite() || !(0.0..=1.0).contains(&v))
    {
        return Err(error(
            "out_of_range",
            "animations.curve",
            "Bezier control points must be finite and between 0 and 1",
        ));
    }
    Ok(())
}
fn validate_bindings(document: &Document) -> Result<(), Diagnostic> {
    if document.bindings.len() > 256 {
        return Err(error(
            "resource_limit",
            "bindings",
            "At most 256 bindings are permitted",
        ));
    }
    let mut chords = BTreeSet::new();
    for binding in &document.bindings {
        let chord = normalized_chord(&binding.chord)?;
        if !chords.insert(chord.clone()) {
            return Err(error(
                "duplicate_chord",
                "bindings",
                "Two bindings select the same chord",
            ));
        }
        if chord.iter().any(|s| s == "Ctrl") && chord.iter().any(|s| s == "Alt") {
            let key = chord.last().expect("validated chord is nonempty");
            let shift = chord.iter().any(|s| s == "Shift");
            if matches!(key.as_str(), "Delete" | "Escape")
                || (shift && key == "BackSpace")
                || (1..=12).any(|n| key == &format!("F{n}"))
            {
                return Err(error(
                    "reserved_chord",
                    "bindings",
                    "Recovery, exit and VT controls are reserved",
                ));
            }
        }
    }
    Ok(())
}
fn validate_lock(lock: &Lock) -> Result<(), Diagnostic> {
    if lock.command.is_empty() || lock.command.len() > MAX_LOCK_COMMAND {
        return Err(error(
            "invalid_value",
            "lock.command",
            format!(
                "Name a program and at most {} arguments",
                MAX_LOCK_COMMAND - 1
            ),
        ));
    }
    for (index, argument) in lock.command.iter().enumerate() {
        if (index == 0 && argument.is_empty())
            || argument.len() > MAX_LOCK_ARGUMENT
            || argument.contains('\0')
        {
            return Err(error(
                "invalid_value",
                "lock.command",
                format!("Entries hold at most {MAX_LOCK_ARGUMENT} bytes without NUL"),
            ));
        }
    }
    Ok(())
}
fn bounded_name(name: &str, field: &str, max: usize) -> Result<(), Diagnostic> {
    if name.is_empty() || name.len() > max || name.chars().any(char::is_control) {
        return Err(error(
            "invalid_value",
            field,
            format!("Name must contain 1 through {max} bytes without control characters"),
        ));
    }
    Ok(())
}
fn validate_profile_path(path: &str) -> Result<(), Diagnostic> {
    bounded_name(path, "outputs.rules.color_profile", MAX_PROFILE_PATH)?;
    let path = std::path::Path::new(path);
    if !path.is_absolute()
        || path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    {
        return Err(error(
            "invalid_value",
            "outputs.rules.color_profile",
            "Colour profiles must be absolute paths without '..'",
        ));
    }
    Ok(())
}
fn validate_identity(identity: &Identity) -> Result<(), Diagnostic> {
    bounded_name(&identity.connector, "outputs.rules.identity.connector", 128)?;
    for name in [&identity.make, &identity.model, &identity.serial]
        .into_iter()
        .flatten()
    {
        bounded_name(name, "outputs.rules.identity", 128)?;
    }
    Ok(())
}
fn normalized_chord(chord: &str) -> Result<Vec<String>, Diagnostic> {
    bounded_name(chord, "bindings.chord", 128)?;
    let mut parts = chord.split('+').map(String::from).collect::<Vec<_>>();
    let key = parts
        .pop()
        .ok_or_else(|| error("invalid_chord", "bindings", "A chord needs a key"))?;
    let mut modifiers = BTreeSet::new();
    for modifier in parts {
        if !matches!(modifier.as_str(), "Ctrl" | "Alt" | "Shift" | "Super")
            || !modifiers.insert(modifier)
        {
            return Err(error(
                "invalid_chord",
                "bindings",
                "Unknown or repeated modifier",
            ));
        }
    }
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(error(
            "invalid_chord",
            "bindings",
            "Key must be an XKB keysym name",
        ));
    }
    let mut result = modifiers.into_iter().collect::<Vec<_>>();
    result.push(key);
    Ok(result)
}

pub(super) const FIELDS: &[&str] = &[
    "pointer.profile",
    "pointer.speed",
    "stylus.acceleration.enabled",
    "stylus.acceleration.threshold",
    "stylus.acceleration.floor",
    "stylus.acceleration.min_gain",
    "stylus.acceleration.smoothing_ms",
    "cursor.theme",
    "cursor.size",
    "keyboard.layouts",
    "keyboard.model",
    "keyboard.options",
    "decorations.title_active",
    "decorations.title_inactive",
    "decorations.border_active",
    "decorations.border_inactive",
    "decorations.border_width",
    "decorations.title_height",
    "decorations.shadow_radius",
    "layer_blur.enabled",
    "layer_blur.namespaces",
    "layer_blur.size",
    "layer_blur.passes",
    "layer_blur.saturation",
    "layer_blur.contrast",
    "layer_blur.color_bias",
    "animations.enabled",
    "animations.duration_scale",
    "animations.curve",
    "lock.command",
    "bindings",
    "outputs.policy",
    "outputs.primary",
    "outputs.rules",
];
pub(super) fn explicit_fields(text: &str) -> BTreeSet<String> {
    let Ok(document) = text.parse::<DocumentMut>() else {
        return BTreeSet::new();
    };
    FIELDS
        .iter()
        .filter(|path| {
            path.split('.')
                .try_fold(document.as_item(), |item, key| item.get(key))
                .is_some()
        })
        .map(|path| (*path).into())
        .collect()
}
pub(super) fn value(document: &Document) -> Value {
    serde_json::to_value(document).expect("validated document serializes")
}
pub(super) fn field<'a>(value: &'a Value, path: &str) -> Option<&'a Value> {
    path.split('.').try_fold(value, |v, key| v.get(key))
}
pub(super) fn edit(base: &Document, edit: &Edit) -> Result<Document, Diagnostic> {
    match edit {
        Edit::Document { text } => parse(text),
        Edit::Patch { fields } => {
            let mut value = value(base);
            for (path, replacement) in fields {
                if !FIELDS.contains(&path.as_str()) {
                    return Err(error(
                        "unknown_field",
                        path,
                        "Patch path is not a schema field",
                    ));
                }
                let mut target = &mut value;
                for key in path.split('.') {
                    target = target.get_mut(key).expect("schema field exists");
                }
                *target = replacement.clone();
            }
            let document = serde_json::from_value(value)
                .map_err(|e| error("invalid_value", "", e.to_string()))?;
            validate(&document)?;
            Ok(document)
        }
    }
}

/// Replaces only changed fields, retaining comments and formatting on existing values.
pub(super) fn render(
    text: &str,
    before: &Document,
    after: &Document,
) -> Result<String, Diagnostic> {
    let mut syntax: DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| error("invalid_toml", "", e.to_string()))?;
    let before = value(before);
    let expected = after;
    let after = value(after);
    for path in FIELDS {
        let next = field(&after, path).expect("schema field exists");
        if field(&before, path) == Some(next) {
            continue;
        }
        let parts = path.split('.').collect::<Vec<_>>();
        let mut table = syntax.as_table_mut();
        for part in parts.iter().take(parts.len().saturating_sub(1)) {
            if !table.contains_key(part) {
                table.insert(part, Item::Table(toml_edit::Table::new()));
            }
            table = table
                .get_mut(part)
                .and_then(Item::as_table_mut)
                .ok_or_else(|| {
                    error(
                        "manual_save_required",
                        path,
                        "Inline table editing requires a full-document save",
                    )
                })?;
        }
        let key = parts.last().expect("schema path nonempty");
        if next.is_null() {
            table.remove(key);
            continue;
        }
        let encoded = json_to_toml(next)?;
        let mut item = Item::Value(encoded);
        if let (Some(old), Some(new)) =
            (table.get(key).and_then(Item::as_value), item.as_value_mut())
        {
            *new.decor_mut() = old.decor().clone();
        }
        if let Some(existing) = table.get_mut(key) {
            *existing = item;
        } else {
            table.insert(key, item);
        }
    }
    if !syntax.contains_key("schema_version") {
        syntax.insert("schema_version", toml_edit::value(1));
    }
    let output = syntax.to_string();
    if output.len() > MAX_FILE {
        return Err(error("document_too_large", "", "Saved TOML exceeds 64 KiB"));
    }
    if parse(&output)? != *expected {
        return Err(error(
            "manual_save_required",
            "",
            "The edited document cannot be represented without changing unrelated syntax",
        ));
    }
    Ok(output)
}
fn json_to_toml(value: &Value) -> Result<toml_edit::Value, Diagnostic> {
    Ok(match value {
        Value::Bool(v) => (*v).into(),
        Value::String(v) => v.as_str().into(),
        Value::Number(v) => {
            if let Some(v) = v.as_i64() {
                v.into()
            } else {
                v.as_f64()
                    .ok_or_else(|| error("invalid_value", "", "Number does not fit TOML"))?
                    .into()
            }
        }
        Value::Array(values) => toml_edit::Value::Array(
            values
                .iter()
                .map(json_to_toml)
                .collect::<Result<toml_edit::Array, _>>()?,
        ),
        Value::Object(values) => {
            let mut table = toml_edit::InlineTable::new();
            for (key, value) in values {
                if !value.is_null() {
                    table.insert(key, json_to_toml(value)?);
                }
            }
            toml_edit::Value::InlineTable(table)
        }
        Value::Null => {
            return Err(error(
                "invalid_value",
                "",
                "TOML arrays cannot contain null",
            ));
        }
    })
}
