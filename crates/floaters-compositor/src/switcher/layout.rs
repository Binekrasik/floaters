//! Shared card geometry for rendering and pointer hit testing, bounded by the output size.
use super::Hit;
use floaters_core::{Rect, WindowId};
use smithay::utils::{Logical, Point};

pub(super) const PADDING: i32 = 5;
pub(super) const PANEL_RADIUS: f32 = 10.0;
pub(super) const PAGE_HEIGHT: i32 = 32;
pub(super) const CARD_PADDING: i32 = 5;
pub(super) const TITLE_HEIGHT: i32 = 32;
pub(super) const ICON_SIZE: u32 = 26;
pub(super) const CLOSE_SIZE: u32 = 32;
const GAP: i32 = 5;
pub(super) const TITLE_WIDTH: u32 = 195;
const PREVIEW_GAP: i32 = 5;
const CARD_WIDTH: i32 = CARD_PADDING * 2 + 274;
const CARD_CHROME_HEIGHT: i32 = CARD_PADDING * 2 + TITLE_HEIGHT + PREVIEW_GAP;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Card {
    pub id: WindowId,
    pub rect: Rect,
    pub preview: Rect,
    pub close: Rect,
}

impl Card {
    fn new(id: WindowId, rect: Rect, output: Rect) -> Self {
        let inset = u32::try_from(CARD_PADDING).expect("fixed padding");
        let close_inset = inset
            + u32::try_from(TITLE_HEIGHT)
                .expect("fixed title height")
                .saturating_sub(CLOSE_SIZE)
                / 2;
        let preview_top =
            u32::try_from(CARD_PADDING + TITLE_HEIGHT + PREVIEW_GAP).expect("fixed title height");
        let close_width = CLOSE_SIZE.min(rect.width());
        let close_height = CLOSE_SIZE.min(rect.height());
        let preview_space = rect.height().saturating_sub(preview_top + inset).max(1);
        let (preview_width, preview_height) = preview_size(
            rect.width().saturating_sub(inset * 2).max(1),
            preview_space,
            output,
        );
        Self {
            id,
            rect,
            close: Rect::new(
                rect.x().saturating_add(
                    i32::try_from(rect.width().saturating_sub(close_inset + CLOSE_SIZE))
                        .expect("bounded card width"),
                ),
                rect.y()
                    + i32::try_from(close_inset.min(rect.height() - close_height))
                        .expect("bounded title inset"),
                close_width,
                close_height,
            )
            .expect("bounded close button")
            .constrained_to(rect),
            preview: Rect::new(
                rect.x()
                    + i32::try_from((rect.width() - preview_width) / 2)
                        .expect("bounded preview centering"),
                rect.y()
                    + i32::try_from(
                        (preview_top + (preview_space - preview_height) / 2)
                            .min(rect.height() - preview_height),
                    )
                    .expect("bounded title inset"),
                preview_width,
                preview_height,
            )
            .expect("bounded preview")
            .constrained_to(rect),
        }
    }
}

fn preview_size(width: u32, height: u32, output: Rect) -> (u32, u32) {
    let output_w = u64::from(output.width());
    let output_h = u64::from(output.height());
    if u64::from(width) * output_h <= u64::from(height) * output_w {
        let fitted_height = (u64::from(width) * output_h + output_w / 2) / output_w;
        (
            width,
            u32::try_from(fitted_height)
                .expect("height fits its slot")
                .max(1)
                .min(height),
        )
    } else {
        let fitted_width = (u64::from(height) * output_w + output_h / 2) / output_h;
        (
            u32::try_from(fitted_width)
                .expect("width fits its slot")
                .max(1)
                .min(width),
            height,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use floaters_core::{OutputId, WindowManager, WorkspaceId};

    #[test]
    fn switcher_card_controls_fit_tiny_bounds_at_the_coordinate_limit() {
        let mut policy = WindowManager::new(1);
        let area = Rect::new(i32::MAX - 1, i32::MAX - 1, 1, 1).unwrap();
        policy.add_output(OutputId(1), area).unwrap();
        let id = policy
            .create_window(OutputId(1), WorkspaceId(0), area)
            .unwrap();
        let card = Card::new(id, area, area);
        assert_eq!(card.close, area);
        assert_eq!(card.preview, area);
    }

    #[test]
    fn preview_containers_follow_the_output_aspect_ratio_including_paged_layouts() {
        for (width, height) in [
            (1920, 1080),
            (2560, 1440),
            (3840, 1080),
            (5120, 1440),
            (1080, 1920),
            (1600, 1200),
            (320, 200),
        ] {
            let area = Rect::new(-1280, 100, width, height).unwrap();
            let mut policy = WindowManager::new(512);
            policy.add_output(OutputId(1), area).unwrap();
            let order: Vec<_> = (0..512)
                .map(|_| {
                    policy
                        .create_window(OutputId(1), WorkspaceId(0), area)
                        .unwrap()
                })
                .collect();
            for count in [1, 512] {
                let layout = Layout::new(area, &order[..count], order[count - 1]);
                for card in &layout.cards {
                    let cross_width = u64::from(card.preview.width()) * u64::from(height);
                    let cross_height = u64::from(card.preview.height()) * u64::from(width);
                    assert!(cross_width.abs_diff(cross_height) <= u64::from(width.max(height)) / 2);
                    assert_eq!(card.preview.constrained_to(card.rect), card.preview);
                }
            }
        }
    }

    #[test]
    fn switcher_layout_keeps_selection_and_controls_inside_the_output() {
        let mut policy = WindowManager::new(512);
        let area = Rect::new(-1280, 100, 1280, 800).unwrap();
        policy.add_output(OutputId(1), area).unwrap();
        let order: Vec<_> = (0..512)
            .map(|_| {
                policy
                    .create_window(OutputId(1), WorkspaceId(0), area)
                    .unwrap()
            })
            .collect();
        for (width, height) in [(1, 1), (80, 80), (320, 200), (1280, 800), (3840, 2160)] {
            let area = Rect::new(-1280, 100, width, height).unwrap();
            for count in [1, 2, 10, 512] {
                for selected in [order[0], order[count - 1]] {
                    let layout = Layout::new(area, &order[..count], selected);
                    assert!(layout.cards.iter().any(|card| card.id == selected));
                    assert_eq!(layout.panel.constrained_to(area), layout.panel);
                    for card in &layout.cards {
                        assert_eq!(card.rect.constrained_to(layout.panel), card.rect);
                        assert_eq!(card.preview.constrained_to(card.rect), card.preview);
                        assert_eq!(card.close.constrained_to(card.rect), card.close);
                        assert_eq!(
                            layout
                                .hit((f64::from(card.close.x()), f64::from(card.close.y())).into()),
                            Some(Hit::Close(card.id))
                        );
                    }
                }
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Layout {
    pub panel: Rect,
    pub cards: Vec<Card>,
    pub columns: usize,
    pub page: Option<String>,
}

impl Layout {
    pub(super) fn new(area: Rect, order: &[WindowId], selected: WindowId) -> Self {
        let width = i32::try_from(area.width())
            .expect("validated output")
            .clamp(1, 2560);
        let height = i32::try_from(area.height())
            .expect("validated output")
            .clamp(1, 1440);
        let available_w = (width - 64).max(1);
        let available_h = (height - 80).max(1);
        let columns = order
            .len()
            .min(
                usize::try_from(((available_w - PADDING * 2 + GAP) / (CARD_WIDTH + GAP)).max(1))
                    .expect("positive columns"),
            )
            .max(1);
        let card_w = ((available_w - PADDING * 2 + GAP)
            / i32::try_from(columns).expect("bounded columns")
            - GAP)
            .clamp(1, CARD_WIDTH);
        let (_, preview_height) = preview_size(
            u32::try_from((card_w - CARD_PADDING * 2).max(1)).expect("positive preview width"),
            u32::try_from((available_h - PADDING * 2 - CARD_CHROME_HEIGHT).max(1))
                .expect("positive preview height"),
            area,
        );
        let preferred_card_height = CARD_CHROME_HEIGHT
            + i32::try_from(preview_height).expect("preview height bounded by output");
        let rows = order.len().div_ceil(columns).max(1);
        let visible_rows = rows.min(
            usize::try_from(
                ((available_h - PADDING * 2 + GAP) / (preferred_card_height + GAP)).max(1),
            )
            .expect("positive rows"),
        );
        let footer_height = if rows > visible_rows {
            GAP + PAGE_HEIGHT
        } else {
            0
        };
        let card_h = ((available_h - PADDING * 2 + GAP - footer_height)
            / i32::try_from(visible_rows).expect("bounded rows")
            - GAP)
            .clamp(1, preferred_card_height);
        let panel_w =
            ((card_w + GAP) * i32::try_from(columns).expect("bounded columns") + PADDING * 2 - GAP)
                .min(width);
        let panel_h = ((card_h + GAP) * i32::try_from(visible_rows).expect("bounded rows")
            + PADDING * 2
            - GAP
            + footer_height)
            .min(height);
        let panel = Rect::new(
            area.x() + (i32::try_from(area.width()).expect("output width") - panel_w) / 2,
            area.y() + (i32::try_from(area.height()).expect("output height") - panel_h) / 2,
            u32::try_from(panel_w).expect("positive width"),
            u32::try_from(panel_h).expect("positive height"),
        )
        .expect("panel stays within output");
        let selected_row = order.iter().position(|id| *id == selected).unwrap_or(0) / columns;
        let first_row = selected_row
            .saturating_sub(visible_rows - 1)
            .min(rows - visible_rows);
        let cards = order
            .iter()
            .enumerate()
            .skip(first_row * columns)
            .take(visible_rows * columns)
            .filter_map(|(index, id)| {
                let row = index / columns - first_row;
                let column = index % columns;
                let row_count = (order.len() - index / columns * columns).min(columns);
                let x = panel.x()
                    + i32::midpoint(
                        panel_w - (card_w + GAP) * i32::try_from(row_count).ok()?,
                        GAP,
                    )
                    + i32::try_from(column).ok()? * (card_w + GAP);
                let y = panel.y() + PADDING + i32::try_from(row).ok()? * (card_h + GAP);
                let rect = Rect::new(
                    x,
                    y,
                    u32::try_from(card_w).ok()?.min(panel.width()),
                    u32::try_from(card_h).ok()?.min(panel.height()),
                )
                .ok()?
                .constrained_to(panel);
                Some(Card::new(*id, rect, area))
            })
            .collect();
        Self {
            panel,
            cards,
            columns,
            page: (rows > visible_rows).then(|| format!("{} / {}", selected_row + 1, rows)),
        }
    }

    pub(super) fn hit(&self, point: Point<f64, Logical>) -> Option<Hit> {
        if !self.panel.contains(point.x, point.y) {
            return Some(Hit::Outside);
        }
        self.cards
            .iter()
            .find(|card| card.rect.contains(point.x, point.y))
            .map(|card| {
                if card.close.contains(point.x, point.y) {
                    Hit::Close(card.id)
                } else {
                    Hit::Window(card.id)
                }
            })
    }
}
