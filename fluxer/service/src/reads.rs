//! Explicit reads are guild-wide. They do not subscribe the gateway to
//! anything or let a caller choose a different guild, DM or request route.
use crate::fluxer::{Api, GUILD, is_id};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};

fn page(args: &Value, key: &str, default: u64, max: u64) -> Result<u64> {
    match args.get(key) {
        None => Ok(default),
        Some(value) => value
            .as_u64()
            .filter(|n| (1..=max).contains(n))
            .with_context(|| format!("{key} must be 1–{max}")),
    }
}

fn id(value: &Value) -> Result<&str> {
    value
        .as_str()
        .filter(|s| is_id(s))
        .context("expected a decimal ID string")
}

// Do not dump whole API responses into the session. In particular omit
// attachment signatures, users' profile data and nested referenced messages.
pub fn message(m: &Value) -> Value {
    let attachments: Vec<_> = m["attachments"].as_array().into_iter().flatten()
        .map(|a| json!({"filename":a["filename"], "content_type":a["content_type"], "size":a["size"]})).collect();
    json!({"id":m["id"], "channel_id":m["channel_id"], "timestamp":m["timestamp"],
        "author_id":m["author"]["id"], "author":m["author"]["username"], "content":m["content"],
        "reply_to":m["message_reference"]["message_id"], "attachments":attachments})
}

fn messages(rows: &Value) -> Result<Vec<Value>> {
    Ok(rows
        .as_array()
        .context("invalid message page")?
        .iter()
        .map(message)
        .collect())
}

fn channels(rows: &Value) -> Result<Vec<Value>> {
    Ok(rows.as_array().context("invalid channel list")?.iter().map(|c| {
        json!({"id":c["id"], "name":c["name"], "type":c["type"], "parent_id":c["parent_id"]})
    }).collect())
}

impl Api {
    pub async fn channels(&self) -> Result<Value> {
        let list = self
            .request(&format!("guilds/{GUILD}/channels"), None)
            .await?;
        let active = self
            .request(&format!("guilds/{GUILD}/threads/active"), None)
            .await?;
        Ok(
            json!({"guild_id": GUILD, "channels": channels(&list)?, "active_threads": channels(&active["threads"])?}),
        )
    }

    pub async fn history(&self, args: &Value) -> Result<Value> {
        let channel = id(&args["channel_id"])?;
        let limit = page(args, "limit", 20, 100)?;
        ensure!(
            args.get("before").is_none() || args.get("after").is_none(),
            "choose before or after"
        );
        let mut route = format!("channels/{channel}/messages?limit={limit}");
        for key in ["before", "after"] {
            if let Some(value) = args.get(key) {
                route.push_str(&format!("&{key}={}", id(value)?));
            }
        }
        let info = self.request(&format!("channels/{channel}"), None).await?;
        ensure!(
            info["guild_id"] == GUILD && info["id"] == channel,
            "not a channel in this guild"
        );
        let rows = self.request(&route, None).await?;
        Ok(json!({"channel_id":channel, "messages":messages(&rows)?}))
    }

    pub async fn search(&self, args: &Value) -> Result<Value> {
        let mut body = json!({"scope":"current", "context_guild_id":GUILD,
            "hits_per_page":page(args, "limit", 10, 25)?, "page":page(args, "page", 1, 400)?});
        if let Some(query) = args.get("query") {
            let text = query.as_str().context("expected query text")?.trim();
            ensure!(
                (1..=1024).contains(&text.chars().count()),
                "query must be 1–1024 characters"
            );
            body["content"] = json!(text);
        }
        for (input, key) in [("channel_id", "channel_ids"), ("author_id", "author_id")] {
            if let Some(value) = args.get(input) {
                body[key] = json!([id(value)?]);
            }
        }
        for (input, key) in [("before", "max_id"), ("after", "min_id")] {
            if let Some(value) = args.get(input) {
                body[key] = json!(id(value)?);
            }
        }
        if let Some(has) = args.get("has") {
            ensure!(
                matches!(
                    has.as_str(),
                    Some(
                        "image"
                            | "sound"
                            | "video"
                            | "file"
                            | "sticker"
                            | "embed"
                            | "link"
                            | "snapshot"
                    )
                ),
                "invalid has filter"
            );
            body["has"] = json!([has]);
        }
        let response = self.request("search/messages", Some(body)).await?;
        if response["indexing"] == true {
            return Ok(json!({"indexing":true}));
        }
        Ok(
            json!({"page":response["page"], "total":response["total"], "hits_per_page":response["hits_per_page"],
            "messages":messages(&response["messages"])?}),
        )
    }
}
