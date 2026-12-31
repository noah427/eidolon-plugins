use std::{
    collections::VecDeque,
    sync::Arc,
    time::{Duration, SystemTime},
};

use crate::{
    App,
    fluxer::{GUILD, OPERATOR, is_id},
};
use anyhow::{Context, Result};
use serde_json::Value;
use tokio::sync::mpsc;

// This is an operator door, not a general guild chat bot. Even a guild admin,
// a webhook and another session of our own bot are not this person.
pub fn eligible(event: &Value) -> bool {
    event["guild_id"] == GUILD && event["channel_type"] == 11
        && event["author"]["id"] == OPERATOR && event["author"]["bot"] != true
        && event["webhook_id"].is_null() && matches!(event["type"].as_u64(), Some(0 | 19))
        && event["flags"].as_u64().unwrap_or(0) & 2 == 0 // IS_CROSSPOST
        && event["id"].as_str().is_some_and(is_id)
        && event["channel_id"].as_str().is_some_and(is_id)
}

pub fn command(event: &Value) -> Option<&str> {
    event["content"]
        .as_str()
        .filter(|line| line.starts_with('/'))
}

// Keep network and CLI I/O off the heartbeat loop. Only validated events for
// a currently bound thread may enter this queue, and close is checked again
// after downloading photos, just before delivery.
pub async fn inbound(app: Arc<App>, mut rx: mpsc::Receiver<Value>) {
    let mut recent = VecDeque::new();
    while let Some(event) = rx.recv().await {
        // Recheck at the privileged boundary, not just at gateway enqueue.
        if !eligible(&event) {
            continue;
        }
        let thread = event["channel_id"].as_str().unwrap();
        let message = event["id"].as_str().unwrap();
        if recent.iter().any(|s| s == message) {
            continue;
        }
        if recent.len() == 256 {
            recent.pop_front();
        }
        recent.push_back(message.to_owned());
        let result = deliver(&app, thread, message, &event).await;
        app.bindings.runtime(thread, |b| {
            b.inbound_error = result.err().map(|e| e.to_string())
        });
    }
}

async fn deliver(app: &App, thread: &str, message: &str, event: &Value) -> Result<()> {
    let binding = app.bindings.active(thread)?;
    // A slash owns the entire message, even on a typo or a failed command.
    // Don't download its attachments or fall through to the operator inbox.
    if let Some(line) = command(event) {
        return crate::commands::handle(app, thread, message, &binding.session_id, line).await;
    }
    let mut text = event["content"].as_str().unwrap_or_default().to_owned();
    if let Some(files) = event["attachments"].as_array() {
        for file in files.iter().take(10) {
            if !text.is_empty() {
                text.push('\n');
            }
            match app.api.image(thread, message, file, &app.host.images).await {
                Ok(path) => text.push_str(&format!("[Fluxer image: {}]", path.display())),
                Err(_) => text.push_str("[Fluxer attachment unavailable or unsupported]"),
            }
        }
    }
    if text.trim().is_empty() {
        return Ok(());
    }
    let binding = app.bindings.active(thread)?;
    app.host.send(&binding.session_id, &text).await
}

// Budget UTF-16 units as well as Unicode scalars. No slicing in the middle
// of a code point. A whitespace-only chunk isn't a sendable message.
pub fn chunks(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = text;
    std::iter::from_fn(move || {
        if rest.is_empty() {
            return None;
        }
        let mut used = 0;
        let end = rest
            .char_indices()
            .find_map(|(i, c)| {
                used += c.len_utf16();
                (used > 2000).then_some(i)
            })
            .unwrap_or(rest.len());
        let (head, tail) = rest.split_at(end);
        rest = tail;
        Some(head)
    })
    .filter(|s| !s.trim().is_empty())
}

// A worker per binding: one slow session, or a failed POST, must not stall
// the rest. An idle log costs a stat, not a process and a journal decode.
pub fn follow(app: Arc<App>, thread: String) {
    tokio::spawn(async move {
        let mut seen = None;
        while let Some(binding) = app.bindings.snapshot().get(&thread).cloned() {
            let result = poll(&app, &thread, &binding, &mut seen).await;
            let wait = if result.is_ok() { 3 } else { 15 };
            app.bindings.runtime(&thread, |b| {
                b.outbound_error = result.err().map(|e| e.to_string())
            });
            tokio::time::sleep(Duration::from_secs(wait)).await;
        }
    });
}

pub async fn poll(
    app: &App,
    thread: &str,
    binding: &crate::bindings::Binding,
    seen: &mut Option<(SystemTime, u64)>,
) -> Result<()> {
    if !binding.verified {
        app.api.verify(thread).await?;
        app.bindings.runtime(thread, |b| b.verified = true);
    }
    let meta = app.host.log_path(&binding.session_id)?.metadata()?;
    let stamp = (meta.modified()?, meta.len());
    if *seen == Some(stamp) {
        return Ok(());
    }
    let batch = app
        .host
        .log(&binding.session_id, Some(binding.after))
        .await?;
    let mut after = binding.after;
    let mut part = binding.part;
    for (id, text) in batch.replies {
        // Refuse before splitting, even if a key would span two chunks.
        anyhow::ensure!(
            !text.contains(&app.api.token),
            "refusing credential in reply"
        );
        let mut pieces = chunks(&text).enumerate().skip(part).peekable();
        while let Some((i, piece)) = pieces.next() {
            app.bindings.active(thread)?;
            // Fluxer deduplicates a nonce for five minutes. Use the same one
            // on an uncertain retry and checkpoint each confirmed chunk.
            let nonce = format!("{:016x}{id:012x}{i:04x}", thread.parse::<u64>()?);
            app.api.post(thread, piece, Some(&nonce)).await?;
            (after, part) = if pieces.peek().is_none() {
                (id, 0)
            } else {
                (id - 1, i + 1)
            };
            checkpoint(app, thread, after, part)?;
        }
    }
    if let Some(last) = batch.last
        && last > after
    {
        checkpoint(app, thread, last, 0)?;
    }
    *seen = Some(stamp);
    Ok(())
}

fn checkpoint(app: &App, thread: &str, after: u64, part: usize) -> Result<()> {
    app.bindings.commit(|map| {
        let binding = map.get_mut(thread).context("thread closed")?;
        binding.after = after;
        binding.part = part;
        Ok(())
    })
}
