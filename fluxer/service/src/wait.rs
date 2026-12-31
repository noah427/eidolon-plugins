//! Read-only gateway feed. The gateway lock covers subscription, the arrival
//! cursor and the recent window. Never hold it while filtering or awaiting.
use std::{collections::VecDeque, sync::Arc, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use serde_json::{Value, json};
use tokio::{
    sync::broadcast::{Sender, error::RecvError},
    time::{Instant, sleep_until},
};

use crate::{
    App,
    fluxer::{OPERATOR, is_id},
    reads,
};

const WINDOW: usize = 256;

struct Summary {
    id: u64,
    message: Value,
    bot: bool,
    mentions: Vec<String>,
    embeds: bool,
}

#[derive(Default)]
pub struct Feed {
    recent: VecDeque<Arc<Summary>>,
    cursor: u64,
    tx: Option<Sender<(u64, Arc<Summary>)>>,
}

impl Feed {
    pub fn push(&mut self, event: &Value) {
        let Some(id) = event["id"]
            .as_str()
            .filter(|s| is_id(s))
            .and_then(|s| s.parse().ok())
        else {
            return;
        };
        if self.recent.iter().any(|m| m.id == id) {
            return;
        }
        let summary = Arc::new(Summary {
            id,
            message: reads::message(event),
            bot: event["author"]["bot"] == true,
            mentions: event["mentions"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|user| user["id"].as_str().map(str::to_owned))
                .collect(),
            embeds: event["embeds"].as_array().is_some_and(|a| !a.is_empty()),
        });
        if self.recent.len() == WINDOW {
            self.recent.pop_front();
        }
        self.recent.push_back(summary.clone());
        self.cursor += 1;
        if let Some(tx) = &self.tx {
            let _ = tx.send((self.cursor, summary)); // No current waiters is normal.
        }
    }

    pub fn disconnect(&mut self) {
        // Wake pending waits with an error, but keep the window across resumes.
        self.tx = None;
    }
}

#[derive(Default)]
struct Filters<'a> {
    channel_id: Option<&'a str>,
    author_id: Option<&'a str>,
    from_operator: bool,
    from_bots: Option<bool>,
    contains: Option<String>,
    mentions: Option<&'a str>,
    mentions_me: bool,
    has: Option<&'a str>,
    reply_to: Option<&'a str>,
    after: Option<u64>,
    timeout_s: u64,
}

impl<'a> Filters<'a> {
    fn parse(args: &'a Value) -> Result<Self> {
        let mut filters = Self {
            timeout_s: 60,
            ..Self::default()
        };
        for (key, value) in args.as_object().context("expected wait filters object")? {
            let id = || {
                value
                    .as_str()
                    .filter(|s| is_id(s))
                    .with_context(|| format!("{key} must be a decimal ID string"))
            };
            let flag = || {
                value
                    .as_bool()
                    .with_context(|| format!("{key} must be a boolean"))
            };
            match key.as_str() {
                "channel_id" => filters.channel_id = Some(id()?),
                "author_id" => filters.author_id = Some(id()?),
                "from_operator" => filters.from_operator = flag()?,
                "from_bots" => filters.from_bots = Some(flag()?),
                "mentions" => filters.mentions = Some(id()?),
                "mentions_me" => filters.mentions_me = flag()?,
                "reply_to" => filters.reply_to = Some(id()?),
                "after" => filters.after = Some(id()?.parse()?),
                "contains" => {
                    let text = value
                        .as_str()
                        .filter(|s| (1..=256).contains(&s.chars().count()))
                        .context("contains must be 1–256 characters")?;
                    filters.contains = Some(text.to_lowercase());
                }
                "has" => {
                    filters.has = Some(
                        value
                            .as_str()
                            .filter(|s| matches!(*s, "image" | "file" | "link"))
                            .context("has must be image, file or link")?,
                    );
                }
                "timeout_s" => {
                    filters.timeout_s = value
                        .as_u64()
                        .filter(|n| (1..=300).contains(n))
                        .context("timeout_s must be an integer from 1 to 300")?;
                }
                _ => bail!("unknown wait filter: {key}"),
            }
        }
        Ok(filters)
    }

    fn matches(&self, summary: &Summary, bot_id: &str) -> bool {
        let m = &summary.message;
        let author = &m["author_id"];
        let own = author == bot_id;
        let mentions = |id: &str| summary.mentions.iter().any(|user| user == id);
        (!own || self.author_id == Some(bot_id))
            && self.after.is_none_or(|id| summary.id > id)
            && self.channel_id.is_none_or(|id| m["channel_id"] == id)
            && self.author_id.is_none_or(|id| author == id)
            && (!self.from_operator || author == OPERATOR)
            && self
                .from_bots
                .is_none_or(|bots| bots == (summary.bot || own))
            && self.reply_to.is_none_or(|id| m["reply_to"] == id)
            && self.mentions.is_none_or(mentions)
            && (!self.mentions_me || mentions(bot_id))
            && match self.has {
                Some("image") => m["attachments"].as_array().is_some_and(|files| {
                    files.iter().any(|file| {
                        file["content_type"]
                            .as_str()
                            .is_some_and(|s| s.starts_with("image/"))
                    })
                }),
                Some("file") => m["attachments"]
                    .as_array()
                    .is_some_and(|files| !files.is_empty()),
                Some("link") => summary.embeds,
                _ => true,
            }
            && self.contains.as_ref().is_none_or(|part| {
                m["content"]
                    .as_str()
                    .is_some_and(|s| s.to_lowercase().contains(part))
            })
    }
}

impl App {
    pub async fn wait(&self, args: &Value) -> Result<Value> {
        let start = Instant::now();
        let (mut rx, cursor, recent) = {
            let mut gateway = self.gateway.lock().unwrap();
            ensure!(
                gateway.connected,
                "Fluxer gateway not connected; check fluxer_status"
            );
            let feed = &mut gateway.feed;
            let rx = feed
                .tx
                .get_or_insert_with(|| Sender::new(WINDOW))
                .subscribe();
            let recent = args
                .get("after")
                .map(|_| feed.recent.clone())
                .unwrap_or_default();
            (rx, feed.cursor, recent)
        };
        let filters = Filters::parse(args)?;
        let matched = |summary: &Summary| {
            json!({"matched":true, "timed_out":false,
            "waited_ms":start.elapsed().as_millis(), "message":summary.message})
        };
        let matches = |summary: &Summary| filters.matches(summary, &self.api.bot_id);
        if let Some(summary) = recent.into_iter().find(|m| matches(m)) {
            return Ok(matched(&summary));
        }
        let deadline = sleep_until(start + Duration::from_secs(filters.timeout_s));
        tokio::pin!(deadline);
        loop {
            let next = tokio::select! {
                biased;
                _ = &mut deadline => break,
                next = rx.recv() => next,
            };
            match next {
                Ok((seq, summary)) if seq > cursor && matches(&summary) => {
                    return Ok(matched(&summary));
                }
                Ok(_) => continue,
                Err(RecvError::Closed) => bail!("Fluxer gateway disconnected; check fluxer_status"),
                Err(RecvError::Lagged(_)) => {
                    bail!("Fluxer wait fell behind; check fluxer_history for missed messages")
                }
            }
        }
        Ok(json!({"matched":false, "timed_out":true, "waited_ms":start.elapsed().as_millis()}))
    }
}
