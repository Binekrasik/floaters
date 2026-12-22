//! Raw Wayland transactions exercise callback selection without a GPU or client toolkit.
use super::*;
use smithay::{
    backend::renderer::element::{
        RenderElementPresentationState, RenderElementState, RenderElementStates,
    },
    reexports::{calloop::EventLoop, wayland_server::Display},
};
use std::{
    collections::HashMap,
    io::{Read, Write},
    os::unix::net::UnixStream,
};

mod fixture;
mod input;
mod protocols;
mod session;
mod shell;
mod windows;
mod wire;

use wire::*;
