//! Wire tests for `fifo-v1`, `commit-timing-v1`, and `wp_tearing_control_v1`.
use crate::state::tests::*;
use smithay::{
    reexports::wayland_server::Resource,
    wayland::{compositor, compositor::SurfaceAttributes},
};
use std::time::Duration;

fn buffer_scale(surface: &WlSurface) -> i32 {
    compositor::with_states(surface, |states| {
        states
            .cached_state
            .get::<SurfaceAttributes>()
            .current()
            .buffer_scale
    })
}

fn has_protocol_error(events: &[u8], object_id: u32, code: u32) -> bool {
    let mut remaining = events;
    while remaining.len() >= 16 {
        let object = u32::from_ne_bytes(remaining[0..4].try_into().expect("header object"));
        let header = u32::from_ne_bytes(remaining[4..8].try_into().expect("header size"));
        let opcode = header & 0xffff;
        let size = usize::try_from(header >> 16).expect("message size");
        if size < 8 || size > remaining.len() {
            break;
        }
        if object == 1 && opcode == 0 {
            let err_obj = u32::from_ne_bytes(remaining[8..12].try_into().expect("err object"));
            let err_code = u32::from_ne_bytes(remaining[12..16].try_into().expect("err code"));
            if err_obj == object_id && err_code == code {
                return true;
            }
        }
        remaining = &remaining[size..];
    }
    false
}

fn send_commit_with_scale(
    wire: &mut UnixStream,
    surface_id: u32,
    scale: u32,
) -> anyhow::Result<()> {
    wire.write_all(&words(&[
        surface_id,
        (12 << 16) | 8,
        scale,
        surface_id,
        (8 << 16) | 6,
    ]))?;
    Ok(())
}

#[test]
fn fifo_barrier_holds_next_commit_until_cleared_and_survives_destroy() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, globals) = client_surface(&mut display, &mut state)?;
    // Next sequential client IDs after client_surface (1..=5): 6=manager, 7=fifo1, 8=fifo2.
    bind_global(&mut wire, &globals, "wp_fifo_manager_v1", 1, 6)?;
    // get_fifo(id=7, surface=4)
    wire.write_all(&words(&[6, (16 << 16) | 1, 7, 4]))?;
    // Commit 1: set_barrier + wait_barrier + scale=2 + commit.
    // Wait on first commit is a no-op because no prior barrier exists.
    wire.write_all(&words(&[7, 8 << 16, 7, (8 << 16) | 1]))?;
    send_commit_with_scale(&mut wire, 4, 2)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert_eq!(
        buffer_scale(&surface),
        2,
        "first commit applies immediately"
    );
    assert!(
        crate::protocols::fifo::has_active_barrier(&surface),
        "first commit installed a FIFO barrier"
    );

    // Commit 2: set_barrier + wait_barrier + scale=3 + commit, then destroy wp_fifo_v1.
    // Destroying wp_fifo_v1 must not clear the barrier already committed.
    wire.write_all(&words(&[
        7,
        8 << 16,
        7,
        (8 << 16) | 1,
        4,
        (12 << 16) | 8,
        3,
        4,
        (8 << 16) | 6,
        7,
        (8 << 16) | 2,
    ]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert_eq!(
        buffer_scale(&surface),
        2,
        "second commit must wait for the first commit's barrier"
    );

    // Clearing the surface tree (simulating refresh scanout) unblocks commit 2,
    // which immediately applies scale=3 and installs commit 2's own barrier.
    let mut signaled = Vec::new();
    crate::protocols::fifo::clear_surface_tree(&surface, None, &mut signaled);
    state.finish_blocker_clears(signaled);
    assert_eq!(
        buffer_scale(&surface),
        3,
        "clearing barrier applies waiting commit"
    );
    assert!(
        crate::protocols::fifo::has_active_barrier(&surface),
        "commit 2 installed its own barrier even after wp_fifo_v1.destroy"
    );

    // Re-acquiring wp_fifo_v1 after destroying the previous one must succeed.
    wire.write_all(&words(&[6, (16 << 16) | 1, 8, 4]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    display.flush_clients()?;
    let events = drain(&mut wire)?;
    assert!(
        !has_protocol_error(&events, 6, 0),
        "re-binding wp_fifo_v1 after destroy must succeed"
    );

    let signaled = state.fifo.clear_all();
    state.finish_blocker_clears(signaled);
    assert!(!crate::protocols::fifo::has_active_barrier(&surface));
    Ok(())
}

#[test]
fn fifo_errors_post_already_exists_on_manager_and_surface_destroyed_on_fifo() -> anyhow::Result<()>
{
    // AlreadyExists must be posted on wp_fifo_manager_v1 (id 6), not on wl_surface (id 4).
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _surface, globals) = client_surface(&mut display, &mut state)?;
    bind_global(&mut wire, &globals, "wp_fifo_manager_v1", 1, 6)?;
    wire.write_all(&words(&[6, (16 << 16) | 1, 7, 4, 6, (16 << 16) | 1, 8, 4]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    let events = drain(&mut wire)?;
    assert!(
        has_protocol_error(&events, 6, 0),
        "AlreadyExists must be posted on manager object 6; events: {events:?}"
    );

    // SurfaceDestroyed must be posted on wp_fifo_v1 (id 7) if set_barrier/wait_barrier is sent after surface destroy.
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, _surface, globals) = client_surface(&mut display, &mut state)?;
    bind_global(&mut wire, &globals, "wp_fifo_manager_v1", 1, 6)?;
    wire.write_all(&words(&[6, (16 << 16) | 1, 7, 4, 4, 8 << 16, 7, 8 << 16]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    let events = drain(&mut wire)?;
    assert!(
        has_protocol_error(&events, 7, 0),
        "SurfaceDestroyed must be posted on wp_fifo_v1 object 7; events: {events:?}"
    );
    Ok(())
}

#[test]
fn fifo_subsurface_ignores_wait_when_sync_and_honors_when_desync() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, parent, globals) = client_surface(&mut display, &mut state)?;
    // IDs: 6=subcompositor, 7=fifo_manager, 8=child_surface, 9=subsurface, 10=fifo
    bind_global(&mut wire, &globals, "wl_subcompositor", 1, 6)?;
    bind_global(&mut wire, &globals, "wp_fifo_manager_v1", 1, 7)?;
    wire.write_all(&words(&[
        3,
        12 << 16,
        8,
        6,
        (20 << 16) | 1,
        9,
        8,
        4,
        7,
        (16 << 16) | 1,
        10,
        8,
    ]))?;
    // Subsurface starts synchronized. Set barrier on commit 1, then wait_barrier on commit 2.
    wire.write_all(&words(&[10, 8 << 16]))?;
    send_commit_with_scale(&mut wire, 8, 2)?;
    wire.write_all(&words(&[10, 8 << 16, 10, (8 << 16) | 1]))?;
    send_commit_with_scale(&mut wire, 8, 3)?;
    // Parent commit applies the synchronized subsurface state.
    wire.write_all(&words(&[4, (8 << 16) | 6]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    let child = parent
        .client()
        .expect("client")
        .object_from_protocol_id::<WlSurface>(&display.handle(), 8)?;
    assert_eq!(
        buffer_scale(&child),
        3,
        "synchronized subsurface must ignore wait_barrier"
    );

    // Switch subsurface to desync (opcode 5). Now wait_barrier must hold commit 3 until cleared.
    wire.write_all(&words(&[9, (8 << 16) | 5, 10, (8 << 16) | 1]))?;
    send_commit_with_scale(&mut wire, 8, 4)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert_eq!(
        buffer_scale(&child),
        3,
        "desync subsurface must honor wait_barrier"
    );

    let mut signaled = Vec::new();
    crate::protocols::fifo::clear_surface_tree(&parent, None, &mut signaled);
    state.finish_blocker_clears(signaled);
    assert_eq!(
        buffer_scale(&child),
        4,
        "clearing parent surface tree also clears desync subsurface barrier"
    );
    Ok(())
}

#[test]
fn fifo_fallback_unblocks_occluded_surface_and_combines_with_external_barrier() -> anyhow::Result<()>
{
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, globals) = client_surface(&mut display, &mut state)?;
    bind_global(&mut wire, &globals, "wp_fifo_manager_v1", 1, 6)?;
    wire.write_all(&words(&[6, (16 << 16) | 1, 7, 4, 7, 8 << 16]))?;
    send_commit_with_scale(&mut wire, 4, 2)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    let now = Duration::from(state.clock.now());
    assert!(state.next_timing_deadline(now).is_some());

    // Add an external blocker (like linux-drm-syncobj acquire point) alongside wait_barrier.
    let syncobj = compositor::Barrier::new(false);
    compositor::add_blocker(&surface, syncobj.clone());
    wire.write_all(&words(&[7, (8 << 16) | 1]))?;
    send_commit_with_scale(&mut wire, 4, 3)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert_eq!(buffer_scale(&surface), 2);

    // Advance past fallback interval: FIFO barrier expires, but external syncobj blocker still holds commit.
    let expired = now + crate::protocols::fifo::FALLBACK_INTERVAL + Duration::from_millis(5);
    state.service_commit_timing_and_fifo(expired);
    assert!(
        !crate::protocols::fifo::has_active_barrier(&surface),
        "fallback clears expired FIFO barrier for unrendered surface"
    );
    assert_eq!(
        buffer_scale(&surface),
        2,
        "commit still waits for external syncobj blocker"
    );

    // Signaling the syncobj blocker releases the waiting commit.
    syncobj.signal();
    let client = surface.client().expect("client");
    state.finish_blocker_clears(vec![client]);
    assert_eq!(buffer_scale(&surface), 3);
    assert!(state.next_timing_deadline(expired).is_none());
    Ok(())
}

#[test]
fn commit_timing_holds_future_commit_and_releases_on_presentation_or_deadline() -> anyhow::Result<()>
{
    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    crate::protocols::commit_timing::init(&display.handle());

    let (mut wire, surface, globals) = client_surface(&mut display, &mut state)?;
    bind_global(&mut wire, &globals, "wp_commit_timing_manager_v1", 1, 6)?;
    wire.write_all(&words(&[6, (16 << 16) | 1, 7, 4]))?;

    let now = Duration::from(state.clock.now());
    let target = now + Duration::from_millis(50);
    let secs = target.as_secs();
    let hi = u32::try_from(secs >> 32)?;
    let lo = u32::try_from(secs & u64::from(u32::MAX))?;
    let nsec = target.subsec_nanos();
    // set_timestamp + scale=2 + commit
    wire.write_all(&words(&[7, 20 << 16, hi, lo, nsec]))?;
    send_commit_with_scale(&mut wire, 4, 2)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert_eq!(buffer_scale(&surface), 1, "future commit must be held");
    assert_eq!(state.commit_timing.pending_count(), 1);
    assert!(state.next_timing_deadline(now).is_some());

    // Earlier presentation must not release the timer.
    let too_early = state
        .commit_timing
        .release_due(now + Duration::from_millis(10));
    assert_eq!(too_early.len(), 0);
    assert_eq!(buffer_scale(&surface), 1);

    // Releasing for presentation >= target unblocks the commit.
    let clients = state
        .commit_timing
        .release_for_presentation(target + Duration::from_millis(1), |_| true);
    state.finish_blocker_clears(clients);
    assert_eq!(buffer_scale(&surface), 2);
    assert_eq!(state.commit_timing.pending_count(), 0);

    // Past timestamp applies immediately without adding a pending timer.
    let past = now.saturating_sub(Duration::from_millis(10));
    let p_secs = past.as_secs();
    wire.write_all(&words(&[
        7,
        20 << 16,
        u32::try_from(p_secs >> 32)?,
        u32::try_from(p_secs & u64::from(u32::MAX))?,
        past.subsec_nanos(),
    ]))?;
    send_commit_with_scale(&mut wire, 4, 3)?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert_eq!(buffer_scale(&surface), 3);
    assert_eq!(state.commit_timing.pending_count(), 0);
    Ok(())
}

#[test]
fn commit_timing_errors_and_destroy_keeps_committed_timer() -> anyhow::Result<()> {
    let event_loop = EventLoop::<State>::try_new()?;

    // CommitTimerExists must be posted on manager (id 6), error 0.
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    crate::protocols::commit_timing::init(&display.handle());
    let (mut wire, _surface, globals) = client_surface(&mut display, &mut state)?;
    bind_global(&mut wire, &globals, "wp_commit_timing_manager_v1", 1, 6)?;
    wire.write_all(&words(&[6, (16 << 16) | 1, 7, 4, 6, (16 << 16) | 1, 8, 4]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    assert!(has_protocol_error(&drain(&mut wire)?, 6, 0));

    // InvalidTimestamp (tv_nsec >= 1_000_000_000) -> error 0 on timer (id 7).
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    crate::protocols::commit_timing::init(&display.handle());
    let (mut wire, _surface, globals) = client_surface(&mut display, &mut state)?;
    bind_global(&mut wire, &globals, "wp_commit_timing_manager_v1", 1, 6)?;
    wire.write_all(&words(&[
        6,
        (16 << 16) | 1,
        7,
        4,
        7,
        20 << 16,
        0,
        1,
        1_000_000_000,
    ]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    assert!(has_protocol_error(&drain(&mut wire)?, 7, 0));

    // TimestampExists (two set_timestamp in same commit) -> error 1 on timer (id 7).
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    crate::protocols::commit_timing::init(&display.handle());
    let (mut wire, _surface, globals) = client_surface(&mut display, &mut state)?;
    bind_global(&mut wire, &globals, "wp_commit_timing_manager_v1", 1, 6)?;
    wire.write_all(&words(&[
        6,
        (16 << 16) | 1,
        7,
        4,
        7,
        20 << 16,
        0,
        1,
        0,
        7,
        20 << 16,
        0,
        2,
        0,
    ]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    assert!(has_protocol_error(&drain(&mut wire)?, 7, 1));

    // SurfaceDestroyed -> error 2 on timer (id 7).
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    crate::protocols::commit_timing::init(&display.handle());
    let (mut wire, _surface, globals) = client_surface(&mut display, &mut state)?;
    bind_global(&mut wire, &globals, "wp_commit_timing_manager_v1", 1, 6)?;
    wire.write_all(&words(&[
        6,
        (16 << 16) | 1,
        7,
        4,
        4,
        8 << 16,
        7,
        20 << 16,
        0,
        1,
        0,
    ]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    assert!(has_protocol_error(&drain(&mut wire)?, 7, 2));

    // Destroying wp_commit_timer_v1 keeps an already-committed pending timer intact.
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    crate::protocols::commit_timing::init(&display.handle());
    let (mut wire, surface, globals) = client_surface(&mut display, &mut state)?;
    bind_global(&mut wire, &globals, "wp_commit_timing_manager_v1", 1, 6)?;
    let target = Duration::from(state.clock.now()) + Duration::from_secs(1);
    let secs = target.as_secs();
    wire.write_all(&words(&[
        6,
        (16 << 16) | 1,
        7,
        4,
        7,
        20 << 16,
        u32::try_from(secs >> 32)?,
        u32::try_from(secs & u64::from(u32::MAX))?,
        target.subsec_nanos(),
    ]))?;
    send_commit_with_scale(&mut wire, 4, 2)?;
    wire.write_all(&words(&[7, (8 << 16) | 1]))?;
    crate::runtime::dispatch_clients(&mut display, &mut state)?;
    assert_eq!(buffer_scale(&surface), 1);
    assert_eq!(state.commit_timing.pending_count(), 1);
    Ok(())
}

#[test]
fn tearing_control_double_buffers_hint_reverts_on_destroy_and_gates_fullscreen_output()
-> anyhow::Result<()> {
    use smithay::reexports::wayland_protocols::wp::tearing_control::v1::server::wp_tearing_control_v1::PresentationHint;

    let event_loop = EventLoop::<State>::try_new()?;
    let mut display = Display::<State>::new()?;
    let mut state = State::new(display.handle(), "test", event_loop.handle())?;
    let (mut wire, surface, id) = window_client(&mut display, &mut state, false)?;
    // window_client allocated client IDs 1..=13; next sequential IDs are 14..
    // 14=registry, 15=tearing_manager, 16=tearing_control1, 17=tearing_control2, 18=tearing_control3.
    wire.write_all(&words(&[1, (12 << 16) | 1, 14]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    let events = drain(&mut wire)?;
    let mut remaining = events.as_slice();
    let mut tearing_global = None;
    while remaining.len() >= 8 {
        let header = u32::from_ne_bytes(remaining[4..8].try_into()?);
        let size = usize::try_from(header >> 16)?;
        let opcode = header & 0xffff;
        let object = u32::from_ne_bytes(remaining[0..4].try_into()?);
        if object == 14 && opcode == 0 && size >= 16 {
            let len = usize::try_from(u32::from_ne_bytes(remaining[12..16].try_into()?))?;
            if &remaining[16..16 + len - 1] == b"wp_tearing_control_manager_v1" {
                tearing_global = Some(u32::from_ne_bytes(remaining[8..12].try_into()?));
            }
        }
        remaining = &remaining[size..];
    }
    let name = tearing_global.expect("wp_tearing_control_manager_v1 must be advertised");
    let mut iface = b"wp_tearing_control_manager_v1\0".to_vec();
    let len = u32::try_from(iface.len())?;
    iface.resize(iface.len().next_multiple_of(4), 0);
    let size = u32::try_from(iface.len())? + 24;
    let mut bind = words(&[14, size << 16, name, len]);
    bind.extend_from_slice(&iface);
    bind.extend_from_slice(&words(&[1, 15]));
    wire.write_all(&bind)?;
    // get_tearing_control(id=16, surface=4), set_presentation_hint(Async=1) without commit yet.
    wire.write_all(&words(&[15, (16 << 16) | 1, 16, 4, 16, 12 << 16, 1]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        crate::protocols::tearing::presentation_hint(&surface),
        PresentationHint::Vsync,
        "hint must be double-buffered until commit"
    );

    // Commit applies Async hint.
    wire.write_all(&words(&[4, (8 << 16) | 6]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        crate::protocols::tearing::presentation_hint(&surface),
        PresentationHint::Async
    );

    let output = floaters_core::OutputId(1);
    assert!(
        !state.output_allows_tearing(output),
        "floating window must not allow tearing"
    );
    state.policy.set_fullscreen(id, true)?;
    state.animations.finish();
    assert!(
        state.output_allows_tearing(output),
        "visible fullscreen Async window allows tearing"
    );

    // Destroying wp_tearing_control_v1 reverts hint to Vsync on the next commit.
    wire.write_all(&words(&[16, (8 << 16) | 1]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        crate::protocols::tearing::presentation_hint(&surface),
        PresentationHint::Async,
        "destroy waits for commit"
    );
    wire.write_all(&words(&[4, (8 << 16) | 6]))?;
    display.dispatch_clients(&mut state)?;
    assert_eq!(
        crate::protocols::tearing::presentation_hint(&surface),
        PresentationHint::Vsync
    );
    assert!(!state.output_allows_tearing(output));

    // Duplicate get_tearing_control posts TearingControlExists (0) on manager 15.
    wire.write_all(&words(&[
        15,
        (16 << 16) | 1,
        17,
        4,
        15,
        (16 << 16) | 1,
        18,
        4,
    ]))?;
    display.dispatch_clients(&mut state)?;
    display.flush_clients()?;
    assert!(has_protocol_error(&drain(&mut wire)?, 15, 0));
    Ok(())
}
