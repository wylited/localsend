# Migrating from `localsend` 0.2.x

The 0.4 overhaul replaces the callback-in-a-cloneable-struct design with an owned
node, typed transfers, and streaming I/O. The crate was renamed to
**`localsend-core`**; `localsend` stays unpublished to avoid colliding with the
official core crate.

## Mapping

| 0.2 / 0.3 | 0.4 |
|---|---|
| `Config::new()` + `LocalService::new(config)` | `Node::new(NodeConfig::new(alias, download_dir, data_dir))` |
| `LocalService::start() -> JoinSet<LocalTask>` | `Node::start().await -> RunningNode` |
| `LocalEvent` (single unbounded channel) | `IncomingRequest` mpsc (one consumer) + `broadcast::Receiver<ServerEvent>` + `watch` progress |
| `ReceiveRequest { tx: UnboundedSender<ReceiveDialog> }` | `IncomingRequest::accept(Accept::All)` / `.accept(Accept::Select(ids))` / `.reject()` |
| `service.send_file(peer, path)` | `node.send(Target::Peer(id)).files(paths).await?` |
| `service.send_text(peer, text)` | `node.send(Target::Addr(addr)).text(text).await?` |
| `service.cancel_upload(&id)` | `TransferHandle::cancel()` |
| `service.peers` (`Arc<RwLock<BTreeMap>>`) | `node.peers()` → `PeerStore::snapshot()/resolve()/subscribe()` |
| `service.stop()` | `node.shutdown().await` |
| `service.clear_peers()` | `PeerStore::remove(id)` / drop the node |
| `LocalEvent::Tick` | removed; use `TransferHandle::progress()` |
| `SendingType` | `SendBuilder::files` / `.text` |
| `Device::default()` | `Device::new(alias, port, protocol, fingerprint)`; the port/fingerprint come from the running node |

## Behavioural changes

- **Identity**: the fingerprint is the uppercase SHA-256 of the certificate DER
  (was the private-key PEM). Regenerating the identity breaks pairings; keep the
  data directory.
- **TLS**: `danger_accept_invalid_certs` is gone. Outbound connections pin the
  discovered fingerprint; inbound TLS requests a client certificate.
- **Files**: peer names are sanitized per path segment, written to `.part` files,
  size- and checksum-verified, then atomically renamed. Existing files are never
  overwritten (`name (2).ext`).
- **Sessions**: one inbound upload session at a time (409 otherwise), bound to the
  sender's IP, with per-file tokens, a 60 s decision timeout and a 10 min idle
  expiry.
- **Errors**: `localsend_core::Error` is `#[non_exhaustive]`; HTTP failures are
  `Error::Protocol { status, message }` and map 401/403/409/422/429 to typed
  variants.
- **Features**: `server`, `client`, `discovery` (default all). `discovery`
  implies `client`.

## Minimal before/after

```rust
// 0.2
let (service, mut rx) = LocalService::new(Config::new()?).await?;
let tasks = service.start().await;
tokio::spawn(async move { while let Some(event) = rx.recv().await { /* ... */ } });
service.send_file("fingerprint", path.into()).await?;

// 0.4
let mut node = Node::new(config)?.start().await?;
let mut incoming = node.take_incoming().unwrap();
tokio::spawn(async move {
    while let Some(request) = incoming.recv().await {
        request.accept(Accept::All)?;
    }
});
node.send(Target::Peer("fingerprint".into())).files(vec![path]).await?.wait().await?;
node.shutdown().await;
```
