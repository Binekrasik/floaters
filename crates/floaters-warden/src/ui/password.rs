//! A masked text field whose text never leaves locked memory.
//!
//! The field edits a [`SecretString`] it shares with the dialog instead of reporting each edit as
//! a `String` message, so typed characters exist in one locked buffer only. It shows one bullet
//! per character, never copies, cuts or drags, keeps no undo history and has no input method
//! support. Paste still works.
use crate::secret::SecretString;
use std::{cell::RefCell, rc::Rc};
use thornyui_app::{
    Event, EventCx, Key, LayoutCx, PaintCx, Size, Status, Widget,
    thornyui::{
        Bounds, FontWeight, TextAlign, TextStyle, TextWrap,
        controls::{ControlState, flat_control},
        geometry::coordinate,
        theme::{LINE_HEIGHT, TEXT_CONTROL},
    },
};

const PADDING: f32 = 12.0;
const UNDERLINE: f32 = 2.0;
const CARET_WIDTH: f32 = 1.0;
const BULLET: char = '\u{2022}';

/// A secret text field.
pub struct PasswordField<M> {
    secret: Rc<RefCell<SecretString>>,
    echo: bool,
    placeholder: String,
    on_edit: Option<M>,
    on_submit: Option<M>,
}

/// A field editing `secret`, masked unless `echo` is set.
pub fn password_field<M>(secret: Rc<RefCell<SecretString>>, echo: bool) -> PasswordField<M> {
    PasswordField {
        secret,
        echo,
        placeholder: String::new(),
        on_edit: None,
        on_submit: None,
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

    fn style(cx_theme: &thornyui_app::thornyui::Theme) -> TextStyle {
        TextStyle {
            size: cx_theme.text(TEXT_CONTROL),
            weight: FontWeight::NORMAL,
            wrap: TextWrap::None,
            align: TextAlign::Start,
            direction: cx_theme.direction,
            max_lines: Some(1),
            line_height: LINE_HEIGHT,
        }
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

    fn paint(&self, cx: &mut PaintCx<'_>) {
        let theme = cx.theme().clone();
        let bounds = cx.bounds();
        let focused = cx.has_focus();
        cx.scene().fill(bounds, theme.tile_fill);
        let overlay = ControlState {
            hovered: cx.is_hovered() && !focused,
            selected: false,
            focused: cx.focus_visible(),
        };
        flat_control(cx.scene(), bounds, &theme, overlay);
        if focused {
            cx.scene().fill(
                Bounds::new(
                    bounds.x,
                    bounds.bottom() - UNDERLINE,
                    bounds.width,
                    UNDERLINE,
                ),
                theme.accent,
            );
        }
        let content = bounds.inset(PADDING, 0.0);
        let secret = self.secret.borrow();
        let (shown, color) = if secret.is_empty() {
            (self.placeholder.clone(), theme.text_secondary)
        } else if self.echo {
            (secret.as_str().to_owned(), theme.text_primary)
        } else {
            (
                std::iter::repeat_n(BULLET, secret.chars()).collect(),
                theme.text_primary,
            )
        };
        drop(secret);
        let style = Self::style(&theme);
        let (scene, text) = cx.scene_and_text();
        let layout = text.layout_text(&shown, &style, None, scene.scale());
        let line_top = content.y + (content.height - layout.line_height()) / 2.0;
        // Long secrets scroll so the end, where typing happens, stays visible.
        let typed = color == theme.text_primary;
        let width = if typed { layout.width() } else { 0.0 };
        let offset = (width + CARET_WIDTH - content.width).max(0.0);
        scene.push_clip(content);
        if !shown.is_empty() {
            scene.text_layout(&layout, content.x - offset, line_top, color);
        }
        if focused {
            scene.fill(
                Bounds::new(
                    content.x - offset + width,
                    line_top,
                    CARET_WIDTH,
                    layout.line_height(),
                ),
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
