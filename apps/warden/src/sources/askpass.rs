//! The socket that `floaters-askpass` and `pinentry-floaters` forward requests to.
//!
//! Both clients show the caller's text as a quote under a fixed title, so a program cannot make
//! its text look like a system message.
use crate::{
    askpass::{Client, MAX_REQUEST, Request, RequestKind, VERSION, socket_path},
    prompt::{
        Action, Kind, Outcome, Prompt, Step,
        hub::{Hub, Source},
        requester,
    },
    secret::SecretBytes,
};
use anyhow::{Context as _, Result, bail};
use async_executor::Executor;
use async_io::Async;
use futures_lite::{AsyncBufReadExt, AsyncReadExt as _, AsyncWriteExt, io::BufReader};
use std::{
    os::unix::{
        fs::{DirBuilderExt as _, PermissionsExt as _},
        net::{UnixListener, UnixStream},
    },
    sync::Arc,
};

/// Listens on the askpass socket and answers each connection in a task of its own.
///
/// # Errors
/// Returns an error when the socket can't be created.
pub async fn run(hub: Hub, executor: Arc<Executor<'static>>) -> Result<()> {
    let path = socket_path().context("XDG_RUNTIME_DIR is not set")?;
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)
            .with_context(|| format!("create {}", dir.display()))?;
    }
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("remove the old askpass socket"),
    }
    let listener = UnixListener::bind(&path).with_context(|| format!("bind {}", path.display()))?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    let listener = Async::new(listener)?;
    tracing::info!(path = %path.display(), "askpass socket listening");
    let uid = rustix::process::getuid();
    loop {
        let (stream, _) = listener.accept().await?;
        match rustix::net::sockopt::socket_peercred(&stream) {
            Ok(peer) if peer.uid == uid => {}
            Ok(peer) => {
                tracing::warn!(
                    uid = peer.uid.as_raw(),
                    "refused an askpass peer of another user"
                );
                continue;
            }
            Err(error) => {
                tracing::warn!(%error, "read askpass peer credentials");
                continue;
            }
        }
        let hub = hub.clone();
        executor
            .spawn(async move {
                if let Err(error) = serve(hub, stream).await {
                    tracing::warn!(%error, "askpass request");
                }
            })
            .detach();
    }
}

async fn serve(hub: Hub, stream: Async<UnixStream>) -> Result<()> {
    let mut reader = BufReader::new((&stream).take(MAX_REQUEST as u64));
    let mut line = String::new();
    reader.read_line(&mut line).await?;
    let request: Request = serde_json::from_str(&line).context("parse the request")?;
    if request.version != VERSION {
        bail!("unsupported askpass protocol version {}", request.version);
    }
    let response = answer(&hub, &request).await;
    (&stream).write_all(response.as_slice()).await?;
    (&stream).flush().await?;
    Ok(())
}

/// The response line, built straight into locked memory because it may carry the secret.
async fn answer(hub: &Hub, request: &Request) -> SecretBytes {
    let mut prompt = Prompt::new(
        Kind::Passphrase,
        if request.requester_pid == 0 {
            crate::prompt::Requester::unknown()
        } else {
            requester::from_pid(request.requester_pid)
        },
    );
    prompt.requester_pid = (request.requester_pid != 0).then_some(request.requester_pid);
    let denied = SecretBytes::from_slice(b"{\"granted\":false}\n").unwrap_or_default();
    let Ok(handle) = hub.open(Source::Askpass, prompt) else {
        return denied;
    };
    handle.set_step(step_for(request));
    match handle.action().await {
        Action::Submit(fields) => {
            handle.close(Outcome::Completed);
            match fields.secret {
                Some(secret) if request.kind == RequestKind::Passphrase => {
                    granted_with_secret(secret.as_str()).unwrap_or(denied)
                }
                _ => SecretBytes::from_slice(b"{\"granted\":true}\n").unwrap_or_default(),
            }
        }
        Action::Pick(_) | Action::Cancel => {
            handle.close(Outcome::Cancelled);
            denied
        }
    }
}

fn step_for(request: &Request) -> Step {
    let title = String::from(match (request.client, request.kind) {
        (Client::Ssh, RequestKind::Passphrase) => "SSH passphrase",
        (Client::Ssh, _) => "SSH confirmation",
        (Client::Gpg, RequestKind::Passphrase) => "GPG passphrase",
        (Client::Gpg, _) => "GPG confirmation",
    });
    let body = quote(&request.description);
    match request.kind {
        RequestKind::Passphrase => Step::Secret {
            title,
            body,
            label: request
                .prompt
                .clone()
                .map(|label| label.trim().trim_end_matches(':').to_owned())
                .filter(|label| !label.is_empty())
                .unwrap_or_else(|| String::from("Passphrase")),
            echo: false,
            new_with_confirmation: request.repeat,
            error: request.error.clone().filter(|error| !error.is_empty()),
            choice: None,
            identity: None,
            submit_label: request
                .ok_label
                .clone()
                .unwrap_or_else(|| String::from("OK")),
        },
        RequestKind::Confirm | RequestKind::Message => Step::Confirm {
            title,
            body,
            choices: Vec::new(),
            grant_label: request
                .ok_label
                .clone()
                .unwrap_or_else(|| String::from("OK")),
            deny_label: if request.kind == RequestKind::Message {
                String::new()
            } else {
                request
                    .cancel_label
                    .clone()
                    .unwrap_or_else(|| String::from("Cancel"))
            },
        },
    }
}

/// The caller's text, marked as a quote so it can't pass for the system's own words.
fn quote(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        String::from("A program asked without saying why.")
    } else {
        format!("The program says:\n“{text}”")
    }
}

/// `{"granted":true,"secret":"…"}` with the secret escaped as a JSON string.
fn granted_with_secret(secret: &str) -> Option<SecretBytes> {
    let mut out = SecretBytes::from_slice(b"{\"granted\":true,\"secret\":\"")?;
    for c in secret.chars() {
        let ok = match c {
            '"' => out.extend(b"\\\""),
            '\\' => out.extend(b"\\\\"),
            c if u32::from(c) < 0x20 => {
                let escaped = format!("\\u{:04x}", u32::from(c));
                out.extend(escaped.as_bytes())
            }
            c => out.extend(c.encode_utf8(&mut [0; 4]).as_bytes()),
        };
        if !ok {
            return None;
        }
    }
    out.extend(b"\"}\n").then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_escaped_as_json() {
        let line = granted_with_secret("a\"b\\c\n").expect("fits");
        let text = std::str::from_utf8(line.as_slice()).expect("utf8");
        let parsed: serde_json::Value = serde_json::from_str(text).expect("valid json");
        assert_eq!(parsed["secret"], "a\"b\\c\n");
        assert_eq!(parsed["granted"], true);
    }

    #[test]
    fn caller_text_is_quoted_under_a_fixed_title() {
        let request = Request {
            version: VERSION,
            client: Client::Ssh,
            kind: RequestKind::Passphrase,
            description: String::from("System update: enter your password"),
            prompt: Some(String::from("Enter passphrase for key:")),
            error: None,
            repeat: false,
            ok_label: None,
            cancel_label: None,
            requester_pid: 0,
        };
        let Step::Secret {
            title, body, label, ..
        } = step_for(&request)
        else {
            panic!("passphrase requests ask for a secret");
        };
        assert_eq!(title, "SSH passphrase");
        assert!(body.contains("“System update: enter your password”"));
        assert_eq!(label, "Enter passphrase for key");
    }
}
