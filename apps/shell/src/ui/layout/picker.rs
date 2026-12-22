//! The window picker and its cards.
use super::{menu::menu_above, start::inset_work_area};
use thornyui::{Direction, Rect};

/// Space between a card's edges and its preview; the title row sits half of it from the top.
const CARD_PADDING: u32 = 6;
const PREVIEW_WIDTH: u32 = 216;
const PREVIEW_HEIGHT: u32 = 122;
/// Vertical gap between a card's title row and its preview.
const PREVIEW_GAP: u32 = 2;
const CARD_WIDTH: u32 = PREVIEW_WIDTH + CARD_PADDING * 2;
/// A card with a title row of [`TITLE_ROW`] fits its preview exactly.
const CARD_HEIGHT: u32 = CARD_PADDING / 2 + TITLE_ROW + PREVIEW_GAP + PREVIEW_HEIGHT + CARD_PADDING;
/// The title row height cards are sized for; larger text shrinks the preview instead.
const TITLE_ROW: u32 = 28;
const CLOSE_SIZE: u32 = 24;
pub(super) const PICKER_PADDING: u32 = 6;
const PICKER_GAP: u32 = 6;
pub(crate) const PICKER_ICON: u32 = 20;

/// One picker card, panel-local.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct CardLayout {
    pub(crate) window: u64,
    pub(crate) card: Rect,
    pub(crate) icon: Rect,
    pub(crate) title: Rect,
    pub(crate) close: Rect,
    pub(crate) preview: Rect,
}

impl CardLayout {
    /// The card reflected across a panel `width` wide, its parts swapping sides with it.
    fn mirrored(self, width: u32) -> Self {
        Self {
            window: self.window,
            card: self.card.mirrored(width),
            icon: self.icon.mirrored(width),
            title: self.title.mirrored(width),
            close: self.close.mirrored(width),
            preview: self.preview.mirrored(width),
        }
    }
}

/// The picker's geometry, centred above a taskbar button whose centre is at `centre_x`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PickerLayout {
    pub(crate) panel: Rect,
    pub(crate) columns: usize,
    /// Cards that fit at once; further windows are reached by paging `first_visible`.
    pub(crate) capacity: usize,
    pub(crate) cards: Vec<CardLayout>,
}

/// Lays out cards for `windows`, shrinking them and limiting rows to the work area.
pub(crate) fn picker_layout(
    work_area: Rect,
    centre_x: u32,
    windows: &[u64],
    first_visible: usize,
    title_row: u32,
    direction: Direction,
) -> PickerLayout {
    let bounds = inset_work_area(work_area);
    let bound_width = bounds.width.max(1);
    let bound_height = bounds.height.max(1);
    // Padding yields on tiny outputs so the cards stay inside the clamped panel.
    let padding_x = PICKER_PADDING.min(bound_width.saturating_sub(1) / 2);
    let padding_y = PICKER_PADDING.min(bound_height.saturating_sub(1) / 2);
    let inner_width = bound_width - padding_x * 2;
    let inner_height = bound_height - padding_y * 2;
    let count = windows.len().max(1);
    let columns = usize::try_from((inner_width + PICKER_GAP) / (CARD_WIDTH + PICKER_GAP))
        .unwrap_or(1)
        .clamp(1, count);
    let columns_u32 = u32::try_from(columns).unwrap_or(1);
    let card_width = ((inner_width + PICKER_GAP) / columns_u32 - PICKER_GAP).clamp(1, CARD_WIDTH);
    let rows_fit = usize::try_from((inner_height + PICKER_GAP) / (CARD_HEIGHT + PICKER_GAP))
        .unwrap_or(1)
        .max(1);
    let rows = windows.len().div_ceil(columns).clamp(1, rows_fit);
    let rows_u32 = u32::try_from(rows).unwrap_or(1);
    let card_height = ((inner_height + PICKER_GAP) / rows_u32 - PICKER_GAP).clamp(1, CARD_HEIGHT);
    let content_width = columns_u32 * card_width + (columns_u32 - 1) * PICKER_GAP;
    let content_height = rows_u32 * card_height + (rows_u32 - 1) * PICKER_GAP;
    let (width, height) = (
        content_width + padding_x * 2,
        content_height + padding_y * 2,
    );
    let panel = menu_above(work_area, centre_x.saturating_sub(width / 2), width, height);
    let first = first_visible.min(windows.len().saturating_sub(1));
    let visible = windows.get(first..).unwrap_or(&[]);
    let cards = visible
        .iter()
        .take(rows * columns)
        .enumerate()
        .map(|(index, window)| {
            let column = u32::try_from(index % columns).unwrap_or(0);
            let row = u32::try_from(index / columns).unwrap_or(0);
            let card = Rect::new(
                padding_x + column * (card_width + PICKER_GAP),
                padding_y + row * (card_height + PICKER_GAP),
                card_width,
                card_height,
            );
            let card = card_layout(*window, card, title_row);
            match direction {
                Direction::LeftToRight => card,
                Direction::RightToLeft => card.mirrored(panel.width),
            }
        })
        .collect();
    PickerLayout {
        panel,
        columns,
        capacity: rows * columns,
        cards,
    }
}

/// A card's parts, each kept inside the card on both axes however small the card is.
pub(super) fn card_layout(window: u64, card: Rect, title_row: u32) -> CardLayout {
    let inset = (CARD_PADDING / 2).min(card.width / 2).min(card.height / 2);
    let close_size = CLOSE_SIZE.min(card.width).min(card.height);
    let close = Rect::new(
        card.right().saturating_sub(close_size + inset).max(card.x),
        card.y + inset,
        close_size,
        close_size,
    )
    .clamped_to(card);
    let title_band = title_row.min(card.height.saturating_sub(inset));
    let icon_size = PICKER_ICON.min(title_band).min(card.width);
    let icon = Rect::new(
        card.x + CARD_PADDING.min(card.width.saturating_sub(icon_size)),
        card.y + inset + title_band.saturating_sub(icon_size) / 2,
        icon_size,
        icon_size,
    )
    .clamped_to(card);
    let title_x = (icon.right() + 6).min(close.x);
    let title = Rect::new(
        title_x,
        card.y + inset,
        close.x.saturating_sub(title_x + 4),
        title_band,
    )
    .clamped_to(card);
    let preview_top = inset + title_band + PREVIEW_GAP;
    let preview_width = PREVIEW_WIDTH.min(card.width.saturating_sub(CARD_PADDING * 2));
    let preview = Rect::new(
        card.x + card.width.saturating_sub(preview_width) / 2,
        card.y + preview_top.min(card.height),
        preview_width,
        PREVIEW_HEIGHT.min(card.height.saturating_sub(preview_top + inset)),
    )
    .clamped_to(card);
    CardLayout {
        window,
        card,
        icon,
        title,
        close,
        preview,
    }
}
