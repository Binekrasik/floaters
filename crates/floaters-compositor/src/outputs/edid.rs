//! Monitor identity and capabilities from EDID and DRM connector properties.
//!
//! EDID bytes come from the monitor, so they are untrusted: blobs over [`MAX_EDID`] are ignored
//! and every string is bounded and stripped of control characters before it reaches identities
//! or labels.
use smithay::reexports::drm::control::{Device as ControlDevice, connector};

/// Largest EDID accepted: 256 blocks of 128 bytes.
pub(crate) const MAX_EDID: usize = 32_768;
/// Longest identity string kept, matching the schema's identity bound.
const MAX_NAME: usize = 128;

/// What an EDID says about a monitor.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Edid {
    pub(crate) make: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) serial: Option<String>,
    /// Image size in millimetres.
    pub(crate) physical_mm: Option<[u32; 2]>,
    /// Vertical refresh range from the range limits descriptor, in Hz.
    pub(crate) refresh_range: Option<(u32, u32)>,
    /// The monitor accepts an HDR transfer function (PQ, HLG or traditional HDR gamma).
    pub(crate) hdr: bool,
}

fn clean(text: Option<String>) -> Option<String> {
    let text: String = text?
        .chars()
        .filter(|character| !character.is_control())
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_NAME)
        .collect();
    (!text.is_empty()).then_some(text)
}

impl Edid {
    /// Parses an EDID blob. `None` for oversized or unparseable data.
    pub(crate) fn parse(bytes: &[u8]) -> Option<Self> {
        if bytes.is_empty() || bytes.len() > MAX_EDID {
            return None;
        }
        let info = libdisplay_info::info::Info::parse_edid(bytes).ok()?;
        let mut edid = Self {
            make: clean(info.make()),
            model: clean(info.model()),
            serial: clean(info.serial()),
            ..Self::default()
        };
        let hdr = info.hdr_static_metadata();
        edid.hdr = hdr.pq || hdr.hlg || hdr.traditional_hdr;
        if let Some(base) = info.edid() {
            let size = base.screen_size();
            edid.physical_mm = size
                .width_cm
                .zip(size.height_cm)
                .and_then(|(width, height)| {
                    Some([
                        u32::try_from(width).ok()?.checked_mul(10)?,
                        u32::try_from(height).ok()?.checked_mul(10)?,
                    ])
                })
                .filter(|[width, height]| *width > 0 && *height > 0);
            edid.refresh_range = base
                .display_descriptors()
                .iter()
                .find_map(libdisplay_info::edid::DisplayDescriptorRef::range_limits)
                .and_then(|limits| {
                    Some((
                        u32::try_from(limits.min_vert_rate_hz).ok()?,
                        u32::try_from(limits.max_vert_rate_hz).ok()?,
                    ))
                })
                .filter(|(min, max)| *min > 0 && min < max);
        }
        Some(edid)
    }

    /// The product name, else the manufacturer, for a settings UI.
    pub(crate) fn label(&self) -> Option<String> {
        self.model.clone().or_else(|| self.make.clone())
    }
}

/// A connector's EDID and the display properties the kernel exposes on it.
#[expect(
    clippy::struct_excessive_bools,
    reason = "Each flag records whether the kernel exposes one independent property"
)]
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct ConnectorInfo {
    pub(crate) edid: Option<Edid>,
    /// `vrr_capable` is set: the monitor and driver can do variable refresh.
    pub(crate) vrr_capable: bool,
    /// The connector has a `max bpc` property.
    pub(crate) max_bpc: bool,
    /// The connector has a `Colorspace` property.
    pub(crate) colorspace: bool,
    /// The connector has an `HDR_OUTPUT_METADATA` property.
    pub(crate) hdr_metadata: bool,
}

impl ConnectorInfo {
    /// Reads the EDID blob and display properties of `connector`. Read errors leave fields at
    /// their defaults; nothing here changes device state.
    pub(crate) fn read(device: &impl ControlDevice, connector: connector::Handle) -> Self {
        let mut info = Self::default();
        let Ok(properties) = device.get_properties(connector) else {
            return info;
        };
        for (handle, value) in &properties {
            let Ok(property) = device.get_property(*handle) else {
                continue;
            };
            match property.name().to_bytes() {
                b"EDID" if *value != 0 => {
                    info.edid = device
                        .get_property_blob(*value)
                        .ok()
                        .and_then(|bytes| Edid::parse(&bytes));
                }
                b"vrr_capable" => info.vrr_capable = *value == 1,
                b"max bpc" => info.max_bpc = true,
                b"Colorspace" => info.colorspace = true,
                b"HDR_OUTPUT_METADATA" => info.hdr_metadata = true,
                _ => {}
            }
        }
        info
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A one-block EDID 1.4 for "MSI G2712", serial "SN12345", 600x340 mm, 48-165 Hz.
    fn msi_edid() -> Vec<u8> {
        let mut edid = vec![0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00];
        // "MSI" as three 5-bit letters, product 0x3FA1, numeric serial 1, week 10 of 2024.
        edid.extend([0x36, 0x69, 0xA1, 0x3F, 1, 0, 0, 0, 10, 34, 1, 4]);
        // Digital 8 bpc DisplayPort, 60x34 cm, gamma 2.2, RGB with preferred timing.
        edid.extend([0xA5, 60, 34, 120, 0x3A]);
        edid.extend([0xEE, 0x91, 0xA3, 0x54, 0x4C, 0x99, 0x26, 0x0F, 0x50, 0x54]);
        edid.extend([0x00, 0x00, 0x00]);
        edid.extend([0x01; 16]);
        // 1920x1080 at 60 Hz preferred timing.
        edid.extend([
            0x02, 0x3A, 0x80, 0x18, 0x71, 0x38, 0x2D, 0x40, 0x58, 0x2C, 0x45, 0x00, 0x58, 0x54,
            0x21, 0x00, 0x00, 0x1E,
        ]);
        // Range limits: 48-165 Hz vertical, 30-255 kHz horizontal, 600 MHz.
        edid.extend([
            0x00, 0x00, 0x00, 0xFD, 0x00, 48, 165, 30, 255, 60, 0x01, 0x0A, 0x20, 0x20, 0x20, 0x20,
            0x20, 0x20,
        ]);
        let text = |tag: u8, value: &[u8]| {
            let mut descriptor = vec![0x00, 0x00, 0x00, tag, 0x00];
            descriptor.extend(value);
            descriptor.push(0x0A);
            descriptor.resize(18, 0x20);
            descriptor
        };
        edid.extend(text(0xFC, b"G2712"));
        edid.extend(text(0xFF, b"SN12345"));
        edid.push(0);
        let sum = edid.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        edid.push(0u8.wrapping_sub(sum));
        assert_eq!(edid.len(), 128);
        edid
    }

    #[test]
    fn edid_identity_size_and_refresh_range() {
        let edid = Edid::parse(&msi_edid()).expect("valid EDID parses");
        assert!(edid.make.is_some(), "{edid:?}");
        assert_eq!(edid.model.as_deref(), Some("G2712"));
        assert_eq!(edid.serial.as_deref(), Some("SN12345"));
        assert_eq!(edid.physical_mm, Some([600, 340]));
        assert_eq!(edid.refresh_range, Some((48, 165)));
        assert!(!edid.hdr);
        assert_eq!(edid.label().as_deref(), Some("G2712"));
    }

    #[test]
    fn hostile_edid_bytes_are_ignored_or_bounded() {
        assert_eq!(Edid::parse(&[]), None);
        assert_eq!(Edid::parse(&vec![0; MAX_EDID + 1]), None);
        assert_eq!(Edid::parse(&[0xFF; 128]), None);
        let mut truncated = msi_edid();
        truncated.truncate(100);
        assert_eq!(Edid::parse(&truncated), None);
        assert_eq!(clean(Some("\u{7}  Name\n".into())), Some("Name".into()));
        assert_eq!(
            clean(Some("x".repeat(500))).map(|s| s.len()),
            Some(MAX_NAME)
        );
        assert_eq!(clean(Some(" \n".into())), None);
    }
}
