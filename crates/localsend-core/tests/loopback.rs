#![cfg(all(feature = "server", feature = "client", feature = "discovery"))]

//! End-to-end loopback tests: two nodes, real TLS, real HTTP.

use std::{collections::BTreeMap, net::SocketAddr, path::PathBuf, time::Duration};

use localsend_core::{
    Accept, Device, Error, FileMetadata, Identity, Node, NodeConfig, PrepareUploadRequest,
    Protocol, Target, client::PeerClient,
};

struct Fixture {
    dir: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    fn config(&self, alias: &str) -> NodeConfig {
        let mut config = NodeConfig::new(
            alias,
            self.dir.path().join("downloads"),
            self.dir.path().join("data"),
        );
        config.port = 0;
        config.discovery = false;
        config.protocol = Protocol::Https;
        config
    }

    fn downloads(&self) -> PathBuf {
        self.dir.path().join("downloads")
    }
}

async fn receiver(fixture: &Fixture) -> (localsend_core::RunningNode, SocketAddr) {
    let node = Node::new(fixture.config("receiver"))
        .unwrap()
        .start()
        .await
        .unwrap();
    let addr = SocketAddr::from(([127, 0, 0, 1], node.port()));
    (node, addr)
}

#[tokio::test]
async fn sends_file_and_text() {
    let fixture = Fixture::new();
    let (mut recv, addr) = receiver(&fixture).await;
    let mut incoming = recv.take_incoming().unwrap();
    tokio::spawn(async move {
        while let Some(request) = incoming.recv().await {
            request.accept(Accept::All).unwrap();
        }
    });

    let send_fixture = Fixture::new();
    let sender = Node::new(send_fixture.config("sender"))
        .unwrap()
        .start()
        .await
        .unwrap();

    let source = send_fixture.dir.path().join("hello.txt");
    std::fs::write(&source, b"hello world").unwrap();
    let handle = sender
        .send(Target::Addr(addr))
        .files(vec![source])
        .await
        .unwrap();
    let summary = handle.wait().await.unwrap();
    assert_eq!(summary.files, 1);
    assert_eq!(summary.bytes, 11);
    let received = fixture.downloads().join("hello.txt");
    assert_eq!(std::fs::read(&received).unwrap(), b"hello world");

    let handle = sender
        .send(Target::Addr(addr))
        .text("a message")
        .await
        .unwrap();
    handle.wait().await.unwrap();
    let mut names: Vec<String> = std::fs::read_dir(fixture.downloads())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    assert!(names.iter().any(|n| n.ends_with(".txt")));
    let text_file = names
        .iter()
        .find(|n| n.as_str() != "hello.txt")
        .expect("text file");
    let content = std::fs::read_to_string(fixture.downloads().join(text_file)).unwrap();
    assert_eq!(content, "a message");

    sender.shutdown().await;
    recv.shutdown().await;
}

#[tokio::test]
async fn duplicate_names_do_not_overwrite() {
    let fixture = Fixture::new();
    let (mut recv, addr) = receiver(&fixture).await;
    let mut incoming = recv.take_incoming().unwrap();
    tokio::spawn(async move {
        while let Some(request) = incoming.recv().await {
            request.accept(Accept::All).unwrap();
        }
    });

    let send_fixture = Fixture::new();
    let sender = Node::new(send_fixture.config("sender"))
        .unwrap()
        .start()
        .await
        .unwrap();
    let source = send_fixture.dir.path().join("same.txt");
    std::fs::write(&source, b"one").unwrap();
    sender
        .send(Target::Addr(addr))
        .files(vec![source.clone()])
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();
    std::fs::write(&source, b"two").unwrap();
    sender
        .send(Target::Addr(addr))
        .files(vec![source])
        .await
        .unwrap()
        .wait()
        .await
        .unwrap();

    assert_eq!(
        std::fs::read(fixture.downloads().join("same.txt")).unwrap(),
        b"one"
    );
    assert_eq!(
        std::fs::read(fixture.downloads().join("same (2).txt")).unwrap(),
        b"two"
    );

    sender.shutdown().await;
    recv.shutdown().await;
}

#[tokio::test]
async fn rejection_is_reported() {
    let fixture = Fixture::new();
    let (mut recv, addr) = receiver(&fixture).await;
    let mut incoming = recv.take_incoming().unwrap();
    tokio::spawn(async move {
        while let Some(request) = incoming.recv().await {
            request.reject();
        }
    });

    let send_fixture = Fixture::new();
    let sender = Node::new(send_fixture.config("sender"))
        .unwrap()
        .start()
        .await
        .unwrap();
    let source = send_fixture.dir.path().join("nope.txt");
    std::fs::write(&source, b"x").unwrap();
    let error = sender
        .send(Target::Addr(addr))
        .files(vec![source])
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Rejected), "{error:?}");

    sender.shutdown().await;
    recv.shutdown().await;
}

#[tokio::test]
async fn pin_is_required_and_throttled() {
    let fixture = Fixture::new();
    let mut config = fixture.config("receiver");
    config.pin = Some(localsend_core::Pin::new("1234").unwrap());
    let mut recv = Node::new(config).unwrap().start().await.unwrap();
    let addr = SocketAddr::from(([127, 0, 0, 1], recv.port()));
    let mut incoming = recv.take_incoming().unwrap();
    tokio::spawn(async move {
        while let Some(request) = incoming.recv().await {
            request.accept(Accept::All).unwrap();
        }
    });

    let send_fixture = Fixture::new();
    let sender = Node::new(send_fixture.config("sender"))
        .unwrap()
        .start()
        .await
        .unwrap();
    let source = send_fixture.dir.path().join("p.txt");
    std::fs::write(&source, b"x").unwrap();

    let error = sender
        .send(Target::Addr(addr))
        .files(vec![source.clone()])
        .await
        .unwrap_err();
    assert!(matches!(error, Error::InvalidPin), "{error:?}");

    for attempt in 0..2 {
        let error = sender
            .send(Target::Addr(addr))
            .pin("0000")
            .files(vec![source.clone()])
            .await
            .unwrap_err();
        assert!(
            matches!(error, Error::InvalidPin),
            "attempt {attempt}: {error:?}"
        );
    }
    let error = sender
        .send(Target::Addr(addr))
        .pin("0000")
        .files(vec![source.clone()])
        .await
        .unwrap_err();
    assert!(matches!(error, Error::TooManyRequests), "{error:?}");

    sender.shutdown().await;
    recv.shutdown().await;
}

#[tokio::test]
async fn plain_http_only_exposes_download_surface() {
    let fixture = Fixture::new();
    let (recv, addr) = receiver(&fixture).await;

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let response = client
        .get(format!("http://{addr}/api/localsend/v2/info"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);

    let response = client
        .post(format!("http://{addr}/api/localsend/v2/upload"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), reqwest::StatusCode::NOT_FOUND);

    recv.shutdown().await;
}

#[tokio::test]
async fn traversal_filename_is_rejected() {
    let fixture = Fixture::new();
    let (mut recv, addr) = receiver(&fixture).await;
    let mut incoming = recv.take_incoming().unwrap();
    tokio::spawn(async move {
        while let Some(request) = incoming.recv().await {
            request.accept(Accept::All).unwrap();
        }
    });

    let identity = Identity::generate().unwrap();
    let client = PeerClient::new(addr, Protocol::Https, &identity, None).unwrap();
    let mut files = BTreeMap::new();
    let metadata = FileMetadata {
        id: "evil".into(),
        file_name: "../escape.txt".into(),
        size: 1,
        file_type: "text/plain".into(),
        sha256: None,
        preview: None,
        metadata: None,
    };
    files.insert("evil".to_string(), metadata);
    let request = PrepareUploadRequest {
        info: Device::new(
            "attacker",
            53317,
            Protocol::Https,
            identity.fingerprint().to_owned(),
        ),
        files,
    };
    let response = client.prepare_upload(&request, None).await.unwrap();
    let token = response.files.get("evil").unwrap().clone();
    let error = client
        .upload_bytes(&response.session_id, "evil", &token, b"x".to_vec())
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::Protocol { status: 400, .. }),
        "{error:?}"
    );
    assert!(!fixture.dir.path().join("escape.txt").exists());

    recv.shutdown().await;
}

#[tokio::test]
async fn download_api_streams_shared_file() {
    let fixture = Fixture::new();
    let (recv, addr) = receiver(&fixture).await;
    let shared = fixture.dir.path().join("shared.bin");
    std::fs::write(&shared, b"shared bytes").unwrap();
    recv.share(vec![shared]).await.unwrap();

    let identity = Identity::generate().unwrap();
    let client = PeerClient::new(addr, Protocol::Https, &identity, None).unwrap();
    let listing = client.prepare_download(None).await.unwrap();
    assert_eq!(listing.files.len(), 1);
    let (id, meta) = listing.files.iter().next().unwrap();
    assert_eq!(meta.file_name, "shared.bin");
    let response = client.download(&listing.session_id, id).await.unwrap();
    assert_eq!(response.bytes().await.unwrap().as_ref(), b"shared bytes");

    recv.shutdown().await;
}

#[tokio::test]
async fn second_prepare_is_blocked() {
    let fixture = Fixture::new();
    let (mut recv, addr) = receiver(&fixture).await;
    let mut incoming = recv.take_incoming().unwrap();
    let identity = Identity::generate().unwrap();
    let client = PeerClient::new(addr, Protocol::Https, &identity, None).unwrap();

    let mut files = BTreeMap::new();
    files.insert(
        "a".to_string(),
        FileMetadata {
            id: "a".into(),
            file_name: "a.txt".into(),
            size: 1,
            file_type: "text/plain".into(),
            sha256: None,
            preview: None,
            metadata: None,
        },
    );
    let request = PrepareUploadRequest {
        info: Device::new(
            "sender",
            53317,
            Protocol::Https,
            identity.fingerprint().to_owned(),
        ),
        files,
    };

    let first_client = client.clone();
    let first_request = request.clone();
    let first =
        tokio::spawn(async move { first_client.prepare_upload(&first_request, None).await });
    tokio::time::sleep(Duration::from_millis(150)).await;

    let second = client.prepare_upload(&request, None).await;
    assert!(matches!(second, Err(Error::SessionBlocked)), "{second:?}");

    let pending = incoming.recv().await.expect("pending request");
    pending.reject();
    let first = first.await.unwrap();
    assert!(matches!(first, Err(Error::Rejected)), "{first:?}");

    recv.shutdown().await;
}

#[tokio::test]
async fn pinned_send_refuses_plaintext_peer() {
    let fixture = Fixture::new();
    let node = Node::new(fixture.config("sender"))
        .unwrap()
        .start()
        .await
        .unwrap();
    node.peers()
        .upsert(localsend_core::Peer {
            id: "AAAA".into(),
            alias: "legacy".into(),
            device: Device::new("legacy", 53317, Protocol::Http, "AAAA".into()),
            addr: "127.0.0.1:9".parse().unwrap(),
            protocol: Protocol::Http,
            last_seen: std::time::Instant::now(),
            verified: false,
        })
        .await;
    let source = fixture.dir.path().join("x.txt");
    std::fs::write(&source, b"x").unwrap();
    let error = node
        .send(Target::Peer("AAAA".into()))
        .files(vec![source])
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Config(_)), "{error:?}");
    node.shutdown().await;
}

#[tokio::test]
async fn http_node_hides_api_unless_opted_in() {
    let fixture = Fixture::new();
    let mut config = fixture.config("http-node");
    config.protocol = Protocol::Http;
    let node = Node::new(config).unwrap().start().await.unwrap();
    let addr = SocketAddr::from(([127, 0, 0, 1], node.port()));

    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    for path in ["info", "upload", "prepare-upload"] {
        let response = client
            .post(format!("http://{addr}/api/localsend/v2/{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            reqwest::StatusCode::NOT_FOUND,
            "{path} must not be exposed on a plaintext share-only node"
        );
    }
    node.shutdown().await;
}
