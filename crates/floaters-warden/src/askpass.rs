//! The socket protocol between `floaters-askpass`, `pinentry-floaters` and the warden.
//!
//! The warden listens on [`socket_path`] with mode 0600 and accepts only peers running as its own
//! user. A client sends one newline-terminated JSON [`Request`] of at most [`MAX_REQUEST`]
//! bytes and reads one newline-terminated JSON [`Response`].
use serde::{Deserialize, Serialize};
use std::{
    io::{BufRead, BufReader, Read, Write},
    os::unix::net::UnixStream,
    path::PathBuf,
};
use zeroize::Zeroize;

/// The protocol version clients send.
pub const VERSION: u32 = 1;
/// The longest request the warden reads.
pub const MAX_REQUEST: usize = 4096;
/// The longest response a client reads: a secret of the largest size, escaped.
pub const MAX_RESPONSE: usize = 8 * 1024;

/// The program asking, which picks the dialog's fixed title.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Client {
    /// ssh through `SSH_ASKPASS`.
    Ssh,
    /// gpg-agent through `pinentry-program`.
    Gpg,
}

/// What the client asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RequestKind {
    /// A passphrase or PIN.
    Passphrase,
    /// A yes or no answer.
    Confirm,
    /// A message with one button.
    Message,
}

/// One request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Request {
    /// [`VERSION`].
    pub version: u32,
    /// The program asking.
    pub client: Client,
    /// What is asked.
    pub kind: RequestKind,
    /// The caller's description, shown as a quote.
    #[serde(default)]
    pub description: String,
    /// The caller's field label.
    #[serde(default)]
    pub prompt: Option<String>,
    /// What went wrong with the last answer.
    #[serde(default)]
    pub error: Option<String>,
    /// Whether the passphrase is new and typed twice.
    #[serde(default)]
    pub repeat: bool,
    /// Text of the grant button.
    #[serde(default)]
    pub ok_label: Option<String>,
    /// Text of the deny button.
    #[serde(default)]
    pub cancel_label: Option<String>,
    /// The process that asked, usually the client's parent.
    #[serde(default)]
    pub requester_pid: u32,
}

/// The warden's answer.
#[derive(Debug, Default, Deserialize)]
pub struct Response {
    /// Whether the user granted or submitted.
    pub granted: bool,
    /// The passphrase for a granted [`RequestKind::Passphrase`].
    #[serde(default)]
    pub secret: Option<String>,
}

impl Drop for Response {
    fn drop(&mut self) {
        if let Some(secret) = &mut self.secret {
            secret.zeroize();
        }
    }
}

/// `$XDG_RUNTIME_DIR/floaters/prompter.sock`.
pub fn socket_path() -> Option<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR")?;
    Some(
        PathBuf::from(runtime)
            .join("floaters")
            .join("prompter.sock"),
    )
}

/// Sends `request` to the warden and waits for the answer, which may take as long as the user
/// takes.
///
/// # Errors
/// Returns an error when the warden can't be reached or answers something unreadable.
pub fn ask(request: &Request) -> std::io::Result<Response> {
    let path = socket_path().ok_or_else(|| std::io::Error::other("XDG_RUNTIME_DIR is not set"))?;
    let mut stream = UnixStream::connect(path)?;
    let mut line = serde_json::to_vec(request)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    let mut reader = BufReader::new(stream.take(MAX_RESPONSE as u64));
    let mut answer = Vec::new();
    reader.read_until(b'\n', &mut answer)?;
    let response = serde_json::from_slice(&answer);
    answer.zeroize();
    Ok(response?)
}
