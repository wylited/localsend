//! HTTP handlers for the LocalSend v2.2 API.

use std::{
    collections::{BTreeMap, HashMap},
    net::{IpAddr, SocketAddr},
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Extension, Json, Router,
    body::Body,
    extract::rejection::JsonRejection,
    extract::{ConnectInfo, DefaultBodyLimit, Query, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde::Deserialize;
use tokio::sync::{broadcast, oneshot};
use tokio_util::sync::CancellationToken;

use super::{
    IncomingRequest, PeerIdentity, ServerEvent, ServerState, SessionEndReason,
    save::{SaveOptions, save_body},
    session::{FileStatus, PinCheck, SessionFile, UploadSession},
};
const CONTENT_DISPOSITION_ENCODE_SET: &percent_encoding::AsciiSet =
    &percent_encoding::NON_ALPHANUMERIC
        .remove(b'-')
        .remove(b'_')
        .remove(b'.')
        .remove(b'!')
        .remove(b'~')
        .remove(b'*')
        .remove(b'\'')
        .remove(b'(')
        .remove(b')');

use crate::{
    config::{IncomingPolicy, WebMode},
    model::{
        Device, ErrorResponse, PrepareDownloadResponse, PrepareUploadRequest, PrepareUploadResponse,
    },
};

/// Build the router. When `full` is false only the browser download surface is
/// exposed (the plain-HTTP side of a TLS node).
pub fn router(state: &ServerState, full: bool) -> Router {
    let body_limit = state.limits.max_json_body;
    let mut router = Router::new();
    if full {
        router = router
            .route(
                "/api/localsend/v2/register",
                post(register)
                    .layer(DefaultBodyLimit::max(64 * 1024))
                    .layer(middleware::from_fn(timeout_short)),
            )
            .route(
                "/api/localsend/v2/info",
                get(info).layer(middleware::from_fn(timeout_short)),
            )
            .route("/api/localsend/v1/info", get(info))
            .route(
                "/api/localsend/v2/prepare-upload",
                post(prepare_upload)
                    .layer(DefaultBodyLimit::max(body_limit))
                    .layer(middleware::from_fn(timeout_decision)),
            )
            .route("/api/localsend/v2/upload", post(upload))
            .route(
                "/api/localsend/v2/cancel",
                post(cancel).layer(middleware::from_fn(timeout_short)),
            );
    }
    router
        .route("/api/localsend/v2/prepare-download", post(prepare_download))
        .route("/api/localsend/v2/download", get(download))
        .route("/", get(index))
        .with_state(state.clone())
}

/// Marks an in-flight file as failed if the request future is dropped (client
/// disconnect, server shutdown) before the save completes.
struct UploadGuard {
    sessions: Arc<super::SessionStore>,
    events: broadcast::Sender<ServerEvent>,
    session_id: String,
    file_id: String,
    armed: bool,
}

impl UploadGuard {
    fn fail(mut self) {
        self.armed = false;
    }
}

impl Drop for UploadGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let sessions = self.sessions.clone();
        let events = self.events.clone();
        let session_id = self.session_id.clone();
        let file_id = self.file_id.clone();
        let mark = move || {
            let mut slot = match sessions.upload.try_lock() {
                Ok(slot) => slot,
                Err(_) => return false,
            };
            let complete = slot
                .as_mut()
                .map(|session| session.finish_file(&file_id, false))
                .unwrap_or(false);
            if complete {
                slot.take();
            }
            drop(slot);
            if complete {
                let _ = events.send(ServerEvent::SessionEnded {
                    session_id,
                    reason: SessionEndReason::Failed,
                });
            }
            true
        };
        if mark() {
            return;
        }
        let sessions = self.sessions.clone();
        let events = self.events.clone();
        let session_id = self.session_id.clone();
        let file_id = self.file_id.clone();
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut slot = sessions.upload.lock().await;
                let complete = slot
                    .as_mut()
                    .map(|session| session.finish_file(&file_id, false))
                    .unwrap_or(false);
                if complete {
                    slot.take();
                }
                drop(slot);
                if complete {
                    let _ = events.send(ServerEvent::SessionEnded {
                        session_id,
                        reason: SessionEndReason::Failed,
                    });
                }
            });
        }
    }
}

/// Clears the single upload slot if the prepare-upload handler is dropped while
/// waiting for the application's decision (sender disconnect, shutdown).
struct PendingGuard {
    sessions: Arc<super::SessionStore>,
    session_id: String,
    armed: bool,
}

impl PendingGuard {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let sessions = self.sessions.clone();
        let session_id = self.session_id.clone();
        if let Ok(mut slot) = sessions.upload.try_lock() {
            if slot
                .as_ref()
                .is_some_and(|session| session.id == session_id)
            {
                slot.take();
            }
            return;
        }
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let mut slot = sessions.upload.lock().await;
                if slot
                    .as_ref()
                    .is_some_and(|session| session.id == session_id)
                {
                    slot.take();
                }
            });
        }
    }
}

/// Remove the upload slot only if it still holds `id`, cancelling any pending
/// decision or in-flight body belonging to it.
async fn clear_session(state: &ServerState, id: &str) -> bool {
    let mut slot = state.sessions.upload.lock().await;
    if slot.as_ref().is_some_and(|session| session.id == id) {
        if let Some(session) = slot.take() {
            session.cancel.cancel();
        }
        true
    } else {
        false
    }
}

async fn timeout_short(request: Request, next: Next) -> Response {
    match tokio::time::timeout(Duration::from_secs(15), next.run(request)).await {
        Ok(response) => response,
        Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
    }
}

async fn timeout_decision(request: Request, next: Next) -> Response {
    match tokio::time::timeout(Duration::from_secs(90), next.run(request)).await {
        Ok(response) => response,
        Err(_) => StatusCode::REQUEST_TIMEOUT.into_response(),
    }
}

fn error(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(ErrorResponse::new(message))).into_response()
}

fn forbidden(message: &str) -> Response {
    error(StatusCode::FORBIDDEN, message)
}

async fn check_pin(
    state: &ServerState,
    query: &HashMap<String, String>,
    ip: IpAddr,
) -> Option<Response> {
    let pin = state.pin.read().await.clone();
    let candidate = query.get("pin").map(String::as_str);
    match state.sessions.pins.check(pin.as_ref(), ip, candidate).await {
        PinCheck::NotRequired | PinCheck::Ok => None,
        PinCheck::Required => Some(error(StatusCode::UNAUTHORIZED, "PIN required")),
        PinCheck::Invalid => Some(error(StatusCode::UNAUTHORIZED, "Invalid PIN")),
        PinCheck::Blocked => Some(error(StatusCode::TOO_MANY_REQUESTS, "Too many requests")),
    }
}

/// `POST /api/localsend/v2/register`
async fn register(
    State(state): State<ServerState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(peer): Extension<PeerIdentity>,
    payload: Result<Json<Device>, JsonRejection>,
) -> Response {
    let Ok(Json(mut device)) = payload else {
        return error(StatusCode::BAD_REQUEST, "Invalid body");
    };
    let ip = addr.ip().to_canonical();
    if !state.sessions.register.check(ip).await {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many requests");
    }
    if let Some(cert) = &peer.cert_fingerprint {
        device.fingerprint = cert.clone();
    }
    if device.validate().is_err() {
        return error(StatusCode::BAD_REQUEST, "Invalid device record");
    }
    if device.fingerprint.is_empty() {
        return error(StatusCode::BAD_REQUEST, "Missing fingerprint");
    }
    let mut local = state.device.read().await.clone();
    if device.fingerprint.eq_ignore_ascii_case(&local.fingerprint) {
        return Json(local.info()).into_response();
    }
    let mut observed = addr;
    if device.port != 0 {
        observed.set_port(device.port);
    }
    let _ = state.events.send(ServerEvent::Register {
        addr: observed,
        device,
        cert_fingerprint: peer.cert_fingerprint,
    });
    local.download = *state.web.read().await == WebMode::Download;
    Json(local.info()).into_response()
}

/// `GET /api/localsend/v2/info` and the legacy `/v1/info`.
async fn info(State(state): State<ServerState>) -> Response {
    let mut device = state.device.read().await.clone();
    device.download = *state.web.read().await == WebMode::Download;
    Json(device.info()).into_response()
}

/// `POST /api/localsend/v2/prepare-upload`
async fn prepare_upload(
    State(state): State<ServerState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Extension(peer): Extension<PeerIdentity>,
    Query(query): Query<HashMap<String, String>>,
    payload: Result<Json<PrepareUploadRequest>, JsonRejection>,
) -> Response {
    let Ok(Json(request)) = payload else {
        return error(StatusCode::BAD_REQUEST, "Invalid body");
    };
    let ip = addr.ip().to_canonical();
    if !state.sessions.prepare.check(ip).await {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many requests");
    }
    if let Some(response) = check_pin(&state, &query, ip).await {
        return response;
    }
    if request.info.validate().is_err() {
        return error(StatusCode::BAD_REQUEST, "Invalid device record");
    }
    if request.files.is_empty() {
        return error(StatusCode::BAD_REQUEST, "No files offered");
    }
    if request.files.len() > state.limits.max_files {
        return error(StatusCode::BAD_REQUEST, "Too many files");
    }
    let mut total = 0u64;
    for file in request.files.values() {
        if file.size > state.limits.max_file_size {
            return error(StatusCode::BAD_REQUEST, "File too large");
        }
        if file.file_name.len() > 1024 {
            return error(StatusCode::BAD_REQUEST, "File name too long");
        }
        total = total.saturating_add(file.size);
    }
    if total > state.limits.max_total_size {
        return error(StatusCode::BAD_REQUEST, "Transfer too large");
    }
    if let Some(cert) = &peer.cert_fingerprint
        && !request.info.fingerprint.is_empty()
        && !request.info.fingerprint.eq_ignore_ascii_case(cert)
    {
        return forbidden("Fingerprint does not match the client certificate");
    }

    let session_id = uuid::Uuid::new_v4().to_string();
    let session_cancel = CancellationToken::new();
    let files: BTreeMap<String, SessionFile> = request
        .files
        .iter()
        .map(|(id, dto)| {
            (
                id.clone(),
                SessionFile {
                    dto: dto.clone(),
                    token: uuid::Uuid::new_v4().to_string(),
                    status: FileStatus::Pending,
                    attempts: 0,
                },
            )
        })
        .collect();

    {
        let mut slot = state.sessions.upload.lock().await;
        if slot.is_some() {
            return error(StatusCode::CONFLICT, "Blocked by another session");
        }
        *slot = Some(UploadSession {
            id: session_id.clone(),
            sender_ip: ip,
            sender_alias: request.info.alias.clone(),
            files,
            last_activity: Instant::now(),
            cancel: session_cancel.clone(),
        });
    }
    let mut pending_guard = Some(PendingGuard {
        sessions: state.sessions.clone(),
        session_id: session_id.clone(),
        armed: true,
    });

    if state.incoming_policy == IncomingPolicy::Reject
        && !state
            .incoming_available
            .load(std::sync::atomic::Ordering::Acquire)
    {
        clear_session(&state, &session_id).await;
        return forbidden("No application is accepting transfers");
    }

    let (decision_tx, decision_rx) = oneshot::channel();
    let incoming = IncomingRequest {
        sender_alias: request.info.alias.clone(),
        sender_fingerprint: peer.cert_fingerprint.clone(),
        sender_addr: addr,
        files: request.files.clone(),
        decision: decision_tx,
    };
    if state.incoming.try_send(incoming).is_err() {
        clear_session(&state, &session_id).await;
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many pending requests");
    }

    let decision = tokio::select! {
        _ = session_cancel.cancelled() => {
            clear_session(&state, &session_id).await;
            return forbidden("Cancelled");
        }
        result = tokio::time::timeout(state.limits.decision_timeout, decision_rx) => {
            match result {
                Ok(Ok(decision)) => decision,
                Ok(Err(_)) => {
                    clear_session(&state, &session_id).await;
                    return error(StatusCode::INTERNAL_SERVER_ERROR, "Transfer cancelled");
                }
                Err(_) => {
                    clear_session(&state, &session_id).await;
                    return error(StatusCode::INTERNAL_SERVER_ERROR, "Decision timed out");
                }
            }
        }
    };

    let accepted = match decision {
        super::Decision::Reject => {
            clear_session(&state, &session_id).await;
            return forbidden("Rejected");
        }
        super::Decision::Accept(ids) => ids,
    };

    let mut slot = state.sessions.upload.lock().await;
    let Some(session) = slot.as_mut().filter(|session| session.id == session_id) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Session disappeared");
    };
    session.files.retain(|id, _| accepted.contains(id));
    if session.files.is_empty() {
        *slot = None;
        return StatusCode::NO_CONTENT.into_response();
    }
    session.last_activity = Instant::now();
    let files = session
        .files
        .iter()
        .map(|(id, file)| (id.clone(), file.token.clone()))
        .collect();
    drop(slot);
    if let Some(guard) = pending_guard.take() {
        guard.disarm();
    }
    Json(PrepareUploadResponse { session_id, files }).into_response()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadParams {
    session_id: Option<String>,
    file_id: Option<String>,
    token: Option<String>,
}

/// `POST /api/localsend/v2/upload`
async fn upload(
    State(state): State<ServerState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(params): Query<UploadParams>,
    body: Body,
) -> Response {
    let (Some(session_id), Some(file_id), Some(token)) =
        (params.session_id, params.file_id, params.token)
    else {
        return error(StatusCode::BAD_REQUEST, "Missing parameters");
    };
    let ip = addr.ip().to_canonical();

    let (dto, session_cancel) = {
        let mut slot = state.sessions.upload.lock().await;
        let Some(session) = slot.as_mut() else {
            return forbidden("Invalid session");
        };
        if session.id != session_id || session.sender_ip != ip {
            return forbidden("Invalid session or IP address");
        }
        let Some(file) = session.files.get_mut(&file_id) else {
            return forbidden("Invalid file id");
        };
        if file.token != token {
            return forbidden("Invalid token");
        }
        match file.status {
            FileStatus::Pending => {
                file.status = FileStatus::InProgress;
                file.attempts = file.attempts.saturating_add(1);
                (file.dto.clone(), session.cancel.clone())
            }
            FileStatus::InProgress => {
                return error(StatusCode::CONFLICT, "File upload already in progress");
            }
            FileStatus::Finished | FileStatus::Failed => {
                return forbidden("File already finished");
            }
        }
    };

    let upload_guard = UploadGuard {
        sessions: state.sessions.clone(),
        events: state.events.clone(),
        session_id: session_id.clone(),
        file_id: file_id.clone(),
        armed: true,
    };

    let events = state.events.clone();
    let progress_session = session_id.clone();
    let progress_file = file_id.clone();
    let options = SaveOptions {
        root: &state.download_dir,
        file_name: &dto.file_name,
        expected_size: dto.size,
        expected_sha256: dto.sha256.as_deref(),
        modified: dto.metadata.as_ref().and_then(|m| m.modified.as_deref()),
        stall_timeout: state.limits.stall_timeout,
    };
    let result = tokio::select! {
        _ = session_cancel.cancelled() => Err(crate::error::SaveError::Body(
            "session cancelled".to_owned(),
        )),
        result = save_body(body, options, move |bytes| {
            let _ = events.send(ServerEvent::Progress {
                session_id: progress_session.clone(),
                file_id: progress_file.clone(),
                bytes,
            });
        }) => result,
    };
    upload_guard.fail();

    match result {
        Ok(saved) => {
            tracing::info!(
                session = %session_id,
                file = %file_id,
                path = %saved.path.display(),
                size = saved.size,
                "file received"
            );
            let complete = {
                let mut slot = state.sessions.upload.lock().await;
                let complete = slot
                    .as_mut()
                    .filter(|session| session.id == session_id)
                    .map(|session| session.finish_file(&file_id, true))
                    .unwrap_or(false);
                if complete {
                    slot.take();
                }
                complete
            };
            if complete {
                let _ = state.events.send(ServerEvent::SessionEnded {
                    session_id,
                    reason: SessionEndReason::Finished,
                });
            }
            StatusCode::OK.into_response()
        }
        Err(e) => {
            let complete = match &e {
                crate::error::SaveError::ChecksumMismatch => {
                    let mut slot = state.sessions.upload.lock().await;
                    let complete = match slot.as_mut() {
                        Some(session) if session.id == session_id => {
                            if session.retry_file(&file_id) {
                                false
                            } else {
                                session.finish_file(&file_id, false)
                            }
                        }
                        _ => false,
                    };
                    if complete {
                        slot.take();
                    }
                    drop(slot);
                    if complete {
                        let _ = state.events.send(ServerEvent::SessionEnded {
                            session_id: session_id.clone(),
                            reason: SessionEndReason::Failed,
                        });
                    }
                    tracing::warn!(session = %session_id, file = ?file_id, "checksum mismatch");
                    return error(StatusCode::UNPROCESSABLE_ENTITY, "Checksum mismatch");
                }
                other => {
                    tracing::warn!(session = %session_id, file = ?file_id, error = %other, "upload failed");
                    let mut slot = state.sessions.upload.lock().await;
                    let complete = slot
                        .as_mut()
                        .filter(|session| session.id == session_id)
                        .map(|session| session.finish_file(&file_id, false))
                        .unwrap_or(false);
                    if complete {
                        slot.take();
                    }
                    complete
                }
            };
            if complete {
                let _ = state.events.send(ServerEvent::SessionEnded {
                    session_id,
                    reason: SessionEndReason::Failed,
                });
            }
            match e {
                crate::error::SaveError::SizeMismatch { .. }
                | crate::error::SaveError::InvalidPath(_)
                | crate::error::SaveError::Body(_) => {
                    error(StatusCode::BAD_REQUEST, "Invalid upload")
                }
                _ => error(StatusCode::INTERNAL_SERVER_ERROR, "Could not save file"),
            }
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CancelParams {
    session_id: Option<String>,
}

/// `POST /api/localsend/v2/cancel`
async fn cancel(
    State(state): State<ServerState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(params): Query<CancelParams>,
) -> Response {
    let ip = addr.ip().to_canonical();
    let mut slot = state.sessions.upload.lock().await;
    let matches = slot.as_ref().is_some_and(|session| {
        session.sender_ip == ip
            && params
                .session_id
                .as_ref()
                .is_none_or(|id| &session.id == id)
    });
    if matches && let Some(session) = slot.take() {
        session.cancel.cancel();
        let _ = state.events.send(ServerEvent::SessionEnded {
            session_id: session.id,
            reason: SessionEndReason::Cancelled,
        });
    } else if let Some(session_id) = params.session_id {
        let _ = state
            .events
            .send(ServerEvent::CancelReceived { ip, session_id });
    }
    StatusCode::OK.into_response()
}

/// `POST /api/localsend/v2/prepare-download`
async fn prepare_download(
    State(state): State<ServerState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let ip = addr.ip().to_canonical();
    if *state.web.read().await != WebMode::Download {
        return forbidden("Download API is disabled");
    }

    {
        let mut downloads = state.sessions.downloads.lock().await;
        if let Some(session) = downloads.get_mut(&ip)
            && session.accepted
            && query.get("sessionId").is_some_and(|id| id == &session.id)
        {
            session.last_activity = Instant::now();
            let share = state.share.read().await.clone().unwrap_or_default();
            let device = state.device.read().await.clone();
            return Json(PrepareDownloadResponse {
                info: device.info(),
                session_id: session.id.clone(),
                files: share.files,
            })
            .into_response();
        }
    }

    if let Some(response) = check_pin(&state, &query, ip).await {
        return response;
    }

    let Some(share) = state.share.read().await.clone() else {
        return forbidden("Nothing is shared");
    };
    let session_id = uuid::Uuid::new_v4().to_string();
    {
        let mut downloads = state.sessions.downloads.lock().await;
        downloads.insert(
            ip,
            super::session::DownloadSession {
                id: session_id.clone(),
                accepted: true,
                last_activity: Instant::now(),
            },
        );
    }
    let device = state.device.read().await.clone();
    Json(PrepareDownloadResponse {
        info: device.info(),
        session_id,
        files: share.files,
    })
    .into_response()
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DownloadParams {
    session_id: Option<String>,
    file_id: Option<String>,
}

/// `GET /api/localsend/v2/download`
async fn download(
    State(state): State<ServerState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    Query(params): Query<DownloadParams>,
) -> Response {
    let (Some(session_id), Some(file_id)) = (params.session_id, params.file_id) else {
        return error(StatusCode::BAD_REQUEST, "Missing parameters");
    };
    let ip = addr.ip().to_canonical();
    {
        let downloads = state.sessions.downloads.lock().await;
        match downloads.get(&ip) {
            Some(session) if session.accepted && session.id == session_id => {}
            _ => return forbidden("Invalid session"),
        }
    }
    let Some(share) = state.share.read().await.clone() else {
        return forbidden("Nothing is shared");
    };
    let (Some(metadata), Some(path)) = (share.files.get(&file_id), share.paths.get(&file_id))
    else {
        return forbidden("Invalid file id");
    };
    let file = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(e) => {
            tracing::warn!(path = %path.display(), error = %e, "cannot open shared file");
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Could not open file");
        }
    };
    let stream = tokio_util::io::ReaderStream::new(file);
    let file_name = metadata.file_name.replace('/', "-");
    let disposition = format!(
        "attachment; filename=\"{}\"",
        percent_encoding::utf8_percent_encode(&file_name, CONTENT_DISPOSITION_ENCODE_SET)
    );

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, &metadata.file_type)
        .header(header::CONTENT_LENGTH, metadata.size)
        .header(header::CONTENT_DISPOSITION, disposition)
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response())
}

/// `GET /` browser download page.
async fn index(State(state): State<ServerState>) -> Response {
    if *state.web.read().await != WebMode::Download {
        return forbidden("Download page is disabled");
    }
    let device = state.device.read().await.clone();
    let alias = escape_html(&device.alias);
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{alias}</title><style>\
         body{{font-family:system-ui,sans-serif;margin:0;padding:2rem;background:#111;color:#eee}}\
         h1{{font-size:1.25rem}}ul{{list-style:none;padding:0}}li{{display:flex;justify-content:space-between;\
         gap:1rem;padding:.6rem 0;border-bottom:1px solid #333}}a{{color:#8ab4f8;text-decoration:none}}\
         span{{color:#999}}#status{{color:#999}}\
         </style></head><body><h1>{alias}</h1><p id=\"status\">Loading...</p><ul id=\"list\"></ul>\
         <script>\
         const pin = new URLSearchParams(location.search).get('pin');\
         const status = document.getElementById('status');\
         function size(n){{const u=['B','KiB','MiB','GiB','TiB'];let i=0;while(n>=1024&&i<u.length-1){{n/=1024;i++}}\
         return i===0?n+' B':n.toFixed(1)+' '+u[i]}}\
         async function load(){{\
           const url='/api/localsend/v2/prepare-download'+(pin?'?pin='+encodeURIComponent(pin):'');\
           const res=await fetch(url,{{method:'POST'}});\
           if(res.status===401){{const p=prompt('PIN required');if(p)location.search='?pin='+encodeURIComponent(p);\
             else status.textContent='PIN required';return}}\
           if(!res.ok){{status.textContent='Unavailable';return}}\
           const data=await res.json();\
           const list=document.getElementById('list');\
           for(const [id,f] of Object.entries(data.files)){{\
             const li=document.createElement('li');\
             const a=document.createElement('a');\
             a.href='/api/localsend/v2/download?sessionId='+encodeURIComponent(data.sessionId)+\
               '&fileId='+encodeURIComponent(id);\
             a.textContent=f.fileName;\
             const s=document.createElement('span');s.textContent=size(f.size);\
             li.append(a,s);list.append(li);}}\
           status.textContent='';}}\
         load();\
         </script></body></html>"
    );
    Html(html).into_response()
}

fn escape_html(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}
