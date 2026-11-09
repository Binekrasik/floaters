//! Single-line text helpers.
use gpui::{Font, FontWeight, Pixels, SharedString, TextRun, Window, font};

const ELLIPSIS: &str = "…";
/// Longest input considered by [`single_line`], in characters, before control filtering.
pub const MAX_LABEL_CHARS: usize = 1024;

/// Removes control characters and limits `text` to [`MAX_LABEL_CHARS`] before filtering.
///
/// GPUI lays out control characters as line breaks; shell labels are always one line.
pub fn single_line(text: &str) -> SharedString {
    text.chars()
        .take(MAX_LABEL_CHARS)
        .filter(|character| !character.is_control())
        .collect::<String>()
        .into()
}

/// The inline direction of the shell's language.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Direction {
    /// English and other left-to-right languages.
    #[default]
    LeftToRight,
    /// Arabic, Hebrew and other right-to-left languages.
    RightToLeft,
}

impl Direction {
    /// Whether this is [`Direction::RightToLeft`].
    pub const fn is_rtl(self) -> bool {
        matches!(self, Self::RightToLeft)
    }
}

/// A [`Font`] for the bundled family at `weight`.
pub fn shell_font(weight: FontWeight) -> Font {
    let mut shell = font(crate::FONT_FAMILY);
    shell.weight = weight;
    shell.fallbacks = Some(gpui::FontFallbacks::from_fonts(
        crate::fonts::FONT_FALLBACKS
            .iter()
            .map(|family| (*family).to_owned())
            .collect(),
    ));
    shell
}

/// Measures `text` at `size` in the shell font and weight.
pub fn measure(text: &str, size: Pixels, weight: FontWeight, window: &Window) -> Pixels {
    let run = TextRun {
        len: text.len(),
        font: shell_font(weight),
        color: gpui::white(),
        background_color: None,
        underline: None,
        strikethrough: None,
        letter_spacing: None,
    };
    window
        .text_system()
        .shape_line(SharedString::from(text.to_owned()), size, &[run])
        .width()
}

/// Shortens `text` to `width` with a trailing ellipsis and returns it whole when it fits.
///
/// GPUI's truncation drops the whitespace before its ellipsis, pulling it against the previous
/// word. This keeps the text's last character, whitespace or not.
pub fn fit_text(text: &str, width: Pixels, measure: impl Fn(&str) -> Pixels) -> SharedString {
    if measure(text) <= width {
        return SharedString::from(text.to_owned());
    }
    let fits = |end: usize| {
        let mut candidate = text[..end].to_owned();
        candidate.push_str(ELLIPSIS);
        (measure(&candidate) <= width).then_some(candidate)
    };
    let ends: Vec<usize> = text
        .char_indices()
        .map(|(index, _)| index)
        .skip(1)
        .collect();
    let widest = ends.partition_point(|end| fits(*end).is_some());
    // Kerning can make widths non-monotonic near the limit, so confirm the prefix that gets kept.
    ends[..widest]
        .iter()
        .rev()
        .find_map(|end| fits(*end))
        .or_else(|| fits(0))
        .unwrap_or_default()
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::px;

    fn char_width(text: &str) -> Pixels {
        px(f32::from(
            u16::try_from(text.chars().count()).expect("short test text"),
        ))
    }

    #[test]
    fn single_line_keeps_the_first_1024_characters_before_removing_control_characters() {
        assert_eq!(
            single_line("first\nsecond\t\0"),
            SharedString::from("firstsecond")
        );
        let mut raw = "\n".repeat(MAX_LABEL_CHARS);
        raw.push_str("past the limit");
        assert_eq!(single_line(&raw), SharedString::from(""));
    }

    #[test]
    fn a_label_that_fits_stays_whole() {
        assert_eq!(fit_text("short", px(5.0), char_width).as_ref(), "short");
    }

    #[test]
    fn a_cut_label_keeps_the_space_before_its_ellipsis() {
        assert_eq!(
            fit_text("that long", px(6.0), char_width).as_ref(),
            "that …"
        );
    }

    #[test]
    fn a_label_with_no_room_for_a_character_keeps_at_most_the_ellipsis() {
        assert_eq!(fit_text("wide", px(1.0), char_width).as_ref(), ELLIPSIS);
        assert_eq!(fit_text("wide", px(0.5), char_width).as_ref(), "");
    }
}
