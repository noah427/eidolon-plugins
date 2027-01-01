//! One session log per XDG_DATA_HOME. Discover it even after an interrupted
//! first launch; never guess between logs or pass session options on resume.
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, ensure};
use tokio::{fs, process::Command};

pub(super) struct Agent {
    cli: OsString,
    cwd: Option<OsString>,
    spine: Option<OsString>,
    persona: Option<OsString>,
    model: Option<OsString>,
}

impl Agent {
    pub fn configured(get: impl Fn(&str) -> Option<OsString>) -> Result<Self> {
        let spine = get("EIDOLON_FLUXER_SPINE");
        let persona = get("EIDOLON_FLUXER_PERSONA");
        ensure!(
            spine.is_none() || persona.is_none(),
            "choose EIDOLON_FLUXER_SPINE or EIDOLON_FLUXER_PERSONA"
        );
        Ok(Self {
            cli: get("EIDOLON_FLUXER_EIDOLON").unwrap_or_else(|| "eidolon".into()),
            cwd: get("EIDOLON_FLUXER_CWD"),
            model: get("EIDOLON_FLUXER_MODEL"),
            spine,
            persona,
        })
    }

    pub async fn turn(&self, dir: &Path, prompt: String) -> Result<String> {
        let mut cmd = Command::new(&self.cli);
        if let Some(log) = session(dir).await? {
            cmd.arg("resume").arg(log);
        } else {
            cmd.arg("run");
            for (flag, arg) in [
                ("--cwd", &self.cwd),
                ("--system-append", &self.spine),
                ("--persona", &self.persona),
                ("--model", &self.model),
            ] {
                if let Some(value) = arg {
                    cmd.arg(flag).arg(value);
                }
            }
        }
        cmd.args(["--yolo", "--"])
            .arg(prompt)
            .env("XDG_DATA_HOME", dir)
            .kill_on_drop(true)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        // No wall-clock cap: a turn the session keeps working on is not a
        // fault, and the child exits when the turn ends.
        let out = cmd.output().await.context("cannot launch eidolon")?;
        ensure!(out.status.success(), "eidolon turn failed");
        let text = std::str::from_utf8(&out.stdout)?.trim();
        ensure!(!text.is_empty(), "empty reply");
        Ok(text.into())
    }
}

async fn session(dir: &Path) -> Result<Option<PathBuf>> {
    let logs = dir.join("eidolon/sessions");
    fs::create_dir_all(&logs).await?;
    let mut entries = fs::read_dir(logs).await?;
    let mut found = None;
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "eid") {
            ensure!(
                found.is_none() && entry.file_type().await?.is_file(),
                "ambiguous channel session"
            );
            found = Some(path);
        }
    }
    Ok(found)
}
