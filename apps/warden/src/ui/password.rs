//! A masked text field whose text never leaves locked memory.
//!
//! The field edits a [`SecretString`] it shares with the dialog instead of reporting each edit as
//! a `String` message, so typed characters exist in one locked buffer only. It shows one dot per
//! character, never copies, cuts or drags, keeps no undo history and has no input method
//! support. Paste still works.
//!
//! The end of the field can show the active keyboard layout, the layout switcher: the
//! keyboard mark and the layout's short name. Clicking it sends a message, with which the
//! dialog switches to the next layout.
use super::widgets::{draw_icon, icons, line};
use crate::secret::SecretString;
use std::{cell::RefCell, rc::Rc};
use thornyui_app::{
    Event, EventCx, Key, LayoutCx, PaintCx, PointerButton, Size, Status, Widget,
    thornyui::{
        Bounds, FontFamily, FontWeight, Quad, TextAlign, TextStyle, TextWrap,
        anim::{Curve, Easing, Transition},
        controls::{Levels, field_surface},
        geometry::{coordinate, whole_pixels},
        theme::{CONTROL_RADIUS, LINE_HEIGHT, TEXT_CONTROL},
    },
};

const PADDING: f32 = 15.0;
const CARET_WIDTH: f32 = 1.0;
const DOT: f32 = 7.0;
const DOT_ADVANCE: f32 = 11.0;
/// The layout switcher's height, and the space around it inside the field.
const CHIP_HEIGHT: f32 = 26.0;
const CHIP_INSET: f32 = 6.0;
const CHIP_PADDING: f32 = 8.0;
const CHIP_ICON: f32 = 16.0;
const CHIP_GAP: f32 = 6.0;
const FADE: Transition = Transition::timed(
    std::time::Duration::from_millis(200),
    Easing::Out(Curve::Expo),
);

/// The layout switcher at the end of the field.
struct Switcher<M> {
    /// The layout's short name, such as `US` or `CZ`.
    code: String,
    /// The message a click sends; `None` when there is no other layout.
    message: Option<M>,
}

/// Whether the pointer is over the layout switcher.
#[derive(Default)]
struct Hover {
    switcher: bool,
}

/// A secret text field.
pub struct PasswordField<M> {
    secret: Rc<RefCell<SecretString>>,
    echo: bool,
    placeholder: String,
    on_edit: Option<M>,
    on_submit: Option<M>,
    switcher: Option<Switcher<M>>,
}

/// A field editing `secret`, masked unless `echo` is set.
pub fn password_field<M>(secret: Rc<RefCell<SecretString>>, echo: bool) -> PasswordField<M> {
    PasswordField {
        secret,
        echo,
        placeholder: String::new(),
        on_edit: None,
        on_submit: None,
        switcher: None,
    }
}

impl<M> PasswordField<M> {
    /// Text shown while the field is empty.
    #[must_use]
    pub fn placeholder(mut self, placeholder: impl Into<String>) -> Self {
        self.placeholder = placeholder.into();
        self
    }

    /// The message sent after every edit, so the dialog can repaint what depends on the field.
    #[must_use]
    pub fn on_edit(mut self, message: M) -> Self {
        self.on_edit = Some(message);
        self
    }

    /// The message sent when Enter is pressed.
    #[must_use]
    pub fn on_submit(mut self, message: M) -> Self {
        self.on_submit = Some(message);
        self
    }

    /// Shows the layout switcher with the layout `code`; a click sends `next`, or nothing when
    /// `next` is `None`.
    #[must_use]
    pub fn layout(mut self, code: impl Into<String>, next: Option<M>) -> Self {
        self.switcher = Some(Switcher {
            code: code.into(),
            message: next,
        });
        self
    }

    fn style(cx_theme: &thornyui_app::thornyui::Theme) -> TextStyle {
        TextStyle {
            size: cx_theme.text(TEXT_CONTROL),
            weight: FontWeight::MEDIUM,
            family: FontFamily::Sans,
            wrap: TextWrap::None,
            align: TextAlign::Start,
            direction: cx_theme.direction,
            max_lines: Some(1),
            line_height: LINE_HEIGHT,
        }
    }

    /// The layout switcher's box in a field at `bounds`, measured with `measure`.
    fn switcher_bounds(
        &self,
        bounds: Bounds,
        rtl: bool,
        measure: impl FnOnce(&str) -> f32,
    ) -> Option<Bounds> {
        let switcher = self.switcher.as_ref()?;
        let width = CHIP_PADDING * 2.0 + CHIP_ICON + CHIP_GAP + measure(&switcher.code).ceil();
        let x = if rtl {
            bounds.x + CHIP_INSET
        } else {
            bounds.right() - CHIP_INSET - width
        };
        Some(Bounds::new(
            x,
            bounds.y + (bounds.height - CHIP_HEIGHT) / 2.0,
            width,
            CHIP_HEIGHT,
        ))
    }
}

impl<M: Clone + 'static> PasswordField<M> {
    fn edited(&self, cx: &mut EventCx<'_, M>) -> Status {
        if let Some(message) = &self.on_edit {
            cx.emit(message.clone());
        }
        cx.request_paint();
        Status::Handled
    }

    fn over_switcher(&self, cx: &mut EventCx<'_, M>, x: f32, y: f32) -> bool {
        let bounds = cx.bounds();
        let theme = cx.theme().clone();
        let size = theme.text(12.0);
        let text = cx.text();
        self.switcher_bounds(bounds, theme.is_rtl(), |code| {
            text.measure(code, size, FontWeight::SEMIBOLD)
        })
        .is_some_and(|chip| chip.contains(x, y))
    }

    fn insert(&self, cx: &mut EventCx<'_, M>, text: &str) -> Status {
        let clean: String = text.chars().filter(|c| !c.is_control()).collect();
        if clean.is_empty() {
            return Status::Handled;
        }
        // A full buffer drops the input rather than reallocating.
        self.secret.borrow_mut().push_str(&clean);
        self.edited(cx)
    }
}

impl<M: Clone + 'static> Widget<M> for PasswordField<M> {
    fn measure(&mut self, cx: &mut LayoutCx<'_>, available: Size) -> Size {
        let width = if available.width.is_finite() {
            available.width
        } else {
            240.0
        };
        Size::new(width, coordinate(cx.theme().search_height()))
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one field drawn back to front: well, layout switcher, text and caret"
    )]
    fn paint(&self, cx: &mut PaintCx<'_>) {
        let theme = cx.theme().clone();
        let bounds = cx.bounds();
        let focused = cx.has_focus();
        let rtl = theme.is_rtl();
        let radius = coordinate(CONTROL_RADIUS);
        let hovered = cx.is_hovered();
        let over_switcher = cx.state::<Hover>().is_some_and(|hover| hover.switcher) && hovered;
        let levels = Levels {
            hover: cx.animate(
                "hover",
                f32::from(u8::from(hovered && !over_switcher)),
                &FADE,
            ),
            press: 0.0,
        };
        let edge = cx.animate("focus", f32::from(u8::from(focused)), &FADE);
        field_surface(cx.scene(), bounds, &theme, radius, levels, edge);
        let switcher = {
            let size = theme.text(12.0);
            let text = cx.text();
            self.switcher_bounds(bounds, rtl, |code| {
                text.measure(code, size, FontWeight::SEMIBOLD)
            })
        };
        if let (Some(chip), Some(switcher)) = (switcher, &self.switcher) {
            let lit = cx.animate("switcher", f32::from(u8::from(over_switcher)), &FADE);
            let mut fill = theme.hover;
            fill.alpha *= 0.6 + 0.4 * lit;
            cx.scene().quad(Quad::filled(chip, fill).rounded(radius));
            let color = if switcher.message.is_some() {
                theme.text_primary
            } else {
                theme.text_secondary
            };
            let (icon_x, code_x) = if rtl {
                (
                    chip.right() - CHIP_PADDING - CHIP_ICON,
                    chip.x + CHIP_PADDING,
                )
            } else {
                (
                    chip.x + CHIP_PADDING,
                    chip.x + CHIP_PADDING + CHIP_ICON + CHIP_GAP,
                )
            };
            draw_icon(
                cx,
                icons::KEYBOARD,
                Bounds::new(icon_x, chip.y, CHIP_ICON, chip.height),
                CHIP_ICON,
                color,
            );
            line(
                cx,
                Bounds::new(
                    code_x,
                    chip.y,
                    chip.width - CHIP_PADDING * 2.0 - CHIP_ICON - CHIP_GAP + 1.0,
                    chip.height,
                ),
                &switcher.code,
                12.0,
                FontWeight::SEMIBOLD,
                color,
            );
        }
        let end = switcher.map_or(PADDING, |chip| chip.width + CHIP_INSET + 8.0);
        let content = if rtl {
            Bounds::new(
                bounds.x + end,
                bounds.y,
                (bounds.width - end - PADDING).max(0.0),
                bounds.height,
            )
        } else {
            Bounds::new(
                bounds.x + PADDING,
                bounds.y,
                (bounds.width - end - PADDING).max(0.0),
                bounds.height,
            )
        };
        let secret = self.secret.borrow();
        let empty = secret.is_empty();
        let count = secret.chars();
        let shown = if self.echo && !empty {
            Some(secret.as_str().to_owned())
        } else {
            None
        };
        drop(secret);
        let style = Self::style(&theme);
        let line_height = style.size * LINE_HEIGHT;
        let line_top = content.y + (content.height - line_height) / 2.0;
        let (scene, text) = cx.scene_and_text();
        scene.push_clip(content);
        let width = if empty {
            if !self.placeholder.is_empty() {
                let layout = text.layout_text(&self.placeholder, &style, None, scene.scale());
                let x = if rtl {
                    content.right() - layout.width()
                } else {
                    content.x
                };
                scene.text_layout(&layout, x, line_top, theme.text_muted);
            }
            0.0
        } else if let Some(shown) = shown {
            let layout = text.layout_text(&shown, &style, None, scene.scale());
            let width = layout.width();
            // Long text scrolls so the end, where typing happens, stays visible.
            let offset = (width + CARET_WIDTH - content.width).max(0.0);
            scene.text_layout(&layout, content.x - offset, line_top, theme.text_primary);
            width - offset
        } else {
            // Whole physical pixels, so every dot is the same distance from the last.
            let advance = whole_pixels(DOT_ADVANCE, scene.scale());
            #[expect(
                clippy::cast_precision_loss,
                reason = "secrets are far shorter than f32's exact integer range"
            )]
            let total = count as f32 * advance;
            let offset = (total + CARET_WIDTH - content.width).max(0.0);
            let top = line_top + (line_height - DOT) / 2.0;
            for index in 0..count {
                #[expect(clippy::cast_precision_loss, reason = "as above")]
                let left = content.x - offset + index as f32 * advance + (advance - DOT) / 2.0;
                if left + DOT < content.x || left > content.right() {
                    continue;
                }
                scene.quad(
                    Quad::filled(Bounds::new(left, top, DOT, DOT), theme.text_primary)
                        .rounded(DOT / 2.0),
                );
            }
            total - offset
        };
        if focused {
            let x = if rtl && empty {
                content.right() - CARET_WIDTH
            } else {
                content.x + width
            };
            scene.fill(
                Bounds::new(x, line_top, CARET_WIDTH, line_height),
                theme.text_primary,
            );
        }
        scene.pop_clip();
    }

    fn event(&mut self, cx: &mut EventCx<'_, M>, event: &Event) -> Status {
        match event {
            Event::FocusGained | Event::FocusLost => {
                cx.request_paint();
                Status::Handled
            }
            Event::PointerMoved { x, y } => {
                let over = self.over_switcher(cx, *x, *y);
                let hover = cx.state_mut::<Hover>();
                if hover.switcher != over {
                    hover.switcher = over;
                    cx.request_paint();
                }
                Status::Ignored
            }
            Event::PointerLeft => {
                cx.state_mut::<Hover>().switcher = false;
                cx.request_paint();
                Status::Ignored
            }
            Event::PointerPressed {
                x,
                y,
                button: PointerButton::Left,
                ..
            } => {
                if self.over_switcher(cx, *x, *y)
                    && let Some(message) = self.switcher.as_ref().and_then(|s| s.message.clone())
                {
                    cx.emit(message);
                }
                cx.request_focus();
                Status::Handled
            }
            Event::PointerPressed { .. } => {
                cx.request_focus();
                Status::Handled
            }
            Event::Key(key) if key.pressed => match &key.key {
                Key::Backspace if key.modifiers.control => {
                    self.secret.borrow_mut().clear();
                    self.edited(cx)
                }
                Key::Backspace => {
                    self.secret.borrow_mut().pop();
                    self.edited(cx)
                }
                Key::Character(c) if key.modifiers.control && c.eq_ignore_ascii_case("u") => {
                    self.secret.borrow_mut().clear();
                    self.edited(cx)
                }
                Key::Character(c) if key.modifiers.control && c.eq_ignore_ascii_case("v") => {
                    cx.request_paste();
                    Status::Handled
                }
                Key::Enter => match &self.on_submit {
                    Some(message) if !key.repeat => {
                        cx.emit(message.clone());
                        Status::Handled
                    }
                    _ => Status::Ignored,
                },
                // Copying, cutting and selecting have nothing to act on.
                Key::Character(_) if key.modifiers.command() => Status::Handled,
                _ => Status::Ignored,
            },
            Event::Text(typed) => self.insert(cx, typed),
            Event::Paste(pasted) => self.insert(cx, pasted),
            _ => Status::Ignored,
        }
    }

    fn interactive(&self) -> bool {
        true
    }

    fn focusable(&self) -> bool {
        true
    }

    fn accepts_text(&self) -> bool {
        true
    }

    fn flex(&self, axis: thornyui_app::Axis) -> f32 {
        match axis {
            thornyui_app::Axis::Horizontal => 1.0,
            thornyui_app::Axis::Vertical => 0.0,
        }
    }
}

impl<M: Clone + 'static> From<PasswordField<M>> for thornyui_app::Element<M> {
    fn from(field: PasswordField<M>) -> Self {
        Self::new(field)
    }
}
