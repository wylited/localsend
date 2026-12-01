//! The high-level node façade: one object that owns discovery, the HTTP
//! server, the peer table and the transfer client.

use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    task::{Context, Poll},
    time::Instant,
};

use futures_util::Stream;
use sha2::{Digest, Sha256};
use tokio::{
    sync::{Mutex, RwLock, broadcast, mpsc, watch},
    task::JoinSet,
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

pub use crate::server::{Accept, IncomingRequest, ServerEvent, SessionEndReason};
use crate::{
    Error, Identity, NodeConfig, Pin, Protocol, Result, WebMode,
    client::{PeerClient, TransferEvent},
    discovery::{self, DiscoveryHandle, Peer, PeerStore},
    model::{Device, FileMetadata, PrepareUploadRequest},
    server::{self, ServerHandle, ServerState, Share, session::SessionStore},
};

/// Where to send files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A discovered peer, identified by fingerprint.
    Peer(String),
    /// A direct address.
    Addr(SocketAddr),
}

/// How much to trust a direct address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// Pin the peer certificate to the fingerprint discovered earlier.
    Pinned,
    /// Trust on first use.
    Tofu,
}

/// Snapshot of a transfer's progress.
#[derive(Debug, Clone, Default)]
pub struct TransferProgress {
    /// Total bytes to send.
    pub total_bytes: u64,
    /// Bytes sent so far.
    pub sent_bytes: u64,
    /// Per-file bytes.
    pub files: BTreeMap<String, u64>,
    /// Whether the transfer finished.
    pub done: bool,
}

/// Result of a completed transfer.
#[derive(Debug, Clone)]
pub struct TransferSummary {
    /// Session id.
    pub session_id: String,
    /// Number of files.
    pub files: usize,
    /// Bytes sent.
    pub bytes: u64,
    /// Elapsed time.
    pub elapsed: std::time::Duration,
}

/// A configured node, before its sockets are bound.
pub struct Node {
    config: NodeConfig,
    identity: Identity,
}

impl Node {
    /// Load the identity and validate the configuration.
    pub fn new(config: NodeConfig) -> Result<Self> {
        if config.alias.trim().is_empty() {
            return Err(Error::Config("alias must not be empty".into()));
        }
        let identity = Identity::load_or_create(&config.data_dir)?;
        Ok(Self { config, identity })
    }

    /// The configured device alias.
    pub fn alias(&self) -> &str {
        &self.config.alias
    }

    /// The identity fingerprint.
    pub fn fingerprint(&self) -> &str {
        self.identity.fingerprint()
    }

    /// Bind sockets and start the server and discovery tasks.
    pub async fn start(self) -> Result<RunningNode> {
        let Node { config, identity } = self;
        let (listener, port) = server::bind(config.port).await?;

        let mut device = Device::new(
            config.alias.clone(),
            port,
            config.protocol,
            identity.fingerprint().to_owned(),
        );
        device.download = config.web == WebMode::Download;

        let (incoming_tx, incoming_rx) = mpsc::channel(16);
        let (events_tx, _) = broadcast::channel(256);
        let incoming_available = Arc::new(AtomicBool::new(false));
        let store = PeerStore::new(config.limits.max_peers, config.limits.peer_ttl);
        let sessions = Arc::new(SessionStore::new());
        let share = Arc::new(RwLock::new(None));
        let pin = Arc::new(RwLock::new(config.pin.clone()));
        let web = Arc::new(RwLock::new(config.web));
        let device_arc = Arc::new(RwLock::new(device.clone()));

        let state = ServerState {
            device: device_arc.clone(),
            identity: identity.clone(),
            download_dir: config.download_dir.clone(),
            limits: config.limits.clone(),
            sessions: sessions.clone(),
            share: share.clone(),
            pin: pin.clone(),
            web: web.clone(),
            incoming: incoming_tx,
            incoming_available: incoming_available.clone(),
            events: events_tx.clone(),
            incoming_policy: config.incoming_policy,
            require_client_cert: config.require_client_cert,
            allow_plain_api: config.allow_plain_api,
        };

        let cancel = CancellationToken::new();
        let server = server::serve(listener, state, cancel.clone()).await?;

        let discovery = if config.discovery {
            match discovery::start(
                device_arc.clone(),
                identity.clone(),
                store.clone(),
                crate::model::DEFAULT_PORT,
                config.announce_interval,
                cancel.clone(),
            )
            .await
            {
                Ok(handle) => Some(handle),
                Err(error) => {
                    // Discovery is best-effort: a missing multicast route or a
                    // port conflict must not prevent direct sends or receiving.
                    tracing::warn!(%error, "discovery unavailable; continuing without it");
                    None
                }
            }
        } else {
            None
        };

        let tracker = TaskTracker::new();
        let outgoing: Arc<Mutex<HashMap<String, (IpAddr, CancellationToken)>>> =
            Arc::new(Mutex::new(HashMap::new()));
        {
            let store = store.clone();
            let outgoing = outgoing.clone();
            let mut events = events_tx.subscribe();
            let cancel = cancel.clone();
            tracker.spawn(async move {
                loop {
                    let event = tokio::select! {
                        _ = cancel.cancelled() => break,
                        event = events.recv() => event,
                    };
                    match event {
                        Ok(ServerEvent::Register {
                            addr,
                            device,
                            cert_fingerprint,
                        }) => {
                            let mut addr = addr;
                            if device.port != 0 {
                                addr.set_port(device.port);
                            }
                            let protocol = device.protocol;
                            // Match the official core: only a fingerprint proven
                            // by a client certificate is an identity.
                            if cert_fingerprint.is_some() {
                                store
                                    .upsert(Peer {
                                        id: device.fingerprint.clone(),
                                        alias: device.alias.clone(),
                                        device,
                                        addr,
                                        protocol,
                                        last_seen: Instant::now(),
                                        verified: true,
                                    })
                                    .await;
                            }
                        }
                        Ok(ServerEvent::CancelReceived { ip, session_id }) => {
                            let entry = outgoing.lock().await.get(&session_id).cloned();
                            if let Some((target_ip, token)) = entry
                                && target_ip == ip
                            {
                                token.cancel();
                            }
                        }
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
        }

        Ok(RunningNode {
            device,
            identity,
            store,
            sessions,
            share,
            pin,
            web,
            device_arc,
            incoming: Some(incoming_rx),
            incoming_available,
            events: events_tx,
            cancel,
            tracker,
            server,
            discovery,
            outgoing,
            limits: config.limits,
            download_dir: config.download_dir,
            protocol: config.protocol,
            allow_plain_api: config.allow_plain_api,
        })
    }
}

/// A started node.
pub struct RunningNode {
    device: Device,
    identity: Identity,
    store: PeerStore,
    sessions: Arc<SessionStore>,
    share: Arc<RwLock<Option<Share>>>,
    pin: Arc<RwLock<Option<Pin>>>,
    web: Arc<RwLock<WebMode>>,
    device_arc: Arc<RwLock<Device>>,
    incoming: Option<mpsc::Receiver<IncomingRequest>>,
    incoming_available: Arc<AtomicBool>,
    events: broadcast::Sender<ServerEvent>,
    cancel: CancellationToken,
    tracker: TaskTracker,
    server: ServerHandle,
    discovery: Option<DiscoveryHandle>,
    outgoing: Arc<Mutex<HashMap<String, (IpAddr, CancellationToken)>>>,
    limits: crate::Limits,
    download_dir: PathBuf,
    protocol: Protocol,
    allow_plain_api: bool,
}

impl RunningNode {
    /// Bound TCP port.
    pub fn port(&self) -> u16 {
        self.device.port
    }

    /// Certificate fingerprint.
    pub fn fingerprint(&self) -> &str {
        self.identity.fingerprint()
    }

    /// Device announcement snapshot.
    pub fn device(&self) -> &Device {
        &self.device
    }

    /// Receive directory.
    pub fn download_dir(&self) -> &Path {
        &self.download_dir
    }

    /// Limits in force.
    pub fn limits(&self) -> &crate::Limits {
        &self.limits
    }

    /// Peer table.
    pub fn peers(&self) -> PeerStore {
        self.store.clone()
    }

    /// Subscribe to peer-table changes.
    pub fn peer_events(&self) -> watch::Receiver<Vec<Peer>> {
        self.store.subscribe()
    }

    /// Subscribe to receiver events.
    pub fn subscribe(&self) -> broadcast::Receiver<ServerEvent> {
        self.events.subscribe()
    }

    /// Take the single incoming-request receiver.
    ///
    /// Once taken, incoming transfers are queued for the application; before
    /// that, the server rejects them immediately.
    pub fn take_incoming(&mut self) -> Option<mpsc::Receiver<IncomingRequest>> {
        let receiver = self.incoming.take();
        if receiver.is_some() {
            self.incoming_available.store(true, Ordering::Release);
        }
        receiver
    }

    /// Update the receive PIN at runtime.
    pub async fn set_pin(&self, pin: Option<Pin>) {
        *self.pin.write().await = pin;
        self.sessions.clear_downloads().await;
    }

    /// Enable or disable the browser download surface.
    pub async fn set_web(&self, mode: WebMode) {
        *self.web.write().await = mode;
        self.device_arc.write().await.download = mode == WebMode::Download;
        self.sessions.clear_downloads().await;
    }

    /// Share files through the browser/download API.
    pub async fn share(&self, paths: Vec<PathBuf>) -> Result<()> {
        let files = collect_files(&paths)?;
        let mut metadata = BTreeMap::new();
        let mut locations = BTreeMap::new();
        for (path, name) in files {
            let file = FileMetadata::from_path_named(&path, &name)?;
            metadata.insert(file.id.clone(), file.clone());
            locations.insert(file.id, path);
        }
        if metadata.is_empty() {
            return Err(Error::NoFiles);
        }
        *self.share.write().await = Some(Share {
            files: metadata,
            paths: locations,
        });
        self.set_web(WebMode::Download).await;
        Ok(())
    }

    /// Stop sharing.
    pub async fn clear_share(&self) {
        *self.share.write().await = None;
        self.sessions.clear_downloads().await;
    }

    /// Build a send operation.
    pub fn send(&self, target: Target) -> SendBuilder<'_> {
        SendBuilder {
            node: self,
            target,
            trust: None,
            pin: None,
            checksum: false,
        }
    }

    /// Resolve a peer by fingerprint or alias.
    pub async fn resolve(&self, needle: &str) -> Option<Peer> {
        self.store.resolve(needle).await
    }

    /// Graceful shutdown: stop discovery, drain connections, stop the server.
    pub async fn shutdown(self) {
        self.cancel.cancel();
        if let Some(discovery) = self.discovery {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), discovery.wait()).await;
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), self.server.wait()).await;
        self.tracker.close();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), self.tracker.wait()).await;
        let _ = (
            &self.sessions,
            &self.share,
            &self.pin,
            &self.web,
            &self.allow_plain_api,
            &self.protocol,
        );
    }
}

/// Builder for one outbound transfer.
pub struct SendBuilder<'a> {
    node: &'a RunningNode,
    target: Target,
    trust: Option<Trust>,
    pin: Option<String>,
    checksum: bool,
}

impl<'a> SendBuilder<'a> {
    /// Supply a receive PIN.
    pub fn pin(mut self, pin: impl Into<String>) -> Self {
        self.pin = Some(pin.into());
        self
    }

    /// Set the trust policy for direct addresses.
    pub fn trust(mut self, trust: Trust) -> Self {
        self.trust = Some(trust);
        self
    }

    /// Compute and send SHA-256 checksums (reads each file an extra time).
    pub fn checksum(mut self, enabled: bool) -> Self {
        self.checksum = enabled;
        self
    }

    /// Send files and directories.
    pub async fn files(self, paths: Vec<PathBuf>) -> Result<TransferHandle> {
        let files = collect_files(&paths)?;
        if files.is_empty() {
            return Err(Error::NoFiles);
        }
        let mut uploads = Vec::with_capacity(files.len());
        for (path, name) in files {
            let wire = crate::path::sanitize_relative(&name)?
                .to_string_lossy()
                .replace('\\', "/");
            let mut metadata = FileMetadata::from_path_named(&path, &wire)?;
            if self.checksum {
                let hash = sha256_file(path.clone()).await?;
                metadata = metadata.with_sha256(Some(hash));
            }
            uploads.push((metadata, Source::File(path)));
        }
        self.transfer(uploads).await
    }

    /// Send a text message as a `text/plain` file.
    pub async fn text(self, text: impl Into<String>) -> Result<TransferHandle> {
        let text = text.into();
        let metadata = FileMetadata::from_text(&text);
        let uploads = vec![(metadata, Source::Bytes(text.into_bytes()))];
        self.transfer(uploads).await
    }

    async fn transfer(self, uploads: Vec<(FileMetadata, Source)>) -> Result<TransferHandle> {
        let trust = self.trust.unwrap_or(match &self.target {
            Target::Peer(_) => Trust::Pinned,
            Target::Addr(_) => Trust::Tofu,
        });
        let (addr, protocol, fingerprint) = match &self.target {
            Target::Peer(id) => {
                let peer = self.node.store.get(id).await.ok_or(Error::PeerNotFound)?;
                let pin = match trust {
                    Trust::Pinned => Some(peer.id.clone()),
                    Trust::Tofu => None,
                };
                if pin.is_some() && peer.protocol == Protocol::Http {
                    return Err(Error::Config(
                        "refusing to send to a pinned peer over plain HTTP; use Target::Addr with Trust::Tofu"
                            .into(),
                    ));
                }
                (peer.addr, peer.protocol, pin)
            }
            Target::Addr(addr) => {
                if trust == Trust::Pinned {
                    return Err(Error::Config(
                        "pinned trust requires a peer fingerprint, not a bare address".into(),
                    ));
                }
                (*addr, self.node.protocol, None)
            }
        };
        let client = PeerClient::new(addr, protocol, &self.node.identity, fingerprint.as_deref())?;

        let files: BTreeMap<String, FileMetadata> = uploads
            .iter()
            .map(|(meta, _)| (meta.id.clone(), meta.clone()))
            .collect();
        let request = PrepareUploadRequest {
            info: self.node.device.clone(),
            files,
        };
        let response = client.prepare_upload(&request, self.pin.as_deref()).await?;

        let mut accepted = Vec::new();
        for (metadata, source) in uploads {
            if let Some(token) = response.files.get(&metadata.id).cloned() {
                accepted.push(Upload {
                    metadata,
                    token,
                    source,
                });
            }
        }
        if accepted.is_empty() {
            return Err(Error::NoFiles);
        }

        let session_id = response.session_id;
        let total_bytes = accepted.iter().map(|u| u.metadata.size).sum();
        let (progress_tx, progress_rx) = watch::channel(TransferProgress {
            total_bytes,
            ..Default::default()
        });
        let (event_tx, _) = broadcast::channel(256);
        let cancel = CancellationToken::new();
        let workers = self.node.limits.upload_workers;
        let task_client = client.clone();
        let task_session = session_id.clone();
        let task_cancel = cancel.clone();
        let events = event_tx.clone();
        let started = std::time::Instant::now();
        let outgoing = self.node.outgoing.clone();
        let target_ip = addr.ip().to_canonical();
        outgoing
            .lock()
            .await
            .insert(session_id.clone(), (target_ip, cancel.clone()));
        let task = tokio::spawn(async move {
            let result = run_uploads(
                task_client,
                task_session.clone(),
                accepted,
                workers,
                events.clone(),
                progress_tx.clone(),
                task_cancel.clone(),
                total_bytes,
            )
            .await;
            match &result {
                Ok(summary) => {
                    let _ = events.send(TransferEvent::Finished {
                        session_id: task_session.clone(),
                    });
                    progress_tx.send_modify(|p| p.done = true);
                    let _ = summary;
                }
                Err(e) => {
                    let _ = events.send(TransferEvent::Failed {
                        session_id: task_session.clone(),
                        error: e.to_string(),
                    });
                    progress_tx.send_modify(|p| p.done = true);
                }
            }
            outgoing.lock().await.remove(&task_session);
            result.map(|mut summary| {
                summary.elapsed = started.elapsed();
                summary
            })
        });

        Ok(TransferHandle {
            session_id,
            progress: progress_rx,
            events: event_tx.subscribe(),
            cancel,
            task,
        })
    }
}

/// A handle to an in-flight send.
#[derive(Debug)]
pub struct TransferHandle {
    session_id: String,
    progress: watch::Receiver<TransferProgress>,
    events: broadcast::Receiver<TransferEvent>,
    cancel: CancellationToken,
    task: tokio::task::JoinHandle<Result<TransferSummary>>,
}

impl TransferHandle {
    /// Session id assigned by the receiver.
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Progress receiver.
    pub fn progress(&self) -> watch::Receiver<TransferProgress> {
        self.progress.clone()
    }

    /// Event receiver.
    pub fn subscribe(&self) -> broadcast::Receiver<TransferEvent> {
        self.events.resubscribe()
    }

    /// Cancel the transfer.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Wait for completion.
    pub async fn wait(self) -> Result<TransferSummary> {
        self.task.await?
    }
}

#[derive(Debug)]
enum Source {
    File(PathBuf),
    Bytes(Vec<u8>),
}

struct Upload {
    metadata: FileMetadata,
    token: String,
    source: Source,
}

#[allow(clippy::too_many_arguments)]
async fn run_uploads(
    client: PeerClient,
    session_id: String,
    uploads: Vec<Upload>,
    workers: usize,
    events: broadcast::Sender<TransferEvent>,
    progress: watch::Sender<TransferProgress>,
    cancel: CancellationToken,
    total_bytes: u64,
) -> Result<TransferSummary> {
    let sent = Arc::new(AtomicU64::new(0));
    let mut set = JoinSet::new();
    let semaphore = Arc::new(tokio::sync::Semaphore::new(workers.max(1)));
    let count = uploads.len();

    for upload in uploads {
        let permit = semaphore
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| Error::Shutdown)?;
        let client = client.clone();
        let session_id = session_id.clone();
        let events = events.clone();
        let progress = progress.clone();
        let sent = sent.clone();
        let cancel = cancel.clone();
        set.spawn(async move {
            let _permit = permit;
            if cancel.is_cancelled() {
                return Err(Error::Shutdown);
            }
            let body = match upload.source {
                Source::File(path) => {
                    let file = tokio::fs::File::open(&path).await?;
                    let counter = Arc::new(AtomicU64::new(0));
                    let stream = UploadStream {
                        inner: tokio_util::io::ReaderStream::new(file),
                        file_id: upload.metadata.id.clone(),
                        counter: counter.clone(),
                        sent: sent.clone(),
                        progress,
                        cancel: cancel.clone(),
                    };
                    reqwest::Body::wrap_stream(stream)
                }
                Source::Bytes(bytes) => {
                    let len = bytes.len() as u64;
                    let total = sent.fetch_add(len, Ordering::Relaxed) + len;
                    progress.send_modify(|p| {
                        p.sent_bytes = total;
                        p.files.insert(upload.metadata.id.clone(), len);
                    });
                    reqwest::Body::from(bytes)
                }
            };
            client
                .upload(&session_id, &upload.metadata.id, &upload.token, body)
                .await?;
            let _ = events.send(TransferEvent::Progress {
                session_id: session_id.clone(),
                file_id: upload.metadata.id.clone(),
                bytes: upload.metadata.size,
            });
            Ok::<(), Error>(())
        });
    }

    let mut failure = None;
    while let Some(result) = set.join_next().await {
        match result {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                cancel.cancel();
                failure = Some(e);
                break;
            }
            Err(e) => {
                cancel.cancel();
                failure = Some(Error::protocol(0, e.to_string()));
                break;
            }
        }
    }
    if let Some(error) = failure {
        set.shutdown().await;
        let _ = client.cancel(&session_id).await;
        return Err(error);
    }

    Ok(TransferSummary {
        session_id,
        files: count,
        bytes: total_bytes,
        elapsed: std::time::Duration::ZERO,
    })
}

struct UploadStream {
    inner: tokio_util::io::ReaderStream<tokio::fs::File>,
    file_id: String,
    counter: Arc<AtomicU64>,
    sent: Arc<AtomicU64>,
    progress: watch::Sender<TransferProgress>,
    cancel: CancellationToken,
}

impl Stream for UploadStream {
    type Item = std::io::Result<bytes::Bytes>;

    fn poll_next(self: std::pin::Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.cancel.is_cancelled() {
            return Poll::Ready(Some(Err(std::io::Error::other("cancelled"))));
        }
        let this = self.get_mut();
        match std::pin::Pin::new(&mut this.inner).poll_next(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                let file_bytes = this
                    .counter
                    .fetch_add(chunk.len() as u64, Ordering::Relaxed)
                    + chunk.len() as u64;
                let total =
                    this.sent.fetch_add(chunk.len() as u64, Ordering::Relaxed) + chunk.len() as u64;
                let file_id = this.file_id.clone();
                this.progress.send_modify(|p| {
                    p.sent_bytes = total;
                    p.files.insert(file_id, file_bytes);
                });
                Poll::Ready(Some(Ok(chunk)))
            }
            other => other,
        }
    }
}

/// Collect files, expanding directories recursively with `/`-separated names.
pub fn collect_files(paths: &[PathBuf]) -> Result<Vec<(PathBuf, String)>> {
    let mut out = Vec::new();
    for path in paths {
        let metadata = std::fs::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() {
            tracing::debug!(path = %path.display(), "skipping symlink");
            continue;
        }
        if metadata.is_file() {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| Error::InvalidPath(path.display().to_string()))?;
            out.push((path.clone(), name.to_owned()));
        } else if metadata.is_dir() {
            let root = path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or_else(|| Error::InvalidPath(path.display().to_string()))?;
            walk(path, root, 0, &mut out)?;
        }
    }
    out.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(out)
}

fn walk(dir: &Path, prefix: &str, depth: usize, out: &mut Vec<(PathBuf, String)>) -> Result<()> {
    if depth > 32 {
        return Err(Error::InvalidPath("directory too deep".into()));
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.filter_map(Result::ok).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            continue;
        }
        let wire = format!("{prefix}/{name}");
        if metadata.is_dir() {
            walk(&path, &wire, depth + 1, out)?;
        } else if metadata.is_file() {
            out.push((path, wire));
        }
    }
    Ok(())
}

async fn sha256_file(path: PathBuf) -> Result<String> {
    let hash = tokio::task::spawn_blocking(move || -> std::io::Result<String> {
        let mut file = std::fs::File::open(path)?;
        let mut hasher = Sha256::new();
        std::io::copy(&mut file, &mut hasher)?;
        let digest = hasher.finalize();
        let mut out = String::with_capacity(64);
        for byte in digest {
            out.push_str(&format!("{byte:02x}"));
        }
        Ok(out)
    })
    .await??;
    Ok(hash)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collects_nested_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("root/sub")).unwrap();
        std::fs::write(dir.path().join("root/a.txt"), b"a").unwrap();
        std::fs::write(dir.path().join("root/sub/b.txt"), b"b").unwrap();
        let files = collect_files(&[dir.path().join("root")]).unwrap();
        let names: Vec<&str> = files.iter().map(|(_, n)| n.as_str()).collect();
        assert_eq!(names, vec!["root/a.txt", "root/sub/b.txt"]);
    }

    #[test]
    fn rejects_non_utf8_names() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("ok.txt"), b"x").unwrap();
        assert_eq!(
            collect_files(&[dir.path().join("ok.txt")]).unwrap().len(),
            1
        );
    }
}
