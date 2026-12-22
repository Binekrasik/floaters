//! A compositor and clients with fixed object IDs, for tests that track every event.
use crate::state::tests::*;
use smithay::{
    backend::input::KeyState,
    output::{Mode, Output, PhysicalProperties, Subpixel},
    reexports::rustix::{self, fs, net},
};
use std::{io::IoSlice, mem::MaybeUninit, os::fd::AsFd, sync::Arc};

// Objects 1 to 5 belong to `client_surface`; Wayland needs new IDs to arrive in sequence.
pub(super) const SURFACE: u32 = 4;
pub(super) const MANAGER: u32 = 6;
pub(super) const OUTPUT: u32 = 7;
pub(super) const SEAT: u32 = 8;
pub(super) const KEYBOARD: u32 = 9;
pub(super) const POINTER: u32 = 10;
pub(super) const SHM: u32 = 11;
pub(super) const LOCK: u32 = 12;
pub(super) const LOCK_SURFACE: u32 = 13;

pub(super) const LOCKED: (u32, u32) = (LOCK, 0);
pub(super) const FINISHED: (u32, u32) = (LOCK, 1);

/// A wire event as (object, opcode, arguments).
pub(super) type Event = (u32, u32, Vec<u32>);

/// The events in `bytes`.
pub(super) fn events(bytes: &[u8]) -> anyhow::Result<Vec<Event>> {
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
    pub(in crate::state::tests) fn new() -> anyhow::Result<Self> {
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
    pub(super) fn locking_client(
        &mut self,
        data: Arc<ClientState>,
    ) -> anyhow::Result<(Client, Vec<Event>)> {
        let mut client = self.client(data)?;
        client.request(MANAGER, 1, &[LOCK])?;
        let events = self.pump(&mut client)?;
        Ok((client, events))
    }

    /// A client that holds the lock and received `locked`.
    pub(super) fn holder(&mut self) -> anyhow::Result<Client> {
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
    pub(in crate::state::tests) fn pump(
        &mut self,
        client: &mut Client,
    ) -> anyhow::Result<Vec<Event>> {
        self.settle()?;
        events(&drain(&mut client.wire)?)
    }

    pub(in crate::state::tests) fn settle(&mut self) -> anyhow::Result<()> {
        // The second round runs the destructors of clients the first one disconnected.
        for _ in 0..2 {
            self.display.dispatch_clients(&mut self.state)?;
            self.display.flush_clients()?;
        }
        Ok(())
    }

    /// The protocol error `client` gets for what it just sent, as (object, code).
    pub(in crate::state::tests) fn error(
        &mut self,
        client: &mut Client,
    ) -> anyhow::Result<(u32, u32)> {
        let events = self.pump(client)?;
        events
            .iter()
            .find(|event| (event.0, event.1) == (1, 0))
            .map(|event| (event.2[0], event.2[1]))
            .ok_or_else(|| anyhow::anyhow!("no protocol error in {events:?}"))
    }

    pub(super) fn key(&mut self, code: u32, pressed: bool) {
        let state = if pressed {
            KeyState::Pressed
        } else {
            KeyState::Released
        };
        self.state.keyboard_input((code + 8).into(), state, 1);
    }

    pub(super) fn keyboard_focus(&self) -> Option<WlSurface> {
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
    pub(in crate::state::tests) fn request(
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

    pub(super) fn get_lock_surface(&mut self) -> anyhow::Result<()> {
        self.request(LOCK, 1, &[LOCK_SURFACE, SURFACE, OUTPUT])
    }

    /// Attaches a buffer of the given size, using the IDs `pool` and `pool + 1`.
    pub(super) fn attach(&mut self, pool: u32, width: u32, height: u32) -> anyhow::Result<()> {
        self.create_buffer(SHM, pool, (width, height), 0)?;
        self.request(SURFACE, 1, &[pool + 1, 0, 0])
    }

    /// Creates the buffer `pool + 1` of the given size and `wl_shm` format in a new `pool`.
    pub(in crate::state::tests) fn create_buffer(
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

    pub(super) fn commit(&mut self) -> anyhow::Result<()> {
        self.request(SURFACE, 6, &[])
    }
}
