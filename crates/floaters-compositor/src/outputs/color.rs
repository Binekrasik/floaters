//! ICC colour profiles: the installed ones a settings app can offer, and the gamma ramp a
//! profile's calibration curves (`vcgt`) put on a CRTC.
//!
//! Floaters doesn't convert colours between colour spaces. A profile changes what the display
//! shows only through its `vcgt` tag, the same calibration colord loads on other desktops.
use floaters_ipc::outputs::{ColorProfile, MAX_COLOR_PROFILES};
use lcms2::{Profile, Tag, TagSignature, ToneCurveRef};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Largest profile file Floaters reads.
pub(crate) const MAX_PROFILE_BYTES: u64 = 4 * 1024 * 1024;
/// How long a directory scan stays fresh.
const SCAN_LIFETIME: Duration = Duration::from_secs(5);
/// Most directory entries looked at in one scan, so a huge directory can't stall the event loop.
const MAX_ENTRIES: usize = 4096;

/// One gamma table per channel, each with the CRTC's gamma size entries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Ramp {
    pub(crate) red: Vec<u16>,
    pub(crate) green: Vec<u16>,
    pub(crate) blue: Vec<u16>,
}

impl Ramp {
    /// The linear ramp, which leaves colours unchanged.
    pub(crate) fn identity(size: usize) -> Self {
        let channel: Vec<u16> = (0..size).map(|index| level(index, size, |x| x)).collect();
        Self {
            red: channel.clone(),
            green: channel.clone(),
            blue: channel,
        }
    }
}

/// The value at `index` of a `size`-entry table for a curve mapping 0..=1 onto 0..=1.
fn level(index: usize, size: usize, curve: impl Fn(f64) -> f64) -> u16 {
    #[expect(
        clippy::cast_precision_loss,
        reason = "gamma tables have at most a few thousand entries"
    )]
    let x = if size > 1 {
        index as f64 / (size - 1) as f64
    } else {
        0.0
    };
    let y = curve(x);
    let y = if y.is_finite() { y.clamp(0.0, 1.0) } else { x };
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the value is clamped to 0..=65535 first"
    )]
    let value = (y * 65535.0).round() as u16;
    value
}

/// Reads a profile file, at most [`MAX_PROFILE_BYTES`].
fn read_profile(path: &Path) -> Result<Profile, String> {
    let file = std::fs::File::open(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let mut bytes = Vec::new();
    file.take(MAX_PROFILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_PROFILE_BYTES {
        return Err(format!("{} is larger than 4 MiB", path.display()));
    }
    Profile::new_icc(&bytes).map_err(|error| format!("{}: {error}", path.display()))
}

/// The gamma ramp of the profile at `path` for a CRTC with `size` gamma entries, or the
/// identity ramp when the profile has no calibration curves.
///
/// # Errors
/// The file can't be read or isn't an ICC profile.
pub(crate) fn ramp(path: &Path, size: usize) -> Result<Ramp, String> {
    Ok(profile_ramp(&read_profile(path)?, size))
}

fn profile_ramp(profile: &Profile, size: usize) -> Ramp {
    match profile.read_tag(TagSignature::VcgtTag) {
        Tag::VcgtCurves(curves) => curves_ramp(curves, size),
        _ => Ramp::identity(size),
    }
}

fn curves_ramp(curves: [&ToneCurveRef; 3], size: usize) -> Ramp {
    let channel = |curve: &ToneCurveRef| -> Vec<u16> {
        (0..size)
            .map(|index| {
                level(index, size, |x| {
                    #[expect(
                        clippy::cast_possible_truncation,
                        reason = "lcms2 evaluates curves in f32"
                    )]
                    let x = x as f32;
                    f64::from(curve.eval(x))
                })
            })
            .collect()
    };
    Ramp {
        red: channel(curves[0]),
        green: channel(curves[1]),
        blue: channel(curves[2]),
    }
}

/// Directories searched for profiles, most specific first.
fn profile_directories() -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if let Some(data) = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/share")))
    {
        directories.push(data.join("icc"));
    }
    directories.push(PathBuf::from("/usr/local/share/color/icc"));
    directories.push(PathBuf::from("/usr/share/color/icc"));
    directories
}

/// Profiles in `directories` and their immediate subdirectories, sorted by name.
fn scan(directories: &[PathBuf]) -> Vec<ColorProfile> {
    let mut files = Vec::new();
    let mut seen = 0;
    let mut pending: Vec<(PathBuf, u8)> = directories.iter().map(|d| (d.clone(), 0)).collect();
    while let Some((directory, depth)) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue;
        };
        for entry in entries.flatten() {
            seen += 1;
            if seen > MAX_ENTRIES {
                break;
            }
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() && depth == 0 {
                pending.push((path, 1));
            } else if kind.is_file()
                && path.extension().is_some_and(|extension| {
                    extension.eq_ignore_ascii_case("icc") || extension.eq_ignore_ascii_case("icm")
                })
            {
                files.push(path);
            }
        }
    }
    files.sort();
    files.dedup();
    let mut profiles: Vec<ColorProfile> = files
        .into_iter()
        .filter_map(|path| {
            let profile = read_profile(&path).ok()?;
            let file_name = path.file_name()?.to_string_lossy().into_owned();
            let name = profile
                .info(lcms2::InfoType::Description, lcms2::Locale::none())
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or(file_name);
            Some(ColorProfile {
                path: path.to_str()?.to_owned(),
                name,
            })
        })
        .collect();
    profiles.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.path.cmp(&b.path)));
    profiles.truncate(MAX_COLOR_PROFILES);
    profiles
}

struct InstalledCache {
    scanned: Option<Instant>,
    profiles: Vec<ColorProfile>,
    scanning: bool,
}

static INSTALLED: Mutex<InstalledCache> = Mutex::new(InstalledCache {
    scanned: None,
    profiles: Vec::new(),
    scanning: false,
});

/// Installed profiles, populated once on first call and refreshed asynchronously off the
/// compositor main thread at most every [`SCAN_LIFETIME`] so disk I/O and `lcms2` parsing never
/// stall frame pacing.
pub(crate) fn installed() -> Vec<ColorProfile> {
    let Ok(mut cache) = INSTALLED.lock() else {
        return Vec::new();
    };
    let Some(scanned) = cache.scanned else {
        let profiles = scan(&profile_directories());
        cache.profiles.clone_from(&profiles);
        cache.scanned = Some(Instant::now());
        return profiles;
    };
    if scanned.elapsed() >= SCAN_LIFETIME && !cache.scanning {
        cache.scanning = true;
        let directories = profile_directories();
        let spawned = std::thread::Builder::new()
            .name(String::from("floaters-icc-scan"))
            .spawn(move || {
                let profiles = scan(&directories);
                if let Ok(mut cache) = INSTALLED.lock() {
                    cache.profiles = profiles;
                    cache.scanned = Some(Instant::now());
                    cache.scanning = false;
                }
            });
        if spawned.is_err() {
            cache.scanning = false;
        }
    }
    cache.profiles.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lcms2::ToneCurve;

    fn profile_with_gamma(gamma: f64) -> Vec<u8> {
        let mut profile = Profile::new_srgb();
        let curve = ToneCurve::new(gamma);
        assert!(profile.write_tag(
            TagSignature::VcgtTag,
            Tag::VcgtCurves([&curve, &curve, &curve])
        ));
        profile.icc().expect("serializes")
    }

    #[test]
    fn identity_spans_the_full_range() {
        let ramp = Ramp::identity(256);
        assert_eq!(ramp.red.first(), Some(&0));
        assert_eq!(ramp.red.last(), Some(&65535));
        assert_eq!(ramp.red[128], 32896);
        assert_eq!(ramp.red, ramp.blue);
    }

    #[test]
    fn calibration_curves_become_the_ramp() {
        let profile = Profile::new_icc(&profile_with_gamma(2.0)).expect("parses");
        let ramp = profile_ramp(&profile, 1024);
        let middle = f64::from(ramp.green[512]) / 65535.0;
        let expected = (512.0_f64 / 1023.0).powi(2);
        assert!((middle - expected).abs() < 0.002, "{middle} vs {expected}");
        assert_eq!(ramp.red.last(), Some(&65535));
    }

    #[test]
    fn profiles_without_calibration_leave_colours_alone() {
        let profile = Profile::new_srgb();
        assert_eq!(profile_ramp(&profile, 64), Ramp::identity(64));
    }

    #[test]
    fn scans_list_profiles_by_description_and_skip_junk() {
        let directory =
            std::env::temp_dir().join(format!("floaters-icc-test-{}", std::process::id()));
        let nested = directory.join("vendor");
        std::fs::create_dir_all(&nested).expect("creates");
        std::fs::write(nested.join("calibrated.icc"), profile_with_gamma(2.2)).expect("writes");
        std::fs::write(directory.join("broken.icm"), b"not a profile").expect("writes");
        std::fs::write(directory.join("notes.txt"), b"ignored").expect("writes");
        let profiles = scan(std::slice::from_ref(&directory));
        std::fs::remove_dir_all(&directory).expect("cleans up");
        assert_eq!(profiles.len(), 1, "{profiles:?}");
        assert!(profiles[0].path.ends_with("vendor/calibrated.icc"));
        assert_ne!(profiles[0].name, "");
    }

    #[test]
    fn oversized_files_are_refused() {
        let path =
            std::env::temp_dir().join(format!("floaters-icc-big-{}.icc", std::process::id()));
        let file = std::fs::File::create(&path).expect("creates");
        file.set_len(MAX_PROFILE_BYTES + 1).expect("grows");
        let result = ramp(&path, 16);
        std::fs::remove_file(&path).expect("cleans up");
        assert!(result.is_err());
    }
}
