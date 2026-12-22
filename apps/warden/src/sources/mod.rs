//! The interfaces that turn requests into prompts.
//!
//! Each source registers on its own and keeps running when another fails to, so a missing polkit
//! or a keyring name held by another prompter leaves the rest working.
pub mod access;
pub mod askpass;

#[cfg(feature = "passkeys")]
pub mod credential;
pub mod keyring;
pub mod polkit;
pub mod screencast;

use crate::{
    prompt::{
        Action, Choice, Kind, Outcome, Prompt, Requester, Step,
        hub::{Hub, Source},
    },
    screencast::ScreencastHub,
};
use async_executor::Executor;
use std::{fmt, str::FromStr, sync::Arc};

/// Which sources to start.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one switch per independent source"
)]
pub struct Sources {
    /// The polkit authentication agent.
    pub polkit: bool,
    /// The oo7 keyring prompter.
    pub keyring: bool,
    /// The portal Access backend.
    pub access: bool,
    /// The portal `ScreenCast` backend.
    pub screencast: bool,
    /// The askpass socket.
    pub askpass: bool,
}

impl Sources {
    /// Every source.
    pub const ALL: Self = Self {
        polkit: true,
        keyring: true,
        access: true,
        screencast: true,
        askpass: true,
    };
}

/// A `--sources` list naming something that isn't a source.
#[derive(Debug, PartialEq, Eq)]
pub struct UnknownSource(String);

impl fmt::Display for UnknownSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown source {:?}; use all or a list of polkit, keyring, access, screencast and askpass",
            self.0
        )
    }
}

impl std::error::Error for UnknownSource {}

impl FromStr for Sources {
    type Err = UnknownSource;

    /// `all`, or a comma-separated list of `polkit`, `keyring`, `access`, `screencast` and `askpass`.
    fn from_str(list: &str) -> Result<Self, Self::Err> {
        if list == "all" {
            return Ok(Self::ALL);
        }
        let mut sources = Self {
            polkit: false,
            keyring: false,
            access: false,
            screencast: false,
            askpass: false,
        };
        for name in list
            .split(',')
            .map(str::trim)
            .filter(|name| !name.is_empty())
        {
            match name {
                "polkit" => sources.polkit = true,
                "keyring" => sources.keyring = true,
                "access" => sources.access = true,
                "screencast" => sources.screencast = true,
                "askpass" => sources.askpass = true,
                other => return Err(UnknownSource(other.to_owned())),
            }
        }
        Ok(sources)
    }
}

/// Starts `sources` and serves them until the process exits.
pub async fn run(
    hub: Hub,
    screencast_hub: ScreencastHub,
    executor: Arc<Executor<'static>>,
    sources: Sources,
) {
    let mut connections = Vec::new();
    if sources.polkit {
        match polkit::run(hub.clone()).await {
            Ok(connection) => connections.push(connection),
            Err(error) => tracing::error!("polkit agent unavailable: {error:#}"),
        }
    }
    if sources.keyring {
        match keyring::run(hub.clone(), Arc::clone(&executor)).await {
            Ok(connection) => connections.push(connection),
            Err(error) => tracing::error!("keyring prompter unavailable: {error:#}"),
        }
    }
    if sources.access || sources.screencast {
        match run_portal(
            hub.clone(),
            screencast_hub,
            Arc::clone(&executor),
            sources.access,
            sources.screencast,
        )
        .await
        {
            Ok(connection) => connections.push(connection),
            Err(error) => tracing::error!("portal backend unavailable: {error:#}"),
        }
    }
    if sources.askpass {
        let hub = hub.clone();
        let spawner = Arc::clone(&executor);
        executor
            .spawn(async move {
                if let Err(error) = askpass::run(hub, spawner).await {
                    tracing::error!("askpass socket unavailable: {error:#}");
                }
            })
            .detach();
    }
    // The connections serve their objects for as long as they live.
    futures_lite::future::pending::<()>().await;
    drop(connections);
}

async fn run_portal(
    hub: Hub,
    screencast_hub: ScreencastHub,
    executor: Arc<Executor<'static>>,
    enable_access: bool,
    enable_screencast: bool,
) -> anyhow::Result<zbus::Connection> {
    use anyhow::Context as _;
    let mut builder = zbus::connection::Builder::session()?.name(access::BUS_NAME)?;
    if enable_access {
        builder = builder.serve_at(access::OBJECT_PATH, access::Access::new(hub))?;
    }
    if enable_screencast {
        builder = builder.serve_at(
            access::OBJECT_PATH,
            screencast::ScreenCast::new(screencast_hub, executor),
        )?;
    }
    let connection = builder
        .build()
        .await
        .context("serve the portal desktop backend")?;
    tracing::info!(
        access = enable_access,
        screencast = enable_screencast,
        "portal backend registered on {}",
        access::BUS_NAME
    );
    Ok(connection)
}

/// Shows a password step, then a confirmation, for `--test-prompt`. The password step offers the
/// warden's own account and root. The answers are only logged, and never the password.
pub async fn test_prompt(hub: Hub) {
    let mut prompt = Prompt::new(
        Kind::Admin,
        Requester {
            name: String::from("floaters-warden --test-prompt"),
            icon: None,
            sandbox_id: None,
            basis: crate::prompt::Basis::Process,
        },
    );
    prompt.details.push((
        String::from("Action"),
        String::from("org.thornyos.floaters.test"),
    ));
    let Ok(handle) = hub.open(Source::Test, prompt) else {
        return;
    };
    let user = std::env::var("USER").unwrap_or_else(|_| String::from("user"));
    handle.set_step(Step::Secret {
        title: String::from("Authentication required"),
        body: String::from("A test prompt wants a password. Nothing checks it."),
        label: String::from("Password"),
        echo: false,
        new_with_confirmation: false,
        error: None,
        choice: None,
        identity: Some(crate::prompt::Identity {
            user: user.clone(),
            users: vec![user, String::from("root")],
        }),
        submit_label: String::from("Authenticate"),
    });
    let Action::Submit(fields) = handle.action().await else {
        tracing::info!("test prompt cancelled at the password");
        handle.close(Outcome::Cancelled);
        return;
    };
    let length = fields
        .secret
        .as_ref()
        .map_or(0, crate::secret::SecretString::chars);
    tracing::info!(length, user = ?fields.user, "test prompt received a password");
    handle.set_step(Step::Confirm {
        title: String::from("Allow the test?"),
        body: String::from("A second step, to check that steps replace each other."),
        choices: vec![Choice {
            id: String::from("remember"),
            label: String::from("Remember this decision"),
            options: Vec::new(),
            initial: String::from("false"),
        }],
        grant_label: String::from("Allow"),
        deny_label: String::from("Deny"),
    });
    match handle.action().await {
        Action::Submit(fields) => {
            tracing::info!(remember = fields.choice("remember"), "test prompt granted");
            handle.close(Outcome::Completed);
        }
        Action::Pick(_) | Action::Cancel => {
            tracing::info!("test prompt denied");
            handle.close(Outcome::Denied);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_lists_parse() {
        assert_eq!("all".parse(), Ok(Sources::ALL));
        let nested: Sources = "access,askpass".parse().expect("valid");
        assert!(nested.access && nested.askpass && !nested.polkit && !nested.keyring);
        assert!("access,camera".parse::<Sources>().is_err());
    }
}
