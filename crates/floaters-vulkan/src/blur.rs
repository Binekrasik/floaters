//! Validated, bounded backdrop filtering parameters shared by both GPU composition paths.
use crate::Error;

/// A separable five-tap Gaussian filter with color adjustment after its final pass.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BlurSettings {
    pub(crate) size: f32,
    pub(crate) passes: u32,
    pub(crate) saturation: f32,
    pub(crate) contrast: f32,
    pub(crate) color_bias: [f32; 3],
}
impl BlurSettings {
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
}
