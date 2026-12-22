//! `pinentry-floaters`: a pinentry for gpg-agent that asks through floaters-warden.
//!
//! It speaks the Assuan pinentry commands on stdin and stdout. Point `pinentry-program` in
//! `~/.gnupg/gpg-agent.conf` at it; Floaters does not edit that file.
use floaters_warden::askpass::{Client, Request, RequestKind, VERSION, ask};
use std::io::{BufRead, Write};
use zeroize::Zeroize;

/// `GPG_ERR_CANCELED` from the pinentry source.
const CANCELLED: &str = "ERR 83886179 Operation cancelled <Pinentry>";
/// `GPG_ERR_NOT_CONFIRMED`.
const NOT_CONFIRMED: &str = "ERR 83886194 Not confirmed <Pinentry>";
/// `GPG_ERR_ASS_UNKNOWN_CMD`.
const UNKNOWN: &str = "ERR 536871187 Unknown IPC command <User defined source 1>";

#[derive(Default)]
struct Settings {
    description: String,
    prompt: Option<String>,
    error: Option<String>,
    ok: Option<String>,
    cancel: Option<String>,
    repeat: bool,
}

/// Undoes Assuan's `%XX` escaping.
fn unescape(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && let Some(hex) = text.get(index + 1..index + 3)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Escapes a data line: `%`, CR and LF.
fn escape(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '%' => out.push_str("%25"),
            '\r' => out.push_str("%0D"),
            '\n' => out.push_str("%0A"),
            c => out.push(c),
        }
    }
}

/// Drops the `_` accelerator markers pinentry labels carry.
fn label(text: &str) -> String {
    unescape(text)
        .replace("__", "\u{0}")
        .replace('_', "")
        .replace('\u{0}', "_")
}

fn request(settings: &Settings, kind: RequestKind) -> Request {
    Request {
        version: VERSION,
        client: Client::Gpg,
        kind,
        description: settings.description.clone(),
        prompt: settings.prompt.clone(),
        error: settings.error.clone(),
        repeat: settings.repeat,
        ok_label: settings.ok.clone(),
        cancel_label: settings.cancel.clone(),
        requester_pid: rustix::process::getppid()
            .map_or(0, |pid| pid.as_raw_nonzero().get().unsigned_abs()),
    }
}

fn main() -> std::io::Result<()> {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout().lock();
    writeln!(out, "OK Pleased to meet you")?;
    out.flush()?;
    let mut settings = Settings::default();
    for line in stdin.lock().lines() {
        let line = line?;
        let (command, argument) = line.split_once(' ').unwrap_or((line.as_str(), ""));
        match command.to_ascii_uppercase().as_str() {
            "SETDESC" => settings.description = unescape(argument),
            "SETPROMPT" => settings.prompt = Some(unescape(argument)),
            "SETTITLE" | "SETKEYINFO" | "SETQUALITYBAR" | "SETQUALITYBAR_TT" | "SETTIMEOUT"
            | "SETNOTOK" | "SETGENPIN" | "SETGENPIN_TT" | "OPTION" | "RESET" | "NOP" => {}
            "SETERROR" => settings.error = Some(unescape(argument)),
            "SETOK" => settings.ok = Some(label(argument)),
            "SETCANCEL" => settings.cancel = Some(label(argument)),
            "SETREPEAT" => settings.repeat = true,
            "GETPIN" => {
                match ask(&request(&settings, RequestKind::Passphrase)) {
                    Ok(response) if response.granted => {
                        if settings.repeat {
                            writeln!(out, "S PIN_REPEATED")?;
                        }
                        if let Some(secret) = &response.secret {
                            let mut line = String::from("D ");
                            escape(secret, &mut line);
                            writeln!(out, "{line}")?;
                            line.zeroize();
                        }
                    }
                    Ok(_) => {
                        writeln!(out, "{CANCELLED}")?;
                        settings.error = None;
                        out.flush()?;
                        continue;
                    }
                    Err(error) => {
                        eprintln!("pinentry-floaters: {error}");
                        writeln!(out, "{CANCELLED}")?;
                        out.flush()?;
                        continue;
                    }
                }
                settings.error = None;
                settings.repeat = false;
            }
            "CONFIRM" | "MESSAGE" => {
                let kind = if command.eq_ignore_ascii_case("MESSAGE") || argument == "--one-button"
                {
                    RequestKind::Message
                } else {
                    RequestKind::Confirm
                };
                match ask(&request(&settings, kind)) {
                    Ok(response) if response.granted => {}
                    Ok(_) => {
                        writeln!(out, "{NOT_CONFIRMED}")?;
                        out.flush()?;
                        continue;
                    }
                    Err(error) => {
                        eprintln!("pinentry-floaters: {error}");
                        writeln!(out, "{CANCELLED}")?;
                        out.flush()?;
                        continue;
                    }
                }
            }
            "GETINFO" => match argument {
                "pid" => writeln!(out, "D {}", std::process::id())?,
                "version" => writeln!(out, "D {}", env!("CARGO_PKG_VERSION"))?,
                "flavor" => writeln!(out, "D floaters")?,
                _ => {}
            },
            "BYE" => {
                writeln!(out, "OK closing connection")?;
                out.flush()?;
                return Ok(());
            }
            _ => {
                writeln!(out, "{UNKNOWN}")?;
                out.flush()?;
                continue;
            }
        }
        writeln!(out, "OK")?;
        out.flush()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assuan_escapes_round_trip() {
        assert_eq!(
            unescape("Please enter%0Athe passphrase 100%25"),
            "Please enter\nthe passphrase 100%"
        );
        let mut out = String::new();
        escape("a%b\nc", &mut out);
        assert_eq!(out, "a%25b%0Ac");
    }

    #[test]
    fn accelerators_are_dropped() {
        assert_eq!(label("_OK"), "OK");
        assert_eq!(label("Save__as"), "Save_as");
    }
}
