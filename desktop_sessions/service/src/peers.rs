//! The host-facing half: a same-user Unix socket the harness reads a peer
//! source over, at `<Presence::root()>/.plugin-<plugin>.sock` (normally
//! `$XDG_RUNTIME_DIR/eidolon/`), where `<plugin>` is the manifest name the
//! service is told with `--plugin`. One newline-delimited JSON request and one
//! reply per connection; the harness chooses the path, checks this process is
//! the executable the operator approved, rechecks the vouch and the pinned
//! manifest, and caps the reply. Nothing here supplies a URL, path, secret or
//! callback — the desktop door's address, pin and credential come from the
//! service's own environment, never from a request.
//!
//! `peers` proxies the desktop roster as claims (label, `busy`/`idle`, and
//! attachable sessions only); `send` forwards the text to one exposed session
//! as a remote peer wake and returns the door's `queued`/`wake` claims as the
//! two outcomes the host reports separately. A refusal is a reply the host can
//! read: `queued:false` for a send, an object where a list was expected for a
//! list (which makes the whole source a named hole).

use std::{
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt},
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
};

use crate::remote::{Door, valid_key};

const MAX_REQUEST: u64 = 1024 * 1024;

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
    ensure!(valid_key(peer), "peer is not a valid session key");
    let text = request["text"].as_str().context("text is required")?;
    ensure!(!text.trim().is_empty(), "a message needs something in it");
    // The session on **this** machine that is sending, as the host named it in
    // the request — `session` rides every plugin send for exactly this. It
    // goes on to the door as `from`, where it is a claim the door can put
    // beside the device it authenticated and never a fact it checked. Absent
    // when the host had no sender to name, and then the body is what it was.
    let from = request["session"].as_str().map(str::trim).filter(|f| !f.is_empty());
    // One attempt, no retry: a refusal is the answer.
    let reply = door.deliver(peer, text, from).await?;
    ensure!(
        reply.get("queued") == Some(&Value::Bool(true)),
        "desktop door did not queue the message"
    );
    let wake = reply.get("wake") == Some(&Value::Bool(true));
    Ok(json!({"queued": true, "wake": wake}))
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::{
        Json, Router,
        extract::Path as AxumPath,
        http::{HeaderMap, StatusCode},
        routing::{get, post},
    };
    use std::sync::Mutex;

    struct World {
        _dir: tempfile::TempDir,
        door: Arc<Door>,
        socket: PathBuf,
        calls: Arc<Mutex<Vec<Value>>>,
        paths: Arc<Mutex<Vec<String>>>,
    }

    async fn serve(router: Router) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        format!("http://{addr}")
    }

    fn authorized(headers: &HeaderMap) -> bool {
        headers.get("authorization").and_then(|v| v.to_str().ok()) == Some("Bearer fake-device-credential")
    }

    /// A fake desktop door: `GET /api/host/sessions` answers `sessions`,
    /// `POST /s/{id}/api/peer` answers `reply`; both require the credential,
    /// and both answer `status` when it is not 200 (a down door). Delivery
    /// bodies and paths are recorded.
    async fn door_at(sessions: Value, reply: Value, status: StatusCode) -> World {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let paths = Arc::new(Mutex::new(Vec::new()));
        let wire = calls.clone();
        let wire_paths = paths.clone();
        let sessions = Arc::new(sessions);
        let reply = Arc::new(reply);
        let router = Router::new()
            .route(
                "/api/host/sessions",
                get({
                    let sessions = sessions.clone();
                    move |headers: HeaderMap| {
                        let sessions = sessions.clone();
                        let ok = authorized(&headers);
                        async move {
                            if !ok {
                                return (StatusCode::UNAUTHORIZED, Json(json!({"error":"auth"})));
                            }
                            if status != StatusCode::OK {
                                return (status, Json(json!({"error":"down"})));
                            }
                            (StatusCode::OK, Json(json!({"sessions": (*sessions).clone(), "read_at_ms": 1})))
                        }
                    }
                }),
            )
            .route(
                "/s/{id}/api/peer",
                post({
                    let reply = reply.clone();
                    move |AxumPath(id): AxumPath<String>, headers: HeaderMap, Json(body): Json<Value>| {
                        let reply = reply.clone();
                        let wire = wire.clone();
                        let wire_paths = wire_paths.clone();
                        let ok = authorized(&headers);
                        async move {
                            if !ok {
                                return (StatusCode::UNAUTHORIZED, Json(json!({"error":"auth"})));
                            }
                            wire_paths.lock().unwrap().push(id);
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
        let door = Arc::new(Door::new(base, None, "fake-device-credential".into(), "sessions".into()).unwrap());
        let socket = dir.path().join("run/.plugin-desktop_sessions.sock");
        start(door.clone(), socket.clone()).unwrap();
        World { _dir: dir, door, socket, calls, paths }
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

    fn row(id: &str, extra: Value) -> Value {
        let mut v = json!({"id": id, "title": "t", "busy": false, "attachable": true, "model": "m"});
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        v
    }

    /// The roster becomes claims: label over title, busy/idle, attachable
    /// rows only, and the untrusted label flattened to one line.
    #[tokio::test]
    async fn peers_maps_the_desktop_roster_to_claims() {
        let sessions = json!([
            row("1798785295656", json!({"label": "eidolon peer scope", "busy": true})),
            row("eidolon-9f2c", json!({"label": "old\n[forged]", "busy": false})),
            row("dead-1", json!({"attachable": false})),
            row("titled", json!({"title": "the work"})),
        ]);
        let w = door_at(sessions, json!({}), StatusCode::OK).await;
        let reply = ask(&w.socket, json!({"op":"peers", "source":"sessions"})).await;
        let claims = reply.as_array().expect("a claim list");
        assert_eq!(claims.len(), 3, "the unattachable session is left out: {reply}");
        assert_eq!(claims[0]["id"], "1798785295656");
        assert_eq!(claims[0]["label"], "eidolon peer scope");
        assert_eq!(claims[0]["state"], "busy");
        assert_eq!(claims[1]["id"], "eidolon-9f2c");
        assert_eq!(claims[1]["label"], "old [forged]", "control characters flattened");
        assert_eq!(claims[1]["state"], "idle");
        assert_eq!(claims[2]["label"], "the work", "title is the label when there is no name");
        assert_eq!(claims[2]["state"], "idle");
        for c in claims {
            assert!(c.get("questions").is_none(), "a desktop session has no questions");
        }

        let reply = ask(&w.socket, json!({"op":"peers", "source":"other"})).await;
        assert_eq!(reply, json!({"error":"unknown peer source"}));
        assert!(w.calls.lock().unwrap().is_empty());
    }

    /// A send is one POST to `/s/<id>/api/peer`, one attempt, and the door's
    /// `queued`/`wake` claims come back verbatim.
    #[tokio::test]
    async fn send_wakes_one_session_and_relays_the_claims() {
        let w = door_at(
            json!([]),
            json!({"queued": true, "wake": true, "to": "1798785295656"}),
            StatusCode::OK,
        )
        .await;
        let reply = ask(
            &w.socket,
            json!({"op":"send", "source":"sessions", "peer":"1798785295656",
                "text":"the pi has news", "session":"eidolon-pi"}),
        )
        .await;
        assert_eq!(reply, json!({"queued": true, "wake": true}));
        let calls = w.calls.lock().unwrap();
        assert_eq!(calls.len(), 1, "one attempt, no retry");
        assert_eq!(calls[0]["text"], "the pi has news");
        assert_eq!(calls[0]["from"], "eidolon-pi", "the sending session rides the body as a claim");
        assert_eq!(w.paths.lock().unwrap().as_slice(), &["1798785295656".to_string()]);
    }

    /// A send with no sender named sends the body it always sent: the field is
    /// absent rather than null, so a door that predates it reads the same body.
    #[tokio::test]
    async fn a_send_with_no_sender_sends_no_from() {
        let w = door_at(json!([]), json!({"queued": true, "wake": true}), StatusCode::OK).await;
        let reply = ask(
            &w.socket,
            json!({"op":"send", "source":"sessions", "peer":"1798785295656", "text":"hello"}),
        )
        .await;
        assert_eq!(reply, json!({"queued": true, "wake": true}));
        let calls = w.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert!(calls[0].get("from").is_none(), "no sender, no field: {:?}", calls[0]);
    }

    #[tokio::test]
    async fn a_wake_the_door_did_not_claim_is_reported_as_false() {
        let w = door_at(json!([]), json!({"queued": true, "wake": false}), StatusCode::OK).await;
        let reply = ask(
            &w.socket,
            json!({"op":"send", "source":"sessions", "peer":"345", "text":"hello"}),
        )
        .await;
        assert_eq!(reply, json!({"queued": true, "wake": false}));
    }

    #[tokio::test]
    async fn a_down_door_is_a_hole_for_list_and_a_refusal_for_send() {
        let w = door_at(json!([]), json!({}), StatusCode::SERVICE_UNAVAILABLE).await;
        let reply = ask(&w.socket, json!({"op":"peers", "source":"sessions"})).await;
        assert!(reply.get("error").is_some());
        assert!(reply.get("queued").is_none(), "a list failure must not read as rows");
        let reply = ask(
            &w.socket,
            json!({"op":"send", "source":"sessions", "peer":"345", "text":"hi"}),
        )
        .await;
        assert_eq!(reply["queued"], false);
        assert!(reply["error"].as_str().unwrap().contains("503"));
        assert_eq!(w.calls.lock().unwrap().len(), 1, "a failed send is not retried");
    }

    #[tokio::test]
    async fn bad_keys_are_refused_before_the_door_is_called() {
        let w = door_at(json!([]), json!({"queued": true, "wake": true}), StatusCode::OK).await;
        for (request, reason) in [
            (
                json!({"op":"send", "source":"sessions", "peer":"../123", "text":"x"}),
                "session key",
            ),
            (
                json!({"op":"send", "source":"sessions", "peer":"345", "text":"   "}),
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
    async fn an_invalid_or_duplicate_key_from_the_door_invalidates_the_list() {
        for sessions in [
            json!([row("345", json!({})), row("345", json!({}))]),
            json!([row("bad key", json!({}))]),
        ] {
            let w = door_at(sessions.clone(), json!({}), StatusCode::OK).await;
            let reply = ask(&w.socket, json!({"op":"peers", "source":"sessions"})).await;
            assert!(reply.get("error").is_some(), "{sessions} should be refused");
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
        assert!(socket_path("desktop_sessions").ends_with("eidolon/.plugin-desktop_sessions.sock"));
    }
}
