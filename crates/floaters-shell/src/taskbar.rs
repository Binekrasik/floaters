//! Taskbar view: the Start button, one button per window on the workspace, and show desktop.
//!
//! Children are absolutely positioned from [`layout::task_slots`], the same rectangles the
//! compositor receives as minimize targets.
use crate::{layout, shell::Shell};
use floaters_ipc::{Snapshot, Window as DesktopWindow, WindowAction};
use gpui::{
    Context, DisplayId, Div, ElementId, Entity, Rgba, SharedString, Stateful, Subscription, Window,
    div, prelude::*, px, rgb, rgba,
};

const BAR_COLOR: u32 = 0x1e1c_1bbe;
const START_ACTIVE_COLOR: u32 = 0x4842_3bff;
const TASK_HIGHLIGHT_COLOR: u32 = 0x3f39_34ff;
const ACCENT_COLOR: u32 = 0xe1a0_42ff;

pub(crate) struct Taskbar {
    shell: Entity<Shell>,
    display: DisplayId,
    _shell_changes: Subscription,
    _bounds_changes: Subscription,
}

impl Taskbar {
    pub(crate) fn new(
        shell: Entity<Shell>,
        display: DisplayId,
        window: &mut Window,
        cx: &mut Context<'_, Self>,
    ) -> Self {
        let shell_changes = cx.observe(&shell, |_, _, cx| cx.notify());
        let bounds_changes = cx.observe_window_bounds(window, |this, window, cx| {
            let width = layout::whole_pixels(window.viewport_size().width);
            let display = this.display;
            this.shell
                .update(cx, |shell, cx| shell.panel_resized(display, width, cx));
        });
        Self {
            shell,
            display,
            _shell_changes: shell_changes,
            _bounds_changes: bounds_changes,
        }
    }

    fn toggle_launcher(&self, cx: &mut Context<'_, Self>) {
        let display = self.display;
        self.shell
            .update(cx, |shell, cx| shell.toggle_launcher(display, cx));
    }

    fn window_action(&self, action: WindowAction, window: Option<u64>, cx: &mut Context<'_, Self>) {
        self.shell
            .update(cx, |shell, cx| shell.window_action(action, window, cx));
    }
}

struct TaskModel {
    window: u64,
    x: u32,
    width: u32,
    title: SharedString,
    active: bool,
    minimized: bool,
}

fn task_models(snapshot: &Snapshot, panel_width: u32) -> Vec<TaskModel> {
    layout::task_slots(snapshot, panel_width)
        .into_iter()
        .filter_map(|slot| {
            let window = snapshot
                .windows
                .iter()
                .find(|window| window.id == slot.window)?;
            Some(TaskModel {
                window: slot.window,
                x: slot.x,
                width: slot.width,
                title: task_title(window),
                active: snapshot.focused == Some(slot.window) && !window.minimized,
                minimized: window.minimized,
            })
        })
        .collect()
}

fn task_title(window: &DesktopWindow) -> SharedString {
    let title = if window.title.is_empty() {
        &window.app_id
    } else {
        &window.title
    };
    SharedString::from(title.clone())
}

impl Render for Taskbar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let panel_width = layout::whole_pixels(window.viewport_size().width);
        let shell = self.shell.read(cx);
        let menu_open = shell.launcher_open();
        let tasks = task_models(&shell.snapshot, panel_width);
        div()
            .relative()
            .size_full()
            .bg(rgba(BAR_COLOR))
            .child(start_button(menu_open, cx))
            .children(tasks.into_iter().map(|task| task_button(task, cx)))
            .child(desktop_button(panel_width, cx))
    }
}

fn start_button(menu_open: bool, cx: &Context<'_, Taskbar>) -> Stateful<Div> {
    let highlight = rgba(START_ACTIVE_COLOR);
    div()
        .id("start")
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .w(layout::pixels(layout::START_WIDTH))
        .h_full()
        .pl(px(16.0))
        .flex()
        .items_center()
        .text_size(px(15.0))
        .text_color(Rgba::from(rgb(0xf5_f5f5)))
        .when(menu_open, |this| this.bg(highlight))
        .hover(|style| style.bg(highlight))
        .on_click(cx.listener(|this, _, _, cx| this.toggle_launcher(cx)))
        .child("Start")
}

fn task_button(task: TaskModel, cx: &Context<'_, Taskbar>) -> Stateful<Div> {
    let TaskModel {
        window,
        x,
        width,
        title,
        active,
        minimized,
    } = task;
    let highlight = rgba(TASK_HIGHLIGHT_COLOR);
    let title_color = if minimized {
        rgb(0x9c_9793)
    } else {
        rgb(0xf2_f2f2)
    };
    div()
        .id(ElementId::NamedInteger("task".into(), window))
        .absolute()
        .left(layout::pixels(x))
        .top(px(0.0))
        .w(layout::pixels(width))
        .h_full()
        .px(px(10.0))
        .flex()
        .items_center()
        .text_size(px(14.0))
        .text_color(title_color)
        .when(active, |this| this.bg(highlight))
        .hover(|style| style.bg(highlight))
        .on_click(cx.listener(move |this, _, _, cx| {
            this.shell
                .update(cx, |shell, cx| shell.toggle_task(window, cx));
        }))
        .on_aux_click(cx.listener(move |this, event: &gpui::ClickEvent, _, cx| {
            if event.is_right_click() {
                this.window_action(WindowAction::Close, Some(window), cx);
            }
        }))
        .child(div().flex_1().truncate().child(title))
        .child(
            div()
                .absolute()
                .left(px(5.0))
                .right(px(5.0))
                .top(layout::pixels(layout::BAR_HEIGHT - 3))
                .h(if active { px(3.0) } else { px(1.0) })
                .bg(rgba(ACCENT_COLOR)),
        )
}

fn desktop_button(panel_width: u32, cx: &Context<'_, Taskbar>) -> Stateful<Div> {
    div()
        .id("show-desktop")
        .absolute()
        .left(layout::pixels(
            panel_width.saturating_sub(layout::DESKTOP_WIDTH),
        ))
        .top(px(0.0))
        .w(layout::pixels(layout::DESKTOP_WIDTH))
        .h_full()
        .pl(px(6.0))
        .flex()
        .items_center()
        .text_size(px(13.0))
        .text_color(rgb(0xdc_dcdc))
        .on_click(cx.listener(|this, _, _, cx| {
            this.window_action(WindowAction::ShowDesktop, None, cx);
        }))
        .child("Desktop")
}
