//! `floaters-askpass`: the `SSH_ASKPASS` program of a Floaters session.
//!
//! ssh passes its prompt as the first argument and reads the answer from stdout. When
//! `SSH_ASKPASS_PROMPT` is `confirm` (host key confirmation, `ssh-add -c` keys) or `none`, the
//! request is a question and the exit status carries the answer.
use floaters_warden::askpass::{Client, Request, RequestKind, VERSION, ask};
use std::{io::Write, process::ExitCode};

fn main() -> ExitCode {
    let description = std::env::args().nth(1).unwrap_or_default();
    let kind = match std::env::var("SSH_ASKPASS_PROMPT").as_deref() {
        Ok("confirm") => RequestKind::Confirm,
        Ok("none") => RequestKind::Message,
        _ => RequestKind::Passphrase,
    };
    let request = Request {
        version: VERSION,
        client: Client::Ssh,
        kind,
        description,
        prompt: None,
        error: None,
        repeat: false,
        ok_label: None,
        cancel_label: None,
        requester_pid: rustix::process::getppid()
            .map_or(0, |pid| pid.as_raw_nonzero().get().unsigned_abs()),
    };
    let response = match ask(&request) {
        Ok(response) => response,
        Err(error) => {
            eprintln!("floaters-askpass: {error}");
            return ExitCode::FAILURE;
        }
    };
    if !response.granted {
        return ExitCode::FAILURE;
    }
    if let Some(secret) = &response.secret {
        let mut stdout = std::io::stdout().lock();
        if stdout
            .write_all(secret.as_bytes())
            .and_then(|()| stdout.write_all(b"\n"))
            .and_then(|()| stdout.flush())
            .is_err()
        {
            return ExitCode::FAILURE;
        }
    }
    ExitCode::SUCCESS
}
