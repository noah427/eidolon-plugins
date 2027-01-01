//! The host-facing half: a same-user Unix socket the harness reads a peer
//! source over, at `<Presence::root()>/.plugin-<plugin>.sock` (normally
//! `$XDG_RUNTIME_DIR/eidolon/`), where `<plugin>` is the manifest name the
//! service is told with `--plugin`. One newline-delimited JSON request and one
//! reply per connection; the harness chooses the path, checks this process is
//! the executable the operator approved, rechecks the vouch and the pinned
//! manifest, and caps the reply. Nothing here supplies a URL, path, secret or
//! callback — the remote door's address and token come from the service's own
//! environment, never from a request.
//!
//! `peers` proxies the door's claim list unchanged after validation; `send`
//! forwards the text and returns the door's `queued`/`wake` claims as the two
//! outcomes the host reports separately. A refusal is a reply the host can
//! read: `queued:false` for a send, an object where a list was expected for a
//! list (which makes the whole source a named hole).

use std::{
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    path::PathBuf,
    sync::{Arc, atomic::{AtomicU64, Ordering}},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};

use crate::remote::{Door, valid_key};

const MAX_REQUEST: u64 = 1024 * 1024;

static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// The path the harness computes from `Presence::root()` and the plugin's own
/// name, never a service-chosen location.
pub fn socket_path(plugin: &str) -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("eidolon")
        .join(format!(".plugin-{plugin}.sock"))
}

/// Bind the source socket and serve it on its own task.
pub fn start(door: Arc<Door>, path: PathBuf) -> Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let meta = dir.symlink_metadata()?;
        ensure!(
            meta.is_dir() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
            "expected a private runtime directory at {}",
            dir.display()
        );
    }
    match std::fs::symlink_metadata(&path) {
        Ok(meta) if meta.file_type().is_socket() && meta.uid() == unsafe { libc::geteuid() } => {
            // A crashed service leaves its socket behind and its successor
            // owns the name. Anything else at this path is left alone.
            std::fs::remove_file(&path)?;
        }
        Ok(_) => bail!("{} exists and is not this user's socket", path.display()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let listener = UnixListener::bind(&path)?;
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let door = door.clone();
                    tokio::spawn(async move {
                        let _ = serve(&door, stream).await;
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    });
    Ok(())
}

async fn serve(door: &Arc<Door>, stream: UnixStream) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut line = Vec::new();
    BufReader::new(read.take(MAX_REQUEST))
        .read_until(b'\n', &mut line)
        .await?;
    let reply = if line.last() != Some(&b'\n') {
        json!({"error": "incomplete request"})
    } else {
        match serde_json::from_slice::<Value>(&line) {
            Ok(request) => handle(door, &request).await,
            Err(_) => json!({"error": "invalid request"}),
        }
    };
    let mut bytes = serde_json::to_vec(&reply)?;
    bytes.push(b'\n');
    write.write_all(&bytes).await?;
    write.shutdown().await?;
    Ok(())
}

/// One request, one reply.
pub async fn handle(door: &Arc<Door>, request: &Value) -> Value {
    if request["source"].as_str() != Some(door.source.as_str()) {
        return json!({"error": "unknown peer source"});
    }
    match request["op"].as_str() {
        Some("peers") => match door.peers().await {
            Ok(rows) => json!(rows),
            Err(error) => json!({"error": format!("{error:#}")}),
        },
        Some("send") => match deliver(door, request).await {
            Ok(reply) => reply,
            Err(error) => json!({"queued": false, "error": format!("{error:#}")}),
        },
        _ => json!({"error": "unknown peer op"}),
    }
}

async fn deliver(door: &Arc<Door>, request: &Value) -> Result<Value> {
    let peer = request["peer"].as_str().context("peer is required")?;
    ensure!(valid_key(peer), "peer is not a valid conversation key");
    let text = request["text"].as_str().context("text is required")?;
    ensure!(!text.trim().is_empty(), "a message needs something in it");
    // The sender's log stem is attribution, not authentication.
    let sender = request["session"].as_str().filter(|s| valid_key(s));
    let reply = door.deliver(peer, text, sender, &next_id()).await?;
    ensure!(
        reply.get("queued") == Some(&Value::Bool(true)),
        "remote door did not queue the message"
    );
    let wake = reply.get("wake") == Some(&Value::Bool(true));
    Ok(json!({"queued": true, "wake": wake}))
}

/// An idempotency key for one delivery: the door deduplicates a repeated
/// `id`, and a retry is not attempted here.
fn next_id() -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    let n = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    format!("relay-{now:016x}-{:x}-{n:x}", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::{
        Json, Router,
        extract::Query,
        http::{HeaderMap, StatusCode},
        routing::{get, post},
    };
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    struct World {
        _dir: tempfile::TempDir,
        door: Arc<Door>,
        socket: PathBuf,
        calls: Arc<Mutex<Vec<Value>>>,
    }

    async fn serve(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        format!("http://{addr}")
    }

    fn authorized(headers: &HeaderMap) -> bool {
        headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer fake-relay-token")
    }

    /// A fake door: `GET /peers` answers `claims`, `POST /deliver` answers
    /// `reply`; both require the bearer token, and both answer `status` when it
    /// is not 200 (a down door). Delivery bodies are recorded.
    async fn door_at(claims: Value, reply: Value, status: StatusCode) -> World {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let wire = calls.clone();
        let claims = Arc::new(claims);
        let reply = Arc::new(reply);
        let router = Router::new()
            .route(
                "/peers",
                get({
                    let claims = claims.clone();
                    move |Query(q): Query<BTreeMap<String, String>>, headers: HeaderMap| {
                        let claims = claims.clone();
                        let ok = authorized(&headers);
                        let source = q.get("source").cloned();
                        async move {
                            if !ok {
                                return (StatusCode::UNAUTHORIZED, Json(json!({"error":"auth"})));
                            }
                            if status != StatusCode::OK {
                                return (status, Json(json!({"error":"down"})));
                            }
                            assert_eq!(source.as_deref(), Some("fluxer"));
                            (StatusCode::OK, Json((*claims).clone()))
                        }
                    }
                }),
            )
            .route(
                "/deliver",
                post({
                    let reply = reply.clone();
                    move |headers: HeaderMap, Json(body): Json<Value>| {
                        let reply = reply.clone();
                        let wire = wire.clone();
                        let ok = authorized(&headers);
                        async move {
                            if !ok {
                                return (StatusCode::UNAUTHORIZED, Json(json!({"error":"auth"})));
                            }
                            wire.lock().unwrap().push(body);
                            if status != StatusCode::OK {
                                return (status, Json(json!({"error":"down"})));
                            }
                            (StatusCode::OK, Json((*reply).clone()))
                        }
                    }
                }),
            );
        let base = serve(router).await;
        let dir = tempfile::tempdir().unwrap();
        let door = Arc::new(Door::new(base, "fake-relay-token".into(), "fluxer".into()).unwrap());
        let socket = dir.path().join("run/.plugin-praevenio_heqat.sock");
        start(door.clone(), socket.clone()).unwrap();
        World { _dir: dir, door, socket, calls }
    }

    async fn ask(path: &std::path::Path, request: Value) -> Value {
        let mut stream = tokio::net::UnixStream::connect(path).await.unwrap();
        stream
            .write_all(format!("{request}\n").as_bytes())
            .await
            .unwrap();
        let mut reply = String::new();
        BufReader::new(&mut stream)
            .read_line(&mut reply)
            .await
            .unwrap();
        serde_json::from_str(&reply).unwrap()
    }

    #[tokio::test]
    async fn peers_passes_the_door_claims_through_and_refuses_unknown_sources() {
        let claims = json!([{
            "id":"345", "label":"hearth", "state":"background",
            "tags":["role:owner"], "questions":[{"id":"q1","text":"which?"}]
        }]);
        let w = door_at(claims.clone(), json!({}), StatusCode::OK).await;
        let reply = ask(&w.socket, json!({"op":"peers", "source":"fluxer"})).await;
        assert_eq!(reply, claims);
        let reply = ask(&w.socket, json!({"op":"peers", "source":"other"})).await;
        assert_eq!(reply, json!({"error":"unknown peer source"}));
        assert!(w.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn send_forwards_one_delivery_and_relays_the_claims() {
        let w = door_at(json!([]), json!({"queued": true, "wake": true}), StatusCode::OK).await;
        let reply = ask(
            &w.socket,
            json!({"op":"send", "source":"fluxer", "peer":"345", "text":"hello there",
                "session":"123", "wake":true}),
        )
        .await;
        assert_eq!(reply, json!({"queued": true, "wake": true}));
        let calls = w.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        let body = &calls[0];
        assert_eq!(body["source"], "fluxer");
        assert_eq!(body["conversation"], "345");
        assert_eq!(body["text"], "hello there");
        assert_eq!(body["from"], "123");
        assert!(body["id"].as_str().is_some_and(|s| s.starts_with("relay-")));
    }

    #[tokio::test]
    async fn a_wake_the_door_did_not_claim_is_reported_as_false() {
        let w = door_at(json!([]), json!({"queued": true, "wake": false}), StatusCode::OK).await;
        let reply = ask(
            &w.socket,
            json!({"op":"send", "source":"fluxer", "peer":"345", "text":"hello", "session":null}),
        )
        .await;
        assert_eq!(reply, json!({"queued": true, "wake": false}));
        let calls = w.calls.lock().unwrap();
        assert_eq!(calls[0]["from"], Value::Null);
    }

    #[tokio::test]
    async fn a_down_door_is_a_hole_for_list_and_a_refusal_for_send() {
        let w = door_at(json!([]), json!({}), StatusCode::SERVICE_UNAVAILABLE).await;
        let reply = ask(&w.socket, json!({"op":"peers", "source":"fluxer"})).await;
        assert!(reply.get("error").is_some());
        assert!(reply.get("queued").is_none(), "a list failure must not read as rows");
        let reply = ask(
            &w.socket,
            json!({"op":"send", "source":"fluxer", "peer":"345", "text":"hi", "wake":true}),
        )
        .await;
        assert_eq!(reply["queued"], false);
        assert!(reply["error"].as_str().unwrap().contains("503"));
    }

    #[tokio::test]
    async fn bad_keys_are_refused_before_the_door_is_called() {
        let w = door_at(json!([]), json!({"queued": true, "wake": true}), StatusCode::OK).await;
        for (request, reason) in [
            (
                json!({"op":"send", "source":"fluxer", "peer":"../123", "text":"x", "wake":true}),
                "conversation key",
            ),
            (
                json!({"op":"send", "source":"fluxer", "peer":"345", "text":"   ", "wake":true}),
                "message",
            ),
        ] {
            let reply = ask(&w.socket, request).await;
            assert_eq!(reply["queued"], false);
            assert!(reply["error"].as_str().unwrap().contains(reason));
        }
        assert!(w.calls.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_duplicate_or_invalid_key_from_the_door_invalidates_the_list() {
        for rows in [
            json!([{"id":"345"}, {"id":"345"}]),
            json!([{"id":"bad key"}]),
            json!([{"id":"345", "unexpected": true}]),
            json!([{"id":"345", "questions":[{"id":"q","text":"a"},{"id":"q","text":"b"}]}]),
        ] {
            let w = door_at(rows.clone(), json!({}), StatusCode::OK).await;
            let reply = ask(&w.socket, json!({"op":"peers", "source":"fluxer"})).await;
            assert!(reply.get("error").is_some(), "{rows} should be refused");
        }
    }

    #[tokio::test]
    async fn the_socket_is_private_and_a_foreign_file_at_its_path_is_refused() {
        let w = door_at(json!([]), json!({}), StatusCode::OK).await;
        let meta = std::fs::metadata(&w.socket).unwrap();
        assert!(meta.file_type().is_socket());
        assert_eq!(meta.mode() & 0o777, 0o600);
        start(w.door.clone(), w.socket.clone()).unwrap();
        let other = w._dir.path().join("run/not-a-socket");
        std::fs::write(&other, "keep").unwrap();
        assert!(start(w.door.clone(), other.clone()).is_err());
        assert_eq!(std::fs::read_to_string(&other).unwrap(), "keep");
    }

    #[test]
    fn the_socket_path_is_the_host_side_one() {
        assert!(socket_path("praevenio_heqat").ends_with("eidolon/.plugin-praevenio_heqat.sock"));
    }
}
