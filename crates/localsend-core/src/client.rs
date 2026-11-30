//! Outbound LocalSend client with per-peer certificate pinning.

use std::{net::SocketAddr, time::Duration};

use futures_util::StreamExt;
use reqwest::redirect::Policy;

const MAX_JSON_RESPONSE: usize = 256 * 1024;
const MAX_ERROR_BODY: usize = 8 * 1024;

use crate::{
    Error, Identity, Result,
    error::StatusError,
    model::{
        Device, DeviceInfo, ErrorResponse, PrepareDownloadResponse, PrepareUploadRequest,
        PrepareUploadResponse, Protocol,
    },
};

/// Events emitted while sending.
#[derive(Debug, Clone)]
pub enum TransferEvent {
    /// Bytes uploaded for one file.
    Progress {
        /// Session id.
        session_id: String,
        /// File id.
        file_id: String,
        /// Cumulative bytes.
        bytes: u64,
    },
    /// The session finished.
    Finished {
        /// Session id.
        session_id: String,
    },
    /// The session failed.
    Failed {
        /// Session id.
        session_id: String,
        /// Reason.
        error: String,
    },
}

/// A client bound to one peer address and fingerprint.
#[derive(Clone)]
pub struct PeerClient {
    client: reqwest::Client,
    base: String,
}

impl std::fmt::Debug for PeerClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerClient")
            .field("base", &self.base)
            .finish()
    }
}

impl PeerClient {
    /// Build a client.
    ///
    /// `expected_fingerprint` pins the peer certificate; `None` performs
    /// trust-on-first-use for discovery.
    pub fn new(
        addr: SocketAddr,
        protocol: Protocol,
        identity: &Identity,
        expected_fingerprint: Option<&str>,
    ) -> Result<Self> {
        let tls = identity.client_config(expected_fingerprint)?;
        let client = reqwest::Client::builder()
            .use_preconfigured_tls((*tls).clone())
            .no_proxy()
            .redirect(Policy::none())
            .http1_only()
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(30))
            .build()
            .map_err(|e| Error::Config(e.to_string()))?;
        Ok(Self {
            client,
            base: format!("{}://{addr}", protocol.as_str()),
        })
    }

    /// `POST /api/localsend/v2/register`
    pub async fn register(&self, device: &Device) -> Result<DeviceInfo> {
        let response = self
            .client
            .post(format!("{}/api/localsend/v2/register", self.base))
            .json(device)
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(reqwest_err)?;
        let response = check(response).await?;
        parse_json(response).await
    }

    /// `GET /api/localsend/v2/info`
    pub async fn info(&self) -> Result<DeviceInfo> {
        let response = self
            .client
            .get(format!("{}/api/localsend/v2/info", self.base))
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(reqwest_err)?;
        let response = check(response).await?;
        parse_json(response).await
    }

    /// `POST /api/localsend/v2/prepare-upload`
    pub async fn prepare_upload(
        &self,
        request: &PrepareUploadRequest,
        pin: Option<&str>,
    ) -> Result<PrepareUploadResponse> {
        let mut builder = self
            .client
            .post(format!("{}/api/localsend/v2/prepare-upload", self.base))
            .json(request)
            .timeout(Duration::from_secs(120));
        if let Some(pin) = pin {
            builder = builder.query(&[("pin", pin)]);
        }
        let response = builder.send().await.map_err(reqwest_err)?;
        if response.status() == reqwest::StatusCode::NO_CONTENT {
            return Err(Error::NoFiles);
        }
        let response = check(response).await?;
        parse_json(response).await
    }

    /// `POST /api/localsend/v2/upload` with a streaming body.
    pub async fn upload(
        &self,
        session_id: &str,
        file_id: &str,
        token: &str,
        body: reqwest::Body,
    ) -> Result<()> {
        let response = self
            .client
            .post(format!("{}/api/localsend/v2/upload", self.base))
            .query(&[
                ("sessionId", session_id),
                ("fileId", file_id),
                ("token", token),
            ])
            .body(body)
            .send()
            .await
            .map_err(reqwest_err)?;
        check(response).await?;
        Ok(())
    }

    /// Upload an in-memory payload.
    pub async fn upload_bytes(
        &self,
        session_id: &str,
        file_id: &str,
        token: &str,
        bytes: Vec<u8>,
    ) -> Result<()> {
        self.upload(session_id, file_id, token, reqwest::Body::from(bytes))
            .await
    }

    /// `POST /api/localsend/v2/cancel`
    pub async fn cancel(&self, session_id: &str) -> Result<()> {
        let response = self
            .client
            .post(format!("{}/api/localsend/v2/cancel", self.base))
            .query(&[("sessionId", session_id)])
            .timeout(Duration::from_secs(10))
            .send()
            .await
            .map_err(reqwest_err)?;
        check(response).await?;
        Ok(())
    }

    /// `POST /api/localsend/v2/prepare-download`
    pub async fn prepare_download(&self, pin: Option<&str>) -> Result<PrepareDownloadResponse> {
        let mut builder = self
            .client
            .post(format!("{}/api/localsend/v2/prepare-download", self.base))
            .timeout(Duration::from_secs(30));
        if let Some(pin) = pin {
            builder = builder.query(&[("pin", pin)]);
        }
        let response = builder.send().await.map_err(reqwest_err)?;
        let response = check(response).await?;
        parse_json(response).await
    }

    /// Download one shared file.
    pub async fn download(&self, session_id: &str, file_id: &str) -> Result<reqwest::Response> {
        let response = self
            .client
            .get(format!("{}/api/localsend/v2/download", self.base))
            .query(&[("sessionId", session_id), ("fileId", file_id)])
            .send()
            .await
            .map_err(reqwest_err)?;
        check(response).await
    }
}

fn reqwest_err(error: reqwest::Error) -> Error {
    // URLs carry `pin` and `token` query parameters; never format them.
    let error = error.without_url();
    if error.is_timeout() {
        Error::Timeout
    } else if error.is_connect() {
        Error::protocol(0, format!("connection failed: {error}"))
    } else {
        Error::protocol(0, error.to_string())
    }
}

async fn read_limited(response: reqwest::Response, limit: usize) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(Error::protocol(0, "response body too large"));
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(reqwest_err)?;
        if body.len() + chunk.len() > limit {
            return Err(Error::protocol(0, "response body too large"));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn parse_json<T: serde::de::DeserializeOwned>(response: reqwest::Response) -> Result<T> {
    let body = read_limited(response, MAX_JSON_RESPONSE).await?;
    serde_json::from_slice(&body).map_err(Error::from)
}

async fn check(response: reqwest::Response) -> Result<reqwest::Response> {
    let status = response.status();
    if status.is_success() {
        return Ok(response);
    }
    let body = read_limited(response, MAX_ERROR_BODY)
        .await
        .unwrap_or_default();
    let message = serde_json::from_slice::<ErrorResponse>(&body)
        .map(|e| e.message)
        .unwrap_or_else(|_| String::from_utf8_lossy(&body).into_owned());
    Err(StatusError {
        status: status.as_u16(),
        message: (!message.is_empty()).then_some(message),
    }
    .into())
}
