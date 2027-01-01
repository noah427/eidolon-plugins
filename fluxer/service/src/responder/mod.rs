//! Optional channel chat, separate from the operator's forum bridge. Only the
//! durable append gates a gateway ACK. Each channel drains its own wake queue.
mod session;
mod store;

use std::{
    collections::HashMap,
    ffi::OsString,
    fs::{self, File, TryLockError},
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
    time::{self, MissedTickBehavior},
};

use crate::{
    App,
    fluxer::{GUILD, is_id, is_reply, mentions},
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
    #[serde(default)]
    bot: bool,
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
        let mentioned = mentions(d, bot);
        let from_bot = author["bot"] == true;
        let is_reply = is_reply(d);
        // Replies can include an automatic mention. Only a direct guild ping
        // from another bot is eligible, never its replies or DMs.
        if from_bot && (dm || is_reply || !mentioned) {
            return None;
        }
        let reference = &d["message_reference"];
        let reply = is_reply
            && reference["type"] != 1
            && (reference["channel_id"].is_null() || reference["channel_id"] == channel_id);
        let wake = dm || mentioned || (reply && d["referenced_message"]["author"]["id"] == bot);
        Some(Self {
            channel_id,
            id: id(&d["id"])?,
            timestamp: d["timestamp"].as_str().unwrap_or_default().into(),
            author_id: id(&author["id"])?,
            author: author["username"].as_str().unwrap_or_default().into(),
            bot: from_bot,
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
    backlog: usize,
    typing_interval: Duration,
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
        let typing_seconds = get("EIDOLON_FLUXER_TYPING_INTERVAL_S")
            .unwrap_or_else(|| "8".into())
            .to_str()
            .and_then(|s| s.parse().ok())
            .context("EIDOLON_FLUXER_TYPING_INTERVAL_S must be a nonnegative integer")?;
        let backlog = get("EIDOLON_FLUXER_BACKLOG")
            .unwrap_or_else(|| "40".into())
            .to_str()
            .and_then(|s| s.parse().ok())
            .context("EIDOLON_FLUXER_BACKLOG must be a nonnegative integer")?;
        let agent = Agent::configured(get)?;
        private_dir(&root)?;
        let lock = File::open(&root)?;
        acquire_lock(&lock)
            .with_context(|| format!("responder state already in use: {}", root.display()))?;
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
                backlog,
                typing_interval: Duration::from_secs(typing_seconds),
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

async fn typing(app: Arc<App>, channel: String, interval: Duration) {
    let mut ticks = time::interval(interval);
    ticks.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut warned = false;
    loop {
        ticks.tick().await; // The first tick is immediate.
        if let Err(e) = app.api.typing(&channel).await
            && !warned
        {
            eprintln!("Fluxer: channel {channel} typing failed: {e}");
            warned = true;
        }
    }
}

impl Runner {
    async fn drain(&self, channel: &str, dir: &Path, inbox: &Inbox) -> Result<()> {
        // A turn and its durable Post job share one ticker. Dropping the set
        // also cancels it on a storage error or when the worker is aborted.
        let mut ticker = JoinSet::new();
        let backlog = self.backlog;
        while let Some(job) = access(inbox, move |s| s.next(backlog)).await? {
            match job {
                Job::Turn { wake, prompt } => {
                    let turn = {
                        let _slot = self.slots.acquire().await?;
                        if !self.typing_interval.is_zero() {
                            ticker.spawn(typing(
                                self.app.clone(),
                                channel.into(),
                                self.typing_interval,
                            ));
                        }
                        self.agent.turn(dir, prompt).await.and_then(|text| {
                            // Refuse before splitting even if a key spans two chunks.
                            ensure!(
                                !self.app.has_credential(&text),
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
                            ticker.shutdown().await;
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
                    ticker.shutdown().await;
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
            match api.post_message(channel, piece, Some(nonce), None).await {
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
                        bot: true,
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

/// Takes the state directory's exclusive lock, waiting out a short transient.
///
/// The lock is `flock(2)` on the directory's open file description. A child
/// forked from this process inherits every open descriptor until it execs
/// (they are close-on-exec, but the fork comes first), so while any child is
/// between fork and exec a description a `File` took the lock on can still
/// hold it after the `File` was dropped — which is what a restart in the same
/// process (the tests) does while other threads are spawning fake CLIs. A
/// genuine second responder keeps the lock held; a forked child lets it go in
/// milliseconds, so wait briefly before calling the directory in use.
pub(crate) fn acquire_lock(lock: &File) -> std::result::Result<(), TryLockError> {
    const WAIT: Duration = Duration::from_millis(250);
    let start = std::time::Instant::now();
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(()),
            Err(TryLockError::WouldBlock) if start.elapsed() < WAIT => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) => return Err(e),
        }
    }
}
