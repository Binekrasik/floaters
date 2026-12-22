//! What a prompt is: who asked, the step the dialog shows, and what the user did.
//!
//! A prompt is a session rather than a single question. A polkit PAM conversation asks several
//! questions and reports failures, and the keyring asks again after a wrong password, so a source
//! replaces the [`Step`] as the conversation moves on and reads one [`Action`] per step.
pub mod hub;
pub mod requester;

use crate::secret::{SecretBytes, SecretString};

/// The kind of request, which picks the dialog's header mark and color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Superuser authentication through polkit.
    Admin,
    /// Unlocking or changing a keyring.
    Keyring,
    /// An application asking for a permission.
    Permission,
    /// An SSH or GPG passphrase.
    Passphrase,
    /// Signing in or registering with a passkey.
    Passkey,
}

impl Kind {
    /// The header's name for the kind.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Admin => "Superuser access",
            Self::Keyring => "Keyring",
            Self::Permission => "Permission request",
            Self::Passphrase => "Key passphrase",
            Self::Passkey => "Passkey",
        }
    }
}

/// How the requester's identity was established, so the dialog claims no more than that.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Basis {
    /// Nothing vouches for it.
    Unknown,
    /// A process ID reported by a trusted service such as polkitd.
    Process,
    /// An app ID verified by xdg-desktop-portal.
    AppId,
    /// A window the requester named.
    Window,
}

/// Who asked.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requester {
    /// The name shown in the dialog.
    pub name: String,
    /// A themed icon name.
    pub icon: Option<String>,
    /// The Flatpak or Snap ID, when the requester is sandboxed.
    pub sandbox_id: Option<String>,
    /// How the identity was established.
    pub basis: Basis,
}

impl Requester {
    /// A requester nothing vouches for.
    pub fn unknown() -> Self {
        Self {
            name: String::from("An application"),
            icon: None,
            sandbox_id: None,
            basis: Basis::Unknown,
        }
    }
}

/// One prompt, as a source opens it with the hub.
#[derive(Clone, Debug)]
pub struct Prompt {
    /// The kind of request.
    pub kind: Kind,
    /// Who asked.
    pub requester: Requester,
    /// The parent window's xdg-foreign handle.
    pub parent: Option<String>,
    /// An xdg-activation token from the requester.
    pub activation_token: Option<String>,
    /// The process that asked.
    pub requester_pid: Option<u32>,
    /// Raw facts for the collapsed details section, such as a polkit action ID.
    pub details: Vec<(String, String)>,
}

impl Prompt {
    /// A prompt of `kind` from `requester` with no context or details.
    pub fn new(kind: Kind, requester: Requester) -> Self {
        Self {
            kind,
            requester,
            parent: None,
            activation_token: None,
            requester_pid: None,
            details: Vec::new(),
        }
    }
}

/// A choice offered next to the question: a checkbox when `options` is empty, otherwise one of
/// several options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    /// Identifies the choice in the answer.
    pub id: String,
    /// Text shown next to it.
    pub label: String,
    /// `(id, label)` of each option. Empty for a checkbox.
    pub options: Vec<(String, String)>,
    /// The option chosen at first, or `"true"` or `"false"` for a checkbox.
    pub initial: String,
}

/// The account a password is for, and the accounts that may answer instead.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    /// The account the password is for.
    pub user: String,
    /// Every account that may answer, in order, `user` among them. The dialog also offers
    /// "Other user", whose name the user types; the source decides whether it qualifies.
    pub users: Vec<String>,
}

/// One row of a [`Step::Pick`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PickOption {
    /// Identifies the option in [`Action::Pick`].
    pub id: String,
    /// The row's text.
    pub label: String,
    /// Smaller text under the label.
    pub detail: Option<String>,
}

/// What the dialog shows now.
#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    /// A question answered by granting or denying.
    Confirm {
        /// Heading.
        title: String,
        /// Explanation under the heading.
        body: String,
        /// Choices offered with the question.
        choices: Vec<Choice>,
        /// Text of the grant button.
        grant_label: String,
        /// Text of the deny button.
        deny_label: String,
    },
    /// A password, passphrase or PIN.
    Secret {
        /// Heading.
        title: String,
        /// Explanation under the heading.
        body: String,
        /// The field's label.
        label: String,
        /// Whether typed characters show. PAM asks for visible input for user names.
        echo: bool,
        /// Whether a new secret is typed twice.
        new_with_confirmation: bool,
        /// What went wrong with the last answer.
        error: Option<String>,
        /// A checkbox offered with the question.
        choice: Option<Choice>,
        /// Whose secret it is, when the user may pick another account.
        identity: Option<Identity>,
        /// Text of the submit button.
        submit_label: String,
    },
    /// One of several options, such as which passkey to sign in with.
    Pick {
        /// Heading.
        title: String,
        /// Explanation under the heading.
        body: String,
        /// The rows.
        options: Vec<PickOption>,
        /// The row selected at first.
        selected: Option<String>,
    },
    /// Something the user waits for or does elsewhere, such as touching a security key.
    Progress {
        /// Heading.
        title: String,
        /// Explanation under the heading.
        body: String,
    },
    /// A QR code to scan with a phone.
    QrCode {
        /// Heading.
        title: String,
        /// Explanation under the heading.
        body: String,
        /// The encoded payload.
        data: SecretBytes,
    },
}

impl Step {
    /// The step's heading.
    pub fn title(&self) -> &str {
        match self {
            Self::Confirm { title, .. }
            | Self::Secret { title, .. }
            | Self::Pick { title, .. }
            | Self::Progress { title, .. }
            | Self::QrCode { title, .. } => title,
        }
    }
}

/// What the user entered with [`Action::Submit`].
#[derive(Debug, Default)]
pub struct Fields {
    /// The secret typed into a [`Step::Secret`]. A new secret typed twice arrives once, after
    /// the dialog checked that both copies match.
    pub secret: Option<SecretString>,
    /// `(choice id, option id)` for every choice, `"true"` or `"false"` for checkboxes.
    pub choices: Vec<(String, String)>,
    /// The account picked for a [`Step::Secret`] with an [`Identity`]: a listed one or a typed
    /// name. `None` without an identity.
    pub user: Option<String>,
}

impl Fields {
    /// The option chosen for `id`.
    pub fn choice(&self, id: &str) -> Option<&str> {
        self.choices
            .iter()
            .find(|(choice, _)| choice == id)
            .map(|(_, option)| option.as_str())
    }
}

/// What the user did.
#[derive(Debug)]
pub enum Action {
    /// Granted a [`Step::Confirm`] or submitted a [`Step::Secret`].
    Submit(Fields),
    /// Picked a row of a [`Step::Pick`].
    Pick(String),
    /// Denied, cancelled or closed the dialog. The compositor ending the prompt counts too.
    Cancel,
}

/// How a prompt ended, for the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The user granted or authenticated.
    Completed,
    /// The user denied.
    Denied,
    /// The user or the requester cancelled.
    Cancelled,
    /// Something went wrong.
    Failed(String),
}
