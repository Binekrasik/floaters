//! The `org.freedesktop.impl.portal.Access` backend.
//!
//! xdg-desktop-portal uses `AccessDialog` for the camera, location, background, wallpaper and
//! screenshot permissions and remembers the answers in its permission store. The frontend closes
//! a pending dialog through the `org.freedesktop.impl.portal.Request` object at `handle`.
use crate::{
    hub::{Hub, Source},
    prompt::{Action, Choice, Kind, Outcome, Prompt, Step},
    requester,
};
use anyhow::{Context as _, Result};
use futures_lite::FutureExt as _;
use std::collections::HashMap;
use zbus::{
    ObjectServer,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

/// Shared portal backend bus name on the session bus.
pub const BUS_NAME: &str = "org.freedesktop.impl.portal.desktop.floaters";
/// Shared portal backend object path.
pub const OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";

/// `Request::Response` codes.
const GRANTED: u32 = 0;
const DENIED: u32 = 1;
const OTHER: u32 = 2;

/// A portal choice: ID, label, `(id, label)` options and the initial selection.
type PortalChoice = (String, String, Vec<(String, String)>, String);

/// The backend object.
pub struct Access {
    hub: Hub,
}

impl Access {
    /// Creates an Access portal backend backed by `hub`.
    pub fn new(hub: Hub) -> Self {
        Self { hub }
    }
}

/// The `Request` object that lets the frontend close one dialog.
struct Request {
    close: async_channel::Sender<()>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl Request {
    fn close(&self) {
        let _ = self.close.try_send(());
    }
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Access")]
impl Access {
    #[expect(
        clippy::too_many_arguments,
        reason = "the portal interface's signature"
    )]
    async fn access_dialog(
        &self,
        handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        title: String,
        subtitle: String,
        body: String,
        options: HashMap<String, OwnedValue>,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let (close, closed) = async_channel::bounded(1);
        if let Err(error) = server.at(&handle, Request { close }).await {
            tracing::warn!(%error, "export the portal request object");
        }
        let answer = self
            .dialog(&app_id, parent_window, title, subtitle, body, &options)
            .or(async {
                let _ = closed.recv().await;
                (OTHER, HashMap::new())
            })
            .await;
        let _ = server.remove::<Request, _>(&handle).await;
        answer
    }
}

impl Access {
    async fn dialog(
        &self,
        app_id: &str,
        parent_window: String,
        title: String,
        subtitle: String,
        body: String,
        options: &HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let string = |key: &str| {
            options
                .get(key)
                .and_then(|value| String::try_from(value.clone()).ok())
                .filter(|text| !text.is_empty())
        };
        let choices: Vec<PortalChoice> = options
            .get("choices")
            .and_then(|value| Vec::<PortalChoice>::try_from(value.clone()).ok())
            .unwrap_or_default();
        let mut requester = requester::from_app_id(app_id);
        if let Some(icon) = string("icon") {
            requester.icon.get_or_insert(icon);
        }
        let mut prompt = Prompt::new(Kind::Permission, requester);
        prompt.parent = Some(parent_window).filter(|parent| !parent.is_empty());
        if !app_id.is_empty() {
            prompt
                .details
                .push((String::from("App ID"), app_id.to_owned()));
        }
        let Ok(handle) = self.hub.open(Source::Access, prompt) else {
            return (OTHER, HashMap::new());
        };
        let body = [subtitle, body]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        handle.set_step(Step::Confirm {
            title,
            body,
            choices: choices
                .iter()
                .map(|(id, label, options, initial)| Choice {
                    id: id.clone(),
                    label: label.clone(),
                    options: options.clone(),
                    initial: initial.clone(),
                })
                .collect(),
            grant_label: string("grant_label").unwrap_or_else(|| String::from("Allow")),
            deny_label: string("deny_label").unwrap_or_else(|| String::from("Deny")),
        });
        match handle.action().await {
            Action::Submit(fields) => {
                handle.close(Outcome::Completed);
                let selected: Vec<(String, String)> = choices
                    .iter()
                    .filter_map(|(id, ..)| {
                        fields
                            .choice(id)
                            .map(|option| (id.clone(), option.to_owned()))
                    })
                    .collect();
                let mut results = HashMap::new();
                if let Ok(value) = OwnedValue::try_from(Value::from(selected)) {
                    results.insert(String::from("choices"), value);
                }
                (GRANTED, results)
            }
            Action::Pick(_) | Action::Cancel => {
                handle.close(Outcome::Denied);
                (DENIED, HashMap::new())
            }
        }
    }
}

/// Claims the backend's bus name on the session bus and serves it.
///
/// # Errors
/// Returns an error when the session bus can't be reached or the name is taken.
pub async fn run(hub: Hub) -> Result<zbus::Connection> {
    let connection = zbus::connection::Builder::session()?
        .name(BUS_NAME)?
        .serve_at(OBJECT_PATH, Access { hub })?
        .build()
        .await
        .context("serve the portal Access backend")?;
    tracing::info!("portal Access backend registered");
    Ok(connection)
}
