//! Launcher view: a query field over a keyboard- and pointer-driven list of applications.
//!
//! The launcher closes on Escape, on keyboard focus loss and on the compositor's outside-click
//! dismissal. The compositor grants it exclusive keyboard focus while mapped.
use crate::{
    layout,
    shell::{LauncherState, Shell},
};
use gpui::{
    ClickEvent, Context, ElementId, Entity, FocusHandle, KeyDownEvent, ScrollWheelEvent,
    SharedString, Subscription, Window, div, prelude::*, px, rgb, rgba,
};

const MENU_COLOR: u32 = 0x2b28_25d2;
const QUERY_COLOR: u32 = 0x433e_39ff;
const SELECTED_COLOR: u32 = 0x6e4f_2bff;
const ICON_COLOR: u32 = 0xca8b_37ff;

pub(crate) struct Launcher {
    shell: Entity<Shell>,
    focus: FocusHandle,
    _shell_changes: Subscription,
    _activation: Subscription,
}

impl Launcher {
    pub(crate) fn new(
        shell: Entity<Shell>,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let shell_changes = cx.observe(&shell, |_, _, cx| cx.notify());
        let activation = cx.observe_window_activation(window, |this, window, cx| {
            if !window.is_window_active() {
                this.shell.update(cx, Shell::close_launcher);
            }
        });
        let focus = cx.focus_handle();
        focus.focus(window, cx);
        Self {
            shell,
            focus,
            _shell_changes: shell_changes,
            _activation: activation,
        }
    }

    fn key_down(&mut self, event: &KeyDownEvent, window: &Window, cx: &mut Context<'_, Self>) {
        let keystroke = event.keystroke.clone();
        let rows = layout::visible_rows(layout::whole_pixels(window.viewport_size().height)).max(1);
        self.shell
            .update(cx, |shell, cx| match keystroke.key.as_str() {
                "escape" => shell.close_launcher(cx),
                "enter" | "kp_enter" => shell.launch_selected(cx),
                "up" => shell.move_selection(-1, rows, cx),
                "down" => shell.move_selection(1, rows, cx),
                "pageup" => shell.move_selection(-layout::PAGE_ROWS, rows, cx),
                "pagedown" => shell.move_selection(layout::PAGE_ROWS, rows, cx),
                "backspace" => shell.edit_query(
                    |query| {
                        query.pop();
                    },
                    cx,
                ),
                _ => {
                    if let Some(text) = keystroke.key_char.filter(|text| !text.is_empty()) {
                        shell.edit_query(
                            move |query| {
                                query.extend(
                                    text.chars().filter(|character| !character.is_control()),
                                );
                            },
                            cx,
                        );
                    }
                }
            });
    }

    fn scroll(&mut self, event: &ScrollWheelEvent, window: &Window, cx: &mut Context<'_, Self>) {
        let delta = event.delta.pixel_delta(px(16.0)).y;
        // GPUI reports content motion, so a downward wheel has a negative delta.
        if delta != px(0.0) {
            let step = if delta < px(0.0) { 1 } else { -1 };
            let rows =
                layout::visible_rows(layout::whole_pixels(window.viewport_size().height)).max(1);
            self.shell
                .update(cx, |shell, cx| shell.move_selection(step, rows, cx));
        }
    }
}

impl Render for Launcher {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let viewport = window.viewport_size();
        let (width, height) = (
            layout::whole_pixels(viewport.width),
            layout::whole_pixels(viewport.height),
        );
        let shell = self.shell.read(cx);
        let launcher = shell.launcher.as_ref();
        let matches = shell.matching_apps();
        let list = launcher
            .map(|launcher| list_rows(launcher, &matches, width, height, cx))
            .unwrap_or_default();
        let empty_message = if !list.is_empty() {
            None
        } else if shell.applications_loading() {
            Some("Loading applications...")
        } else {
            Some("No applications found")
        };
        let query = launcher
            .map(|launcher| launcher.query.clone())
            .filter(|query| !query.is_empty())
            .unwrap_or_else(|| "Type to search apps...".to_owned());
        let status = launcher
            .and_then(|launcher| launcher.status.clone())
            .unwrap_or_else(|| "Enter to open     Esc to close".to_owned());
        div()
            .id("launcher")
            .relative()
            .size_full()
            .track_focus(&self.focus)
            .bg(rgba(MENU_COLOR))
            .on_key_down(cx.listener(|this, event, window, cx| this.key_down(event, window, cx)))
            .on_scroll_wheel(cx.listener(|this, event, window, cx| this.scroll(event, window, cx)))
            .child(label(
                "Applications",
                (20, 12, width.saturating_sub(40), 36),
                24.0,
                0xf8_f8f8,
            ))
            .child(
                div()
                    .absolute()
                    .left(px(16.0))
                    .top(px(60.0))
                    .w(layout::pixels(width.saturating_sub(32)))
                    .h(px(36.0))
                    .bg(rgba(QUERY_COLOR))
                    .child(label(
                        query,
                        (12, 0, width.saturating_sub(56), 36),
                        15.0,
                        0xec_ecec,
                    )),
            )
            .children(list)
            .when_some(empty_message, |this, message| {
                this.child(label(
                    message,
                    (24, layout::LIST_TOP, width.saturating_sub(48), 44),
                    16.0,
                    0xca_caca,
                ))
            })
            .child(label(
                status,
                (20, height.saturating_sub(32), width.saturating_sub(40), 28),
                12.0,
                0xb4_b4b4,
            ))
    }
}

/// A single line of text in an absolute `(x, y, width, height)` rectangle, vertically centered.
fn label(
    text: impl Into<SharedString>,
    (x, y, width, height): (u32, u32, u32, u32),
    size: f32,
    color: u32,
) -> impl IntoElement {
    div()
        .absolute()
        .left(layout::pixels(x))
        .top(layout::pixels(y))
        .w(layout::pixels(width))
        .h(layout::pixels(height))
        .flex()
        .items_center()
        .text_size(px(size))
        .text_color(rgb(color))
        .child(div().flex_1().truncate().child(text.into()))
}

fn list_rows(
    launcher: &LauncherState,
    matches: &[&crate::catalog::Application],
    width: u32,
    height: u32,
    cx: &Context<'_, Launcher>,
) -> Vec<gpui::AnyElement> {
    let position = launcher.position;
    matches
        .iter()
        .enumerate()
        .skip(position.first)
        .take(layout::visible_rows(height))
        .map(|(index, app)| {
            let offset = u32::try_from(index - position.first).expect("visible rows fit u32");
            let row_y = layout::LIST_TOP + offset * layout::ROW_HEIGHT;
            let initial: String = app.name.chars().take(1).collect();
            let name = SharedString::from(app.name.clone());
            div()
                .id(ElementId::NamedInteger("app".into(), index as u64))
                .absolute()
                .left(px(8.0))
                .top(layout::pixels(row_y))
                .w(layout::pixels(width.saturating_sub(16)))
                .h(layout::pixels(layout::ROW_HEIGHT))
                .when(index == position.selected, |this| {
                    this.bg(rgba(SELECTED_COLOR))
                })
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.shell
                        .update(cx, |shell, cx| shell.select_and_launch(index, cx));
                }))
                .child(
                    div()
                        .absolute()
                        .left(px(12.0))
                        .top(px(8.0))
                        .size(px(28.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .bg(rgba(ICON_COLOR))
                        .text_size(px(16.0))
                        .text_color(rgb(0xff_ffff))
                        .child(SharedString::from(initial)),
                )
                .child(label(
                    name,
                    (54, 0, width.saturating_sub(82), layout::ROW_HEIGHT),
                    16.0,
                    0xf8_f8f8,
                ))
                .into_any_element()
        })
        .collect()
}
