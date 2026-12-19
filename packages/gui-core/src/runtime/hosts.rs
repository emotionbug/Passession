//! Saved hosts and their client lifecycle: Flutter `PsessClient` connect/reconnect/liveness and
//! `AppStore` add/update/remove, connected-host routes and local daemon discovery.
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Duration,
};

use serde_json::{Map, Value, json};
use tokio::{sync::oneshot, time::Instant};

use super::{Conn, Core, directory, requests, selector::Selector, store};
use crate::{
    CoreError, RequestId,
    connection::{self, Control, Inbound, OpenRequest, Opened},
    error::host_unknown,
    host_config, ids, storage,
};
#[cfg(not(target_arch = "wasm32"))]
use crate::{connection::RouteIn, protocol::response_error};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Status {
    Disconnected,
    Connecting,
    Connected,
    Error,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Self::Disconnected => "disconnected",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Error => "error",
        }
    }
}

/// Flutter `PsessClient` connection state for one host.
struct Link {
    status: Status,
    conn: Option<Rc<Conn>>,
    generation: u64,
    retry: u32,
    reconnect: Option<tokio::task::AbortHandle>,
    /// Automatic (re)connection allowed; false after `disconnect_host` or removal.
    enabled: bool,
    waiters: Vec<oneshot::Sender<Result<Rc<Conn>, CoreError>>>,
    rtt: Option<Duration>,
    verifying: Option<tokio::task::AbortHandle>,
    socket_cancel: tokio_util::sync::CancellationToken,
    /// A fresh resource epoch remains usable while the WebSocket is disconnected, so
    /// unrelated public images are not blocked by an unavailable embedded node.
    resource_cancel: tokio_util::sync::CancellationToken,
    resource_generation: u64,
}

impl Link {
    fn cancel_verification(&mut self) {
        if let Some(probe) = self.verifying.take() {
            probe.abort();
        }
    }
}

pub(crate) struct Host {
    pub key: u64,
    server_id: RefCell<String>,
    pub origin: Option<String>,
    pub config: RefCell<Value>,
    pub connections: RefCell<Vec<Value>>,
    /// Bumped whenever the host's client is replaced (Flutter `identical(host.client, …)`).
    pub client_epoch: Cell<u64>,
    link: RefCell<Link>,
    pub dir: RefCell<directory::Directory>,
    pub selector: RefCell<Option<Rc<Selector>>>,
    pub error: RefCell<Option<CoreError>>,
    /// Last known `server_info`, kept while disconnected.
    pub server_info: RefCell<Value>,
}

/// Flutter `PsessClient.reconnectDelay`: `min(1500ms * 2^attempt, 30s)`, no jitter.
pub(crate) fn reconnect_delay(attempt: u32) -> Duration {
    if attempt >= 15 {
        return Duration::from_millis(30_000);
    }
    Duration::from_millis((1500u64 << attempt).min(30_000))
}

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const LIVENESS_INTERVAL: Duration = Duration::from_secs(10);
// The daemon arms a 45 s idle lease after the first envelope ping. Background clients
// must keep that lease alive; stopping probes would disconnect an otherwise healthy app.
const BACKGROUND_LIVENESS_INTERVAL: Duration = Duration::from_secs(30);
const LIVENESS_TIMEOUT: Duration = Duration::from_secs(15);
const LIVENESS_FAILURES: u32 = 2;

struct LivenessCadence {
    visible: bool,
    sent_at: Instant,
    settled_at: Instant,
}

impl LivenessCadence {
    fn new(visible: bool, now: Instant) -> Self {
        Self {
            visible,
            sent_at: now,
            settled_at: now,
        }
    }

    fn set_visible(&mut self, visible: bool, now: Instant) {
        if self.visible == visible {
            return;
        }
        self.visible = visible;
        if visible {
            // Resume verifies separately, without waiting for the periodic deadline.
            self.sent_at = now;
            self.settled_at = now;
        }
    }

    fn deadline(&self) -> Instant {
        if self.visible {
            self.settled_at + LIVENESS_INTERVAL
        } else {
            // Anchor keepalives to send time so a slow pong cannot overrun the lease.
            self.sent_at + BACKGROUND_LIVENESS_INTERVAL
        }
    }
}

impl Host {
    pub fn new(
        key: u64,
        config: Value,
        server_id: String,
        origin: Option<String>,
        connections: Vec<Value>,
        replica: Option<storage::Replica>,
    ) -> Rc<Self> {
        let mut dir = directory::Directory::default();
        if let Some(replica) = replica {
            dir.apply_replica(replica);
        }
        Rc::new(Self {
            key,
            server_id: RefCell::new(server_id),
            origin,
            config: RefCell::new(config),
            connections: RefCell::new(connections),
            client_epoch: Cell::new(0),
            link: RefCell::new(Link {
                status: Status::Disconnected,
                conn: None,
                generation: 0,
                retry: 0,
                reconnect: None,
                enabled: true,
                waiters: Vec::new(),
                rtt: None,
                verifying: None,
                socket_cancel: tokio_util::sync::CancellationToken::new(),
                resource_cancel: tokio_util::sync::CancellationToken::new(),
                resource_generation: 0,
            }),
            dir: RefCell::new(dir),
            selector: RefCell::new(None),
            error: RefCell::new(None),
            server_info: RefCell::new(Value::Null),
        })
    }

    pub fn server_id(&self) -> String {
        self.server_id.borrow().clone()
    }

    pub fn set_server_id(&self, server_id: &str) {
        *self.server_id.borrow_mut() = server_id.to_owned();
    }

    pub fn config_id(&self) -> String {
        self.config.borrow()["id"]
            .as_str()
            .unwrap_or_default()
            .to_owned()
    }

    pub fn matches(&self, id: &str) -> bool {
        *self.server_id.borrow() == id
            || self.config.borrow()["id"] == id
            || self.connections.borrow().iter().any(|c| c["id"] == id)
    }

    pub fn conn(&self) -> Option<Rc<Conn>> {
        self.link.borrow().conn.clone()
    }

    pub(super) fn generation(&self) -> u64 {
        self.link.borrow().generation
    }

    pub fn conn_generation(&self) -> Option<u64> {
        self.link.borrow().conn.as_ref().map(|conn| conn.generation)
    }

    pub fn resource_cancellation(&self) -> tokio_util::sync::CancellationToken {
        self.link.borrow().resource_cancel.clone()
    }

    pub fn connecting(&self) -> bool {
        self.link.borrow().status == Status::Connecting
    }

    pub fn status(&self) -> Status {
        self.link.borrow().status
    }

    pub fn rtt(&self) -> Option<Duration> {
        self.link.borrow().rtt
    }

    pub fn reconnect_enabled(&self) -> bool {
        self.link.borrow().enabled
    }

    pub fn enable(&self) {
        self.link.borrow_mut().enabled = true;
    }

    fn label(&self) -> String {
        match self.config.borrow()["label"].as_str() {
            Some(label) if !label.is_empty() => label.to_owned(),
            _ => self.server_id(),
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn is_local(&self) -> bool {
        false
    }

    #[cfg(not(target_arch = "wasm32"))]
    /// Native filesystem access stays bound to the active local-credential
    /// connection over IPC or loopback.
    fn is_local(&self) -> bool {
        let config = self.config.borrow();
        if cfg!(any(target_os = "android", target_os = "ios"))
            || self.origin.is_some()
            || !is_local_connection(&config)
        {
            return false;
        }
        let endpoint = config["endpoint"].as_str().unwrap_or_default();
        endpoint.starts_with("unix:")
            || endpoint.starts_with("pipe:")
            || endpoint.starts_with('/')
            || endpoint.starts_with(r"\\.\pipe\")
            || endpoint
                .parse::<std::net::SocketAddr>()
                .is_ok_and(|address| address.ip().is_loopback())
            || endpoint
                .strip_prefix("localhost:")
                .is_some_and(|port| port.parse::<u16>().is_ok())
            || psess_url::Url::parse(endpoint).is_ok_and(|url| {
                matches!(
                    url.host_str(),
                    Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
                )
            })
    }

    /// The saved `state.json` row.
    pub fn record_json(&self) -> Value {
        json!({
            "serverId": self.server_id(),
            "originServerId": self.origin,
            "config": *self.config.borrow(),
            "connections": *self.connections.borrow(),
        })
    }

    /// The replica file contents (the bytes the former `json!` object produced), written
    /// straight from the rows instead of through an intermediate `Value`.
    pub fn replica_contents(&self) -> String {
        let dir = self.dir.borrow();
        let server_id = self.server_id.borrow();
        let mut out = Vec::new();
        let written: serde_json::Result<()> = (|| {
            out.extend_from_slice(b"{\"serverId\":");
            serde_json::to_writer(&mut out, server_id.as_str())?;
            out.extend_from_slice(b",\"cachedAt\":");
            serde_json::to_writer(&mut out, &dir.cached_at())?;
            out.extend_from_slice(b",\"projects\":");
            write_rows(&mut out, dir.projects())?;
            out.extend_from_slice(b",\"workspaces\":");
            write_rows(&mut out, dir.workspaces())?;
            out.extend_from_slice(b",\"agents\":");
            write_rows(&mut out, dir.agents())?;
            out.push(b'}');
            Ok(())
        })();
        written.expect("JSON values serialize into memory");
        String::from_utf8(out).expect("serde_json writes UTF-8")
    }

    /// Small host metadata; directory rows are published separately by stable key.
    pub fn state_json(&self) -> Value {
        let link = self.link.borrow();
        let dir = self.dir.borrow();
        let connected = link.status == Status::Connected;
        let error = self.error.borrow().as_ref().map(CoreError::to_json);
        let live = connected
            && !dir.loading
            && error.is_none()
            && dir.hydrating.is_empty()
            && dir.list_errors.is_empty();
        let cached = !live && dir.has_rows();
        let list_errors: Map<String, Value> = dir
            .list_errors
            .iter()
            .map(|(kind, error)| ((*kind).to_owned(), error.to_json()))
            .collect();
        let probes = self
            .selector
            .borrow()
            .as_ref()
            .map(|selector| selector.probes_json())
            .unwrap_or_else(|| json!({}));
        let server_id = self.server_id();
        let mut record = Map::new();
        let mut field = |key: &str, value: Value| {
            record.insert(key.to_owned(), value);
        };
        field("id", server_id.clone().into());
        field("serverId", server_id.into());
        field("originServerId", self.origin.clone().into());
        field("label", self.label().into());
        field("config", self.config.borrow().clone());
        field(
            "connections",
            Value::Array(self.connections.borrow().clone()),
        );
        field("activeConnectionId", self.config_id().into());
        field("status", link.status.name().into());
        field("error", error.into());
        field("loading", dir.loading.into());
        field(
            "loadingLists",
            Value::Array(
                dir.hydrating
                    .iter()
                    .map(|kind| Value::from(*kind))
                    .collect(),
            ),
        );
        field("listErrors", Value::Object(list_errors));
        field("live", live.into());
        field("cached", cached.into());
        field("cachedAt", dir.cached_at().into());
        field("maintenanceOperationId", dir.maintenance.clone().into());
        field("serverInfo", self.server_info.borrow().clone());
        field("connectionGeneration", link.generation.into());
        field("httpGeneration", link.resource_generation.into());
        field(
            "latencyMs",
            link.rtt.map(|rtt| rtt.as_millis() as u64).into(),
        );
        field("probes", probes);
        field("isLocal", self.is_local().into());
        field("directoryRevision", dir.revision().into());
        field("directoryKey", self.key.into());
        Value::Object(record)
    }
}

fn write_rows<'a>(
    out: &mut Vec<u8>,
    rows: impl IntoIterator<Item = &'a std::sync::Arc<Value>>,
) -> serde_json::Result<()> {
    out.push(b'[');
    for (index, row) in rows.into_iter().enumerate() {
        if index != 0 {
            out.push(b',');
        }
        serde_json::to_writer(&mut *out, row.as_ref())?;
    }
    out.push(b']');
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Connection lifecycle

/// Waits for an admitted connection, starting an attempt when none runs (Flutter `connect`).
pub(crate) async fn connect(core: &Rc<Core>, host: &Rc<Host>) -> Result<Rc<Conn>, CoreError> {
    if core.closing.get() || !host.reconnect_enabled() {
        return Err(crate::error::not_connected());
    }
    if let Some(conn) = host.conn() {
        return Ok(conn);
    }
    let (waiter, receiver) = oneshot::channel();
    host.link.borrow_mut().waiters.push(waiter);
    if host.status() != Status::Connecting {
        start_attempt(core, host);
    }
    receiver.await.unwrap_or_else(|_| {
        Err(CoreError::new(
            "DAEMON_CONNECTION_LOST",
            "Connection attempt ended",
            true,
        ))
    })
}

pub(crate) fn start_attempt(core: &Rc<Core>, host: &Rc<Host>) {
    if core.closing.get() {
        return;
    }
    let generation = {
        let mut link = host.link.borrow_mut();
        if !link.enabled || link.status == Status::Connecting || link.conn.is_some() {
            return;
        }
        if let Some(timer) = link.reconnect.take() {
            timer.abort();
        }
        link.socket_cancel.cancel();
        link.socket_cancel = core.cancel.child_token();
        // A removed and re-added server must not reuse the previous connection's generation.
        link.generation = core.next_key();
        link.status = Status::Connecting;
        link.generation
    };
    if let Some(selector) = host.selector.borrow().as_ref() {
        selector.connection_changed();
    }
    core.touch();
    let core = core.clone();
    let host = host.clone();
    let socket_cancel = host.link.borrow().socket_cancel.clone();
    tokio::task::spawn_local(async move {
        let result = open(&core, &host, &socket_cancel).await;
        let current = host.link.borrow().generation == generation && !core.closing.get();
        match result {
            Ok(opened) if current => admit(&core, &host, opened, generation),
            Ok(opened) => {
                let client = opened.client.clone();
                tokio::task::spawn_local(async move { client.close().await });
            }
            Err(error) if current => lost(&core, &host, generation, error),
            Err(_) => {}
        }
    });
}

async fn open(
    core: &Rc<Core>,
    host: &Rc<Host>,
    cancel: &tokio_util::sync::CancellationToken,
) -> Result<Opened, CoreError> {
    let config = host.config.borrow().clone();
    let request = OpenRequest {
        client_id: core.client_id.borrow().clone(),
        expected_server_id: None,
        timeout: CONNECT_TIMEOUT,
    };
    #[cfg(target_arch = "wasm32")]
    return connection::open_direct(&config, request, core.buffers.clone(), cancel).await;
    #[cfg(not(target_arch = "wasm32"))]
    match &host.origin {
        Some(_) if host_config::uses_tailnet(&config) => Err(CoreError::new(
            "invalid_connection",
            "Embedded Tailscale requires a direct host, not a connected-host route.",
            false,
        )),
        Some(origin) => open_route(core, host, origin, request).await,
        None => {
            let (proxy, tailnet_cancel) = super::tailnet::route(core, &config)?;
            let open =
                connection::open_direct(&config, request, core.buffers.clone(), cancel, proxy);
            tokio::select! { biased;
                _ = tailnet_cancel.cancelled() => Err(CoreError::new("TAILNET_CHANGED", "Embedded Tailscale configuration changed", false)),
                result = open => result,
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// Flutter `_HostRouteTransport.open` + `connectHost`.
async fn open_route(
    core: &Rc<Core>,
    host: &Rc<Host>,
    origin_id: &str,
    request: OpenRequest,
) -> Result<Opened, CoreError> {
    let Some(origin) = core.host_for(origin_id) else {
        return Err(CoreError::new(
            "PARENT_CLIENT_CLOSED",
            "The host connection used for this route is unavailable.",
            false,
        ));
    };
    if origin.status() == Status::Error
        && let Some(error) = origin.error.borrow().clone().filter(CoreError::is_terminal)
    {
        return Err(error);
    }
    let parent = connect(core, &origin).await?;
    let scope = ids::new_id();
    let (route_tx, route_rx) = tokio::sync::mpsc::unbounded_channel::<RouteIn>();
    let registry = Rc::downgrade(&parent);
    let accept: requests::Accept = Box::new(move |body: &Value| {
        if let (Some(conn), Some(route)) = (registry.upgrade(), body["routeId"].as_str()) {
            conn.routes.borrow_mut().insert(route.to_owned(), route_tx);
        }
    });
    let response = parent
        .request(
            json!({"type":"hosts.route.open.request","serverId":host.server_id(),"scopeId":scope}),
            "hosts.route.open.response",
            Some(requests::REQUEST_TIMEOUT),
            None,
            Some(accept),
        )
        .await;
    let route_id = match response {
        Ok(body) => match response_error(&body, "hosts.route.open.request") {
            None => body["routeId"].as_str().unwrap_or_default().to_owned(),
            Some(error) => {
                let _ = parent
                    .send(json!({"type":"hosts.route.close.request","scopeId":scope}))
                    .await;
                return Err(error);
            }
        },
        Err(error) => {
            if !parent.closed.get() {
                let _ = parent
                    .send(json!({"type":"hosts.route.close.request","scopeId":scope}))
                    .await;
            }
            return Err(error);
        }
    };
    let registry = Rc::downgrade(&parent);
    let unregister_id = route_id.clone();
    let unregister: Box<dyn FnOnce()> = Box::new(move || {
        if let Some(conn) = registry.upgrade() {
            conn.routes.borrow_mut().remove(&unregister_id);
        }
    });
    let request = OpenRequest {
        expected_server_id: Some(host.server_id()),
        ..request
    };
    connection::open_routed(
        parent.client.clone(),
        route_id,
        route_rx,
        unregister,
        request,
        &core.cancel,
    )
    .await
}

fn admit(core: &Rc<Core>, host: &Rc<Host>, opened: Opened, generation: u64) {
    let conn = Conn::new(generation, &opened);
    let info = conn.server_info.borrow().clone();
    let waiters = {
        let mut link = host.link.borrow_mut();
        link.conn = Some(conn.clone());
        link.status = Status::Connected;
        link.retry = 0;
        link.rtt = None;
        std::mem::take(&mut link.waiters)
    };
    if let Some(selector) = host.selector.borrow().as_ref() {
        selector.connection_changed();
    }
    *host.server_info.borrow_mut() = info.clone();
    if host
        .error
        .borrow()
        .as_ref()
        .is_some_and(|error| error.code.starts_with("DAEMON_") || error.is_auth_failure())
    {
        *host.error.borrow_mut() = None;
    }
    core.emit(crate::CoreEvent::Connected {
        host_id: host.server_id(),
        server_info: info.clone(),
    });
    let Opened { inbound, .. } = opened;
    tokio::task::spawn_local(read(core.clone(), host.clone(), conn.clone(), inbound));
    tokio::task::spawn_local(heartbeat(core.clone(), host.clone(), conn.clone()));
    for waiter in waiters {
        let _ = waiter.send(Ok(conn.clone()));
    }
    directory::sync_maintenance(core, host, &info);
    requests::restore_observations(core, host);
    directory::refresh_host(core, host);
    core.touch();
}

async fn read(
    core: Rc<Core>,
    host: Rc<Host>,
    conn: Rc<Conn>,
    mut inbound: tokio::sync::mpsc::UnboundedReceiver<Inbound>,
) {
    let error = loop {
        let Some(item) = inbound.recv().await else {
            break CoreError::new("DAEMON_CONNECTION_LOST", "Daemon connection closed", true);
        };
        if conn.closed.get() {
            return;
        }
        match item {
            Inbound::Message(message) => requests::handle_message(&core, &host, &conn, message),
            Inbound::Binary(bytes) => requests::handle_binary(&core, &host, &conn, bytes),
            Inbound::Closed(error) => break error,
        }
    };
    lost(&core, &host, conn.generation, error);
}

/// Foreground probes settle before the next 10 s wait; background probes only keep the
/// daemon's source lease alive. Visibility changes abandon suspended probe deadlines.
async fn heartbeat(core: Rc<Core>, host: Rc<Host>, conn: Rc<Conn>) {
    if conn.closed.get() {
        return;
    }
    let mut visibility = core.app_visible.subscribe();
    let mut cadence = LivenessCadence::new(*visibility.borrow_and_update(), Instant::now());
    let cancel = host.link.borrow().socket_cancel.clone();
    loop {
        tokio::select! { biased;
            _ = cancel.cancelled() => return,
            changed = visibility.changed() => {
                if changed.is_err() {
                    return;
                }
                cadence.set_visible(*visibility.borrow_and_update(), Instant::now());
                continue;
            }
            _ = tokio::time::sleep_until(cadence.deadline()) => {}
        }
        if conn.closed.get() || host.conn_generation() != Some(conn.generation) {
            return;
        }
        let (reply, answered) = oneshot::channel();
        if conn.control.send(Control::Ping(reply)).is_err() {
            return;
        }
        let started = Instant::now();
        let moved = conn.liveness.progress();
        cadence.sent_at = started;
        let result = tokio::select! { biased;
            _ = cancel.cancelled() => return,
            changed = visibility.changed() => {
                if changed.is_err() {
                    return;
                }
                cadence.set_visible(*visibility.borrow_and_update(), Instant::now());
                continue;
            }
            result = tokio::time::timeout(LIVENESS_TIMEOUT, answered) => result,
        };
        match result {
            Ok(Ok(())) => {
                // A pong that waited behind other traffic measures that traffic, not the path;
                // comparing it with an idle alternative would switch paths mid-transfer.
                if conn.liveness.progress().wrapping_sub(moved) <= 1 {
                    host.link.borrow_mut().rtt = Some(started.elapsed());
                }
            }
            Ok(Err(_)) => return,
            Err(_) => {
                if conn.closed.get() {
                    return;
                }
                // The daemon kept accepting queued data (an upload): the pong is late, the
                // socket is not dead.
                if conn.liveness.progress() != moved {
                    cadence.settled_at = Instant::now();
                    continue;
                }
                let failures = conn.liveness.failures.get() + 1;
                conn.liveness.failures.set(failures);
                if failures >= LIVENESS_FAILURES {
                    conn.liveness.failures.set(0);
                    lost(
                        &core,
                        &host,
                        conn.generation,
                        CoreError::new(
                            "DAEMON_CONNECTION_LOST",
                            format!(
                                "Liveness check timed out ({}ms)",
                                LIVENESS_TIMEOUT.as_millis()
                            ),
                            true,
                        ),
                    );
                    return;
                }
            }
        }
        cadence.settled_at = Instant::now();
    }
}

/// Flutter `_lost`: the connection generation ended (or its attempt failed).
pub(crate) fn lost(core: &Rc<Core>, host: &Rc<Host>, generation: u64, error: CoreError) {
    let (conn, waiters, enabled) = {
        let mut link = host.link.borrow_mut();
        if link.generation != generation {
            return;
        }
        let conn = link.conn.take();
        if conn.is_none() && link.status != Status::Connecting {
            return;
        }
        link.socket_cancel.cancel();
        link.cancel_verification();
        link.rtt = None;
        link.generation = core.next_key();
        link.status = if link.enabled {
            Status::Error
        } else {
            Status::Disconnected
        };
        (conn, std::mem::take(&mut link.waiters), link.enabled)
    };
    directory::cancel_resync(host);
    if let Some(conn) = conn {
        conn.fail_all(&error);
        let client = conn.client.clone();
        tokio::task::spawn_local(async move { client.close().await });
    }
    requests::observations_lost(core, host, &error);
    *host.error.borrow_mut() = Some(error.clone());
    for waiter in waiters {
        let _ = waiter.send(Err(error.clone()));
    }
    core.emit(crate::CoreEvent::Disconnected {
        host_id: host.server_id(),
        error: Some(error.clone()),
    });
    let selector = host.selector.borrow().clone();
    if let Some(selector) = selector {
        selector.report_active_failure(&host.config_id(), &error);
    }
    if enabled && !error.is_terminal() && !core.closing.get() && core.contains(host) {
        schedule_reconnect(core, host);
    }
    core.touch();
}

fn schedule_reconnect(core: &Rc<Core>, host: &Rc<Host>) {
    if core.network_paused() {
        return;
    }
    let delay = {
        let mut link = host.link.borrow_mut();
        let delay = reconnect_delay(link.retry);
        link.retry += 1;
        delay
    };
    let task_core = core.clone();
    let task_host = host.clone();
    let handle = tokio::task::spawn_local(async move {
        tokio::time::sleep(delay).await;
        task_host.link.borrow_mut().reconnect = None;
        if !task_core.network_paused()
            && task_host.link.borrow().enabled
            && task_core.contains(&task_host)
        {
            start_attempt(&task_core, &task_host);
        }
    });
    let previous = host
        .link
        .borrow_mut()
        .reconnect
        .replace(handle.abort_handle());
    if let Some(previous) = previous {
        previous.abort();
    }
}

/// Flutter `close()`: an intentional end of the client; observations stay registered and are
/// restored by the next admitted connection.
pub(crate) fn close_link(core: &Rc<Core>, host: &Rc<Host>) {
    directory::cancel_resync(host);
    let (conn, waiters, was_active) = {
        let mut link = host.link.borrow_mut();
        link.socket_cancel.cancel();
        link.cancel_verification();
        link.resource_cancel.cancel();
        link.resource_cancel = core.cancel.child_token();
        link.resource_generation += 1;
        if let Some(timer) = link.reconnect.take() {
            timer.abort();
        }
        let was_active = link.conn.is_some() || link.status == Status::Connecting;
        link.generation = core.next_key();
        link.status = Status::Disconnected;
        link.rtt = None;
        (
            link.conn.take(),
            std::mem::take(&mut link.waiters),
            was_active,
        )
    };
    if let Some(selector) = host.selector.borrow().as_ref() {
        selector.connection_changed();
    }
    let error = CoreError::new("DAEMON_CONNECTION_LOST", "Client closed", true);
    if let Some(conn) = conn {
        conn.fail_all(&error);
        let client = conn.client.clone();
        tokio::task::spawn_local(async move { client.close().await });
    }
    requests::observations_lost(core, host, &error);
    for waiter in waiters {
        let _ = waiter.send(Err(error.clone()));
    }
    if was_active {
        core.emit(crate::CoreEvent::Disconnected {
            host_id: host.server_id(),
            error: None,
        });
    }
    core.touch();
}

/// Flutter `_detach`: releases the directory feeds and closes the host's client.
pub(crate) fn detach(core: &Rc<Core>, host: &Rc<Host>) {
    requests::release_internal(core, host);
    close_link(core, host);
}

/// Flutter `_attach` with a new client: reconnects are enabled again.
pub(crate) fn attach(core: &Rc<Core>, host: &Rc<Host>) {
    host.client_epoch.set(host.client_epoch.get() + 1);
    {
        let mut link = host.link.borrow_mut();
        link.enabled = true;
        link.retry = 0;
    }
    if host.origin.is_none() && host.selector.borrow().is_none() && !core.closing.get() {
        let selector = Selector::new(core, host);
        *host.selector.borrow_mut() = Some(selector.clone());
        selector.start();
    }
}

fn dispose_selector(host: &Rc<Host>) {
    if let Some(selector) = host.selector.borrow_mut().take() {
        selector.stop();
    }
}

/// Flutter `ensureConnected`: skips the reconnect backoff; `verify` pings a healthy-looking
/// connection because an OS suspension may have frozen the heartbeat.
fn ensure_connected(core: &Rc<Core>, host: &Rc<Host>, verify: bool) {
    let (status, enabled) = {
        let link = host.link.borrow();
        (link.status, link.enabled)
    };
    if !enabled || core.closing.get() {
        return;
    }
    match status {
        Status::Connected if verify => verify_connection(core, host),
        Status::Connected | Status::Connecting => {}
        Status::Error
            if host
                .error
                .borrow()
                .as_ref()
                .is_some_and(CoreError::is_terminal) => {}
        Status::Disconnected | Status::Error => start_attempt(core, host),
    }
}

fn verify_connection(core: &Rc<Core>, host: &Rc<Host>) {
    let Some(conn) = host.conn() else {
        return;
    };
    let mut link = host.link.borrow_mut();
    if link.verifying.is_some() {
        return;
    }
    let core = core.clone();
    let host = host.clone();
    let task = tokio::task::spawn_local(async move {
        // An envelope ping is written ahead of queued uploads; a session request would wait
        // behind them.
        let (reply, answered) = oneshot::channel();
        let pong = async {
            conn.control
                .send(Control::Ping(reply))
                .map_err(|_| connection_closed())?;
            answered.await.map_err(|_| connection_closed())
        };
        let result = while_heard(pong, || conn.liveness.progress()).await;
        if host.conn_generation() != Some(conn.generation) {
            return;
        }
        host.link.borrow_mut().verifying = None;
        if let Err(error) = result {
            lost(&core, &host, conn.generation, error);
            if !core.network_paused() {
                ensure_connected(&core, &host, false);
            }
        }
    });
    link.verifying = Some(task.abort_handle());
}

/// How long a verifying probe waits while no traffic moves in either direction.
const VERIFY_SILENCE: Duration = Duration::from_secs(3);

fn connection_closed() -> CoreError {
    CoreError::new("DAEMON_CONNECTION_LOST", "Daemon connection closed", true)
}

/// Waits for `reply`, failing only after VERIFY_SILENCE in which `heard` did not move. Traffic
/// that keeps moving proves the socket survived; the reply is just queued behind it, for
/// example behind a download or an upload over a slow link. Data the OS buffered before a
/// suspension moves at once, so a dead socket still fails one window later.
async fn while_heard<T>(
    reply: impl std::future::Future<Output = Result<T, CoreError>>,
    heard: impl Fn() -> u64,
) -> Result<T, CoreError> {
    tokio::pin!(reply);
    loop {
        let before = heard();
        match tokio::time::timeout(VERIFY_SILENCE, &mut reply).await {
            Ok(result) => return result,
            Err(_) if heard() != before => continue,
            Err(_) => {
                return Err(CoreError::new(
                    "DAEMON_REQUEST_TIMEOUT",
                    "Daemon request timed out",
                    true,
                ));
            }
        }
    }
}

pub(crate) fn set_app_visible(core: &Rc<Core>, visible: bool) {
    let changed = core.app_visible.send_if_modified(|current| {
        if *current == visible {
            return false;
        }
        *current = visible;
        true
    });
    if core.pause_background_network && !changed {
        return;
    }
    if !visible {
        for host in core.hosts.borrow().iter() {
            // A verification deadline and any queued pong predate the next wake.
            host.link.borrow_mut().cancel_verification();
            if core.network_paused() {
                if let Some(timer) = host.link.borrow_mut().reconnect.take() {
                    timer.abort();
                }
                if let Some(selector) = host.selector.borrow().as_ref() {
                    selector.pause();
                }
            }
        }
        return;
    }
    // Foreground verification also covers path changes queued while suspended.
    #[cfg(any(
        target_os = "android",
        target_os = "ios",
        all(test, not(target_arch = "wasm32"))
    ))]
    if let Some(timer) = core.network_change.borrow_mut().take() {
        timer.abort();
    }
    #[cfg(not(target_arch = "wasm32"))]
    super::tailnet::ensure(core);
    wake_network(core, true);
}

#[cfg(any(
    target_os = "android",
    target_os = "ios",
    all(test, not(target_arch = "wasm32"))
))]
pub(crate) fn network_changed(core: &Rc<Core>) {
    // Default-network handovers can deliver several consecutive OS callbacks.
    if let Some(timer) = core.network_change.borrow_mut().take() {
        timer.abort();
    }
    let task_core = core.clone();
    let task = tokio::task::spawn_local(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        task_core.network_change.borrow_mut().take();
        wake_network(&task_core, !task_core.network_paused());
    });
    *core.network_change.borrow_mut() = Some(task.abort_handle());
}

fn wake_network(core: &Rc<Core>, verify: bool) {
    if core.closing.get() {
        return;
    }
    for host in core.hosts.borrow().iter() {
        // A route change while hidden allows one immediate reconnect. If it
        // fails, the next attempt waits for another change or the foreground.
        ensure_connected(core, host, verify);
        if let Some(selector) = host.selector.borrow().as_ref() {
            if core.pause_background_network {
                selector.network_changed();
            } else {
                selector.connection_changed();
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Host management

#[cfg(not(target_arch = "wasm32"))]
fn new_host_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn add_to_core(core: &Rc<Core>, host: &Rc<Host>) {
    core.hosts.borrow_mut().push(host.clone());
    attach(core, host);
}

#[cfg(target_arch = "wasm32")]
pub(crate) async fn connect_host(core: &Rc<Core>, mut value: Value) {
    if value["connections"]
        .as_array()
        .is_some_and(|rows| !rows.is_empty())
    {
        core.error(
            None,
            CoreError::new(
                "BROWSER_UNSUPPORTED",
                "Additional host connections are not available in the browser",
                false,
            ),
        );
        return;
    }
    let mut config = if value["config"].is_object() {
        value["config"].take()
    } else {
        value
    };
    let resolved = match host_config::resolve(&config) {
        Ok(resolved) => resolved,
        Err(error) => {
            core.error(None, error);
            return;
        }
    };
    let host = core.hosts.borrow().first().cloned().expect("serving host");
    config["id"] = host.config.borrow()["id"].clone();
    config["endpoint"] = host_config::browser_endpoint()
        .expect("serving endpoint")
        .into();
    config["password"] = resolved.password.into();
    if !config["label"].is_string() {
        config["label"] = host.config.borrow()["label"].clone();
    }
    update_host(core, &host, config).await;
}

#[cfg(not(target_arch = "wasm32"))]
pub(crate) async fn connect_host(core: &Rc<Core>, value: Value) {
    let (config, extra, server_hint) = if value["config"].is_object() {
        (
            value["config"].clone(),
            value.get("connections"),
            value["serverId"].as_str().map(str::to_owned),
        )
    } else {
        (value, None, None)
    };
    if !storage::valid_config(&config) {
        core.error(
            None,
            crate::error::invalid_request("A host connection needs string id, label and endpoint"),
        );
        return;
    }
    if let Err(error) = host_config::resolve(&config) {
        core.error(None, error);
        return;
    }
    let config_id = config["id"].as_str().unwrap_or_default().to_owned();
    let existing = core
        .hosts
        .borrow()
        .iter()
        .find(|host| {
            host.connections
                .borrow()
                .iter()
                .any(|c| c["id"] == config_id.as_str())
        })
        .cloned();
    if let Some(host) = existing {
        update_host(core, &host, config).await;
        return;
    }
    let server_id = server_hint
        .or_else(|| config["expectedServerId"].as_str().map(str::to_owned))
        .unwrap_or_else(|| config_id.clone());
    let connections = storage::connections(&config, extra);
    let host = Host::new(core.next_key(), config, server_id, None, connections, None);
    add_to_core(core, &host);
    save(core).await;
    directory::refresh_host(core, &host);
}

/// Flutter `updateHost`.
async fn update_host(core: &Rc<Core>, host: &Rc<Host>, config: Value) {
    detach(core, host);
    dispose_selector(host);
    let credentials_changed = {
        let mut connections = host.connections.borrow_mut();
        match connections.iter().position(|c| c["id"] == config["id"]) {
            Some(index) => {
                let changed = connections[index]["password"] != config["password"];
                connections[index] = config.clone();
                changed
            }
            None => {
                connections.push(config.clone());
                false
            }
        }
    };
    *host.config.borrow_mut() = config;
    attach(core, host);
    let selector = host.selector.borrow().clone();
    if let Some(selector) = selector {
        selector.connections_changed(credentials_changed);
    }
    save(core).await;
    directory::refresh_host(core, host);
}

/// Closes a host's connection and stops reconnecting, keeping it saved.
pub(crate) async fn disconnect_host(core: &Rc<Core>, id: &str) {
    let Some(host) = core.host_for(id) else {
        core.error(Some(id), host_unknown(id));
        return;
    };
    host.link.borrow_mut().enabled = false;
    if let Some(selector) = host.selector.borrow().as_ref() {
        selector.pause();
    }
    close_link(core, &host);
    *host.error.borrow_mut() = None;
    core.touch();
}

#[cfg(not(target_arch = "wasm32"))]
/// Flutter `removeHost` (tab close guards are the shell's).
pub(crate) async fn remove_host(core: &Rc<Core>, id: &str) {
    let Some(host) = core.host_for(id) else {
        return;
    };
    if let Some(origin) = &host.origin {
        let route = format!("{origin}/{}", host.server_id());
        let mut store = core.store.borrow_mut();
        if !store.suppressed.contains(&route) {
            store.suppressed.push(route);
        }
    }
    if host.connections.borrow().iter().any(is_local_connection) {
        suppress_local_daemon(core);
    }
    core.hosts.borrow_mut().retain(|h| !Rc::ptr_eq(h, &host));
    host.link.borrow_mut().enabled = false;
    dispose_selector(&host);
    requests::release_host(core, &host);
    detach(core, &host);
    save(core).await;
    core.touch();
}

#[cfg(target_arch = "wasm32")]
pub(crate) async fn remove_host(core: &Rc<Core>, id: &str) {
    core.error(
        Some(id),
        CoreError::new(
            "BROWSER_UNSUPPORTED",
            "The serving daemon cannot be removed in the browser",
            false,
        ),
    );
}

#[cfg(target_arch = "wasm32")]
pub(crate) async fn remove_connection(core: &Rc<Core>, id: &str, _: &str) {
    remove_host(core, id).await;
}

#[cfg(not(target_arch = "wasm32"))]
/// Flutter `removeConnection`.
pub(crate) async fn remove_connection(core: &Rc<Core>, id: &str, connection_id: &str) {
    let Some(host) = core.host_for(id) else {
        return;
    };
    let Some(index) = host
        .connections
        .borrow()
        .iter()
        .position(|connection| connection["id"] == connection_id)
    else {
        // The selected row may already have been discarded during restore.
        return;
    };
    if host.connections.borrow().len() == 1 {
        remove_host(core, id).await;
        return;
    }
    if is_local_connection(&host.connections.borrow_mut().remove(index)) {
        suppress_local_daemon(core);
    }
    if host.config_id() == connection_id {
        let first = host.connections.borrow()[0].clone();
        update_host(core, &host, first).await;
    } else {
        let selector = host.selector.borrow().clone();
        if let Some(selector) = selector {
            selector.connections_changed(false);
        }
    }
    save(core).await;
}

/// Flutter `_activateConnection` (connection selector switch).
pub(crate) fn activate_connection(core: &Rc<Core>, host: &Rc<Host>, connection: Value) {
    if core.closing.get() || !core.contains(host) || host.selector.borrow().is_none() {
        return;
    }
    if host_config::uses_tailnet(&host.config.borrow()) != host_config::uses_tailnet(&connection) {
        return;
    }
    detach(core, host);
    *host.config.borrow_mut() = connection;
    attach(core, host);
    if let Some(selector) = host.selector.borrow().as_ref() {
        selector.connection_changed();
    }
    directory::refresh_host(core, host);
    store::schedule_save(core);
}

/// Merges a host that resolved to an already saved server (Flutter duplicate handling).
pub(crate) async fn merge_into(
    core: &Rc<Core>,
    host: &Rc<Host>,
    duplicate: &Rc<Host>,
    previous_id: &str,
) {
    {
        let connections = host.connections.borrow().clone();
        let mut target = duplicate.connections.borrow_mut();
        for config in connections {
            if !target.iter().any(|c| c["id"] == config["id"]) {
                target.push(config);
            }
        }
    }
    // Resolving an explicitly selected tailnet connection to a known server must not
    // silently adopt that server's existing normal route during duplicate coalescing.
    if host_config::uses_tailnet(&host.config.borrow())
        && !host_config::uses_tailnet(&duplicate.config.borrow())
    {
        detach(core, duplicate);
        dispose_selector(duplicate);
        *duplicate.config.borrow_mut() = host.config.borrow().clone();
        attach(core, duplicate);
    }
    core.hosts.borrow_mut().retain(|h| !Rc::ptr_eq(h, host));
    dispose_selector(host);
    requests::release_internal(core, host);
    // GUI observations follow the surviving host and restart on its connection.
    for observation in core.observations.borrow_mut().values_mut() {
        if observation.host_key == host.key {
            observation.reassign(duplicate.key);
        }
    }
    detach(core, host);
    let selector = duplicate.selector.borrow().clone();
    if let Some(selector) = selector {
        selector.connections_changed(false);
    }
    core.host_event(
        &duplicate.server_id(),
        json!({"type":"host.merged","payload":{"previousHostId":previous_id,"hostId":duplicate.server_id()}}),
    );
    save(core).await;
    if duplicate.conn().is_some() {
        requests::restore_observations(core, duplicate);
    }
    directory::refresh_host(core, duplicate);
    core.touch();
}

async fn save(core: &Rc<Core>) {
    if let Err(error) = store::save_now(core, None).await {
        core.store.borrow_mut().error = Some(error.clone());
        core.error(None, error);
    }
}

/// Flutter `refreshHosts`: hosts another window or process saved, then every host.
pub(crate) async fn refresh_hosts(core: &Rc<Core>) {
    #[cfg(not(target_arch = "wasm32"))]
    match store::shared_hosts(core).await {
        Ok(loaded) => {
            for row in loaded {
                let config_id = row.config["id"].as_str().unwrap_or_default().to_owned();
                if core.host_for(&config_id).is_some() || core.host_for(&row.server_id).is_some() {
                    continue;
                }
                let record = json!({
                    "serverId": row.server_id,
                    "originServerId": row.origin_server_id,
                    "config": row.config,
                    "connections": row.connections,
                });
                store::remember_saved_host(core, &config_id, record);
                let host = Host::new(
                    core.next_key(),
                    row.config,
                    row.server_id,
                    row.origin_server_id,
                    row.connections,
                    row.replica,
                );
                *host.error.borrow_mut() = row.replica_error;
                add_to_core(core, &host);
            }
        }
        Err(error) => {
            core.store.borrow_mut().error = Some(error.clone());
            core.error(None, error);
        }
    }
    let hosts: Vec<Rc<Host>> = core.hosts.borrow().clone();
    for host in hosts {
        host.enable();
        directory::refresh_host(core, &host);
    }
    core.touch();
}

#[cfg(not(target_arch = "wasm32"))]
/// Flutter `_discoverRoutes`: online connected hosts of an origin become routed hosts.
pub(crate) fn discover_routes(core: &Rc<Core>, origin: &Rc<Host>, directory: &Value) {
    if core.closing.get() || !core.contains(origin) {
        return;
    }
    let Some(rows) = directory["hosts"].as_array() else {
        return;
    };
    let origin_id = origin.server_id();
    for row in rows {
        let Some(id) = row["serverId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        else {
            continue;
        };
        let route = format!("{origin_id}/{id}");
        if core.host_for(&id).is_some()
            || row["enabled"] != true
            || row["status"] != "online"
            || core.store.borrow().suppressed.contains(&route)
            || !core.routing.borrow_mut().insert(route.clone())
        {
            continue;
        }
        let label = row["label"]
            .as_str()
            .filter(|l| !l.is_empty())
            .unwrap_or(&id)
            .to_owned();
        let config = json!({
            "id": format!("{}/{id}", origin.config_id()),
            "label": label,
            "endpoint": "ws://routed.invalid/ws",
            "expectedServerId": id,
        });
        let host = Host::new(
            core.next_key(),
            config.clone(),
            id.clone(),
            Some(origin_id.clone()),
            vec![config],
            None,
        );
        let core = core.clone();
        let origin = origin.clone();
        tokio::task::spawn_local(async move {
            attach(&core, &host);
            let result = connect(&core, &host).await;
            if result.is_ok() {
                match store::read_replica(&core, id.clone()).await {
                    Ok(Some(replica)) => host.dir.borrow_mut().apply_replica(replica),
                    Ok(None) => {}
                    Err(error) => core.error(Some(&id), error),
                }
            }
            if result.is_ok()
                && !core.closing.get()
                && core.contains(&origin)
                && core.host_for(&id).is_none()
            {
                core.hosts.borrow_mut().push(host.clone());
                directory::refresh_host(&core, &host);
                store::schedule_save(&core);
            } else {
                host.link.borrow_mut().enabled = false;
                close_link(&core, &host);
                if let Err(error) = result {
                    *origin.error.borrow_mut() = Some(error);
                }
            }
            core.routing.borrow_mut().remove(&route);
            core.touch();
        });
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn is_local_connection(config: &Value) -> bool {
    !host_config::uses_tailnet(config)
        && config["localCredentialPath"]
            .as_str()
            .is_some_and(|path| !path.is_empty())
}

#[cfg(not(target_arch = "wasm32"))]
fn daemon_home(core: &Core) -> Option<std::path::PathBuf> {
    core.config
        .daemon_home
        .clone()
        .or_else(|| {
            std::env::var_os("PSESS_HOME")
                .filter(|v| !v.is_empty())
                .map(Into::into)
        })
        .or_else(|| {
            // An isolated UI must never discover an unrelated installed daemon.
            if std::env::var_os("PSESS_GUI_STATE_DIR").is_some_and(|v| !v.is_empty()) {
                return None;
            }
            dirs::home_dir().map(|home| home.join(".psess"))
        })
}

#[cfg(not(target_arch = "wasm32"))]
fn local_daemon_route(home: &std::path::Path) -> String {
    format!("local-daemon:{}", home.display())
}

#[cfg(not(target_arch = "wasm32"))]
fn suppress_local_daemon(core: &Core) {
    if let Some(home) = daemon_home(core) {
        let route = local_daemon_route(&home);
        let mut store = core.store.borrow_mut();
        if !store.suppressed.contains(&route) {
            store.suppressed.push(route);
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
/// Discover the configured daemon home. A removal suppresses automatic
/// discovery, not auto-start; an explicit reconnect clears that preference.
pub(crate) async fn discover_local_daemon(core: &Rc<Core>, explicit: bool) {
    if cfg!(any(target_os = "android", target_os = "ios")) {
        return;
    }
    let Some(home) = daemon_home(core) else {
        return;
    };
    let route = local_daemon_route(&home);
    let suppressed = core.store.borrow().suppressed.contains(&route);
    if suppressed {
        if !explicit {
            return;
        }
        core.store
            .borrow_mut()
            .suppressed
            .retain(|key| key != &route);
        save(core).await;
    }
    let Ok(bytes) = tokio::fs::read(home.join("psess.pid")).await else {
        return;
    };
    let lock: Value = match serde_json::from_slice(&bytes) {
        Ok(lock) => lock,
        Err(error) => {
            core.error(
                None,
                CoreError::new(
                    "LOCAL_DAEMON_STATE",
                    format!("The local daemon state is unreadable: {error}"),
                    false,
                ),
            );
            return;
        }
    };
    let listen = lock["listen"].as_str().unwrap_or_default().to_owned();
    if listen.is_empty() || lock["pid"].as_f64().unwrap_or(0.0) <= 0.0 {
        return;
    }
    let Some(listening) = host_config::socket_identity(&listen) else {
        return;
    };
    let credential = home.join("local-credential");
    let credential_path = match tokio::fs::read_to_string(&credential).await {
        Ok(token) if host_config::valid_credential(token.trim()) => {
            Some(credential.to_string_lossy().into_owned())
        }
        _ => None,
    };
    let local = |c: &Value| {
        if host_config::uses_tailnet(c) {
            return false;
        }
        let endpoint = c["endpoint"].as_str().unwrap_or_default();
        endpoint == listen || host_config::socket_identity(endpoint).as_ref() == Some(&listening)
    };
    let server_id = lock["serverId"].as_str().unwrap_or_default().to_owned();
    let existing = core
        .hosts
        .borrow()
        .iter()
        .find(|host| {
            host.connections.borrow().iter().any(&local)
                || (!server_id.is_empty()
                    && (host.server_id() == server_id
                        || host
                            .connections
                            .borrow()
                            .iter()
                            .any(|c| c["expectedServerId"] == server_id.as_str())))
        })
        .cloned();
    if let Some(host) = existing {
        let mut changed = false;
        {
            let mut connections = host.connections.borrow_mut();
            if !connections.iter().any(&local) {
                let config = host.config.borrow();
                let mut connection =
                    json!({"id": new_host_id(), "label": config["label"], "endpoint": listen});
                if let Some(path) = &credential_path {
                    connection["localCredentialPath"] = path.clone().into();
                }
                if !server_id.is_empty() {
                    connection["expectedServerId"] = server_id.clone().into();
                }
                if config["color"].is_string() {
                    connection["color"] = config["color"].clone();
                }
                connections.push(connection);
                changed = true;
            } else if let Some(path) = &credential_path {
                for connection in connections.iter_mut() {
                    if connection["localCredentialPath"].is_null() && local(&*connection) {
                        connection["localCredentialPath"] = path.clone().into();
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            return;
        }
        let selected = {
            let config_id = host.config_id();
            host.connections
                .borrow()
                .iter()
                .find(|c| c["id"] == config_id.as_str())
                .cloned()
        };
        if let Some(selected) = selected
            && selected != *host.config.borrow()
        {
            detach(core, &host);
            *host.config.borrow_mut() = selected;
            attach(core, &host);
        }
        save(core).await;
        return;
    }
    // Original `upsertConnectionFromListen`: labelled with the advertised hostname.
    let hostname = lock["hostname"]
        .as_str()
        .unwrap_or_default()
        .trim()
        .to_owned();
    let mut config = json!({
        "id": new_host_id(),
        "label": if hostname.is_empty() { listen.clone() } else { hostname },
        "endpoint": listen,
    });
    if let Some(path) = credential_path {
        config["localCredentialPath"] = path.into();
    }
    if !server_id.is_empty() {
        config["expectedServerId"] = server_id.into();
    }
    let id = config["id"].as_str().unwrap_or_default().to_owned();
    let host = Host::new(
        core.next_key(),
        config.clone(),
        id,
        None,
        vec![config],
        None,
    );
    add_to_core(core, &host);
    save(core).await;
}

#[cfg(target_arch = "wasm32")]
async fn ensure_default_endpoint(core: &Rc<Core>) {
    if !core.hosts.borrow().is_empty() {
        return;
    }
    let endpoint = core
        .config
        .default_endpoint
        .as_deref()
        .expect("serving endpoint");
    let id = "browser-daemon";
    let config = json!({"id": id, "label": endpoint, "endpoint": endpoint});
    let host = Host::new(
        core.next_key(),
        config.clone(),
        id.into(),
        None,
        vec![config],
        None,
    );
    add_to_core(core, &host);
    save(core).await;
}

#[cfg(not(target_arch = "wasm32"))]
/// Adds `CoreConfig::default_endpoint` when no saved connection reaches it.
async fn ensure_default_endpoint(core: &Rc<Core>) {
    let Some(endpoint) = core
        .config
        .default_endpoint
        .clone()
        .filter(|e| !e.trim().is_empty())
    else {
        return;
    };
    let identity = host_config::socket_identity(&endpoint);
    let present = core.hosts.borrow().iter().any(|host| {
        host.connections.borrow().iter().any(|c| {
            let saved = c["endpoint"].as_str().unwrap_or_default();
            saved == endpoint
                || (identity.is_some() && host_config::socket_identity(saved) == identity)
        })
    });
    if present {
        return;
    }
    let id = new_host_id();
    let config = json!({"id": id, "label": endpoint, "endpoint": endpoint});
    if let Err(error) = host_config::resolve(&config) {
        core.error(None, error);
        return;
    }
    let host = Host::new(
        core.next_key(),
        config.clone(),
        id,
        None,
        vec![config],
        None,
    );
    add_to_core(core, &host);
    save(core).await;
}

/// Flutter `ConnectionDialog` test: a throwaway connection that must answer hello.
pub(crate) fn probe_host(core: &Rc<Core>, request_id: RequestId, config: Value) {
    let core = core.clone();
    tokio::task::spawn_local(async move {
        let result = async {
            if !config["endpoint"].is_string() {
                return Err(crate::error::invalid_request("A host connection needs an endpoint"));
            }
            let request = OpenRequest {
                client_id: core.client_id.borrow().clone(),
                expected_server_id: None,
                timeout: host_config::probe_connect_timeout(&config),
            };
            #[cfg(not(target_arch = "wasm32"))]
            let opened = {
                let (proxy, tailnet_cancel) = super::tailnet::route(&core, &config)?;
                tokio::select! { biased;
                    _ = tailnet_cancel.cancelled() => return Err(CoreError::new("TAILNET_CHANGED", "Embedded Tailscale configuration changed", false)),
                    result = connection::open_direct(&config, request, core.buffers.clone(), &tailnet_cancel, proxy) => result?,
                }
            };
            #[cfg(target_arch = "wasm32")]
            let opened = connection::open_direct(&config, request, core.buffers.clone(), &core.cancel).await?;
            let info = opened.client.server_info();
            let client = opened.client.clone();
            tokio::task::spawn_local(async move { client.close().await });
            Ok(info)
        }
        .await;
        core.respond("", &request_id, result);
    });
}

// ---------------------------------------------------------------------------------------------
// Startup and shutdown

/// Flutter `AppStore._initialize` + `refreshHosts`.
pub(crate) async fn initialize(core: &Rc<Core>) {
    let paths = core.store.borrow().paths.clone();
    let (mut loaded, prefs) = store::load(paths).await;
    let hosts = std::mem::take(&mut loaded.hosts);
    core.store.borrow_mut().apply_loaded(&mut loaded, prefs);
    #[cfg(not(target_arch = "wasm32"))]
    super::tailnet::initialize(core);
    let stored_id = core
        .store
        .borrow()
        .prefs
        .values
        .get("paseo.clientId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .map(str::to_owned);
    let client_id = match stored_id {
        Some(id) => id,
        None => {
            let id = ids::new_id();
            {
                let mut store = core.store.borrow_mut();
                store
                    .prefs
                    .values
                    .insert("paseo.clientId".into(), Value::String(id.clone()));
                store.bump_pref("paseo.clientId");
            }
            if let Err(error) = store::write_prefs(core).await {
                core.error(
                    None,
                    CoreError::new(
                        "STORAGE_CLIENT_ID",
                        format!("Unable to persist client identity: {}", error.message),
                        false,
                    ),
                );
            }
            id
        }
    };
    *core.client_id.borrow_mut() = client_id;
    #[cfg(target_arch = "wasm32")]
    let hosts = hosts
        .into_iter()
        .filter(|row| row.origin_server_id.is_none())
        .take(1)
        .map(|mut row| {
            row.connections = vec![row.config.clone()];
            row
        });
    for row in hosts {
        let host = Host::new(
            core.next_key(),
            row.config,
            row.server_id,
            row.origin_server_id,
            row.connections,
            row.replica,
        );
        *host.error.borrow_mut() = row.replica_error;
        add_to_core(core, &host);
    }
    core.initialized.set(true);
    let storage_error = core.store.borrow().error.clone();
    if let Some(error) = storage_error {
        core.error(None, error);
    }
    core.touch();
    #[cfg(not(target_arch = "wasm32"))]
    discover_local_daemon(core, false).await;
    ensure_default_endpoint(core).await;
    let hosts: Vec<Rc<Host>> = core.hosts.borrow().clone();
    for host in hosts {
        directory::refresh_host(core, &host);
    }
    core.touch();
}

/// Saves, then closes every connection. A daemon is never stopped.
pub(crate) async fn shutdown(core: &Rc<Core>) {
    #[cfg(target_arch = "wasm32")]
    save(core).await;
    #[cfg(not(target_arch = "wasm32"))]
    let _ = tokio::time::timeout(Duration::from_secs(2), save(core)).await;
    core.closing.set(true);
    let hosts: Vec<Rc<Host>> = core.hosts.borrow().clone();
    for host in &hosts {
        dispose_selector(host);
        host.link.borrow_mut().enabled = false;
        close_link(core, host);
    }
    // Give the spawned client closes a moment to send their close frames.
    #[cfg(not(target_arch = "wasm32"))]
    tokio::time::sleep(Duration::from_millis(100)).await;
    core.cancel.cancel();
}

#[cfg(all(test, not(target_arch = "wasm32")))]
pub(super) mod tests {
    use super::*;
    use psess_client::transport::HostFrame;
    use std::sync::Arc;
    use tokio::sync::mpsc;

    struct Peer {
        outbound: mpsc::Receiver<HostFrame>,
        inbound: mpsc::UnboundedSender<Inbound>,
        controls: mpsc::UnboundedReceiver<Control>,
    }

    async fn test_transport(core: &Rc<Core>, host: &Rc<Host>) -> (Opened, Peer) {
        use psess_client::{DaemonClient, IncomingFrame};
        let (outgoing, mut outbound) = mpsc::channel(16);
        let (inbound, incoming) = mpsc::channel(16);
        let info = json!({"type":"session","message":{"type":"status","payload":{
            "status":"server_info","protocolVersion":1,"serverId":host.server_id(),
            "features":{"ownedSubscriptions":true,"workspaceMultiplicity":true}
        }}});
        inbound.send(Ok(IncomingFrame::Json(info))).await.unwrap();
        let cancel = core.cancel.child_token();
        let stop = cancel.clone();
        let task = tokio::spawn(async move {
            stop.cancelled().await;
            drop(inbound);
        });
        let client = DaemonClient::from_transport(
            outgoing,
            incoming,
            cancel,
            task,
            "test-client",
            "test",
            Duration::from_secs(1),
        )
        .await
        .unwrap();
        assert!(matches!(outbound.recv().await, Some(HostFrame::Text(_))));
        let (tx, inbound) = mpsc::unbounded_channel();
        let (control, controls) = mpsc::unbounded_channel();
        let opened = Opened {
            client: Arc::new(client),
            inbound,
            control,
            liveness: Default::default(),
        };
        (
            opened,
            Peer {
                outbound,
                inbound: tx,
                controls,
            },
        )
    }

    pub(in crate::runtime) async fn test_connection(
        core: &Rc<Core>,
        host: &Rc<Host>,
    ) -> (Rc<Conn>, mpsc::Receiver<HostFrame>) {
        let (opened, peer) = test_transport(core, host).await;
        let mut link = host.link.borrow_mut();
        let conn = Conn::new(link.generation, &opened);
        link.conn = Some(conn.clone());
        link.status = Status::Connected;
        (conn, peer.outbound)
    }

    pub(in crate::runtime) async fn test_request(
        outbound: &mut mpsc::Receiver<HostFrame>,
    ) -> Value {
        let frame = tokio::time::timeout(Duration::from_secs(1), outbound.recv())
            .await
            .expect("request stalled");
        let Some(psess_client::transport::HostFrame::Text(text)) = frame else {
            panic!("expected a session request");
        };
        let mut wire: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(wire["type"], "session");
        wire["message"].take()
    }

    fn mobile_host() -> (tempfile::TempDir, Rc<Core>, Rc<Host>) {
        let dir = tempfile::tempdir().unwrap();
        let mut core = Core::new(
            crate::CoreConfig {
                state_dir: dir.path().to_owned(),
                daemon_home: None,
                default_endpoint: None,
                tailnet_key_store: None,
            },
            Arc::new(crate::events::EventQueue::new(Arc::new(|| {}))),
        );
        Rc::get_mut(&mut core).unwrap().pause_background_network = true;
        // An automatic dial after a partition will hit a missing parent, never a real network.
        let host = Host::new(
            core.next_key(),
            json!({"id":"host"}),
            "server".into(),
            Some("offline-parent".into()),
            vec![],
            None,
        );
        core.hosts.borrow_mut().push(host.clone());
        (dir, core, host)
    }

    fn admit_transport(core: &Rc<Core>, host: &Rc<Host>, opened: Opened) {
        let generation = {
            let mut link = host.link.borrow_mut();
            assert!(link.conn.is_none());
            link.socket_cancel = core.cancel.child_token();
            link.status = Status::Connecting;
            link.generation = core.next_key();
            link.generation
        };
        admit(core, host, opened, generation);
    }

    fn events(core: &Core) -> Vec<crate::CoreEvent> {
        let mut events = Vec::new();
        while core.queue.stage(&mut events).needs_wake() {}
        events
    }

    impl Peer {
        async fn ping(&mut self, within: Duration) -> oneshot::Sender<()> {
            let Some(Control::Ping(reply)) = tokio::time::timeout(within, self.controls.recv())
                .await
                .expect("no envelope ping")
            else {
                panic!("expected a ping");
            };
            reply
        }

        fn reply(&self, request: &Value, kind: &str, mut payload: Value) {
            payload["requestId"] = request["requestId"].clone();
            self.inbound
                .send(Inbound::Message(json!({"type":kind,"payload":payload})))
                .unwrap();
        }

        async fn hydrate(&mut self, timeline: bool) {
            let mut seen = std::collections::HashSet::new();
            for _ in 0..(4 + usize::from(timeline)) {
                let request = test_request(&mut self.outbound).await;
                let kind = request["type"].as_str().unwrap();
                assert!(seen.insert(kind.to_owned()), "duplicate feed: {kind}");
                let (response, snapshot) = match kind {
                    "session.events.set_subscription.request" => (
                        "session.events.set_subscription.response",
                        json!({"subscriptionId":"events"}),
                    ),
                    "project.list.request" => ("project.list.response", json!({"projects":[]})),
                    "fetch_workspaces_request" => (
                        "fetch_workspaces_response",
                        json!({"subscriptionId":"workspaces","entries":[],"pageInfo":{"hasMore":false}}),
                    ),
                    "fetch_agents_request" => (
                        "fetch_agents_response",
                        json!({"subscriptionId":"agents","entries":[],"pageInfo":{"hasMore":false}}),
                    ),
                    "agent.timeline.set_subscription.request" if timeline => {
                        assert_eq!(request["agentIds"], json!(["agent"]));
                        (
                            "agent.timeline.set_subscription.response",
                            json!({"subscriptionId":"chat"}),
                        )
                    }
                    _ => panic!("unexpected request on admission: {kind}"),
                };
                self.reply(&request, response, snapshot);
            }
            // Advance the paused clock past all ready read/settle tasks, not the next heartbeat.
            tokio::time::sleep(Duration::from_millis(1)).await;
            assert!(self.outbound.is_empty(), "unexpected replay or release");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn mobile_handovers_and_sleep_wake_verify_the_current_socket_once() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (_dir, core, host) = mobile_host();
                let (opened, mut peer) = test_transport(&core, &host).await;
                admit_transport(&core, &host, opened);
                peer.hydrate(false).await;
                let generation = host.generation();

                for _ in 0..30 {
                    // Lost, available and capabilities-changed notifications from one handover.
                    for _ in 0..3 {
                        network_changed(&core);
                    }
                    let reply = peer.ping(Duration::from_millis(300)).await;
                    reply.send(()).unwrap();
                    tokio::time::sleep(Duration::from_millis(1)).await;
                    assert!(peer.controls.is_empty());
                    assert_eq!(host.conn_generation(), Some(generation));
                }
                network_changed(&core);
                let stale = peer.ping(Duration::from_millis(300)).await;
                set_app_visible(&core, false);
                let keepalive = peer.ping(Duration::from_secs(31)).await;
                assert!(
                    stale.is_closed(),
                    "pre-sleep verification survived suspension"
                );
                network_changed(&core);
                set_app_visible(&core, true);
                set_app_visible(&core, true);
                peer.ping(Duration::from_millis(10)).await.send(()).unwrap();
                tokio::time::sleep(VERIFY_SILENCE).await;
                assert!(keepalive.is_closed());
                assert!(peer.controls.is_empty());
                assert!(peer.outbound.is_empty());
                assert_eq!(host.conn_generation(), Some(generation));

                // No EOF, no traffic: the wake probe alone must start an immediate reconnect.
                set_app_visible(&core, false);
                set_app_visible(&core, true);
                let silent = peer.ping(Duration::from_millis(10)).await;
                tokio::time::sleep(VERIFY_SILENCE + Duration::from_millis(1)).await;
                assert!(silent.is_closed());
                assert_eq!(
                    host.error.borrow().as_ref().unwrap().code,
                    "PARENT_CLIENT_CLOSED"
                );
                assert!(events(&core).iter().any(|event| matches!(
                    event, crate::CoreEvent::Disconnected { error: Some(error), .. }
                    if error.code == "DAEMON_REQUEST_TIMEOUT"
                )));
                let terminal = host.generation();
                network_changed(&core);
                tokio::time::sleep(Duration::from_secs(1)).await;
                assert_eq!(host.generation(), terminal);
                core.cancel.cancel();
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn mobile_background_coalesces_snapshots_without_holding_replies_or_resume() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (_dir, core, _) = mobile_host();
                core.hosts.borrow_mut().clear();
                core.touch();
                tokio::time::sleep(Duration::from_millis(1)).await;
                assert!(matches!(
                    events(&core).as_slice(),
                    [crate::CoreEvent::State { .. }]
                ));
                set_app_visible(&core, false);
                for i in 0..10 {
                    *core.client_id.borrow_mut() = i.to_string();
                    core.touch();
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                core.respond("host", "request", Ok(json!(true)));
                assert!(matches!(
                    events(&core).as_slice(),
                    [crate::CoreEvent::Response { result: Ok(value), .. }] if *value == true
                ));
                set_app_visible(&core, true);
                tokio::time::sleep(Duration::from_millis(1)).await;
                assert!(matches!(
                    events(&core).as_slice(),
                    [crate::CoreEvent::State { state }] if state["clientId"] == "9"
                ));
                tokio::time::sleep(Duration::from_secs(1)).await;
                assert!(events(&core).is_empty());
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn mobile_silent_partition_expires_after_two_heartbeats_and_sleeps_in_backoff() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (_dir, core, host) = mobile_host();
                let (opened, mut peer) = test_transport(&core, &host).await;
                admit_transport(&core, &host, opened);
                peer.hydrate(false).await;
                let first = peer.ping(Duration::from_secs(11)).await;
                let second = peer.ping(Duration::from_secs(26)).await;
                assert!(first.is_closed());
                assert_eq!(host.status(), Status::Connected);
                tokio::time::sleep(LIVENESS_TIMEOUT + Duration::from_millis(1)).await;
                assert!(second.is_closed());
                assert_eq!(host.status(), Status::Error);
                assert!(host.link.borrow().reconnect.is_some());
                set_app_visible(&core, false);
                let generation = host.generation();
                tokio::time::sleep(Duration::from_secs(600)).await;
                assert_eq!(host.generation(), generation);
                assert!(host.conn().is_none());
                assert!(core.observations.borrow().is_empty());
                core.cancel.cancel();
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn mobile_reconnect_replays_only_live_owners_and_rebuilds_each_directory_feed_once() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (_dir, core, host) = mobile_host();
                let (opened, mut peer) = test_transport(&core, &host).await;
                admit_transport(&core, &host, opened);
                requests::gui_observe(
                    &core,
                    host.server_id(),
                    "timeline".into(),
                    json!({"type":"agent.timeline.set_subscription.request","agentIds":["agent"]}),
                    "agent.timeline.set_subscription.response".into(),
                );
                peer.hydrate(true).await;
                assert!(events(&core).iter().any(|event| matches!(
                    event, crate::CoreEvent::Response { request_id, result: Ok(body), .. }
                    if request_id == "timeline" && body["subscriptionId"] == "chat"
                )));

                for _ in 0..30 {
                    let (opened, mut next) = test_transport(&core, &host).await;
                    let old = host.conn().unwrap();
                    set_app_visible(&core, false);
                    lost(&core, &host, old.generation, connection_closed());
                    admit_transport(&core, &host, opened);
                    set_app_visible(&core, true);
                    // A close and a server-info update queued by the retired socket arrive late.
                    lost(&core, &host, old.generation, connection_closed());
                    let _ = peer.inbound.send(Inbound::Message(json!({
                        "type":"status","payload":{"status":"server_info","serverId":"stale"}
                    })));
                    next.ping(Duration::from_millis(10)).await.send(()).unwrap();
                    next.hydrate(true).await;
                    let conn = host.conn().unwrap();
                    assert_eq!(conn.subscriptions.borrow().len(), 4);
                    assert_eq!(host.server_info.borrow()["serverId"], "server");
                    let restored = events(&core)
                        .into_iter()
                        .filter(|event| {
                            matches!(
                                event, crate::CoreEvent::HostEvent { event, .. }
                                if event["type"] == "subscription.restored"
                                    && event["payload"]["observationId"] == "timeline"
                            )
                        })
                        .count();
                    assert_eq!(restored, 1);
                    peer = next;
                }
                // Cancel a subscribe before its delayed acknowledgement, and the live chat.
                requests::gui_observe(
                    &core,
                    host.server_id(),
                    "pending".into(),
                    json!({"type":"fs.file.subscribe.request","path":"file"}),
                    "fs.file.subscribe.response".into(),
                );
                let pending = test_request(&mut peer.outbound).await;
                requests::cancel(&core, "pending");
                peer.reply(
                    &pending,
                    "fs.file.subscribe.response",
                    json!({"subscriptionId":"late"}),
                );
                requests::cancel(&core, "timeline");
                let mut releases = Vec::new();
                for _ in 0..2 {
                    let release = test_request(&mut peer.outbound).await;
                    assert_eq!(release["type"], "subscription.release.request");
                    releases.push(release["subscriptionId"].as_str().unwrap().to_owned());
                    peer.reply(&release, "subscription.release.response", json!({}));
                }
                releases.sort();
                assert_eq!(releases, ["chat", "late"]);
                let (opened, mut next) = test_transport(&core, &host).await;
                set_app_visible(&core, false);
                lost(&core, &host, host.generation(), connection_closed());
                admit_transport(&core, &host, opened);
                next.hydrate(false).await;
                assert_eq!(host.conn().unwrap().subscriptions.borrow().len(), 3);
                core.cancel.cancel();
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn mobile_restart_restores_the_reader_but_never_replays_submitted_or_blocked_sends() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (_dir, core, host) = mobile_host();
                let (opened, mut peer) = test_transport(&core, &host).await;
                let (replacement, mut next) = test_transport(&core, &host).await;
                admit_transport(&core, &host, opened);
                requests::gui_observe(
                    &core,
                    host.server_id(),
                    "timeline".into(),
                    json!({"type":"agent.timeline.set_subscription.request","agentIds":["agent"]}),
                    "agent.timeline.set_subscription.response".into(),
                );
                peer.hydrate(true).await;
                let old = host.conn().unwrap();
                let send = |id: &str| {
                    requests::gui_request(
                        &core,
                        host.server_id(),
                        id.into(),
                        json!({"type":"send_agent_message_request","agentId":"agent",
                            "messageId":id,"message":"prompt"}),
                        "send_agent_message_response".into(),
                        None,
                        None,
                    );
                };
                send("submitted");
                let prompt = test_request(&mut peer.outbound).await;
                assert_eq!(prompt["messageId"], "submitted");
                while peer.outbound.capacity() > 0 {
                    old.send(json!({"type":"file.upload.chunk"})).await.unwrap();
                }
                send("blocked");
                tokio::time::sleep(Duration::from_millis(1)).await;
                set_app_visible(&core, false);
                lost(&core, &host, old.generation, connection_closed());
                // Free the old writer before the asynchronous SDK close can run.
                while !peer.outbound.is_empty() {
                    assert_eq!(
                        test_request(&mut peer.outbound).await["type"],
                        "file.upload.chunk"
                    );
                }
                admit_transport(&core, &host, replacement);
                requests::handle_message(
                    &core,
                    &host,
                    &old,
                    json!({
                        "type":"send_agent_message_response",
                        "payload":{"requestId":prompt["requestId"],"accepted":true}
                    }),
                );
                next.hydrate(true).await;
                assert!(peer.outbound.is_empty());
                let received = events(&core);
                for (id, unknown) in [("submitted", true), ("blocked", false)] {
                    let mut replies = received.iter().filter_map(|event| match event {
                        crate::CoreEvent::Response {
                            request_id, result, ..
                        } if request_id == id => Some(result),
                        _ => None,
                    });
                    assert_eq!(
                        replies
                            .next()
                            .unwrap()
                            .as_ref()
                            .unwrap_err()
                            .outcome_unknown,
                        unknown
                    );
                    assert!(replies.next().is_none());
                }
                core.cancel.cancel();
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn mobile_replacement_during_hydration_retires_the_old_operation_and_baselines() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (_dir, core, host) = mobile_host();
                let (opened, mut peer) = test_transport(&core, &host).await;
                let (replacement, mut next) = test_transport(&core, &host).await;
                admit_transport(&core, &host, opened);
                let feed = test_request(&mut peer.outbound).await;
                peer.reply(&feed, "session.events.set_subscription.response", json!({"subscriptionId":"old-events"}));
                let mut project = None;
                for _ in 0..3 {
                    let request = test_request(&mut peer.outbound).await;
                    if request["type"] == "project.list.request" {
                        project = Some(request);
                    }
                }

                let (started, running) = oneshot::channel();
                let (finish, wait) = oneshot::channel();
                requests::gui_operation(
                    &core,
                    host.server_id(),
                    "old-operation".into(),
                    Box::new(move |_| Box::pin(async move {
                        started.send(()).unwrap();
                        wait.await?;
                        Ok(Value::Null)
                    })),
                );
                running.await.unwrap();
                // Correlate the old baseline, but replace its connection before the
                // hydration task gets to publish it.
                let old = host.conn().unwrap();
                requests::handle_message(&core, &host, &old, json!({
                    "type":"project.list.response",
                    "payload":{"requestId":project.unwrap()["requestId"],"projects":[{"projectId":"stale"}]}
                }));
                set_app_visible(&core, false);
                lost(&core, &host, old.generation, connection_closed());
                admit_transport(&core, &host, replacement);
                let first = test_request(&mut next.outbound).await;
                assert_eq!(first["type"], "session.events.set_subscription.request");
                assert!(host.dir.borrow().projects().is_empty());
                next.reply(&first, "session.events.set_subscription.response", json!({"subscriptionId":"fresh"}));
                let mut lists = std::collections::HashSet::new();
                for _ in 0..3 {
                    let request = test_request(&mut next.outbound).await;
                    assert!(lists.insert(request["type"].as_str().unwrap().to_owned()));
                }
                assert!(lists.contains("fetch_agents_request"));
                assert!(lists.contains("project.list.request"));
                assert!(lists.contains("fetch_workspaces_request"));
                assert!(next.outbound.is_empty());
                assert!(finish.send(()).is_err());
                assert!(events(&core).iter().any(|event| matches!(
                    event, crate::CoreEvent::Response { request_id, result: Err(error), .. }
                    if request_id == "old-operation" && error.code == "DAEMON_CONNECTION_LOST"
                        && error.outcome_unknown
                )));
                core.cancel.cancel();
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn direct_access_does_not_send_a_queued_password_to_a_replacement_connection() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (_dir, core, host) = mobile_host();
                let (opened, mut peer) = test_transport(&core, &host).await;
                admit_transport(&core, &host, opened);
                peer.hydrate(false).await;
                let old = host.generation();
                close_link(&core, &host);
                let (opened, mut next) = test_transport(&core, &host).await;
                admit_transport(&core, &host, opened);
                next.hydrate(false).await;
                requests::gui_request(
                    &core,
                    host.server_id(),
                    "change".into(),
                    json!({"type":"daemon.direct_access.set.request",
                        "change":{"mode":"unchanged","password":"test-only"}}),
                    "daemon.direct_access.set.response".into(),
                    Some(Duration::from_secs(1)),
                    Some(old),
                );
                assert!(events(&core).iter().any(|event| matches!(
                    event, crate::CoreEvent::Response { request_id, result: Err(error), .. }
                    if request_id == "change" && error.code == "DAEMON_NOT_CONNECTED"
                        && !error.outcome_unknown
                )));
                assert!(next.outbound.is_empty());
                core.cancel.cancel();
            })
            .await;
    }

    #[tokio::test(start_paused = true)]
    async fn mobile_cancellation_before_dispatch_and_explicit_disconnect_survive_network_wakes() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (_dir, core, host) = mobile_host();
                let (opened, mut peer) = test_transport(&core, &host).await;
                admit_transport(&core, &host, opened);
                peer.hydrate(false).await;
                requests::gui_request(
                    &core,
                    host.server_id(),
                    "mutation".into(),
                    json!({"type":"send_agent_message_request","agentId":"agent","message":"text"}),
                    "send_agent_message_response".into(),
                    None,
                    None,
                );
                let (ran, invoked) = oneshot::channel();
                requests::gui_operation(
                    &core,
                    host.server_id(),
                    "operation".into(),
                    Box::new(move |_| {
                        let _ = ran.send(());
                        Box::pin(async { Ok(Value::Null) })
                    }),
                );
                requests::cancel(&core, "mutation");
                requests::cancel(&core, "operation");
                tokio::time::sleep(Duration::from_millis(1)).await;
                assert!(invoked.await.is_err());
                assert!(peer.outbound.is_empty());
                let results = events(&core);
                for id in ["mutation", "operation"] {
                    assert!(results.iter().any(|event| matches!(
                        event, crate::CoreEvent::Response { request_id, result: Err(error), .. }
                        if request_id == id && error.code == "DAEMON_REQUEST_CANCELLED"
                            && !error.outcome_unknown
                    )));
                }
                // A blocked send is still cancellable: draining the upload queue later
                // must not submit an operation the user already cancelled.
                let conn = host.conn().unwrap();
                while peer.outbound.capacity() > 0 {
                    conn.send(json!({"type":"file.upload.chunk"}))
                        .await
                        .unwrap();
                }
                requests::gui_request(
                    &core,
                    host.server_id(),
                    "blocked".into(),
                    json!({"type":"send_agent_message_request","agentId":"agent","message":"late"}),
                    "send_agent_message_response".into(),
                    None,
                    None,
                );
                tokio::time::sleep(Duration::from_millis(1)).await;
                requests::cancel(&core, "blocked");
                tokio::time::sleep(Duration::from_millis(1)).await;
                assert!(events(&core).iter().any(|event| matches!(
                    event, crate::CoreEvent::Response { request_id, result: Err(error), .. }
                    if request_id == "blocked" && error.code == "DAEMON_REQUEST_CANCELLED"
                        && !error.outcome_unknown
                )));
                while !peer.outbound.is_empty() {
                    assert_eq!(
                        test_request(&mut peer.outbound).await["type"],
                        "file.upload.chunk"
                    );
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
                assert!(peer.outbound.is_empty());

                directory::schedule_resync(&core, &host);
                network_changed(&core);
                disconnect_host(&core, "server").await;
                let generation = host.generation();
                requests::gui_observe(
                    &core,
                    host.server_id(),
                    "offline".into(),
                    json!({"type":"fs.file.subscribe.request","path":"file"}),
                    "fs.file.subscribe.response".into(),
                );
                tokio::time::sleep(Duration::from_secs(1)).await;
                set_app_visible(&core, false);
                set_app_visible(&core, true);
                assert_eq!(host.status(), Status::Disconnected);
                assert_eq!(host.generation(), generation);
                assert!(core.observations.borrow().is_empty());
                assert!(events(&core).iter().any(|event| matches!(
                    event, crate::CoreEvent::Response { request_id, result: Err(error), .. }
                    if request_id == "offline" && error.code == "DAEMON_NOT_CONNECTED"
                )));
                core.cancel.cancel();
            })
            .await;
    }

    #[tokio::test]
    async fn stalled_route_does_not_delay_another_connected_host() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let core = Core::new(
                    crate::CoreConfig {
                        state_dir: dir.path().to_owned(),
                        daemon_home: None,
                        default_endpoint: None,
                        tailnet_key_store: None,
                    },
                    Arc::new(crate::events::EventQueue::new(Arc::new(|| {}))),
                );
                let config = json!({"id":"origin","endpoint":"localhost:6767","label":"origin"});
                let origin = Host::new(
                    core.next_key(),
                    config.clone(),
                    "origin".into(),
                    None,
                    vec![config],
                    None,
                );
                core.hosts.borrow_mut().push(origin.clone());
                let (conn, mut outbound) = test_connection(&core, &origin).await;
                discover_routes(
                    &core,
                    &origin,
                    &json!({"hosts":[
                        {"serverId":"slow","enabled":true,"status":"online"},
                        {"serverId":"ready","enabled":true,"status":"online"}
                    ]}),
                );
                let first = test_request(&mut outbound).await;
                let second = test_request(&mut outbound).await;
                assert_eq!(first["type"], "hosts.route.open.request");
                assert_eq!(second["type"], "hosts.route.open.request");
                let (slow, ready) = if first["serverId"] == "slow" {
                    (first, second)
                } else {
                    (second, first)
                };
                assert_eq!(slow["serverId"], "slow");
                assert_eq!(ready["serverId"], "ready");
                requests::handle_message(
                    &core,
                    &origin,
                    &conn,
                    json!({
                        "type":"hosts.route.open.response",
                        "payload":{"requestId":ready["requestId"],"routeId":"r"}
                    }),
                );
                let hello = test_request(&mut outbound).await;
                assert_eq!(hello["type"], "hosts.route.frame.request");
                assert_eq!(hello["routeId"], "r");
                let greeting = json!({"type":"session","message":{"type":"status","payload":{
                    "status":"server_info","protocolVersion":1,"serverId":"ready",
                    "features":{"ownedSubscriptions":true,"workspaceMultiplicity":true}
                }}});
                requests::handle_message(
                    &core,
                    &origin,
                    &conn,
                    json!({
                        "type":"hosts.route.frame",
                        "payload":{"subscriptionId":"r","data":greeting.to_string(),"binary":false}
                    }),
                );
                let feed = test_request(&mut outbound).await;
                let inner: Value = serde_json::from_str(feed["data"].as_str().unwrap()).unwrap();
                assert_eq!(
                    inner["message"]["type"],
                    "session.events.set_subscription.request"
                );
                assert_eq!(
                    core.host_for("ready").unwrap().origin.as_deref(),
                    Some("origin")
                );
                assert!(core.host_for("slow").is_none());
                core.cancel.cancel();
            })
            .await;
    }

    #[tokio::test]
    async fn permission_resolution_reaches_both_requester_and_chat() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let (_dir, core, host) = mobile_host();
                let (conn, mut outbound) = test_connection(&core, &host).await;
                let request = conn.request(
                    json!({"type":"agent_permission_response","requestId":"approval","agentId":"a"}),
                    "agent_permission_resolved",
                    Some(Duration::from_secs(1)),
                    None,
                    None,
                );
                let peer = async {
                    let sent = test_request(&mut outbound).await;
                    requests::handle_message(&core, &host, &conn, json!({
                        "type":"agent_permission_resolved",
                        "payload":{"agentId":"a","requestId":sent["requestId"],"decision":"allow"}
                    }));
                };
                let (response, ()) = tokio::join!(request, peer);
                let body = response.unwrap();
                assert_eq!(body["requestId"], "approval");
                assert_eq!(body["decision"], "allow");
                let events = events(&core);
                let mut resolutions = events.iter().filter_map(|event| match event {
                    crate::CoreEvent::HostEvent { event, .. }
                        if event["type"] == "agent_permission_resolved" => Some(&event["payload"]),
                    _ => None,
                });
                assert_eq!(resolutions.next(), Some(&body));
                assert!(resolutions.next().is_none());
                core.cancel.cancel();
            })
            .await;
    }

    #[tokio::test]
    async fn duplicate_request_id_on_another_host_preserves_original_response() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let notified = Arc::new(tokio::sync::Notify::new());
                let wake = notified.clone();
                let queue = Arc::new(crate::events::EventQueue::new(Arc::new(move || {
                    wake.notify_one();
                })));
                let core = Core::new(
                    crate::CoreConfig {
                        state_dir: dir.path().to_owned(),
                        daemon_home: None,
                        default_endpoint: None,
                        tailnet_key_store: None,
                    },
                    queue.clone(),
                );
                for id in ["first", "second"] {
                    let config = json!({"id":id});
                    core.hosts.borrow_mut().push(Host::new(
                        core.next_key(),
                        config.clone(),
                        id.into(),
                        None,
                        vec![config],
                        None,
                    ));
                }
                let host = core.host_for("first").unwrap();
                let (conn, mut outbound) = test_connection(&core, &host).await;
                let send = |host_id: &str| {
                    requests::gui_request(
                        &core,
                        host_id.into(),
                        "same".into(),
                        json!({"type":"project.list.request"}),
                        "project.list.response".into(),
                        Some(Duration::from_secs(1)),
                        None,
                    );
                };
                send("first");
                let request = test_request(&mut outbound).await;
                send("second");
                let mut events = Vec::new();
                while queue.stage(&mut events).needs_wake() {}
                assert!(events.iter().any(|event| matches!(
                    event, crate::CoreEvent::Error { host_id: Some(id), error }
                    if id == "second" && error.code == "INVALID_REQUEST"
                )));
                requests::handle_message(&core, &host, &conn, json!({
                    "type":"project.list.response",
                    "payload":{"requestId":request["requestId"],"projects":[{"projectId":"first-project"}]}
                }));
                tokio::time::timeout(Duration::from_secs(1), async {
                    loop {
                        while queue.stage(&mut events).needs_wake() {}
                        if events.iter().any(|event| matches!(
                            event, crate::CoreEvent::Response { host_id, request_id, result: Ok(body) }
                            if host_id == "first" && request_id == "same"
                                && body["projects"][0]["projectId"] == "first-project"
                        )) {
                            break;
                        }
                        notified.notified().await;
                    }
                })
                .await
                .expect("original request lost its response");
                core.cancel.cancel();
            })
            .await;
    }

    #[test]
    fn liveness_cadence_preserves_background_lease_and_resets_on_resume() {
        let start = Instant::now();
        let at = |seconds| start + Duration::from_secs(seconds);
        let mut cadence = LivenessCadence::new(true, start);
        assert_eq!(cadence.deadline(), at(10));
        cadence.sent_at = at(10);
        cadence.settled_at = at(12);
        assert_eq!(cadence.deadline(), at(22));

        cadence.set_visible(false, at(15));
        assert_eq!(cadence.deadline(), at(40));
        cadence.set_visible(false, at(25));
        assert_eq!(cadence.deadline(), at(40));
        cadence.sent_at = at(40);
        cadence.settled_at = at(50);
        assert_eq!(cadence.deadline(), at(70));

        cadence.set_visible(true, at(51));
        assert_eq!(cadence.deadline(), at(61));
        cadence.set_visible(true, at(55));
        assert_eq!(cadence.deadline(), at(61));
        assert_eq!(LivenessCadence::new(false, start).deadline(), at(30));
    }

    #[test]
    fn reconnect_backoff_is_exponential_and_capped() {
        assert_eq!(reconnect_delay(0), Duration::from_millis(1500));
        assert_eq!(reconnect_delay(1), Duration::from_millis(3000));
        assert_eq!(reconnect_delay(4), Duration::from_millis(24_000));
        assert_eq!(reconnect_delay(5), Duration::from_millis(30_000));
        assert_eq!(reconnect_delay(40), Duration::from_millis(30_000));
    }

    #[tokio::test(start_paused = true)]
    async fn verification_waits_while_frames_arrive_and_fails_after_silence() {
        // A download keeps frames arriving; the pong is queued behind 10 s of them.
        let heard = std::cell::Cell::new(0u64);
        let pong = async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok::<_, CoreError>(())
        };
        let download = async {
            loop {
                tokio::time::sleep(Duration::from_millis(500)).await;
                heard.set(heard.get() + 1);
            }
        };
        let started = tokio::time::Instant::now();
        tokio::select! {
            result = while_heard(pong, || heard.get()) => result.unwrap(),
            () = download => unreachable!(),
        }
        assert_eq!(started.elapsed(), Duration::from_secs(10));

        // A dead socket: nothing arrives.
        let started = tokio::time::Instant::now();
        let silent = while_heard(std::future::pending::<Result<(), CoreError>>(), || 0).await;
        assert_eq!(silent.unwrap_err().code, "DAEMON_REQUEST_TIMEOUT");
        assert_eq!(started.elapsed(), VERIFY_SILENCE);

        // Frames buffered before a suspension are read at once; then the socket is silent.
        let buffered = std::cell::Cell::new(0u64);
        let drain = async {
            tokio::time::sleep(Duration::from_millis(10)).await;
            buffered.set(7);
            std::future::pending::<()>().await
        };
        let started = tokio::time::Instant::now();
        let stale = tokio::select! {
            result = while_heard(std::future::pending::<Result<(), CoreError>>(), || buffered.get()) => result,
            () = drain => unreachable!(),
        };
        assert!(stale.is_err());
        assert_eq!(started.elapsed(), VERIFY_SILENCE * 2);
    }

    #[tokio::test]
    async fn mobile_reconnect_waits_in_background_but_network_changes_and_resume_wake_it() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let mut core = Core::new(
                    crate::CoreConfig {
                        state_dir: dir.path().to_owned(),
                        daemon_home: None,
                        default_endpoint: None,
                        tailnet_key_store: None,
                    },
                    std::sync::Arc::new(crate::events::EventQueue::new(std::sync::Arc::new(|| {}))),
                );
                Rc::get_mut(&mut core).unwrap().pause_background_network = true;
                let host = Host::new(1, json!({"id":"host"}), "server".into(), None, vec![], None);
                core.hosts.borrow_mut().push(host.clone());
                schedule_reconnect(&core, &host);
                assert!(host.link.borrow().reconnect.is_some());

                set_app_visible(&core, false);
                assert!(host.link.borrow().reconnect.is_none());
                schedule_reconnect(&core, &host);
                assert!(host.link.borrow().reconnect.is_none());
                assert_eq!(host.link.borrow().retry, 1);

                wake_network(&core, false);
                assert_eq!(host.status(), Status::Connecting);
                let generation = host.link.borrow().generation;
                lost(
                    &core,
                    &host,
                    generation,
                    CoreError::new("DAEMON_CONNECTION_LOST", "Unreachable", true),
                );
                assert_eq!(host.status(), Status::Error);
                assert!(host.link.borrow().reconnect.is_none());

                set_app_visible(&core, true);
                assert_eq!(host.status(), Status::Connecting);
                assert!(host.link.borrow().generation > generation);
            })
            .await;
    }

    #[tokio::test]
    async fn discarded_connection_cannot_replace_or_remove_the_direct_host() {
        let (_dir, core, _) = mobile_host();
        let direct = json!({"id":"active","label":"Box","endpoint":"wss://box.test/ws"});
        let stale = json!({"id":"old","label":"Old","endpoint":"ws://host/ws?role=server"});
        let connections = storage::connections(&direct, Some(&json!([direct, stale])));
        let host = Host::new(
            core.next_key(),
            direct.clone(),
            "box".into(),
            None,
            connections,
            None,
        );
        core.hosts.borrow_mut().push(host.clone());

        remove_connection(&core, "box", "old").await;
        assert!(core.contains(&host));
        connect_host(
            &core,
            json!({
                "config": {"id":"active","label":"Old","endpoint":"ws://host/ws#offer=old"},
                "connections": [direct]
            }),
        )
        .await;
        assert_eq!(*host.config.borrow(), direct);
        assert_eq!(*host.connections.borrow(), [direct]);
    }

    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    #[tokio::test]
    async fn local_daemon_removal_persists_without_touching_the_daemon() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let home = dir.path().join("daemon");
                let pid_file = home.join("psess.pid");
                let pid = json!({
                    "pid": std::process::id(),
                    "listen": "127.0.0.1:9",
                    "serverId": "local-test",
                });
                tokio::fs::create_dir(&home).await.unwrap();
                tokio::fs::write(&pid_file, pid.to_string()).await.unwrap();
                tokio::fs::write(home.join("local-credential"), "a".repeat(43))
                    .await
                    .unwrap();
                let open = || {
                    Core::new(
                        crate::CoreConfig {
                            state_dir: dir.path().join("settings"),
                            daemon_home: Some(home.clone()),
                            default_endpoint: None,
                            tailnet_key_store: None,
                        },
                        std::sync::Arc::new(crate::events::EventQueue::new(std::sync::Arc::new(
                            || {},
                        ))),
                    )
                };
                let restore = async |core: &Rc<Core>| {
                    // Exercise host storage without opening any sockets.
                    core.closing.set(true);
                    let paths = core.store.borrow().paths.clone();
                    let (mut loaded, prefs) = store::load(paths).await;
                    core.store.borrow_mut().apply_loaded(&mut loaded, prefs);
                };
                let core = open();
                restore(&core).await;
                discover_local_daemon(&core, false).await;
                let id = core.hosts.borrow()[0].server_id();
                remove_host(&core, &id).await;
                assert!(core.hosts.borrow().is_empty());
                assert_eq!(
                    tokio::fs::read_to_string(&pid_file).await.unwrap(),
                    pid.to_string()
                );
                drop(core);

                let reopened = open();
                restore(&reopened).await;
                assert_eq!(
                    reopened.store.borrow().suppressed,
                    [local_daemon_route(&home)]
                );
                discover_local_daemon(&reopened, false).await;
                assert!(reopened.hosts.borrow().is_empty());
                discover_local_daemon(&reopened, true).await;
                assert_eq!(reopened.hosts.borrow().len(), 1);
                assert!(reopened.store.borrow().suppressed.is_empty());
            })
            .await;
    }

    #[tokio::test]
    async fn tailnet_duplicate_merge_preserves_selected_network_authority() {
        tokio::task::LocalSet::new()
            .run_until(async {
                let dir = tempfile::tempdir().unwrap();
                let core = Core::new(
                    crate::CoreConfig {
                        state_dir: dir.path().to_owned(),
                        daemon_home: None,
                        default_endpoint: None,
                        tailnet_key_store: None,
                    },
                    std::sync::Arc::new(crate::events::EventQueue::new(std::sync::Arc::new(|| {}))),
                );
                // Exercise merge ownership without starting unrelated directory hydration.
                core.closing.set(true);
                let tailnet =
                    json!({"id":"tail","endpoint":"ws://peer:6767/ws","networkMode":"tailnet"});
                let normal = json!({"id":"normal","endpoint":"ws://peer:6767/ws"});
                let incoming = Host::new(
                    1,
                    tailnet.clone(),
                    "server".into(),
                    None,
                    vec![tailnet],
                    None,
                );
                let existing =
                    Host::new(2, normal.clone(), "server".into(), None, vec![normal], None);
                let normal_socket = existing.resource_cancellation();
                core.hosts
                    .borrow_mut()
                    .extend([incoming.clone(), existing.clone()]);
                merge_into(&core, &incoming, &existing, "incoming").await;
                assert!(host_config::uses_tailnet(&existing.config.borrow()));
                assert!(normal_socket.is_cancelled());
                assert_eq!(core.hosts.borrow().len(), 1);
                assert_eq!(existing.connections.borrow().len(), 2);
            })
            .await;
    }
}
