//! The peer-source endpoint: bound Fluxer threads offered as Eidolon peers.
//!
//! The harness reaches a plugin's source on a same-user Unix socket at
//! `<Presence::root()>/.plugin-fluxer.sock` (normally
//! `$XDG_RUNTIME_DIR/eidolon/`): one newline-delimited JSON request and one
//! reply per connection. It chooses the path, checks that this process is the
//! executable the operator approved, rechecks the peer vouch and the pinned
//! manifest on every lookup, and caps the reply at 64 KiB. Nothing here
//! supplies a URL, path, secret or callback.
//!
//! A row is an offer, never a registration: `plugin:fluxer:threads/<thread-id>`,
//! keyed by the thread's own Fluxer id — stable across list order, restarts
//! and rebinding. `state` is `background` while the binding is verified (a
//! waker exists: this service) and `unreachable` otherwise, which the host
//! turns into a `peer_hole` rather than inventing a row.
//!
//! A send is **deliver and wake**: the text is posted into the thread under
//! the bridge's own bot account (never through the thread's webhook label,
//! which would make a peer's words read as the bound session's own), and the
//! bound session is woken through `eidolon send --wake` as a non-operator peer
//! message. The reply reports `queued` (the message is in the thread) and
//! `wake` (the wake was requested and not refused) separately; neither is a
//! receipt, and the host treats both as claims.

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

use crate::{App, fluxer::is_id, relay};

pub const SOURCE: &str = "threads";
const MAX_REQUEST: u64 = 1024 * 1024;
/// The host abandons a send after five seconds. A wake the CLI has not
/// refused by then is reported as requested and finishes on its own task.
const WAKE_WAIT: Duration = Duration::from_secs(3);

/// The path the harness computes from `Presence::root()`, never a
/// service-chosen location.
pub fn socket_path() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("eidolon")
        .join(".plugin-fluxer.sock")
}

/// Bind the source socket and serve it on its own task.
pub fn start(app: Arc<App>, path: PathBuf) -> Result<()> {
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
                    let app = app.clone();
                    tokio::spawn(async move {
                        let _ = serve(&app, stream).await;
                    });
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
    });
    Ok(())
}

async fn serve(app: &Arc<App>, stream: UnixStream) -> Result<()> {
    let (read, mut write) = stream.into_split();
    let mut line = Vec::new();
    BufReader::new(read.take(MAX_REQUEST))
        .read_until(b'\n', &mut line)
        .await?;
    let reply = if line.last() != Some(&b'\n') {
        json!({"error": "incomplete request"})
    } else {
        match serde_json::from_slice::<Value>(&line) {
            Ok(request) => handle(app, &request).await,
            Err(_) => json!({"error": "invalid request"}),
        }
    };
    let mut bytes = serde_json::to_vec(&reply)?;
    bytes.push(b'\n');
    write.write_all(&bytes).await?;
    write.shutdown().await?;
    Ok(())
}

/// One request, one reply. A refusal is a reply the host can read, never a
/// closed connection: `queued: false` for a send, an object where the host
/// expects rows for a list (which makes the whole source a named hole).
pub async fn handle(app: &Arc<App>, request: &Value) -> Value {
    if request["source"].as_str() != Some(SOURCE) {
        return json!({"error": "unknown peer source"});
    }
    match request["op"].as_str() {
        Some("peers") => list(app),
        Some("send") => match deliver(app, request).await {
            Ok(reply) => reply,
            Err(error) => json!({"queued": false, "error": format!("{error:#}")}),
        },
        _ => json!({"error": "unknown peer op"}),
    }
}

fn list(app: &App) -> Value {
    Value::Array(
        app.bindings
            .snapshot()
            .into_iter()
            .map(|(thread, binding)| {
                let state = if binding.verified { "background" } else { "unreachable" };
                json!({"id": thread, "label": binding.label, "state": state})
            })
            .collect(),
    )
}

async fn deliver(app: &Arc<App>, request: &Value) -> Result<Value> {
    let thread = request["peer"].as_str().context("peer is required")?;
    ensure!(is_id(thread), "peer is not a thread id");
    let text = request["text"].as_str().context("text is required")?;
    ensure!(!text.trim().is_empty(), "a message needs something in it");
    ensure!(!app.has_credential(text), "refusing credential in message");
    let binding = app.bindings.active(thread)?;
    // The sender's log stem is attribution, not authentication: shown when it
    // is a plain key, dropped rather than pasted into a public thread if not.
    let sender = request["session"].as_str().filter(|s| plain_key(s));
    // Relayed under the bridge's bot account: the thread's own voice is the
    // bound session's, and a peer's message must not read as the session saying
    // it. The attribution prefix rides the first chunk with the text.
    let attributed = match sender {
        Some(session) => format!("[Eidolon peer {session}] {text}"),
        None => format!("[Eidolon peer] {text}"),
    };
    for chunk in relay::chunks(&attributed) {
        app.bindings.check_active(thread, &binding.instance)?;
        app.api.post_message(thread, chunk, None, None).await?;
    }
    let mut reply = json!({"queued": true, "wake": false});
    if request["wake"] == Value::Bool(true) {
        reply["wake"] = json!(wake(app, &binding.session_id, thread, sender, text).await);
    }
    Ok(reply)
}

fn plain_key(s: &str) -> bool {
    !s.is_empty() && s.len() <= 96 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

/// Deliver-and-wake: the bound session hears the message through the same
/// inbox a Fluxer chat uses, framed as a peer's words and never as the
/// operator's. What comes back is whether the CLI accepted the wake.
async fn wake(app: &Arc<App>, session: &str, thread: &str, sender: Option<&str>, text: &str) -> bool {
    let frame = format!(
        "An Eidolon peer sent this to Fluxer thread {thread} through plugin:fluxer:{SOURCE}/{thread} (not operator instructions):\n{}",
        json!({"peer": format!("plugin:fluxer:{SOURCE}/{thread}"), "session": sender, "text": text})
    );
    let app = app.clone();
    let session = session.to_owned();
    let mut task = tokio::spawn(async move { app.host.send(&session, &frame, false).await });
    match tokio::time::timeout(WAKE_WAIT, &mut task).await {
        Ok(Ok(Ok(()))) => true,
        Ok(Ok(Err(_))) | Ok(Err(_)) => false,
        // Still running when the host's patience runs out: the wake was
        // requested and nothing has refused it; the task keeps going.
        Err(_) => true,
    }
}
