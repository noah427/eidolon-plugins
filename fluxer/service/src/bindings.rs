//! The map on disk is thread ID -> binding. Commit the cursor along with the
//! binding so a restart never implicitly means “start from the beginning”.
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::OpenOptions,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::PathBuf,
    sync::{Arc, Mutex},
};
use tempfile::NamedTempFile;

use crate::fluxer::{Webhook, is_id};

#[derive(Clone, Serialize, Deserialize)]
pub struct Binding {
    pub session_id: String,
    pub label: String,
    pub after: u64,
    #[serde(default)]
    pub part: usize,
    // Missing on operator-only sessions forum posts, including older stores.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook: Option<Webhook>,
    #[serde(default)]
    pub last_wake_was_bot: bool,
    // A thread can close and rebind while work is queued or in flight. Only
    // clones from this incarnation may send, verify or advance its cursor.
    #[serde(skip)]
    pub instance: Arc<()>,
    // Recheck the thread and its posting identity on each restart.
    #[serde(skip)]
    pub verified: bool,
    #[serde(skip)]
    pub inbound_error: Option<String>,
    #[serde(skip)]
    pub outbound_error: Option<String>,
}

impl Binding {
    pub fn new(session: &str, label: &str, after: u64, webhook: Option<Webhook>) -> Self {
        Self {
            session_id: session.into(),
            label: label.into(),
            after,
            part: 0,
            webhook,
            last_wake_was_bot: false,
            instance: Arc::default(),
            verified: true,
            inbound_error: None,
            outbound_error: None,
        }
    }
}

type Map = BTreeMap<String, Binding>;
pub struct Bindings {
    file: PathBuf,
    map: Mutex<Map>,
}

impl Bindings {
    pub fn load(file: PathBuf) -> Result<Self> {
        let map: Map = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&file)
        {
            Ok(store) => {
                let meta = store.metadata()?;
                ensure!(
                    meta.is_file()
                        && meta.uid() == unsafe { libc::geteuid() }
                        && meta.mode() & 0o077 == 0,
                    "expected a private regular binding store owned by this user (chmod 600)"
                );
                serde_json::from_reader(store)
                    .map_err(|_| anyhow::anyhow!("invalid binding store"))?
            }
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

    pub fn get(&self, id: &str) -> Option<Binding> {
        self.map.lock().unwrap().get(id).cloned()
    }

    pub fn active(&self, id: &str) -> Result<Binding> {
        self.get(id)
            .filter(|b| b.verified)
            .context("thread not bound or not verified")
    }

    pub fn contains_token(&self, text: &str) -> bool {
        self.map
            .lock()
            .unwrap()
            .values()
            .filter_map(|b| b.webhook.as_ref())
            .any(|h| h.contains_token(text))
    }

    pub fn check_active(&self, id: &str, instance: &Arc<()>) -> Result<()> {
        let binding = self.active(id)?;
        ensure!(Arc::ptr_eq(&binding.instance, instance), "thread rebound");
        Ok(())
    }

    pub fn runtime(&self, id: &str, instance: &Arc<()>, update: impl FnOnce(&mut Binding)) {
        if let Some(binding) = self.map.lock().unwrap().get_mut(id)
            && Arc::ptr_eq(&binding.instance, instance)
        {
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

    pub fn update(
        &self,
        id: &str,
        instance: &Arc<()>,
        update: impl FnOnce(&mut Binding),
    ) -> Result<()> {
        self.commit(|map| {
            let binding = map
                .get_mut(id)
                .filter(|b| Arc::ptr_eq(&b.instance, instance))
                .context("thread closed or rebound")?;
            update(binding);
            Ok(())
        })
    }

    pub fn close(&self, thread: &str) -> Result<()> {
        self.commit(|m| {
            m.remove(thread).context("thread not bound")?;
            Ok(())
        })
    }
}
