//! Hub store access for release-back records (`HGL_BUILD/release-back.<repo>`),
//! version bump bindings (`HGL_BUILD/bump.<repo>`), and intake records (FORGE-11).

use std::collections::BTreeMap;
use std::sync::Mutex;

use hgl_ai_bus::Bus;
use hgl_ai_proto::repo_key;
use serde::{Deserialize, Serialize};

use super::ReleaseBackRecord;
use super::port::BoxFuture;
use crate::{Result, invalid};

/// `HGL_BUILD/release-back.<repo>` (§12.6, no age limit).
pub fn record_key(repo: &str) -> String {
    format!("release-back.{}", repo_key(repo))
}

/// `HGL_BUILD/bump.<repo>` (FORGE-17).
pub fn bump_key(repo: &str) -> String {
    format!("bump.{}", repo_key(repo))
}

/// Prefix of `HGL_BUILD/intake.<repo>.<public_number>` (FORGE-11).
pub fn intake_prefix(repo: &str) -> String {
    format!("intake.{}.", repo_key(repo))
}

/// Key of one FORGE-11 intake record in `HGL_BUILD`.
pub fn intake_key(repo: &str, public_number: u64) -> String {
    format!("intake.{}.{public_number}", repo_key(repo))
}

/// Fields of `HGL_BUILD/bump.<repo>` relevant to FORGE-17 commit binding.
///
/// Extra fields written by `bump::execute::Record` are ignored so this reader stays
/// compatible with both current and slice 4c bump journals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BumpBinding {
    pub next: String,
    pub tag: String,
    #[serde(default)]
    pub landed: Option<String>,
    #[serde(default)]
    pub tree: Option<String>,
    #[serde(default)]
    pub release_commit: Option<String>,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub superseded: bool,
}

impl BumpBinding {
    pub fn validate(&self) -> Result<()> {
        if self.next.trim().is_empty()
            || self
                .next
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(invalid("bump record has an invalid next version"));
        }
        if self.tag.trim().is_empty()
            || self
                .tag
                .chars()
                .any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(invalid("bump record has an invalid tag"));
        }
        if let Some(sha) = &self.landed {
            hgl_ai_proto::check_head(sha)?;
        }
        if let Some(tree) = &self.tree {
            hgl_ai_proto::check_head(tree)?;
        }
        if let Some(release) = &self.release_commit {
            hgl_ai_proto::check_head(release)?;
        }
        Ok(())
    }
}

/// FORGE-11 intake record linking an outside public item to its forge issue or PR.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeRecord {
    /// Origin marker (for example `gh:<repo>#<public_number>`).
    pub origin: String,
    pub repo: String,
    pub public_number: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge_number: Option<u64>,
    #[serde(default = "default_true")]
    pub is_issue: bool,
}

fn default_true() -> bool {
    true
}

/// Hub store abstraction for release-back reads (backed by `HGL_BUILD` or in-memory test state).
pub trait ReleaseStore: Send + Sync {
    fn load_record<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<(ReleaseBackRecord, u64)>>>;

    fn load_bump<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Option<BumpBinding>>>;

    fn load_intake<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Vec<IntakeRecord>>>;
}

/// Live NATS JetStream `HGL_BUILD` store implementation.
pub struct BusReleaseStore<'a> {
    bus: &'a Bus,
}

impl<'a> BusReleaseStore<'a> {
    pub fn new(bus: &'a Bus) -> Self {
        Self { bus }
    }

    /// Compare-and-set write of `HGL_BUILD/release-back.<repo>` (used by slice 4b and tests).
    pub async fn save_record(
        &self,
        repo: &str,
        record: &ReleaseBackRecord,
        expected_revision: u64,
    ) -> Result<u64> {
        record.validate()?;
        let bytes =
            serde_json::to_vec(record).map_err(|_| invalid("cannot encode release-back record"))?;
        Ok(self
            .bus
            .build_update(&record_key(repo), &bytes, expected_revision)
            .await?)
    }

    /// Delete `HGL_BUILD/release-back.<repo>` (used by recovery drills and tests).
    pub async fn delete_record(&self, repo: &str) -> Result<()> {
        Ok(self.bus.build_del(&record_key(repo)).await?)
    }

    /// Store a FORGE-11 intake record in `HGL_BUILD` (used by tests and slice 7).
    pub async fn save_intake(&self, record: &IntakeRecord) -> Result<u64> {
        let bytes =
            serde_json::to_vec(record).map_err(|_| invalid("cannot encode intake record"))?;
        Ok(self
            .bus
            .build_put(&intake_key(&record.repo, record.public_number), &bytes)
            .await?)
    }
}

impl ReleaseStore for BusReleaseStore<'_> {
    fn load_record<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<(ReleaseBackRecord, u64)>>> {
        Box::pin(async move {
            let key = record_key(repo);
            let Some(entry) = self.bus.build_get(&key).await? else {
                return Ok(None);
            };
            let record: ReleaseBackRecord = serde_json::from_slice(&entry.value)
                .map_err(|_| invalid(format!("invalid release-back record at {key}")))?;
            record.validate()?;
            Ok(Some((record, entry.revision)))
        })
    }

    fn load_bump<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Option<BumpBinding>>> {
        Box::pin(async move {
            let key = bump_key(repo);
            let Some(entry) = self.bus.build_get(&key).await? else {
                return Ok(None);
            };
            let bump: BumpBinding = serde_json::from_slice(&entry.value)
                .map_err(|_| invalid(format!("invalid bump record at {key}")))?;
            bump.validate()?;
            Ok(Some(bump))
        })
    }

    fn load_intake<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Vec<IntakeRecord>>> {
        Box::pin(async move {
            let prefix = intake_prefix(repo);
            let keys = self.bus.build_keys(&prefix).await?;
            let mut out = Vec::new();
            for key in keys {
                let Some(entry) = self.bus.build_get(&key).await? else {
                    continue;
                };
                let rec: IntakeRecord = serde_json::from_slice(&entry.value)
                    .map_err(|_| invalid(format!("invalid intake record at {key}")))?;
                out.push(rec);
            }
            Ok(out)
        })
    }
}

/// Deterministic in-memory `ReleaseStore` for unit tests.
#[derive(Default)]
pub struct MemoryReleaseStore {
    records: Mutex<BTreeMap<String, (ReleaseBackRecord, u64)>>,
    bumps: Mutex<BTreeMap<String, BumpBinding>>,
    intake: Mutex<BTreeMap<String, Vec<IntakeRecord>>>,
}

impl MemoryReleaseStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_record(&self, repo: &str, record: ReleaseBackRecord) {
        let mut guard = self.records.lock().expect("lock poisoned");
        let next_rev = guard.get(&repo_key(repo)).map_or(1, |(_, r)| *r + 1);
        guard.insert(repo_key(repo), (record, next_rev));
    }

    pub fn remove_record(&self, repo: &str) {
        self.records
            .lock()
            .expect("lock poisoned")
            .remove(&repo_key(repo));
    }

    pub fn set_bump(&self, repo: &str, bump: BumpBinding) {
        self.bumps
            .lock()
            .expect("lock poisoned")
            .insert(repo_key(repo), bump);
    }

    pub fn remove_bump(&self, repo: &str) {
        self.bumps
            .lock()
            .expect("lock poisoned")
            .remove(&repo_key(repo));
    }

    pub fn add_intake(&self, record: IntakeRecord) {
        self.intake
            .lock()
            .expect("lock poisoned")
            .entry(repo_key(&record.repo))
            .or_default()
            .push(record);
    }
}

impl ReleaseStore for MemoryReleaseStore {
    fn load_record<'a>(
        &'a self,
        repo: &'a str,
    ) -> BoxFuture<'a, Result<Option<(ReleaseBackRecord, u64)>>> {
        Box::pin(async move {
            let found = self
                .records
                .lock()
                .expect("lock poisoned")
                .get(&repo_key(repo))
                .cloned();
            if let Some((ref rec, _)) = found {
                rec.validate()?;
            }
            Ok(found)
        })
    }

    fn load_bump<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Option<BumpBinding>>> {
        Box::pin(async move {
            let found = self
                .bumps
                .lock()
                .expect("lock poisoned")
                .get(&repo_key(repo))
                .cloned();
            if let Some(ref b) = found {
                b.validate()?;
            }
            Ok(found)
        })
    }

    fn load_intake<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<Vec<IntakeRecord>>> {
        Box::pin(async move {
            Ok(self
                .intake
                .lock()
                .expect("lock poisoned")
                .get(&repo_key(repo))
                .cloned()
                .unwrap_or_default())
        })
    }
}
