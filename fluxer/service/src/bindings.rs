//! The map on disk is thread ID -> binding. Commit the cursor along with the
//! binding so a restart never implicitly means “start from the beginning”.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs, path::PathBuf, sync::Mutex};
use tempfile::NamedTempFile;

use crate::fluxer::is_id;

#[derive(Clone, Serialize, Deserialize)]
pub struct Binding {
    pub session_id: String,
    pub label: String,
    pub after: u64,
    #[serde(default)]
    pub part: usize,
    // A file is not proof of parentage. GET /channels/:id before relaying
    // either way after restart. Only a verified create response skips that.
    #[serde(skip)]
    pub verified: bool,
    #[serde(skip)]
    pub inbound_error: Option<String>,
    #[serde(skip)]
    pub outbound_error: Option<String>,
}

type Map = BTreeMap<String, Binding>;
pub struct Bindings {
    file: PathBuf,
    map: Mutex<Map>,
}

impl Bindings {
    pub fn load(file: PathBuf) -> Result<Self> {
        let map: Map = match fs::read(&file) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("invalid binding store")?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Err(e.into()),
        };
        ensure!(
            map.iter().all(|(id, b)| is_id(id) && is_id(&b.session_id)),
            "invalid thread or session in binding store"
        );
        Ok(Self {
            file,
            map: Mutex::new(map),
        })
    }

    pub fn snapshot(&self) -> Map {
        self.map.lock().unwrap().clone()
    }

    pub fn active(&self, id: &str) -> Result<Binding> {
        self.map
            .lock()
            .unwrap()
            .get(id)
            .filter(|b| b.verified)
            .cloned()
            .context("thread not bound or not verified")
    }

    pub fn runtime(&self, id: &str, update: impl FnOnce(&mut Binding)) {
        if let Some(binding) = self.map.lock().unwrap().get_mut(id) {
            update(binding);
        }
    }

    pub fn commit(&self, update: impl FnOnce(&mut Map) -> Result<()>) -> Result<()> {
        let mut map = self.map.lock().unwrap();
        let mut next = map.clone();
        update(&mut next)?;
        let mut tmp = NamedTempFile::new_in(self.file.parent().unwrap())?;
        serde_json::to_writer_pretty(&mut tmp, &next)?;
        tmp.as_file().sync_all()?;
        tmp.persist(&self.file)
            .context("cannot save binding store")?;
        *map = next;
        Ok(())
    }

    pub fn close(&self, thread: &str) -> Result<()> {
        self.commit(|m| {
            m.remove(thread).context("thread not bound")?;
            Ok(())
        })
    }
}
