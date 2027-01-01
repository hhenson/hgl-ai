//! Disk pressure checks moved from v2 (`crates/gh/src/disk_watch.rs` and
//! `crates/watchers/src/host_disk.rs`).
//!
//! Host free space and per-tree sizes (`size_bytes`, `build_bytes`) reach the watcher
//! through `doc.state.host.*`. Limits (`min_free_gb`, `disk_alert_every`,
//! `target_budget_gb`) come from `doc.rules.v2`.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_kit::clock::{parse_stamp, utc_stamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::fleet_health::HostRecord;
use crate::rules::Limits;
use crate::stall::{Stall, limit_named};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskLevel {
    Low,
    Critical,
}

impl DiskLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Critical => "critical",
        }
    }
}

/// The level free space `free` GB is at, against `min` GB.
pub fn level(free: u64, min: u64) -> Option<DiskLevel> {
    if min == 0 {
        None
    } else if free < min {
        Some(DiskLevel::Critical)
    } else if free < min.saturating_mul(2) {
        Some(DiskLevel::Low)
    } else {
        None
    }
}

/// One host's disk as its newest heartbeat gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostDisk {
    pub host: String,
    pub free_gb: u64,
    pub min_free_gb: u64,
    pub updated_at: Option<String>,
}

impl HostDisk {
    pub fn level(&self) -> Option<DiskLevel> {
        level(self.free_gb, self.min_free_gb)
    }
}

/// A host name as it may appear in a report: bounded, no control or markup characters.
pub fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(64)
        .collect()
}

/// Each host's newest heartbeat (optionally within `fresh` of `now`); `min_free_gb` from
/// the heartbeat, else `default_min`. A host with no minimum (0) or no reading
/// (`free_measured` false) is skipped.
pub fn host_disks(
    records: &[HostRecord],
    default_min: u64,
    now: DateTime<Utc>,
    fresh: Option<TimeDelta>,
) -> Vec<HostDisk> {
    let mut newest: BTreeMap<String, (DateTime<Utc>, &HostRecord)> = BTreeMap::new();
    for r in records {
        let Some(at) = parse_stamp(&r.updated_at).filter(|at| fresh.is_none_or(|f| now - *at <= f))
        else {
            continue;
        };
        let host = clean(&r.host);
        if host.is_empty() {
            continue;
        }
        if newest.get(&host).is_none_or(|(t, _)| *t < at) {
            newest.insert(host, (at, r));
        }
    }
    newest
        .into_iter()
        .filter(|(_, (_, r))| r.free_measured)
        .map(|(host, (_, r))| HostDisk {
            host,
            free_gb: r.work_root_free_gb,
            min_free_gb: r.min_free_gb.unwrap_or(default_min),
            updated_at: Some(r.updated_at.clone()),
        })
        .filter(|d| d.min_free_gb > 0)
        .collect()
}

/// Format decimal bytes for humans (`crates/tree/src/stale.rs::human_bytes`).
pub fn human_bytes(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1e9)
    } else if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1e6)
    } else if bytes >= 1_000 {
        format!("{} kB", bytes / 1_000)
    } else {
        format!("{bytes} B")
    }
}

/// One tree's size reading from `doc.state.host.trees`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostTree {
    pub host: String,
    pub label: String,
    pub size_bytes: u64,
    pub build_bytes: Option<u64>,
}

/// Whether `trees` leaves no tree of the host out. State's v1 drops idle task trees, and
/// keeps each row of the heartbeat in `tree_inventory` beside it (`units/state/README.md`).
/// An inventory that is there and is no list shows nothing.
pub fn lists_every_tree(doc: &Value) -> bool {
    let Some(inventory) = doc.get("tree_inventory") else {
        return true;
    };
    match (inventory.as_array(), doc["trees"].as_array()) {
        (Some(all), Some(trees)) => all.len() == trees.len(),
        _ => false,
    }
}

/// A size by its value: the schema's `integer` takes `12.0` too. One past `u64` is its
/// largest, so no size that the schema takes is lost.
pub(crate) fn size(value: &Value) -> Option<u64> {
    value.as_u64().or_else(|| {
        let n = value.as_f64()?;
        (n.fract() == 0.0 && n >= 0.0).then_some(n as u64)
    })
}

/// An issue's number by its value. A float from 2^53 on can be the rounding of another
/// number, so it is none.
fn issue_number(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| size(value).filter(|n| *n < 1 << 53))
}

/// Whether the key of a `doc.state.host.v2` row names that row: the reader check of
/// `cmd.tree.list.v1`. Only v2's own row has no key.
fn key_names_row(host: &str, row: &Value) -> bool {
    let Some(key) = row["key"].as_str() else {
        return true;
    };
    let kind = row["kind"].as_str().unwrap_or("task");
    if kind == "main" {
        return row["repo"]
            .as_str()
            .is_some_and(|repo| key == format!("{host}={repo}"));
    }
    let task = &row["task"];
    let (Some(repo), Some(issue)) = (task["repo"].as_str(), issue_number(&task["issue"])) else {
        return false;
    };
    if let Some(seat) = row["seat"].as_str() {
        let review = if row["review"] == true { "-review" } else { "" };
        return key == format!("{host}.{seat}.{repo}-{issue}{review}");
    }
    let suffix = match kind {
        "task" => String::new(),
        other => format!("={other}"),
    };
    key == format!("{host}={repo}={issue}{suffix}")
}

/// The tree sizes of a `doc.state.host.v2` document, and the keys of the rows left out
/// because their key names another host, task, repository or kind.
pub fn trees_from_host(doc: &Value) -> (Vec<HostTree>, Vec<String>) {
    let (mut trees, mut misnamed) = (Vec::new(), Vec::new());
    let (Some(host), Some(rows)) = (doc["host"].as_str(), doc["trees"].as_array()) else {
        return (trees, misnamed);
    };
    for t in rows {
        let key = t["key"].as_str();
        if !key_names_row(host, t) {
            misnamed.extend(key.map(str::to_owned));
            continue;
        }
        let Some(size_bytes) = size(&t["size_bytes"]) else {
            continue;
        };
        let label = if let Some(key) = key {
            key.to_owned()
        } else if let (Some(repo), Some(seat)) = (t["task"]["repo"].as_str(), t["seat"].as_str()) {
            let issue = &t["task"]["issue"];
            // No key to hold it against: one that cannot be read exactly stays as written.
            let issue = issue_number(issue).map_or_else(|| issue.to_string(), |n| n.to_string());
            let review = if t["review"] == true { ", review" } else { "" };
            format!("{repo}#{issue} ({seat}{review})")
        } else {
            continue;
        };
        trees.push(HostTree {
            host: host.to_owned(),
            label,
            size_bytes,
            build_bytes: size(&t["build_bytes"]),
        });
    }
    (trees, misnamed)
}

/// The `n` largest trees on a host, largest first.
pub fn largest(trees: &[HostTree], n: usize) -> Vec<(String, u64)> {
    let mut sizes: Vec<(String, u64)> = trees
        .iter()
        .filter(|t| t.size_bytes > 0)
        .map(|t| (t.label.clone(), t.size_bytes))
        .collect();
    sizes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    sizes.truncate(n);
    sizes
}

/// Trees whose `build_bytes` exceeds `budget_gb` decimal GB, largest first.
/// A tree with `build_bytes: null` is skipped (v2 `over_budget`).
pub fn over_budget(trees: &[HostTree], budget_gb: u64, n: usize) -> Vec<(String, u64)> {
    let budget = budget_gb.saturating_mul(1_000_000_000);
    let mut sizes: Vec<(String, u64)> = trees
        .iter()
        .filter_map(|t| {
            let bytes = t.build_bytes?;
            (bytes > budget).then(|| (t.label.clone(), bytes))
        })
        .collect();
    sizes.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    sizes.truncate(n);
    sizes
}

/// The "due again" alert state from v2 `crates/watchers/src/host_disk.rs`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlertState {
    pub delivered: Option<DiskLevel>,
    pub delivered_at: i64,
}

impl AlertState {
    /// True on any level change (worse, better, or clear) or repeat after `every`.
    pub fn due(&self, next: Option<DiskLevel>, now: i64, every: Duration) -> bool {
        if next != self.delivered {
            return true;
        }
        next.is_some() && now - self.delivered_at >= every.as_secs() as i64
    }

    pub fn delivered(&mut self, level: Option<DiskLevel>, now: i64) {
        self.delivered = level;
        self.delivered_at = now;
    }
}

/// Produce `disk` stalls for every `doc.state.host.*` document under `min_free_gb`.
pub fn check_hosts(hosts: &[Value], limits: &Limits, now: DateTime<Utc>) -> Vec<Stall> {
    let default_min = limits.min_free_gb.unwrap_or(0);
    let records: Vec<HostRecord> = hosts
        .iter()
        .filter_map(|v| serde_json::from_value::<HostRecord>(v.clone()).ok())
        .collect();
    let disks = host_disks(&records, default_min, now, None);
    let mut stalls = Vec::new();
    for d in disks {
        let Some(lvl) = d.level() else {
            continue;
        };
        let since = d
            .updated_at
            .as_deref()
            .filter(|s| parse_stamp(s).is_some())
            .map_or_else(|| utc_stamp(now), str::to_owned);
        let body = json!({
            "kind": "disk",
            "host": d.host,
            "level": lvl.as_str(),
            "free_gb": d.free_gb,
            "min_free_gb": d.min_free_gb,
            "since": since,
            "limit": limit_named("min_free_gb"),
        });
        let summary = format!(
            "disk {} on {}: {} GB free (min_free_gb {})",
            lvl.as_str(),
            d.host,
            d.free_gb,
            d.min_free_gb
        );
        stalls.push(Stall {
            key: format!("disk:{}", d.host),
            gate_ids: Vec::new(),
            repeat_every: limits.disk_alert_every,
            level_tag: Some(lvl.as_str().to_owned()),
            about: None,
            body,
            summary,
        });
    }
    stalls
}
