//! Generated bindings for the private Wayland protocols between the compositor, its shell and
//! floaters-warden.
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

/// The compositor's side of the private shell protocols.
#[cfg(feature = "server")]
pub mod server {
    mod switcher_content {
        use wayland_server;
        use wayland_server::protocol::*;

        pub mod __interfaces {
            use wayland_server::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("protocol/floaters-switcher-content-v1.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_server_code!("protocol/floaters-switcher-content-v1.xml");
    }
    mod prompt {
        use wayland_server;
        use wayland_server::protocol::*;

        pub mod __interfaces {
            use wayland_server::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("protocol/floaters-prompt-v1.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_server_code!("protocol/floaters-prompt-v1.xml");
    }
    pub use prompt::{floaters_prompt_manager_v1, floaters_prompt_v1};
    mod shell_surface {
        use wayland_server;
        use wayland_server::protocol::*;

        pub mod __interfaces {
            use wayland_server::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("protocol/floaters-shell-surface-v1.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_server_code!("protocol/floaters-shell-surface-v1.xml");
    }
    pub use shell_surface::{floaters_shell_surface_effects_v1, floaters_shell_surface_manager_v1};
    pub use switcher_content::{
        floaters_switcher_content_manager_v1, floaters_switcher_surface_content_v1,
    };
}

/// The shell's side of the private shell protocols.
#[cfg(feature = "client")]
pub mod client {
    mod switcher_content {
        use wayland_client;
        use wayland_client::protocol::*;

        pub mod __interfaces {
            use wayland_client::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("protocol/floaters-switcher-content-v1.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_client_code!("protocol/floaters-switcher-content-v1.xml");
    }
    mod prompt {
        use wayland_client;
        use wayland_client::protocol::*;

        pub mod __interfaces {
            use wayland_client::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("protocol/floaters-prompt-v1.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_client_code!("protocol/floaters-prompt-v1.xml");
    }
    pub use prompt::{floaters_prompt_manager_v1, floaters_prompt_v1};
    mod shell_surface {
        use wayland_client;
        use wayland_client::protocol::*;

        pub mod __interfaces {
            use wayland_client::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("protocol/floaters-shell-surface-v1.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_client_code!("protocol/floaters-shell-surface-v1.xml");
    }
    pub use shell_surface::{floaters_shell_surface_effects_v1, floaters_shell_surface_manager_v1};
    pub use switcher_content::{
        floaters_switcher_content_manager_v1, floaters_switcher_surface_content_v1,
    };
}
