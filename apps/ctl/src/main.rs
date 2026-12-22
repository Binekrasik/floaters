//! `floatersctl`: sends one bounded JSON command to the compositor's private runtime socket.
mod config;

use floaters_ipc::{Command, WindowAction, client};
use std::{path::PathBuf, time::Duration};

/// How long one read or write may take.
const TIMEOUT: Duration = Duration::from_secs(2);

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args().skip(1);
    let mut socket = None;
    let mut command = "snapshot".to_owned();
    while let Some(argument) = arguments.next() {
        if argument == "--socket" {
            socket = arguments.next().map(PathBuf::from);
        } else {
            command = argument;
            break;
        }
    }
    let configuration = command == "config";
    let command = match command.as_str() {
        "config" | "snapshot" => Command::Snapshot,
        "exit" => Command::Exit,
        "workspace" => Command::Workspace {
            index: arguments
                .next()
                .ok_or("workspace needs an index")?
                .parse()?,
        },
        "activate" | "close" | "minimize" | "maximize" | "restore" | "fullscreen" | "snap-left"
        | "snap-right" | "show-desktop" | "cycle" => {
            let action = match command.as_str() {
                "activate" => WindowAction::Activate,
                "close" => WindowAction::Close,
                "minimize" => WindowAction::Minimize,
                "maximize" => WindowAction::Maximize,
                "restore" => WindowAction::Restore,
                "fullscreen" => WindowAction::Fullscreen,
                "snap-left" => WindowAction::SnapLeft,
                "snap-right" => WindowAction::SnapRight,
                "show-desktop" => WindowAction::ShowDesktop,
                _ => WindowAction::Cycle,
            };
            Command::Action {
                action,
                window: arguments.next().map(|id| id.parse()).transpose()?,
            }
        }
        "capture" => Command::Capture {
            output: arguments.next().ok_or("capture needs an output")?,
            path: arguments.next().ok_or("capture needs a PNG path")?,
        },
        _ => {
            return Err(
                "use snapshot, exit, workspace INDEX, capture OUTPUT PATH, or a window action [ID]"
                    .into(),
            );
        }
    };
    let socket = socket
        .or_else(client::default_socket_path)
        .ok_or("use --socket PATH or set FLOATERS_SOCKET")?;
    if configuration {
        return config::run(&socket, arguments);
    }
    let response = client::request(&socket, command, TIMEOUT)?;
    println!("{}", serde_json::to_string_pretty(&response)?);
    if let Some(error) = response.error {
        return Err(error.into());
    }
    Ok(())
}
