//! Shell painting and hit testing share the same rectangles, with bounded text and pixel allocations.
use crate::catalog::Application;
use ab_glyph::{Font, FontArc, PxScale, ScaleFont, point};
use floaters_ipc::Snapshot;

pub(crate) const BAR_HEIGHT: u32 = 44;
pub(crate) const MENU_SIZE: (u32, u32) = (420, 520);
pub(crate) const ROW_HEIGHT: u32 = 44;
pub(crate) const LIST_TOP: u32 = 108;

#[derive(Clone, Copy)]
pub(crate) struct Rect {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}
impl Rect {
    pub(crate) fn contains(self, position: (f64, f64)) -> bool {
        position.0 >= f64::from(self.x)
            && position.0 < f64::from(self.x + self.width)
            && position.1 >= f64::from(self.y)
            && position.1 < f64::from(self.y + self.height)
    }
}

pub(crate) struct Task {
    pub(crate) id: u64,
    pub(crate) rect: Rect,
}

pub(crate) fn task_buttons(snapshot: &Snapshot, width: u32) -> Vec<Task> {
    let mut windows: Vec<_> = snapshot
        .windows
        .iter()
        .filter(|window| window.workspace == snapshot.workspace)
        .collect();
    windows.sort_by_key(|window| window.id);
    let available = width.saturating_sub(180);
    let count = u32::try_from(windows.len()).unwrap_or(u32::MAX).max(1);
    let button_width = (available / count).min(180);
    if button_width < 16 {
        return Vec::new();
    }
    windows
        .into_iter()
        .enumerate()
        .filter_map(|(index, window)| {
            Some(Task {
                id: window.id,
                rect: Rect {
                    x: 80 + u32::try_from(index).ok()? * button_width,
                    y: 0,
                    width: button_width,
                    height: BAR_HEIGHT,
                },
            })
        })
        .collect()
}

pub(crate) fn load_font() -> anyhow::Result<FontArc> {
    for path in [
        "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/google-noto/NotoSans-Regular.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path)
            && let Ok(font) = FontArc::try_from_vec(bytes)
        {
            return Ok(font);
        }
    }
    anyhow::bail!("install DejaVu Sans or Noto Sans to display shell text")
}

pub(crate) struct Canvas {
    pub(crate) pixels: Vec<u8>,
    width: u32,
    height: u32,
}
impl Canvas {
    pub(crate) fn new(size: (u32, u32)) -> Self {
        let count = usize::try_from(u64::from(size.0) * u64::from(size.1) * 4)
            .expect("validated shell pixel count fits usize");
        Self {
            pixels: vec![0; count],
            width: size.0,
            height: size.1,
        }
    }
    fn fill(&mut self, rect: Rect, color: [u8; 4]) {
        for y in rect.y..rect.y.saturating_add(rect.height).min(self.height) {
            for x in rect.x..rect.x.saturating_add(rect.width).min(self.width) {
                self.pixel(x, y, color);
            }
        }
    }
    fn pixel(&mut self, x: u32, y: u32, color: [u8; 4]) {
        let offset = usize::try_from((u64::from(y) * u64::from(self.width) + u64::from(x)) * 4)
            .expect("validated pixel offset");
        if x < self.width
            && y < self.height
            && let Some(pixel) = self.pixels.get_mut(offset..offset + 4)
        {
            for (destination, component) in pixel.iter_mut().take(3).zip(color) {
                *destination = u8::try_from(u16::from(component) * u16::from(color[3]) / 255)
                    .expect("premultiplied byte");
            }
            pixel[3] = color[3];
        }
    }
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "Glyph coordinates are clipped to the bounded canvas; coverage is in 0..=1"
    )]
    fn text(&mut self, font: &FontArc, text: &str, rect: Rect, size: f32, color: [u8; 4]) {
        let scale = PxScale::from(size);
        let scaled = font.as_scaled(scale);
        let mut x = rect.x as f32;
        let baseline =
            rect.y as f32 + (rect.height as f32 - scaled.height()) / 2.0 + scaled.ascent();
        for character in text
            .chars()
            .filter(|character| !character.is_control())
            .take(128)
        {
            let id = font.glyph_id(character);
            if x + scaled.h_advance(id) > (rect.x + rect.width) as f32 {
                break;
            }
            if let Some(outline) =
                font.outline_glyph(id.with_scale_and_position(scale, point(x, baseline)))
            {
                let bounds = outline.px_bounds();
                outline.draw(|gx, gy, coverage| {
                    let px = i64::from(gx) + bounds.min.x as i64;
                    let py = i64::from(gy) + bounds.min.y as i64;
                    if let (Ok(px), Ok(py)) = (u32::try_from(px), u32::try_from(py))
                        && px < self.width
                        && py < self.height
                    {
                        let offset = usize::try_from(
                            (u64::from(py) * u64::from(self.width) + u64::from(px)) * 4,
                        )
                        .expect("bounded glyph offset");
                        if let Some(pixel) = self.pixels.get_mut(offset..offset + 4) {
                            for (destination, source) in pixel.iter_mut().zip(color) {
                                *destination = (f32::from(*destination) * (1.0 - coverage)
                                    + f32::from(source) * coverage)
                                    .round() as u8;
                            }
                        }
                    }
                });
            }
            x += scaled.h_advance(id);
        }
    }
}

pub(crate) fn taskbar(
    size: (u32, u32),
    font: &FontArc,
    snapshot: &Snapshot,
    menu_open: bool,
    hover: Option<(f64, f64)>,
) -> Canvas {
    let mut canvas = Canvas::new(size);
    canvas.fill(
        Rect {
            x: 0,
            y: 0,
            width: size.0,
            height: size.1,
        },
        [30, 28, 27, 190],
    );
    let start = Rect {
        x: 0,
        y: 0,
        width: 72,
        height: size.1,
    };
    if menu_open || hover.is_some_and(|point| start.contains(point)) {
        canvas.fill(start, [72, 66, 59, 255]);
    }
    canvas.text(
        font,
        "Start",
        Rect {
            x: 16,
            y: 0,
            width: 56,
            height: size.1,
        },
        15.0,
        [245, 245, 245, 255],
    );
    for task in task_buttons(snapshot, size.0) {
        let Some(window) = snapshot.windows.iter().find(|window| window.id == task.id) else {
            continue;
        };
        let active = snapshot.focused == Some(task.id) && !window.minimized;
        if active || hover.is_some_and(|point| task.rect.contains(point)) {
            canvas.fill(task.rect, [63, 57, 52, 255]);
        }
        let color = if window.minimized {
            [156, 151, 147, 255]
        } else {
            [242, 242, 242, 255]
        };
        let title = if window.title.is_empty() {
            &window.app_id
        } else {
            &window.title
        };
        canvas.text(
            font,
            title,
            Rect {
                x: task.rect.x + 10,
                y: 0,
                width: task.rect.width.saturating_sub(20),
                height: size.1,
            },
            14.0,
            color,
        );
        canvas.fill(
            Rect {
                x: task.rect.x + 5,
                y: size.1.saturating_sub(3),
                width: task.rect.width.saturating_sub(10),
                height: if active { 3 } else { 1 },
            },
            [225, 160, 66, 255],
        );
    }
    canvas.text(
        font,
        "Desktop",
        Rect {
            x: size.0.saturating_sub(84),
            y: 0,
            width: 80,
            height: size.1,
        },
        13.0,
        [220, 220, 220, 255],
    );
    canvas
}

pub(crate) fn visible_rows(height: u32) -> usize {
    usize::try_from(height.saturating_sub(LIST_TOP + 36) / ROW_HEIGHT).expect("bounded menu height")
}

pub(crate) fn launcher(
    size: (u32, u32),
    font: &FontArc,
    apps: &[&Application],
    query: &str,
    selected: usize,
    first: usize,
    status: Option<&str>,
) -> Canvas {
    let mut canvas = Canvas::new(size);
    canvas.fill(
        Rect {
            x: 0,
            y: 0,
            width: size.0,
            height: size.1,
        },
        [43, 40, 37, 210],
    );
    canvas.text(
        font,
        "Applications",
        Rect {
            x: 20,
            y: 12,
            width: size.0.saturating_sub(40),
            height: 36,
        },
        24.0,
        [248, 248, 248, 255],
    );
    canvas.fill(
        Rect {
            x: 16,
            y: 60,
            width: size.0.saturating_sub(32),
            height: 36,
        },
        [67, 62, 57, 255],
    );
    canvas.text(
        font,
        if query.is_empty() {
            "Type to search apps..."
        } else {
            query
        },
        Rect {
            x: 28,
            y: 60,
            width: size.0.saturating_sub(56),
            height: 36,
        },
        15.0,
        [236, 236, 236, 255],
    );
    for (index, app) in apps
        .iter()
        .enumerate()
        .skip(first)
        .take(visible_rows(size.1))
    {
        let y = LIST_TOP
            + u32::try_from(index - first).expect("visible row index fits u32") * ROW_HEIGHT;
        launcher_row(&mut canvas, font, app, size.0, y, index == selected);
    }
    if apps.is_empty() {
        canvas.text(
            font,
            "No applications found",
            Rect {
                x: 24,
                y: LIST_TOP,
                width: size.0.saturating_sub(48),
                height: 44,
            },
            16.0,
            [202, 202, 202, 255],
        );
    }
    canvas.text(
        font,
        status.unwrap_or("Enter to open     Esc to close"),
        Rect {
            x: 20,
            y: size.1.saturating_sub(32),
            width: size.0.saturating_sub(40),
            height: 28,
        },
        12.0,
        [180, 180, 180, 255],
    );
    canvas
}

fn launcher_row(
    canvas: &mut Canvas,
    font: &FontArc,
    app: &Application,
    width: u32,
    y: u32,
    selected: bool,
) {
    if selected {
        canvas.fill(
            Rect {
                x: 8,
                y,
                width: width.saturating_sub(16),
                height: ROW_HEIGHT,
            },
            [110, 79, 43, 255],
        );
    }
    canvas.fill(
        Rect {
            x: 20,
            y: y + 8,
            width: 28,
            height: 28,
        },
        [202, 139, 55, 255],
    );
    let initial: String = app.name.chars().take(1).collect();
    canvas.text(
        font,
        &initial,
        Rect {
            x: 27,
            y: y + 8,
            width: 20,
            height: 28,
        },
        16.0,
        [255, 255, 255, 255],
    );
    canvas.text(
        font,
        &app.name,
        Rect {
            x: 62,
            y,
            width: width.saturating_sub(82),
            height: ROW_HEIGHT,
        },
        16.0,
        [248, 248, 248, 255],
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn task_buttons_keep_id_order_and_fit_small_outputs() {
        let snapshot: Snapshot = serde_json::from_str(r#"{"workspace":0,"focused":1,"outputs":[],"windows":[{"id":2,"title":"B","app_id":"b","workspace":0,"output":1,"geometry":[0,0,1,1],"minimized":false,"placement":"floating"},{"id":1,"title":"A","app_id":"a","workspace":0,"output":1,"geometry":[0,0,1,1],"minimized":false,"placement":"floating"}]}"#).unwrap();
        let tasks = task_buttons(&snapshot, 640);
        assert_eq!(tasks.iter().map(|task| task.id).collect::<Vec<_>>(), [1, 2]);
        assert!(
            tasks
                .iter()
                .all(|task| task.rect.x + task.rect.width <= 540)
        );
        assert!(task_buttons(&snapshot, 100).is_empty());
    }
}
