//! The receiver side: HTTP/HTTPS listener, upload and download APIs.

pub mod routes;
pub mod save;
pub mod session;

use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::Router;
use hyper_util::rt::{TokioIo, TokioTimer};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{RwLock, broadcast, mpsc, oneshot},
};
use tokio_rustls::TlsAcceptor;
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{
    Error, Result,
    config::{IncomingPolicy, Limits, Pin, WebMode},
    identity::Identity,
    model::{Device, FileMetadata},
};

pub use session::{FileStatus, SessionStore};

/// Files offered through the download API.
#[derive(Debug, Clone, Default)]
pub struct Share {
    /// File metadata by id.
    pub files: BTreeMap<String, FileMetadata>,
    /// Local path by id.
    pub paths: BTreeMap<String, PathBuf>,
}

/// Events emitted by the receiver.
#[derive(Debug, Clone)]
pub enum ServerEvent {
    /// A peer registered itself.
    Register {
        /// Observed address.
        addr: SocketAddr,
        /// Peer device info.
        device: Device,
        /// Certificate fingerprint when the connection was TLS.
        cert_fingerprint: Option<String>,
    },
    /// Bytes were written for a file.
    Progress {
        /// Session id.
        session_id: String,
        /// File id.
        file_id: String,
        /// Cumulative bytes.
        bytes: u64,
    },
    /// A receiver cancelled an outgoing transfer.
    CancelReceived {
        /// Receiver address.
        ip: std::net::IpAddr,
        /// Session id from the sender.
        session_id: String,
    },
    /// A session reached a terminal state.
    SessionEnded {
        /// Session id.
        session_id: String,
        /// Why it ended.
        reason: SessionEndReason,
    },
}

/// Why a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEndReason {
    /// All files were received.
    Finished,
    /// The sender cancelled.
    Cancelled,
    /// At least one file failed.
    Failed,
    /// The session expired.
    Timeout,
}

/// What to accept from an incoming request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Accept {
    /// Accept every file.
    All,
    /// Accept only the listed file ids.
    Select(Vec<String>),
}

/// An incoming transfer awaiting an application decision.
#[derive(Debug)]
pub struct IncomingRequest {
    /// Sender alias.
    pub sender_alias: String,
    /// Sender certificate fingerprint, when known.
    pub sender_fingerprint: Option<String>,
    /// Observed sender address.
    pub sender_addr: SocketAddr,
    /// Offered files.
    pub files: BTreeMap<String, FileMetadata>,
    decision: oneshot::Sender<Decision>,
}

#[derive(Debug)]
enum Decision {
    Accept(Vec<String>),
    Reject,
}

impl IncomingRequest {
    /// A text preview, when the sender offered a single text file.
    pub fn text_preview(&self) -> Option<&str> {
        if self.files.len() == 1 {
            self.files
                .values()
                .next()
                .and_then(|f| f.preview.as_deref())
        } else {
            None
        }
    }

    /// Total offered size.
    pub fn total_size(&self) -> u64 {
        self.files.values().map(|f| f.size).sum()
    }

    /// Accept the request (all files or a subset).
    pub fn accept(self, accept: Accept) -> Result<(), Error> {
        let ids = match accept {
            Accept::All => self.files.keys().cloned().collect(),
            Accept::Select(ids) => ids
                .into_iter()
                .filter(|id| self.files.contains_key(id))
                .collect(),
        };
        self.decision.send(Decision::Accept(ids)).map_err(|_| {
            Error::protocol(500, "transfer request expired before a decision was made")
        })
    }

    /// Reject the request.
    pub fn reject(self) {
        let _ = self.decision.send(Decision::Reject);
    }
}

/// Identity of a TLS peer, inserted into request extensions.
#[derive(Debug, Clone, Default)]
pub struct PeerIdentity {
    /// SHA-256 of the peer certificate (uppercase hex).
    pub cert_fingerprint: Option<String>,
}

/// Shared receiver state.
#[derive(Clone)]
pub struct ServerState {
    /// Advertised device.
    pub device: Arc<RwLock<Device>>,
    /// TLS identity.
    pub identity: Identity,
    /// Download root.
    pub download_dir: PathBuf,
    /// Limits.
    pub limits: Limits,
    /// Sessions.
    pub sessions: Arc<SessionStore>,
    /// Active browser share.
    pub share: Arc<RwLock<Option<Share>>>,
    /// Receive PIN.
    pub pin: Arc<RwLock<Option<Pin>>>,
    /// Web mode.
    pub web: Arc<RwLock<WebMode>>,
    /// Incoming request sink.
    pub incoming: mpsc::Sender<IncomingRequest>,
    /// Whether an application is consuming `incoming`.
    pub incoming_available: Arc<AtomicBool>,
    /// Fire-and-forget events.
    pub events: broadcast::Sender<ServerEvent>,
    /// Behaviour when no application is listening.
    pub incoming_policy: IncomingPolicy,
    /// Require client certificates on TLS.
    pub require_client_cert: bool,
    /// Serve the full API over plain HTTP (explicit HTTP-only node).
    pub allow_plain_api: bool,
}

/// Bind the TCP listener, falling back to an ephemeral port when the requested
/// one is taken (for example by the official GUI running on the same host).
pub async fn bind(port: u16) -> Result<(TcpListener, u16)> {
    match TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await {
        Ok(listener) => {
            let bound = listener.local_addr()?.port();
            Ok((listener, bound))
        }
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse && port != 0 => {
            let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
            let bound = listener.local_addr()?.port();
            tracing::warn!(
                requested = port,
                bound,
                "port in use; using an ephemeral port"
            );
            Ok((listener, bound))
        }
        Err(e) => Err(e.into()),
    }
}

/// A running receiver.
pub struct ServerHandle {
    /// Actually bound port.
    pub port: u16,
    tracker: TaskTracker,
}

impl ServerHandle {
    /// Wait for all server tasks to finish.
    pub async fn wait(self) {
        self.tracker.close();
        self.tracker.wait().await;
    }
}

/// Start serving on an already-bound listener.
pub async fn serve(
    listener: TcpListener,
    state: ServerState,
    cancel: CancellationToken,
) -> Result<ServerHandle> {
    let port = listener.local_addr()?.port();
    let tls = TlsAcceptor::from(state.identity.server_config(state.require_client_cert)?);
    let full = routes::router(&state, true);
    let plain = routes::router(&state, false);
    let limiter = Arc::new(ConnectionLimiter::new(
        state.limits.connections_total,
        state.limits.connections_per_ip,
    ));
    let tracker = TaskTracker::new();

    {
        let state = state.clone();
        let cancel = cancel.clone();
        let tracker_inner = tracker.clone();
        tracker.spawn(async move {
            loop {
                let (stream, peer) = tokio::select! {
                    _ = cancel.cancelled() => break,
                    accepted = listener.accept() => match accepted {
                        Ok(value) => value,
                        Err(e) => {
                            tracing::warn!(error = %e, "accept failed");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                            continue;
                        }
                    },
                };
                let Some(permit) = limiter.acquire(peer.ip()) else {
                    tracing::debug!(%peer, "connection limit reached");
                    drop(stream);
                    continue;
                };
                let state = state.clone();
                let tls = tls.clone();
                let full = full.clone();
                let plain = plain.clone();
                let cancel = cancel.clone();
                tracker_inner.spawn(async move {
                    handle_connection(stream, peer, state, tls, full, plain, cancel, permit).await;
                });
            }
            tracker_inner.close();
        });
    }

    {
        let state = state.clone();
        let cancel = cancel.clone();
        tracker.spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tick.tick() => reap(&state).await,
                }
            }
        });
    }

    Ok(ServerHandle { port, tracker })
}

async fn reap(state: &ServerState) {
    let expired = {
        let mut slot = state.sessions.upload.lock().await;
        match slot.as_ref() {
            Some(session)
                if session.last_activity.elapsed() > state.limits.session_idle_timeout =>
            {
                let id = session.id.clone();
                *slot = None;
                Some(id)
            }
            _ => None,
        }
    };
    if let Some(session_id) = expired {
        tracing::info!(%session_id, "upload session expired");
        let _ = state.events.send(ServerEvent::SessionEnded {
            session_id,
            reason: SessionEndReason::Timeout,
        });
    }
    let mut downloads = state.sessions.downloads.lock().await;
    downloads
        .retain(|_, session| session.last_activity.elapsed() < state.limits.session_idle_timeout);
}

#[allow(clippy::too_many_arguments)]
async fn handle_connection(
    stream: TcpStream,
    peer: SocketAddr,
    state: ServerState,
    tls: TlsAcceptor,
    full: Router,
    plain: Router,
    cancel: CancellationToken,
    _permit: Permit,
) {
    let _ = stream.set_nodelay(true);
    let mut first = [0u8; 1];
    match tokio::time::timeout(Duration::from_secs(5), stream.peek(&mut first)).await {
        Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
        Ok(Ok(_)) => {}
    }
    let is_tls = first[0] == 0x16;

    if is_tls {
        let accepted = match tokio::time::timeout(Duration::from_secs(10), tls.accept(stream)).await
        {
            Ok(Ok(value)) => value,
            Ok(Err(e)) => {
                tracing::debug!(%peer, error = %e, "tls handshake failed");
                return;
            }
            Err(_) => {
                tracing::debug!(%peer, "tls handshake timed out");
                return;
            }
        };
        let fingerprint = accepted
            .get_ref()
            .1
            .peer_certificates()
            .and_then(|certs| certs.first())
            .map(|cert| crate::identity::fingerprint_from_der(cert.as_ref()));
        serve_http(accepted, peer, full, state, fingerprint, cancel).await;
    } else {
        let router = if state.allow_plain_api { full } else { plain };
        serve_http(stream, peer, router, state, None, cancel).await;
    }
}

async fn serve_http<I>(
    io: I,
    peer: SocketAddr,
    router: Router,
    state: ServerState,
    fingerprint: Option<String>,
    cancel: CancellationToken,
) where
    I: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let _ = &state;
    let io = TokioIo::new(io);
    let service =
        hyper::service::service_fn(move |mut request: hyper::Request<hyper::body::Incoming>| {
            let router = router.clone();
            let fingerprint = fingerprint.clone();
            async move {
                request
                    .extensions_mut()
                    .insert(axum::extract::ConnectInfo(peer));
                request.extensions_mut().insert(PeerIdentity {
                    cert_fingerprint: fingerprint,
                });
                let request = request.map(axum::body::Body::new);
                use tower::ServiceExt;
                let response = router
                    .oneshot(request)
                    .await
                    .unwrap_or_else(|never| match never {});
                Ok::<_, std::convert::Infallible>(response)
            }
        });

    let connection = hyper::server::conn::http1::Builder::new()
        .keep_alive(true)
        .timer(TokioTimer::new())
        .header_read_timeout(Duration::from_secs(10))
        .serve_connection(io, service);
    tokio::pin!(connection);

    tokio::select! {
        _ = cancel.cancelled() => {
            connection.as_mut().graceful_shutdown();
            let _ = connection.await;
        }
        result = &mut connection => {
            if let Err(e) = result {
                tracing::debug!(%peer, error = %e, "connection error");
            }
        }
    }
}

/// Total and per-IP connection accounting.
struct ConnectionLimiter {
    total: AtomicUsize,
    max_total: usize,
    per_ip: std::sync::Mutex<HashMap<IpAddr, usize>>,
    max_per_ip: usize,
}

impl ConnectionLimiter {
    fn new(max_total: usize, max_per_ip: usize) -> Self {
        Self {
            total: AtomicUsize::new(0),
            max_total,
            per_ip: std::sync::Mutex::new(HashMap::new()),
            max_per_ip,
        }
    }

    fn acquire(self: &Arc<Self>, ip: IpAddr) -> Option<Permit> {
        if self.total.load(Ordering::Relaxed) >= self.max_total {
            return None;
        }
        let loopback = ip.is_loopback();
        let mut map = self.per_ip.lock().unwrap_or_else(|e| e.into_inner());
        let count = map.entry(ip).or_insert(0);
        if !loopback && *count >= self.max_per_ip {
            return None;
        }
        *count += 1;
        self.total.fetch_add(1, Ordering::Relaxed);
        Some(Permit {
            limiter: self.clone(),
            ip,
        })
    }
}

struct Permit {
    limiter: Arc<ConnectionLimiter>,
    ip: IpAddr,
}

impl Drop for Permit {
    fn drop(&mut self) {
        self.limiter.total.fetch_sub(1, Ordering::Relaxed);
        if let Ok(mut map) = self.limiter.per_ip.lock()
            && let Some(count) = map.get_mut(&self.ip)
        {
            *count = count.saturating_sub(1);
            if *count == 0 {
                map.remove(&self.ip);
            }
        }
    }
}
