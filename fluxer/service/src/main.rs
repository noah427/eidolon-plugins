//! Loopback control plane for Fluxer. The REST reader is always available;
//! operating a session's operator door requires explicit gateway opt-in.
mod bindings;
mod commands;
mod fluxer;
mod gateway;
mod host;
mod reads;
mod relay;
mod responder;
#[cfg(test)]
mod tests;
mod wait;

use anyhow::{Context, Result, bail, ensure};
use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    routing::{get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::Read,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use subtle::ConstantTimeEq;

use bindings::{Binding, Bindings};
use fluxer::{Api, FORUM, GUILD, OPERATOR};
use host::Host;

struct App {
    api: Api,
    host: Host,
    bindings: Bindings,
    gateway: Mutex<gateway::Status>,
    enabled: bool,
    opening: tokio::sync::Mutex<()>,
}

fn token(path: &Path) -> Result<String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .context("cannot open fluxer-meli-bot.key")?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "expected a private regular bot key file owned by this user (chmod 600)"
    );
    let mut key = String::new();
    file.read_to_string(&mut key)?;
    let key = key.trim();
    ensure!(
        !key.is_empty() && key.len() <= 256 && key.bytes().all(|b| b.is_ascii_graphic()),
        "expected a bare bot token"
    );
    Ok(key.into())
}

#[tokio::main]
async fn main() -> Result<()> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let config = home.join(".config/eidolon");
    let enabled = match std::env::var("EIDOLON_FLUXER_GATEWAY").as_deref() {
        Ok("1") => true,
        Ok("0") | Err(std::env::VarError::NotPresent) => false,
        _ => bail!("EIDOLON_FLUXER_GATEWAY must be 0 or 1"),
    };
    let host = Host {
        cli: "eidolon".into(),
        sessions: home.join(".local/share/eidolon/sessions"),
        images: home.join(".cache/eidolon/fluxer"),
    };
    if enabled {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&host.images)?;
        let meta = host.images.symlink_metadata()?;
        ensure!(
            meta.is_dir() && meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::geteuid() },
            "expected a private cache directory"
        );
    }
    let app = Arc::new(App {
        api: Api::new(token(&config.join("secrets/fluxer-meli-bot.key"))?).await?,
        host,
        bindings: Bindings::load(home.join(".local/share/eidolon/fluxer-sessions.json"))?,
        gateway: Mutex::default(),
        enabled,
        opening: tokio::sync::Mutex::new(()),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:8098").await?;
    let responder = responder::Responder::start(app.clone(), &home, |k| std::env::var_os(k))?;
    if enabled {
        for id in app.bindings.snapshot().into_keys() {
            relay::follow(app.clone(), id);
        }
        tokio::spawn(gateway::run(app.clone(), responder));
    }
    axum::serve(listener, router(app)).await?;
    Ok(())
}

fn router(app: Arc<App>) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/call", post(call))
        .with_state(app)
}

async fn health(State(app): State<Arc<App>>) -> Json<Value> {
    Json(
        json!({"service":"eidolon-fluxer", "ok":true, "gateway_enabled":app.enabled,
        "gateway_connected":app.gateway.lock().unwrap().connected}),
    )
}

#[derive(Deserialize)]
struct Call {
    method: String,
    args: Value,
}

async fn call(
    State(app): State<Arc<App>>,
    headers: HeaderMap,
    Json(input): Json<Call>,
) -> (StatusCode, Json<Value>) {
    let presented = headers
        .get("authorization")
        .and_then(|h| h.as_bytes().strip_prefix(b"Bearer "))
        .unwrap_or_default();
    if !bool::from(presented.ct_eq(app.api.token.as_bytes())) {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"ok":false,"error":"bad token"})),
        );
    }
    let response = match app.dispatch(&input.method, &input.args).await {
        Ok(result) => json!({"ok":true, "result":result}),
        Err(e) => json!({"ok":false, "error":e.to_string()}),
    };
    (StatusCode::OK, Json(response))
}

impl App {
    async fn dispatch(self: &Arc<Self>, method: &str, args: &Value) -> Result<Value> {
        match method {
            "status" => {
                let gateway = self.gateway.lock().unwrap();
                Ok(
                    json!({"gateway_enabled":self.enabled, "gateway_connected":gateway.connected,
                    "gateway_error":gateway.error, "guild_id":GUILD, "forum_id":FORUM,
                    "bot_id":self.api.bot_id, "operator_id":OPERATOR, "bound_threads":self.bindings.snapshot().len()}),
                )
            }
            "channels" => self.api.channels().await,
            "history" => self.api.history(args).await,
            "search" => self.api.search(args).await,
            "threads" => {
                let threads: Vec<_> = self.bindings.snapshot().into_iter().map(|(id,b)| {
                    json!({"thread_id":id, "session_id":b.session_id, "label":b.label, "verified":b.verified,
                        "inbound_error":b.inbound_error, "outbound_error":b.outbound_error})
                }).collect();
                Ok(json!({"threads": threads}))
            }
            _ if !self.enabled => bail!(
                "REST-only mode; start with EIDOLON_FLUXER_GATEWAY=1 to enable waits and the session bridge"
            ),
            "wait" => self.wait(args).await,
            "open_thread" => {
                let _lock = self
                    .opening
                    .try_lock()
                    .context("another open is in progress")?;
                let session = args["session_id"].as_str().context("session_id required")?;
                let title = args["title"].as_str().context("title required")?.trim();
                ensure!(
                    (1..=100).contains(&title.chars().count()),
                    "title must be 1–100 characters"
                );
                ensure!(
                    self.gateway.lock().unwrap().connected,
                    "wait for the gateway to connect"
                );
                ensure!(
                    !self
                        .bindings
                        .snapshot()
                        .values()
                        .any(|b| b.session_id == session),
                    "session already bound"
                );
                let after = self
                    .host
                    .log(session, None)
                    .await?
                    .last
                    .context("empty session log")?;
                let id = self.api.open(title).await?;
                self.bindings
                    .commit(|map| {
                        map.insert(
                            id.clone(),
                            Binding {
                                session_id: session.into(),
                                label: title.into(),
                                after,
                                part: 0,
                                verified: true,
                                inbound_error: None,
                                outbound_error: None,
                            },
                        );
                        Ok(())
                    })
                    .with_context(|| {
                        format!("post {id} created but NOT bound; cannot save binding store")
                    })?;
                relay::follow(self.clone(), id.clone());
                Ok(json!({"thread_id":id, "session_id":session, "label":title}))
            }
            "post" => {
                let thread = args["thread_id"].as_str().context("thread_id required")?;
                self.bindings.active(thread)?;
                let text = args["text"].as_str().context("text required")?;
                ensure!(
                    !text.trim().is_empty() && text.encode_utf16().count() <= 2000,
                    "expected one nonempty message up to 2000 characters"
                );
                Ok(json!({"message_id":self.api.post(thread, text, None).await?}))
            }
            "close_thread" => {
                let thread = args["thread_id"].as_str().context("thread_id required")?;
                self.bindings.close(thread)?;
                Ok(json!({"unbound":thread}))
            }
            _ => bail!("unknown method"),
        }
    }
}
