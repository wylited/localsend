//! Peer discovery over IPv4 multicast, with a TTL/LRU peer store.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use socket2::{Domain, Protocol as SocketProtocol, Socket, Type};
use tokio::{
    net::UdpSocket,
    sync::{RwLock, watch},
};
use tokio_util::{sync::CancellationToken, task::TaskTracker};

use crate::{
    Identity, Result,
    client::PeerClient,
    model::{Device, MULTICAST_IPV4, Protocol},
};

/// A discovered peer.
#[derive(Debug, Clone)]
pub struct Peer {
    /// Certificate fingerprint (uppercase hex).
    pub id: String,
    /// Display name.
    pub alias: String,
    /// Full device record.
    pub device: Device,
    /// Best known address.
    pub addr: SocketAddr,
    /// Transport.
    pub protocol: Protocol,
    /// Last time the peer was seen.
    pub last_seen: Instant,
    /// Whether the peer was confirmed over TLS.
    pub verified: bool,
}

impl Peer {
    /// Display label used by the CLI.
    pub fn label(&self) -> String {
        format!("{} ({})", self.alias, self.addr)
    }
}

/// A TTL/LRU peer table with a watch channel for observers.
#[derive(Clone)]
pub struct PeerStore {
    inner: Arc<RwLock<HashMap<String, Peer>>>,
    watch: watch::Sender<Vec<Peer>>,
    max: usize,
    ttl: Duration,
}

impl PeerStore {
    /// Create a store.
    pub fn new(max: usize, ttl: Duration) -> Self {
        let (watch, _) = watch::channel(Vec::new());
        Self {
            inner: Arc::new(RwLock::new(HashMap::new())),
            watch,
            max,
            ttl,
        }
    }

    /// Insert or refresh a peer.
    ///
    /// Unverified records never downgrade a verified peer: they cannot change
    /// its address or protocol, which would let a LAN attacker redirect a
    /// pinned transfer or force it onto plaintext.
    pub async fn upsert(&self, peer: Peer) {
        let mut map = self.inner.write().await;
        let now = Instant::now();
        map.retain(|_, p| now.duration_since(p.last_seen) < self.ttl);
        if let Some(existing) = map.get(&peer.id) {
            let downgrade = (existing.verified && !peer.verified)
                || (existing.protocol == Protocol::Https && peer.protocol == Protocol::Http);
            if downgrade {
                let mut keep = existing.clone();
                keep.last_seen = now;
                map.insert(peer.id.clone(), keep);
                self.publish(&map);
                return;
            }
        }
        map.insert(peer.id.clone(), peer);
        while map.len() > self.max {
            let Some(oldest) = map
                .iter()
                .min_by_key(|(_, p)| p.last_seen)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            map.remove(&oldest);
        }
        self.publish(&map);
    }

    fn publish(&self, map: &HashMap<String, Peer>) {
        let mut peers: Vec<Peer> = map.values().cloned().collect();
        peers.sort_by(|a, b| a.alias.cmp(&b.alias));
        let _ = self.watch.send(peers);
    }

    /// Snapshot of live peers.
    pub async fn snapshot(&self) -> Vec<Peer> {
        let map = self.inner.read().await;
        let now = Instant::now();
        let mut peers: Vec<Peer> = map
            .values()
            .filter(|p| now.duration_since(p.last_seen) < self.ttl)
            .cloned()
            .collect();
        peers.sort_by(|a, b| a.alias.cmp(&b.alias));
        peers
    }

    /// Look up a peer by fingerprint.
    pub async fn get(&self, id: &str) -> Option<Peer> {
        let map = self.inner.read().await;
        map.get(id)
            .filter(|peer| peer.last_seen.elapsed() < self.ttl)
            .cloned()
    }

    /// Resolve a peer by fingerprint, alias (case-insensitive) or address.
    pub async fn resolve(&self, needle: &str) -> Option<Peer> {
        let needle = needle.trim();
        let peers = self.snapshot().await;
        peers
            .iter()
            .find(|p| p.id.eq_ignore_ascii_case(needle))
            .or_else(|| peers.iter().find(|p| p.alias.eq_ignore_ascii_case(needle)))
            .or_else(|| {
                peers.iter().find(|p| {
                    p.addr.to_string() == needle
                        || p.addr.ip().to_string() == needle
                        || p.addr.port().to_string() == needle
                })
            })
            .cloned()
    }

    /// Remove a peer.
    pub async fn remove(&self, id: &str) {
        let mut map = self.inner.write().await;
        map.remove(id);
        let peers: Vec<Peer> = map.values().cloned().collect();
        let _ = self.watch.send(peers);
    }

    /// Subscribe to peer-table updates.
    pub fn subscribe(&self) -> watch::Receiver<Vec<Peer>> {
        self.watch.subscribe()
    }
}

/// Handle for the discovery tasks.
pub struct DiscoveryHandle {
    tracker: TaskTracker,
}

impl DiscoveryHandle {
    /// Wait for discovery to stop.
    pub async fn wait(self) {
        self.tracker.close();
        self.tracker.wait().await;
    }
}

/// Start announcing and listening on the multicast group.
pub async fn start(
    device: Arc<RwLock<Device>>,
    identity: Identity,
    store: PeerStore,
    port: u16,
    interval: Duration,
    cancel: CancellationToken,
) -> Result<DiscoveryHandle> {
    let socket = multicast_socket(port)?;
    let socket = Arc::new(UdpSocket::from_std(socket)?);
    let tracker = TaskTracker::new();

    {
        let socket = socket.clone();
        let device = device.clone();
        let cancel = cancel.clone();
        tracker.spawn(async move {
            let group = SocketAddrV4::new(MULTICAST_IPV4, port);
            const BURST: [Duration; 3] = [
                Duration::from_millis(100),
                Duration::from_millis(500),
                Duration::from_secs(2),
            ];
            let mut burst_step = 0usize;
            loop {
                let mut current = device.read().await.clone();
                current.announce = Some(true);
                let payload = match current.to_json() {
                    Ok(json) => json,
                    Err(e) => {
                        tracing::warn!(error = %e, "cannot encode announcement");
                        continue;
                    }
                };
                send_announcement(&socket, payload.as_bytes(), group).await;
                let delay = match BURST.get(burst_step) {
                    Some(delay) => {
                        burst_step += 1;
                        *delay
                    }
                    None => interval + Duration::from_millis(u64::from(nanos_jitter())),
                };
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = tokio::time::sleep(delay) => {}
                }
            }
        });
    }

    {
        let socket = socket.clone();
        let cancel = cancel.clone();
        let store = store.clone();
        let identity = identity.clone();
        let our_fingerprint = device.read().await.fingerprint.clone();
        let reply_slots = Arc::new(tokio::sync::Semaphore::new(8));
        let mut recent: HashMap<IpAddr, Instant> = HashMap::new();
        tracker.spawn(async move {
            let mut buffer = vec![0u8; 64 * 1024];
            loop {
                let received = tokio::select! {
                    _ = cancel.cancelled() => break,
                    received = socket.recv_from(&mut buffer) => received,
                };
                let Ok((size, src)) = received else {
                    continue;
                };
                let Ok(peer) = serde_json::from_slice::<Device>(&buffer[..size]) else {
                    continue;
                };
                if peer.fingerprint.is_empty()
                    || peer.fingerprint.eq_ignore_ascii_case(&our_fingerprint)
                    || peer.validate().is_err()
                {
                    continue;
                }
                let mut addr = src;
                if peer.port != 0 {
                    addr.set_port(peer.port);
                }
                let protocol = peer.protocol;
                let entry = Peer {
                    id: peer.fingerprint.clone(),
                    alias: peer.alias.clone(),
                    device: peer.clone(),
                    addr,
                    protocol,
                    last_seen: Instant::now(),
                    // A UDP announcement is unauthenticated; only a completed
                    // register handshake marks a peer as reachable over TLS.
                    verified: false,
                };
                store.upsert(entry).await;

                let source_ip = src.ip().to_canonical();
                if peer.announce != Some(true) || protocol != Protocol::Https || !is_lan(source_ip)
                {
                    continue;
                }
                // Bound reflection/SSRF: at most one register reply per source
                // per 30 s, a small concurrency budget, and LAN-only targets.
                let now = Instant::now();
                if recent
                    .get(&source_ip)
                    .is_some_and(|seen| now.duration_since(*seen) < Duration::from_secs(30))
                {
                    continue;
                }
                if recent.len() > 256 {
                    recent.retain(|_, seen| now.duration_since(*seen) < Duration::from_secs(30));
                }
                recent.insert(source_ip, now);
                let Ok(reply_permit) = reply_slots.clone().try_acquire_owned() else {
                    continue;
                };
                {
                    let identity = identity.clone();
                    let store = store.clone();
                    let device = device.clone();
                    let peer_device = peer.clone();
                    let expected =
                        (protocol == Protocol::Https).then(|| peer_device.fingerprint.clone());
                    tokio::spawn(async move {
                        let _reply_permit = reply_permit;
                        match PeerClient::new(addr, protocol, &identity, expected.as_deref()) {
                            Ok(client) => match client.register(&device.read().await.clone()).await
                            {
                                Ok(_) => {
                                    store
                                        .upsert(Peer {
                                            id: peer_device.fingerprint.clone(),
                                            alias: peer_device.alias.clone(),
                                            device: peer_device,
                                            addr,
                                            protocol,
                                            last_seen: Instant::now(),
                                            verified: protocol == Protocol::Https,
                                        })
                                        .await;
                                }
                                Err(e) => {
                                    tracing::debug!(%addr, error = %e, "register reply failed");
                                }
                            },
                            Err(e) => tracing::debug!(error = %e, "client build failed"),
                        }
                    });
                }
            }
        });
    }

    Ok(DiscoveryHandle { tracker })
}

fn nanos_jitter() -> u32 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() % 500)
        .unwrap_or(0)
}

fn multicast_socket(port: u16) -> Result<std::net::UdpSocket> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(SocketProtocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    {
        let _ = socket.set_reuse_port(true);
    }
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port).into())?;
    socket.set_multicast_loop_v4(true)?;
    socket.set_multicast_ttl_v4(1)?;

    let mut joined = false;
    if let Ok(interfaces) = if_addrs::get_if_addrs() {
        for interface in interfaces {
            if interface.is_loopback() {
                continue;
            }
            if let IpAddr::V4(ip) = interface.ip() {
                match socket.join_multicast_v4(&MULTICAST_IPV4, &ip) {
                    Ok(()) => joined = true,
                    Err(e) => tracing::debug!(%ip, error = %e, "multicast join failed"),
                }
            }
        }
    }
    if !joined {
        socket.join_multicast_v4(&MULTICAST_IPV4, &Ipv4Addr::UNSPECIFIED)?;
    }
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

/// Send one announcement per IPv4 interface.
///
/// Binding a wildcard socket joins the group everywhere but otherwise lets the
/// routing table pick a single egress interface, which is wrong on multi-homed
/// hosts. `IP_MULTICAST_IF` is set before each send; when that is unavailable
/// the datagram still goes out once via the default route.
async fn send_announcement(socket: &UdpSocket, payload: &[u8], group: SocketAddrV4) {
    #[cfg(unix)]
    {
        let mut sent = false;
        if let Ok(interfaces) = if_addrs::get_if_addrs() {
            for interface in interfaces {
                let IpAddr::V4(ip) = interface.ip() else {
                    continue;
                };
                let sock = socket2::SockRef::from(socket);
                if sock.set_multicast_if_v4(&ip).is_err() {
                    continue;
                }
                match socket.send_to(payload, group).await {
                    Ok(_) => sent = true,
                    Err(error) => tracing::debug!(%error, "multicast send failed"),
                }
            }
        }
        if sent {
            return;
        }
    }
    if let Err(error) = socket.send_to(payload, group).await {
        tracing::debug!(%error, "multicast send failed");
    }
}

/// Whether an address is on a local/private network (the protocol's scope).
fn is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
    }
}

/// First non-loopback IPv4 address, used for display.
pub fn local_ipv4() -> Option<Ipv4Addr> {
    if_addrs::get_if_addrs().ok()?.into_iter().find_map(|i| {
        if i.is_loopback() {
            return None;
        }
        match i.ip() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::PROTOCOL_VERSION;

    fn device(fingerprint: &str, alias: &str) -> Device {
        Device {
            alias: alias.into(),
            version: PROTOCOL_VERSION.into(),
            device_model: None,
            device_type: None,
            fingerprint: fingerprint.into(),
            port: 53317,
            protocol: Protocol::Https,
            download: false,
            announce: Some(true),
        }
    }

    #[tokio::test]
    async fn store_resolves_alias_and_id_and_prunes() {
        let store = PeerStore::new(2, Duration::from_secs(60));
        store
            .upsert(Peer {
                id: "AAA".into(),
                alias: "laptop".into(),
                device: device("AAA", "laptop"),
                addr: "192.0.2.1:53317".parse().unwrap(),
                protocol: Protocol::Https,
                last_seen: Instant::now(),
                verified: true,
            })
            .await;
        assert_eq!(store.resolve("laptop").await.unwrap().id, "AAA");
        assert_eq!(store.resolve("aaa").await.unwrap().id, "AAA");
        assert_eq!(store.resolve("192.0.2.1").await.unwrap().id, "AAA");
        assert!(store.resolve("nope").await.is_none());
    }

    #[tokio::test]
    async fn verified_peer_cannot_be_downgraded_or_redirected() {
        let store = PeerStore::new(8, Duration::from_secs(60));
        let mut verified_peer = Peer {
            id: "AAA".into(),
            alias: "laptop".into(),
            device: device("AAA", "laptop"),
            addr: "192.0.2.1:53317".parse().unwrap(),
            protocol: Protocol::Https,
            last_seen: Instant::now(),
            verified: true,
        };
        verified_peer.device.protocol = Protocol::Https;
        store.upsert(verified_peer).await;

        let mut forged = Peer {
            id: "AAA".into(),
            alias: "laptop".into(),
            device: device("AAA", "laptop"),
            addr: "198.51.100.9:4444".parse().unwrap(),
            protocol: Protocol::Http,
            last_seen: Instant::now(),
            verified: false,
        };
        forged.device.protocol = Protocol::Http;
        store.upsert(forged).await;

        let kept = store.get("AAA").await.unwrap();
        assert_eq!(kept.addr, "192.0.2.1:53317".parse().unwrap());
        assert_eq!(kept.protocol, Protocol::Https);
        assert!(kept.verified);
    }

    #[tokio::test]
    async fn store_caps_entries() {
        let store = PeerStore::new(1, Duration::from_secs(60));
        for i in 0..3 {
            let id = format!("ID{i}");
            store
                .upsert(Peer {
                    id: id.clone(),
                    alias: id.clone(),
                    device: device(&id, &id),
                    addr: "192.0.2.1:53317".parse().unwrap(),
                    protocol: Protocol::Https,
                    last_seen: Instant::now(),
                    verified: false,
                })
                .await;
        }
        assert_eq!(store.snapshot().await.len(), 1);
    }
}
