use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::{
    DISPATCH_IDLE_STATE_KEY, HostRecord, Kind, Note, Role, Seat, TreeRecord, parse_stamp, utc_stamp,
};
use serde::{Deserialize, Serialize};

use crate::backlog::{BACKLOG_EVERY, Backlog};
use crate::{Error, Result, Settings, invalid, state};

const CONTROLLER_AFTER: TimeDelta = TimeDelta::minutes(30);
const OWNER_AFTER: TimeDelta = TimeDelta::minutes(60);

#[derive(Default, PartialEq, Eq, Deserialize, Serialize)]
struct Snapshot {
    checked_at: String,
    seats: BTreeMap<Seat, Idle>,
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
struct Idle {
    since: String,
    controller_alerted: bool,
    owner_alerted: bool,
}

impl Snapshot {
    fn observe(
        &mut self,
        now: DateTime<Utc>,
        max_gap: Duration,
        hosts: &[HostRecord],
        trees: &[TreeRecord],
        excluded: &[Seat],
    ) {
        if !parse_stamp(&self.checked_at)
            .is_some_and(|previous| (now - previous).to_std().is_ok_and(|age| age <= max_gap))
        {
            self.seats.clear();
        }
        let tasks: BTreeSet<_> = trees
            .iter()
            .filter(|tree| !tree.review)
            .map(|tree| &tree.task)
            .collect();
        let busy: BTreeSet<_> = tasks
            .into_iter()
            .flat_map(|task| state::current_trees(trees, &task.repo, task.issue))
            .map(|tree| &tree.seat)
            .collect();
        let mut counts = BTreeMap::new();
        for seat in hosts.iter().flat_map(|host| &host.seats) {
            *counts.entry(&seat.seat).or_insert(0) += 1;
        }
        let idle: BTreeSet<_> = hosts
            .iter()
            .filter(|host| {
                host.power.awake() && host.bridge.as_ref().is_none_or(|bridge| !bridge.upgrading)
            })
            .flat_map(|host| &host.seats)
            .filter(|seat| {
                seat.role == Role::Implementor
                    && !excluded.contains(&seat.seat)
                    && seat.turn.is_none()
                    && counts[&seat.seat] == 1
                    && !busy.contains(&seat.seat)
            })
            .map(|seat| &seat.seat)
            .collect();
        self.seats.retain(|seat, _| idle.contains(seat));
        self.checked_at = utc_stamp(now);
        for seat in idle {
            self.seats.entry(seat.clone()).or_insert_with(|| Idle {
                since: self.checked_at.clone(),
                controller_alerted: false,
                owner_alerted: false,
            });
        }
    }

    async fn save(&self, bus: &Bus, revision: u64) -> Result<u64> {
        let value = serde_json::to_string(self).expect("idle dispatch snapshot encodes");
        Ok(bus
            .state_replace(DISPATCH_IDLE_STATE_KEY, &value, revision)
            .await?)
    }
}

/// Observe seat availability locally and use the existing backlog read for issue evidence.
pub(super) async fn round(
    bus: &Bus,
    settings: &Settings,
    now: DateTime<Utc>,
    interval: Duration,
    alerts_allowed: bool,
) -> Result<()> {
    match check(bus, settings, now, interval, alerts_allowed).await {
        Err(Error::Bus(BusError::Conflict { key, .. })) if key == DISPATCH_IDLE_STATE_KEY => Ok(()),
        result => result,
    }
}

async fn check(
    bus: &Bus,
    settings: &Settings,
    now: DateTime<Utc>,
    interval: Duration,
    alerts_allowed: bool,
) -> Result<()> {
    let (saved, revision) = bus.state_last(DISPATCH_IDLE_STATE_KEY).await?;
    let mut snapshot = saved
        .map(|entry| serde_json::from_str::<Snapshot>(&entry.value))
        .transpose()
        .map_err(|_| invalid("invalid dispatch idle snapshot"))?
        .unwrap_or_default();
    if parse_stamp(&snapshot.checked_at).is_some_and(|previous| previous > now) {
        return Ok(());
    }
    let (hosts, trees) = tokio::try_join!(bus.hosts(), bus.trees())?;
    let mut excluded = settings.implementor_pool.exclude.clone();
    excluded.extend(
        crate::routing::rotation::blocked_hosts_for(bus, settings, &hosts, now)
            .await
            .into_keys(),
    );
    snapshot.observe(now, interval.saturating_mul(2), &hosts, &trees, &excluded);
    // Persist the start time before sending. Retries and concurrent rounds use the
    // same message ID for each recipient throughout a continuous idle period.
    let mut revision = snapshot.save(bus, revision).await?;
    if !alerts_allowed
        || bus
            .state_get("mode")
            .await?
            .is_some_and(|mode| mode.value.trim() == "drain")
    {
        return Ok(());
    }
    let Some(backlog) = bus.state_get(state::KEY_BACKLOG).await? else {
        return Ok(());
    };
    let backlog = Backlog::parse(&backlog.value);
    if !parse_stamp(&backlog.read).is_some_and(|read| {
        (now - read)
            .to_std()
            .is_ok_and(|age| age < BACKLOG_EVERY * 2)
    }) {
        return Ok(());
    }
    let issues: Vec<_> = backlog
        .unassigned
        .iter()
        .filter(|(repo, _)| settings.repos.contains(repo))
        .collect();
    if issues.is_empty() {
        return Ok(());
    }
    let mut listed = issues
        .iter()
        .take(10)
        .map(|(repo, number)| format!("{repo}#{number}"))
        .collect::<Vec<_>>()
        .join(", ");
    if issues.len() > 10 {
        listed.push_str(&format!(" and {} more", issues.len() - 10));
    }
    // Save each completed seat so a later delivery failure leaves earlier progress intact.
    let seats: Vec<_> = snapshot.seats.keys().cloned().collect();
    for seat in seats {
        let idle = snapshot
            .seats
            .get_mut(&seat)
            .expect("seat still in snapshot");
        let age = parse_stamp(&idle.since).map_or(TimeDelta::zero(), |since| now - since);
        let id = format!("dispatch-idle/{seat}/{}", idle.since);
        let mut changed = false;
        if !idle.controller_alerted && age >= CONTROLLER_AFTER {
            let body = format!(
                "[coord] Dispatch idle: {seat} has had no task for at least 30 minutes. Open unassigned issues: {listed}."
            );
            let note = Note::new(
                settings.coord_seat.clone(),
                settings.controller.clone(),
                Kind::Note,
                body,
            );
            bus.send_with_id(&note, &format!("{id}/controller")).await?;
            idle.controller_alerted = true;
            changed = true;
        }
        if !idle.owner_alerted && age >= OWNER_AFTER {
            let body = format!(
                "Dispatch idle: {seat} has had no task for at least 60 minutes. Open unassigned issues: {listed}."
            );
            hgl_ai_owner::status_post_with_id(
                bus,
                &settings.coord_seat,
                &body,
                Some(&format!("{id}/owner")),
            )
            .await
            .map_err(|e| invalid(format!("posting dispatch idle status: {e}")))?;
            idle.owner_alerted = true;
            changed = true;
        }
        if changed {
            revision = snapshot.save(bus, revision).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::{Family, Power, Runtime, SeatRecord, SeatTurn, TaskKey};

    #[cfg(feature = "integration-tests")]
    use crate::live_tests::{bus, hub};
    #[cfg(feature = "integration-tests")]
    use crate::testutil::settings;
    #[cfg(feature = "integration-tests")]
    use hgl_ai_proto::STREAM_NOTES;

    fn seat(name: &str, role: Role) -> SeatRecord {
        SeatRecord {
            profile: None,
            seat: Seat::new(name).unwrap(),
            role,
            runtime: Runtime::Codex,
            family: Family::Gpt,
            model: "test".into(),
            effort: None,
            turn: None,
            held: None,
            activity: None,
        }
    }

    fn host(now: DateTime<Utc>) -> HostRecord {
        HostRecord {
            policy: Default::default(),
            power: Power::Awake,
            host: "test".into(),
            bridge: None,
            seats: vec![
                seat("w1", Role::Implementor),
                seat("w2", Role::Implementor),
                seat("r1", Role::Reviewer),
            ],
            memcap_gb: 16,
            work_root_free_gb: 50,
            min_free_gb: None,
            free_measured: false,
            updated_at: utc_stamp(now),
            accounts_capable: false,
            seat_builds: None,
        }
    }

    fn tree(seat: &str, seq: u64) -> TreeRecord {
        TreeRecord {
            host: "test".into(),
            seat: Seat::new(seat).unwrap(),
            task: TaskKey {
                repo: "alpha".into(),
                issue: 8,
            },
            review: false,
            path: "worktree".into(),
            branch: None,
            created_at: "20260401T080000Z".into(),
            size_bytes: 0,
            families: vec![],
            class: None,
            class_seq: None,
            seq: Some(seq),
            handoff_seq: None,
            assign_seq: None,
            assign_done_seq: None,
            sequence_start: None,
        }
    }

    #[test]
    fn a_turn_current_task_sleep_or_missing_heartbeat_ends_idleness() {
        let start = parse_stamp("20260401T080000Z").unwrap();
        let mut host = host(start);
        let mut snapshot = Snapshot::default();
        let max_gap = Duration::from_secs(600);
        snapshot.observe(
            start,
            max_gap,
            &[host.clone()],
            &[tree("w1", 1), tree("w2", 2)],
            &[],
        );
        let w1 = host.seats[0].seat.clone();
        assert_eq!(snapshot.seats.keys().collect::<Vec<_>>(), [&w1]);
        host.seats[0].turn = Some(SeatTurn {
            through: None,
            task: None,
            review: false,
            started_at: utc_stamp(start),
            runbook: None,
        });
        snapshot.observe(
            start + TimeDelta::minutes(5),
            max_gap,
            &[host.clone()],
            &[tree("w2", 2)],
            &[],
        );
        assert!(snapshot.seats.is_empty());
        host.seats[0].turn = None;
        snapshot.observe(
            start + TimeDelta::minutes(10),
            max_gap,
            &[host.clone()],
            &[tree("w2", 2)],
            &[],
        );
        assert_eq!(snapshot.seats[&w1].since, "20260401T081000Z");
        let asleep = start + TimeDelta::minutes(15);
        host.power = Power::Sleeping {
            since: asleep.timestamp(),
            grace_until: (asleep + TimeDelta::hours(1)).timestamp(),
        };
        snapshot.observe(asleep, max_gap, &[host.clone()], &[], &[]);
        assert!(snapshot.seats.is_empty());
        host.power = Power::Awake;
        snapshot.observe(start + TimeDelta::minutes(20), max_gap, &[host], &[], &[]);
        assert_eq!(snapshot.seats[&w1].since, "20260401T082000Z");
        snapshot.observe(start + TimeDelta::minutes(25), max_gap, &[], &[], &[]);
        assert!(snapshot.seats.is_empty());
    }

    #[test]
    fn a_configured_excluded_seat_is_never_idle() {
        let start = parse_stamp("20260401T080000Z").unwrap();
        let max_gap = Duration::from_secs(600);
        let mut host = host(start);
        let w7 = Seat::new("w7").unwrap();
        host.seats.push(seat("w7", Role::Implementor));
        let mut snapshot = Snapshot::default();
        snapshot.observe(start, max_gap, &[host.clone()], &[], &[]);
        assert!(snapshot.seats.contains_key(&w7));
        // Excluding a seat that was already observed idle drops it at once.
        snapshot.observe(
            start + TimeDelta::minutes(5),
            max_gap,
            &[host],
            &[],
            std::slice::from_ref(&w7),
        );
        assert!(!snapshot.seats.contains_key(&w7));
        assert!(snapshot.seats.contains_key(&Seat::new("w1").unwrap()));
    }

    #[cfg(feature = "integration-tests")]
    #[tokio::test]
    async fn alerts_at_30_and_60_minutes_and_retries_with_the_same_identity() {
        let Some(hub) = hub() else { return };
        let bus = bus(&hub).await;
        let mut settings = settings();
        settings.repos = vec!["alpha".into()];
        // w7 is a pool seat the controller excludes: it raises no idle alert.
        let excluded = Seat::new("w7").unwrap();
        settings.implementor_pool.exclude = vec![excluded];
        let start = parse_stamp("20260401T080000Z").unwrap();
        let mut host = host(start);
        host.seats.push(seat("w7", Role::Implementor));
        bus.host_put(&host).await.unwrap();
        bus.tree_put(&tree("w2", 1)).await.unwrap();
        let controller_notes = async || {
            bus.history(
                STREAM_NOTES,
                &settings.controller.subject(),
                DateTime::UNIX_EPOCH,
                10,
            )
            .await
            .unwrap()
        };
        let reports = async || {
            hgl_ai_owner::statuses(&bus, DateTime::UNIX_EPOCH, 10)
                .await
                .unwrap()
        };
        for minute in [0, 5, 10, 15, 20, 25, 29, 30, 35, 40, 45, 50, 55, 59, 60] {
            let now = start + TimeDelta::minutes(minute);
            let backlog = format!("# read {}\n# unassigned alpha 12\n", utc_stamp(now));
            bus.state_put(state::KEY_BACKLOG, &backlog).await.unwrap();
            round(&bus, &settings, now, Duration::from_secs(300), true)
                .await
                .unwrap();
            if [29, 30, 59, 60].contains(&minute) {
                assert_eq!(controller_notes().await.len(), usize::from(minute >= 30));
                assert_eq!(reports().await.len(), usize::from(minute >= 60));
            }
        }
        let note: Note = serde_json::from_slice(&controller_notes().await[0].payload).unwrap();
        assert!(note.body.contains("w1") && note.body.contains("alpha#12"));
        assert!(!note.body.contains("w7"));
        let report = &reports().await[0].1;
        assert!(report.body.contains("w1") && report.body.contains("alpha#12"));
        assert!(!report.body.contains("w7"));

        // Model a crash after both publishes and before their delivery flags were saved.
        let (saved, revision) = bus.state_last(DISPATCH_IDLE_STATE_KEY).await.unwrap();
        let mut snapshot: Snapshot = serde_json::from_str(&saved.unwrap().value).unwrap();
        let idle = snapshot.seats.values_mut().next().unwrap();
        idle.controller_alerted = false;
        idle.owner_alerted = false;
        snapshot.save(&bus, revision).await.unwrap();
        round(
            &bus,
            &settings,
            start + TimeDelta::minutes(65),
            Duration::from_secs(300),
            true,
        )
        .await
        .unwrap();
        assert_eq!(controller_notes().await.len(), 1);
        assert_eq!(reports().await.len(), 1);
    }
}
