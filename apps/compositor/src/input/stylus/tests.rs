use super::*;
use crate::input::stylus::dot::stylus_dot_pixels;
use std::time::Duration;

fn opaque_pixel_count(step: usize) -> usize {
    stylus_dot_pixels(step)
        .as_chunks::<4>()
        .0
        .iter()
        .filter(|pixel| (u32::from_ne_bytes(**pixel) >> 24) > 32)
        .count()
}

#[test]
fn stylus_dot_compresses_monotonically_from_hover_to_press() {
    let hover = opaque_pixel_count(0);
    let mid = opaque_pixel_count(4);
    let compressed = opaque_pixel_count(8);
    assert!(
        hover > mid && mid > compressed,
        "{hover} > {mid} > {compressed}"
    );
    assert!(compressed >= 30, "compressed dot remains clearly visible");
}

#[test]
fn barrel_buttons_press_secondary_and_middle_pointer_buttons() {
    assert_eq!(pointer_button(0x14b), Some(0x111));
    assert_eq!(pointer_button(0x14c), Some(0x112));
    assert_eq!(pointer_button(0x110), Some(0x110));
    assert_eq!(pointer_button(0x149), None);
}

#[test]
fn stylus_compression_responds_to_both_tip_landing_and_button_presses() {
    let now = Instant::now();
    let mut active = ActiveStylus::new(
        synthetic_tablet(),
        synthetic_tool(),
        (200.0, 150.0).into(),
        0,
        now,
    );
    assert_eq!(active.target_compression(), 0.0);

    // Tip landing compresses immediately and reaches target within PRESS_DURATION_SECS.
    active.tip_down = true;
    active.pressure = 0.5;
    active.impulse_press(now);
    assert!(active.compression > 0.5);
    assert!(!active.advance(now + Duration::from_millis(50)));
    assert!((active.compression - active.target_compression()).abs() < 0.01);

    // Releasing tip returns to uncompressed hover.
    active.tip_down = false;
    active.pressure = 0.0;
    assert!(!active.advance(now + Duration::from_millis(120)));
    assert_eq!(active.compression, 0.0);

    // Barrel button press while hovering also compresses the dot.
    active.buttons.insert(0x14b);
    active.impulse_press(now + Duration::from_millis(130));
    assert!(active.compression > 0.5);
    assert!(!active.advance(now + Duration::from_millis(180)));
    assert!(active.compression >= 0.79);
}
