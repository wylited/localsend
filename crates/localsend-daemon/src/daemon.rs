//! The long-running node, pending-request queue, outgoing transfers and
//! shutdown coordination.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    io,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use localsend_core::{
    Accept, FileMetadata, IncomingPolicy, IncomingRequest, Node, NodeConfig, Peer, Pin,
    RunningNode, ServerEvent, SessionEndReason, Target, TransferEvent, TransferHandle, Trust,
    node::collect_files,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, RwLock, broadcast, mpsc, watch};
use uuid::Uuid;

use crate::{ipc::Command, paths::Paths};

/// Maximum number of incoming requests held for a decision.
pub const MAX_PENDING: usize = 32;
/// Maximum number of outgoing transfer handles retained for cancellation.
const MAX_OUTGOING: usize = 64;
const EVENT_CAPACITY: usize = 256;
/// Slightly before the core's 60 s decision window so the control plane does
/// not advertise requests the core has already abandoned.
const DECISION_TIMEOUT: Duration = Duration::from_secs(55);

/// Options for a foreground daemon run.
#[derive(Debug, Clone)]
pub struct RunOptions {
    /// Device name advertised to peers.
    pub alias: String,
    /// TCP port; `0` asks the OS for an ephemeral port.
    pub port: u16,
    /// Receive directory.
    pub download_dir: PathBuf,
    /// Optional receive PIN.
    pub pin: Option<Pin>,
    /// Accept incoming requests without waiting for `accept`.
    pub auto_accept: bool,
    /// Enable multicast/HTTP discovery.
    pub discovery: bool,
}

/// Startup failures that change the CLI exit path.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Filesystem or socket failure.
    #[error("{0}")]
    Io(#[from] io::Error),
    /// Protocol engine failure.
    #[error("{0}")]
    Core(#[from] localsend_core::Error),
    /// Another daemon already owns the socket.
    #[error("another daemon is already listening on {0}")]
    AlreadyRunning(String),
    /// Invalid configuration assembled by the CLI.
    #[error("{0}")]
    Config(String),
}

/// Run the daemon until `stop`, Ctrl+C or SIGTERM.
pub async fn run(options: RunOptions, paths: Paths) -> Result<(), Error> {
    let listener = match crate::ipc::bind(&paths).await {
        Ok(listener) => listener,
        Err(error) if error.kind() == io::ErrorKind::AddrInUse => {
            return Err(Error::AlreadyRunning(paths.socket.display().to_string()));
        }
        Err(error) => return Err(Error::Io(error)),
    };

    let outcome = run_bound(listener, options, &paths).await;
    crate::ipc::cleanup(&paths).await;
    outcome
}

async fn run_bound(
    listener: crate::ipc::Listener,
    options: RunOptions,
    paths: &Paths,
) -> Result<(), Error> {
    let auto_accept = options.auto_accept;
    let config = build_config(options, paths);
    let daemon = Daemon::start(config, paths.socket.clone(), auto_accept).await?;

    if let Err(error) = crate::ipc::write_pid(paths).await {
        daemon.shutdown().await;
        return Err(Error::Io(error));
    }

    let server = tokio::spawn(crate::ipc::serve(listener, daemon.clone()));
    tracing::info!(
        pid = std::process::id(),
        port = daemon.port().await.unwrap_or_default(),
        socket = %paths.socket.display(),
        "localsend daemon started"
    );

    tokio::select! {
        _ = daemon.stopped() => tracing::info!("stop requested over IPC"),
        _ = shutdown_signal() => tracing::info!("shutdown signal received"),
    }

    daemon.shutdown().await;
    server.abort();
    Ok(())
}

fn build_config(options: RunOptions, paths: &Paths) -> NodeConfig {
    let mut config = NodeConfig::new(
        options.alias,
        options.download_dir,
        crate::paths::default_data_dir(),
    );
    config.port = options.port;
    config.pin = options.pin;
    config.incoming_policy = IncomingPolicy::Queue;
    config.discovery = options.discovery;
    tracing::debug!(socket = %paths.socket.display(), "using control socket");
    config
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminate = match signal(SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(error) => {
                tracing::warn!(%error, "cannot install SIGTERM handler");
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = terminate.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// A running node plus the state the IPC layer needs.
pub struct Daemon {
    node: RwLock<Option<RunningNode>>,
    pending: Mutex<PendingMap<Pending>>,
    outgoing: Mutex<HashMap<String, TransferHandle>>,
    events: broadcast::Sender<Value>,
    shared: AtomicUsize,
    socket: PathBuf,
    auto_accept: bool,
    stop: watch::Sender<bool>,
}

impl Daemon {
    /// Start the node and its incoming/event pumps.
    pub async fn start(
        config: NodeConfig,
        socket: PathBuf,
        auto_accept: bool,
    ) -> Result<Arc<Self>, Error> {
        let mut node = Node::new(config)?.start().await?;
        let incoming = node
            .take_incoming()
            .ok_or_else(|| Error::Config("incoming request channel already taken".into()))?;
        let server_events = node.subscribe();
        let (events, _) = broadcast::channel(EVENT_CAPACITY);

        let (stop_tx, _) = watch::channel(false);
        let daemon = Arc::new(Self {
            node: RwLock::new(Some(node)),
            pending: Mutex::new(PendingMap::new(MAX_PENDING)),
            outgoing: Mutex::new(HashMap::new()),
            events,
            shared: AtomicUsize::new(0),
            socket,
            auto_accept,
            stop: stop_tx,
        });

        tokio::spawn(incoming_loop(daemon.clone(), incoming));
        tokio::spawn(event_loop(daemon.clone(), server_events));
        Ok(daemon)
    }

    /// Bound transfer port.
    pub async fn port(&self) -> Option<u16> {
        self.node.read().await.as_ref().map(RunningNode::port)
    }

    /// Execute one IPC command.
    pub async fn handle(&self, cmd: Command) -> Result<Value, String> {
        match cmd {
            Command::Status => Ok(self.status().await),
            Command::Devices => self.devices().await,
            Command::Pending => Ok(self.pending_json().await),
            Command::Accept {
                session,
                all,
                files,
            } => self.accept(&session, all || files.is_empty(), &files).await,
            Command::Reject { session } => self.reject(&session).await,
            Command::Send { target, paths, pin } => self.send(&target, paths, pin).await,
            Command::Cancel { session } => self.cancel(&session).await,
            Command::Share { paths } => self.share(paths).await,
            Command::Pin { value } => self.set_pin(value).await,
            Command::Stop => Ok(json!({"stopped": true})),
            Command::Subscribe => Err("subscribe is streamed by the connection loop".to_owned()),
        }
    }

    /// Subscribe to JSON events forwarded from the receiver.
    pub fn subscribe_events(&self) -> broadcast::Receiver<Value> {
        self.events.subscribe()
    }

    /// Ask the run loop to shut down.
    pub fn request_stop(&self) {
        self.stop.send_replace(true);
    }

    /// Resolve when `request_stop` has been called.
    pub async fn stopped(&self) {
        let mut stop = self.stop.subscribe();
        if *stop.borrow_and_update() {
            return;
        }
        let _ = stop.changed().await;
    }

    /// Reject queued requests, cancel outgoing transfers and stop the node.
    pub async fn shutdown(&self) {
        let pending: Vec<Pending> = {
            let mut queue = self.pending.lock().await;
            queue.drain()
        };
        for request in pending {
            request.request.reject();
        }

        let outgoing: Vec<TransferHandle> = {
            let mut transfers = self.outgoing.lock().await;
            transfers.drain().map(|(_, handle)| handle).collect()
        };
        for handle in outgoing {
            handle.cancel();
        }

        if let Some(node) = self.node.write().await.take() {
            node.shutdown().await;
        }
        tracing::info!("localsend daemon stopped");
    }

    async fn status(&self) -> Value {
        let control = self.node.read().await;
        let Some(node) = control.as_ref() else {
            return json!({
                "running": false,
                "pid": std::process::id(),
                "socket": self.socket.display().to_string(),
            });
        };
        let alias = node.device().alias.clone();
        let fingerprint = node.fingerprint().to_owned();
        let port = node.port();
        drop(control);

        self.prune_expired().await;
        let pending = self.pending.lock().await.len();
        json!({
            "pid": std::process::id(),
            "alias": alias,
            "fingerprint": fingerprint,
            "port": port,
            "socket": self.socket.display().to_string(),
            "pending": pending,
            "shared": self.shared.load(Ordering::Relaxed),
        })
    }

    async fn devices(&self) -> Result<Value, String> {
        let store = self.node.read().await.as_ref().map(RunningNode::peers);
        let Some(store) = store else {
            return Err("daemon is shutting down".to_owned());
        };
        let peers = store.snapshot().await;
        Ok(Value::Array(
            peers
                .iter()
                .map(|peer| {
                    json!({
                        "id": peer.id,
                        "alias": peer.alias,
                        "addr": peer.addr.to_string(),
                        "protocol": peer.protocol,
                        "verified": peer.verified,
                        "last_seen_secs": peer.last_seen.elapsed().as_secs(),
                        "device": peer.device,
                    })
                })
                .collect(),
        ))
    }

    async fn pending_json(&self) -> Value {
        self.prune_expired().await;
        let queue = self.pending.lock().await;
        Value::Array(
            queue
                .values()
                .map(|pending| pending.info.to_json())
                .collect(),
        )
    }

    async fn accept(
        &self,
        session: &str,
        all: bool,
        requested: &[String],
    ) -> Result<Value, String> {
        self.prune_expired().await;
        let accept = {
            let queue = self.pending.lock().await;
            let pending = queue
                .values()
                .find(|pending| pending.info.session == session)
                .ok_or_else(|| format!("unknown pending session {session}"))?;
            select_files(&pending.request.files, all, requested)?
        };
        let pending = self
            .pending
            .lock()
            .await
            .remove(session)
            .ok_or_else(|| format!("unknown pending session {session}"))?;
        let accepted = match &accept {
            Accept::All => pending.request.files.len(),
            Accept::Select(ids) => ids.len(),
        };
        pending
            .request
            .accept(accept)
            .map_err(|error| format!("could not accept session {session}: {error}"))?;
        tracing::info!(session, files = accepted, "accepted incoming transfer");
        Ok(json!({"session": session, "accepted": accepted}))
    }

    async fn reject(&self, session: &str) -> Result<Value, String> {
        let pending = self
            .pending
            .lock()
            .await
            .remove(session)
            .ok_or_else(|| format!("unknown pending session {session}"))?;
        pending.request.reject();
        tracing::info!(session, "rejected incoming transfer");
        Ok(json!({"session": session, "rejected": true}))
    }

    async fn send(
        &self,
        target: &str,
        paths: Vec<PathBuf>,
        pin: Option<String>,
    ) -> Result<Value, String> {
        if paths.is_empty() {
            return Err("no paths to send".to_owned());
        }

        let handle = {
            let control = self.node.read().await;
            let node = control
                .as_ref()
                .ok_or_else(|| "daemon is shutting down".to_owned())?;
            let (destination, trust) = resolve_target(node, target).await?;
            let mut builder = node.send(destination).trust(trust);
            if let Some(pin) = pin {
                builder = builder.pin(pin);
            }
            tokio::select! {
                result = builder.files(paths) => {
                    result.map_err(|error| format!("send failed: {error}"))?
                }
                _ = self.stopped() => {
                    return Err("daemon is shutting down".to_owned());
                }
            }
        };

        let session = handle.session_id().to_owned();
        let mut progress = handle.progress();
        let mut transfer_events = handle.subscribe();
        let watched_session = session.clone();
        let bus = self.events.clone();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = progress.changed() => {
                        if changed.is_err() || progress.borrow().done {
                            break;
                        }
                    }
                    event = transfer_events.recv() => match event {
                        Ok(TransferEvent::Finished { session_id }) => {
                            let _ = bus.send(json!({
                                "event": "send_finished",
                                "session": session_id,
                            }));
                            tracing::info!(session = %watched_session, "outgoing transfer finished");
                            break;
                        }
                        Ok(TransferEvent::Failed { session_id, error }) => {
                            let _ = bus.send(json!({
                                "event": "send_failed",
                                "session": session_id,
                                "error": sanitize_control(&error),
                            }));
                            tracing::warn!(
                                session = %watched_session,
                                error = %sanitize_control(&error),
                                "outgoing transfer failed"
                            );
                            break;
                        }
                        Ok(TransferEvent::Progress { .. }) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => break,
                    },
                }
            }
        });

        {
            let mut transfers = self.outgoing.lock().await;
            transfers.retain(|_, handle| !handle.progress().borrow().done);
            if transfers.len() >= MAX_OUTGOING
                && let Some(stale) = transfers.keys().next().cloned()
                && let Some(handle) = transfers.remove(&stale)
            {
                handle.cancel();
            }
            transfers.insert(session.clone(), handle);
        }

        tracing::info!(session = %session, target, "started outgoing transfer");
        Ok(json!({"session": session}))
    }

    async fn cancel(&self, session: &str) -> Result<Value, String> {
        let handle = self
            .outgoing
            .lock()
            .await
            .remove(session)
            .ok_or_else(|| format!("unknown outgoing session {session}"))?;
        handle.cancel();
        tracing::info!(session, "cancelled outgoing transfer");
        Ok(json!({"session": session, "cancelled": true}))
    }

    async fn share(&self, paths: Vec<PathBuf>) -> Result<Value, String> {
        if paths.is_empty() {
            return Err("no paths to share".to_owned());
        }
        let count = collect_files(&paths)
            .map_err(|error| format!("cannot share paths: {error}"))?
            .len();
        {
            let control = self.node.read().await;
            let node = control
                .as_ref()
                .ok_or_else(|| "daemon is shutting down".to_owned())?;
            node.share(paths)
                .await
                .map_err(|error| format!("share failed: {error}"))?;
        }
        self.shared.store(count, Ordering::Relaxed);
        tracing::info!(files = count, "sharing files for download");
        Ok(json!({"files": count}))
    }

    async fn set_pin(&self, value: Option<String>) -> Result<Value, String> {
        let pin = match value {
            Some(value) => Some(Pin::new(value).map_err(|error| error.to_string())?),
            None => None,
        };
        let set = pin.is_some();
        {
            let control = self.node.read().await;
            let node = control
                .as_ref()
                .ok_or_else(|| "daemon is shutting down".to_owned())?;
            node.set_pin(pin).await;
        }
        tracing::info!(set, "receive PIN updated");
        Ok(json!({"set": set}))
    }

    async fn enqueue(&self, request: IncomingRequest) {
        self.prune_expired().await;
        let session = Uuid::new_v4().to_string();
        let info = PendingInfo::new(session.clone(), &request);
        tracing::info!(
            session = %session,
            sender = %info.sender_alias,
            files = info.files.len(),
            bytes = info.total_size,
            "incoming transfer request"
        );

        if self.auto_accept {
            let files = info.files.len();
            match request.accept(Accept::All) {
                Ok(()) => {
                    tracing::info!(session = %session, files, "auto-accepted incoming transfer");
                    let _ = self.events.send(json!({
                        "event": "incoming",
                        "session": session,
                        "sender": info.sender_alias,
                        "files": files,
                        "bytes": info.total_size,
                        "accepted": true,
                    }));
                }
                Err(error) => {
                    tracing::warn!(session = %session, %error, "could not auto-accept transfer");
                }
            }
            return;
        }

        let (pending_count, evicted) = {
            let mut queue = self.pending.lock().await;
            let evicted = queue.insert(
                session.clone(),
                Pending {
                    info: info.clone(),
                    request,
                    deadline: Instant::now() + DECISION_TIMEOUT,
                },
            );
            (queue.len(), evicted)
        };

        if let Some((old_session, old)) = evicted {
            tracing::warn!(
                session = %old_session,
                "pending queue full; rejecting the oldest request"
            );
            old.request.reject();
        }

        let _ = self.events.send(json!({
            "event": "incoming",
            "session": session,
            "sender": info.sender_alias,
            "files": info.files.len(),
            "bytes": info.total_size,
            "accepted": false,
            "pending": pending_count,
        }));
    }
}

async fn incoming_loop(daemon: Arc<Daemon>, mut incoming: mpsc::Receiver<IncomingRequest>) {
    while let Some(request) = incoming.recv().await {
        daemon.enqueue(request).await;
    }
}

async fn event_loop(daemon: Arc<Daemon>, mut events: broadcast::Receiver<ServerEvent>) {
    loop {
        match events.recv().await {
            Ok(event) => {
                let value = event_json(&event);
                if matches!(event, ServerEvent::Progress { .. }) {
                    tracing::trace!(event = %value, "server event");
                } else {
                    tracing::info!(event = %value, "server event");
                }
                let _ = daemon.events.send(value);
            }
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                tracing::warn!(skipped, "dropped server events");
            }
            Err(broadcast::error::RecvError::Closed) => break,
        }
    }
}

impl Daemon {
    async fn prune_expired(&self) {
        let mut queue = self.pending.lock().await;
        let now = Instant::now();
        let expired: Vec<String> = queue
            .values()
            .filter(|pending| pending.deadline <= now)
            .map(|pending| pending.info.session.clone())
            .collect();
        for session in expired {
            if let Some(pending) = queue.remove(&session) {
                pending.request.reject();
                tracing::info!(session = %session, "incoming request expired");
            }
        }
    }
}

/// Remove terminal control characters from peer-supplied display text.
fn sanitize_control(value: &str) -> String {
    value.chars().filter(|c| !c.is_control()).collect()
}

async fn resolve_target(node: &RunningNode, needle: &str) -> Result<(Target, Trust), String> {
    let peers = node.peers().snapshot().await;
    if let Some(peer) = peers
        .iter()
        .find(|peer| peer.id.eq_ignore_ascii_case(needle))
    {
        return Ok((Target::Peer(peer.id.clone()), Trust::Pinned));
    }
    let matches: Vec<&Peer> = peers
        .iter()
        .filter(|peer| peer.alias.eq_ignore_ascii_case(needle))
        .collect();
    match matches.len() {
        1 if matches[0].verified => {
            return Ok((Target::Peer(matches[0].id.clone()), Trust::Pinned));
        }
        1 => {
            return Err(format!(
                "peer '{}' is unverified; use its fingerprint {}",
                matches[0].alias, matches[0].id
            ));
        }
        n if n > 1 => {
            let candidates: Vec<String> = matches
                .iter()
                .map(|peer| format!("{} ({})", peer.alias, peer.id))
                .collect();
            return Err(format!(
                "alias '{needle}' is ambiguous; use a fingerprint: {}",
                candidates.join(", ")
            ));
        }
        _ => {}
    }
    if let Ok(addr) = needle.parse::<SocketAddr>() {
        return Ok((Target::Addr(addr), Trust::Tofu));
    }
    match tokio::net::lookup_host(needle).await {
        Ok(mut addresses) => addresses
            .next()
            .map(|addr| (Target::Addr(addr), Trust::Tofu))
            .ok_or_else(|| format!("target {needle} has no addresses")),
        Err(error) => Err(format!("unknown target {needle}: {error}")),
    }
}

fn event_json(event: &ServerEvent) -> Value {
    match event {
        ServerEvent::Register {
            addr,
            device,
            cert_fingerprint,
        } => json!({
            "event": "register",
            "addr": addr.to_string(),
            "alias": device.alias,
            "fingerprint": device.fingerprint,
            "verified": cert_fingerprint.is_some(),
        }),
        ServerEvent::Progress {
            session_id,
            file_id,
            bytes,
        } => json!({
            "event": "progress",
            "session": session_id,
            "file": file_id,
            "bytes": bytes,
        }),
        ServerEvent::SessionEnded { session_id, reason } => json!({
            "event": "session_ended",
            "session": session_id,
            "reason": reason_name(*reason),
        }),
    }
}

fn reason_name(reason: SessionEndReason) -> &'static str {
    match reason {
        SessionEndReason::Finished => "finished",
        SessionEndReason::Cancelled => "cancelled",
        SessionEndReason::Failed => "failed",
        SessionEndReason::Timeout => "timeout",
    }
}

/// Details of one pending incoming request.
#[derive(Debug)]
struct Pending {
    info: PendingInfo,
    request: IncomingRequest,
    deadline: Instant,
}

#[derive(Debug, Clone)]
struct PendingInfo {
    session: String,
    sender_alias: String,
    sender_fingerprint: Option<String>,
    sender_addr: SocketAddr,
    files: Vec<PendingFile>,
    total_size: u64,
    text_preview: Option<String>,
}

#[derive(Debug, Clone)]
struct PendingFile {
    id: String,
    name: String,
    size: u64,
    mime: String,
}

impl PendingInfo {
    fn new(session: String, request: &IncomingRequest) -> Self {
        let files = request
            .files
            .values()
            .map(|file| PendingFile {
                id: file.id.clone(),
                name: sanitize_control(&file.file_name),
                size: file.size,
                mime: file.file_type.clone(),
            })
            .collect();
        Self {
            session,
            sender_alias: sanitize_control(&request.sender_alias),
            sender_fingerprint: request.sender_fingerprint.clone(),
            sender_addr: request.sender_addr,
            files,
            total_size: request.total_size(),
            text_preview: request.text_preview().map(str::to_owned),
        }
    }

    fn to_json(&self) -> Value {
        let files: Vec<Value> = self
            .files
            .iter()
            .map(|file| {
                json!({
                    "id": file.id,
                    "name": file.name,
                    "size": file.size,
                    "mime": file.mime,
                })
            })
            .collect();
        json!({
            "session": self.session,
            "sender": self.sender_alias,
            "fingerprint": self.sender_fingerprint,
            "addr": self.sender_addr.to_string(),
            "total_size": self.total_size,
            "files": files,
            "text_preview": self.text_preview,
        })
    }
}

/// A small insertion-ordered map with a hard capacity. Inserting into a full
/// map returns the oldest entry so the caller can reject it.
#[derive(Debug)]
pub struct PendingMap<T> {
    capacity: usize,
    order: VecDeque<String>,
    entries: HashMap<String, T>,
}

impl<T> PendingMap<T> {
    /// Create a map holding at most `capacity` entries.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            order: VecDeque::new(),
            entries: HashMap::new(),
        }
    }

    /// Number of queued entries.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Insert an entry, evicting and returning the oldest one when full.
    pub fn insert(&mut self, session: String, value: T) -> Option<(String, T)> {
        if self.capacity == 0 {
            return Some((session, value));
        }
        let evicted = if self.entries.len() >= self.capacity {
            self.evict_oldest()
        } else {
            None
        };
        self.order.push_back(session.clone());
        self.entries.insert(session, value);
        evicted
    }

    /// Remove one entry.
    pub fn remove(&mut self, session: &str) -> Option<T> {
        let removed = self.entries.remove(session);
        if removed.is_some() {
            self.order.retain(|queued| queued != session);
        }
        removed
    }

    /// Look up an entry (tests only).
    #[cfg(test)]
    pub fn get(&self, session: &str) -> Option<&T> {
        self.entries.get(session)
    }

    /// Iterate in insertion order.
    pub fn values(&self) -> impl Iterator<Item = &T> {
        self.order
            .iter()
            .filter_map(|session| self.entries.get(session))
    }

    /// Remove everything, returning the values in insertion order.
    pub fn drain(&mut self) -> Vec<T> {
        let order = std::mem::take(&mut self.order);
        order
            .into_iter()
            .filter_map(|session| self.entries.remove(&session))
            .collect()
    }

    fn evict_oldest(&mut self) -> Option<(String, T)> {
        while let Some(session) = self.order.pop_front() {
            if let Some(value) = self.entries.remove(&session) {
                return Some((session, value));
            }
        }
        None
    }
}

/// Decide what to accept from an offered file map.
fn select_files(
    offered: &BTreeMap<String, FileMetadata>,
    all: bool,
    requested: &[String],
) -> Result<Accept, String> {
    if all || requested.is_empty() {
        return Ok(Accept::All);
    }

    let mut chosen = Vec::with_capacity(requested.len());
    let mut seen = HashSet::new();
    for id in requested {
        if !offered.contains_key(id) {
            return Err(format!("unknown file id {id}"));
        }
        if seen.insert(id.clone()) {
            chosen.push(id.clone());
        }
    }
    Ok(Accept::Select(chosen))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata(id: &str, size: u64) -> FileMetadata {
        FileMetadata {
            id: id.to_owned(),
            file_name: format!("{id}.txt"),
            size,
            file_type: "text/plain".to_owned(),
            sha256: None,
            preview: None,
            metadata: None,
        }
    }

    #[test]
    fn pending_map_rejects_oldest_when_full() {
        let mut pending = PendingMap::new(2);
        assert!(pending.insert("a".to_owned(), 1).is_none());
        assert!(pending.insert("b".to_owned(), 2).is_none());

        let evicted = pending.insert("c".to_owned(), 3);
        assert_eq!(evicted, Some(("a".to_owned(), 1)));
        assert_eq!(pending.len(), 2);
        assert!(pending.get("a").is_none());
        assert_eq!(pending.get("b"), Some(&2));
        assert_eq!(pending.get("c"), Some(&3));
        assert_eq!(pending.values().copied().collect::<Vec<_>>(), vec![2, 3]);
    }

    #[test]
    fn pending_map_removal_and_drain_keep_order() {
        let mut pending = PendingMap::new(4);
        pending.insert("a".to_owned(), 1);
        pending.insert("b".to_owned(), 2);
        pending.insert("c".to_owned(), 3);
        assert_eq!(pending.remove("b"), Some(2));
        assert_eq!(pending.drain(), vec![1, 3]);
        assert_eq!(pending.len(), 0);
    }

    #[test]
    fn accept_with_subset_selects_only_requested_files() {
        let mut offered = BTreeMap::new();
        offered.insert("a".to_owned(), metadata("a", 10));
        offered.insert("b".to_owned(), metadata("b", 20));
        offered.insert("c".to_owned(), metadata("c", 30));

        let accepted = select_files(&offered, false, &["c".to_owned(), "a".to_owned()]).unwrap();
        assert_eq!(
            accepted,
            Accept::Select(vec!["c".to_owned(), "a".to_owned()])
        );

        assert_eq!(select_files(&offered, true, &[]).unwrap(), Accept::All);
    }

    #[test]
    fn accept_subset_rejects_unknown_file_ids() {
        let mut offered = BTreeMap::new();
        offered.insert("a".to_owned(), metadata("a", 10));

        let error = select_files(&offered, false, &["missing".to_owned()]).unwrap_err();
        assert!(error.contains("unknown file id missing"), "{error}");
    }
}
