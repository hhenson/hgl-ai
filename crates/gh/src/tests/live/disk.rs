//! hgl-ai#538: the low-disk owner reports at each threshold, once each.

use chrono::{DateTime, Utc};
use hgl_ai_owner::{self as owner, DiskAlert};
use hgl_ai_proto::{HostRecord, utc_stamp};

use super::*;
use crate::disk_watch::{KEY_DISK, Limits, check_at};

const LIMITS: Limits = Limits {
    default_min: 100,
    every: Duration::from_secs(3600),
};

fn t(s: &str) -> DateTime<Utc> {
    chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ")
        .unwrap()
        .and_utc()
}

async fn beat(b: &Bus, free: u64, at: DateTime<Utc>) {
    b.host_put(&HostRecord {
        policy: Default::default(),
        power: Default::default(),
        host: "hub".into(),
        policy: Default::default(),
        power: Default::default(),
        bridge: None,
        seats: Vec::new(),
        memcap_gb: 1,
        work_root_free_gb: free,
        min_free_gb: Some(200),
        free_measured: true,
        updated_at: utc_stamp(at),
        accounts_capable: true,
    })
    .await
    .unwrap();
}

async fn reports(b: &Bus) -> Vec<(Option<DiskAlert>, String)> {
    let msgs = b
        .history(
            hgl_ai_proto::STREAM_OWNER,
            &owner::event::status_subject(),
            DateTime::UNIX_EPOCH,
            50,
        )
        .await
        .unwrap();
    msgs.iter()
        .map(|m| {
            let s: owner::Status = serde_json::from_slice(&m.payload).unwrap();
            (owner::disk_alert(&m.payload), s.body)
        })
        .collect()
}

fn levels(r: &[(Option<DiskAlert>, String)]) -> Vec<Option<DiskAlert>> {
    r.iter().map(|(l, _)| *l).collect()
}

#[tokio::test]
async fn low_and_critical_disk_reach_the_owner_once_each() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let other = Bus::connect_url(&h.url, None).await.unwrap();
    let s = settings();
    let at = |stamp: &str| t(stamp);
    let check = async |bus: &Bus, now| check_at(bus, &s.coord_seat, &LIMITS, now).await.unwrap();

    beat(&b, 500, at("20261130T120000Z")).await;
    check(&b, at("20261130T120000Z")).await;
    assert!(reports(&b).await.is_empty());

    beat(&b, 399, at("20261130T120100Z")).await;
    // Two coordinators at once: one report.
    let now = at("20261130T120100Z");
    tokio::join!(check(&b, now), check(&other, now));
    check(&b, now).await;
    let r = reports(&b).await;
    assert_eq!(levels(&r), [Some(DiskAlert::Low)]);
    assert!(
        r[0].1.starts_with("Disk low on hub: 399 GB free"),
        "{}",
        r[0].1
    );

    beat(&b, 150, at("20261130T120200Z")).await;
    check(&b, at("20261130T120200Z")).await;
    check(&b, at("20261130T123000Z")).await;
    assert_eq!(
        levels(&reports(&b).await),
        [Some(DiskAlert::Low), Some(DiskAlert::Critical)]
    );
    // An hour on, still critical: again.
    beat(&b, 150, at("20261130T130300Z")).await;
    check(&b, at("20261130T130300Z")).await;
    assert_eq!(reports(&b).await.len(), 3);

    beat(&b, 450, at("20261130T131000Z")).await;
    check(&b, at("20261130T131000Z")).await;
    let r = reports(&b).await;
    assert_eq!(r.last().unwrap().0, Some(DiskAlert::Clear));
    assert!(r.last().unwrap().1.starts_with("Disk clear on hub"));
}

/// A check that stopped after recording a report, before publishing it: the next check
/// publishes it, once.
#[tokio::test]
async fn a_report_recorded_before_a_stop_is_published_once() {
    let Some(h) = hub() else { return };
    let b = bus(&h).await;
    let s = settings();
    let now = t("20261130T120000Z");
    beat(&b, 150, now).await;
    let pending = serde_json::json!({
        "hosts": {"hub": {"level": "critical", "last_alert": "2026-11-30T12:00:00Z"}},
        "pending": [{"level": "critical", "body": "Disk critical on hub: 150 GB free", "at": "2026-11-30T12:00:00Z", "after": null}]
    });
    b.state_update(KEY_DISK, &pending.to_string(), 0)
        .await
        .unwrap();
    check_at(&b, &s.coord_seat, &LIMITS, now).await.unwrap();
    check_at(&b, &s.coord_seat, &LIMITS, now).await.unwrap();
    let r = reports(&b).await;
    assert_eq!(levels(&r), [Some(DiskAlert::Critical)]);
    assert_eq!(r[0].1, "Disk critical on hub: 150 GB free");
    // Recorded and published, then stopped before the record was cleared.
    let mut done = pending.clone();
    done["pending"][0]["after"] = serde_json::json!(0);
    let e = b.state_get(KEY_DISK).await.unwrap().unwrap();
    b.state_update(KEY_DISK, &done.to_string(), e.revision)
        .await
        .unwrap();
    check_at(&b, &s.coord_seat, &LIMITS, now).await.unwrap();
    assert_eq!(reports(&b).await.len(), 1, "found, not published again");
}
