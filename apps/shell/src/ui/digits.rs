//! Room for numbers that change, so that what is beside them stays put.
use thornyui::{FontWeight, TextSystem};

/// The digit that takes the most room in `size` text. Digits differ in width unless the font
/// makes them all alike.
pub(crate) fn widest_digit(text: &mut TextSystem, size: f32, weight: FontWeight) -> char {
    ('0'..='9')
        .map(|digit| {
            (
                digit,
                text.measure(digit.encode_utf8(&mut [0; 4]), size, weight),
            )
        })
        .fold(('0', 0.0), |widest, candidate| {
            if candidate.1 > widest.1 {
                candidate
            } else {
                widest
            }
        })
        .0
}
