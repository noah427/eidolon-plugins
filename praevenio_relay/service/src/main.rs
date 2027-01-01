//! The remote Praevenio relay: an Eidolon plugin that offers a remote
//! Praevenio seat's channels to the local roster as plugin peers.
//!
//! The harness dials `<Presence::root()>/.plugin-praevenio.sock` on this
//! machine; this service answers it and forwards to the remote door over
//! HTTPS with a bearer token. It holds no transcript and wakes nothing itself:
//! the far-side Praevenio owns the waker, and the reply's `queued` and `wake`
//! are claims, never receipts.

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
    // the service is told which plugin it answers for: two relays (one per
    // box) share one binary and own two sockets.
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
            other => bail!("unknown argument {other:?}; usage: eidolon-praevenio --plugin <plugin-name>"),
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

/// `PRAEVENIO_URL` — the remote door's base URL, required. `PRAEVENIO_TOKEN_FILE`
/// — the bearer token, a private regular file (default
/// `~/.config/eidolon/secrets/praevenio-relay.key`). `PRAEVENIO_SOURCE` — the
/// remote seat's source key (default `fluxer`, the one the pinned manifest
/// declares).
fn config() -> Result<Door> {
    let raw = std::env::var("PRAEVENIO_URL")
        .context("PRAEVENIO_URL is not set (the remote Praevenio door's base URL)")?;
    let url = reqwest::Url::parse(raw.trim()).context("PRAEVENIO_URL is not an absolute URL")?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]" | "::1"));
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "PRAEVENIO_URL must be https (http is allowed only for a loopback door)"
    );
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let token_file = std::env::var_os("PRAEVENIO_TOKEN_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config/eidolon/secrets/praevenio-relay.key"));
    let token = token(&token_file)?;
    let source = std::env::var("PRAEVENIO_SOURCE").unwrap_or_else(|_| "fluxer".into());
    ensure!(
        valid_key(&source),
        "PRAEVENIO_SOURCE must be 1–96 characters of [A-Za-z0-9_-]"
    );
    Door::new(url.to_string().trim_end_matches('/').to_owned(), token, source)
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
        "expected a bare bearer token"
    );
    Ok(key.into())
}
