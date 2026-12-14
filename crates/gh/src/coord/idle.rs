use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::{
    DISPATCH_IDLE_STATE_KEY, HostRecord, Kind, Note, Role, Seat, TreeRecord, dispatch_hold,
    parse_stamp, utc_stamp,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    controller: Option<ControllerAlert>,
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
struct Idle {
    since: String,
    owner_alerted: bool,
    #[serde(default, rename = "controller_alerted", skip_serializing)]
    legacy_controller_alerted: bool,
}

impl Idle {
    fn age(&self, now: DateTime<Utc>) -> TimeDelta {
        parse_stamp(&self.since).map_or(TimeDelta::zero(), |since| now - since)
    }
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
struct ControllerAlert {
    seats: BTreeSet<Seat>,
    // Revision preceding this batch's reservation. Retries retain its identity.
    generation: u64,
    sent: bool,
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
                    && seat.held.is_none()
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
                owner_alerted: false,
                legacy_controller_alerted: false,
            });
        }
    }

    fn restore_controller(&mut self, revision: u64) {
        if self.controller.is_none() {
            let seats: BTreeSet<_> = self
                .seats
                .iter()
                .filter(|(_, idle)| idle.legacy_controller_alerted)
                .map(|(seat, _)| seat.clone())
                .collect();
            if !seats.is_empty() {
                self.controller = Some(ControllerAlert {
                    seats,
                    generation: revision,
                    sent: true,
                });
            }
        }
    }

    fn observe_controller(&mut self, now: DateTime<Utc>, revision: u64) {
        let seats: BTreeSet<_> = self
            .seats
            .iter()
            .filter(|(_, idle)| idle.age(now) >= CONTROLLER_AFTER)
            .map(|(seat, _)| seat.clone())
            .collect();
        if self
            .controller
            .as_ref()
            .is_some_and(|alert| alert.seats == seats)
        {
            return;
        }
        self.controller = (!seats.is_empty()).then_some(ControllerAlert {
            seats,
            generation: revision,
            sent: false,
        });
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
    let (saved, previous_revision) = bus.state_last(DISPATCH_IDLE_STATE_KEY).await?;
    let mut snapshot = saved
        .map(|entry| serde_json::from_str::<Snapshot>(&entry.value))
        .transpose()
        .map_err(|_| invalid("invalid dispatch idle snapshot"))?
        .unwrap_or_default();
    if parse_stamp(&snapshot.checked_at).is_some_and(|previous| previous > now) {
        return Ok(());
    }
    let (hosts, trees, holds) =
        tokio::try_join!(bus.hosts(), bus.trees(), bus.state_get(dispatch_hold::KEY))?;
    let holds = dispatch_hold::Holds::parse(holds.as_ref().map(|entry| entry.value.as_str()))
        .map_err(invalid)?;
    let mut excluded = settings.implementor_pool.exclude.clone();
    for host in &hosts {
        excluded.extend(
            host.seats
                .iter()
                .filter(|seat| {
                    holds
                        .holding(&host.host, &seat.seat, &settings.controller)
                        .is_some()
                })
                .map(|seat| seat.seat.clone()),
        );
    }
    snapshot.restore_controller(previous_revision);
    snapshot.observe(now, interval.saturating_mul(2), &hosts, &trees, &excluded);
    snapshot.observe_controller(now, previous_revision);
    // Persist the observation and reservation before publishing, so retries use
    // the same message ID for the batch and the same start times for owner reports.
    let mut revision = snapshot.save(bus, previous_revision).await?;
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
    if let Some(alert) = snapshot.controller.as_mut().filter(|alert| !alert.sent) {
        let seats = alert
            .seats
            .iter()
            .map(Seat::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let body = format!(
            "[coord] Dispatch idle: {seats} idle for at least 30 minutes. Open unassigned issues: {listed}."
        );
        let note = Note::new(
            settings.coord_seat.clone(),
            settings.controller.clone(),
            Kind::Note,
            body,
        );
        let id = format!("dispatch-idle/controller/{}", alert.generation);
        // A retry may fall outside JetStream's message ID deduplication window.
        if alert.generation == previous_revision
            || bus
                .retained_note_on(&note.subject(), 1, &id)
                .await?
                .is_none()
        {
            bus.send_with_id(&note, &id).await?;
        }
        alert.sent = true;
        revision = snapshot.save(bus, revision).await?;
    }
    // Save each completed owner report so a later delivery failure leaves progress intact.
    let seats: Vec<_> = snapshot.seats.keys().cloned().collect();
    for seat in seats {
        let idle = snapshot
            .seats
            .get_mut(&seat)
            .expect("seat still in snapshot");
        if !idle.owner_alerted && idle.age(now) >= OWNER_AFTER {
            let id = format!("dispatch-idle/{seat}/{}/owner", idle.since);
            let body = format!(
                "Dispatch idle: {seat} has had no task for at least 60 minutes. Open unassigned issues: {listed}."
            );
            hgl_ai_owner::status_post_with_id(bus, &settings.coord_seat, &body, Some(&id))
                .await
                .map_err(|e| invalid(format!("posting dispatch idle status: {e}")))?;
            idle.owner_alerted = true;
            revision = snapshot.save(bus, revision).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::{Family, Power, Runtime, SeatRecord, SeatTurn, TaskKey};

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

    #[test]
    fn legacy_controller_deliveries_seed_the_batch() {
        let now = parse_stamp("20260401T083000Z").unwrap();
        let mut snapshot: Snapshot = serde_json::from_str(
            r#"{"checked_at":"20260401T082500Z","seats":{
                "w1":{"since":"20260401T080000Z","controller_alerted":true,"owner_alerted":false}
            }}"#,
        )
        .unwrap();
        snapshot.restore_controller(1);
        snapshot.observe_controller(now, 2);
        let alert = snapshot.controller.unwrap();
        assert!(alert.sent);
        assert_eq!(alert.seats, BTreeSet::from([Seat::new("w1").unwrap()]));
    }

    #[cfg(feature = "integration-tests")]
    mod live_tests {
        use super::*;
        use crate::live_tests::{bus, hub};
        use crate::testutil::settings;
        use hgl_ai_proto::{STREAM_NOTES, SeatHeld};

        #[tokio::test]
        async fn batches_eligible_dispatch_idle_seats_on_set_changes() {
            let Some(hub) = hub() else { return };
            let bus = bus(&hub).await;
            let mut settings = settings();
            settings.repos = vec!["alpha".into()];
            settings.implementor_pool.exclude = vec![Seat::new("w7").unwrap()];
            let start = parse_stamp("20260401T080000Z").unwrap();
            let mut awake = host(start);
            for name in ["w3", "w4", "w7"] {
                awake.seats.push(seat(name, Role::Implementor));
            }
            let mut bridge_held = seat("w6", Role::Implementor);
            bridge_held.held = Some(SeatHeld {
                id: None,
                reason: "hold read unavailable".into(),
                queued: 0,
            });
            awake.seats.push(bridge_held);
            bus.host_put(&awake).await.unwrap();
            let mut held = host(start);
            held.host = "held-host".into();
            held.seats = vec![seat("w5", Role::Implementor)];
            bus.host_put(&held).await.unwrap();
            bus.tree_put(&tree("w2", 1)).await.unwrap();

            let hold = |host: Option<&str>, seats: &[&str]| dispatch_hold::Hold {
                id: 0,
                host: host.map(String::from),
                seats: seats.iter().map(|name| Seat::new(*name).unwrap()).collect(),
                reason: "maintenance".into(),
                by: settings.controller.to_string(),
                at: utc_stamp(start),
            };
            let mut holds = dispatch_hold::Holds::default();
            holds.add(hold(None, &["w4"])).unwrap();
            holds.add(hold(Some("held-host"), &[])).unwrap();
            let save_holds = async |holds: &dispatch_hold::Holds| {
                bus.state_put(dispatch_hold::KEY, &serde_json::to_string(holds).unwrap())
                    .await
                    .unwrap();
            };
            save_holds(&holds).await;

            let scan = async |minute| {
                let now = start + TimeDelta::minutes(minute);
                let backlog = format!("# read {}\n# unassigned alpha 12\n", utc_stamp(now));
                bus.state_put(state::KEY_BACKLOG, &backlog).await.unwrap();
                round(&bus, &settings, now, Duration::from_secs(300), true)
                    .await
                    .unwrap();
            };
            let notes = async || {
                bus.history(
                    STREAM_NOTES,
                    &settings.controller.subject(),
                    DateTime::UNIX_EPOCH,
                    10,
                )
                .await
                .unwrap()
                .into_iter()
                .map(|msg| serde_json::from_slice::<Note>(&msg.payload).unwrap().body)
                .collect::<Vec<_>>()
            };
            let reports = async || {
                hgl_ai_owner::statuses(&bus, DateTime::UNIX_EPOCH, 10)
                    .await
                    .unwrap()
            };
            // Each scan completes after its writes and publishes are acknowledged.
            for minute in [0, 5, 10, 15, 20, 25, 29] {
                scan(minute).await;
            }
            assert!(notes().await.is_empty());
            let first = "[coord] Dispatch idle: w1, w3 idle for at least 30 minutes. Open unassigned issues: alpha#12.\n";
            scan(30).await;
            assert_eq!(notes().await, [first]);
            scan(35).await;
            assert_eq!(notes().await, [first]);

            holds.add(hold(None, &["w3"])).unwrap();
            save_holds(&holds).await;
            let updated = "[coord] Dispatch idle: w1 idle for at least 30 minutes. Open unassigned issues: alpha#12.\n";
            scan(40).await;
            assert_eq!(notes().await, [first, updated]);
            for minute in [45, 50, 55, 59] {
                scan(minute).await;
            }
            assert!(reports().await.is_empty());
            scan(60).await;
            assert_eq!(notes().await, [first, updated]);
            let owner_reports = reports().await;
            assert_eq!(owner_reports.len(), 1);
            assert_eq!(
                owner_reports[0].1.body,
                "Dispatch idle: w1 has had no task for at least 60 minutes. Open unassigned issues: alpha#12."
            );

            // Replay a batch and owner report published before their delivery flags were saved.
            let (saved, revision) = bus.state_last(DISPATCH_IDLE_STATE_KEY).await.unwrap();
            let mut snapshot: Snapshot = serde_json::from_str(&saved.unwrap().value).unwrap();
            snapshot.controller.as_mut().unwrap().sent = false;
            snapshot
                .seats
                .get_mut(&Seat::new("w1").unwrap())
                .unwrap()
                .owner_alerted = false;
            snapshot.save(&bus, revision).await.unwrap();
            scan(65).await;
            assert_eq!(notes().await, [first, updated]);
            assert_eq!(reports().await.len(), 1);

            let all = holds.add(hold(None, &[])).unwrap();
            save_holds(&holds).await;
            scan(70).await;
            assert_eq!(notes().await, [first, updated]);
            holds.remove(|hold| hold.id == all);
            save_holds(&holds).await;
            for minute in [75, 80, 85, 90, 95, 100] {
                scan(minute).await;
            }
            assert_eq!(notes().await, [first, updated]);
            scan(105).await;
            assert_eq!(notes().await, [first, updated, updated]);
        }
    }
}
