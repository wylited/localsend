# localsend-rs

A Rust implementation of the [LocalSend](https://localsend.org) **v2.2** protocol:
a protocol engine, an ergonomic CLI, and a long-running daemon. Interoperates with the
official LocalSend app and other implementations on the same LAN.

```
crates/localsend-core    library: identity/TLS, discovery, upload + download APIs
crates/localsend-cli     bin `localsend`: send, receive, devices, link, config
crates/localsend-daemon  bin `localsend-daemon`: background node with a JSON IPC socket
```

## What works

| Area | Status |
|---|---|
| Multicast discovery (`224.0.0.167:53317`, per-interface join) | yes |
| HTTP registration + `/v2/info` + legacy `/v1/info` | yes |
| Upload API: `prepare-upload`, `upload`, `cancel` | yes |
| Download API: `prepare-download`, `download`, browser page | yes |
| PIN (401), 3-strike 429, constant-time compare | yes |
| Checksum verification (422) with retry cap | yes |
| Single-session 409 blocking, sender-IP binding, per-file tokens | yes |
| Streaming uploads/downloads, constant memory | yes |
| TLS with self-signed identity, mTLS, SHA-256 certificate pinning | yes |
| Safe file names (traversal, symlinks, collisions), atomic writes | yes |
| Protocol v3 / WebRTC / GUI | not implemented (v3 is still a draft) |

## Library

```rust
use localsend_core::{Accept, Node, NodeConfig, Target};

let config = NodeConfig::new("laptop", "/home/me/Downloads", "/home/me/.local/share/localsend");
let mut node = Node::new(config)?.start().await?;

// Receive.
let mut incoming = node.take_incoming().unwrap();
tokio::spawn(async move {
    while let Some(request) = incoming.recv().await {
        println!("{} offers {} file(s)", request.sender_alias, request.files.len());
        request.accept(Accept::All)?;
    }
});

// Send to a discovered peer (or Target::Addr for a direct address).
if let Some(peer) = node.resolve("phone").await {
    let transfer = node.send(Target::Peer(peer.id)).files(vec!["photo.jpg".into()]).await?;
    transfer.wait().await?;
}
```

`Node::new` loads (or creates) the device identity, so the certificate fingerprint — and therefore
pairings — stays stable across restarts. `RunningNode::shutdown().await` performs a graceful stop;
dropping a node only aborts tasks.

### Security model

- Identity: self-signed ECDSA P-256 certificate, `CN=LocalSend User`; fingerprint is the
  **uppercase hex SHA-256 of the certificate DER**, matching the official app.
- Outbound TLS pins the peer certificate to the discovered fingerprint; first contact is TOFU.
- Inbound TLS accepts client certificates; when present the certificate fingerprint is the sender
  identity and a mismatching claimed fingerprint is rejected. Unverified announcements can never
  downgrade or redirect a verified peer, and pinned sends refuse plaintext HTTP targets.
- Uploads are streamed to a `.part` file, size-checked, SHA-256-verified when provided, then
  atomically renamed onto a freshly reserved name. Peer paths are sanitized per segment; `..`,
  absolute paths, drive prefixes, control characters, bidi overrides and symlinked components are
  refused.
- Alias sends require exactly one verified peer; use a fingerprint when names are ambiguous.
- Client responses are size-capped, metadata requests time out, and idle uploads/downloads abort.
  Pins and file tokens are never written to logs; peer-provided text is stripped of control codes.
- The download directory must not be writable by other local users: path-component checks are
  race-free against remote peers, but a local writer could still swap a directory for a symlink.

## CLI

```sh
# Interactive-free send to a discovered device, by alias, fingerprint or address.
localsend send --to phone ./report.pdf ./photos/

# Send a text message, read from stdin.
echo "hello" | localsend send --to phone --text -

# Receive into a directory (prompts y/N per request; --yes to auto-accept).
localsend receive --dir ~/Downloads

# List devices for two seconds.
localsend devices

# Share files with any browser on the LAN.
localsend link ./photos/

localsend status
localsend config get alias
localsend config set alias "work laptop"
```

Configuration lives in `~/.config/localsend/config.toml`; precedence is
**flag > `LOCALSEND_*` env > config file > default**. Exit codes: `0` ok, `1` runtime, `2` usage,
`3` no peer, `4` rejected, `5` cancelled, `6` checksum. `--json` emits newline-delimited events for
scripting.

## Daemon

```sh
localsend-daemon run --alias workstation --dir ~/Downloads --pin 1234
localsend-daemon status
localsend-daemon devices
localsend-daemon send phone ./file.bin
localsend-daemon stop
```

The daemon keeps one node (and one identity) alive, queues incoming requests for
`accept`/`reject`, and speaks newline-delimited JSON over a Unix socket
(`$XDG_RUNTIME_DIR/localsend/daemon.sock`, mode 0600). Run it under systemd/launchd.

## Build and test

```sh
cargo test --workspace --all-features
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo fmt --all --check
```

MSRV: 1.88 (edition 2024). Licensed under Apache-2.0.

## Credits

Originally started by [@wylited](https://github.com/wylited); earlier contributions by
[@nebkor](https://github.com/nebkor) (HTTPS, persistent configuration, event channels, text
sending). Protocol design by the [LocalSend project](https://github.com/localsend/protocol).
