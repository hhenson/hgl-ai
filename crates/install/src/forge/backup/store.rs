use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use hgl_ai_proto::{
    KV_STATE, KV_THREADS, STREAM_EVENTS, STREAM_NOTES,
    build::{KV_BUILD, KV_VERDICTS},
};

use crate::users::HUB_ACCOUNT;
use crate::{Result, io_at, other};

const STATE_BUCKETS: [&str; 4] = [KV_STATE, KV_BUILD, KV_THREADS, KV_VERDICTS];

pub(super) fn required_streams() -> impl Iterator<Item = String> {
    [STREAM_NOTES, STREAM_EVENTS]
        .into_iter()
        .map(String::from)
        .chain(STATE_BUCKETS.map(|bucket| format!("KV_{bucket}")))
}

/// Record the logical size of every regular file, regardless of compression or sparse blocks.
/// The PID belongs to the running server and is excluded from the archive.
#[derive(Default)]
pub(super) struct Inventory(BTreeMap<PathBuf, u64>);

impl Inventory {
    pub(super) fn read(root: &Path) -> Result<Self> {
        let mut inventory = Self::default();
        inventory.walk(root, Path::new(""))?;
        Ok(inventory)
    }

    fn walk(&mut self, root: &Path, relative: &Path) -> Result<()> {
        let dir = root.join(relative);
        for entry in std::fs::read_dir(&dir).map_err(io_at(&dir))? {
            let entry = entry.map_err(io_at(&dir))?;
            let name = relative.join(entry.file_name());
            if name == Path::new("nats.pid") {
                continue;
            }
            let path = entry.path();
            let metadata = entry.metadata().map_err(io_at(&path))?;
            if metadata.is_dir() {
                self.walk(root, &name)?;
            } else if metadata.is_file() {
                self.0.insert(name, metadata.len());
            } else {
                return Err(other(format!(
                    "unexpected file type in hub store: {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    pub(super) fn verify_hub(&self, root: &Path) -> Result<()> {
        // nats-server's account layout uses HUB for role accounts and $G for legacy auth.
        let streams =
            [HUB_ACCOUNT, "$G"].map(|account| Path::new("jetstream").join(account).join("streams"));
        let required: Vec<_> = required_streams().collect();
        for dir in &streams {
            if required.iter().any(|name| {
                ["meta.inf", "meta.sum"]
                    .iter()
                    .any(|file| self.0.get(&dir.join(name).join(file)).copied().unwrap_or(0) == 0)
            }) {
                continue;
            }
            if STATE_BUCKETS.iter().any(|bucket| {
                let messages = dir.join(format!("KV_{bucket}")).join("msgs");
                self.0.iter().any(|(path, len)| {
                    path.parent() == Some(messages.as_path())
                        && path.extension() == Some(OsStr::new("blk"))
                        && *len > 0
                })
            }) {
                return Ok(());
            }
        }
        Err(other(format!(
            "hub store {} is empty or incomplete ({} bytes): expected JetStream streams {} and persisted hub records; check the configured store directory",
            root.display(),
            self.bytes(),
            required.join(", ")
        )))
    }

    pub(super) fn bytes(&self) -> u64 {
        self.0.values().sum()
    }

    pub(super) fn verify_capture(&self, stage: &str, capture: &Self) -> Result<()> {
        if self.0 == capture.0 {
            return Ok(());
        }
        let changed = self
            .0
            .iter()
            .find(|(path, len)| capture.0.get(*path) != Some(*len));
        let detail = changed.map_or_else(
            || "unexpected files".to_string(),
            |(path, _)| format!("missing or changed file {}", path.display()),
        );
        Err(other(format!(
            "incomplete hub store {stage}: captured {} of {} source bytes ({detail})",
            capture.bytes(),
            self.bytes()
        )))
    }
}
