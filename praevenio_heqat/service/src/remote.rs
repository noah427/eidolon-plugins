//! The remote half: a Praevenio door that lists a seat's conversations and
//! delivers a message to one of them. Everything here is a claim by the far
//! side; the host turns a row's `unreachable` into a `peer_hole` and shows
//! `queued`/`wake` as claims, never as a receipt.

use std::time::Duration;

use anyhow::{Context, Result, ensure};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// The host abandons a list read after 750 ms and a send after 5 s, so the
/// door gets what is left of each budget.
const LIST_WAIT: Duration = Duration::from_millis(600);
const SEND_WAIT: Duration = Duration::from_secs(4);

/// One host key: the same alphabet the host accepts for a plugin peer key.
pub fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 96 && key.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

/// The host's own claim shape, so a relayed row is exactly what the host
/// already parses — unknown fields are refused here rather than forwarded to
/// fail as "invalid" on the far side of the socket.
#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Claim {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<Question>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub id: String,
    pub text: String,
}

pub struct Door {
    base: String,
    token: String,
    pub source: String,
    http: Client,
}

impl Door {
    pub fn new(base: String, token: String, source: String) -> Result<Self> {
        let http = Client::builder()
            .user_agent("eidolon-praevenio/0.1")
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()?;
        Ok(Self { base: base.trim_end_matches('/').to_owned(), token, source, http })
    }

    /// The seat's conversations, validated into the host's claim shape.
    pub async fn peers(&self) -> Result<Vec<Claim>> {
        let reply: Value = tokio::time::timeout(LIST_WAIT, async {
            let response = self
                .http
                .get(format!("{}/peers?source={}", self.base, self.source))
                .bearer_auth(&self.token)
                .send()
                .await?;
            let status = response.status();
            ensure!(status.is_success(), "remote door answered {status}");
            Ok::<_, anyhow::Error>(response.json().await?)
        })
        .await
        .context("remote door timed out")??;
        let rows: Vec<Claim> =
            serde_json::from_value(reply).context("remote door sent an invalid claim list")?;
        let mut seen = std::collections::BTreeSet::new();
        for row in &rows {
            ensure!(valid_key(&row.id), "remote door sent an invalid conversation key");
            ensure!(seen.insert(row.id.clone()), "remote door sent a duplicate conversation key");
            let mut questions = std::collections::BTreeSet::new();
            for q in &row.questions {
                ensure!(
                    valid_key(&q.id) && questions.insert(q.id.clone()),
                    "remote door sent an invalid question"
                );
            }
        }
        Ok(rows)
    }

    /// Deliver one message to one conversation on the remote waker. The reply
    /// is the door's own claim: `queued` and whether the wake was accepted.
    pub async fn deliver(
        &self,
        conversation: &str,
        text: &str,
        from: Option<&str>,
        id: &str,
    ) -> Result<Value> {
        let body = json!({
            "source": self.source,
            "conversation": conversation,
            "text": text,
            "from": from,
            "id": id,
        });
        let reply: Value = tokio::time::timeout(SEND_WAIT, async {
            let response = self
                .http
                .post(format!("{}/deliver", self.base))
                .bearer_auth(&self.token)
                .json(&body)
                .send()
                .await?;
            let status = response.status();
            ensure!(status.is_success(), "remote door answered {status}");
            Ok::<_, anyhow::Error>(response.json().await?)
        })
        .await
        .context("remote door timed out")??;
        Ok(reply)
    }
}
