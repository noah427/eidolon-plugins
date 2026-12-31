//! One WebSocket feeds waits, the ordered relay queue and optional chat inboxes.
use anyhow::{Context, Result, bail, ensure};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    time::{self, Instant, timeout},
};
use tokio_tungstenite::{WebSocketStream, connect_async, tungstenite::Message};

use crate::{
    App,
    fluxer::{FORUM, GUILD},
    relay,
    responder::Responder,
    wait,
};

#[derive(Default)]
pub struct Status {
    pub connected: bool,
    pub error: Option<String>,
    pub feed: wait::Feed,
}

impl Status {
    fn disconnect(&mut self) -> bool {
        self.feed.disconnect();
        std::mem::take(&mut self.connected)
    }
}

#[derive(Default)]
pub struct Session {
    id: Option<String>,
    seq: Option<u64>,
    disconnected: Option<Instant>,
}

#[test]
fn resume_uses_the_last_sequence_only_inside_the_window() {
    let mut s = Session {
        id: Some("fixture".into()),
        seq: Some(23),
        disconnected: Some(Instant::now()),
    };
    assert_eq!(
        s.handshake("fake"),
        json!({"op":6,"d":{"token":"fake","session_id":"fixture","seq":23}})
    );
    s.disconnected = Some(Instant::now() - Duration::from_secs(61));
    assert_eq!(s.handshake("fake")["op"], 2);
    assert!(s.id.is_none() && s.seq.is_none());
}

impl Session {
    fn handshake(&mut self, token: &str) -> Value {
        if let (Some(id), Some(seq), Some(at)) = (&self.id, self.seq, self.disconnected)
            && at.elapsed() < Duration::from_secs(60)
        {
            return json!({"op":6, "d":{"token":token, "session_id":id, "seq":seq}});
        }
        *self = Self::default();
        json!({"op":2, "d":{"token":token, "properties":{"os":"Linux", "browser":"eidolon-fluxer", "device":"desktop"}}})
    }

    async fn dispatch(
        &mut self,
        app: &App,
        tx: &mpsc::Sender<relay::Inbound>,
        responder: Option<&mut Responder>,
        frame: &mut Value,
    ) -> Result<()> {
        let seq = frame["s"].as_u64().context("missing dispatch sequence")?;
        let data = frame["d"].take();
        match frame["t"].as_str() {
            Some("READY" | "RESUMED") => {
                if frame["t"] == "READY" {
                    ensure!(
                        data["user"]["id"] == app.api.bot_id,
                        "unexpected gateway account"
                    );
                    self.id = Some(
                        data["session_id"]
                            .as_str()
                            .context("missing session id")?
                            .into(),
                    );
                }
                ensure!(self.id.is_some(), "no session to resume");
                self.disconnected = None;
                let mut status = app.gateway.lock().unwrap();
                status.connected = true;
                status.error = None;
            }
            Some("MESSAGE_CREATE") if self.id.is_some() => {
                if let Some(responder) = responder {
                    // Commit before advancing the resume sequence, not after
                    // a model turn. Never put a DM in the guild read feed.
                    responder.record(&data).await?;
                }
                if data["guild_id"] == GUILD {
                    // Neither the operator inbox nor a waiting model should
                    // receive a bound slash command as a chat message.
                    let bound = relay::eligible(app, &data);
                    if bound.is_none() || relay::command(&data).is_none() {
                        app.gateway.lock().unwrap().feed.push(&data);
                    }
                    if let Some(binding) = bound {
                        // On overload, resume BEFORE this event rather than ack it.
                        tx.try_send((binding.instance, data))
                            .map_err(|_| anyhow::anyhow!("relay queue full"))?;
                    }
                }
            }
            Some("THREAD_DELETE") if self.id.is_some() && data["guild_id"] == GUILD => {
                if let Some(id) = data["id"].as_str()
                    && let Some(binding) = app.bindings.get(id)
                {
                    let matches = match &binding.webhook {
                        Some(hook) => binding.verified && data["parent_id"] == hook.parent_id,
                        // A partial delete can omit owner_id. Only trust it
                        // after verifying this bot's ownership of the post.
                        None => {
                            data["parent_id"] == FORUM
                                && data
                                    .get("owner_id")
                                    .map_or(binding.verified, |owner| owner == &app.api.bot_id)
                        }
                    };
                    if matches {
                        app.bindings.close(id)?;
                    }
                }
            }
            _ => {}
        }
        self.seq = Some(seq);
        Ok(())
    }
}

pub async fn run(app: Arc<App>, mut responder: Option<Responder>) {
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(relay::inbound(app.clone(), rx));
    let mut session = Session::default();
    let mut delay = 2;
    loop {
        let result = async {
            let url = app.api.gateway().await?;
            let (ws, _) = timeout(Duration::from_secs(15), connect_async(url))
                .await
                .context("gateway connect timed out")?
                .context("gateway connect failed")?;
            drive(&app, &tx, &mut session, responder.as_mut(), ws).await
        }
        .await;
        if session.id.is_some() {
            session.disconnected.get_or_insert_with(Instant::now);
        }
        let connected = {
            let mut status = app.gateway.lock().unwrap();
            status.error = result.err().map(|e| e.to_string());
            status.disconnect()
        };
        // A new Identify is limited to six per minute. Resume promptly when
        // possible, but back off on a gateway or credential failure.
        if connected {
            delay = 2;
        }
        if session.id.is_none() {
            delay = delay.max(11);
        }
        time::sleep(Duration::from_secs(delay)).await;
        delay = (delay * 2).min(60);
    }
}

async fn write<S: AsyncRead + AsyncWrite + Unpin>(
    ws: &mut WebSocketStream<S>,
    frame: Value,
) -> Result<()> {
    timeout(
        Duration::from_secs(8),
        ws.send(Message::Text(frame.to_string().into())),
    )
    .await
    .context("gateway write timed out")?
    .context("gateway write failed")
}

pub async fn drive<S: AsyncRead + AsyncWrite + Unpin>(
    app: &App,
    tx: &mpsc::Sender<relay::Inbound>,
    session: &mut Session,
    mut responder: Option<&mut Responder>,
    mut ws: WebSocketStream<S>,
) -> Result<()> {
    let hello = timeout(Duration::from_secs(15), ws.next())
        .await
        .context("gateway hello timed out")?
        .context("gateway closed before hello")?
        .context("gateway hello failed")?;
    let hello: Value =
        serde_json::from_slice(&hello.into_data()).context("invalid gateway hello")?;
    ensure!(hello["op"] == 10, "expected gateway hello");
    let ms = hello["d"]["heartbeat_interval"]
        .as_u64()
        .filter(|n| (10..=120_000).contains(n))
        .context("invalid heartbeat interval")?;
    let interval = Duration::from_millis(ms);
    let mut beat = time::interval_at(Instant::now() + interval, interval);
    beat.set_missed_tick_behavior(time::MissedTickBehavior::Delay);
    let mut pending = None;
    write(&mut ws, session.handshake(&app.api.token)).await?;
    loop {
        let incoming = tokio::select! {
            _ = beat.tick() => None,
            msg = ws.next() => Some(msg.context("gateway disconnected")?.context("gateway read failed")?),
        };
        if let Some(msg) = incoming {
            match msg {
                Message::Close(frame) => {
                    let code = frame.map(|f| u16::from(f.code));
                    if matches!(code, Some(1000 | 1001 | 4004 | 4007)) {
                        *session = Session::default();
                    }
                    bail!("gateway closed ({code:?})");
                }
                Message::Ping(_) | Message::Pong(_) | Message::Frame(_) => continue,
                _ => {}
            }
            let mut frame: Value =
                serde_json::from_slice(&msg.into_data()).context("invalid gateway JSON")?;
            match frame["op"].as_u64() {
                Some(0) => {
                    session
                        .dispatch(app, tx, responder.as_deref_mut(), &mut frame)
                        .await?;
                    continue;
                }
                Some(1) => {} // The server wants an immediate heartbeat.
                Some(7) => bail!("gateway requested reconnect"),
                Some(9) => {
                    *session = Session::default();
                    app.gateway.lock().unwrap().disconnect();
                    write(&mut ws, session.handshake(&app.api.token)).await?;
                    continue;
                }
                Some(11) => {
                    pending = None;
                    continue;
                }
                _ => continue,
            }
        }
        if pending.is_some_and(|at: Instant| at.elapsed() >= interval) {
            bail!("gateway heartbeat not acknowledged");
        }
        write(&mut ws, json!({"op":1,"d":session.seq})).await?;
        pending.get_or_insert_with(Instant::now);
    }
}
