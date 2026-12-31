//! Optional channel chat, separate from the operator's forum bridge. Only the
//! durable append gates a gateway ACK. Each channel drains its own wake queue.
mod session;
mod store;

use std::{
    collections::HashMap,
    ffi::OsString,
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    sync::{Semaphore, mpsc},
    task::JoinSet,
};

use crate::{
    App,
    fluxer::{GUILD, is_id},
    relay::chunks,
};
use session::Agent;
use store::{Job, Reply, Store, private_dir};

#[derive(Serialize, Deserialize)]
struct Line {
    channel_id: String,
    id: String,
    timestamp: String,
    author_id: String,
    author: String,
    text: String,
    wake: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply_to: Option<String>,
}

impl Line {
    fn incoming(d: &Value, guild: &str, bot: &str) -> Option<Self> {
        let dm = d["channel_type"] == 1;
        let author = &d["author"];
        if !(dm || (d["channel_type"] == 0 && d["guild_id"] == guild))
            || author["bot"] == true
            || author["id"] == bot
            || !d["webhook_id"].is_null()
            || !matches!(d["type"].as_u64(), Some(0 | 19))
            || d["flags"].as_u64().unwrap_or(0) & 2 != 0
        // IS_CROSSPOST
        {
            return None;
        }
        let id = |v: &Value| v.as_str().filter(|s| is_id(s)).map(str::to_owned);
        let channel_id = id(&d["channel_id"])?;
        let mentioned = d["mentions"]
            .as_array()
            .is_some_and(|a| a.iter().any(|u| u["id"] == bot));
        let reference = &d["message_reference"];
        let reply = reference["type"] != 1
            && (d["type"] == 19 || d["referenced_message"].is_object())
            && (reference["channel_id"].is_null() || reference["channel_id"] == channel_id);
        let wake = dm || mentioned || (reply && d["referenced_message"]["author"]["id"] == bot);
        Some(Self {
            channel_id,
            id: id(&d["id"])?,
            timestamp: d["timestamp"].as_str().unwrap_or_default().into(),
            author_id: id(&author["id"])?,
            author: author["username"].as_str().unwrap_or_default().into(),
            text: d["content"].as_str().unwrap_or_default().into(),
            wake,
            reply_to: if reply {
                id(&reference["message_id"])
            } else {
                None
            },
        })
    }
}

pub struct Responder {
    root: PathBuf,
    guild: String,
    runner: Arc<Runner>,
    channels: HashMap<String, Channel>,
    workers: JoinSet<()>,
}

struct Runner {
    app: Arc<App>,
    agent: Agent,
    slots: Semaphore,
    _lock: File,
}

type Inbox = Arc<Mutex<Store>>;
struct Channel {
    inbox: Inbox,
    notify: mpsc::Sender<()>,
}

async fn access<T: Send + 'static>(
    inbox: &Inbox,
    f: impl FnOnce(&mut Store) -> Result<T> + Send + 'static,
) -> Result<T> {
    let inbox = inbox.clone();
    tokio::task::spawn_blocking(move || f(&mut inbox.lock().unwrap())).await?
}

impl Responder {
    pub fn start(
        app: Arc<App>,
        home: &Path,
        get: impl Fn(&str) -> Option<OsString>,
    ) -> Result<Option<Self>> {
        if !app.enabled {
            return Ok(None);
        }
        match get("EIDOLON_FLUXER_RESPOND").as_deref() {
            None => return Ok(None),
            Some(v) if v == "0" => return Ok(None),
            Some(v) if v == "1" => (),
            _ => bail!("EIDOLON_FLUXER_RESPOND must be 0 or 1"),
        }
        let root = get("EIDOLON_FLUXER_STATE")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share/eidolon-fluxer"));
        let root = std::path::absolute(root)?;
        let guild = get("EIDOLON_FLUXER_GUILD").unwrap_or_else(|| GUILD.into());
        let guild = guild
            .into_string()
            .ok()
            .filter(|s| is_id(s))
            .context("invalid EIDOLON_FLUXER_GUILD")?;
        let agent = Agent::configured(get)?;
        private_dir(&root)?;
        let lock = File::open(&root)?;
        lock.try_lock().context("responder state already in use")?;
        // Never drain another bot's DMs or another guild's pending replies
        // if an operator changes the token or guild but reuses the state.
        let owner = root.join("identity");
        let identity = format!("{}:{guild}\n", app.api.bot_id);
        if owner.try_exists()? {
            ensure!(
                fs::read_to_string(owner)? == identity,
                "responder state belongs to another bot or guild"
            );
        } else {
            fs::write(owner, identity)?;
        }
        let mut responder = Self {
            runner: Arc::new(Runner {
                app,
                agent,
                slots: Semaphore::new(1),
                _lock: lock,
            }),
            channels: HashMap::new(),
            workers: JoinSet::new(),
            root,
            guild,
        };
        // A restart does not require another message in order to wake.
        for entry in fs::read_dir(&responder.root)? {
            let entry = entry?;
            if let Some(id) = entry.file_name().to_str().filter(|s| is_id(s)) {
                let store = Store::open(entry.path(), responder.runner.app.api.bot_id.clone())?;
                responder.spawn(id, store);
            }
        }
        Ok(Some(responder))
    }

    fn spawn(&mut self, id: &str, store: Store) {
        let inbox = Arc::new(Mutex::new(store));
        // Notifications may coalesce: the actual work is on disk.
        let (notify, mut rx) = mpsc::channel(1);
        let worker = inbox.clone();
        let channel = id.to_owned();
        let runner = self.runner.clone();
        let dir = self.root.join(id);
        self.workers.spawn(async move {
            while rx.recv().await.is_some() {
                if let Err(e) = runner.drain(&channel, &dir, &worker).await {
                    eprintln!("Fluxer: channel {channel} queue paused: {e}");
                }
            }
        });
        let _ = notify.try_send(());
        self.channels.insert(id.into(), Channel { inbox, notify });
    }

    pub async fn record(&mut self, event: &Value) -> Result<()> {
        let bot = &self.runner.app.api.bot_id;
        let Some(line) = Line::incoming(event, &self.guild, bot) else {
            return Ok(());
        };
        if !self.channels.contains_key(&line.channel_id) {
            let dir = self.root.join(&line.channel_id);
            let bot = bot.clone();
            let store = tokio::task::spawn_blocking(move || Store::open(dir, bot)).await??;
            self.spawn(&line.channel_id, store);
        }
        let channel = &self.channels[&line.channel_id];
        if access(&channel.inbox, move |s| s.append(line)).await? {
            let _ = channel.notify.try_send(());
        }
        Ok(())
    }

    #[cfg(test)]
    pub async fn join(self) {
        drop(self.channels);
        self.workers.join_all().await;
    }
}

impl Runner {
    async fn drain(&self, channel: &str, dir: &Path, inbox: &Inbox) -> Result<()> {
        while let Some(job) = access(inbox, |s| s.next()).await? {
            match job {
                Job::Turn { wake, prompt } => {
                    let turn = {
                        let _slot = self.slots.acquire().await?;
                        self.agent.turn(dir, prompt).await.and_then(|text| {
                            // Refuse before splitting even if a key spans two chunks.
                            ensure!(
                                !text.contains(&self.app.api.token),
                                "refusing credential in reply"
                            );
                            Ok(text)
                        })
                    };
                    let outbox = match turn {
                        Ok(text) => Some(Reply {
                            wake,
                            text,
                            started: SystemTime::now(),
                        }),
                        Err(reason) => {
                            eprintln!("Fluxer: no settled response to wake {wake}: {reason}");
                            None
                        }
                    };
                    access(inbox, move |s| s.settle(outbox)).await?;
                }
                Job::Post { reply, confirmed } => {
                    for (index, piece) in chunks(&reply.text).enumerate().skip(confirmed) {
                        let nonce = format!("{}-{index}", reply.wake);
                        match self.post(channel, &reply, piece, &nonce).await {
                            Ok(line) => {
                                access(inbox, move |s| s.append(line)).await?;
                            }
                            Err(e) => {
                                eprintln!("Fluxer: reply to wake {} failed: {e}", reply.wake);
                                break;
                            }
                        }
                    }
                    access(inbox, Store::finish).await?;
                }
            }
        }
        Ok(())
    }

    async fn post(&self, channel: &str, reply: &Reply, piece: &str, nonce: &str) -> Result<Line> {
        let api = &self.app.api;
        for attempt in 0..3 {
            // Beyond Fluxer's five-minute nonce window an interrupted send
            // is ambiguous. Prefer a missed reply to a duplicate.
            ensure!(
                reply
                    .started
                    .elapsed()
                    .is_ok_and(|t| t < Duration::from_secs(270)),
                "expired reply nonce"
            );
            match api.post_message(channel, piece, Some(nonce)).await {
                Ok(msg) => {
                    ensure!(
                        msg["author"]["id"].is_null() || msg["author"]["id"] == api.bot_id,
                        "unexpected reply author"
                    );
                    ensure!(
                        msg["channel_id"].is_null() || msg["channel_id"] == channel,
                        "unexpected reply channel"
                    );
                    return Ok(Line {
                        channel_id: channel.into(),
                        id: msg["id"].as_str().unwrap().into(),
                        timestamp: msg["timestamp"].as_str().unwrap_or_default().into(),
                        author_id: api.bot_id.clone(),
                        author: msg["author"]["username"]
                            .as_str()
                            .unwrap_or_default()
                            .into(),
                        text: piece.into(),
                        wake: false,
                        reply_to: Some(reply.wake.clone()),
                    });
                }
                Err(e) if attempt == 2 => return Err(e),
                Err(_) => tokio::time::sleep(Duration::from_secs(1 << attempt)).await,
            }
        }
        unreachable!()
    }
}
