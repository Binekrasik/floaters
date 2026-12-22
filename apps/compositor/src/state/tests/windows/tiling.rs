//! Tiled windows resize at shared edges, trade places when dragged, and float when dropped between.
use crate::state::tests::*;
use floaters_core::{Placement, Snap};
use smithay::{
    backend::input::{ButtonState, KeyState, TouchSlot},
    input::pointer::CursorIcon,
    reexports::wayland_protocols::xdg::shell::server::xdg_toplevel,
};
use std::time::{Duration, Instant};

const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;

struct Tiles {
    state: State,
    _display: Display<State>,
    _wires: [UnixStream; 2],
    left: WindowId,
    right: WindowId,
    _event_loop: EventLoop<'static, State>,
}

/// Two windows side by side on a 1280 by 800 output, with settled animations.
fn tiles(decorated: bool) -> anyhow::Result<Tiles> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    state.test_output_area = Some((floaters_core::OutputId(1), Rect::new(0, 0, 1280, 800)?));
    let (left_wire, _, left) = window_client(&mut display, &mut state, decorated)?;
    let (right_wire, _, right) = window_client(&mut display, &mut state, decorated)?;
    state.policy.snap(left, Snap::Left)?;
    state.policy.snap(right, Snap::Right)?;
    state.configure_windows();
    state.animations.finish();
    Ok(Tiles {
        state,
        _display: display,
        _wires: [left_wire, right_wire],
        left,
        right,
        _event_loop: event_loop,
    })
}

impl Tiles {
    fn tile(&self, id: WindowId) -> (Placement, [i64; 4]) {
        let window = self.state.policy.window(id).expect("test window");
        let rect = window.geometry();
        (
            window.placement(),
            [
                rect.x().into(),
                rect.y().into(),
                rect.width().into(),
                rect.height().into(),
            ],
        )
    }
    fn drawn_x(&self, id: WindowId, now: Instant) -> f64 {
        let rect = self
            .state
            .policy
            .window(id)
            .expect("test window")
            .geometry();
        self.state.animations.rect(id, rect, now).x
    }
    fn resizing(&self, id: WindowId) -> bool {
        let WindowSurface::Wayland(toplevel) = &self.state.windows[&id].surface else {
            unreachable!("test Wayland client")
        };
        toplevel
            .with_pending_state(|pending| pending.states.contains(xdg_toplevel::State::Resizing))
    }
    fn press(&mut self, button: u32, x: f64, y: f64) {
        self.state.motion((x, y).into(), 1);
        self.state.button(button, ButtonState::Pressed, 2);
    }
    fn assert_swapped(&self) {
        assert_eq!(
            self.tile(self.left),
            (Placement::Snapped(Snap::Right), [640, 0, 640, 800])
        );
        assert_eq!(
            self.tile(self.right),
            (Placement::Snapped(Snap::Left), [0, 0, 640, 800])
        );
    }
}

fn logo(state: &mut State, key: KeyState) {
    state.keyboard_input((125u32 + 8).into(), key, 1);
}

#[test]
fn the_edge_between_tiles_resizes_both_from_either_side() -> anyhow::Result<()> {
    for decorated in [false, true] {
        for (x, icon) in [(638.0, CursorIcon::EResize), (642.0, CursorIcon::WResize)] {
            let mut test = tiles(decorated)?;
            // The undecorated client's input margin reaches 20 px past its tile here.
            test.press(LEFT, x, 100.0);
            assert_eq!(test.state.cursor, CursorImageStatus::Named(icon));
            assert!(test.resizing(test.left) && test.resizing(test.right));
            test.state.motion((x + 160.0, 110.0).into(), 3);
            assert_eq!(
                test.tile(test.left),
                (Placement::Snapped(Snap::Left), [0, 0, 800, 800])
            );
            assert_eq!(
                test.tile(test.right),
                (Placement::Snapped(Snap::Right), [800, 0, 480, 800])
            );
            assert_eq!(
                test.drawn_x(test.right, Instant::now()),
                800.0,
                "a neighbour follows the pointer without easing"
            );
            test.state.button(LEFT, ButtonState::Released, 4);
            assert!(test.state.interaction.is_none());
            assert!(!test.resizing(test.left) && !test.resizing(test.right));
            assert_eq!(test.tile(test.left).1, [0, 0, 800, 800]);
        }
    }
    Ok(())
}

#[test]
fn outer_edges_of_tiles_stay_with_the_client() -> anyhow::Result<()> {
    let mut test = tiles(false)?;
    test.press(LEFT, 2.0, 400.0);
    assert!(test.state.interaction.is_none());
    test.state.button(LEFT, ButtonState::Released, 3);
    Ok(())
}

#[test]
fn modifier_resize_moves_the_shared_edge_from_anywhere_in_a_tile() -> anyhow::Result<()> {
    for x in [60.0, 150.0, 700.0, 800.0] {
        let mut test = tiles(false)?;
        logo(&mut test.state, KeyState::Pressed);
        test.press(RIGHT, x, 100.0);
        test.state.motion((x - 40.0, 60.0).into(), 3);
        test.state.button(RIGHT, ButtonState::Released, 4);
        assert_eq!(
            test.tile(test.left),
            (Placement::Snapped(Snap::Left), [0, 0, 600, 800]),
            "{x}"
        );
        assert_eq!(
            test.tile(test.right),
            (Placement::Snapped(Snap::Right), [600, 0, 680, 800])
        );
    }
    Ok(())
}

#[test]
fn a_dragged_tile_resists_follows_and_swaps_only_on_release() -> anyhow::Result<()> {
    let mut test = tiles(true)?;
    let now = Instant::now();
    test.press(LEFT, 300.0, 16.0);
    test.state.motion((304.0, 16.0).into(), 3);
    assert_eq!(test.drawn_x(test.left, now), 0.0, "a click's jitter");
    test.state.motion((396.0, 16.0).into(), 3);
    assert_eq!(test.drawn_x(test.left, now), 24.0, "held back");
    test.state.motion((500.0, 16.0).into(), 3);
    assert_eq!(test.drawn_x(test.left, now), 200.0, "loose");
    assert!(
        test.state.animations.tiling_preview.is_none(),
        "nothing holds it"
    );
    // The window keeps following the pointer while something else is configured.
    test.state.configure_windows();
    assert_eq!(test.drawn_x(test.left, now), 200.0);
    test.state.motion((892.0, 16.0).into(), 3);
    assert_eq!(test.drawn_x(test.left, now), 637.0, "drawn in");
    assert!(test.state.animations.tiling_preview.is_some());
    assert_eq!(
        test.tile(test.left),
        (Placement::Snapped(Snap::Left), [0, 0, 640, 800])
    );
    assert_eq!(
        test.tile(test.right),
        (Placement::Snapped(Snap::Right), [640, 0, 640, 800])
    );

    test.state.button(LEFT, ButtonState::Released, 4);
    test.assert_swapped();
    assert!(test.state.animations.tiling_preview.is_none());
    let now = Instant::now();
    let (dragged, displaced) = (test.drawn_x(test.left, now), test.drawn_x(test.right, now));
    assert!((636.0..=640.0).contains(&dragged), "{dragged}");
    assert!(displaced > 0.0, "the other window glides too: {displaced}");
    let settled = now + Duration::from_secs(1);
    assert_eq!(test.drawn_x(test.left, settled), 640.0);
    assert_eq!(test.drawn_x(test.right, settled), 0.0);
    Ok(())
}

#[test]
fn tiles_dropped_at_home_or_interrupted_glide_back() -> anyhow::Result<()> {
    for ending in ["release", "cancel"] {
        let mut test = tiles(true)?;
        test.press(LEFT, 300.0, 16.0);
        test.state.motion((450.0, 16.0).into(), 3);
        match ending {
            "release" => test.state.button(LEFT, ButtonState::Released, 4),
            _ => test.state.cancel_pointer_input(),
        }
        assert!(test.state.interaction.is_none());
        assert!(!test.state.animations.is_dragged(test.left));
        assert_eq!(
            test.tile(test.left),
            (Placement::Snapped(Snap::Left), [0, 0, 640, 800])
        );
        let now = Instant::now();
        assert!(test.drawn_x(test.left, now) > 0.0, "{ending} glides");
        assert_eq!(
            test.drawn_x(test.left, now + Duration::from_secs(1)),
            0.0,
            "{ending}"
        );
    }
    Ok(())
}

#[test]
fn a_tile_released_where_nothing_holds_it_floats_under_the_pointer() -> anyhow::Result<()> {
    let slot = TouchSlot::from(Some(0));
    for touch in [false, true] {
        let mut test = tiles(true)?;
        if touch {
            test.state.touch_down(slot, (320.0, 16.0).into(), 1);
            test.state.touch_motion(slot, (640.0, 316.0).into(), 2);
        } else {
            test.press(LEFT, 320.0, 16.0);
            test.state.motion((640.0, 316.0).into(), 3);
        }
        assert_eq!(test.tile(test.left).0, Placement::Snapped(Snap::Left));
        if touch {
            test.state.touch_up(slot, 3);
        } else {
            test.state.button(LEFT, ButtonState::Released, 4);
        }
        // The pointer keeps the middle of the 200 px wide window and its height in the title bar.
        assert_eq!(
            test.tile(test.left),
            (Placement::Floating, [540, 300, 200, 200])
        );
        assert_eq!(
            test.tile(test.right),
            (Placement::Snapped(Snap::Right), [640, 0, 640, 800])
        );
        let now = Instant::now();
        assert!(test.drawn_x(test.left, now) < 540.0, "it glides there");
        assert_eq!(test.drawn_x(test.left, now + Duration::from_secs(1)), 540.0);
    }
    Ok(())
}

#[test]
fn a_placement_change_takes_a_tile_out_of_hand() -> anyhow::Result<()> {
    let mut test = tiles(true)?;
    test.press(LEFT, 300.0, 16.0);
    test.state.motion((900.0, 16.0).into(), 3);
    test.state
        .apply_action(crate::input::actions::Action::Maximize, Some(test.left));
    assert!(test.state.interaction.is_none());
    assert!(!test.state.animations.is_dragged(test.left));
    assert_eq!(test.tile(test.left).0, Placement::Maximized);
    test.state.button(LEFT, ButtonState::Released, 4);
    assert_eq!(test.tile(test.right).0, Placement::Snapped(Snap::Right));
    Ok(())
}

#[test]
fn fingers_resize_and_swap_tiles() -> anyhow::Result<()> {
    let slot = TouchSlot::from(Some(0));
    let mut test = tiles(true)?;
    test.state.touch_down(slot, (638.0, 400.0).into(), 1);
    test.state.touch_motion(slot, (738.0, 400.0).into(), 2);
    test.state.touch_up(slot, 3);
    assert_eq!(test.tile(test.left).1, [0, 0, 740, 800]);
    assert_eq!(
        test.tile(test.right),
        (Placement::Snapped(Snap::Right), [740, 0, 540, 800])
    );
    test.state.touch_down(slot, (300.0, 16.0).into(), 4);
    test.state.touch_motion(slot, (900.0, 16.0).into(), 5);
    assert!(test.state.animations.is_dragged(test.left));
    test.state.touch_up(slot, 6);
    assert!(!test.state.animations.is_dragged(test.left));
    assert_eq!(
        test.tile(test.left),
        (Placement::Snapped(Snap::Right), [740, 0, 540, 800])
    );
    assert_eq!(
        test.tile(test.right),
        (Placement::Snapped(Snap::Left), [0, 0, 740, 800])
    );
    Ok(())
}
