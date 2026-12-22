//! Raw Wayland transactions for `zwlr_screencopy_manager_v1`: what a frame announces, which
//! copies are refused and how, and when a copy becomes due. Pixels need a renderer and are
//! covered by `tests/smoke/capture/wlr_screencopy.py`.
use crate::state::tests::{
    fixture::{Client, Event, Fixture, count},
    *,
};
use smithay::utils::Transform;

// Objects 1 to 5 belong to `client_surface`; Wayland needs new IDs to arrive in sequence.
const MANAGER: u32 = 6;
const OUTPUT: u32 = 7;
const SHM: u32 = 8;
const FIRST: u32 = 9;

const BUFFER: u32 = 0;
const READY: u32 = 2;
const FAILED: u32 = 3;
const BUFFER_DONE: u32 = 6;

const ARGB8888: u32 = 0;
const XRGB8888: u32 = 1;
const ID: floaters_core::OutputId = floaters_core::OutputId(1);

fn fixture(version: u32) -> anyhow::Result<(Fixture, Client)> {
    let mut fixture = Fixture::new()?;
    fixture
        .state
        .policy
        .add_output(ID, Rect::new(0, 0, 1280, 720)?)?;
    let (mut wire, surface, globals) = client_surface(&mut fixture.display, &mut fixture.state)?;
    bind_global(
        &mut wire,
        &globals,
        "zwlr_screencopy_manager_v1",
        version,
        MANAGER,
    )?;
    bind_global(&mut wire, &globals, "wl_output", 4, OUTPUT)?;
    bind_global(&mut wire, &globals, "wl_shm", 1, SHM)?;
    let mut client = Client { wire, surface };
    fixture.pump(&mut client)?;
    Ok((fixture, client))
}

/// The size `frame` announces for SHM buffers.
fn announced(events: &[Event], frame: u32) -> Option<(u32, u32)> {
    events
        .iter()
        .find(|event| (event.0, event.1) == (frame, BUFFER))
        .map(|event| {
            assert_eq!(event.2[0], XRGB8888);
            assert_eq!(event.2[3], event.2[1] * 4, "stride");
            (event.2[1], event.2[2])
        })
}

/// Captures a region as the object `frame` and returns the announced size.
fn region(
    fixture: &mut Fixture,
    client: &mut Client,
    frame: u32,
    rectangle: [i32; 4],
) -> anyhow::Result<Option<(u32, u32)>> {
    let [x, y, width, height] = rectangle.map(i32::cast_unsigned);
    client.request(MANAGER, 1, &[frame, 0, OUTPUT, x, y, width, height])?;
    let events = fixture.pump(client)?;
    assert_eq!(count(&events, (1, 0)), 0, "{events:?}");
    let size = announced(&events, frame);
    assert_eq!(
        count(&events, (frame, FAILED)),
        usize::from(size.is_none()),
        "{events:?}"
    );
    Ok(size)
}

fn due(fixture: &Fixture) -> bool {
    fixture.state.capture.has_ready_work(Duration::MAX)
}

#[test]
fn frames_announce_the_buffer_of_their_version() -> anyhow::Result<()> {
    for version in 1..=3 {
        let (mut fixture, mut client) = fixture(version)?;
        client.request(MANAGER, 0, &[FIRST, 0, OUTPUT])?;
        let events = fixture.pump(&mut client)?;
        assert_eq!(announced(&events, FIRST), Some((1280, 720)));
        assert_eq!(
            count(&events, (FIRST, BUFFER_DONE)),
            usize::from(version >= 3),
            "version {version}"
        );
    }
    Ok(())
}

#[test]
fn regions_are_clipped_to_the_output() -> anyhow::Result<()> {
    let (mut fixture, mut client) = fixture(3)?;
    for (frame, (rectangle, size)) in (FIRST..).zip([
        ([10, 20, 300, 200], Some((300, 200))),
        ([-50, -50, 100, 80], Some((50, 30))),
        ([1200, 700, 500, 500], Some((80, 20))),
        ([i32::MIN, i32::MIN, i32::MAX, i32::MAX], None),
        ([0, 0, i32::MAX, i32::MAX], Some((1280, 720))),
        ([i32::MAX, i32::MAX, i32::MAX, i32::MAX], None),
        ([1280, 0, 10, 10], None),
        ([0, 0, 0, 10], None),
        ([0, 0, -5, -5], None),
    ]) {
        assert_eq!(
            region(&mut fixture, &mut client, frame, rectangle)?,
            size,
            "{rectangle:?}"
        );
    }
    Ok(())
}

#[test]
fn buffers_have_the_orientation_of_the_mode() -> anyhow::Result<()> {
    let (mut fixture, mut client) = fixture(3)?;
    let (_, _, output) = fixture.state.test_layer_output.clone().expect("set above");
    output.change_current_state(None, Some(Transform::_90), None, None);
    assert_eq!(
        region(&mut fixture, &mut client, FIRST, [0, 0, 300, 200])?,
        Some((200, 300))
    );
    Ok(())
}

#[test]
fn a_frame_takes_one_fitting_buffer() -> anyhow::Result<()> {
    // Another size or format than announced is the client's error.
    for (size, format) in [
        ((1280, 719), XRGB8888),
        ((720, 1280), XRGB8888),
        ((1280, 720), ARGB8888),
    ] {
        let (mut fixture, mut client) = fixture(3)?;
        client.request(MANAGER, 0, &[FIRST, 0, OUTPUT])?;
        client.create_buffer(SHM, FIRST + 1, size, format)?;
        client.request(FIRST, 0, &[FIRST + 2])?;
        assert_eq!(fixture.error(&mut client)?, (FIRST, 1), "{size:?} {format}");
    }
    // So is a second copy.
    let (mut fixture, mut client) = fixture(3)?;
    client.request(MANAGER, 0, &[FIRST, 0, OUTPUT])?;
    client.create_buffer(SHM, FIRST + 1, (1280, 720), XRGB8888)?;
    client.request(FIRST, 0, &[FIRST + 2])?;
    fixture.pump(&mut client)?;
    assert!(due(&fixture));
    client.request(FIRST, 2, &[FIRST + 2])?;
    assert_eq!(fixture.error(&mut client)?, (FIRST, 0));
    // The connection's end leaves nothing behind.
    drop(client);
    fixture.settle()?;
    assert!(!fixture.state.capture.has_sessions());
    Ok(())
}

#[test]
fn a_copy_fails_when_its_display_changes() -> anyhow::Result<()> {
    // Between the announcement and the copy.
    let (mut fixture, mut client) = fixture(3)?;
    let (_, _, output) = fixture.state.test_layer_output.clone().expect("set above");
    client.request(MANAGER, 0, &[FIRST, 0, OUTPUT])?;
    client.create_buffer(SHM, FIRST + 1, (1280, 720), XRGB8888)?;
    fixture.pump(&mut client)?;
    output.change_current_state(None, Some(Transform::_180), None, None);
    client.request(FIRST, 0, &[FIRST + 2])?;
    let events = fixture.pump(&mut client)?;
    assert_eq!(count(&events, (FIRST, FAILED)), 1, "{events:?}");

    // While the copy waits.
    let frame = FIRST + 3;
    client.request(MANAGER, 0, &[frame, 0, OUTPUT])?;
    client.request(frame, 0, &[FIRST + 2])?;
    let events = fixture.pump(&mut client)?;
    assert_eq!(count(&events, (frame, FAILED)), 0, "{events:?}");
    output.change_current_state(None, Some(Transform::Normal), None, None);
    fixture.state.refresh_capture_constraints();
    let events = fixture.pump(&mut client)?;
    assert_eq!(count(&events, (frame, FAILED)), 1, "{events:?}");
    assert!(!due(&fixture));

    // And when the output goes away.
    let frame = FIRST + 4;
    client.request(MANAGER, 0, &[frame, 0, OUTPUT])?;
    client.request(frame, 0, &[FIRST + 2])?;
    fixture.pump(&mut client)?;
    fixture.state.capture.output_removed(ID);
    let events = fixture.pump(&mut client)?;
    assert_eq!(count(&events, (frame, FAILED)), 1, "{events:?}");
    Ok(())
}

#[test]
fn the_number_of_waiting_copies_is_bounded() -> anyhow::Result<()> {
    let (mut fixture, mut client) = fixture(3)?;
    client.create_buffer(SHM, FIRST, (1280, 720), XRGB8888)?;
    let mut failed = 0;
    for frame in FIRST + 2..FIRST + 72 {
        client.request(MANAGER, 0, &[frame, 0, OUTPUT])?;
        client.request(frame, 0, &[FIRST + 1])?;
        failed += count(&fixture.pump(&mut client)?, (frame, FAILED));
    }
    assert_eq!(failed, 70 - 64);
    Ok(())
}

#[test]
fn frames_outlive_their_manager() -> anyhow::Result<()> {
    let (mut fixture, mut client) = fixture(3)?;
    client.request(MANAGER, 0, &[FIRST, 0, OUTPUT])?;
    client.create_buffer(SHM, FIRST + 1, (1280, 720), XRGB8888)?;
    client.request(MANAGER, 2, &[])?;
    client.request(FIRST, 2, &[FIRST + 2])?;
    let events = fixture.pump(&mut client)?;
    assert_eq!(count(&events, (1, 0)), 0, "{events:?}");
    assert_eq!(count(&events, (FIRST, FAILED)), 0, "{events:?}");
    assert!(due(&fixture), "without a stream every copy is due");
    client.request(FIRST, 1, &[])?;
    fixture.pump(&mut client)?;
    assert!(!fixture.state.capture.has_sessions());
    Ok(())
}

/// Queues a `copy_with_damage` of the whole output into the buffer `FIRST + 1`.
fn copy_with_damage(client: &mut Client, frame: u32) -> anyhow::Result<()> {
    client.request(MANAGER, 0, &[frame, 0, OUTPUT])?;
    client.request(frame, 2, &[FIRST + 1])
}

fn second(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

#[test]
fn damage_goes_to_exactly_one_copy() -> anyhow::Result<()> {
    let (mut fixture, mut client) = fixture(3)?;
    client.create_buffer(SHM, FIRST, (1280, 720), XRGB8888)?;
    let frames: Vec<u32> = (FIRST + 2..FIRST + 10).collect();

    // Of two copies queued at once, the second waits for another change.
    copy_with_damage(&mut client, frames[0])?;
    copy_with_damage(&mut client, frames[1])?;
    fixture.pump(&mut client)?;
    assert_eq!(fixture.state.capture.answer_due_copies(second(1), true), 1);
    assert_eq!(fixture.state.capture.answer_due_copies(second(2), true), 0);
    // Pointer motion is no change of a picture without the pointer.
    fixture.state.capture.mark_cursor_dirty(false);
    assert_eq!(fixture.state.capture.answer_due_copies(second(2), true), 0);
    fixture.state.capture.mark_output_dirty(ID);
    assert_eq!(fixture.state.capture.answer_due_copies(second(3), true), 1);
    let events = fixture.pump(&mut client)?;
    assert_eq!(count(&events, (frames[0], READY)), 1);
    assert_eq!(count(&events, (frames[1], READY)), 1);

    // Cancelling a copy that waits makes no damage.
    copy_with_damage(&mut client, frames[2])?;
    client.request(frames[2], 1, &[])?;
    copy_with_damage(&mut client, frames[3])?;
    fixture.pump(&mut client)?;
    assert_eq!(fixture.state.capture.answer_due_copies(second(4), true), 0);

    // A failed copy leaves its damage to the next, though its object still exists.
    fixture.state.capture.mark_output_dirty(ID);
    assert!(due(&fixture));
    client.request(frames[3], 1, &[])?;
    copy_with_damage(&mut client, frames[4])?;
    fixture.pump(&mut client)?;
    assert_eq!(fixture.state.capture.answer_due_copies(second(5), false), 1);
    copy_with_damage(&mut client, frames[5])?;
    let events = fixture.pump(&mut client)?;
    assert_eq!(count(&events, (frames[4], FAILED)), 1);
    assert_eq!(fixture.state.capture.answer_due_copies(second(6), true), 1);
    Ok(())
}

#[test]
fn copies_of_a_stream_are_a_refresh_apart() -> anyhow::Result<()> {
    let (mut fixture, mut client) = fixture(3)?;
    client.create_buffer(SHM, FIRST, (1280, 720), XRGB8888)?;
    for frame in [FIRST + 2, FIRST + 3] {
        client.request(MANAGER, 0, &[frame, 0, OUTPUT])?;
        client.request(frame, 0, &[FIRST + 1])?;
    }
    fixture.pump(&mut client)?;
    let capture = &mut fixture.state.capture;
    assert_eq!(capture.answer_due_copies(second(1), true), 1);
    assert_eq!(
        capture.answer_due_copies(second(1) + Duration::from_millis(5), true),
        0
    );
    assert_eq!(
        capture.answer_due_copies(second(1) + Duration::from_millis(17), true),
        1
    );
    Ok(())
}

#[test]
fn answered_frames_take_no_session() -> anyhow::Result<()> {
    let (mut fixture, mut client) = fixture(3)?;
    client.create_buffer(SHM, FIRST, (1280, 720), XRGB8888)?;
    for (index, frame) in (1..).zip(FIRST + 2..FIRST + 102) {
        client.request(MANAGER, 0, &[frame, 0, OUTPUT])?;
        client.request(frame, 0, &[FIRST + 1])?;
        fixture.pump(&mut client)?;
        let capture = &mut fixture.state.capture;
        assert_eq!(capture.answer_due_copies(second(index), index % 2 == 0), 1);
        assert!(!capture.has_sessions());
    }
    // The objects still exist, and still refuse a second copy.
    client.request(FIRST + 2, 0, &[FIRST + 1])?;
    assert_eq!(fixture.error(&mut client)?, (FIRST + 2, 0));
    Ok(())
}
