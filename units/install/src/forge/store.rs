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

/// Whether a bucket's `index.db` counts no message. The hub writes that file at a
/// clean stop: a magic byte, the version, then variable-length numbers, of which
/// the first is the count of messages, and a hash of 8 bytes at the end.
fn says_empty(index: &Path) -> std::io::Result<bool> {
    const MAGIC: u8 = 11;
    const VERSIONS: std::ops::RangeInclusive<u8> = 1..=4;
    // The count, the bytes, the first and last row and the time between them.
    const LEAST: usize = 2 + 5 + 8;
    let bytes = std::fs::read(index)?;
    Ok(bytes.len() >= LEAST && bytes[0] == MAGIC && VERSIONS.contains(&bytes[1]) && bytes[2] == 0)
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

    /// A hub that has kept no record yet is whole too, if each bucket says so
    /// itself (#3603). Without that word, buckets with no record are a cut store.
    pub(super) fn verify_hub(&self, root: &Path, held: Option<&str>) -> Result<()> {
        let required = required_streams(held)?;
        let dir = Path::new("jetstream/HUB/streams");
        let buckets = || required.iter().filter(|name| name.starts_with("KV_"));
        if !required.is_empty()
            && !required.iter().any(|name| {
                ["meta.inf", "meta.sum"]
                    .iter()
                    .any(|file| self.0.get(&dir.join(name).join(file)).copied().unwrap_or(0) == 0)
            })
            && (buckets().any(|bucket| {
                let messages = dir.join(bucket).join("msgs");
                self.0.iter().any(|(path, len)| {
                    path.parent() == Some(messages.as_path())
                        && path.extension() == Some(OsStr::new("blk"))
                        && *len > 0
                })
            }) || buckets().all(|bucket| {
                let index = dir.join(bucket).join("msgs/index.db");
                self.0.contains_key(&index) && says_empty(&root.join(index)).unwrap_or(false)
            }))
        {
            return Ok(());
        }
        Err(anyhow!(format!(
            "hub store {} is empty or incomplete ({} bytes): expected JetStream streams {}, and persisted hub records or an index in each bucket that counts none; check the configured store directory",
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    /// What nats-server 2.15.3 left of a new bucket, and how it began for one with a record.
    const EMPTY: &[u8] = b"\x0b\x04\0\0\0\0\0\0\0\x01\x01\0\x01\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\0\x26\x48\x55\xb3\x59\xae\x58\x11";
    const HOLDS: &[u8] = b"\x0b\x04\x01\x2d\x01\xa0\x90\xf8\0\0\0\0\0\0\0\0";

    #[test]
    fn a_hub_without_a_record_is_whole_only_if_each_bucket_says_so() -> Result<()> {
        let tmp = hgl_ai_kit::testing::hub_process::OwnedDir::new("empty-hub")?;
        let root = tmp.path();
        let streams = root.join("jetstream/HUB/streams");
        let held = Some("admin\nstate\nusage");
        let verify = || Inventory::read(root)?.verify_hub(root, held);
        for name in required_streams(held)? {
            let dir = streams.join(name);
            fs::create_dir_all(dir.join("msgs"))?;
            fs::write(dir.join("meta.inf"), "header")?;
            fs::write(dir.join("meta.sum"), "header")?;
            fs::write(dir.join("msgs/1.blk"), "")?;
        }
        let bucket = streams.join(stream_of("usage"));
        let index = bucket.join("msgs/index.db");
        // No bucket says anything, then only one of the two.
        assert!(verify().is_err());
        fs::write(&index, EMPTY)?;
        assert!(verify().is_err());
        fs::write(
            streams.join(stream_of("state")).join("msgs/index.db"),
            EMPTY,
        )?;
        verify()?;

        // One that held a record has lost its block.
        fs::write(&index, HOLDS)?;
        let why = verify().unwrap_err().to_string();
        assert!(why.contains("empty or incomplete"), "{why}");
        // With the block it is whole, as before.
        fs::write(bucket.join("msgs/1.blk"), "record")?;
        verify()?;
        fs::write(bucket.join("msgs/1.blk"), "")?;

        let mut foreign = EMPTY.to_vec();
        foreign[0] = 0;
        let mut later = EMPTY.to_vec();
        later[1] = 5;
        for unreadable in [&[][..], &EMPTY[..3], &foreign, &later] {
            fs::write(&index, unreadable)?;
            assert!(verify().is_err(), "{unreadable:?}");
        }
        fs::write(&index, EMPTY)?;
        verify()?;
        fs::remove_file(bucket.join("meta.sum"))?;
        assert!(verify().is_err());
        Ok(())
    }
}
