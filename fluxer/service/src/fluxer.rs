//! Only the fixed instance gets Authorization. In particular an attachment is
//! not a general URL fetcher, and the HTTP client never follows redirects.
mod webhook;
pub use webhook::Webhook;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use reqwest::{Client, RequestBuilder, Response, Url, redirect};
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;

pub const FORUM: &str = "1588098979680223232";
pub const GUILD: &str = "1588078072110776320";
pub const OPERATOR: &str = "1579003733386199040";
const ORIGIN: &str = "https://chat.mnemx.ai";
const GATEWAY: &str = "wss://chat.mnemx.ai/gateway";
const MAX_IMAGE: usize = 20 * 1024 * 1024;

pub struct Api {
    http: Client,
    origin: String,
    pub token: String,
    pub bot_id: String,
}

pub fn is_id(s: &str) -> bool {
    !s.starts_with('0') && s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u64>().is_ok()
}

pub fn mentions(event: &Value, bot: &str) -> bool {
    event["mentions"]
        .as_array()
        .is_some_and(|a| a.iter().any(|u| u["id"] == bot))
}

pub fn is_reply(event: &Value) -> bool {
    event["type"] == 19 || event["referenced_message"].is_object()
}

impl Api {
    pub async fn new(token: String) -> Result<Self> {
        Self::with_origin(token, ORIGIN.into()).await
    }

    #[cfg(test)]
    pub async fn fake(origin: String) -> Result<Self> {
        Self::with_origin("fake-test-key".into(), origin).await
    }

    async fn with_origin(token: String, origin: String) -> Result<Self> {
        let mut api = Self {
            http: Client::builder()
                .user_agent("eidolon-fluxer/0.1")
                .timeout(Duration::from_secs(20))
                .redirect(redirect::Policy::none())
                .no_proxy()
                .build()?,
            origin,
            token,
            bot_id: String::new(),
        };
        let me = api
            .request("users/@me", None)
            .await
            .context("cannot resolve Fluxer bot identity via GET /api/v1/users/@me")?;
        api.bot_id = me["id"]
            .as_str()
            .filter(|s| is_id(s))
            .context("invalid bot id from GET /api/v1/users/@me")?
            .to_owned();
        Ok(api)
    }

    // Don't surface response bodies, signed URLs, gateway frames or headers
    // in errors. They can contain credentials or unrelated guild content.
    pub(super) async fn request(&self, route: &str, body: Option<Value>) -> Result<Value> {
        let url = format!("{}/api/v1/{route}", self.origin);
        let request = match body {
            Some(value) => self.http.post(url).json(&value),
            None => self.http.get(url),
        };
        self.send(request)
            .await?
            .json()
            .await
            .context("invalid Fluxer response")
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response> {
        let response = self
            .authorize(request)
            .send()
            .await
            .context("Fluxer HTTP request failed")?;
        ensure!(
            response.status().is_success(),
            "Fluxer HTTP {}",
            response.status()
        );
        Ok(response)
    }

    pub async fn typing(&self, channel: &str) -> Result<()> {
        let url = format!("{}/api/v1/channels/{channel}/typing", self.origin);
        self.send(self.http.post(url)).await?; // 204 No Content
        Ok(())
    }

    fn authorize(&self, request: RequestBuilder) -> RequestBuilder {
        request.header("Authorization", format!("Bot {}", self.token))
    }

    pub async fn gateway(&self) -> Result<String> {
        let reply = self.request("gateway/bot", None).await?;
        ensure!(
            reply["url"] == GATEWAY && reply["shards"] == 1,
            "unexpected Fluxer gateway or shard count"
        );
        Ok(format!("{GATEWAY}?v=1&encoding=json"))
    }

    fn thread_id<'a>(&self, channel: &'a Value) -> Result<&'a str> {
        ensure!(
            channel["guild_id"] == GUILD
                && channel["parent_id"] == FORUM
                && channel["type"] == 11
                && channel["owner_id"] == self.bot_id,
            "not a thread owned by this bot in the sessions forum"
        );
        channel["id"]
            .as_str()
            .filter(|s| is_id(s))
            .context("invalid thread id")
    }

    pub async fn verify(&self, thread: &str) -> Result<()> {
        let channel = self.request(&format!("channels/{thread}"), None).await?;
        ensure!(self.thread_id(&channel)? == thread, "unexpected thread id");
        Ok(())
    }

    pub async fn open(&self, title: &str) -> Result<String> {
        ensure!(!title.contains(&self.token), "refusing credential in title");
        let post = self.request(&format!("channels/{FORUM}/threads"), Some(json!({
            "name": title, "message": {"content": "Connected to Eidolon. New assistant replies will appear here.", "allowed_mentions": {}}
        }))).await?;
        Ok(self.thread_id(&post)?.into())
    }

    pub async fn post_message(
        &self,
        thread: &str,
        text: &str,
        nonce: Option<&str>,
        webhook: Option<(&Webhook, &str)>,
    ) -> Result<Value> {
        ensure!(
            !text.contains(&self.token),
            "refusing credential in message"
        );
        let mut body = json!({"content": text, "allowed_mentions": {}});
        if let Some(nonce) = nonce {
            body["nonce"] = json!(nonce);
        }
        let message = if let Some((hook, label)) = webhook {
            body["username"] = json!(label);
            self.execute(hook, thread, body).await?
        } else {
            self.request(&format!("channels/{thread}/messages"), Some(body))
                .await?
        };
        ensure!(
            message["id"].as_str().is_some_and(is_id),
            "no message id returned"
        );
        Ok(message)
    }

    fn image_request(&self, thread: &str, id: &str, source: &str) -> Result<RequestBuilder> {
        let url = Url::parse(source).context("invalid attachment URL")?;
        ensure!(
            url.origin().ascii_serialization() == self.origin
                && url.username().is_empty()
                && url.password().is_none(),
            "unexpected attachment origin"
        );
        let media = format!("/media/attachments/{thread}/{id}/");
        let api = format!("/api/v1/channels/{thread}/attachments/{id}/");
        let path = url.path();
        if path.starts_with(&media) {
            return Ok(self.http.get(url));
        }
        ensure!(
            path.starts_with(&api) && !path[api.len()..].contains('/'),
            "unexpected attachment route"
        );
        Ok(self.authorize(self.http.get(url)))
    }

    pub async fn image(
        &self,
        thread: &str,
        message: &str,
        attachment: &Value,
        dir: &Path,
    ) -> Result<PathBuf> {
        let id = attachment["id"]
            .as_str()
            .filter(|s| is_id(s))
            .context("invalid attachment id")?;
        let mime = attachment["content_type"].as_str().unwrap_or_default();
        let ext = match mime {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/gif" => "gif",
            "image/webp" => "webp",
            "image/bmp" => "bmp",
            "image/heic" => "heic",
            "image/avif" => "avif",
            _ => anyhow::bail!("unsupported attachment type"),
        };
        ensure!(
            attachment["size"].as_u64().unwrap_or(0) <= MAX_IMAGE as u64,
            "image too large"
        );
        let source = attachment["url"].as_str().context("expired attachment")?;
        let mut response = self
            .image_request(thread, id, source)?
            .send()
            .await
            .context("image download failed")?;
        ensure!(
            response.status().is_success(),
            "image HTTP {}",
            response.status()
        );
        // Never use a supplied filename: only validated IDs and our suffix.
        let path = dir.join(format!("{message}_{id}.{ext}"));
        let temp = tempfile::NamedTempFile::new_in(dir)?;
        let mut file = tokio::fs::File::from_std(temp.reopen()?);
        let mut size = 0;
        while let Some(bytes) = response
            .chunk()
            .await
            .context("interrupted image download")?
        {
            size += bytes.len();
            ensure!(size <= MAX_IMAGE, "image too large");
            file.write_all(&bytes).await?;
        }
        ensure!(size > 0, "empty image");
        file.flush().await?;
        temp.persist(&path)?;
        Ok(path)
    }
}
