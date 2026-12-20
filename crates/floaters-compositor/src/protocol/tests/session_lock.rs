//! Raw Wayland transactions for `ext_session_lock_v1`: what unlocks a session, what doesn't, and
//! that a locked session gives its clients neither focus nor input.
use super::*;
use smithay::{
    backend::input::{ButtonState, KeyState},
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::rustix::{self, fs, net},
};
use std::{io::IoSlice, mem::MaybeUninit, os::fd::AsFd};

// Objects 1 to 5 belong to `client_surface`; Wayland needs new IDs to arrive in sequence.
const SURFACE: u32 = 4;
const MANAGER: u32 = 6;
const OUTPUT: u32 = 7;
const SEAT: u32 = 8;
const KEYBOARD: u32 = 9;
const POINTER: u32 = 10;
const SHM: u32 = 11;
const LOCK: u32 = 12;
const LOCK_SURFACE: u32 = 13;

const LOCKED: (u32, u32) = (LOCK, 0);
const FINISHED: (u32, u32) = (LOCK, 1);
const CONFIGURE: (u32, u32) = (LOCK_SURFACE, 0);

const KEY_A: u32 = 30;
const KEY_L: u32 = 38;
const KEY_LEFTMETA: u32 = 125;

/// A wire event as (object, opcode, arguments).
pub(super) type Event = (u32, u32, Vec<u32>);

/// The events in `bytes`.
fn events(bytes: &[u8]) -> anyhow::Result<Vec<Event>> {
    let words: Vec<u32> = bytes
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| u32::from_ne_bytes(*word))
        .collect();
    let mut remaining = words.as_slice();
    let mut events = Vec::new();
    while let [object, header, ..] = *remaining {
        let length = usize::try_from(header >> 16)? / 4;
        anyhow::ensure!(
            (2..=remaining.len()).contains(&length),
            "truncated event of object {object}"
        );
        events.push((object, header & 0xffff, remaining[2..length].to_vec()));
        remaining = &remaining[length..];
    }
    Ok(events)
}

pub(super) fn count(events: &[Event], (object, opcode): (u32, u32)) -> usize {
    events
        .iter()
        .filter(|event| (event.0, event.1) == (object, opcode))
        .count()
}

/// A compositor with one 1280x720 output and no backend, so locked frames count as shown.
pub(super) struct Fixture {
    pub(super) state: State,
    pub(super) display: Display<State>,
    _event_loop: EventLoop<'static, State>,
}

impl Fixture {
    pub(super) fn new() -> anyhow::Result<Self> {
        let event_loop = EventLoop::<State>::try_new()?;
        let display = Display::<State>::new()?;
        let mut state = State::new(display.handle(), "test", event_loop.handle())?;
        let output = Output::new(
            "test".into(),
            PhysicalProperties {
                size: (0, 0).into(),
                subpixel: Subpixel::Unknown,
                make: "test".into(),
                model: "test".into(),
            },
        );
        let mode = Mode {
            size: (1280, 720).into(),
            refresh: 60_000,
        };
        output.change_current_state(Some(mode), None, None, Some((0, 0).into()));
        output.create_global::<State>(&display.handle());
        let (id, area) = (floaters_core::OutputId(1), Rect::new(0, 0, 1280, 720)?);
        state.test_output_area = Some((id, area));
        state.test_layer_output = Some((id, area, output));
        Ok(Self {
            state,
            display,
            _event_loop: event_loop,
        })
    }

    fn client(&mut self, data: Arc<ClientState>) -> anyhow::Result<Client> {
        let (mut wire, surface, globals) =
            client_surface_as(&mut self.display, &mut self.state, data)?;
        for (name, version, id) in [
            ("ext_session_lock_manager_v1", 1, MANAGER),
            ("wl_output", 4, OUTPUT),
            ("wl_seat", 5, SEAT),
        ] {
            bind_global(&mut wire, &globals, name, version, id)?;
        }
        let mut client = Client { wire, surface };
        client.request(SEAT, 1, &[KEYBOARD])?;
        client.request(SEAT, 0, &[POINTER])?;
        bind_global(&mut client.wire, &globals, "wl_shm", 1, SHM)?;
        self.pump(&mut client)?;
        Ok(client)
    }

    /// A client that asked for the lock, with the events it got for it.
    fn locking_client(&mut self, data: Arc<ClientState>) -> anyhow::Result<(Client, Vec<Event>)> {
        let mut client = self.client(data)?;
        client.request(MANAGER, 1, &[LOCK])?;
        let events = self.pump(&mut client)?;
        Ok((client, events))
    }

    /// A client that holds the lock and received `locked`.
    fn holder(&mut self) -> anyhow::Result<Client> {
        let (mut client, events) = self.locking_client(client_data())?;
        assert_eq!(
            count(&events, LOCKED),
            0,
            "locked must wait for the locked frames"
        );
        self.state.confirm_lock();
        let events = self.pump(&mut client)?;
        assert_eq!(count(&events, LOCKED), 1);
        assert_eq!(count(&events, FINISHED), 0);
        Ok(client)
    }

    /// Handles everything the clients sent and returns the events `client` got.
    pub(super) fn pump(&mut self, client: &mut Client) -> anyhow::Result<Vec<Event>> {
        self.settle()?;
        events(&drain(&mut client.wire)?)
    }

    pub(super) fn settle(&mut self) -> anyhow::Result<()> {
        // The second round runs the destructors of clients the first one disconnected.
        for _ in 0..2 {
            self.display.dispatch_clients(&mut self.state)?;
            self.display.flush_clients()?;
        }
        Ok(())
    }

    /// The protocol error `client` gets for what it just sent, as (object, code).
    pub(super) fn error(&mut self, client: &mut Client) -> anyhow::Result<(u32, u32)> {
        let events = self.pump(client)?;
        events
            .iter()
            .find(|event| (event.0, event.1) == (1, 0))
            .map(|event| (event.2[0], event.2[1]))
            .ok_or_else(|| anyhow::anyhow!("no protocol error in {events:?}"))
    }

    fn key(&mut self, code: u32, pressed: bool) {
        let state = if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        self.state.keyboard_input((code + 8).into(), state, 1);
    }

    fn keyboard_focus(&self) -> Option<WlSurface> {
        self.state
            .seat
            .get_keyboard()?
            .current_focus()
            .and_then(|focus| {
                smithay::wayland::seat::WaylandFocus::wl_surface(&focus)
                    .map(std::borrow::Cow::into_owned)
            })
    }
}

pub(super) struct Client {
    pub(super) wire: UnixStream,
    pub(super) surface: WlSurface,
}

impl Client {
    pub(super) fn request(
        &mut self,
        object: u32,
        opcode: u32,
        arguments: &[u32],
    ) -> anyhow::Result<()> {
        let size = 8 + 4 * u32::try_from(arguments.len())?;
        let mut request = vec![object, (size << 16) | opcode];
        request.extend_from_slice(arguments);
        self.wire.write_all(&words(&request))?;
        Ok(())
    }

    fn get_lock_surface(&mut self) -> anyhow::Result<()> {
        self.request(LOCK, 1, &[LOCK_SURFACE, SURFACE, OUTPUT])
    }

    /// Attaches a buffer of the given size, using the IDs `pool` and `pool + 1`.
    fn attach(&mut self, pool: u32, width: u32, height: u32) -> anyhow::Result<()> {
        self.create_buffer(SHM, pool, (width, height), 0)?;
        self.request(SURFACE, 1, &[pool + 1, 0, 0])
    }

    /// Creates the buffer `pool + 1` of the given size and `wl_shm` format in a new `pool`.
    pub(super) fn create_buffer(
        &mut self,
        shm: u32,
        pool: u32,
        (width, height): (u32, u32),
        format: u32,
    ) -> anyhow::Result<()> {
        let size = width * height * 4;
        let fd = fs::memfd_create(c"lock-test", fs::MemfdFlags::CLOEXEC)?;
        fs::ftruncate(&fd, u64::from(size))?;
        let fds = [fd.as_fd()];
        let mut space = [MaybeUninit::uninit(); rustix::cmsg_space!(ScmRights(1))];
        let mut ancillary = net::SendAncillaryBuffer::new(&mut space);
        assert!(ancillary.push(net::SendAncillaryMessage::ScmRights(&fds)));
        net::sendmsg(
            &self.wire,
            &[IoSlice::new(&words(&[shm, 16 << 16, pool, size]))],
            &mut ancillary,
            net::SendFlags::empty(),
        )?;
        self.request(pool, 0, &[pool + 1, 0, width, height, width * 4, format])
    }

    fn commit(&mut self) -> anyhow::Result<()> {
        self.request(SURFACE, 6, &[])
    }
}

/// Creates, acknowledges and maps the holder's lock surface.
fn map_lock_surface(fixture: &mut Fixture, client: &mut Client) -> anyhow::Result<()> {
    client.get_lock_surface()?;
    let events = fixture.pump(client)?;
    let configure = events
        .iter()
        .find(|event| (event.0, event.1) == CONFIGURE)
        .expect("a lock surface is configured at once");
    assert_eq!(configure.2[1..], [1280, 720]);
    client.request(LOCK_SURFACE, 1, &[configure.2[0]])?;
    client.attach(14, 1280, 720)?;
    client.commit()?;
    let events = fixture.pump(client)?;
    assert_eq!(count(&events, (1, 0)), 0, "{events:?}");
    Ok(())
}

#[test]
fn the_confirmed_holder_unlocks_with_unlock_and_destroy() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let mut client = fixture.holder()?;
    assert!(fixture.state.is_locked());
    client.request(LOCK, 2, &[])?;
    let events = fixture.pump(&mut client)?;
    assert_eq!(count(&events, (1, 0)), 0);
    assert!(!fixture.state.is_locked());
    Ok(())
}

#[test]
fn invalid_ways_to_end_a_lock_leave_the_session_locked() -> anyhow::Result<()> {
    // unlock_and_destroy before `locked` is invalid_unlock.
    let mut fixture = Fixture::new()?;
    let (mut client, _) = fixture.locking_client(client_data())?;
    client.request(LOCK, 2, &[])?;
    assert_eq!(fixture.error(&mut client)?, (LOCK, 1));
    assert!(fixture.state.is_locked());
    assert!(!fixture.state.session_lock.has_holder());

    // destroy after `locked` is invalid_destroy.
    let mut fixture = Fixture::new()?;
    let mut client = fixture.holder()?;
    client.request(LOCK, 0, &[])?;
    assert_eq!(fixture.error(&mut client)?, (LOCK, 0));
    assert!(fixture.state.is_locked());
    assert!(!fixture.state.session_lock.has_holder());

    // destroy before `locked` is allowed, and still doesn't unlock.
    let mut fixture = Fixture::new()?;
    let (mut client, _) = fixture.locking_client(client_data())?;
    client.request(LOCK, 0, &[])?;
    let events = fixture.pump(&mut client)?;
    assert_eq!(count(&events, (1, 0)), 0);
    assert!(fixture.state.is_locked());
    assert!(!fixture.state.session_lock.has_holder());
    Ok(())
}

#[test]
fn a_dead_lock_client_is_replaced_only_by_the_compositors_own() -> anyhow::Result<()> {
    for confirmed in [false, true] {
        let mut fixture = Fixture::new()?;
        let client = if confirmed {
            let mut client = fixture.holder()?;
            map_lock_surface(&mut fixture, &mut client)?;
            client
        } else {
            fixture.locking_client(client_data())?.0
        };
        drop(client);
        fixture.settle()?;
        assert!(fixture.state.is_locked(), "confirmed: {confirmed}");
        assert!(!fixture.state.session_lock.has_holder());
        assert_eq!(fixture.state.session_lock.surfaces().count(), 0);
        assert_eq!(fixture.keyboard_focus(), None);

        // An ordinary client gets `finished` and can't turn that into an unlock.
        let (mut intruder, events) = fixture.locking_client(client_data())?;
        assert_eq!(count(&events, FINISHED), 1);
        fixture.state.confirm_lock();
        assert_eq!(count(&fixture.pump(&mut intruder)?, LOCKED), 0);
        intruder.get_lock_surface()?;
        assert_eq!(count(&fixture.pump(&mut intruder)?, CONFIGURE), 0);
        intruder.request(LOCK, 2, &[])?;
        assert_eq!(fixture.error(&mut intruder)?, (LOCK, 1));
        assert!(fixture.state.is_locked());

        let (mut locker, events) = fixture.locking_client(Arc::new(ClientState::locker()))?;
        assert_eq!(count(&events, FINISHED), 0);
        assert!(fixture.state.session_lock.has_holder());
        fixture.state.confirm_lock();
        assert_eq!(count(&fixture.pump(&mut locker)?, LOCKED), 1);
        locker.request(LOCK, 2, &[])?;
        fixture.pump(&mut locker)?;
        assert!(!fixture.state.is_locked());
    }
    Ok(())
}

#[test]
fn a_held_lock_refuses_every_other_client() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let mut holder = fixture.holder()?;
    for data in [client_data(), Arc::new(ClientState::locker())] {
        let (mut other, events) = fixture.locking_client(data)?;
        assert_eq!(count(&events, FINISHED), 1);
        other.request(LOCK, 0, &[])?;
        assert_eq!(count(&fixture.pump(&mut other)?, (1, 0)), 0);
        assert!(fixture.state.session_lock.has_holder());
    }
    holder.request(LOCK, 2, &[])?;
    fixture.pump(&mut holder)?;
    assert!(!fixture.state.is_locked());
    Ok(())
}

#[test]
fn a_late_lock_screen_of_the_compositor_does_not_lock_an_unlocked_session() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let (_client, events) = fixture.locking_client(Arc::new(ClientState::locker()))?;
    assert_eq!(count(&events, FINISHED), 1);
    assert!(!fixture.state.is_locked());
    Ok(())
}

#[test]
fn logind_unlocks_and_the_old_lock_object_has_no_power_over_the_next_lock() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let mut old = fixture.holder()?;
    fixture.state.unlock_from_logind();
    assert!(!fixture.state.is_locked());
    assert_eq!(count(&fixture.pump(&mut old)?, FINISHED), 1);

    let _new = fixture.holder()?;
    old.request(LOCK, 2, &[])?;
    assert_eq!(count(&fixture.pump(&mut old)?, (1, 0)), 0);
    assert!(
        fixture.state.is_locked(),
        "a finished lock unlocked a newer one"
    );
    assert!(fixture.state.session_lock.has_holder());
    Ok(())
}

#[test]
fn lock_surfaces_that_break_the_protocol_end_the_client_and_stay_locked() -> anyhow::Result<()> {
    type Break = fn(&mut Client, u32) -> anyhow::Result<()>;
    let cases: [(&str, Break, (u32, u32)); 8] = [
        (
            "first commit without a buffer",
            |client, serial| {
                client.request(LOCK_SURFACE, 1, &[serial])?;
                client.commit()
            },
            (LOCK_SURFACE, 1),
        ),
        (
            "committed buffer no longer fits",
            |client, serial| {
                client.request(LOCK_SURFACE, 1, &[serial])?;
                client.attach(14, 1280, 720)?;
                client.commit()?;
                client.request(SURFACE, 8, &[2])?;
                client.commit()
            },
            (LOCK_SURFACE, 2),
        ),
        (
            "commit before the first ack",
            |client, _| client.commit(),
            (LOCK_SURFACE, 0),
        ),
        (
            "null buffer",
            |client, serial| {
                client.request(LOCK_SURFACE, 1, &[serial])?;
                client.request(SURFACE, 1, &[0, 0, 0])?;
                client.commit()
            },
            (LOCK_SURFACE, 1),
        ),
        (
            "wrong size",
            |client, serial| {
                client.request(LOCK_SURFACE, 1, &[serial])?;
                client.attach(14, 640, 480)?;
                client.commit()
            },
            (LOCK_SURFACE, 2),
        ),
        (
            "unknown serial",
            |client, serial| client.request(LOCK_SURFACE, 1, &[serial.wrapping_add(1000)]),
            (LOCK_SURFACE, 3),
        ),
        (
            "second surface on the output",
            |client, _| {
                client.request(3, 0, &[14])?;
                client.request(LOCK, 1, &[15, 14, OUTPUT])
            },
            (LOCK, 3),
        ),
        (
            "surface with a role",
            |client, _| client.request(LOCK, 1, &[14, SURFACE, OUTPUT]),
            (LOCK, 2),
        ),
    ];
    for (name, broken, expected) in cases {
        let mut fixture = Fixture::new()?;
        let mut client = fixture.holder()?;
        client.get_lock_surface()?;
        let events = fixture.pump(&mut client)?;
        let serial = events
            .iter()
            .find(|event| (event.0, event.1) == CONFIGURE)
            .expect("configured")
            .2[0];
        broken(&mut client, serial)?;
        assert_eq!(fixture.error(&mut client)?, expected, "{name}");
        assert!(fixture.state.is_locked(), "{name}");
        assert!(!fixture.state.session_lock.has_holder(), "{name}");
    }

    let mut fixture = Fixture::new()?;
    let mut client = fixture.holder()?;
    client.attach(13, 1280, 720)?;
    client.request(LOCK, 1, &[15, SURFACE, OUTPUT])?;
    assert_eq!(
        fixture.error(&mut client)?,
        (LOCK, 4),
        "surface with a buffer"
    );
    assert!(fixture.state.is_locked());
    Ok(())
}

#[test]
fn a_resized_output_configures_its_lock_surface_again_and_a_lost_one_drops_it() -> anyhow::Result<()>
{
    let mut fixture = Fixture::new()?;
    let mut client = fixture.holder()?;
    map_lock_surface(&mut fixture, &mut client)?;
    let (id, area, output) = fixture
        .state
        .test_layer_output
        .clone()
        .expect("test output");
    fixture.state.test_layer_output = Some((id, Rect::new(0, 0, 800, 600)?, output.clone()));
    fixture.state.sync_lock_outputs();
    let events = fixture.pump(&mut client)?;
    let configure = events
        .iter()
        .find(|event| (event.0, event.1) == CONFIGURE)
        .expect("configured for the new size");
    assert_eq!(configure.2[1..], [800, 600]);

    let gone = floaters_core::OutputId(2);
    fixture.state.test_layer_output = Some((gone, area, output));
    fixture.state.sync_lock_outputs();
    assert_eq!(fixture.state.session_lock.surfaces().count(), 0);
    assert!(fixture.state.is_locked());
    assert!(fixture.state.session_lock.has_holder());
    Ok(())
}

#[test]
fn a_locked_session_keeps_focus_and_input_from_the_desktop() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let (mut wire, window, id) =
        resizing::window_client(&mut fixture.display, &mut fixture.state, false)?;
    // The window's keyboard (ID 14) next to its pointer from `window_client` (ID 7).
    wire.write_all(&words(&[6, (12 << 16) | 1, 14]))?;
    fixture.settle()?;
    let inside = (200.0, 200.0);
    fixture.state.motion(inside.into(), 1);
    assert_eq!(fixture.keyboard_focus(), Some(window.clone()));
    fixture.key(KEY_A, true);
    fixture.key(KEY_A, false);
    fixture.settle()?;
    let before = events(&drain(&mut wire)?)?;
    assert_eq!(count(&before, (14, 3)), 2, "keys reach the focused window");

    let mut client = fixture.holder()?;
    assert_eq!(fixture.keyboard_focus(), None);
    fixture.settle()?;
    let leaves = events(&drain(&mut wire)?)?;
    assert_eq!(count(&leaves, (14, 2)), 1, "the keyboard leaves");
    assert_eq!(count(&leaves, (7, 1)), 1, "the pointer leaves");

    let poke = |fixture: &mut Fixture| {
        fixture.key(KEY_A, true);
        fixture.key(KEY_A, false);
        fixture.state.focus(id);
        fixture.state.motion((210.0, 210.0).into(), 2);
        fixture.state.button(0x110, ButtonState::Pressed, 3);
        fixture.state.button(0x110, ButtonState::Released, 4);
        fixture.state.motion(inside.into(), 5);
        fixture
            .state
            .touch_down(Some(1).into(), (200.0, 200.0).into(), 6);
        fixture.state.touch_up(Some(1).into(), 7);
        fixture
            .state
            .apply_action(crate::actions::Action::Close, Some(id));
    };
    poke(&mut fixture);
    assert_eq!(fixture.keyboard_focus(), None, "no lock surface yet");

    map_lock_surface(&mut fixture, &mut client)?;
    assert_eq!(fixture.keyboard_focus(), Some(client.surface.clone()));
    poke(&mut fixture);
    assert_eq!(fixture.keyboard_focus(), Some(client.surface.clone()));
    let lock_events = fixture.pump(&mut client)?;
    assert_eq!(count(&lock_events, (KEYBOARD, 3)), 2, "keys");
    assert_eq!(count(&lock_events, (POINTER, 3)), 2, "buttons");
    let leaked = events(&drain(&mut wire)?)?;
    assert!(
        leaked.iter().all(|event| ![7, 10, 14].contains(&event.0)),
        "the locked desktop got {leaked:?}"
    );

    // The key that confirms the password is still down when the session unlocks.
    fixture.key(KEY_A, true);
    client.request(LOCK, 2, &[])?;
    fixture.settle()?;
    assert_eq!(fixture.keyboard_focus(), Some(window));
    fixture.key(KEY_A, false);
    fixture.settle()?;
    let after = events(&drain(&mut wire)?)?;
    assert_eq!(count(&after, (14, 1)), 1, "the keyboard comes back");
    assert_eq!(count(&after, (14, 3)), 0, "the password's key leaked");
    fixture.key(KEY_A, true);
    fixture.settle()?;
    assert_eq!(count(&events(&drain(&mut wire)?)?, (14, 3)), 1);
    Ok(())
}

#[test]
fn super_l_locks_and_pressing_it_again_changes_nothing() -> anyhow::Result<()> {
    let mut fixture = Fixture::new()?;
    let super_l = |fixture: &mut Fixture| {
        fixture.key(KEY_LEFTMETA, true);
        fixture.key(KEY_L, true);
        fixture.key(KEY_L, false);
        fixture.key(KEY_LEFTMETA, false);
    };
    super_l(&mut fixture);
    assert!(fixture.state.is_locked());
    super_l(&mut fixture);
    assert!(fixture.state.is_locked());
    Ok(())
}
