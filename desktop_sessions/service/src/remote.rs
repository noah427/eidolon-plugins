//! The far half: the desktop's LAN door. `GET /api/host/sessions` lists the
//! sessions the operator shared; `POST /s/{id}/api/peer` wakes one **as a
//! remote peer**. Everything here is a claim by the far side; the host turns
//! a row's `unreachable` into a `peer_hole` and shows `queued`/`wake` as
//! claims, never as a receipt.
//!
//! The credential is a **peer-scoped** paired device: it can read the exposed
//! roster and send a peer wake, and nothing else of the desktop's door. The
//! TLS trust is one pinned key — the sha256 of the host certificate's
//! SubjectPublicKeyInfo, carried in the pairing payload — never a system CA
//! store and never an advertisement.

use std::time::Duration;

use std::sync::Arc;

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

/// One row of the desktop roster, as much of it as a claim is made from.
/// The door's row carries more (project, last, context, base); a claim has no
/// place for it and this struct ignores what it does not read.
#[derive(Debug, Deserialize)]
struct Row {
    id: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    title: String,
    #[serde(default)]
    busy: bool,
    #[serde(default)]
    attachable: bool,
    #[serde(default)]
    model: String,
}

pub struct Door {
    base: String,
    token: String,
    pub source: String,
    http: Client,
}

/// A client that trusts exactly one host: the one whose certificate's public
/// key hashes to the pin the operator carried. TLS 1.3 only, like the host.
#[derive(Debug)]
struct Pinned {
    pin: String,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl rustls::client::danger::ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        let (_, cert) = x509_parser::parse_x509_certificate(end_entity.as_ref())
            .map_err(|_| rustls::Error::General("the host's certificate did not parse".into()))?;
        let digest = ring::digest::digest(&ring::digest::SHA256, cert.public_key().raw);
        let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        if hex == self.pin {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("the host's pin did not match the one it was given".into()))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &rustls::pki_types::CertificateDer<'_>,
        dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

impl Door {
    pub fn new(base: String, pin: Option<String>, token: String, source: String) -> Result<Self> {
        let mut builder = Client::builder()
            .user_agent("eidolon-desktop-sessions/0.1")
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy();
        if let Some(pin) = pin {
            // The ring provider, not the post-quantum default: the host's
            // verifier is the same one the phone's client uses.
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let config = rustls::ClientConfig::builder_with_provider(provider.clone())
                .with_protocol_versions(&[&rustls::version::TLS13])
                .expect("TLS 1.3 is a version this build knows")
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(Pinned { pin, provider }))
                .with_no_client_auth();
            builder = builder.use_preconfigured_tls(config);
        }
        let http = builder.build()?;
        Ok(Self { base: base.trim_end_matches('/').to_owned(), token, source, http })
    }

    /// The desktop's exposed sessions, as the host's claim rows: a session's
    /// own label (or its title when it has none), `busy`/`idle` from the
    /// door's claim, and a session whose doorbell does not answer left out —
    /// a wake cannot reach it.
    pub async fn peers(&self) -> Result<Vec<Claim>> {
        let reply: Value = tokio::time::timeout(LIST_WAIT, async {
            let response = self
                .http
                .get(format!("{}/api/host/sessions", self.base))
                .bearer_auth(&self.token)
                .send()
                .await?;
            let status = response.status();
            ensure!(status.is_success(), "desktop door answered {status}");
            Ok::<_, anyhow::Error>(response.json().await?)
        })
        .await
        .context("desktop door timed out")??;
        let rows = reply
            .get("sessions")
            .cloned()
            .context("desktop door sent no session list")?;
        let rows: Vec<Row> =
            serde_json::from_value(rows).context("desktop door sent an invalid session list")?;
        let mut claims = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for row in rows {
            if !row.attachable {
                continue;
            }
            ensure!(valid_key(&row.id), "desktop door sent an invalid session key");
            ensure!(seen.insert(row.id.clone()), "desktop door sent a duplicate session key");
            let label = row
                .label
                .filter(|l| !l.trim().is_empty())
                .or_else(|| Some(row.title.clone()))
                .map(|l| flatten(&l))
                .filter(|l| !l.is_empty());
            claims.push(Claim {
                id: row.id,
                label,
                state: Some(if row.busy { "busy" } else { "idle" }.into()),
                cwd: None,
                provider: None,
                model: (!row.model.trim().is_empty()).then_some(row.model),
                tags: Vec::new(),
                questions: Vec::new(),
            });
        }
        Ok(claims)
    }

    /// Wake one exposed session as a remote peer: **one attempt, no retry**.
    /// The reply is the door's own claim: `queued`, and whether the wake was
    /// accepted. `from` — the sending session on this machine — rides the
    /// body when the host named one, so the far side can say who spoke; it is
    /// a claim the door carries, never something it checks.
    pub async fn deliver(&self, session: &str, text: &str, from: Option<&str>) -> Result<Value> {
        let body = match from {
            Some(from) => json!({ "text": text, "from": from }),
            None => json!({ "text": text }),
        };
        let reply: Value = tokio::time::timeout(SEND_WAIT, async {
            let response = self
                .http
                .post(format!("{}/s/{session}/api/peer", self.base))
                .bearer_auth(&self.token)
                .json(&body)
                .send()
                .await?;
            let status = response.status();
            ensure!(status.is_success(), "desktop door answered {status}");
            Ok::<_, anyhow::Error>(response.json().await?)
        })
        .await
        .context("desktop door timed out")??;
        Ok(reply)
    }
}

/// One line of untrusted text: control characters become spaces and a run of
/// whitespace one space; a label is a claim's display name, not a document.
fn flatten(text: &str) -> String {
    let clean: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    clean.split_whitespace().collect::<Vec<_>>().join(" ")
}
