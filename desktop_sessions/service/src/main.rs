//! The desktop-sessions peer source: an Eidolon plugin that offers a desktop
//! LAN door's **exposed sessions** to the local roster as plugin peers.
//!
//! The harness dials `<Presence::root()>/.plugin-<plugin>.sock` on this
//! machine; this service answers it and forwards to the desktop's LAN door
//! over TLS, pinned to the certificate the pairing payload named, with a
//! **peer-scoped** paired device's credential. The far side owns the session
//! and its turns; what comes back is the door's own claims (`queued`, `wake`),
//! never a receipt. Nothing here holds a transcript, wakes a turn itself, or
//! can read one.

mod peers;
mod remote;

use std::{
    fs::OpenOptions,
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, bail, ensure};

use remote::{Door, valid_key};

fn main() -> Result<()> {
    // The host derives the socket name from the plugin's manifest name, so
    // the service is told which plugin it answers for.
    let plugin = plugin_name()?;
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build()?;
    runtime.block_on(async {
        let door = Arc::new(config()?);
        peers::start(door, peers::socket_path(&plugin))?;
        std::future::pending::<()>().await;
        Ok(())
    })
}

/// `--plugin <name>` from the manifest's service declaration.
fn plugin_name() -> Result<String> {
    let mut plugin: Option<String> = None;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--plugin" => plugin = args.next(),
            other => bail!("unknown argument {other:?}; usage: eidolon-desktop-sessions --plugin <plugin-name>"),
        }
    }
    let plugin = plugin.context("--plugin <plugin-name> is required")?;
    ensure!(
        matches!(plugin.chars().next(), Some(c) if c.is_ascii_lowercase())
            && plugin.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_'),
        "--plugin must be a plugin name ([a-z][a-z0-9_]*)"
    );
    Ok(plugin)
}

/// `DESKTOP_SESSIONS_URL` — the desktop LAN door's base URL, required.
/// `DESKTOP_SESSIONS_PIN` — the sha256 SPKI pin from the pairing payload,
/// required for an https door. `DESKTOP_SESSIONS_TOKEN_FILE` — the paired
/// device's credential, a private regular file (default
/// `~/.config/eidolon/secrets/desktop-sessions.key`). `DESKTOP_SESSIONS_SOURCE`
/// — the source key (default `sessions`, the one the manifest declares).
fn config() -> Result<Door> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    // Environment first; then a small JSON file in the config directory
    // (`$XDG_CONFIG_HOME/eidolon/desktop_sessions.json`, or under `~/.config`).
    // A service started from a host that scrubs the environment — the Pi's
    // hestia tick — has nowhere else to read its settings.
    let file = std::env::var_os("DESKTOP_SESSIONS_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".config"))
                .join("eidolon")
                .join("desktop_sessions.json")
        });
    let from_file: serde_json::Value = std::fs::read(&file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(serde_json::Value::Null);
    let pick = |env: &str, key: &str| -> Option<String> {
        std::env::var(env)
            .ok()
            .filter(|v| !v.trim().is_empty())
            .or_else(|| from_file.get(key).and_then(|v| v.as_str()).map(str::to_owned))
    };
    let raw = pick("DESKTOP_SESSIONS_URL", "url")
        .context("DESKTOP_SESSIONS_URL is not set and the config file names no `url`")?;
    let url = reqwest::Url::parse(raw.trim()).context("DESKTOP_SESSIONS_URL is not an absolute URL")?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]" | "::1"));
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "DESKTOP_SESSIONS_URL must be https (http is allowed only for a loopback door)"
    );
    let pin = pick("DESKTOP_SESSIONS_PIN", "pin")
        .map(|p| p.trim().to_ascii_lowercase())
        .filter(|p| !p.is_empty());
    if url.scheme() == "https" {
        let given = pin.as_deref().context(
            "DESKTOP_SESSIONS_PIN is required for an https door (the pin in the pairing payload)",
        )?;
        ensure!(
            given.len() == 64 && given.bytes().all(|b| b.is_ascii_hexdigit()),
            "DESKTOP_SESSIONS_PIN must be the 64-hex sha256 SPKI pin from the pairing payload"
        );
    }
    let token_file = pick("DESKTOP_SESSIONS_TOKEN_FILE", "token_file")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config/eidolon/secrets/desktop-sessions.key"));
    let token = token(&token_file)?;
    let source = pick("DESKTOP_SESSIONS_SOURCE", "source").unwrap_or_else(|| "sessions".into());
    ensure!(
        valid_key(&source),
        "DESKTOP_SESSIONS_SOURCE must be 1–96 characters of [A-Za-z0-9_-]"
    );
    Door::new(url.to_string().trim_end_matches('/').to_owned(), pin, token, source)
}

fn token(path: &Path) -> Result<String> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
        "expected a private regular token file owned by this user (chmod 600)"
    );
    let mut key = String::new();
    file.read_to_string(&mut key)?;
    let key = key.trim();
    ensure!(
        !key.is_empty() && key.len() <= 256 && key.bytes().all(|b| b.is_ascii_graphic()),
        "expected a bare credential"
    );
    Ok(key.into())
}
