//! Validated, bounded backdrop filtering parameters shared by both GPU composition paths.
use crate::Error;

/// Backdrop regions accepted per frame. One more fails the frame with
/// [`Error::CommandCapacity`], however little of the output it repaints.
pub const MAX_BACKDROPS: usize = 64;

/// A Gaussian backdrop filter with color adjustment after filtering.
///
/// The configured `size` and `passes` describe the strength of `passes` repeated
/// [1, 4, 6, 4, 1] / 16 passes with taps `size / 2` pixels apart, a Gaussian with
/// sigma = `size / 2 * sqrt(passes)` physical pixels. The GPU computes that Gaussian on
/// a downsampled copy of the backdrop; see [`Self::reach`] for the pixels it reads.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlurSettings {
    pub(crate) size: f32,
    pub(crate) passes: u32,
    pub(crate) saturation: f32,
    pub(crate) contrast: f32,
    pub(crate) color_bias: [f32; 3],
}

/// How the GPU realises one [`BlurSettings`]: box-downsample by `factor` on a grid aligned
/// to multiples of `factor` target pixels, a separable Gaussian with standard deviation
/// `deviation` and `radius` taps per side on that grid, then a bilinear upsample.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Plan {
    /// Downsampling factor, a power of two in 1..=16.
    pub(crate) factor: u32,
    /// Gaussian taps on each side of the center, in downsampled texels, 1..=12.
    pub(crate) radius: u32,
    /// Gaussian standard deviation in downsampled texels, below 4.
    pub(crate) deviation: f32,
}

impl Plan {
    /// Weight of the tap `k` texels from the center: `exp(-k² / (2 deviation²))`, divided
    /// by the sum over `-radius..=radius` so the weights add up to one.
    pub(crate) fn weight(&self, k: u32) -> f32 {
        let falloff = |k: u32| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "tap offsets are at most 12, exact in f32"
            )]
            let k = k as f32;
            (-k * k / (2.0 * self.deviation * self.deviation)).exp()
        };
        let total: f32 = 1.0 + 2.0 * (1..=self.radius).map(falloff).sum::<f32>();
        falloff(k) / total
    }
}

impl BlurSettings {
    /// Returns these settings scaled by `strength` in 0 to 1, blending radius toward 1 px and
    /// color adjustments toward neutral.
    #[must_use]
    pub fn at_strength(self, strength: f32) -> Self {
        let strength = strength.clamp(0.0, 1.0);
        Self {
            size: (self.size * strength).max(1.0),
            saturation: 1.0 + (self.saturation - 1.0) * strength,
            contrast: 1.0 + (self.contrast - 1.0) * strength,
            color_bias: self.color_bias.map(|bias| bias * strength),
            ..self
        }
    }

    /// Validates a radius of 1..=32 physical pixels per pass, 1..=8 passes,
    /// saturation and contrast in 0..=2, and additive RGB bias in -1..=1.
    /// All floating-point values must be finite. Neutral color controls are 1, 1, [0; 3].
    ///
    /// # Errors
    /// Returns [`Error::Invalid`] for nonfinite or out-of-range parameters.
    pub fn new(
        size: f32,
        passes: u32,
        saturation: f32,
        contrast: f32,
        color_bias: [f32; 3],
    ) -> Result<Self, Error> {
        if !size.is_finite()
            || !(1.0..=32.0).contains(&size)
            || !(1..=8).contains(&passes)
            || [saturation, contrast]
                .into_iter()
                .any(|v| !v.is_finite() || !(0.0..=2.0).contains(&v))
            || color_bias
                .into_iter()
                .any(|v| !v.is_finite() || !(-1.0..=1.0).contains(&v))
        {
            return Err(Error::Invalid("blur parameters outside supported range"));
        }
        Ok(Self {
            size,
            passes,
            saturation,
            contrast,
            color_bias,
        })
    }

    /// Margin in physical pixels around a backdrop region that the filter reads; it is
    /// exact for the filter the GPU runs.
    ///
    /// A region pixel depends on target pixels at most `reach()` away along each axis,
    /// so the filter reads the region expanded by this margin, clipped to the target.
    /// With sigma = `size / 2 * sqrt(passes)`, the filter downsamples by the largest
    /// factor `f` in 1, 2, 4, 8, 16 with sigma >= 2f, and runs a Gaussian with `r` =
    /// ceil(3 sigma') taps per side on that grid, where sigma' = sqrt(sigma² - (f² - 1) / 4) / f.
    /// The reach is `r` when `f` is 1 and (r + 1.5) f - 1 otherwise: 37 pixels for the
    /// compositor's default size 12 with 3 passes, and at most 167 pixels (size 32, 8 passes).
    pub fn reach(&self) -> u32 {
        let plan = self.plan();
        if plan.factor == 1 {
            plan.radius
        } else {
            (2 * plan.radius + 3) * plan.factor / 2 - 1
        }
    }

    /// The downsampling factor and Gaussian for these settings, as [`Self::reach`] describes.
    pub(crate) fn plan(&self) -> Plan {
        #[expect(
            clippy::cast_precision_loss,
            reason = "validated pass counts are at most 8, exact in f32"
        )]
        let sigma = self.size / 2.0 * (self.passes as f32).sqrt();
        let factor = [16_u32, 8, 4, 2]
            .into_iter()
            .find(|&factor| sigma >= f32::from(u8::try_from(2 * factor).expect("small factor")))
            .unwrap_or(1);
        let f = f32::from(u8::try_from(factor).expect("small factor"));
        // Box downsampling adds (f² - 1) / 12 and the bilinear upsample (f² - 1) / 6 to the
        // variance in target pixels, so the Gaussian supplies only the remainder.
        let deviation = (sigma * sigma - (f * f - 1.0) / 4.0).sqrt() / f;
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "sigma >= 2f bounds the deviation to 0.5..4, so the radius is 2..=12"
        )]
        let radius = (3.0 * deviation).ceil() as u32;
        Plan {
            factor,
            radius,
            deviation,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings(size: f32, passes: u32) -> BlurSettings {
        BlurSettings::new(size, passes, 1.0, 1.0, [0.0; 3]).expect("valid settings")
    }

    #[test]
    fn plans_cover_the_configurable_range_within_the_shader_limits() {
        for passes in 1..=8 {
            for step in 0..=62 {
                #[expect(clippy::cast_precision_loss, reason = "small step count")]
                let size = 1.0 + step as f32 * 0.5;
                let plan = settings(size, passes).plan();
                assert!(plan.factor.is_power_of_two() && plan.factor <= 16);
                assert!(
                    (1..=12).contains(&plan.radius),
                    "{size} x {passes}: {plan:?}"
                );
                assert!(plan.deviation > 0.0 && plan.deviation < 4.0);
                let total =
                    plan.weight(0) + 2.0 * (1..=plan.radius).map(|k| plan.weight(k)).sum::<f32>();
                assert!((total - 1.0).abs() < 1e-5);
            }
        }
    }

    #[test]
    fn total_variance_matches_the_configured_passes() {
        for (size, passes) in [(1.0, 1), (4.0, 2), (8.0, 3), (13.0, 5), (32.0, 8)] {
            let plan = settings(size, passes).plan();
            #[expect(clippy::cast_precision_loss, reason = "small integers")]
            let (f, n) = (plan.factor as f32, passes as f32);
            let variance = (plan.deviation * f).powi(2) + (f * f - 1.0) / 4.0;
            let expected = (size / 2.0).powi(2) * n;
            assert!(
                (variance - expected).abs() / expected < 1e-4,
                "{size} x {passes}"
            );
        }
    }

    #[test]
    fn reach_follows_the_plan() {
        assert_eq!(settings(8.0, 3).plan().factor, 2);
        assert_eq!(settings(8.0, 3).reach(), 24);
        assert_eq!(settings(12.0, 3).reach(), 37);
        assert_eq!(settings(1.0, 1).plan().factor, 1);
        assert_eq!(settings(1.0, 1).reach(), 2);
        assert_eq!(settings(32.0, 8).plan().factor, 16);
        assert_eq!(settings(32.0, 8).reach(), 167);
    }
}
