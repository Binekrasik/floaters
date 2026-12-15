//! Typed output descriptions returned by `config.outputs`.
//!
//! A settings client reads these to show every connected output, the modes it offers, its current
//! settings and which settings the compositor can change. Changes still travel as `config.apply`
//! patches of `outputs.rules` and `outputs.primary`.
use serde::{Deserialize, Serialize};

/// Most modes listed for one output.
pub const MAX_MODES: usize = 256;
/// Most outputs listed in one response.
pub const MAX_OUTPUTS: usize = 16;
/// Most colour profiles listed for one output.
pub const MAX_COLOR_PROFILES: usize = 64;
/// Smallest output scale in 1/120 steps, the unit of `wp_fractional_scale_v1`.
pub const MIN_SCALE_UNITS: u16 = 120;
/// Largest output scale in 1/120 steps.
pub const MAX_SCALE_UNITS: u16 = 360;

/// Pixels an overscan of `overscan` percent removes from each edge of a `side` pixels long.
pub fn overscan_inset(side: u32, overscan: u8) -> u32 {
    u32::try_from(u64::from(side) * u64::from(overscan) / 100).unwrap_or(0)
}

/// The pixels a `width` x `height` mode draws the desktop in: the mode less the overscan inset
/// on every edge, before rotation.
pub fn drawn_size(width: u32, height: u32, overscan: u8) -> (u32, u32) {
    let side = |side: u32| side.saturating_sub(overscan_inset(side, overscan).saturating_mul(2));
    (side(width), side(height))
}

/// Whether `units`/120 divides a `width` x `height` area into whole logical pixels.
pub fn scale_fits(width: u32, height: u32, units: u16) -> bool {
    let units = u64::from(units);
    units != 0
        && (u64::from(width) * 120).is_multiple_of(units)
        && (u64::from(height) * 120).is_multiple_of(units)
}

/// Scales in 1/120 steps, from [`MIN_SCALE_UNITS`] to [`MAX_SCALE_UNITS`], that divide a
/// `width` x `height` area into whole logical pixels, in ascending order.
///
/// A 1920x1080 area offers 1, 1.2, 1.25, 4/3, 1.5, 1.6, 5/3, 1.875, 2, 2.4, 2.5, 8/3 and 3.
pub fn fitting_scales(width: u32, height: u32) -> Vec<u16> {
    (MIN_SCALE_UNITS..=MAX_SCALE_UNITS)
        .filter(|units| scale_fits(width, height, *units))
        .collect()
}

/// Every connected output, in natural connector order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outputs {
    /// Matches `Expected::topology_epoch`; it changes on hotplug and on every output change.
    pub topology_epoch: u64,
    /// Connected outputs, enabled or not.
    pub outputs: Vec<OutputDescription>,
}

/// Stable identity of a physical output, as stored in `outputs.rules[].identity`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Identity {
    /// Connector name, such as `DP-1`.
    pub connector: String,
    /// EDID manufacturer name.
    pub make: Option<String>,
    /// EDID product name or model.
    pub model: Option<String>,
    /// EDID serial number.
    pub serial: Option<String>,
}

/// One connected output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputDescription {
    /// Identity used by `outputs.rules` and `outputs.primary`.
    pub identity: Identity,
    /// `Snapshot.outputs[].id` while the output is enabled.
    pub session_output: Option<u32>,
    /// Human-readable name: EDID product name, else make and model, else the connector.
    pub label: String,
    /// Physical size in millimetres when the EDID reports one.
    pub physical_mm: Option<[u32; 2]>,
    /// Whether this is the primary output, which sits at the desktop origin.
    pub primary: bool,
    /// Modes the output offers, at most [`MAX_MODES`].
    pub modes: Vec<ModeDescription>,
    /// Settings in effect now.
    pub current: OutputSettings,
    /// Which settings can change and how.
    pub supports: OutputSupport,
}

/// One display mode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModeDescription {
    /// Value for `outputs.rules[].mode`.
    pub id: String,
    /// Width in physical pixels.
    pub width: u32,
    /// Height in physical pixels.
    pub height: u32,
    /// Refresh rate in millihertz.
    pub refresh_mhz: u32,
    /// The mode the output prefers.
    pub preferred: bool,
    /// Interlaced scanout.
    pub interlaced: bool,
}

/// Settings of one output, matching the fields of an `outputs.rules` entry.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputSettings {
    /// The output shows part of the desktop.
    pub enabled: bool,
    /// Mode id from [`OutputDescription::modes`]; `None` follows `outputs.policy`.
    pub mode: Option<String>,
    /// Top-left corner in logical desktop coordinates.
    pub position: [i32; 2],
    /// Logical scale factor.
    pub scale: f64,
    /// Rotation applied to the output's content.
    pub transform: Transform,
    /// Inset on every edge as a percentage of the mode size, 0 to [`OutputSupport::overscan_max`].
    pub overscan: u8,
    /// Variable refresh rate.
    pub vrr: bool,
    /// High dynamic range output.
    pub hdr: bool,
    /// Absolute path of the ICC profile in use.
    pub color_profile: Option<String>,
}

/// Content rotation, counter-clockwise as in `wl_output.transform`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transform {
    /// Upright.
    #[default]
    Normal,
    /// Rotated 90 degrees.
    #[serde(rename = "90")]
    Rotate90,
    /// Upside down.
    #[serde(rename = "180")]
    Rotate180,
    /// Rotated 270 degrees.
    #[serde(rename = "270")]
    Rotate270,
}

/// How a setting can change.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Support {
    /// Applies at once.
    Live,
    /// Applies in a trial that reverts unless the user confirms it on the compositor's card.
    Confirm,
    /// Cannot change on this output.
    Unsupported {
        /// Explanation for a settings UI, such as "This display doesn't support HDR".
        reason: String,
    },
}

/// Per-setting support for one output.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutputSupport {
    /// Enabling or disabling the output.
    pub enable: Support,
    /// Resolution and refresh rate.
    pub mode: Support,
    /// Position and primary.
    pub position: Support,
    /// Scale factor; [`fitting_scales`] of the mode's drawn area lists the accepted values.
    pub scale: Support,
    /// Rotation.
    pub transform: Support,
    /// Overscan inset.
    pub overscan: Support,
    /// Largest overscan percentage.
    pub overscan_max: u8,
    /// Variable refresh rate.
    pub vrr: Support,
    /// High dynamic range.
    pub hdr: Support,
    /// ICC colour profile.
    pub color_profile: Support,
    /// Installed profiles the output can use, at most [`MAX_COLOR_PROFILES`].
    pub color_profiles: Vec<ColorProfile>,
}

/// An installed ICC profile.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ColorProfile {
    /// Absolute path, the value for `outputs.rules[].color_profile`.
    pub path: String,
    /// Profile description, else the file name.
    pub name: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fitting_scales_leave_whole_logical_pixels() {
        let to_units = |scales: &[f64]| -> Vec<u16> {
            scales
                .iter()
                .map(|scale| u16::try_from((scale * 120.0).round() as i64).expect("small"))
                .collect()
        };
        assert_eq!(
            fitting_scales(1920, 1080),
            to_units(&[
                1.0,
                1.2,
                1.25,
                4.0 / 3.0,
                1.5,
                1.6,
                5.0 / 3.0,
                1.875,
                2.0,
                2.4,
                2.5,
                8.0 / 3.0,
                3.0
            ])
        );
        let qhd = fitting_scales(2560, 1440);
        assert!(qhd.contains(&150) && qhd.contains(&160) && qhd.contains(&240));
        assert!(!qhd.contains(&180), "2560 / 1.5 is not whole");
        assert!(!scale_fits(1920, 1080, 156), "1.3 leaves fractions");
        assert!(!scale_fits(1920, 1080, 0));
    }

    #[test]
    fn transforms_use_config_names() {
        let names: Vec<String> = [
            Transform::Normal,
            Transform::Rotate90,
            Transform::Rotate180,
            Transform::Rotate270,
        ]
        .iter()
        .map(|transform| serde_json::to_string(transform).expect("serializes"))
        .collect();
        assert_eq!(names, ["\"normal\"", "\"90\"", "\"180\"", "\"270\""]);
    }

    #[test]
    fn unsupported_carries_its_reason() {
        let support = Support::Unsupported {
            reason: "This display doesn't support HDR".into(),
        };
        let json = serde_json::to_string(&support).expect("serializes");
        assert_eq!(
            json,
            r#"{"kind":"unsupported","reason":"This display doesn't support HDR"}"#
        );
        assert_eq!(
            serde_json::from_str::<Support>(&json).expect("parses"),
            support
        );
    }
}
