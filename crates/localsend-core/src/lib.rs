//! A LocalSend v2.2 protocol engine.
//!
//! The crate is split into a transport-agnostic core ([`model`], [`identity`],
//! [`path`]) and feature-gated protocol surfaces:
//!
//! - `server`: the receiver side (HTTP/HTTPS upload and download APIs)
//! - `client`: the sender side (discovery-assisted transfer client)
//! - `discovery`: multicast and HTTP peer discovery
//!
//! All three are enabled by default. A library consumer that only sends files
//! can disable `server` to avoid pulling in the HTTP server stack.
//!
//! # Security model
//!
//! Peers identify each other by the SHA-256 of their self-signed certificate
//! (uppercase hex), pinned on first use. Peer-supplied file names are sanitized
//! and never allowed to escape the download directory. Upload bodies are
//! streamed to disk with exact-size and checksum enforcement.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod config;
pub mod error;
pub mod identity;
pub mod model;
pub mod path;

#[cfg(feature = "server")]
pub mod server;

#[cfg(feature = "client")]
pub mod client;

#[cfg(feature = "discovery")]
pub mod discovery;

#[cfg(all(feature = "server", feature = "client", feature = "discovery"))]
pub mod node;

pub use config::{IncomingPolicy, Limits, NodeConfig, Pin, WebMode};
pub use error::{Error, Result, SaveError, StatusError};
pub use identity::{Identity, fingerprint_from_der};
pub use model::{
    DEFAULT_PORT, Device, DeviceInfo, DeviceType, ErrorResponse, FileMetadata, FileMetadataExt,
    MULTICAST_IPV4, MULTICAST_IPV6, PROTOCOL_VERSION, PrepareDownloadResponse,
    PrepareUploadRequest, PrepareUploadResponse, Protocol,
};

#[cfg(feature = "client")]
pub use client::TransferEvent;
#[cfg(feature = "discovery")]
pub use discovery::{Peer, PeerStore};
#[cfg(all(feature = "server", feature = "client", feature = "discovery"))]
pub use node::{
    Node, RunningNode, SendBuilder, Target, TransferHandle, TransferProgress, TransferSummary,
    Trust,
};
#[cfg(feature = "server")]
pub use server::{Accept, IncomingRequest, ServerEvent, SessionEndReason};
