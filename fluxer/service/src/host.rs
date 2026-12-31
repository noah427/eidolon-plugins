//! `eidolon log` takes a path. Use only live session IDs for `send` and
//! `context`: never open a live binary journal in repair mode.
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

use crate::fluxer::is_id;

pub struct Host {
    pub cli: PathBuf,
    pub sessions: PathBuf,
    pub images: PathBuf,
}

#[derive(Default)]
pub struct Batch {
    pub last: Option<u64>,
    pub replies: Vec<(u64, String)>,
}

impl Batch {
    fn read(&mut self, line: &str, baseline: bool) -> Result<()> {
        let record: Value = serde_json::from_str(line).context("invalid eidolon log JSON")?;
        let id = record["id"]
            .as_u64()
            .context("missing eidolon log record id")?;
        self.last = Some(id);
        if !baseline
            && let Some(parts) = record
                .pointer("/kind/AssistantMessage/content")
                .and_then(Value::as_array)
        {
            // Select text positively. Tool input, thinking, notes, user messages
            // and tool output must never be rendered into the public thread.
            let text = parts
                .iter()
                .filter(|p| p["type"] == "text")
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n");
            if !text.trim().is_empty() {
                self.replies.push((id, text));
            }
        }
        Ok(())
    }
}

// `inspect` has no JSON mode. Its heading, block and source labels can
// contain private paths and prompt excerpts. Publish only the summary rows,
// never the full report as a fallback if the CLI's layout changes.
fn inspect_summary(report: &str) -> Result<String> {
    const UNKNOWN: &str = "Unrecognised Eidolon context report; inspect it locally.";
    let mut lines = report.lines().rev();
    let floor = lines
        .next()
        .filter(|s| s.starts_with("floor: "))
        .context(UNKNOWN)?;
    let input = lines
        .next()
        .filter(|s| s.starts_with("last measured input: "))
        .context(UNKNOWN)?;
    let total = lines
        .find(|line| {
            line.strip_suffix("c total").is_some_and(|n| {
                n.trim_end_matches('k')
                    .bytes()
                    .all(|c| c.is_ascii_digit() || c == b'.')
            })
        })
        .context(UNKNOWN)?;
    Ok(format!("{total}\n{input}\n{floor}"))
}

impl Host {
    pub fn log_path(&self, session: &str) -> Result<PathBuf> {
        ensure!(
            is_id(session),
            "expected a numeric session id, never a label or channel"
        );
        let path = self.sessions.join(format!("{session}.eid"));
        ensure!(
            path.symlink_metadata().is_ok_and(|m| m.is_file()),
            "session log not found"
        );
        Ok(path)
    }

    // On open, stream to the head without keeping the session's history. On
    // each poll, --after asks only for the records above the persisted cursor.
    pub async fn log(&self, session: &str, after: Option<u64>) -> Result<Batch> {
        let mut cmd = Command::new(&self.cli);
        cmd.arg("log").arg(self.log_path(session)?).arg("--json");
        if let Some(after) = after {
            cmd.arg("--after").arg(after.to_string());
        }
        timeout(Duration::from_secs(45), async {
            let mut child = cmd
                .kill_on_drop(true)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("cannot run eidolon log")?;
            let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
            let mut batch = Batch::default();
            while let Some(line) = lines.next_line().await? {
                batch.read(&line, after.is_none())?;
            }
            ensure!(child.wait().await?.success(), "eidolon log failed");
            Ok(batch)
        })
        .await
        .context("eidolon log timed out")?
    }

    pub async fn context(&self, session: &str, args: &[&str], limit: Duration) -> Result<String> {
        // `context --session` treats an existing relative path as a log
        // *before* it tries a live ID. Don't let a file in the project cast
        // a command intended for the live owner onto the offline write path.
        let root = Path::new("/");
        ensure!(
            is_id(session) && matches!(root.join(session).try_exists(), Ok(false)),
            "Cannot safely address the bound session by ID."
        );
        let mut cmd = Command::new(&self.cli);
        cmd.current_dir(root)
            .args(["context", "--session", session])
            .args(args)
            .kill_on_drop(true)
            .stdin(Stdio::null());
        let out = timeout(limit, cmd.output())
            .await
            .with_context(|| format!("Timed out after {limit:?} waiting for Eidolon. A change may still be queued; check the session before retrying."))?
            .context("Cannot run eidolon context on the host.")?;
        if !out.status.success() {
            // Stderr may include private config, paths or provider errors.
            // Report known failures without publishing raw diagnostics.
            let error = String::from_utf8_lossy(&out.stderr);
            let reason = if error.contains("names no live session") {
                "The bound session isn't running."
            } else if error.contains("no open decision") {
                "No open decision with that ID on this branch."
            } else if error.contains("not on this branch") {
                "That record isn't on this branch."
            } else if error.contains("unrecognized subcommand") {
                "This command isn't available in the host's Eidolon CLI."
            } else if error.contains("did not apply") || error.contains("refused") {
                "The session refused the command. Check its local diagnostics."
            } else {
                "Eidolon command failed. Check the session locally before retrying."
            };
            anyhow::bail!("{reason}");
        }
        let text = std::str::from_utf8(&out.stdout)
            .context("Invalid UTF-8 in Eidolon response.")?
            .trim();
        if args == ["inspect"] {
            return inspect_summary(text);
        }
        Ok(if text.is_empty() {
            "Eidolon exited successfully with no output.".into()
        } else {
            text.into()
        })
    }

    pub async fn send(&self, session: &str, text: &str) -> Result<()> {
        ensure!(is_id(session), "invalid session id");
        timeout(Duration::from_secs(20), async {
            let mut child = Command::new(&self.cli)
                .args([
                    "send",
                    "--from",
                    "fluxer",
                    "--operator",
                    "--wake",
                    "--json",
                    session,
                    "-",
                ])
                .kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .context("cannot run eidolon send")?;
            child
                .stdin
                .take()
                .unwrap()
                .write_all(text.as_bytes())
                .await?;
            let out = child.wait_with_output().await?;
            ensure!(
                out.status.success(),
                "eidolon send refused; is the session running?"
            );
            let reply: Value =
                serde_json::from_slice(&out.stdout).context("invalid eidolon send response")?;
            ensure!(
                matches!(reply["outcome"].as_str(), Some("delivered" | "queued")),
                "eidolon send failed"
            );
            Ok(())
        })
        .await
        .context("eidolon send timed out")?
    }
}
