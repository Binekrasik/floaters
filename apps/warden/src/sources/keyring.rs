//! The keyring prompter that oo7-daemon calls.
//!
//! oo7-daemon prompts through `org.gnome.keyring.internal.Prompter`, an interface it inherited
//! from GNOME. It is only a bus name and a protocol, and implementing it needs no GNOME library.
//! The exchange for one prompt runs:
//!
//! 1. oo7 calls `BeginPrompting`; the prompter answers with `PromptReady("", {}, "")`.
//! 2. oo7 calls `PerformPrompt` with type `password` or `confirm`, the properties and its half of
//!    the secret exchange.
//! 3. The prompter shows the step and answers `PromptReady("yes", ..)` with the encrypted
//!    password, or `PromptReady("no", {}, "")`.
//! 4. oo7 calls `PerformPrompt` again, for example with `warning` set after a wrong password, or
//!    `StopPrompting`, which the prompter answers with `PromptDone()`.
//!
//! Every callback goes out from a task of its own after the method call returns, as oo7's
//! `mock_prompter.rs` does, because oo7 handles the callback while it waits for that reply.
use crate::{
    hub::{Handle, Hub, Source},
    prompt::{Action, Choice, Kind, Outcome, Prompt, Requester, Step},
};
use anyhow::{Context as _, Result};
use async_executor::Executor;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
};
use zbus::{
    fdo::RequestNameFlags,
    message::Header,
    names::{OwnedUniqueName, UniqueName},
    zvariant::{ObjectPath, OwnedObjectPath, OwnedValue, Value},
};

const BUS_NAME: &str = "org.gnome.keyring.SystemPrompter";
const OBJECT_PATH: &str = "/org/gnome/keyring/Prompter";
const CALLBACK_INTERFACE: &str = "org.gnome.keyring.internal.Prompter.Callback";

/// The step a `PerformPrompt` call asks for.
struct Perform {
    kind: String,
    properties: HashMap<String, OwnedValue>,
    exchange: String,
}

enum Event {
    Perform(Perform),
    Stop,
}

/// One `BeginPrompting` session: where its callback lives and how to reach its task.
struct Session {
    events: async_channel::Sender<Event>,
}

/// The object oo7-daemon calls.
pub struct Prompter {
    hub: Hub,
    executor: Arc<Executor<'static>>,
    sessions: Arc<Mutex<HashMap<OwnedObjectPath, Session>>>,
}

#[zbus::interface(name = "org.gnome.keyring.internal.Prompter")]
impl Prompter {
    #[expect(
        clippy::needless_pass_by_value,
        reason = "zbus hands the message header over by value"
    )]
    fn begin_prompting(
        &self,
        callback: ObjectPath<'_>,
        #[zbus(header)] header: Header<'_>,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> zbus::fdo::Result<()> {
        let Some(caller) = header
            .sender()
            .map(|sender| OwnedUniqueName::from(sender.to_owned()))
        else {
            return Err(zbus::fdo::Error::Failed(String::from("no sender")));
        };
        let callback = OwnedObjectPath::from(callback);
        let (events, receiver) = async_channel::unbounded();
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(callback.clone(), Session { events });
        let task = SessionTask {
            hub: self.hub.clone(),
            connection: connection.clone(),
            caller,
            callback: callback.clone(),
            events: receiver,
            sessions: Arc::clone(&self.sessions),
        };
        self.executor.spawn(task.run()).detach();
        Ok(())
    }

    fn perform_prompt(
        &self,
        callback: ObjectPath<'_>,
        kind: String,
        properties: HashMap<String, OwnedValue>,
        exchange: String,
    ) -> zbus::fdo::Result<()> {
        self.send(
            callback,
            Event::Perform(Perform {
                kind,
                properties,
                exchange,
            }),
        )
    }

    fn stop_prompting(&self, callback: ObjectPath<'_>) -> zbus::fdo::Result<()> {
        self.send(callback, Event::Stop)
    }
}

impl Prompter {
    fn send(&self, callback: ObjectPath<'_>, event: Event) -> zbus::fdo::Result<()> {
        let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let session = sessions
            .get(&OwnedObjectPath::from(callback))
            .ok_or_else(|| zbus::fdo::Error::Failed(String::from("unknown prompt")))?;
        session
            .events
            .try_send(event)
            .map_err(|_| zbus::fdo::Error::Failed(String::from("prompt ended")))
    }
}

struct SessionTask {
    hub: Hub,
    connection: zbus::Connection,
    caller: OwnedUniqueName,
    callback: OwnedObjectPath,
    events: async_channel::Receiver<Event>,
    sessions: Arc<Mutex<HashMap<OwnedObjectPath, Session>>>,
}

impl SessionTask {
    async fn run(self) {
        if let Err(error) = self.serve().await {
            tracing::warn!(%error, "keyring prompt");
        }
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.callback);
    }

    async fn serve(&self) -> Result<()> {
        self.ready("", HashMap::new(), "").await?;
        let mut handle: Option<Handle> = None;
        while let Ok(event) = self.events.recv().await {
            match event {
                Event::Perform(perform) => {
                    if handle.is_none() {
                        let prompt = prompt_for(&perform.properties);
                        handle = self.hub.open(Source::Keyring, prompt).ok();
                    }
                    let Some(handle) = &handle else {
                        self.ready("no", HashMap::new(), "").await?;
                        continue;
                    };
                    self.perform(handle, &perform).await?;
                }
                Event::Stop => {
                    if let Some(handle) = handle.take() {
                        handle.close(Outcome::Completed);
                    }
                    self.call("PromptDone", &()).await?;
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    async fn perform(&self, handle: &Handle, perform: &Perform) -> Result<()> {
        let properties = Properties(&perform.properties);
        let password = perform.kind == "password";
        handle.set_step(step_for(&properties, password));
        match handle.action().await {
            Action::Submit(fields) => {
                let mut reply = HashMap::new();
                if properties.string("choice-label").is_some() {
                    let chosen = fields.choice("choice") == Some("true");
                    reply.insert("choice-chosen", Value::from(chosen));
                }
                let exchange = match (password, fields.secret) {
                    (true, Some(secret)) => exchange::respond(&perform.exchange, secret.as_bytes())
                        .context("secret exchange")?,
                    _ => String::new(),
                };
                self.ready("yes", reply, &exchange).await
            }
            Action::Pick(_) | Action::Cancel => self.ready("no", HashMap::new(), "").await,
        }
    }

    async fn ready(
        &self,
        reply: &str,
        properties: HashMap<&str, Value<'_>>,
        exchange: &str,
    ) -> Result<()> {
        self.call("PromptReady", &(reply, properties, exchange))
            .await
    }

    async fn call<B>(&self, method: &str, body: &B) -> Result<()>
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let destination: UniqueName<'_> = self.caller.as_ref();
        self.connection
            .call_method(
                Some(destination),
                self.callback.as_str(),
                Some(CALLBACK_INTERFACE),
                method,
                body,
            )
            .await
            .with_context(|| format!("call {method}"))?;
        Ok(())
    }
}

/// Prompt properties: kebab-case keys whose values may arrive wrapped in an extra variant.
struct Properties<'a>(&'a HashMap<String, OwnedValue>);

impl Properties<'_> {
    fn value(&self, key: &str) -> Option<Value<'_>> {
        let mut value: &Value<'_> = self.0.get(key)?;
        while let Value::Value(inner) = value {
            value = inner;
        }
        Some(value.clone())
    }

    fn string(&self, key: &str) -> Option<String> {
        match self.value(key)? {
            Value::Str(text) if !text.is_empty() => Some(text.to_string()),
            _ => None,
        }
    }

    fn flag(&self, key: &str) -> bool {
        matches!(self.value(key), Some(Value::Bool(true)))
    }
}

fn prompt_for(properties: &HashMap<String, OwnedValue>) -> Prompt {
    let properties = Properties(properties);
    // Only the window the application named says anything about who asked, and resolving
    // xdg-foreign handles to applications is the compositor's job, so the requester stays
    // unknown and the handle goes to the compositor as the parent.
    let mut prompt = Prompt::new(Kind::Keyring, Requester::unknown());
    prompt.parent = properties.string("caller-window");
    if let Some(title) = properties.string("title") {
        prompt.details.push((String::from("Keyring prompt"), title));
    }
    prompt
}

fn step_for(properties: &Properties<'_>, password: bool) -> Step {
    let title = properties
        .string("message")
        .or_else(|| properties.string("title"))
        .unwrap_or_else(|| String::from("Unlock keyring"));
    let body = properties.string("description").unwrap_or_default();
    let choice = properties.string("choice-label").map(|label| Choice {
        id: String::from("choice"),
        label,
        options: Vec::new(),
        initial: String::from(if properties.flag("choice-chosen") {
            "true"
        } else {
            "false"
        }),
    });
    if password {
        let new = properties.flag("password-new");
        Step::Secret {
            title,
            body,
            label: String::from(if new { "New password" } else { "Password" }),
            echo: false,
            new_with_confirmation: new,
            error: properties.string("warning"),
            choice,
            identity: None,
            submit_label: properties
                .string("continue-label")
                .unwrap_or_else(|| String::from(if new { "Continue" } else { "Unlock" })),
        }
    } else {
        Step::Confirm {
            title,
            body,
            choices: choice.into_iter().collect(),
            grant_label: properties
                .string("continue-label")
                .unwrap_or_else(|| String::from("Continue")),
            deny_label: properties
                .string("cancel-label")
                .unwrap_or_else(|| String::from("Cancel")),
        }
    }
}

/// gcr's `[sx-aes-1]` secret exchange: Diffie-Hellman over the 1536-bit MODP group, HKDF-SHA256
/// to an AES-128 key, and AES-128-CBC with PKCS#7 padding, all encoded as text.
///
/// Adapted from oo7's `server/src/gnome/secret_exchange.rs` and `crypto/native.rs` (MIT,
/// <https://github.com/linux-credentials/oo7>), which the oo7 server crate doesn't export.
pub mod exchange {
    use aes::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
    use base64::prelude::{BASE64_STANDARD, Engine as _};
    use num_bigint::BigUint;
    use zeroize::Zeroizing;

    const PROTOCOL: &str = "[sx-aes-1]\n";

    /// RFC 3526 group 5, the prime gcr's secret exchange uses.
    const PRIME: [u8; 192] = [
        0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xC9, 0x0F, 0xDA, 0xA2, 0x21, 0x68, 0xC2,
        0x34, 0xC4, 0xC6, 0x62, 0x8B, 0x80, 0xDC, 0x1C, 0xD1, 0x29, 0x02, 0x4E, 0x08, 0x8A, 0x67,
        0xCC, 0x74, 0x02, 0x0B, 0xBE, 0xA6, 0x3B, 0x13, 0x9B, 0x22, 0x51, 0x4A, 0x08, 0x79, 0x8E,
        0x34, 0x04, 0xDD, 0xEF, 0x95, 0x19, 0xB3, 0xCD, 0x3A, 0x43, 0x1B, 0x30, 0x2B, 0x0A, 0x6D,
        0xF2, 0x5F, 0x14, 0x37, 0x4F, 0xE1, 0x35, 0x6D, 0x6D, 0x51, 0xC2, 0x45, 0xE4, 0x85, 0xB5,
        0x76, 0x62, 0x5E, 0x7E, 0xC6, 0xF4, 0x4C, 0x42, 0xE9, 0xA6, 0x37, 0xED, 0x6B, 0x0B, 0xFF,
        0x5C, 0xB6, 0xF4, 0x06, 0xB7, 0xED, 0xEE, 0x38, 0x6B, 0xFB, 0x5A, 0x89, 0x9F, 0xA5, 0xAE,
        0x9F, 0x24, 0x11, 0x7C, 0x4B, 0x1F, 0xE6, 0x49, 0x28, 0x66, 0x51, 0xEC, 0xE4, 0x5B, 0x3D,
        0xC2, 0x00, 0x7C, 0xB8, 0xA1, 0x63, 0xBF, 0x05, 0x98, 0xDA, 0x48, 0x36, 0x1C, 0x55, 0xD3,
        0x9A, 0x69, 0x16, 0x3F, 0xA8, 0xFD, 0x24, 0xCF, 0x5F, 0x83, 0x65, 0x5D, 0x23, 0xDC, 0xA3,
        0xAD, 0x96, 0x1C, 0x62, 0xF3, 0x56, 0x20, 0x85, 0x52, 0xBB, 0x9E, 0xD5, 0x29, 0x07, 0x70,
        0x96, 0x96, 0x6D, 0x67, 0x0C, 0x35, 0x4E, 0x4A, 0xBC, 0x98, 0x04, 0xF1, 0x74, 0x6C, 0x08,
        0xCA, 0x23, 0x73, 0x27, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
    ];

    /// Why an exchange failed.
    #[derive(Debug)]
    pub struct Error(&'static str);

    impl std::fmt::Display for Error {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(self.0)
        }
    }

    impl std::error::Error for Error {}

    /// A fresh key pair: the private exponent and the public value `2^private mod p`.
    ///
    /// # Errors
    /// Fails when the system has no randomness to give.
    pub fn key_pair() -> Result<(Zeroizing<Vec<u8>>, Vec<u8>), Error> {
        let mut private = Zeroizing::new(vec![0_u8; 32]);
        getrandom::fill(&mut private).map_err(|_| Error("no randomness"))?;
        let public = BigUint::from(2_u32)
            .modpow(&BigUint::from_bytes_be(&private), &prime())
            .to_bytes_be();
        Ok((private, public))
    }

    /// The AES key shared with the peer whose public value is `peer`.
    ///
    /// # Errors
    /// Fails for public values outside `2..p-1`, which would make the key predictable.
    pub fn shared_key(private: &[u8], peer: &[u8]) -> Result<Zeroizing<[u8; 16]>, Error> {
        let prime = prime();
        let peer = BigUint::from_bytes_be(peer);
        if peer <= BigUint::from(1_u32) || peer >= &prime - 1_u32 {
            return Err(Error("invalid peer public key"));
        }
        let secret = Zeroizing::new(
            peer.modpow(&BigUint::from_bytes_be(private), &prime)
                .to_bytes_be(),
        );
        // HKDF needs the shared secret at the prime's full width, leading zeros included.
        let mut padded = Zeroizing::new(vec![0_u8; PRIME.len()]);
        padded[PRIME.len() - secret.len()..].copy_from_slice(&secret);
        let mut key = Zeroizing::new([0_u8; 16]);
        hkdf::Hkdf::<sha2::Sha256>::new(None, &padded)
            .expand(&[], key.as_mut_slice())
            .map_err(|_| Error("hkdf"))?;
        Ok(key)
    }

    /// Answers the peer's `exchange` with `secret`, encrypted under a key agreed with a fresh
    /// key pair.
    ///
    /// # Errors
    /// Fails for a malformed exchange or an invalid peer key.
    pub fn respond(exchange: &str, secret: &[u8]) -> Result<String, Error> {
        let fields = decode(exchange).ok_or(Error("malformed exchange"))?;
        let peer = field(&fields, "public").ok_or(Error("exchange without public key"))?;
        let (private, public) = key_pair()?;
        let key = shared_key(&private, peer)?;
        let mut iv = [0_u8; 16];
        getrandom::fill(&mut iv).map_err(|_| Error("no randomness"))?;
        let encrypted = cbc::Encryptor::<aes::Aes128>::new(key.as_ref().into(), &iv.into())
            .encrypt_padded_vec_mut::<Pkcs7>(secret);
        Ok(format!(
            "{PROTOCOL}public={}\nsecret={}\niv={}",
            BASE64_STANDARD.encode(public),
            BASE64_STANDARD.encode(encrypted),
            BASE64_STANDARD.encode(iv),
        ))
    }

    /// The `key=base64` fields after the protocol line.
    pub fn decode(exchange: &str) -> Option<Vec<(String, Vec<u8>)>> {
        let (_, body) = exchange.split_once(PROTOCOL)?;
        body.lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                let (key, value) = line.split_once('=')?;
                Some((key.to_owned(), BASE64_STANDARD.decode(value).ok()?))
            })
            .collect()
    }

    fn field<'a>(fields: &'a [(String, Vec<u8>)], name: &str) -> Option<&'a [u8]> {
        fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_slice())
    }

    fn prime() -> BigUint {
        BigUint::from_bytes_be(&PRIME)
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use aes::cipher::{BlockDecryptMut, KeyIvInit};

        /// What oo7-daemon does with our answer: agree on the key from its private exponent
        /// and our public value, then decrypt.
        fn daemon_decrypts(daemon_private: &[u8], answer: &str) -> Vec<u8> {
            let fields = decode(answer).expect("answer decodes");
            let key = shared_key(daemon_private, field(&fields, "public").expect("public"))
                .expect("shared key");
            let iv: [u8; 16] = field(&fields, "iv")
                .expect("iv")
                .try_into()
                .expect("iv len");
            cbc::Decryptor::<aes::Aes128>::new(key.as_ref().into(), &iv.into())
                .decrypt_padded_vec_mut::<Pkcs7>(field(&fields, "secret").expect("secret"))
                .expect("decrypts")
        }

        #[test]
        fn the_daemon_recovers_the_secret() {
            let (daemon_private, daemon_public) = key_pair().expect("daemon keys");
            let offer = format!(
                "{PROTOCOL}public={}\n",
                BASE64_STANDARD.encode(daemon_public)
            );
            for secret in [&b"a"[..], b"password", b"exactly-16-bytes", &[0xff; 100]] {
                let answer = respond(&offer, secret).expect("respond");
                assert_eq!(daemon_decrypts(&daemon_private, &answer), secret);
            }
        }

        /// oo7's `aes_key_with_leading_zero_in_shared_secret` vector: a shared secret starting
        /// with a zero byte must keep it for HKDF.
        #[test]
        fn leading_zeros_of_the_shared_secret_are_kept() {
            let private: [u8; 128] = [
                191, 143, 254, 234, 148, 241, 169, 47, 207, 248, 155, 147, 31, 135, 9, 252, 203,
                38, 111, 153, 120, 220, 173, 131, 233, 139, 1, 243, 247, 232, 70, 77, 196, 244,
                247, 67, 232, 254, 100, 194, 155, 37, 248, 243, 70, 206, 170, 133, 192, 248, 253,
                74, 74, 194, 238, 165, 102, 235, 143, 235, 218, 48, 229, 250, 61, 149, 201, 144,
                222, 3, 137, 67, 253, 250, 90, 228, 209, 56, 237, 242, 250, 100, 156, 123, 104, 67,
                175, 211, 113, 52, 152, 107, 69, 13, 70, 30, 89, 146, 193, 149, 62, 100, 247, 37,
                57, 44, 71, 49, 101, 29, 80, 151, 240, 155, 160, 221, 64, 62, 189, 137, 218, 236,
                24, 104, 230, 80, 245, 162,
            ];
            let key = shared_key(&private, &[1, 35, 33]).expect("key");
            assert_eq!(
                key.as_slice(),
                [
                    50, 213, 186, 140, 94, 189, 52, 75, 137, 14, 75, 68, 123, 187, 127, 87
                ]
            );
        }

        #[test]
        fn malformed_exchanges_are_refused() {
            assert!(respond("public=AAAA", b"x").is_err());
            assert!(respond("[sx-aes-1]\niv=AAAA\n", b"x").is_err());
            assert!(respond("[sx-aes-1]\npublic=AQ==\n", b"x").is_err());
        }
    }
}

/// Claims the prompter's bus name on the session bus and serves it.
///
/// # Errors
/// Returns an error when the session bus can't be reached or the name is held by another
/// prompter that doesn't let go.
pub async fn run(hub: Hub, executor: Arc<Executor<'static>>) -> Result<zbus::Connection> {
    let connection = zbus::Connection::session()
        .await
        .context("connect to the session bus")?;
    connection
        .object_server()
        .at(
            OBJECT_PATH,
            Prompter {
                hub,
                executor,
                sessions: Arc::default(),
            },
        )
        .await?;
    let flags = RequestNameFlags::ReplaceExisting | RequestNameFlags::DoNotQueue;
    if let Err(error) = connection.request_name_with_flags(BUS_NAME, flags).await {
        let owner = zbus::fdo::DBusProxy::new(&connection)
            .await?
            .get_name_owner(BUS_NAME.try_into()?)
            .await
            .map(|owner| owner.to_string())
            .unwrap_or_default();
        anyhow::bail!("{BUS_NAME} is held by {owner}: {error}");
    }
    tracing::info!("keyring prompter registered");
    Ok(connection)
}
