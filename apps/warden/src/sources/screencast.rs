//! The `org.freedesktop.impl.portal.ScreenCast` backend served on
//! `org.freedesktop.impl.portal.desktop.floaters`.
//!
//! Coordinates with the Wayland event loop through [`ScreencastHub`]: `Start` opens the regular
//! desktop source picker (unless valid `restore_data` matches current outputs/windows), starts
//! `ext-image-copy-capture-v1` -> `PipeWire` video streams for the chosen sources, and returns their
//! `PipeWire` node IDs, serials, and geometry to `xdg-desktop-portal`.
use crate::{
    prompt::requester,
    screencast::{
        CURSOR_MODE_EMBEDDED, CURSOR_MODE_HIDDEN, CURSOR_MODE_METADATA, CursorMode, PickerAnswer,
        PickerRequest, SOURCE_TYPE_MONITOR, SOURCE_TYPE_WINDOW, ScreencastCommand, ScreencastHub,
        SelectedSource, SourceCatalog, StartedStream,
    },
};
use async_executor::Executor;
use futures_lite::FutureExt as _;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex, PoisonError},
    time::Duration,
};
use zbus::{
    ObjectServer,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

/// `Request::Response` codes.
const RESPONSE_SUCCESS: u32 = 0;
const RESPONSE_CANCELLED: u32 = 1;
const RESPONSE_OTHER: u32 = 2;

const RESTORE_VENDOR: &str = "Floaters";
const RESTORE_VERSION: u32 = 1;
const STREAM_START_TIMEOUT: Duration = Duration::from_secs(10);

struct SessionState {
    types: u32,
    multiple: bool,
    cursor_mode: CursorMode,
    persist_mode: u32,
    restore_data: Vec<(String, String)>,
    stream_ids: Vec<u64>,
    closed: bool,
    close_tx: async_channel::Sender<()>,
    close_rx: async_channel::Receiver<()>,
}

impl SessionState {
    fn new() -> Self {
        let (close_tx, close_rx) = async_channel::bounded(1);
        Self {
            types: SOURCE_TYPE_MONITOR,
            multiple: false,
            cursor_mode: CursorMode::Hidden,
            persist_mode: 0,
            restore_data: Vec::new(),
            stream_ids: Vec::new(),
            closed: false,
            close_tx,
            close_rx,
        }
    }
}

type SessionMap = Arc<Mutex<HashMap<OwnedObjectPath, SessionState>>>;

/// The `org.freedesktop.impl.portal.Request` object that cancels one pending picker call.
struct PortalRequest {
    close: async_channel::Sender<()>,
}

#[zbus::interface(name = "org.freedesktop.impl.portal.Request")]
impl PortalRequest {
    fn close(&self) {
        let _ = self.close.try_send(());
    }
}

mod session_iface {
    use super::{ScreencastHub, SessionMap, close_session};
    use zbus::{ObjectServer, object_server::SignalEmitter, zvariant::OwnedObjectPath};

    /// The `org.freedesktop.impl.portal.Session` object exported for each `ScreenCast` session.
    pub(super) struct PortalSession {
        pub(super) path: OwnedObjectPath,
        pub(super) sessions: SessionMap,
        pub(super) hub: ScreencastHub,
    }

    #[expect(
        clippy::unused_self,
        reason = "zbus::interface macro requires &self on D-Bus property getters"
    )]
    #[zbus::interface(name = "org.freedesktop.impl.portal.Session")]
    impl PortalSession {
        async fn close(&self, #[zbus(object_server)] server: &ObjectServer) {
            close_session(&self.path, &self.sessions, &self.hub);
            let _ = server.remove::<Self, _>(&self.path).await;
        }

        #[zbus(signal)]
        pub(super) async fn closed(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

        #[zbus(property, name = "version")]
        fn version(&self) -> u32 {
            1
        }
    }
}

use session_iface::PortalSession;

fn close_session(path: &OwnedObjectPath, sessions: &SessionMap, hub: &ScreencastHub) {
    let removed = sessions
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(path);
    if let Some(mut session) = removed {
        session.closed = true;
        let _ = session.close_tx.try_send(());
        for stream_id in session.stream_ids {
            hub.send(ScreencastCommand::StopStream(stream_id));
        }
    }
}

/// The `org.freedesktop.impl.portal.ScreenCast` portal backend object.
pub struct ScreenCast {
    hub: ScreencastHub,
    sessions: SessionMap,
    executor: Arc<Executor<'static>>,
}

impl ScreenCast {
    /// Creates a new `ScreenCast` portal backend backed by `hub`.
    pub fn new(hub: ScreencastHub, executor: Arc<Executor<'static>>) -> Self {
        Self {
            hub,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            executor,
        }
    }
}

#[expect(
    clippy::unused_self,
    clippy::needless_pass_by_value,
    reason = "zbus::interface macro requires owned D-Bus parameters and &self receivers"
)]
#[zbus::interface(name = "org.freedesktop.impl.portal.ScreenCast")]
impl ScreenCast {
    async fn create_session(
        &self,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        options: HashMap<String, OwnedValue>,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let _ = (handle, app_id, options);
        let session = PortalSession {
            path: session_handle.clone(),
            sessions: Arc::clone(&self.sessions),
            hub: self.hub.clone(),
        };
        if let Err(error) = server.at(&session_handle, session).await {
            tracing::warn!(%error, path = %session_handle, "export ScreenCast session");
            return (RESPONSE_OTHER, HashMap::new());
        }
        self.sessions
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(session_handle.clone(), SessionState::new());
        let mut results = HashMap::new();
        if let Ok(val) = OwnedValue::try_from(Value::from(session_handle.as_str())) {
            results.insert(String::from("session_id"), val);
        }
        (RESPONSE_SUCCESS, results)
    }

    fn select_sources(
        &self,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        options: HashMap<String, OwnedValue>,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let _ = (handle, app_id);
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(session) = sessions.get_mut(&session_handle) else {
            return (RESPONSE_OTHER, HashMap::new());
        };
        if let Some(types) = options
            .get("types")
            .and_then(|v| u32::try_from(v.clone()).ok())
        {
            let supported = types & (SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW);
            if supported == 0 {
                return (RESPONSE_OTHER, HashMap::new());
            }
            session.types = supported;
        }
        if let Some(multiple) = options
            .get("multiple")
            .and_then(|v| bool::try_from(v.clone()).ok())
        {
            session.multiple = multiple;
        }
        if let Some(mode_bits) = options
            .get("cursor_mode")
            .and_then(|v| u32::try_from(v.clone()).ok())
        {
            let Some(mode) = CursorMode::from_portal(mode_bits) else {
                return (RESPONSE_OTHER, HashMap::new());
            };
            session.cursor_mode = mode;
        }
        if let Some(persist) = options
            .get("persist_mode")
            .and_then(|v| u32::try_from(v.clone()).ok())
        {
            session.persist_mode = persist.min(2);
        }
        if let Some(raw_restore) = options.get("restore_data") {
            session.restore_data = parse_restore_data(raw_restore);
        }
        (RESPONSE_SUCCESS, HashMap::new())
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "org.freedesktop.impl.portal.ScreenCast.Start D-Bus signature"
    )]
    async fn start(
        &self,
        handle: OwnedObjectPath,
        session_handle: OwnedObjectPath,
        app_id: String,
        parent_window: String,
        options: HashMap<String, OwnedValue>,
        #[zbus(object_server)] server: &ObjectServer,
        #[zbus(connection)] connection: &zbus::Connection,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let _ = (parent_window, options);
        let (close_req_tx, close_req_rx) = async_channel::bounded(1);
        if let Err(error) = server
            .at(
                &handle,
                PortalRequest {
                    close: close_req_tx,
                },
            )
            .await
        {
            tracing::warn!(%error, "export ScreenCast Request object");
        }

        let answer = self
            .start_inner(&session_handle, &app_id, close_req_rx, connection.clone())
            .await;

        let _ = server.remove::<PortalRequest, _>(&handle).await;
        answer
    }

    #[zbus(property)]
    fn available_source_types(&self) -> u32 {
        SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW
    }

    #[zbus(property)]
    fn available_cursor_modes(&self) -> u32 {
        CURSOR_MODE_HIDDEN | CURSOR_MODE_EMBEDDED | CURSOR_MODE_METADATA
    }

    #[zbus(property, name = "version")]
    fn version(&self) -> u32 {
        5
    }
}

impl ScreenCast {
    #[expect(
        clippy::too_many_lines,
        reason = "linear portal Start workflow: restore/pick -> start streams -> assemble response"
    )]
    async fn start_inner(
        &self,
        session_handle: &OwnedObjectPath,
        app_id: &str,
        close_req_rx: async_channel::Receiver<()>,
        connection: zbus::Connection,
    ) -> (u32, HashMap<String, OwnedValue>) {
        let (types, multiple, cursor_mode, persist_mode, restore_data, session_close_rx) = {
            let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(session) = sessions.get(session_handle) else {
                return (RESPONSE_OTHER, HashMap::new());
            };
            (
                session.types,
                session.multiple,
                session.cursor_mode,
                session.persist_mode,
                session.restore_data.clone(),
                session.close_rx.clone(),
            )
        };

        let catalog = self.hub.catalog();
        let restored = match_restore_data(&restore_data, &catalog, types, multiple);
        let (chosen_sources, allow_persist) = if let Some(sources) = restored {
            (sources, persist_mode > 0)
        } else {
            let requester_name = if app_id.is_empty() {
                String::new()
            } else {
                requester::from_app_id(app_id).name
            };
            let (reply_tx, reply_rx) = async_channel::bounded(1);
            self.hub.send(ScreencastCommand::OpenPicker(PickerRequest {
                requester_name,
                allow_monitors: (types & SOURCE_TYPE_MONITOR) != 0,
                allow_windows: (types & SOURCE_TYPE_WINDOW) != 0,
                multiple,
                persist_requested: persist_mode > 0,
                reply: reply_tx,
            }));

            let picker_answer = async { reply_rx.recv().await.unwrap_or(PickerAnswer::Cancelled) }
                .or(async {
                    let _ = close_req_rx.recv().await;
                    self.hub.send(ScreencastCommand::CancelPicker);
                    PickerAnswer::Cancelled
                })
                .or(async {
                    let _ = session_close_rx.recv().await;
                    self.hub.send(ScreencastCommand::CancelPicker);
                    PickerAnswer::Cancelled
                })
                .await;

            match picker_answer {
                PickerAnswer::Selected { sources, persist } if !sources.is_empty() => {
                    (sources, persist && persist_mode > 0)
                }
                _ => return (RESPONSE_CANCELLED, HashMap::new()),
            }
        };

        let mut started: Vec<(SelectedSource, StartedStream)> = Vec::new();
        let mut closed_rxs = Vec::new();
        for source in chosen_sources {
            let (reply_tx, reply_rx) = async_channel::bounded(1);
            let (closed_tx, closed_rx) = async_channel::bounded(1);
            self.hub.send(ScreencastCommand::StartStream {
                source: source.clone(),
                cursor_mode,
                reply: reply_tx,
                closed: closed_tx,
            });
            let result = async {
                reply_rx
                    .recv()
                    .await
                    .unwrap_or_else(|_| Err(String::from("capture loop unavailable")))
            }
            .or(async {
                async_io::Timer::after(STREAM_START_TIMEOUT).await;
                Err(String::from("timed out waiting for PipeWire stream"))
            })
            .await;

            match result {
                Ok(stream) => {
                    started.push((source, stream));
                    closed_rxs.push(closed_rx);
                }
                Err(error) => {
                    tracing::warn!(%error, "start ScreenCast stream failed");
                    for (_, stream) in started {
                        self.hub
                            .send(ScreencastCommand::StopStream(stream.stream_id));
                    }
                    return (RESPONSE_OTHER, HashMap::new());
                }
            }
        }

        // Record stream IDs on the session so Session.Close tears them all down.
        let still_open = {
            let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(session) = sessions.get_mut(session_handle)
                && !session.closed
            {
                for (_, stream) in &started {
                    session.stream_ids.push(stream.stream_id);
                }
                true
            } else {
                false
            }
        };
        if !still_open {
            for (_, stream) in started {
                self.hub
                    .send(ScreencastCommand::StopStream(stream.stream_id));
            }
            return (RESPONSE_CANCELLED, HashMap::new());
        }

        // Watch for backend stream termination (window closed, output removed, PipeWire error).
        for closed_rx in closed_rxs {
            let session_path = session_handle.clone();
            let sessions = Arc::clone(&self.sessions);
            let hub = self.hub.clone();
            let conn = connection.clone();
            self.executor
                .spawn(async move {
                    let _ = closed_rx.recv().await;
                    let existed = sessions
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .contains_key(&session_path);
                    if !existed {
                        return;
                    }
                    close_session(&session_path, &sessions, &hub);
                    if let Ok(iface) = conn
                        .object_server()
                        .interface::<_, PortalSession>(&session_path)
                        .await
                    {
                        let _ = PortalSession::closed(iface.signal_emitter()).await;
                    }
                    let _ = conn
                        .object_server()
                        .remove::<PortalSession, _>(&session_path)
                        .await;
                })
                .detach();
        }

        let catalog_now = self.hub.catalog();
        let streams_value: Vec<(u32, HashMap<String, OwnedValue>)> = started
            .iter()
            .map(|(_, stream)| {
                let mut props: HashMap<String, OwnedValue> = HashMap::new();
                if let Ok(v) = OwnedValue::try_from(Value::from(stream.source_type)) {
                    props.insert(String::from("source_type"), v);
                }
                if let Ok(v) = OwnedValue::try_from(Value::from(stream.size)) {
                    props.insert(String::from("size"), v);
                }
                if let Some(pos) = stream.position
                    && let Ok(v) = OwnedValue::try_from(Value::from(pos))
                {
                    props.insert(String::from("position"), v);
                }
                if stream.object_serial != 0
                    && let Ok(v) = OwnedValue::try_from(Value::from(stream.object_serial))
                {
                    props.insert(String::from("pipewire-serial"), v);
                }
                (stream.node_id, props)
            })
            .collect();

        let mut results: HashMap<String, OwnedValue> = HashMap::new();
        if let Ok(v) = OwnedValue::try_from(Value::from(streams_value)) {
            results.insert(String::from("streams"), v);
        }
        let effective_persist = if allow_persist { persist_mode } else { 0 };
        if let Ok(v) = OwnedValue::try_from(Value::from(effective_persist)) {
            results.insert(String::from("persist_mode"), v);
        }
        if effective_persist > 0 {
            let entries: Vec<(String, String)> = started
                .iter()
                .map(|(source, _)| encode_restore_entry(source, &catalog_now))
                .collect();
            if let Ok(inner) = OwnedValue::try_from(Value::from(entries)) {
                let restore_tuple: (String, u32, OwnedValue) =
                    (String::from(RESTORE_VENDOR), RESTORE_VERSION, inner);
                if let Ok(v) = OwnedValue::try_from(Value::from(restore_tuple)) {
                    results.insert(String::from("restore_data"), v);
                }
            }
        }
        (RESPONSE_SUCCESS, results)
    }
}

fn encode_restore_entry(source: &SelectedSource, catalog: &SourceCatalog) -> (String, String) {
    match source {
        SelectedSource::Monitor(name) => (String::from("monitor"), name.clone()),
        SelectedSource::Window(identifier) => {
            let key = catalog
                .windows
                .iter()
                .find(|w| w.identifier == *identifier)
                .map_or_else(
                    || identifier.clone(),
                    |w| format!("{}\0{}", w.app_id, w.title),
                );
            (String::from("window"), key)
        }
    }
}

fn parse_restore_data(value: &OwnedValue) -> Vec<(String, String)> {
    let Ok((vendor, version, data)) = <(String, u32, OwnedValue)>::try_from(value.clone()) else {
        return Vec::new();
    };
    if vendor != RESTORE_VENDOR || version != RESTORE_VERSION {
        return Vec::new();
    }
    let unwrapped: Value<'_> = match Value::from(data) {
        Value::Value(inner) => *inner,
        other => other,
    };
    Vec::<(String, String)>::try_from(unwrapped).unwrap_or_default()
}

fn match_restore_data(
    entries: &[(String, String)],
    catalog: &SourceCatalog,
    allowed_types: u32,
    multiple: bool,
) -> Option<Vec<SelectedSource>> {
    if entries.is_empty() {
        return None;
    }
    let mut matched = Vec::new();
    for (kind, key) in entries {
        match kind.as_str() {
            "monitor" if (allowed_types & SOURCE_TYPE_MONITOR) != 0 => {
                let output = catalog.outputs.iter().find(|o| o.name == *key)?;
                matched.push(SelectedSource::Monitor(output.name.clone()));
            }
            "window" if (allowed_types & SOURCE_TYPE_WINDOW) != 0 => {
                let (app_id, title) = key.split_once('\0').unwrap_or(("", key.as_str()));
                let window = catalog
                    .windows
                    .iter()
                    .find(|w| w.app_id == app_id && w.title == title)?;
                matched.push(SelectedSource::Window(window.identifier.clone()));
            }
            _ => return None,
        }
        if !multiple && matched.len() == 1 {
            break;
        }
    }
    (!matched.is_empty()).then_some(matched)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::screencast::{OutputInfo, WindowInfo};

    fn catalog() -> SourceCatalog {
        SourceCatalog {
            outputs: vec![OutputInfo {
                global_name: 1,
                name: String::from("DP-1"),
                description: String::from("Display 1"),
                position: (0, 0),
                size: (1920, 1080),
                refresh_mhz: 60_000,
            }],
            windows: vec![WindowInfo {
                identifier: String::from("abc"),
                title: String::from("Browser"),
                app_id: String::from("firefox"),
            }],
        }
    }

    #[test]
    fn restore_data_round_trips_monitors_and_windows() {
        let cat = catalog();
        let entries = vec![
            encode_restore_entry(&SelectedSource::Monitor(String::from("DP-1")), &cat),
            encode_restore_entry(&SelectedSource::Window(String::from("abc")), &cat),
        ];
        let inner = OwnedValue::try_from(Value::from(entries)).expect("encode");
        let tuple = OwnedValue::try_from(Value::from((
            String::from(RESTORE_VENDOR),
            RESTORE_VERSION,
            inner,
        )))
        .expect("tuple");
        let parsed = parse_restore_data(&tuple);
        assert_eq!(
            match_restore_data(
                &parsed,
                &cat,
                SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW,
                true
            ),
            Some(vec![
                SelectedSource::Monitor(String::from("DP-1")),
                SelectedSource::Window(String::from("abc")),
            ])
        );
        // Single-source request truncates to one restored source.
        assert_eq!(
            match_restore_data(
                &parsed,
                &cat,
                SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW,
                false
            ),
            Some(vec![SelectedSource::Monitor(String::from("DP-1"))])
        );
        // Missing monitor rejects restore.
        let missing = vec![(String::from("monitor"), String::from("HDMI-9"))];
        assert_eq!(
            match_restore_data(&missing, &cat, SOURCE_TYPE_MONITOR, false),
            None
        );
    }
}
