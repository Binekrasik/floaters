//! Steps for the experimental Credentials portal backend, behind the `passkeys` feature.
//!
//! credentialsd drives passkey ceremonies and leaves the dialog to the desktop through
//! `org.freedesktop.impl.portal.experimental.Credential`. Nothing registers this backend until a
//! released browser calls the portal; this module maps the handler's calls to dialog steps so the
//! mapping can be built and tested ahead of that.
use crate::{
    prompt::{PickOption, Step},
    secret::SecretBytes,
};

/// A transport credentialsd can reach an authenticator through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    /// A phone or tablet over caBLE, started by scanning a QR code.
    HybridQr,
    /// A USB security key.
    Usb,
    /// An NFC security key.
    Nfc,
}

/// Whether the ceremony signs in or registers a new passkey.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ceremony {
    /// `navigator.credentials.get`.
    Get,
    /// `navigator.credentials.create`.
    Create,
}

/// A call from the Credential handler.
#[derive(Clone, Debug, PartialEq)]
pub enum HandlerCall {
    /// `CreateSession`: a ceremony starts.
    CreateSession {
        /// Sign in or register.
        ceremony: Ceremony,
        /// The relying party's origin.
        origin: String,
        /// The top-level origin, when the request comes from a frame.
        top_origin: Option<String>,
        /// The transports discovery runs on.
        sources: Vec<Transport>,
    },
    /// `NotifyHybridStarted`: the `FIDO:/` URI to show as a QR code.
    HybridStarted(SecretBytes),
    /// `NotifyHybridConnecting`.
    HybridConnecting,
    /// `NotifyHybridConnected`.
    HybridConnected,
    /// `NotifyHybridRestarting`, which credentialsd 0.4.0 calls although the upstream XML lacks
    /// it.
    HybridRestarting,
    /// `NotifyNeedsUserPresence` or a USB or NFC key connecting.
    NeedsPresence,
    /// `NotifyNeedsUserVerification`.
    NeedsVerification,
    /// `NotifyNeedsPin` with the attempts the key has left.
    NeedsPin(u32),
    /// `NotifySelectingCredential` with `(id, account)` rows.
    SelectingCredential(Vec<(String, String)>),
}

/// The header line, such as "Sign in to github.com".
pub fn heading(ceremony: Ceremony, origin: &str) -> String {
    match ceremony {
        Ceremony::Get => format!("Sign in to {origin}"),
        Ceremony::Create => format!("Create a passkey for {origin}"),
    }
}

/// The step `call` shows, in the ceremony that started with `heading` and `frame`, the line that
/// names the embedding site when there is one.
pub fn step_for(call: &HandlerCall, heading: &str, frame: Option<&str>) -> Step {
    let body = |text: &str| match frame {
        Some(frame) => format!("{text}\n{frame}"),
        None => text.to_owned(),
    };
    let progress = |text: &str| Step::Progress {
        title: heading.to_owned(),
        body: body(text),
    };
    match call {
        HandlerCall::CreateSession { sources, .. } => {
            let mut options = Vec::new();
            if sources.contains(&Transport::HybridQr) {
                options.push(PickOption {
                    id: String::from("hybrid"),
                    label: String::from("Phone or tablet"),
                    detail: None,
                });
            }
            if sources
                .iter()
                .any(|source| matches!(source, Transport::Usb | Transport::Nfc))
            {
                options.push(PickOption {
                    id: String::from("key"),
                    label: String::from("Security key"),
                    detail: Some(String::from("Insert or touch your key")),
                });
            }
            Step::Pick {
                title: heading.to_owned(),
                body: body("Choose where your passkey is."),
                selected: options.first().map(|option| option.id.clone()),
                options,
            }
        }
        HandlerCall::HybridStarted(data) => Step::QrCode {
            title: heading.to_owned(),
            body: body("Scan this code with your phone or tablet."),
            data: data.clone(),
        },
        HandlerCall::HybridConnecting => progress("Keep your phone near this computer."),
        HandlerCall::HybridConnected => progress("Continue on your phone."),
        HandlerCall::HybridRestarting => progress("The connection dropped. Trying again."),
        HandlerCall::NeedsPresence => progress("Touch your security key."),
        HandlerCall::NeedsVerification => progress("Verify on your security key."),
        HandlerCall::NeedsPin(attempts) => Step::Secret {
            title: heading.to_owned(),
            body: body("Enter your security key's PIN."),
            label: String::from("PIN"),
            echo: false,
            new_with_confirmation: false,
            error: (*attempts < 3).then(|| {
                format!("{attempts} attempts left. The key erases itself after the last one.")
            }),
            choice: None,
            identity: None,
            submit_label: String::from("Continue"),
        },
        HandlerCall::SelectingCredential(accounts) => Step::Pick {
            title: heading.to_owned(),
            body: body("Choose an account."),
            options: accounts
                .iter()
                .map(|(id, account)| PickOption {
                    id: id.clone(),
                    label: account.clone(),
                    detail: None,
                })
                .collect(),
            selected: None,
        },
    }
}

/// The line under the heading for a request from inside another site.
pub fn frame_line(origin: &str, top_origin: Option<&str>) -> Option<String> {
    top_origin
        .filter(|top| *top != origin)
        .map(|top| format!("Requested from inside {top}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sessions_offer_the_transports_discovery_runs_on() {
        let call = HandlerCall::CreateSession {
            ceremony: Ceremony::Get,
            origin: String::from("github.com"),
            top_origin: None,
            sources: vec![Transport::Usb, Transport::HybridQr, Transport::Nfc],
        };
        let Step::Pick { title, options, .. } =
            step_for(&call, &heading(Ceremony::Get, "github.com"), None)
        else {
            panic!("a session starts with a pick");
        };
        assert_eq!(title, "Sign in to github.com");
        let ids: Vec<_> = options.iter().map(|option| option.id.as_str()).collect();
        assert_eq!(ids, ["hybrid", "key"]);
    }

    #[test]
    fn low_pin_attempts_warn_about_erasure() {
        let heading = heading(Ceremony::Create, "example.org");
        let Step::Secret { error, .. } = step_for(&HandlerCall::NeedsPin(2), &heading, None) else {
            panic!("a PIN is a secret");
        };
        assert!(error.is_some_and(|error| error.contains("erases")));
        let Step::Secret { error, .. } = step_for(&HandlerCall::NeedsPin(8), &heading, None) else {
            panic!("a PIN is a secret");
        };
        assert!(error.is_none());
    }

    #[test]
    fn frames_name_the_embedding_site() {
        assert_eq!(
            frame_line("auth.example", Some("gitlab.com")).as_deref(),
            Some("Requested from inside gitlab.com")
        );
        assert_eq!(frame_line("gitlab.com", Some("gitlab.com")), None);
    }
}
