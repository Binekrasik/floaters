//! The polkit authentication agent.
//!
//! The agent registers for the warden's logind session and exports
//! `org.freedesktop.PolicyKit1.AuthenticationAgent`. Each `BeginAuthentication` becomes a prompt
//! that runs the PAM conversation through polkit's agent helper, so the warden needs neither
//! libpolkit-agent nor a setuid binary: polkit 127 runs the helper as a socket-activated service
//! at [`HELPER_SOCKET`]. The helper reports the result to polkitd itself; the agent only has to
//! finish the conversation. The reference client is `src/polkitagent/polkitagentsession.c`.
use crate::{
    hub::{Handle, Hub, Source},
    prompt::{Action, Kind, Outcome, PickOption, Prompt, Step},
    requester,
};
use anyhow::{Context as _, Result, bail};
use futures_lite::{
    AsyncBufReadExt, AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt, FutureExt as _,
    io::{BufReader, split},
};
use std::{
    collections::{BTreeSet, HashMap},
    os::unix::net::UnixStream,
    process::{Command, Stdio},
    sync::{Arc, Mutex, PoisonError},
};
use zbus::zvariant::{OwnedValue, Value};

/// Where polkit 127 listens for agents.
pub const HELPER_SOCKET: &str = "/run/polkit/agent-helper.socket";
/// The helper started directly when the socket is missing.
const HELPER_BINARY: &str = "/usr/lib/polkit-1/polkit-agent-helper-1";
const AGENT_PATH: &str = "/org/thornyos/Floaters/PolicyKit1/AuthenticationAgent";
/// Failed attempts before the agent gives up on a request.
const MAX_ATTEMPTS: u32 = 3;
/// The longest helper line the agent reads.
const MAX_LINE: usize = 4096;

/// Errors polkitd understands in a `BeginAuthentication` reply.
#[derive(Debug, zbus::DBusError)]
#[zbus(prefix = "org.freedesktop.PolicyKit1.Error")]
pub enum AgentError {
    /// A D-Bus error.
    #[zbus(error)]
    ZBus(zbus::Error),
    /// Authentication failed.
    Failed(String),
    /// The user dismissed the dialog.
    Cancelled(String),
}

/// One line from the agent helper, after unescaping.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HelperLine {
    /// PAM asks for hidden input.
    PromptEchoOff(String),
    /// PAM asks for visible input.
    PromptEchoOn(String),
    /// PAM reports an error.
    ErrorMsg(String),
    /// PAM reports information, such as "Place your finger on the reader".
    TextInfo(String),
    /// Authentication succeeded.
    Success,
    /// Authentication failed.
    Failure,
    /// Anything else, which the agent ignores.
    Other(String),
}

/// Parses one helper line without its newline.
pub fn parse_line(line: &str) -> HelperLine {
    let line = line.trim_end_matches(['\n', '\r']);
    let text = |rest: &str| unescape(rest.strip_prefix(' ').unwrap_or(rest));
    if line == "SUCCESS" {
        HelperLine::Success
    } else if line == "FAILURE" {
        HelperLine::Failure
    } else if let Some(rest) = line.strip_prefix("PAM_PROMPT_ECHO_OFF") {
        HelperLine::PromptEchoOff(text(rest))
    } else if let Some(rest) = line.strip_prefix("PAM_PROMPT_ECHO_ON") {
        HelperLine::PromptEchoOn(text(rest))
    } else if let Some(rest) = line.strip_prefix("PAM_ERROR_MSG") {
        HelperLine::ErrorMsg(text(rest))
    } else if let Some(rest) = line.strip_prefix("PAM_TEXT_INFO") {
        HelperLine::TextInfo(text(rest))
    } else {
        HelperLine::Other(line.to_owned())
    }
}

/// Undoes the helper's C-style escaping the way `g_strcompress` does: the escapes `\b`,
/// `\f`, `\n`, `\r`, `\t`, `\v`, `\"` and `\\`, up to three octal digits, and any other escaped
/// character standing for itself.
pub fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let byte = bytes[index];
        index += 1;
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        let Some(&next) = bytes.get(index) else {
            break;
        };
        index += 1;
        match next {
            b'0'..=b'7' => {
                let mut value = u32::from(next - b'0');
                for _ in 0..2 {
                    match bytes.get(index) {
                        Some(&digit @ b'0'..=b'7') => {
                            value = value * 8 + u32::from(digit - b'0');
                            index += 1;
                        }
                        _ => break,
                    }
                }
                out.push(u8::try_from(value & 0xff).unwrap_or(b'?'));
            }
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'n' => out.push(b'\n'),
            b'r' => out.push(b'\r'),
            b't' => out.push(b'\t'),
            b'v' => out.push(0x0b),
            other => out.push(other),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A local account, as `/etc/passwd` lists it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Account {
    name: String,
    uid: u32,
    gid: u32,
}

fn accounts(passwd: &str) -> Vec<Account> {
    passwd
        .lines()
        .filter_map(|line| {
            let mut fields = line.split(':');
            let name = fields.next()?.to_owned();
            let _password = fields.next()?;
            let uid = fields.next()?.parse().ok()?;
            let gid = fields.next()?.parse().ok()?;
            Some(Account { name, uid, gid })
        })
        .collect()
}

/// The user names `identities` stand for, in order and without repeats. Groups expand to their
/// members and to the users whose primary group they are.
///
/// Only `/etc/passwd` and `/etc/group` are read, so accounts that exist only in other NSS
/// databases are skipped.
fn identity_users(
    identities: &[(String, HashMap<String, OwnedValue>)],
    passwd: &str,
    group: &str,
) -> Vec<String> {
    let accounts = accounts(passwd);
    let mut seen = BTreeSet::new();
    let mut users = Vec::new();
    let mut push = |name: &str| {
        if seen.insert(name.to_owned()) {
            users.push(name.to_owned());
        }
    };
    for (kind, details) in identities {
        match kind.as_str() {
            "unix-user" => {
                let Some(uid) = details.get("uid").and_then(|uid| u32::try_from(uid).ok()) else {
                    continue;
                };
                if let Some(account) = accounts.iter().find(|account| account.uid == uid) {
                    push(&account.name);
                }
            }
            "unix-group" => {
                let Some(gid) = details.get("gid").and_then(|gid| u32::try_from(gid).ok()) else {
                    continue;
                };
                for account in accounts.iter().filter(|account| account.gid == gid) {
                    push(&account.name);
                }
                let members = group.lines().find_map(|line| {
                    let fields: Vec<&str> = line.split(':').collect();
                    (fields.len() >= 4 && fields[2].parse::<u32>().ok() == Some(gid))
                        .then(|| fields[3].to_owned())
                });
                for member in members.iter().flat_map(|members| members.split(',')) {
                    if !member.is_empty() {
                        push(member);
                    }
                }
            }
            _ => {}
        }
    }
    users
}

/// The agent object polkitd calls.
pub struct Agent {
    hub: Hub,
    /// The user the warden runs as, preselected when several identities qualify.
    user: Option<String>,
    /// Cancels the conversation for each cookie in progress.
    cancels: Arc<Mutex<HashMap<String, async_channel::Sender<()>>>>,
}

#[zbus::interface(name = "org.freedesktop.PolicyKit1.AuthenticationAgent")]
impl Agent {
    /// Runs one authentication and replies once it finishes.
    async fn begin_authentication(
        &self,
        action_id: String,
        message: String,
        icon_name: String,
        details: HashMap<String, String>,
        cookie: String,
        identities: Vec<(String, HashMap<String, OwnedValue>)>,
    ) -> Result<(), AgentError> {
        tracing::info!(action = %action_id, "polkit asked for authentication");
        let (cancel, cancelled) = async_channel::bounded(1);
        self.cancels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(cookie.clone(), cancel);
        let request = Request {
            action_id,
            icon_name,
            message,
            details,
            cookie: cookie.clone(),
            identities,
        };
        let result = self
            .authenticate(request)
            .or(async {
                let _ = cancelled.recv().await;
                Err(AgentError::Cancelled(String::from("cancelled by polkitd")))
            })
            .await;
        self.cancels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&cookie);
        result
    }

    /// Ends the authentication for `cookie`, closing its dialog and helper connection.
    fn cancel_authentication(&self, cookie: &str) {
        let cancel = self
            .cancels
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(cookie);
        if let Some(cancel) = cancel {
            let _ = cancel.try_send(());
        }
    }
}

struct Request {
    action_id: String,
    icon_name: String,
    message: String,
    details: HashMap<String, String>,
    cookie: String,
    identities: Vec<(String, HashMap<String, OwnedValue>)>,
}

impl Agent {
    async fn authenticate(&self, request: Request) -> Result<(), AgentError> {
        let passwd = std::fs::read_to_string("/etc/passwd").unwrap_or_default();
        let group = std::fs::read_to_string("/etc/group").unwrap_or_default();
        let users = identity_users(&request.identities, &passwd, &group);
        if users.is_empty() {
            return Err(AgentError::Failed(String::from(
                "no identity to authenticate as",
            )));
        }
        let mut requester = requester_of(&request.details);
        if requester.icon.is_none() && !request.icon_name.is_empty() {
            requester.icon = Some(request.icon_name.clone());
        }
        let mut prompt = Prompt::new(Kind::Admin, requester);
        prompt.requester_pid = request
            .details
            .get("polkit.subject-pid")
            .and_then(|pid| pid.parse().ok());
        prompt
            .details
            .push((String::from("Action"), request.action_id.clone()));
        if let Some(command) = request.details.get("command_line") {
            prompt
                .details
                .push((String::from("Command"), command.clone()));
        }
        let handle = self
            .hub
            .open(Source::Polkit, prompt)
            .map_err(|refused| AgentError::Cancelled(refused.to_string()))?;
        let Some(user) = pick_user(&handle, &request.message, &users, self.user.as_deref()).await
        else {
            handle.close(Outcome::Cancelled);
            return Err(AgentError::Cancelled(String::from("dismissed")));
        };
        let mut error = None;
        for attempt in 1..=MAX_ATTEMPTS {
            match converse(&handle, &request, &user, error.take()).await {
                Ok(Conversation::Success) => {
                    handle.close(Outcome::Completed);
                    return Ok(());
                }
                Ok(Conversation::Cancelled) => {
                    handle.close(Outcome::Cancelled);
                    return Err(AgentError::Cancelled(String::from("dismissed")));
                }
                Ok(Conversation::Failure(message)) => {
                    tracing::info!(attempt, "polkit authentication failed");
                    error = Some(message.unwrap_or_else(|| {
                        String::from("Sorry, that didn't work. Please try again.")
                    }));
                }
                Err(failure) => {
                    tracing::warn!(error = %failure, "polkit agent helper");
                    handle.close(Outcome::Failed(failure.to_string()));
                    return Err(AgentError::Failed(failure.to_string()));
                }
            }
        }
        handle.close(Outcome::Failed(String::from("too many attempts")));
        Err(AgentError::Failed(String::from("too many failed attempts")))
    }
}

/// The program `pkexec` runs, or the subject process.
fn requester_of(details: &HashMap<String, String>) -> crate::prompt::Requester {
    if let Some(program) = details.get("program") {
        let name = std::path::Path::new(program).file_name().map_or_else(
            || program.clone(),
            |name| name.to_string_lossy().into_owned(),
        );
        return crate::prompt::Requester {
            name,
            icon: None,
            sandbox_id: None,
            basis: crate::prompt::Basis::Process,
        };
    }
    details
        .get("polkit.subject-pid")
        .and_then(|pid| pid.parse().ok())
        .map_or_else(crate::prompt::Requester::unknown, requester::from_pid)
}

/// Asks which user to authenticate as when several qualify.
async fn pick_user(
    handle: &Handle,
    message: &str,
    users: &[String],
    current: Option<&str>,
) -> Option<String> {
    if let [only] = users {
        return Some(only.clone());
    }
    handle.set_step(Step::Pick {
        title: String::from("Authentication required"),
        body: format!("{message}\nChoose an administrator to authenticate as."),
        options: users
            .iter()
            .map(|user| PickOption {
                id: user.clone(),
                label: user.clone(),
                detail: None,
            })
            .collect(),
        selected: current
            .filter(|current| users.iter().any(|user| user == current))
            .map(str::to_owned),
    });
    match handle.action().await {
        Action::Pick(user) if users.contains(&user) => Some(user),
        _ => None,
    }
}

enum Conversation {
    Success,
    Failure(Option<String>),
    Cancelled,
}

/// Runs one PAM conversation through a fresh helper connection.
async fn converse(
    handle: &Handle,
    request: &Request,
    user: &str,
    error: Option<String>,
) -> Result<Conversation> {
    if std::path::Path::new(HELPER_SOCKET).exists() {
        let stream = async_io::Async::<UnixStream>::connect(HELPER_SOCKET)
            .await
            .context("connect to the polkit agent helper socket")?;
        let (reader, mut writer) = split(stream);
        writer.write_all(user.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.write_all(request.cookie.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
        run_conversation(handle, request, BufReader::new(reader), writer, error).await
    } else {
        let mut child = Command::new(HELPER_BINARY)
            .arg(user)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .with_context(|| format!("start {HELPER_BINARY}"))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            bail!("the helper has no pipes");
        };
        let mut writer = async_io::Async::new(stdin)?;
        let reader = async_io::Async::new(stdout)?;
        writer.write_all(request.cookie.as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
        let result = run_conversation(handle, request, BufReader::new(reader), writer, error).await;
        let _ = child.kill();
        let _ = child.wait();
        result
    }
}

async fn run_conversation(
    handle: &Handle,
    request: &Request,
    mut reader: BufReader<impl AsyncRead + Unpin>,
    mut writer: impl AsyncWrite + Unpin,
    mut error: Option<String>,
) -> Result<Conversation> {
    let mut info = String::new();
    let mut last_error = None;
    loop {
        let line = read_line(&mut reader, handle).await?;
        let Some(line) = line else {
            return Ok(Conversation::Cancelled);
        };
        match parse_line(&line) {
            HelperLine::Success => return Ok(Conversation::Success),
            HelperLine::Failure => return Ok(Conversation::Failure(last_error)),
            HelperLine::ErrorMsg(message) => {
                last_error = Some(message.clone());
                error = Some(message);
            }
            HelperLine::TextInfo(message) => {
                info = message;
                handle.set_step(Step::Progress {
                    title: String::from("Authentication required"),
                    body: format!("{}\n{info}", request.message),
                });
            }
            HelperLine::PromptEchoOff(label) | HelperLine::PromptEchoOn(label)
                if label.len() > MAX_LINE =>
            {
                bail!("helper prompt too long");
            }
            line @ (HelperLine::PromptEchoOff(_) | HelperLine::PromptEchoOn(_)) => {
                let (label, echo) = match line {
                    HelperLine::PromptEchoOn(label) => (label, true),
                    HelperLine::PromptEchoOff(label) => (label, false),
                    _ => unreachable!("matched above"),
                };
                let body = if info.is_empty() {
                    request.message.clone()
                } else {
                    format!("{}\n{info}", request.message)
                };
                handle.set_step(Step::Secret {
                    title: String::from("Authentication required"),
                    body,
                    label: clean_label(&label),
                    echo,
                    new_with_confirmation: false,
                    error: error.take(),
                    choice: None,
                    submit_label: String::from("Authenticate"),
                });
                match handle.action().await {
                    Action::Submit(mut fields) => {
                        let secret = fields.secret.take().unwrap_or_default();
                        if secret.as_bytes().contains(&b'\n') {
                            bail!("answers cannot contain line breaks");
                        }
                        writer.write_all(secret.as_bytes()).await?;
                        writer.write_all(b"\n").await?;
                        writer.flush().await?;
                        handle.set_step(Step::Progress {
                            title: String::from("Authenticating"),
                            body: request.message.clone(),
                        });
                    }
                    Action::Pick(_) | Action::Cancel => return Ok(Conversation::Cancelled),
                }
            }
            HelperLine::Other(other) => tracing::debug!(line = %other, "unknown helper line"),
        }
    }
}

/// Reads one helper line. While the dialog shows progress, the user may cancel meanwhile, which
/// returns `None`.
async fn read_line(
    reader: &mut BufReader<impl AsyncRead + Unpin>,
    handle: &Handle,
) -> Result<Option<String>> {
    let mut line = String::new();
    let read = async {
        let mut limited = (&mut *reader).take(MAX_LINE as u64);
        let count = limited.read_line(&mut line).await?;
        if count == 0 {
            bail!("the helper closed the connection");
        }
        Ok(true)
    };
    let cancelled = async {
        loop {
            if let Action::Cancel = handle.action().await {
                return Ok(false);
            }
        }
    };
    let got_line = read.or(cancelled).await?;
    Ok(got_line.then_some(line))
}

/// PAM labels such as `Password: ` lose their trailing colon and space.
fn clean_label(label: &str) -> String {
    let label = label.trim().trim_end_matches(':').trim();
    if label.is_empty() {
        String::from("Password")
    } else {
        label.to_owned()
    }
}

/// Registers the agent for the warden's logind session and serves it until the connection drops.
///
/// # Errors
/// Returns an error when the system bus, logind or polkitd can't be reached, or polkitd refuses
/// the registration, for example because another agent holds the session.
pub async fn run(hub: Hub) -> Result<zbus::Connection> {
    let connection = zbus::Connection::system()
        .await
        .context("connect to the system bus")?;
    let session = session_id(&connection).await?;
    let user = std::env::var("USER").ok();
    let agent = Agent {
        hub,
        user,
        cancels: Arc::default(),
    };
    connection
        .object_server()
        .at(AGENT_PATH, agent)
        .await
        .context("export the authentication agent")?;
    let subject: (&str, HashMap<&str, Value<'_>>) = (
        "unix-session",
        HashMap::from([("session-id", Value::from(session.as_str()))]),
    );
    let locale = std::env::var("LANG").unwrap_or_else(|_| String::from("C"));
    connection
        .call_method(
            Some("org.freedesktop.PolicyKit1"),
            "/org/freedesktop/PolicyKit1/Authority",
            Some("org.freedesktop.PolicyKit1.Authority"),
            "RegisterAuthenticationAgent",
            &(subject, locale.as_str(), AGENT_PATH),
        )
        .await
        .context("register the polkit authentication agent")?;
    tracing::info!(%session, "polkit authentication agent registered");
    match display_session(&connection).await {
        Ok(Some(display_id)) if display_id != session => tracing::warn!(
            "polkit sends requests from processes outside session {session}, such as apps started \
             from another session or as systemd user services, to the agent of session \
             {display_id}, the user's display session"
        ),
        Ok(_) => {}
        Err(error) => tracing::debug!("read the logind display session: {error:#}"),
    }
    Ok(connection)
}

/// The ID of the user's display session, which polkit uses for processes in no session.
async fn display_session(connection: &zbus::Connection) -> Result<Option<String>> {
    let reply = connection
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "GetUser",
            &(rustix::process::getuid().as_raw(),),
        )
        .await?;
    let path: zbus::zvariant::OwnedObjectPath = reply.body().deserialize()?;
    let reply = connection
        .call_method(
            Some("org.freedesktop.login1"),
            path.as_str(),
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.login1.User", "Display"),
        )
        .await?;
    let display: OwnedValue = reply.body().deserialize()?;
    let (id, _path): (String, zbus::zvariant::OwnedObjectPath) = display.try_into()?;
    Ok(Some(id).filter(|id| !id.is_empty()))
}

/// The ID of the logind session the warden runs in.
async fn session_id(connection: &zbus::Connection) -> Result<String> {
    let reply = connection
        .call_method(
            Some("org.freedesktop.login1"),
            "/org/freedesktop/login1",
            Some("org.freedesktop.login1.Manager"),
            "GetSessionByPID",
            &(std::process::id(),),
        )
        .await
        .context("find the logind session")?;
    let path: zbus::zvariant::OwnedObjectPath = reply.body().deserialize()?;
    let reply = connection
        .call_method(
            Some("org.freedesktop.login1"),
            path.as_str(),
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.freedesktop.login1.Session", "Id"),
        )
        .await
        .context("read the logind session ID")?;
    let id: OwnedValue = reply.body().deserialize()?;
    Ok(String::try_from(id)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_lines_parse_and_unescape() {
        assert_eq!(
            parse_line("PAM_PROMPT_ECHO_OFF Password: \n"),
            HelperLine::PromptEchoOff(String::from("Password: "))
        );
        assert_eq!(
            parse_line("PAM_TEXT_INFO Place your finger\\non the reader"),
            HelperLine::TextInfo(String::from("Place your finger\non the reader"))
        );
        assert_eq!(
            parse_line("PAM_ERROR_MSG Wrong \\\"pass\\\" \\303\\251"),
            HelperLine::ErrorMsg(String::from("Wrong \"pass\" é"))
        );
        assert_eq!(parse_line("SUCCESS"), HelperLine::Success);
        assert_eq!(parse_line("FAILURE\n"), HelperLine::Failure);
        assert_eq!(
            parse_line("PAM_PROMPT_ECHO_ON Login:"),
            HelperLine::PromptEchoOn(String::from("Login:"))
        );
    }

    #[test]
    fn unescape_matches_g_strcompress() {
        assert_eq!(unescape("a\\tb\\\\c"), "a\tb\\c");
        assert_eq!(unescape("\\101\\102"), "AB");
        assert_eq!(unescape("\\0102"), "\u{8}2");
        assert_eq!(unescape("\\q"), "q");
        assert_eq!(unescape("trailing\\"), "trailing");
    }

    #[test]
    fn identities_resolve_users_and_group_members() {
        let passwd = "root:x:0:0::/root:/bin/bash\nalice:x:1000:1000::/home/alice:/bin/bash\n\
                      bob:x:1001:10::/home/bob:/bin/bash\n";
        let group = "root:x:0:\nwheel:x:10:alice,carol\n";
        let user = |uid: u32| {
            (
                String::from("unix-user"),
                HashMap::from([(String::from("uid"), OwnedValue::from(uid))]),
            )
        };
        let wheel = (
            String::from("unix-group"),
            HashMap::from([(String::from("gid"), OwnedValue::from(10_u32))]),
        );
        assert_eq!(identity_users(&[user(0)], passwd, group), ["root"]);
        assert_eq!(
            identity_users(&[wheel, user(1000)], passwd, group),
            ["bob", "alice", "carol"]
        );
        assert_eq!(
            identity_users(&[user(4242)], passwd, group),
            Vec::<String>::new()
        );
    }

    #[test]
    fn pam_labels_lose_their_colon() {
        assert_eq!(clean_label("Password: "), "Password");
        assert_eq!(clean_label("  "), "Password");
        assert_eq!(clean_label("PIN:"), "PIN");
    }
}
