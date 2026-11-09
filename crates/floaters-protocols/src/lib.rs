//! Generated bindings for the private Wayland protocols between the compositor and its shell.
//!
//! Enable the `client` feature for the shell's side and `server` for the compositor's.
#![allow(
    missing_docs,
    unreachable_pub,
    non_camel_case_types,
    non_upper_case_globals,
    clippy::all,
    clippy::pedantic,
    reason = "wayland-scanner output"
)]

/// The compositor's side of `floaters_switcher_content_v1`.
#[cfg(feature = "server")]
pub mod server {
    use wayland_server;
    use wayland_server::protocol::*;

    pub mod __interfaces {
        use wayland_server::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocol/floaters-switcher-content-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_server_code!("protocol/floaters-switcher-content-v1.xml");
}

/// The shell's side of `floaters_switcher_content_v1`.
#[cfg(feature = "client")]
pub mod client {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocol/floaters-switcher-content-v1.xml");
    }
    use self::__interfaces::*;

    wayland_scanner::generate_client_code!("protocol/floaters-switcher-content-v1.xml");
}
