//! Bot auth manages the webhook. Execution uses only its secret URL: never
//! propagate a reqwest error (which can contain that URL) or a response body.
use anyhow::{Context, Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{Api, GUILD, is_id};

const NAME: &str = "Eidolon";

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Webhook {
    pub parent_id: String,
    id: String,
    token: String,
}

impl Webhook {
    pub fn contains_token(&self, text: &str) -> bool {
        text.contains(&self.token)
    }

    fn from_response(data: &Value, parent: &str, bot: &str) -> Result<Self> {
        ensure!(
            data["guild_id"] == GUILD
                && data["channel_id"] == parent
                && data["type"] == 1
                && data["user"]["id"] == bot,
            "unexpected webhook owner or channel"
        );
        let id = data["id"]
            .as_str()
            .filter(|s| is_id(s))
            .context("invalid webhook id")?;
        let token = data["token"]
            .as_str()
            .filter(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
            .context("missing or invalid webhook token")?;
        Ok(Self {
            parent_id: parent.into(),
            id: id.into(),
            token: token.into(),
        })
    }
}

impl Api {
    async fn thread_parent(&self, thread: &str) -> Result<String> {
        ensure!(is_id(thread), "expected a numeric thread id");
        let channel = self.request(&format!("channels/{thread}"), None).await?;
        ensure!(
            channel["guild_id"] == GUILD && channel["id"] == thread && channel["type"] == 11,
            "expected a type 11 thread in this guild"
        );
        let parent = channel["parent_id"]
            .as_str()
            .filter(|s| is_id(s) && *s != thread)
            .context("invalid thread parent")?;
        Ok(parent.into())
    }

    pub async fn bind_webhook(&self, thread: &str) -> Result<Webhook> {
        let parent = self.thread_parent(thread).await?;
        let channel = self.request(&format!("channels/{parent}"), None).await?;
        ensure!(
            channel["guild_id"] == GUILD && channel["id"] == parent,
            "unexpected parent channel"
        );
        // A channel has a limited number of webhook slots. Share only our own
        // named hook across binds, including after the last thread was closed.
        let route = format!("channels/{parent}/webhooks");
        let list = self.request(&route, None).await?;
        for hook in list.as_array().context("invalid webhook list")? {
            if hook["name"] == NAME && hook["user"]["id"] == self.bot_id && hook["type"] == 1 {
                return Webhook::from_response(hook, &parent, &self.bot_id);
            }
        }
        let hook = self.request(&route, Some(json!({"name": NAME}))).await?;
        Webhook::from_response(&hook, &parent, &self.bot_id)
    }

    pub async fn verify_webhook(&self, thread: &str, hook: &Webhook) -> Result<()> {
        let parent = self.thread_parent(thread).await?;
        ensure!(
            parent == hook.parent_id && is_id(&hook.id),
            "unexpected parent or webhook id"
        );
        let current = self.request(&format!("webhooks/{}", hook.id), None).await?;
        ensure!(
            Webhook::from_response(&current, &parent, &self.bot_id)? == *hook,
            "webhook no longer matches binding"
        );
        Ok(())
    }

    pub(super) async fn execute(&self, hook: &Webhook, thread: &str, body: Value) -> Result<Value> {
        // wait=true makes Fluxer return the message instead of a bare 204.
        let url = format!(
            "{}/api/v1/webhooks/{}/{}?thread_id={thread}&wait=true",
            self.origin, hook.id, hook.token
        );
        let response = self
            .http
            .post(url)
            .json(&body)
            .send()
            .await
            .map_err(|_| anyhow!("Fluxer webhook request failed"))?;
        ensure!(
            response.status().is_success(),
            "Fluxer webhook HTTP {}",
            response.status()
        );
        let message: Value = response
            .json()
            .await
            .map_err(|_| anyhow!("invalid Fluxer webhook response"))?;
        ensure!(
            message["channel_id"] == thread && message["webhook_id"] == hook.id,
            "unexpected webhook reply channel or author"
        );
        Ok(message)
    }
}
