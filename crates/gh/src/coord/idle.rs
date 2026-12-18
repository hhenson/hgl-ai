use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::{
    DISPATCH_IDLE_STATE_KEY, HostRecord, Kind, Note, Role, STREAM_NOTES, Seat, TreeRecord,
    dispatch_hold, parse_stamp, utc_stamp,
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
    // Retained for coordinators that still read per-seat controller delivery.
    #[serde(default)]
    controller_alerted: bool,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    position: Option<PublishPosition>,
}

#[derive(PartialEq, Eq, Deserialize, Serialize)]
struct PublishPosition {
    stream_created: String,
    after: u64,
}

impl ControllerAlert {
    fn id(&self) -> String {
        format!("dispatch-idle/controller/{}", self.generation)
    }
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
                controller_alerted: false,
            });
        }
    }

    fn restore_controller(&mut self, revision: u64) {
        if self.controller.is_none() {
            let seats: BTreeSet<_> = self
                .seats
                .iter()
                .filter(|(_, idle)| idle.controller_alerted)
                .map(|(seat, _)| seat.clone())
                .collect();
            if !seats.is_empty() {
                self.controller = Some(ControllerAlert {
                    seats,
                    generation: revision,
                    sent: true,
                    position: None,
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
            position: None,
        });
    }

    async fn reconcile_controller(
        &mut self,
        bus: &Bus,
        recipient: &Seat,
        revision: u64,
    ) -> Result<u64> {
        let Some(alert) = self.controller.as_ref() else {
            return Ok(revision);
        };
        let Some(position) = &alert.position else {
            return Ok(revision);
        };
        // Advance the snapshot revision before closing the broker position so the
        // old scan also loses authority to post owner reports. Keep the position
        // in the saved snapshot so another scan can resume recovery if interrupted.
        let revision = self.save(bus, revision).await?;
        match bus
            .close_note_position(
                Some(&position.stream_created),
                position.after,
                recipient,
                &alert.id(),
            )
            .await?
        {
            Some(true) => self.controller_sent(),
            Some(false) => {
                self.controller
                    .as_mut()
                    .expect("reserved controller alert")
                    .position = None;
            }
            // The history is inconclusive. Keep the position until the set changes.
            None => {}
        }
        Ok(revision)
    }

    fn controller_sent(&mut self) {
        let alert = self.controller.as_mut().expect("reserved controller alert");
        alert.sent = true;
        alert.position = None;
        for seat in &alert.seats {
            if let Some(idle) = self.seats.get_mut(seat) {
                idle.controller_alerted = true;
            }
        }
    }

    async fn send_controller(
        &mut self,
        bus: &Bus,
        settings: &Settings,
        listed: &str,
        revision: u64,
    ) -> Result<u64> {
        let Some(alert) = self
            .controller
            .as_mut()
            .filter(|alert| !alert.sent && alert.position.is_none())
        else {
            return Ok(revision);
        };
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
        let id = alert.id();
        let position = bus.reserve_note_position().await?;
        alert.position = Some(PublishPosition {
            stream_created: position.stream_created.clone(),
            after: position.after,
        });
        let revision = self.save(bus, revision).await?;
        match bus.send_with_id_after(&note, &id, &position).await {
            Ok(_) => {
                self.controller_sent();
                self.save(bus, revision).await
            }
            // Keep the reservation for recovery. Owner delivery checks this revision.
            Err(BusError::Conflict { key, .. }) if key == STREAM_NOTES => Ok(revision),
            Err(error) => Err(error.into()),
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
    let (saved, previous_revision) = bus.state_last(DISPATCH_IDLE_STATE_KEY).await?;
    let mut snapshot = saved
        .map(|entry| serde_json::from_str::<Snapshot>(&entry.value))
        .transpose()
        .map_err(|_| invalid("invalid dispatch idle snapshot"))?
        .unwrap_or_default();
    if parse_stamp(&snapshot.checked_at).is_some_and(|previous| previous > now) {
        return Ok(());
    }
    snapshot.restore_controller(previous_revision);
    let previous_revision = snapshot
        .reconcile_controller(bus, &settings.controller, previous_revision)
        .await?;
    let (hosts, trees, holds) =
        tokio::join!(bus.hosts(), bus.trees(), bus.state_get(dispatch_hold::KEY));
    let holds = holds.map_err(Error::from).and_then(|entry| {
        dispatch_hold::Holds::parse(entry.as_ref().map(|entry| entry.value.as_str()))
            .map_err(invalid)
    });
    let holds = match holds {
        Ok(holds) => holds,
        Err(error) => {
            snapshot.checked_at = utc_stamp(now);
            snapshot.seats.clear();
            snapshot.controller = None;
            snapshot.save(bus, previous_revision).await?;
            return Err(error);
        }
    };
    let (hosts, trees) = (hosts?, trees?);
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
    excluded.extend(
        crate::routing::rotation::blocked_hosts_for(bus, settings, &hosts, now)
            .await
            .into_keys(),
    );
    snapshot.observe(now, interval.saturating_mul(2), &hosts, &trees, &excluded);
    snapshot.observe_controller(now, previous_revision);
    // Persist idle start times and the controller batch before considering delivery.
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
    revision = snapshot
        .send_controller(bus, settings, &listed, revision)
        .await?;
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
            // A newer scan can revoke eligibility while the controller publish is pending.
            if bus
                .state_get(DISPATCH_IDLE_STATE_KEY)
                .await?
                .is_none_or(|current| current.revision != revision)
            {
                return Ok(());
            }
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
            class_stream: None,
            created_stream: None,
            seq: Some(seq),
            notes_stream: None,
            handoff_seq: None,
            assign_seq: None,
            assign_done_stream: None,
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
            handoff_seq: None,
            notes_stream: None,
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
                "w1":{"since":"20260401T080000Z","controller_alerted":true,"owner_alerted":false},
                "w2":{"since":"20260401T082500Z","controller_alerted":false,"owner_alerted":false}
            }}"#,
        )
        .unwrap();
        snapshot.restore_controller(1);
        snapshot.observe_controller(now, 2);
        let wire = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(wire["seats"]["w2"]["controller_alerted"], false);
        let alert = snapshot.controller.unwrap();
        assert!(alert.sent);
        assert_eq!(alert.seats, BTreeSet::from([Seat::new("w1").unwrap()]));
    }

    #[cfg(feature = "integration-tests")]
    mod integration {
        use super::*;
        use crate::live_tests::{bus, hub};
        use crate::testutil::settings;
        use hgl_ai_proto::SeatHeld;

        struct Script {
            bus: Bus,
            settings: Settings,
            start: DateTime<Utc>,
        }

        impl Script {
            fn new(bus: Bus) -> Self {
                let mut settings = settings();
                settings.repos = vec!["alpha".into()];
                Self {
                    bus,
                    settings,
                    start: parse_stamp("20260401T080000Z").unwrap(),
                }
            }

            async fn scan(&self, minute: i64) -> Result<()> {
                let now = self.start + TimeDelta::minutes(minute);
                let backlog = format!("# read {}\n# unassigned alpha 12\n", utc_stamp(now));
                self.bus.state_put(state::KEY_BACKLOG, &backlog).await?;
                round(
                    &self.bus,
                    &self.settings,
                    now,
                    Duration::from_secs(300),
                    true,
                )
                .await
            }

            async fn qualify(&self) {
                self.bus.host_put(&host(self.start)).await.unwrap();
                for minute in [0, 5, 10, 15, 20, 25] {
                    self.scan(minute).await.unwrap();
                }
            }

            async fn defer_controller_until_owner_due(&self) {
                self.bus.tree_put(&tree("w2", 1)).await.unwrap();
                self.qualify().await;
                self.bus.state_put("mode", "drain").await.unwrap();
                for minute in [30, 35, 40, 45, 50, 55] {
                    self.scan(minute).await.unwrap();
                }
                self.bus.state_put("mode", "normal").await.unwrap();
            }

            async fn notes(&self) -> Vec<String> {
                self.bus
                    .history(
                        STREAM_NOTES,
                        &self.settings.controller.subject(),
                        DateTime::UNIX_EPOCH,
                        10,
                    )
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|msg| serde_json::from_slice::<Note>(&msg.payload).unwrap().body)
                    .collect()
            }

            fn hold(&self, host: Option<&str>, seats: &[&str]) -> dispatch_hold::Hold {
                dispatch_hold::Hold {
                    id: 0,
                    host: host.map(String::from),
                    seats: seats.iter().map(|name| Seat::new(*name).unwrap()).collect(),
                    reason: "maintenance".into(),
                    by: self.settings.controller.to_string(),
                    at: utc_stamp(self.start),
                }
            }

            async fn save_holds(&self, holds: &dispatch_hold::Holds) {
                self.bus
                    .state_put(dispatch_hold::KEY, &serde_json::to_string(holds).unwrap())
                    .await
                    .unwrap();
            }
        }

        #[tokio::test]
        async fn batches_eligible_dispatch_idle_seats_on_set_changes() {
            let Some(hub) = hub() else { return };
            let mut script = Script::new(bus(&hub).await);
            script.settings.implementor_pool.exclude = vec![Seat::new("w7").unwrap()];
            let bus = &script.bus;
            let mut awake = host(script.start);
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
            let mut held = host(script.start);
            held.host = "held-host".into();
            held.seats = vec![seat("w5", Role::Implementor)];
            bus.host_put(&held).await.unwrap();
            bus.tree_put(&tree("w2", 1)).await.unwrap();

            let mut holds = dispatch_hold::Holds::default();
            holds.add(script.hold(None, &["w4"])).unwrap();
            holds.add(script.hold(Some("held-host"), &[])).unwrap();
            script.save_holds(&holds).await;
            let reports = async || {
                hgl_ai_owner::statuses(bus, DateTime::UNIX_EPOCH, 10)
                    .await
                    .unwrap()
            };
            // Each scan completes after its writes and publishes are acknowledged.
            for minute in [0, 5, 10, 15, 20, 25, 29] {
                script.scan(minute).await.unwrap();
            }
            assert!(script.notes().await.is_empty());
            let first = "[coord] Dispatch idle: w1, w3 idle for at least 30 minutes. Open unassigned issues: alpha#12.\n";
            script.scan(30).await.unwrap();
            assert_eq!(script.notes().await, [first]);
            script.scan(35).await.unwrap();
            assert_eq!(script.notes().await, [first]);

            holds.add(script.hold(None, &["w3"])).unwrap();
            script.save_holds(&holds).await;
            let updated = "[coord] Dispatch idle: w1 idle for at least 30 minutes. Open unassigned issues: alpha#12.\n";
            script.scan(40).await.unwrap();
            assert_eq!(script.notes().await, [first, updated]);
            for minute in [45, 50, 55, 59] {
                script.scan(minute).await.unwrap();
            }
            assert!(reports().await.is_empty());
            script.scan(60).await.unwrap();
            assert_eq!(script.notes().await, [first, updated]);
            let owner_reports = reports().await;
            assert_eq!(owner_reports.len(), 1);
            assert_eq!(
                owner_reports[0].1.body,
                "Dispatch idle: w1 has had no task for at least 60 minutes. Open unassigned issues: alpha#12."
            );

            // Replay an owner report published before its delivery flag was saved.
            let (saved, revision) = bus.state_last(DISPATCH_IDLE_STATE_KEY).await.unwrap();
            let mut snapshot: Snapshot = serde_json::from_str(&saved.unwrap().value).unwrap();
            snapshot
                .seats
                .get_mut(&Seat::new("w1").unwrap())
                .unwrap()
                .owner_alerted = false;
            snapshot.save(bus, revision).await.unwrap();
            script.scan(65).await.unwrap();
            assert_eq!(script.notes().await, [first, updated]);
            assert_eq!(reports().await.len(), 1);

            let all = holds.add(script.hold(None, &[])).unwrap();
            script.save_holds(&holds).await;
            script.scan(70).await.unwrap();
            assert_eq!(script.notes().await, [first, updated]);
            holds.remove(|hold| hold.id == all);
            script.save_holds(&holds).await;
            for minute in [75, 80, 85, 90, 95, 100] {
                script.scan(minute).await.unwrap();
            }
            assert_eq!(script.notes().await, [first, updated]);
            script.scan(105).await.unwrap();
            assert_eq!(script.notes().await, [first, updated, updated]);
        }

        #[tokio::test]
        async fn superseded_batch_cannot_publish_after_the_new_batch() {
            let Some(hub) = hub() else { return };
            let script = Script::new(bus(&hub).await);
            script.qualify().await;
            let pause = script
                .bus
                .pause_write_fixture(&script.settings.controller.subject(), 0);
            let older = script.scan(30);
            tokio::pin!(older);
            tokio::select! {
                _ = pause.wait() => {}
                result = &mut older => panic!("publish did not reach the barrier: {result:?}"),
            }
            let mut holds = dispatch_hold::Holds::default();
            holds.add(script.hold(None, &["w2"])).unwrap();
            script.save_holds(&holds).await;
            script.scan(31).await.unwrap();
            pause.wait().await;
            older.await.unwrap();
            assert_eq!(
                script.notes().await,
                [
                    "[coord] Dispatch idle: w1 idle for at least 30 minutes. Open unassigned issues: alpha#12.\n"
                ]
            );
        }

        #[tokio::test]
        async fn owner_report_is_delivered_when_another_note_takes_the_controller_position() {
            let Some(hub) = hub() else { return };
            let script = Script::new(bus(&hub).await);
            let bus = &script.bus;
            script.defer_controller_until_owner_due().await;

            let pause = bus.pause_write_fixture(&script.settings.controller.subject(), 0);
            let scan = script.scan(60);
            tokio::pin!(scan);
            tokio::select! {
                _ = pause.wait() => {}
                result = &mut scan => panic!("publish did not reach the barrier: {result:?}"),
            }
            bus.send(&Note::new(
                script.settings.coord_seat.clone(),
                Seat::new("other-seat").unwrap(),
                Kind::Note,
                "unrelated note",
            ))
            .await
            .unwrap();
            pause.wait().await;
            scan.await.unwrap();

            assert!(script.notes().await.is_empty());
            let reports = hgl_ai_owner::statuses(bus, DateTime::UNIX_EPOCH, 10)
                .await
                .unwrap();
            assert_eq!(reports.len(), 1);
            assert_eq!(
                reports[0].1.body,
                "Dispatch idle: w1 has had no task for at least 60 minutes. Open unassigned issues: alpha#12."
            );
            let saved = bus
                .state_get(DISPATCH_IDLE_STATE_KEY)
                .await
                .unwrap()
                .unwrap();
            let snapshot: Snapshot = serde_json::from_str(&saved.value).unwrap();
            assert!(snapshot.controller.unwrap().position.is_some());
            assert!(snapshot.seats[&Seat::new("w1").unwrap()].owner_alerted);
            script.scan(65).await.unwrap();
            assert_eq!(script.notes().await.len(), 1);
        }

        #[tokio::test]
        async fn superseded_scan_cannot_post_an_owner_report_for_a_held_seat() {
            let Some(hub) = hub() else { return };
            let script = Script::new(bus(&hub).await);
            script.defer_controller_until_owner_due().await;

            let pause = script
                .bus
                .pause_write_fixture(&script.settings.controller.subject(), 0);
            let older = script.scan(60);
            tokio::pin!(older);
            tokio::select! {
                _ = pause.wait() => {}
                result = &mut older => panic!("publish did not reach the barrier: {result:?}"),
            }
            let mut holds = dispatch_hold::Holds::default();
            holds.add(script.hold(None, &["w1"])).unwrap();
            script.save_holds(&holds).await;
            script.scan(61).await.unwrap();
            pause.wait().await;
            older.await.unwrap();

            assert!(script.notes().await.is_empty());
            assert!(
                hgl_ai_owner::statuses(&script.bus, DateTime::UNIX_EPOCH, 10)
                    .await
                    .unwrap()
                    .is_empty(),
                "a superseded scan posted an owner report for the held seat"
            );
        }

        #[tokio::test]
        async fn closing_a_position_fences_the_old_owner_report_before_the_hold_is_saved() {
            let Some(hub) = hub() else { return };
            let script = Script::new(bus(&hub).await);
            let bus = &script.bus;
            script.defer_controller_until_owner_due().await;

            let publish = bus.pause_write_fixture(&script.settings.controller.subject(), 0);
            let older = script.scan(60);
            tokio::pin!(older);
            tokio::select! {
                _ = publish.wait() => {}
                result = &mut older => panic!("publish did not reach the barrier: {result:?}"),
            }
            let (_, reserved_sequence) = bus.notes_tail().await.unwrap();
            let mut holds = dispatch_hold::Holds::default();
            holds.add(script.hold(None, &["w1"])).unwrap();
            script.save_holds(&holds).await;

            // The first write claims the revision. Pause the subsequent hold-aware save.
            let save = bus.pause_write_fixture(DISPATCH_IDLE_STATE_KEY, 1);
            let newer = script.scan(61);
            tokio::pin!(newer);
            tokio::select! {
                _ = save.wait() => {}
                result = &mut newer => panic!("hold-aware save did not reach the barrier: {result:?}"),
            }
            assert!(bus.notes_tail().await.unwrap().1 > reserved_sequence);
            let (_, older_result) = tokio::join!(publish.wait(), &mut older);
            older_result.unwrap();
            let (_, newer_result) = tokio::join!(save.wait(), &mut newer);
            newer_result.unwrap();

            let reports = hgl_ai_owner::statuses(bus, DateTime::UNIX_EPOCH, 10)
                .await
                .unwrap();
            let saved = bus
                .state_get(DISPATCH_IDLE_STATE_KEY)
                .await
                .unwrap()
                .unwrap();
            let snapshot: Snapshot = serde_json::from_str(&saved.value).unwrap();
            assert_eq!(
                (reports.len(), snapshot.seats.len()),
                (0, 0),
                "the older scan must skip the owner report and leave the hold-aware snapshot current"
            );
            assert!(script.notes().await.is_empty());
            assert!(snapshot.controller.is_none());
        }

        #[tokio::test]
        async fn recovers_a_published_batch_without_attempting_another_publish() {
            let Some(hub) = hub() else { return };
            let script = Script::new(bus(&hub).await);
            script.qualify().await;
            // Cancel after the publish is acknowledged and before its delivery CAS.
            {
                let pause = script.bus.pause_write_fixture(DISPATCH_IDLE_STATE_KEY, 2);
                let interrupted = script.scan(30);
                tokio::pin!(interrupted);
                tokio::select! {
                    _ = pause.wait() => {}
                    result = &mut interrupted => panic!("delivery CAS did not reach the barrier: {result:?}"),
                }
            }
            assert_eq!(script.notes().await.len(), 1);
            let unexpected = script
                .bus
                .pause_write_fixture(&script.settings.controller.subject(), 0);
            tokio::select! {
                result = script.scan(35) => result.unwrap(),
                _ = unexpected.wait() => panic!("recovery attempted to publish again"),
            }
            let saved = script
                .bus
                .state_get(DISPATCH_IDLE_STATE_KEY)
                .await
                .unwrap()
                .unwrap();
            // Read the fields an older coordinator needs with a schema that requires the flag.
            #[derive(Deserialize)]
            struct LegacySnapshot {
                seats: BTreeMap<Seat, LegacyIdle>,
            }
            #[derive(Deserialize)]
            struct LegacyIdle {
                controller_alerted: bool,
            }
            let old: LegacySnapshot = serde_json::from_str(&saved.value).unwrap();
            assert_eq!(old.seats.len(), 2);
            assert!(old.seats.values().all(|idle| idle.controller_alerted));
        }

        #[tokio::test]
        async fn unreadable_holds_break_the_observed_idle_period() {
            let Some(hub) = hub() else { return };
            let script = Script::new(bus(&hub).await);
            script.qualify().await;
            script
                .bus
                .state_put(dispatch_hold::KEY, "bad")
                .await
                .unwrap();
            assert!(script.scan(30).await.is_err());
            let saved = script
                .bus
                .state_get(DISPATCH_IDLE_STATE_KEY)
                .await
                .unwrap()
                .unwrap();
            let snapshot: Snapshot = serde_json::from_str(&saved.value).unwrap();
            assert!(snapshot.seats.is_empty());
            assert!(snapshot.controller.is_none());
            script.save_holds(&dispatch_hold::Holds::default()).await;
            script.scan(35).await.unwrap();
            assert!(script.notes().await.is_empty());
        }
    }
}
