//! Native mode policy preserves each connector's preferred resolution and scan type.
use smithay::{
    output::Mode,
    reexports::drm::control::{Mode as DrmMode, ModeFlags, ModeTypeFlags},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ModeSelection {
    Preferred,
    MaxRefreshRate,
}

impl ModeSelection {
    pub(crate) fn select(self, modes: &[DrmMode]) -> Option<DrmMode> {
        let preferred = modes
            .iter()
            .find(|mode| mode.mode_type().contains(ModeTypeFlags::PREFERRED))
            .or_else(|| modes.first())
            .copied()?;
        if self == Self::Preferred {
            return Some(preferred);
        }
        let scan_flags = ModeFlags::INTERLACE | ModeFlags::DBLSCAN;
        // `max_by_key` returns the last maximum; reversed, that is the first of the entries a
        // television lists per picture aspect ratio, which the output plan selects too.
        modes
            .iter()
            .rev()
            .filter(|mode| {
                mode.size() == preferred.size()
                    && mode.flags() & scan_flags == preferred.flags() & scan_flags
            })
            .max_by_key(|mode| (Mode::from(**mode).refresh, **mode == preferred))
            .copied()
    }
}

#[cfg(test)]
mod tests {
    use super::{DrmMode, ModeFlags, ModeSelection, ModeTypeFlags};

    fn mode(size: (u16, u16), refresh_millihertz: u32, preferred: bool) -> DrmMode {
        DrmMode::from(drm_ffi::drm_mode_modeinfo {
            clock: refresh_millihertz,
            hdisplay: size.0,
            vdisplay: size.1,
            htotal: 1000,
            vtotal: 1000,
            type_: if preferred {
                ModeTypeFlags::PREFERRED.bits()
            } else {
                0
            },
            ..Default::default()
        })
    }

    #[test]
    fn monitors_select_their_own_maximum_at_the_preferred_resolution() {
        let first = [
            mode((1920, 1080), 60_000, true),
            mode((1280, 720), 240_000, false),
            mode((1920, 1080), 144_000, false),
            mode((1920, 1080), 120_000, false),
        ];
        let second = [
            mode((2560, 1440), 60_000, true),
            mode((2560, 1440), 75_000, false),
            mode((1920, 1080), 165_000, false),
        ];
        assert_eq!(
            ModeSelection::MaxRefreshRate.select(&first),
            first.get(2).copied()
        );
        assert_eq!(
            ModeSelection::MaxRefreshRate.select(&second),
            second.get(1).copied()
        );
        assert_eq!(
            ModeSelection::Preferred.select(&first),
            first.first().copied()
        );
        assert_eq!(
            ModeSelection::Preferred.select(&second),
            second.first().copied()
        );
    }

    #[test]
    fn fractional_refresh_rates_are_compared_using_mode_timings() {
        let modes = [
            mode((1920, 1080), 59_940, true),
            mode((1920, 1080), 60_000, false),
        ];
        assert_eq!(
            ModeSelection::MaxRefreshRate.select(&modes),
            modes.get(1).copied()
        );
    }

    #[test]
    fn preferred_mode_wins_equal_refresh_rates_regardless_of_list_position() {
        let modes = [
            mode((2560, 1440), 60_000, false),
            mode((2560, 1440), 60_000, true),
            mode((1920, 1080), 144_000, false),
        ];
        assert_eq!(
            ModeSelection::Preferred.select(&modes),
            modes.get(1).copied()
        );
        assert_eq!(
            ModeSelection::MaxRefreshRate.select(&modes),
            modes.get(1).copied()
        );
    }

    #[test]
    fn the_first_of_the_entries_a_mode_is_listed_as_is_selected() {
        let first = mode((1920, 1080), 120_000, false);
        // Picture aspect ratio 16:9, which `ModeFlags` doesn't know about.
        let mut repeated = drm_ffi::drm_mode_modeinfo::from(first);
        repeated.flags = 2 << 19;
        let modes = [
            mode((1920, 1080), 60_000, true),
            first,
            DrmMode::from(repeated),
        ];
        assert_eq!(ModeSelection::MaxRefreshRate.select(&modes), Some(first));
    }

    #[test]
    fn max_refresh_preserves_the_preferred_scan_type() {
        let preferred = mode((1920, 1080), 60_000, true);
        let mut interlaced = drm_ffi::drm_mode_modeinfo::from(preferred);
        interlaced.flags = ModeFlags::INTERLACE.bits();
        let mut doublescan = interlaced;
        doublescan.flags = ModeFlags::DBLSCAN.bits();
        doublescan.clock = 240_000;
        let modes = [
            preferred,
            DrmMode::from(interlaced),
            DrmMode::from(doublescan),
        ];
        assert_eq!(
            ModeSelection::MaxRefreshRate.select(&modes),
            Some(preferred)
        );
    }

    #[test]
    fn missing_preferred_mode_uses_the_first_modes_resolution() {
        let modes = [
            mode((1920, 1080), 60_000, false),
            mode((1920, 1080), 120_000, false),
            mode((1280, 720), 240_000, false),
        ];
        assert_eq!(
            ModeSelection::Preferred.select(&modes),
            modes.first().copied()
        );
        assert_eq!(
            ModeSelection::MaxRefreshRate.select(&modes),
            modes.get(1).copied()
        );
        assert_eq!(ModeSelection::MaxRefreshRate.select(&[]), None);
        assert_eq!(ModeSelection::Preferred.select(&[]), None);
    }
}
