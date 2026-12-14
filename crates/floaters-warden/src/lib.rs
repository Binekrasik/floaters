//! floaters-warden draws every dialog of a Floaters session that asks the user to prove who they
//! are or to approve access: administrator authentication (polkit), keyring unlocking (oo7),
//! application permissions (the portal Access backend) and SSH or GPG passphrases. The passkey
//! source stays behind the `passkeys` feature until applications call the Credentials portal.
//!
//! The compositor starts the warden and hands it a private Wayland connection on which the
//! `floaters_prompt_manager_v1` global is visible. While one of the warden's prompts is active,
//! the compositor runs in secure mode: it draws no other client and sends all input to the
//! prompt. See `docs/security-prompter.md` for the design.
//!
//! Sources run on a service thread and open prompts with the [`hub::Hub`]; the dialog runs on the
//! main thread in [`ui`].
pub mod askpass;
pub mod hub;
pub mod prompt;
pub mod requester;
pub mod screencast;
pub mod secret;
pub mod sources;
pub mod ui;
