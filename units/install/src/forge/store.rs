use anyhow::{Result, anyhow};
use hgl_ai_kit::hub::nats::{REPLIES, REQUESTS, bucket};
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub(super) fn stream_of(unit: &str) -> String {
    format!("KV_{}", bucket(unit))
}

/// The streams that a snapshot holds. `held` is the record of buckets of the
/// hub that it was taken of. Without one, today's contracts say it.
pub(super) fn required_streams(held: Option<&str>) -> Result<Vec<String>> {
    let mut all = streams(&crate::hub::contracts()?);
    if let Some(record) = held {
        // After the administrator's key.
        let units: Vec<_> = record.lines().skip(1).collect();
        anyhow::ensure!(
            !units.is_empty() && units.iter().all(|u| hgl_ai_kit::hub::is_host(u)),
            "invalid record of buckets"
        );
        all.retain(|s| !s.starts_with("KV_"));
        all.extend(units.into_iter().map(stream_of));
    }
    Ok(all)
}

pub(super) fn streams(layout: &hgl_ai_kit::testing::layout::Layout) -> Vec<String> {
    layout
        .streams
        .iter()
        .map(|s| s.name.clone())
        .chain([REQUESTS.to_string(), REPLIES.to_string()])
        .chain(
            layout
                .units
                .iter()
                .filter(|u| u.identity.is_some())
                .map(|u| stream_of(&u.unit)),
        )
        .collect()
}

/// Record the logical size of every regular file, regardless of compression or sparse blocks.
/// The PID belongs to the running server and is excluded from the archive.
#[derive(Default)]
pub(super) struct Inventory(pub(super) BTreeMap<PathBuf, u64>);

impl Inventory {
    pub(super) fn read(root: &Path) -> Result<Self> {
        let mut inventory = Self::default();
        inventory.walk(root, Path::new(""))?;
        Ok(inventory)
    }

    fn walk(&mut self, root: &Path, relative: &Path) -> Result<()> {
        let dir = root.join(relative);
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let name = relative.join(entry.file_name());
            let path = entry.path();
            let metadata = entry.metadata()?;
            if name == Path::new("nats.pid") {
                anyhow::ensure!(
                    metadata.is_file() && metadata.nlink() == 1,
                    "invalid store PID entry"
                );
                continue;
            }
            if metadata.is_dir() {
                self.walk(root, &name)?;
            } else if metadata.is_file() && metadata.nlink() == 1 {
                self.0.insert(name, metadata.len());
            } else {
                return Err(anyhow!(format!(
                    "unexpected file type in hub store: {}",
                    path.display()
                )));
            }
        }
        Ok(())
    }

    pub(super) fn verify_hub(&self, root: &Path, held: Option<&str>) -> Result<()> {
        let required = required_streams(held)?;
        let dir = Path::new("jetstream/HUB/streams");
        if !required.is_empty()
            && !required.iter().any(|name| {
                ["meta.inf", "meta.sum"]
                    .iter()
                    .any(|file| self.0.get(&dir.join(name).join(file)).copied().unwrap_or(0) == 0)
            })
            && required
                .iter()
                .filter(|name| name.starts_with("KV_"))
                .any(|bucket| {
                    let messages = dir.join(bucket).join("msgs");
                    self.0.iter().any(|(path, len)| {
                        path.parent() == Some(messages.as_path())
                            && path.extension() == Some(OsStr::new("blk"))
                            && *len > 0
                    })
                })
        {
            return Ok(());
        }
        Err(anyhow!(format!(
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
        Err(anyhow!(format!(
            "incomplete hub store {stage}: captured {} of {} source bytes ({detail})",
            capture.bytes(),
            self.bytes()
        )))
    }
}
