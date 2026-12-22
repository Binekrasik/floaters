//! The dialog's own widgets: the card frame, the kind mark and the account rows.
use thornyui_app::{
    Axis, Element, Event, EventCx, Key, LayoutCx, PaintCx, PointerButton, Size, Status, Widget,
    thornyui::{
        Bounds, FontWeight, Glyph, Icon, Quad, Rgba, Shadow,
        controls::{Levels, button_surface, highlight},
        rgba,
        text::fit_text,
        theme::{CONTROL_RADIUS, LINE_HEIGHT, WINDOW_RADIUS},
    },
};

/// The dialog's monochrome icons.
pub(crate) mod icons {
    use thornyui_app::thornyui::Icon;

    /// The superuser mark.
    pub(crate) const SHIELD: Icon =
        Icon::new("shield", include_bytes!("../../assets/glyphs/shield.svg"));
    /// Keyrings and key passphrases.
    pub(crate) const KEY: Icon = Icon::new("key", include_bytes!("../../assets/glyphs/key.svg"));
    /// Permission requests.
    pub(crate) const LOCK: Icon = Icon::new("lock", include_bytes!("../../assets/glyphs/lock.svg"));
    /// The keyboard layout switcher.
    pub(crate) const KEYBOARD: Icon = Icon::new(
        "keyboard",
        include_bytes!("../../assets/glyphs/keyboard.svg"),
    );
    /// The "Other user" row.
    pub(crate) const USER_PLUS: Icon = Icon::new(
        "user-plus",
        include_bytes!("../../assets/glyphs/user-plus.svg"),
    );
    /// The Caps Lock warning.
    pub(crate) const CAPS_LOCK: Icon = Icon::new(
        "caps-lock",
        include_bytes!("../../assets/glyphs/caps-lock.svg"),
    );
    /// Errors.
    pub(crate) const ALERT: Icon =
        Icon::new("alert", include_bytes!("../../assets/glyphs/alert.svg"));
}

/// How far the card's shadow fades out past its edges.
const SHADOW_BLUR: f32 = 24.0;
const SHADOW_COLOR: u32 = 0x0000_0066;
/// The side of the header's kind mark.
const MARK: f32 = 36.0;
/// The side of the icon inside the kind mark.
const MARK_ICON: f32 = 20.0;
/// The side of an avatar in the main account row and in the account list.
const AVATAR: f32 = 32.0;
const LIST_AVATAR: f32 = 28.0;
const ROW_HEIGHT: f32 = 52.0;
const LIST_ROW_HEIGHT: f32 = 44.0;
const ROW_PADDING: f32 = 10.0;
const ROW_GAP: f32 = 12.0;
/// The side of the chevron and check at the end of a row.
const TRAILING: f32 = 16.0;
/// Avatar fills, picked by a hash of the account name so each account keeps its color.
const AVATAR_COLORS: [u32; 6] = [
    0x3d6f_b6ff,
    0x2f86_7aff,
    0x8a5c_c2ff,
    0xb0_6a3aff,
    0x5f7a_8cff,
    0xa3_4f6eff,
];

/// Draws `content` on one line at `size` before scaling, vertically centered in `bounds`,
/// ending in an ellipsis when it doesn't fit.
pub(crate) fn line(
    cx: &mut PaintCx<'_>,
    bounds: Bounds,
    content: &str,
    size: f32,
    weight: FontWeight,
    color: Rgba,
) {
    let theme = cx.theme().clone();
    let size = theme.text(size);
    let (scene, text) = cx.scene_and_text();
    let fitted = fit_text(content, bounds.width, |candidate| {
        text.measure(candidate, size, weight)
    });
    if fitted.is_empty() {
        return;
    }
    let shaped = text.shape(&fitted, size, weight, scene.scale());
    let x = if theme.is_rtl() {
        bounds.right() - shaped.width()
    } else {
        bounds.x
    };
    let y = bounds.y + (bounds.height - size * LINE_HEIGHT) / 2.0;
    scene.push_clip(bounds);
    scene.text(&shaped, x, y, color);
    scene.pop_clip();
}

/// Draws `icon` `size` logical pixels square, centered in `bounds`, in `color`.
pub(crate) fn draw_icon(cx: &mut PaintCx<'_>, icon: Icon, bounds: Bounds, size: f32, color: Rgba) {
    let (scene, glyphs) = cx.scene_and_glyphs();
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "icon sizes are small and scale factors positive"
    )]
    let physical = (size * scene.scale()).ceil() as u32;
    if let Some(mask) = glyphs.icon(icon, physical.max(1)) {
        scene.mask(centered(bounds, size, size), &mask, color);
    }
}

/// A `width` × `height` box centered in `bounds`.
fn centered(bounds: Bounds, width: f32, height: f32) -> Bounds {
    Bounds::new(
        bounds.x + (bounds.width - width) / 2.0,
        bounds.y + (bounds.height - height) / 2.0,
        width,
        height,
    )
}

/// The dialog card: the menu fill with the fine outline and a soft shadow, clipping its child
/// to the rounded corners so the footer's fill follows them.
pub(crate) struct Frame<M> {
    child: Vec<Element<M>>,
}

/// A card around `child`, sized as `child` is.
pub(crate) fn frame<M>(child: impl Into<Element<M>>) -> Frame<M> {
    Frame {
        child: vec![child.into()],
    }
}

impl<M: 'static> Widget<M> for Frame<M> {
    fn children(&self) -> &[Element<M>] {
        &self.child
    }

    fn children_mut(&mut self) -> &mut [Element<M>] {
        &mut self.child
    }

    fn measure(&mut self, cx: &mut LayoutCx<'_>, available: Size) -> Size {
        self.child[0].measure(cx, available)
    }

    fn arrange(&mut self, cx: &mut LayoutCx<'_>, bounds: Bounds) {
        self.child[0].arrange(cx, bounds);
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let bounds = cx.bounds();
        let theme = cx.theme().clone();
        let radius = thornyui_app::thornyui::geometry::coordinate(WINDOW_RADIUS);
        let scene = cx.scene();
        scene.shadow(Shadow {
            bounds,
            corner_radius: radius,
            blur: SHADOW_BLUR,
            color: rgba(SHADOW_COLOR),
            hollow: true,
        });
        scene.quad(Quad::filled(bounds, theme.menu_fill).rounded(radius));
        scene.push_rounded_clip(bounds, radius);
        self.child[0].paint(cx);
        let scene = cx.scene();
        scene.pop_clip();
        scene.quad(
            Quad::filled(bounds, Rgba::TRANSPARENT)
                .border(1.0, theme.outline)
                .rounded(radius),
        );
    }

    fn flex(&self, axis: Axis) -> f32 {
        self.child[0].flex(axis)
    }
}

/// The header's mark: `icon` in white on a rounded tile of `color`.
pub(crate) fn mark<M: 'static>(icon: Icon, color: Rgba) -> Element<M> {
    Element::new(Mark { icon, color })
}

struct Mark {
    icon: Icon,
    color: Rgba,
}

impl<M> Widget<M> for Mark {
    fn measure(&mut self, _: &mut LayoutCx<'_>, _: Size) -> Size {
        Size::new(MARK, MARK)
    }

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let bounds = cx.bounds();
        let tile = centered(bounds, MARK, MARK);
        cx.scene().quad(
            Quad::filled(tile, self.color)
                .gradient(darker(self.color), 135.0)
                .rounded(8.0),
        );
        draw_icon(cx, self.icon, tile, MARK_ICON, rgba(0xffff_ffff));
    }
}

/// `color` a fifth of the way toward black.
fn darker(color: Rgba) -> Rgba {
    Rgba {
        red: color.red * 0.8,
        green: color.green * 0.8,
        blue: color.blue * 0.8,
        alpha: color.alpha,
    }
}

/// What an account row shows at its end, and how it looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowRole {
    /// The account the password is for, which opens or closes the list.
    Current {
        /// Whether the list is open.
        open: bool,
    },
    /// A listed account.
    Choice {
        /// Whether it is picked.
        picked: bool,
    },
    /// The row that lets the user type an account name.
    Other {
        /// Whether it is picked.
        picked: bool,
    },
}

/// A clickable account row: an avatar with the account's initial, the name and a detail line.
pub(crate) struct AccountRow<M> {
    name: String,
    detail: String,
    role: RowRole,
    /// Whether the avatar is the "Other user" mark instead of the name's initial.
    unnamed: bool,
    on_press: Option<M>,
}

/// A row for the account `name`, with `detail` under it.
pub(crate) fn account_row<M>(
    name: impl Into<String>,
    detail: impl Into<String>,
    role: RowRole,
) -> AccountRow<M> {
    AccountRow {
        name: name.into(),
        detail: detail.into(),
        role,
        unnamed: matches!(role, RowRole::Other { .. }),
        on_press: None,
    }
}

impl<M> AccountRow<M> {
    /// Shows the "Other user" mark instead of an avatar, for an account not named yet.
    #[must_use]
    pub(crate) fn unnamed(mut self) -> Self {
        self.unnamed = true;
        self
    }

    /// The message a click, Enter or Space sends.
    #[must_use]
    pub(crate) fn on_press(mut self, message: M) -> Self {
        self.on_press = Some(message);
        self
    }

    fn avatar(&self) -> f32 {
        match self.role {
            RowRole::Current { .. } => AVATAR,
            RowRole::Choice { .. } | RowRole::Other { .. } => LIST_AVATAR,
        }
    }
}

/// The avatar fill of the account `name`.
fn avatar_color(name: &str) -> Rgba {
    let hash = name.bytes().fold(0x811c_9dc5_u32, |hash, byte| {
        (hash ^ u32::from(byte)).wrapping_mul(0x0100_0193)
    });
    let index = usize::try_from(hash).unwrap_or(0) % AVATAR_COLORS.len();
    rgba(AVATAR_COLORS[index])
}

impl<M: Clone + 'static> Widget<M> for AccountRow<M> {
    fn measure(&mut self, _: &mut LayoutCx<'_>, available: Size) -> Size {
        let height = match self.role {
            RowRole::Current { .. } => ROW_HEIGHT,
            RowRole::Choice { .. } | RowRole::Other { .. } => LIST_ROW_HEIGHT,
        };
        let width = if available.width.is_finite() {
            available.width
        } else {
            320.0
        };
        Size::new(width, height)
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one row drawn top to bottom: surface, avatar, text and end mark"
    )]
    fn paint(&self, cx: &mut PaintCx<'_>) {
        let theme = cx.theme().clone();
        let bounds = cx.bounds();
        let radius = thornyui_app::thornyui::geometry::coordinate(CONTROL_RADIUS);
        let state = cx.control_state();
        let levels = Levels {
            hover: f32::from(u8::from(state.hovered || state.focused)),
            press: f32::from(u8::from(cx.is_pressed())),
        };
        match self.role {
            RowRole::Current { .. } => button_surface(
                cx.scene(),
                bounds,
                &theme,
                thornyui_app::thornyui::controls::Tone::Neutral,
                radius,
                levels,
                true,
            ),
            RowRole::Choice { picked } | RowRole::Other { picked } => {
                if picked {
                    cx.scene()
                        .quad(Quad::filled(bounds, theme.selected).rounded(radius));
                }
                highlight(cx.scene(), bounds, &theme, radius, levels);
            }
        }
        let avatar = self.avatar();
        let rtl = theme.is_rtl();
        let start = if rtl {
            bounds.right() - ROW_PADDING - avatar
        } else {
            bounds.x + ROW_PADDING
        };
        let disc = Bounds::new(
            start,
            bounds.y + (bounds.height - avatar) / 2.0,
            avatar,
            avatar,
        );
        match self.role {
            _ if self.unnamed => {
                cx.scene().quad(
                    Quad::filled(disc, Rgba::TRANSPARENT)
                        .border(1.0, theme.control_border)
                        .rounded(avatar / 2.0),
                );
                draw_icon(
                    cx,
                    icons::USER_PLUS,
                    disc,
                    avatar * 0.56,
                    theme.text_secondary,
                );
            }
            RowRole::Current { .. } | RowRole::Choice { .. } | RowRole::Other { .. } => {
                cx.scene()
                    .quad(Quad::filled(disc, avatar_color(&self.name)).rounded(avatar / 2.0));
                let initial: String = self
                    .name
                    .chars()
                    .next()
                    .map(|first| first.to_uppercase().collect())
                    .unwrap_or_default();
                let size = avatar * 0.45;
                let width = {
                    let size = theme.text(size);
                    cx.scene_and_text()
                        .1
                        .measure(&initial, size, FontWeight::SEMIBOLD)
                };
                line(
                    cx,
                    Bounds::new(
                        disc.x + (disc.width - width) / 2.0,
                        disc.y,
                        width + 1.0,
                        disc.height,
                    ),
                    &initial,
                    size,
                    FontWeight::SEMIBOLD,
                    rgba(0xffff_ffff),
                );
            }
        }
        let trailing = match self.role {
            RowRole::Current { open } => Some((
                if open {
                    Glyph::ChevronUp.icon()
                } else {
                    Glyph::ChevronDown.icon()
                },
                theme.text_secondary,
            )),
            RowRole::Choice { picked: true } | RowRole::Other { picked: true } => {
                Some((Glyph::Check.icon(), theme.accent))
            }
            RowRole::Choice { picked: false } | RowRole::Other { picked: false } => None,
        };
        let end_room = TRAILING + ROW_PADDING + 4.0;
        let text_width = (bounds.width - ROW_PADDING - avatar - ROW_GAP - end_room).max(0.0);
        let text_x = if rtl {
            disc.x - ROW_GAP - text_width
        } else {
            disc.right() + ROW_GAP
        };
        let mid = bounds.y + bounds.height / 2.0;
        let (name_size, detail_size) = (14.0, 12.0);
        if self.detail.is_empty() {
            line(
                cx,
                Bounds::new(text_x, bounds.y, text_width, bounds.height),
                &self.name,
                name_size,
                FontWeight::SEMIBOLD,
                theme.text_primary,
            );
        } else {
            let name_height = theme.text(name_size) * LINE_HEIGHT;
            let detail_height = theme.text(detail_size) * LINE_HEIGHT;
            let block = name_height + detail_height;
            let top = mid - block / 2.0;
            line(
                cx,
                Bounds::new(text_x, top, text_width, name_height),
                &self.name,
                name_size,
                FontWeight::SEMIBOLD,
                theme.text_primary,
            );
            line(
                cx,
                Bounds::new(text_x, top + name_height, text_width, detail_height),
                &self.detail,
                detail_size,
                FontWeight::NORMAL,
                theme.text_secondary,
            );
        }
        if let Some((icon, color)) = trailing {
            let x = if rtl {
                bounds.x + ROW_PADDING + 4.0
            } else {
                bounds.right() - ROW_PADDING - 4.0 - TRAILING
            };
            draw_icon(
                cx,
                icon,
                Bounds::new(x, bounds.y, TRAILING, bounds.height),
                TRAILING,
                color,
            );
        }
    }

    fn event(&mut self, cx: &mut EventCx<'_, M>, event: &Event) -> Status {
        let Some(message) = &self.on_press else {
            return Status::Ignored;
        };
        match event {
            Event::PointerPressed {
                button: PointerButton::Left,
                ..
            } => {
                cx.request_paint();
                Status::Handled
            }
            Event::PointerReleased {
                x,
                y,
                button: PointerButton::Left,
            } => {
                if cx.bounds().contains(*x, *y) {
                    cx.emit(message.clone());
                }
                cx.request_paint();
                Status::Handled
            }
            Event::Key(key)
                if key.pressed
                    && !key.repeat
                    && !key.modifiers.command()
                    && matches!(key.key, Key::Enter | Key::Space) =>
            {
                cx.emit(message.clone());
                Status::Handled
            }
            _ => Status::Ignored,
        }
    }

    fn interactive(&self) -> bool {
        self.on_press.is_some()
    }

    fn focusable(&self) -> bool {
        self.on_press.is_some()
    }

    fn flex(&self, axis: Axis) -> f32 {
        match axis {
            Axis::Horizontal => 1.0,
            Axis::Vertical => 0.0,
        }
    }
}

impl<M: Clone + 'static> From<AccountRow<M>> for Element<M> {
    fn from(row: AccountRow<M>) -> Self {
        Self::new(row)
    }
}

impl<M: 'static> From<Frame<M>> for Element<M> {
    fn from(frame: Frame<M>) -> Self {
        Self::new(frame)
    }
}
