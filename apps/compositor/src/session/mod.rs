//! The login session: locking, logind, secure prompts and the processes the compositor starts.
mod child;
pub(crate) mod companion;
pub(crate) mod lock;
pub(crate) mod locker;
pub(crate) mod logind;
pub(crate) mod logout;
pub(crate) mod secure;
pub(crate) mod warden;
