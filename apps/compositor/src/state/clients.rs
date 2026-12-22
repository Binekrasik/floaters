//! What each Wayland client may see and do.
use smithay::{
    reexports::wayland_server::backend::{ClientData, ClientId, DisconnectReason},
    wayland::compositor::CompositorClientState,
};
use std::sync::Arc;

/// What a client may do beyond the public protocols.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Role {
    /// Any application, the shell included.
    #[default]
    Ordinary,
    /// floaters-warden, the only client that sees `floaters_prompt_manager_v1`.
    Prompter,
    /// The lock screen the compositor started, the only client that may take over a lock.
    Locker,
}
#[derive(Default)]
pub(crate) struct ClientState {
    pub(super) compositor: CompositorClientState,
    pub(super) surfaces: std::sync::atomic::AtomicUsize,
    role: Role,
}
impl ClientState {
    /// State for the warden's connection.
    pub(crate) fn prompter() -> Self {
        Self {
            role: Role::Prompter,
            ..Self::default()
        }
    }
    /// State for the connection of the lock screen the compositor starts.
    pub(crate) fn locker() -> Self {
        Self {
            role: Role::Locker,
            ..Self::default()
        }
    }
    pub(crate) const fn role(&self) -> Role {
        self.role
    }
}
impl ClientData for ClientState {
    fn initialized(&self, _id: ClientId) {}
    fn disconnected(&self, _id: ClientId, _reason: DisconnectReason) {}
}
pub(crate) fn client_data() -> Arc<ClientState> {
    Arc::new(ClientState::default())
}
