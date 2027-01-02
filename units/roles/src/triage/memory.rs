//! Per-repository triage memory persisted in the host's roles state directory.
//!
//! Remembers which open issues triage already looked at (and left alone) at their
//! `updated_at` timestamp, plus cached open bundle member lists so unchanged issues are
//! neither re-fetched nor shown again until they change.
use crate::{Env, turn::state_dir};
use anyhow::{Context as _, Result};
use hgl_ai_kit::hub::key_token;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    io::Write as _,
    os::unix::fs::OpenOptionsExt as _,
    path::PathBuf,
};

const VERSION: u32 = 1;

fn version_one() -> u32 {
    VERSION
}

/// What a clean pass remembered about one open issue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SeenIssue {
    pub updated_at: String,
    #[serde(default)]
    pub left_alone: bool,
}

/// Cached member numbers parsed from an open bundle issue (for the `bundle` summary column).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CachedBundle {
    pub updated_at: String,
    pub members: BTreeSet<u64>,
}

/// Persistent triage state for one repository on this host.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Memory {
    #[serde(default = "version_one")]
    pub v: u32,
    /// Forge `as_of` stamp of the last completed clean pass.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_pass_at: Option<String>,
    /// Open issues seen in a clean pass, keyed by issue number.
    #[serde(default)]
    pub seen: BTreeMap<u64, SeenIssue>,
    /// Parsed members of open bundles, keyed by bundle issue number.
    #[serde(default)]
    pub bundles: BTreeMap<u64, CachedBundle>,
    /// Closed bundle numbers already shown to the model (removed if reopened).
    #[serde(default)]
    pub processed_bundles: BTreeSet<u64>,
    /// Closed bundle numbers discovered or deferred by `PromptLimit` that still need to be shown.
    #[serde(default)]
    pub pending_closed_bundles: BTreeSet<u64>,
}

impl Default for Memory {
    fn default() -> Self {
        Self {
            v: VERSION,
            last_pass_at: None,
            seen: BTreeMap::new(),
            bundles: BTreeMap::new(),
            processed_bundles: BTreeSet::new(),
            pending_closed_bundles: BTreeSet::new(),
        }
    }
}

/// Writes performed by the model during a triage turn through the relay.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnWrites {
    /// Open issues modified by comment or label writes.
    pub touched: BTreeSet<u64>,
    /// Issues closed during the turn.
    pub closed: BTreeSet<u64>,
    /// New issues created during the turn.
    pub created: BTreeSet<u64>,
    /// Newest forge timestamp returned by `post_comment` per issue, as compact UTC stamp.
    pub comment_at: BTreeMap<u64, String>,
}

impl TurnWrites {
    /// Open issues written or created that should have their `updated_at` refreshed before
    /// persisting `seen`.
    pub fn open_written(&self) -> BTreeSet<u64> {
        self.touched
            .union(&self.created)
            .copied()
            .filter(|n| !self.closed.contains(n))
            .collect()
    }
}

fn newest_stamp(a: Option<&str>, b: Option<&str>, c: Option<&str>) -> Option<String> {
    [a, b, c]
        .into_iter()
        .flatten()
        .filter(|s| !s.is_empty())
        .max()
        .map(str::to_owned)
}

impl Memory {
    pub fn path(env: &Env, repo: &str) -> Result<PathBuf> {
        let token = key_token(repo).map_err(anyhow::Error::msg)?;
        Ok(state_dir(env)?.join("triage").join(format!("{token}.json")))
    }

    pub fn load(env: &Env, repo: &str) -> Self {
        let Ok(path) = Self::path(env, repo) else {
            return Self::default();
        };
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(e) => {
                tracing::warn!("could not read triage memory for {repo}: {e}");
                return Self::default();
            }
        };
        match serde_json::from_slice::<Self>(&bytes) {
            Ok(mem) => mem,
            Err(e) => {
                tracing::warn!("corrupt triage memory for {repo}: {e}");
                Self::default()
            }
        }
    }

    pub fn save(&self, env: &Env, repo: &str) -> Result<()> {
        let path = Self::path(env, repo)?;
        let dir = path.parent().context("triage memory has no parent dir")?;
        std::fs::create_dir_all(dir)?;
        let tmp = dir.join(format!(
            ".{}.{}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("memory"),
            uuid::Uuid::new_v4().simple()
        ));
        let encoded = serde_json::to_vec_pretty(self)?;
        let write = (|| -> Result<()> {
            let mut file = File::options()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(&encoded)?;
            file.sync_all()?;
            std::fs::rename(&tmp, &path)?;
            Ok(())
        })();
        if write.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        write
    }

    pub fn is_left_alone(&self, issue: u64, updated_at: &str) -> bool {
        self.seen
            .get(&issue)
            .is_some_and(|s| s.left_alone && s.updated_at == updated_at)
    }

    pub fn is_unchanged(&self, issue: u64, updated_at: &str) -> bool {
        self.seen
            .get(&issue)
            .is_some_and(|s| s.updated_at == updated_at)
    }

    pub fn prune(&mut self, open_numbers: &BTreeSet<u64>) {
        self.seen.retain(|n, _| open_numbers.contains(n));
        self.bundles.retain(|n, _| open_numbers.contains(n));
        self.processed_bundles.retain(|n| !open_numbers.contains(n));
        self.pending_closed_bundles
            .retain(|n| !open_numbers.contains(n));
    }

    /// Update `seen`, closed-bundle tracking, and `last_pass_at` after a clean pass finishes.
    ///
    /// Only issues in `shown_in_full`, `writes.touched`, or `cold_rest` (pre-`since`
    /// cold-start summaries) are recorded as `seen`; issues demoted by `PromptLimit` or
    /// transiently unfetched stay unseen so the next pass fetches them in full. Only closed
    /// bundles actually rendered (`shown_closed_bundles`) are marked processed; any remaining
    /// closed bundles stay in `pending_closed_bundles` for the next pass.
    #[allow(clippy::too_many_arguments)]
    pub fn record_clean_pass(
        &mut self,
        open_updated: &BTreeMap<u64, String>,
        cold_rest: &BTreeSet<u64>,
        bundle_members: &BTreeSet<u64>,
        open_bundles: &BTreeSet<u64>,
        shown_in_full: &BTreeSet<u64>,
        shown_closed_bundles: &BTreeSet<u64>,
        pending_closed_bundles: &BTreeSet<u64>,
        writes: &TurnWrites,
        refreshed: &BTreeMap<u64, String>,
        as_of: Option<&str>,
    ) {
        if let Some(as_of) = as_of
            && !as_of.is_empty()
        {
            self.last_pass_at = Some(as_of.to_owned());
        }
        let mut live: BTreeSet<u64> = open_updated
            .keys()
            .copied()
            .filter(|n| !writes.closed.contains(n))
            .collect();

        for (&issue, pre_updated) in open_updated {
            if writes.closed.contains(&issue) {
                self.seen.remove(&issue);
                continue;
            }
            let touched = writes.touched.contains(&issue);
            let best_updated = newest_stamp(
                Some(pre_updated.as_str()),
                refreshed.get(&issue).map(String::as_str),
                writes.comment_at.get(&issue).map(String::as_str),
            )
            .unwrap_or_else(|| pre_updated.clone());
            if shown_in_full.contains(&issue) {
                let left_alone =
                    !touched && !open_bundles.contains(&issue) && !bundle_members.contains(&issue);
                self.seen.insert(
                    issue,
                    SeenIssue {
                        updated_at: if touched {
                            best_updated
                        } else {
                            pre_updated.clone()
                        },
                        left_alone,
                    },
                );
            } else if touched {
                self.seen.insert(
                    issue,
                    SeenIssue {
                        updated_at: best_updated,
                        left_alone: false,
                    },
                );
            } else if cold_rest.contains(&issue) {
                self.seen.entry(issue).or_insert_with(|| SeenIssue {
                    updated_at: pre_updated.clone(),
                    left_alone: false,
                });
            }
        }

        for &created in &writes.created {
            if writes.closed.contains(&created) {
                continue;
            }
            live.insert(created);
            if let Some(updated) = newest_stamp(
                None,
                refreshed.get(&created).map(String::as_str),
                writes.comment_at.get(&created).map(String::as_str),
            ) {
                self.seen.insert(
                    created,
                    SeenIssue {
                        updated_at: updated,
                        left_alone: false,
                    },
                );
            }
        }

        for &b in shown_closed_bundles {
            self.processed_bundles.insert(b);
            self.pending_closed_bundles.remove(&b);
        }
        self.pending_closed_bundles = pending_closed_bundles
            .iter()
            .copied()
            .filter(|b| !self.processed_bundles.contains(b))
            .collect();

        self.prune(&live);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_in(dir: &std::path::Path) -> Env {
        Env::from([("XDG_STATE_HOME".into(), dir.into())])
    }

    #[test]
    fn memory_round_trips_and_recovers_from_missing_or_corrupt_files() {
        let dir = tempfile::tempdir().unwrap();
        let env = env_in(dir.path());
        assert_eq!(Memory::load(&env, "demo"), Memory::default());

        let mut mem = Memory {
            last_pass_at: Some("20270102T050000Z".into()),
            ..Memory::default()
        };
        mem.seen.insert(
            42,
            SeenIssue {
                updated_at: "20270102T040000Z".into(),
                left_alone: true,
            },
        );
        mem.bundles.insert(
            10,
            CachedBundle {
                updated_at: "20270102T030000Z".into(),
                members: BTreeSet::from([11, 12]),
            },
        );
        mem.processed_bundles.insert(8);
        mem.pending_closed_bundles.insert(9);

        mem.save(&env, "demo").unwrap();
        assert_eq!(Memory::load(&env, "demo"), mem);

        std::fs::write(Memory::path(&env, "demo").unwrap(), "{not json").unwrap();
        assert_eq!(Memory::load(&env, "demo"), Memory::default());
    }

    #[test]
    fn clean_pass_remembers_left_alone_issues_leaves_deferred_unseen_and_picks_newest_stamp() {
        let mut mem = Memory::default();
        let open = BTreeMap::from([
            (1, "20270102T010000Z".into()),
            (2, "20270102T020000Z".into()),
            (3, "20270102T030000Z".into()),
            (4, "20270101T000000Z".into()),
            (6, "20270102T040000Z".into()),
        ]);
        let cold_rest = BTreeSet::from([4]);
        let shown = BTreeSet::from([1, 2, 3]);
        let writes = TurnWrites {
            touched: BTreeSet::from([2]),
            closed: BTreeSet::from([3]),
            created: BTreeSet::from([5]),
            comment_at: BTreeMap::from([(2, "20270102T050900Z".into())]),
        };
        let refreshed = BTreeMap::from([
            (2, "20270102T050500Z".into()),
            (5, "20270102T050600Z".into()),
        ]);

        mem.processed_bundles.insert(4);
        mem.record_clean_pass(
            &open,
            &cold_rest,
            &BTreeSet::new(),
            &BTreeSet::new(),
            &shown,
            &BTreeSet::from([20]),
            &BTreeSet::from([21]),
            &writes,
            &refreshed,
            Some("20270102T050000Z"),
        );

        assert_eq!(mem.last_pass_at.as_deref(), Some("20270102T050000Z"));
        assert!(mem.is_left_alone(1, "20270102T010000Z"));
        assert!(!mem.is_left_alone(1, "20270102T060000Z"));
        assert_eq!(
            mem.seen.get(&2),
            Some(&SeenIssue {
                updated_at: "20270102T050900Z".into(),
                left_alone: false,
            })
        );
        assert!(!mem.seen.contains_key(&3));
        assert!(mem.is_unchanged(4, "20270101T000000Z"));
        assert!(!mem.is_left_alone(4, "20270101T000000Z"));
        assert!(mem.is_unchanged(5, "20270102T050600Z"));
        assert!(!mem.seen.contains_key(&6));
        // Reopened bundle #4 is pruned from processed_bundles; #20 recorded, #21 pending.
        assert!(!mem.processed_bundles.contains(&4));
        assert!(mem.processed_bundles.contains(&20));
        assert!(mem.pending_closed_bundles.contains(&21));
    }
}
