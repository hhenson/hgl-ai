//! The coordinator's disk watch (hgl-ai#538): every minute, each host's free space under
//! `work_root` from its heartbeat (PROTO-26). An owner status report, marked `disk_alert`,
//! on every change of a host's level (`low` below twice its `min_free_gb`, `critical` below
//! it, `clear` on recovery), and again at most every `disk_alert_every` while a low level
//! holds; a heartbeat without a reading is skipped. Each names the host's largest
//! trees from `HGL_TREES`; the host's bridge tells the controller its largest directories.
//! `HGL_STATE/coord.disk` holds each host's level and the reports not yet published; a
//! report is published once, anchored to the status subject's last sequence. Per-tree build
//! budget pressure is measured and named by the bridge's alert (hgl-ai#884).

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_owner::{DiskAlert, EVENT_VERSION, Status, event::status_subject};
use hgl_ai_proto::{HostRecord, Seat, TreeRecord, utc_stamp};
use serde::{Deserialize, Serialize};

pub const KEY_DISK: &str = "coord.disk";
const CHECK_EVERY: Duration = Duration::from_secs(60);
/// A heartbeat older than this is a bridge that stopped: not judged.
const FRESH: chrono::Duration = chrono::Duration::minutes(30);
/// Trees named per report.
const LARGEST: usize = 5;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HostAlert {
    level: DiskAlert,
    last_alert: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Pending {
    level: DiskAlert,
    body: String,
    at: DateTime<Utc>,
    /// The status subject's last sequence before the first attempt.
    after: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Watch {
    hosts: BTreeMap<String, HostAlert>,
    pending: Vec<Pending>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DiskStatus {
    #[serde(flatten)]
    status: Status,
    disk_alert: DiskAlert,
}

/// One host's disk as its newest heartbeat gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostDisk {
    pub host: String,
    pub free_gb: u64,
    pub min_free_gb: u64,
}

impl HostDisk {
    fn level(&self) -> DiskAlert {
        if self.free_gb < self.min_free_gb {
            DiskAlert::Critical
        } else if self.free_gb < self.min_free_gb.saturating_mul(2) {
            DiskAlert::Low
        } else {
            DiskAlert::Clear
        }
    }
}

/// A host name as it may appear in a report: bounded, no control or markup characters.
fn clean(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        .take(64)
        .collect()
}

fn stamp_time(s: &str) -> Option<DateTime<Utc>> {
    chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ")
        .ok()
        .map(|t| t.and_utc())
}

/// Each host's newest fresh heartbeat; `min_free_gb` from the heartbeat, else `default_min`.
/// A host with no minimum (0) is not watched, nor one whose newest heartbeat has no reading
/// (`free_measured` false: a failed probe, or a bridge too old to say), which keeps its
/// last level (review 6122762587).
pub(crate) fn host_disks(
    records: &[HostRecord],
    default_min: u64,
    now: DateTime<Utc>,
) -> Vec<HostDisk> {
    let mut newest: BTreeMap<String, (DateTime<Utc>, &HostRecord)> = BTreeMap::new();
    for r in records {
        let Some(at) = stamp_time(&r.updated_at).filter(|at| now - *at <= FRESH) else {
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
        })
        .filter(|d| d.min_free_gb > 0)
        .collect()
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1e9)
}

/// The host's largest trees: `repo#issue (seat) size`, largest first.
fn largest(trees: &[TreeRecord], host: &str) -> String {
    let mut mine: Vec<&TreeRecord> = trees
        .iter()
        .filter(|t| clean(&t.host) == host && t.size_bytes > 0)
        .collect();
    mine.sort_by_key(|t| std::cmp::Reverse(t.size_bytes));
    if mine.is_empty() {
        return "none measured".into();
    }
    mine.iter()
        .take(LARGEST)
        .map(|t| {
            format!(
                "{}#{} ({}{}) {}",
                clean(&t.task.repo),
                t.task.issue,
                t.seat,
                if t.review { ", review" } else { "" },
                gb(t.size_bytes)
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub(crate) fn body(d: &HostDisk, level: DiskAlert, trees: &[TreeRecord]) -> String {
    let (host, free, min) = (&d.host, d.free_gb, d.min_free_gb);
    match level {
        DiskAlert::Critical => format!(
            "Disk critical on {host}: {free} GB free under work_root, below min_free_gb {min}; its bridge makes no new tree, so its seats take no new work. Largest trees: {}. The bridge's note to the controller lists the largest directories. Repeats hourly until cleared.",
            largest(trees, host)
        ),
        DiskAlert::Low => format!(
            "Disk low on {host}: {free} GB free under work_root, below twice min_free_gb {min}. Largest trees: {}. The bridge's note to the controller lists the largest directories.",
            largest(trees, host)
        ),
        DiskAlert::Clear => {
            format!("Disk clear on {host}: {free} GB free under work_root (min_free_gb {min}).")
        }
    }
}

/// The reports due now, and the new per-host levels.
fn decide(
    w: &mut Watch,
    disks: &[HostDisk],
    trees: &[TreeRecord],
    now: DateTime<Utc>,
    every: chrono::Duration,
) {
    for d in disks {
        let level = d.level();
        let prev = w.hosts.get(&d.host).cloned();
        // Rule 11: every change of level (worse, better, ok), and a low level again after
        // `every`.
        let due = match &prev {
            None => level != DiskAlert::Clear,
            Some(p) => level != p.level || now - p.last_alert >= every,
        };
        if due {
            w.pending.push(Pending {
                level,
                body: body(d, level, trees),
                at: now,
                after: None,
            });
        }
        match level {
            DiskAlert::Clear => {
                w.hosts.remove(&d.host);
            }
            _ => {
                let last_alert = if due {
                    now
                } else {
                    prev.map_or(now, |p| p.last_alert)
                };
                w.hosts
                    .insert(d.host.clone(), HostAlert { level, last_alert });
            }
        }
    }
}

async fn save(bus: &Bus, w: &Watch, revision: u64) -> crate::Result<u64> {
    let value = serde_json::to_string(w).expect("disk watch encodes");
    Ok(bus.state_update(KEY_DISK, &value, revision).await?)
}

/// Publish the first pending report once: the anchored compare-and-append of the inbox
/// watch (crates/gh/src/tasks.rs).
async fn publish_first(
    bus: &Bus,
    w: &mut Watch,
    sender: &Seat,
    mut revision: u64,
) -> crate::Result<u64> {
    let subject = status_subject();
    let Some(p) = w.pending.first().cloned() else {
        return Ok(revision);
    };
    let report = DiskStatus {
        status: Status {
            v: EVENT_VERSION,
            sender: sender.clone(),
            at: utc_stamp(p.at),
            body: p.body.clone(),
            review_checkpoint: None,
        },
        disk_alert: p.level,
    };
    if p.after.is_none() {
        let after = bus.owner_event_last(&subject).await?.map_or(0, |m| m.seq);
        w.pending[0].after = Some(after);
        revision = save(bus, w, revision).await?;
    }
    for _ in 0..8 {
        let after = w.pending[0].after.expect("anchored");
        if let Some(event) = bus.owner_event_next(&subject, after).await? {
            if let Ok(mut sent) = serde_json::from_slice::<DiskStatus>(&event.payload) {
                sent.status.review_checkpoint = None;
                if sent == report {
                    w.pending.remove(0);
                    return save(bus, w, revision).await;
                }
            }
            w.pending[0].after = Some(event.seq);
            revision = save(bus, w, revision).await?;
        } else {
            let mut outgoing = report.clone();
            if after != 0 {
                let previous = bus.owner_event_at(after).await?;
                outgoing.status.review_checkpoint = Status::checkpoint(&previous.payload);
            }
            let payload = serde_json::to_vec(&outgoing).expect("disk report encodes");
            match bus.publish_event_after(&subject, &payload, after).await {
                Ok(_) | Err(BusError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    Err(crate::invalid("the owner status subject kept changing"))
}

/// The hub configuration's `[limits]` the watch uses: `min_free_gb` for a heartbeat that does not
/// carry one, and `disk_alert_every`.
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub default_min: u64,
    pub every: std::time::Duration,
}

async fn check_disks(
    bus: &Bus,
    sender: &Seat,
    limits: &Limits,
    now: DateTime<Utc>,
) -> crate::Result<()> {
    let (mut w, mut revision) = match bus.state_get(KEY_DISK).await? {
        Some(e) => (
            serde_json::from_str::<Watch>(&e.value)
                .map_err(|_| crate::invalid("invalid coordinator disk watch state"))?,
            e.revision,
        ),
        None => (Watch::default(), 0),
    };
    // Reports left by a stopped round go first, in order.
    while !w.pending.is_empty() {
        revision = publish_first(bus, &mut w, sender, revision).await?;
    }
    let disks = host_disks(&bus.hosts().await?, limits.default_min, now);
    let trees = bus.trees().await?;
    let before = serde_json::to_string(&w).expect("encodes");
    let every = chrono::Duration::from_std(limits.every).unwrap_or(chrono::Duration::hours(1));
    decide(&mut w, &disks, &trees, now, every);
    if serde_json::to_string(&w).expect("encodes") == before {
        return Ok(());
    }
    revision = save(bus, &w, revision).await?;
    while !w.pending.is_empty() {
        revision = publish_first(bus, &mut w, sender, revision).await?;
    }
    Ok(())
}

/// One check at `now`. A concurrent check that wrote first wins; this one stops.
pub async fn check_at(
    bus: &Bus,
    sender: &Seat,
    limits: &Limits,
    now: DateTime<Utc>,
) -> crate::Result<()> {
    match check_disks(bus, sender, limits, now).await {
        Err(crate::Error::Bus(BusError::Conflict { .. })) => Ok(()),
        other => other,
    }
}

pub async fn check(bus: &Bus, sender: &Seat, limits: &Limits) -> crate::Result<()> {
    check_at(bus, sender, limits, Utc::now()).await
}

pub async fn run(bus: &Bus, sender: &Seat, limits: &Limits) {
    loop {
        let unit = hgl_ai_bus::upgrade::work().unit().await;
        if let Err(e) = check(bus, sender, limits).await {
            tracing::warn!("disk watch: {e}");
        }
        drop(unit);
        tokio::time::sleep(CHECK_EVERY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::TaskKey;

    fn rec(host: &str, free: u64, min: Option<u64>, at: &str) -> HostRecord {
        HostRecord {
            policy: Default::default(),
            power: Default::default(),
            host: host.into(),
            bridge: None,
            seats: Vec::new(),
            memcap_gb: 1,
            work_root_free_gb: free,
            min_free_gb: min,
            free_measured: true,
            updated_at: at.into(),
            accounts_capable: true,
            seat_builds: None,
        }
    }

    fn t(s: &str) -> DateTime<Utc> {
        stamp_time(s).unwrap()
    }

    fn tree(host: &str, issue: u64, size: u64) -> TreeRecord {
        TreeRecord {
            host: host.into(),
            seat: Seat::new("w1").unwrap(),
            task: TaskKey {
                repo: "alpha".into(),
                issue,
            },
            review: false,
            path: "/secret/path".into(),
            branch: None,
            created_at: "x".into(),
            size_bytes: size,
            families: Vec::new(),
            class: None,
            class_seq: None,
            class_stream: None,
            created_stream: None,
            seq: None,
            notes_stream: None,
            handoff_seq: None,
            assign_seq: None,
            assign_done_stream: None,
            assign_done_seq: None,
            sequence_start: None,
        }
    }

    #[test]
    fn newest_fresh_heartbeat_per_host() {
        let now = t("20261130T120000Z");
        let d = host_disks(
            &[
                rec("hub", 500, Some(200), "20261130T115000Z"),
                rec("hub", 300, Some(200), "20261130T115900Z"),
                rec("old", 1, Some(200), "20261130T100000Z"),
                rec("legacy", 150, None, "20261130T115900Z"),
                rec("off", 0, Some(0), "20261130T115900Z"),
                // A failed probe writes 0: no reading, not a full disk.
                HostRecord {
                    free_measured: false,
                    ..rec("unread", 0, Some(200), "20261130T115900Z")
                },
                rec("flaky", 0, Some(200), "20261130T115000Z"),
                HostRecord {
                    free_measured: false,
                    ..rec("flaky", 0, Some(200), "20261130T115900Z")
                },
                rec("\u{1b}[31m", 0, Some(1), "20261130T115900Z"),
            ],
            100,
            now,
        );
        assert_eq!(
            d,
            [
                HostDisk {
                    host: "31m".into(),
                    free_gb: 0,
                    min_free_gb: 1
                },
                HostDisk {
                    host: "hub".into(),
                    free_gb: 300,
                    min_free_gb: 200
                },
                HostDisk {
                    host: "legacy".into(),
                    free_gb: 150,
                    min_free_gb: 100
                },
            ]
        );
    }

    #[test]
    fn every_level_change_and_each_interval_reports() {
        let trees = [
            tree("hub", 7, 45_000_000_000),
            tree("hub", 8, 700_000_000_000),
            tree("lab", 9, 1),
        ];
        let mut w = Watch::default();
        let disk = |free| HostDisk {
            host: "hub".into(),
            free_gb: free,
            min_free_gb: 200,
        };
        let step = |w: &mut Watch, free, at: &str| {
            w.pending.clear();
            decide(w, &[disk(free)], &trees, t(at), chrono::Duration::hours(1));
            w.pending.iter().map(|p| p.level).collect::<Vec<_>>()
        };
        assert_eq!(step(&mut w, 500, "20261130T120000Z"), []);
        assert_eq!(step(&mut w, 399, "20261130T120100Z"), [DiskAlert::Low]);
        assert!(
            w.pending[0]
                .body
                .starts_with("Disk low on hub: 399 GB free")
        );
        assert!(
            w.pending[0]
                .body
                .contains("Largest trees: alpha#8 (w1) 700.0 GB, alpha#7 (w1) 45.0 GB."),
            "{}",
            w.pending[0].body
        );
        assert!(!w.pending[0].body.contains("/secret"));
        assert_eq!(
            step(&mut w, 300, "20261130T120200Z"),
            [],
            "low, within the interval"
        );
        assert_eq!(step(&mut w, 199, "20261130T120300Z"), [DiskAlert::Critical]);
        assert!(
            w.pending[0]
                .body
                .starts_with("Disk critical on hub: 199 GB free")
        );
        assert_eq!(step(&mut w, 150, "20261130T125900Z"), []);
        assert_eq!(
            step(&mut w, 150, "20261130T130300Z"),
            [DiskAlert::Critical],
            "hourly"
        );
        assert_eq!(step(&mut w, 150, "20261130T133000Z"), []);
        // Better but still low: a change, reported (rule 11); then again only hourly.
        assert_eq!(step(&mut w, 250, "20261130T134000Z"), [DiskAlert::Low]);
        assert_eq!(step(&mut w, 250, "20261130T134500Z"), []);
        assert_eq!(step(&mut w, 450, "20261130T135000Z"), [DiskAlert::Clear]);
        assert!(w.hosts.is_empty());
        assert_eq!(step(&mut w, 450, "20261130T140000Z"), []);
    }
}
