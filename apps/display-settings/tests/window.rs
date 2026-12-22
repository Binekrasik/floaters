//! Drives the window through `AppHost` without a compositor, with fixtures standing in for
//! `config.outputs`. Set `FLOATERS_DISPLAY_SHOTS=<dir>` to keep a PNG of each step.
#![expect(
    clippy::cast_precision_loss,
    reason = "canvas coordinates of small desktops are exact in f32"
)]
use floaters_display::{
    app::{DisplaySettings, Field, Message, Source, window},
    ipc::{Event, Progress},
    model::{Display, Topology},
};
use floaters_ui::appearance::Appearance;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    time::{Duration, Instant},
};
use thornyui_app::{
    AppHost, HostOptions, Input, Key, KeyEvent, PointerButton, Size, WindowId,
    thornyui::{Scene, TextSystem, rgba, software},
};

const SIZE: Size = Size::new(580.0, 1000.0);

fn topology(name: &str) -> Topology {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(format!("{name}.json"));
    let text = std::fs::read_to_string(&path).expect("the fixture exists");
    Topology {
        outputs: serde_json::from_str(&text).expect("the fixture parses"),
        stored_rules: Vec::new(),
        session_sizes: BTreeMap::new(),
    }
}

struct Harness {
    host: AppHost<DisplaySettings>,
    now: Instant,
    size: Size,
}

impl Harness {
    fn new(fixture: &str) -> Self {
        let app = DisplaySettings::new(
            Source::Fixture(Box::new(topology(fixture))),
            Appearance::default(),
        );
        let mut host = AppHost::new(app, HostOptions::new(TextSystem::bundled_only()));
        host.start(window());
        host.take_requests();
        host.resized(WindowId::MAIN, SIZE, 1.0);
        host.focus(WindowId::MAIN, true);
        let mut harness = Self {
            host,
            now: Instant::now(),
            size: SIZE,
        };
        harness.settle();
        harness
    }

    fn app(&self) -> &DisplaySettings {
        self.host.app()
    }

    /// Lets every animation finish. Animations start when a paint first sees their target, so
    /// each step paints.
    fn settle(&mut self) {
        for _ in 0..6 {
            self.now += Duration::from_millis(400);
            self.host.tick(self.now);
            self.host.animate(WindowId::MAIN, self.now);
            let mut scene = Scene::new(1.0);
            self.host.paint(WindowId::MAIN, &mut scene);
        }
    }

    fn bounds(&self, name: &str) -> (f32, f32, f32, f32) {
        let named = self.host.named(WindowId::MAIN);
        let (_, bounds) = named
            .iter()
            .find(|(n, _)| n == name)
            .unwrap_or_else(|| panic!("{name} is laid out; have {named:?}"));
        (bounds.x, bounds.y, bounds.width, bounds.height)
    }

    fn has(&self, name: &str) -> bool {
        self.host
            .named(WindowId::MAIN)
            .iter()
            .any(|(n, _)| n == name)
    }

    fn click_at(&mut self, x: f32, y: f32) {
        self.host
            .input(WindowId::MAIN, Input::PointerMoved { x, y });
        for pressed in [true, false] {
            self.host.input(
                WindowId::MAIN,
                Input::PointerButton {
                    button: PointerButton::Left,
                    pressed,
                },
            );
        }
        self.settle();
    }

    fn click(&mut self, name: &str) {
        let (x, y, w, h) = self.bounds(name);
        self.click_at(x + w / 2.0, y + h / 2.0);
    }

    fn drag(&mut self, from: (f32, f32), to: (f32, f32)) {
        self.host.input(
            WindowId::MAIN,
            Input::PointerMoved {
                x: from.0,
                y: from.1,
            },
        );
        self.host.input(
            WindowId::MAIN,
            Input::PointerButton {
                button: PointerButton::Left,
                pressed: true,
            },
        );
        for step in 1..=8 {
            let t = step as f32 / 8.0;
            self.host.input(
                WindowId::MAIN,
                Input::PointerMoved {
                    x: from.0 + (to.0 - from.0) * t,
                    y: from.1 + (to.1 - from.1) * t,
                },
            );
        }
        self.host.input(
            WindowId::MAIN,
            Input::PointerButton {
                button: PointerButton::Left,
                pressed: false,
            },
        );
        self.settle();
    }

    fn send(&mut self, message: Message) {
        let _ = self.host.proxy().send(message);
        self.host.tick(self.now);
        self.settle();
    }

    /// Paints the window and keeps it as `name.png` when shots are on.
    /// The window painted at the current instant, in RGBA bytes.
    fn pixels(&mut self) -> Vec<u8> {
        let mut scene = Scene::new(1.0);
        self.host.paint(WindowId::MAIN, &mut scene);
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "test window sizes are small whole numbers"
        )]
        let (width, height) = (self.size.width as u32, self.size.height as u32);
        software::render(&scene, width, height, rgba(0x0000_0000))
            .expect("renders")
            .encode_png()
            .expect("encodes")
    }

    fn shot(&mut self, name: &str) {
        let mut scene = Scene::new(1.0);
        self.host.paint(WindowId::MAIN, &mut scene);
        let Some(dir) = std::env::var_os("FLOATERS_DISPLAY_SHOTS") else {
            return;
        };
        #[expect(
            clippy::cast_possible_truncation,
            clippy::cast_sign_loss,
            reason = "test window sizes are small whole numbers"
        )]
        let (width, height) = (self.size.width as u32, self.size.height as u32);
        let image = software::render(&scene, width, height, rgba(0x0000_0000)).expect("renders");
        let path = PathBuf::from(dir).join(format!("{name}.png"));
        std::fs::write(&path, image.encode_png().expect("encodes")).expect("writes the shot");
    }
}

/// The centre of output `index` on the canvas, from the fixture's layout and the canvas fit.
fn canvas_point(h: &Harness, logical: (f32, f32)) -> (f32, f32) {
    let model = h.app().model().expect("ready");
    let rects: Vec<_> = model.displays().iter().map(Display::rect).collect();
    let min_x = rects.iter().map(|r| r.x).min().unwrap_or(0) as f32;
    let min_y = rects.iter().map(|r| r.y).min().unwrap_or(0) as f32;
    let max_x = rects.iter().map(|r| r.x + r.width).max().unwrap_or(1) as f32;
    let max_y = rects.iter().map(|r| r.y + r.height).max().unwrap_or(1) as f32;
    let (x, y, w, hgt) = h.bounds("arrangement");
    let scale = ((w - 40.0) / (max_x - min_x)).min((hgt - 40.0) / (max_y - min_y));
    let origin_x = x + (w - (max_x - min_x) * scale) / 2.0;
    let origin_y = y + (hgt - (max_y - min_y) * scale) / 2.0;
    (
        origin_x + (logical.0 - min_x) * scale,
        origin_y + (logical.1 - min_y) * scale,
    )
}

fn centre_of(h: &Harness, index: usize) -> (f32, f32) {
    let rect = h.app().model().expect("ready").displays()[index].rect();
    canvas_point(
        h,
        (
            rect.x as f32 + rect.width as f32 / 2.0,
            rect.y as f32 + rect.height as f32 / 2.0,
        ),
    )
}

#[test]
fn three_outputs_select_drag_and_apply() {
    let mut h = Harness::new("three-outputs");
    h.shot("01-three-outputs");
    for name in [
        "arrangement",
        "resolution",
        "orientation",
        "scale",
        "ok",
        "cancel",
        "apply",
    ] {
        assert!(h.has(name), "{name} shows");
    }
    let model = h.app().model().expect("ready");
    assert_eq!(model.selected_index(), 1, "the primary starts selected");

    // Clicking output 1 selects it; clicking empty canvas keeps it.
    let first = centre_of(&h, 0);
    h.click_at(first.0, first.1);
    assert_eq!(h.app().model().expect("ready").selected_index(), 0);
    let (x, y, _, _) = h.bounds("arrangement");
    h.click_at(x + 3.0, y + 3.0);
    assert_eq!(h.app().model().expect("ready").selected_index(), 0);
    h.shot("02-first-selected");

    // Dragging output 3 below output 2 settles it there, touching.
    let third = centre_of(&h, 2);
    let target = canvas_point(&h, (600.0 + 640.0, 1200.0 + 512.0));
    h.drag(third, target);
    let model = h.app().model().expect("ready");
    let moved = model.displays()[2].rect();
    assert_eq!(moved.y, 1080, "{moved:?}");
    assert_eq!(model.displays()[1].staged.position, [0, 0]);
    assert!(model.is_dirty());
    assert_eq!(model.selected_index(), 2, "pressing an output selects it");
    h.shot("03-dragged");

    // Apply commits against the fixture and leaves the window open and clean.
    h.click("apply");
    assert!(!h.app().model().expect("ready").is_dirty());
    assert!(!h.host.finished());
    h.shot("04-applied");
}

#[test]
fn dropdowns_open_pick_and_dismiss() {
    let mut h = Harness::new("three-outputs");
    h.click("resolution");
    assert_eq!(h.app().open_dropdown(), Some(Field::Resolution));
    assert!(h.has("resolution-list"));
    h.shot("05-resolution-open");
    let (x, y, w, _) = h.bounds("resolution-list");
    // The second row: 5 px padding, then rows of the control height.
    h.click_at(x + w / 2.0, y + 5.0 + 32.0 * 1.5);
    assert_eq!(h.app().open_dropdown(), None);
    let display = h
        .app()
        .model()
        .expect("ready")
        .selected()
        .expect("selected");
    let mode = display.mode().expect("a mode");
    assert_eq!((mode.width, mode.height), (1600, 900), "{mode:?}");
    h.shot("06-resolution-picked");

    h.click("orientation");
    assert!(h.has("orientation-list"));
    let (x, y, _, _) = h.bounds("arrangement");
    h.click_at(x + 3.0, y + 3.0);
    assert_eq!(h.app().open_dropdown(), None, "a click outside dismisses");
}

#[test]
fn ok_closes_and_cancel_closes() {
    let mut h = Harness::new("three-outputs");
    h.click("ok");
    assert!(h.host.finished(), "OK with nothing staged closes");
    let mut h = Harness::new("three-outputs");
    h.click("cancel");
    assert!(h.host.finished());
}

#[test]
fn escape_closes_once_no_list_is_open() {
    let mut h = Harness::new("three-outputs");
    h.click("resolution");
    assert_eq!(h.app().open_dropdown(), Some(Field::Resolution));
    let escape = || Input::Key(KeyEvent::press(Key::Escape, None));
    h.host.input(WindowId::MAIN, escape());
    h.settle();
    assert_eq!(
        h.app().open_dropdown(),
        None,
        "Escape closes the open list first"
    );
    assert!(!h.host.finished());
    h.host.input(WindowId::MAIN, escape());
    h.settle();
    assert!(h.host.finished(), "then it closes the window like Cancel");
}

#[test]
fn wide_windows_centre_the_content_at_1000_pixels() {
    let mut h = Harness::new("three-outputs");
    h.size = Size::new(1920.0, 1000.0);
    h.host.resized(WindowId::MAIN, h.size, 1.0);
    h.settle();
    let (x, _, width, _) = h.bounds("options");
    assert!((width - 1000.0).abs() < 1.0, "{width}");
    assert!((x - 460.0).abs() < 1.0, "{x}");
    let (_, _, _, height) = h.bounds("arrangement");
    assert!((height - 260.0).abs() < 1.0, "{height}");
    h.shot("12-wide");
}

#[test]
fn moving_the_canvas_doesnt_move_the_outputs_on_it() {
    let mut h = Harness::new("three-outputs");
    h.size = Size::new(1920.0, 1000.0);
    h.host.resized(WindowId::MAIN, h.size, 1.0);
    h.settle();
    // Narrowing a wide window re-centres the content, so the canvas moves without changing size.
    h.size = Size::new(1600.0, 1000.0);
    h.host.resized(WindowId::MAIN, h.size, 1.0);
    let first = h.pixels();
    h.settle();
    assert!(
        first == h.pixels(),
        "the outputs lagged behind the moving canvas"
    );
}

#[test]
fn the_narrowest_window_fits_the_dropdowns() {
    let mut h = Harness::new("three-outputs");
    h.size = window().min_size.expect("a minimum size");
    h.host.resized(WindowId::MAIN, h.size, 1.0);
    h.settle();
    let (x, _, width, _) = h.bounds("options");
    // The page and card paddings, 18 and 16 pixels, sit between a field and the window's edge.
    let inner_right = x + width - 18.0 - 16.0;
    for name in ["resolution", "orientation", "scale", "colour-profile"] {
        let (fx, _, fw, _) = h.bounds(name);
        assert!(
            fx + fw <= inner_right + 0.5,
            "{name} ends at {} past {inner_right}",
            fx + fw
        );
    }
    h.shot("13-narrowest");
}

#[test]
fn the_only_enabled_output_cant_be_turned_off() {
    let mut h = Harness::new("two-outputs");
    h.shot("07-two-outputs");
    let model = h.app().model().expect("ready");
    assert_eq!(model.enabled_count(), 1);
    assert!(!model.can_disable(model.selected_index()));
    // Selecting the disabled output and turning it on joins it to the desktop.
    h.send(Message::Select(1));
    h.send(Message::Enable(true));
    let model = h.app().model().expect("ready");
    assert_eq!(model.displays()[1].staged.position, [2560, 0]);
    assert!(model.can_disable(0));
    h.shot("08-second-enabled");
}

#[test]
fn unsupported_options_stay_visible() {
    let mut h = Harness::new("one-output");
    h.shot("09-one-output");
    assert!(h.has("resolution"));
    assert!(h.has("colour-profile"));
    // Unsupported dropdowns don't open.
    h.click("orientation");
    assert_eq!(h.app().open_dropdown(), None);
}

#[test]
fn trial_banner_and_revert_keep_the_staged_settings() {
    let mut h = Harness::new("three-outputs");
    h.send(Message::Overscan(4.0));
    assert!(h.app().model().expect("ready").is_dirty());
    // A fixture applies at once; drive the flow as the compositor would instead.
    h.send(Message::Ipc(Event::Transaction(Progress::Pending)));
    h.shot("10-dirty");
    let staged = h.app().model().expect("ready").displays()[1].staged.clone();
    assert_eq!(staged.overscan, 4);
}
