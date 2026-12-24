//! Raw Wayland transactions verify `xdg_popup` constraint adjustment, repositioning and geometry anchoring.
use crate::state::tests::*;
use smithay::reexports::rustix::{self, fs, net};
use std::{io::IoSlice, mem::MaybeUninit, os::fd::AsFd};

const ANCHOR_TOP_LEFT: u32 = 5;
const ANCHOR_TOP_RIGHT: u32 = 7;
const ANCHOR_BOTTOM_RIGHT: u32 = 8;
const GRAVITY_BOTTOM_RIGHT: u32 = 8;
const CONSTRAINT_SLIDE_X: u32 = 1;
const CONSTRAINT_SLIDE_Y: u32 = 2;
const CONSTRAINT_ALL: u32 = 63;

struct PopupFixture {
    display: Display<State>,
    state: State,
    wire: UnixStream,
    window_id: WindowId,
    next_id: u32,
}

#[derive(Clone, Copy)]
struct PositionerSpec {
    size: (i32, i32),
    anchor_rect: (i32, i32, i32, i32),
    offset: (i32, i32),
    anchor: u32,
    gravity: u32,
    constraint_adjustment: u32,
}

struct CreatedPopup {
    surface: u32,
    xdg_surface: u32,
    popup: u32,
    geometry: (i32, i32, i32, i32),
    serial: u32,
}

impl PopupFixture {
    fn new(
        output_bounds: Rect,
        work_area: Rect,
        window_rect: Rect,
        csd_geometry: (i32, i32, i32, i32),
    ) -> anyhow::Result<(EventLoop<'static, State>, Self)> {
        let event_loop = EventLoop::<State>::try_new()?;
        let mut display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let (mut wire, _surface, globals) = client_surface(&mut display, &mut state)?;
        bind_global(&mut wire, &globals, "wl_seat", 5, 6)?;
        wire.write_all(&words(&[6, 12 << 16, 7]))?;
        // Version 3 enables `xdg_popup.reposition`.
        bind_global(&mut wire, &globals, "xdg_wm_base", 3, 8)?;
        wire.write_all(&words(&[8, (16 << 16) | 2, 9, 4, 9, (12 << 16) | 1, 10]))?;
        bind_global(&mut wire, &globals, "wl_shm", 1, 11)?;
        display.dispatch_clients(&mut state)?;
        let toplevel = state.pending_windows.pop().expect("test toplevel");
        let serial = toplevel.send_configure();
        wire.write_all(&words(&[9, (12 << 16) | 4, serial.into()]))?;
        let fd = fs::memfd_create(c"popup-test", fs::MemfdFlags::CLOEXEC)?;
        fs::ftruncate(&fd, 2000 * 1200 * 4)?;
        let fds = [fd.as_fd()];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut ancillary = net::SendAncillaryBuffer::new(&mut space);
        assert!(ancillary.push(net::SendAncillaryMessage::ScmRights(&fds)));
        let pool = words(&[11, 16 << 16, 12, 2000 * 1200 * 4]);
        assert_eq!(
            net::sendmsg(
                &wire,
                &[IoSlice::new(&pool)],
                &mut ancillary,
                net::SendFlags::empty()
            )?,
            pool.len()
        );
        let (gx, gy, gw, gh) = csd_geometry;
        let buf_w = u32::try_from(gw + gx * 2)?;
        let buf_h = u32::try_from(gh + gy * 2)?;
        wire.write_all(&words(&[
            12,
            32 << 16,
            13,
            0,
            buf_w,
            buf_h,
            buf_w * 4,
            0,
            9,
            (24 << 16) | 3,
            gx.cast_unsigned(),
            gy.cast_unsigned(),
            gw.cast_unsigned(),
            gh.cast_unsigned(),
            4,
            (20 << 16) | 1,
            13,
            0,
            0,
            4,
            (8 << 16) | 6,
        ]))?;
        display.dispatch_clients(&mut state)?;
        let output = floaters_core::OutputId(1);
        state
            .policy
            .add_output_with_work_area(output, output_bounds, work_area)?;
        let window_id =
            state
                .policy
                .create_window(output, state.policy.workspace(), window_rect)?;
        state.windows.insert(
            window_id,
            ManagedWindow {
                id: window_id,
                external_id: 1,
                surface: WindowSurface::Wayland(toplevel),
                last_frame_size: None,
                decoration: Decoration::new(),
                snapshot: crate::animation::Snapshot::default(),
                settled_behind: false,
                probe: crate::window::responsiveness::Probe::default(),
                foreign_toplevel: None,
            },
        );
        state.focus(window_id);
        state.animations.finish();
        display.flush_clients()?;
        drain(&mut wire)?;
        Ok((
            event_loop,
            Self {
                display,
                state,
                wire,
                window_id,
                next_id: 14,
            },
        ))
    }

    fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    fn write_positioner(&mut self, spec: PositionerSpec) -> anyhow::Result<u32> {
        let pos = self.alloc_id();
        self.wire.write_all(&words(&[
            8,
            (12 << 16) | 1,
            pos,
            pos,
            (16 << 16) | 1,
            spec.size.0.cast_unsigned(),
            spec.size.1.cast_unsigned(),
            pos,
            (24 << 16) | 2,
            spec.anchor_rect.0.cast_unsigned(),
            spec.anchor_rect.1.cast_unsigned(),
            spec.anchor_rect.2.cast_unsigned(),
            spec.anchor_rect.3.cast_unsigned(),
            pos,
            (12 << 16) | 3,
            spec.anchor,
            pos,
            (12 << 16) | 4,
            spec.gravity,
            pos,
            (12 << 16) | 5,
            spec.constraint_adjustment,
            pos,
            (16 << 16) | 6,
            spec.offset.0.cast_unsigned(),
            spec.offset.1.cast_unsigned(),
        ]))?;
        Ok(pos)
    }

    /// Creates an `xdg_popup` under `parent_xdg_surface` and returns its IDs, configured geometry
    /// and configure serial.
    fn create_popup(
        &mut self,
        parent_xdg_surface: u32,
        spec: PositionerSpec,
    ) -> anyhow::Result<CreatedPopup> {
        let pos = self.write_positioner(spec)?;
        let surface = self.alloc_id();
        let xdg_surface = self.alloc_id();
        let popup = self.alloc_id();
        self.wire.write_all(&words(&[
            3,
            12 << 16,
            surface,
            8,
            (16 << 16) | 2,
            xdg_surface,
            surface,
            xdg_surface,
            (20 << 16) | 2,
            popup,
            parent_xdg_surface,
            pos,
            pos,
            8 << 16,
        ]))?;
        self.display.dispatch_clients(&mut self.state)?;
        self.display.flush_clients()?;
        let events = drain(&mut self.wire)?;
        let geometry = popup_configure_event(&events, popup).expect("xdg_popup.configure");
        let serial = xdg_surface_configure_serial(&events, xdg_surface)
            .expect("xdg_surface.configure serial");
        Ok(CreatedPopup {
            surface,
            xdg_surface,
            popup,
            geometry,
            serial,
        })
    }

    fn commit_popup_buffer(
        &mut self,
        surface: u32,
        xdg_surface: u32,
        serial: u32,
        width: u32,
        height: u32,
    ) -> anyhow::Result<()> {
        let buffer = self.alloc_id();
        self.wire.write_all(&words(&[
            xdg_surface,
            (12 << 16) | 4,
            serial,
            12,
            32 << 16,
            buffer,
            0,
            width,
            height,
            width * 4,
            0,
            surface,
            (20 << 16) | 1,
            buffer,
            0,
            0,
            surface,
            (8 << 16) | 6,
        ]))?;
        self.display.dispatch_clients(&mut self.state)?;
        self.display.flush_clients()?;
        drain(&mut self.wire)?;
        Ok(())
    }
}

fn popup_configure_event(bytes: &[u8], popup_id: u32) -> Option<(i32, i32, i32, i32)> {
    let mut rest = bytes;
    while rest.len() >= 8 {
        let object = u32::from_ne_bytes(rest[0..4].try_into().ok()?);
        let word = u32::from_ne_bytes(rest[4..8].try_into().ok()?);
        let size = usize::try_from(word >> 16).ok()?;
        let opcode = word & 0xffff;
        if size < 8 || size > rest.len() {
            break;
        }
        if object == popup_id && opcode == 0 && size == 24 {
            return Some((
                i32::from_ne_bytes(rest[8..12].try_into().ok()?),
                i32::from_ne_bytes(rest[12..16].try_into().ok()?),
                i32::from_ne_bytes(rest[16..20].try_into().ok()?),
                i32::from_ne_bytes(rest[20..24].try_into().ok()?),
            ));
        }
        rest = &rest[size..];
    }
    None
}

fn popup_repositioned_token(bytes: &[u8], popup_id: u32) -> Option<u32> {
    let mut rest = bytes;
    while rest.len() >= 8 {
        let object = u32::from_ne_bytes(rest[0..4].try_into().ok()?);
        let word = u32::from_ne_bytes(rest[4..8].try_into().ok()?);
        let size = usize::try_from(word >> 16).ok()?;
        let opcode = word & 0xffff;
        if size < 8 || size > rest.len() {
            break;
        }
        if object == popup_id && opcode == 2 && size == 12 {
            return Some(u32::from_ne_bytes(rest[8..12].try_into().ok()?));
        }
        rest = &rest[size..];
    }
    None
}

fn xdg_surface_configure_serial(bytes: &[u8], xdg_surface_id: u32) -> Option<u32> {
    let mut rest = bytes;
    while rest.len() >= 8 {
        let object = u32::from_ne_bytes(rest[0..4].try_into().ok()?);
        let word = u32::from_ne_bytes(rest[4..8].try_into().ok()?);
        let size = usize::try_from(word >> 16).ok()?;
        let opcode = word & 0xffff;
        if size < 8 || size > rest.len() {
            break;
        }
        if object == xdg_surface_id && opcode == 0 && size == 12 {
            return Some(u32::from_ne_bytes(rest[8..12].try_into().ok()?));
        }
        rest = &rest[size..];
    }
    None
}

#[test]
fn maximized_context_menu_flips_above_taskbar_work_area() -> anyhow::Result<()> {
    let (_loop, mut fixture) = PopupFixture::new(
        Rect::new(0, 0, 1920, 1080)?,
        Rect::new(0, 0, 1920, 1036)?,
        Rect::new(0, 0, 1920, 1036)?,
        (0, 0, 1920, 1036),
    )?;
    fixture.state.policy.maximize(fixture.window_id)?;
    fixture.state.animations.finish();

    // Matches the positioner Firefox sends on a right-click near the bottom of a maximized window.
    let created = fixture.create_popup(
        9,
        PositionerSpec {
            size: (296, 265),
            anchor_rect: (500, 960, 1, 1),
            offset: (-2, -2),
            anchor: ANCHOR_BOTTOM_RIGHT,
            gravity: GRAVITY_BOTTOM_RIGHT,
            constraint_adjustment: CONSTRAINT_ALL,
        },
    )?;
    let (x, y, w, h) = created.geometry;
    assert_eq!((x, y, w, h), (499, 693, 296, 265));
    assert!(y >= 0 && y + h <= 1036);
    Ok(())
}

#[test]
fn fullscreen_popup_constrains_to_full_output_bounds() -> anyhow::Result<()> {
    let (_loop, mut fixture) = PopupFixture::new(
        Rect::new(0, 0, 1920, 1080)?,
        Rect::new(0, 0, 1920, 1036)?,
        Rect::new(0, 0, 1920, 1080)?,
        (0, 0, 1920, 1080),
    )?;
    fixture
        .state
        .policy
        .set_fullscreen(fixture.window_id, true)?;
    fixture.state.animations.finish();

    // Extends past the 1036 work area into the hidden taskbar band, but fits inside 1080 output.
    let created = fixture.create_popup(
        9,
        PositionerSpec {
            size: (200, 260),
            anchor_rect: (500, 800, 1, 1),
            offset: (0, 0),
            anchor: ANCHOR_BOTTOM_RIGHT,
            gravity: GRAVITY_BOTTOM_RIGHT,
            constraint_adjustment: CONSTRAINT_SLIDE_Y,
        },
    )?;
    assert_eq!(created.geometry, (501, 801, 200, 260));
    Ok(())
}

#[test]
fn floating_csd_popup_anchors_to_window_geometry_for_constraining_and_hit_testing()
-> anyhow::Result<()> {
    let (_loop, mut fixture) = PopupFixture::new(
        Rect::new(0, 0, 1920, 1080)?,
        Rect::new(0, 0, 1920, 1036)?,
        Rect::new(560, 218, 800, 600)?,
        (26, 23, 800, 600),
    )?;

    // Global bottom without constraining would be 218 + 559 + 265 = 1042 > 1036.
    let flipped = fixture.create_popup(
        9,
        PositionerSpec {
            size: (296, 265),
            anchor_rect: (200, 560, 1, 1),
            offset: (-2, -2),
            anchor: ANCHOR_BOTTOM_RIGHT,
            gravity: GRAVITY_BOTTOM_RIGHT,
            constraint_adjustment: CONSTRAINT_ALL,
        },
    )?;
    assert_eq!(flipped.geometry, (199, 293, 296, 265));

    // Unconstrained popup at (100, 100) relative to window geometry must sit at global (660, 318),
    // not shifted by the parent's (-26, -23) CSD shadow offset.
    let placed = fixture.create_popup(
        9,
        PositionerSpec {
            size: (60, 60),
            anchor_rect: (100, 100, 1, 1),
            offset: (0, 0),
            anchor: ANCHOR_TOP_LEFT,
            gravity: GRAVITY_BOTTOM_RIGHT,
            constraint_adjustment: CONSTRAINT_ALL,
        },
    )?;
    assert_eq!(placed.geometry, (100, 100, 60, 60));
    fixture.commit_popup_buffer(placed.surface, placed.xdg_surface, placed.serial, 60, 60)?;

    let toplevel = fixture
        .state
        .windows
        .get(&fixture.window_id)
        .expect("window")
        .surface
        .wl_surface()
        .clone();
    let popup_surface = PopupManager::popups_for_surface(&toplevel)
        .find(|(_, offset)| *offset == Point::from((100, 100)))
        .expect("mapped popup")
        .0
        .wl_surface()
        .clone();
    assert_eq!(
        fixture.state.surface_origin_for(&popup_surface),
        Some((660.0, 318.0).into())
    );
    assert!(matches!(
        fixture.state.target_at((665.0, 325.0).into()),
        Some(crate::input::SurfaceTarget::Surface { focus: (surface, _), .. })
            if surface == popup_surface
    ));
    assert!(matches!(
        fixture.state.target_at((640.0, 300.0).into()),
        Some(crate::input::SurfaceTarget::Surface { focus: (surface, _), .. })
            if surface == toplevel
    ));
    Ok(())
}

#[test]
fn nested_submenu_and_reposition_constrain_to_work_area() -> anyhow::Result<()> {
    let (_loop, mut fixture) = PopupFixture::new(
        Rect::new(0, 0, 1920, 1080)?,
        Rect::new(0, 0, 1920, 1036)?,
        Rect::new(0, 0, 1920, 1036)?,
        (0, 0, 1920, 1036),
    )?;
    fixture.state.policy.maximize(fixture.window_id)?;
    fixture.state.animations.finish();

    let parent = fixture.create_popup(
        9,
        PositionerSpec {
            size: (200, 200),
            anchor_rect: (400, 600, 1, 1),
            offset: (0, 0),
            anchor: ANCHOR_TOP_LEFT,
            gravity: GRAVITY_BOTTOM_RIGHT,
            constraint_adjustment: CONSTRAINT_ALL,
        },
    )?;
    assert_eq!(parent.geometry, (400, 600, 200, 200));
    fixture.commit_popup_buffer(parent.surface, parent.xdg_surface, parent.serial, 200, 200)?;

    // Child submenu starts at global y = 600 + 180 = 780 with height 300 -> slides up by 44 px.
    let child = fixture.create_popup(
        parent.xdg_surface,
        PositionerSpec {
            size: (200, 300),
            anchor_rect: (0, 180, 200, 20),
            offset: (0, 0),
            anchor: ANCHOR_TOP_RIGHT,
            gravity: GRAVITY_BOTTOM_RIGHT,
            constraint_adjustment: CONSTRAINT_SLIDE_Y,
        },
    )?;
    assert_eq!(child.geometry, (200, 136, 200, 300));

    // Reposition parent popup past the right edge of the output.
    let repositioner = fixture.write_positioner(PositionerSpec {
        size: (200, 100),
        anchor_rect: (1850, 100, 1, 1),
        offset: (0, 0),
        anchor: ANCHOR_TOP_LEFT,
        gravity: GRAVITY_BOTTOM_RIGHT,
        constraint_adjustment: CONSTRAINT_SLIDE_X,
    })?;
    let token = 42;
    fixture.wire.write_all(&words(&[
        parent.popup,
        (16 << 16) | 2,
        repositioner,
        token,
        repositioner,
        8 << 16,
    ]))?;
    fixture.display.dispatch_clients(&mut fixture.state)?;
    fixture.display.flush_clients()?;
    let events = drain(&mut fixture.wire)?;
    assert_eq!(popup_repositioned_token(&events, parent.popup), Some(token));
    assert_eq!(
        popup_configure_event(&events, parent.popup),
        Some((1720, 100, 200, 100))
    );
    Ok(())
}

#[test]
fn floating_popup_on_second_output_constrains_to_anchor_output() -> anyhow::Result<()> {
    let (_loop, mut fixture) = PopupFixture::new(
        Rect::new(0, 0, 1920, 1080)?,
        Rect::new(0, 0, 1920, 1036)?,
        Rect::new(1500, 100, 800, 600)?,
        (0, 0, 800, 600),
    )?;
    fixture.state.policy.add_output_with_work_area(
        floaters_core::OutputId(2),
        Rect::new(1920, -509, 1080, 1920)?,
        Rect::new(1920, -509, 1080, 1876)?,
    )?;

    // Anchor at global (2100, 300) sits on output 2; popup must stay there instead of sliding back
    // onto output 1.
    let placed = fixture.create_popup(
        9,
        PositionerSpec {
            size: (200, 200),
            anchor_rect: (600, 200, 1, 1),
            offset: (0, 0),
            anchor: ANCHOR_TOP_LEFT,
            gravity: GRAVITY_BOTTOM_RIGHT,
            constraint_adjustment: CONSTRAINT_ALL,
        },
    )?;
    assert_eq!(placed.geometry, (600, 200, 200, 200));
    Ok(())
}

#[test]
fn extreme_positioner_coordinates_do_not_panic() -> anyhow::Result<()> {
    let (_loop, mut fixture) = PopupFixture::new(
        Rect::new(0, 0, 1920, 1080)?,
        Rect::new(0, 0, 1920, 1036)?,
        Rect::new(100, 100, 400, 400)?,
        (0, 0, 400, 400),
    )?;

    // Large coordinates that pass Smithay's initial `get_geometry` would overflow `compute_offsets`
    // in `get_unconstrained_geometry` unless sanitized first.
    let created = fixture.create_popup(
        9,
        PositionerSpec {
            size: (600_000_000, 600_000_000),
            anchor_rect: (600_000_000, 600_000_000, 600_000_000, 600_000_000),
            offset: (600_000_000, 600_000_000),
            anchor: ANCHOR_BOTTOM_RIGHT,
            gravity: GRAVITY_BOTTOM_RIGHT,
            constraint_adjustment: CONSTRAINT_ALL,
        },
    )?;
    let (_, _, w, h) = created.geometry;
    assert!(w > 0 && h > 0);
    Ok(())
}
