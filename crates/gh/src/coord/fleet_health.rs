//! Deliver fleet-health faults to the controller from `fleet-health` ticks (hgl-ai#1423).
//!
//! Each fresh tick runs the shared read-only evaluator (`hgl_ai_build_client::fleet_health`) and
//! compares the findings, by incident key, with the faults `HGL_STATE/coord.fleet-health`
//! holds. A key the ledger lacks is a new fault: one priority note to the controller, sent
//! under an id fixed when the fault is recorded, so redelivery and restart never repeat it.
//! A key still present is silent. A provisional claim or a truncated wait keeps
//! an existing queue incident open. An overdue build stays open while that host's
//! build is still running. Other absent keys clear. A failed read changes nothing.
//! A failed send leaves the fault unannounced and the tick is retried.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use chrono::{DateTime, Utc};
use hgl_ai_build_client::fleet_health::{self, Finding};
use hgl_ai_bus::{Bus, TickClock, TickMessage, TickSource, TickSubscriber, UtcClock};
use hgl_ai_config::Fleet;
use hgl_ai_proto::build::BuildStatus;
use hgl_ai_proto::timer::{SCHEDULE_FLEET_HEALTH, SCHEDULE_GATE_SPEED, SCHEDULE_NIGHTLY};
use hgl_ai_proto::{Kind, Note, parse_stamp, utc_stamp};
use serde::{Deserialize, Serialize};

use crate::{Error, Result, Settings, invalid};

/// `HGL_STATE` key of the faults already seen.
pub const KEY_FLEET_HEALTH: &str = "coord.fleet-health";
pub(crate) const KEY_OVERDUE: &str = "coord.fleet-health-overdue";
const RETRY: Duration = Duration::from_secs(5);
const WAIT: Duration = Duration::from_secs(30);

/// The faults the controller has been told of, or is about to be.
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Ledger {
    #[serde(default)]
    nightly_through: i64,
    /// Makes each fault's note id unique, even after the ledger is lost.
    next: u64,
    active: BTreeMap<String, Fault>,
}

impl Ledger {
    /// Before additional repositories, nightly keys were due:platform:class.
    /// Move the whole fault so even a pending send retains its deduplication ID.
    fn migrate_nightly_keys(&mut self) -> bool {
        let mut renamed = Vec::new();
        self.active.retain(|key, fault| {
            if let Some(slot) = key.strip_prefix("nightly:")
                && slot.matches(':').count() == 2
            {
                let repo = crate::tier::LANDING_REPO;
                renamed.push((format!("nightly:{repo}:{slot}"), fault.clone()));
                return false;
            }
            true
        });
        let changed = !renamed.is_empty();
        self.active.extend(renamed);
        changed
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fault {
    /// The note's id, fixed when the fault is first seen.
    note_id: String,
    since: String,
    /// The controller has been notified of this incident.
    notified: bool,
}

/// Old coordinators can drop an overdue entry from the shared ledger under
/// their longer timeout. Keep the original alert here until the build settles.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct OverdueLedger {
    next: u64,
    active: BTreeMap<String, OverdueIncident>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct OverdueIncident {
    fault: Fault,
    elapsed_secs: u64,
    timeout_secs: u64,
    /// If a deployed publisher reserved another ID, both publishers use it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    delivery_id: Option<String>,
}

impl OverdueIncident {
    fn shared_fault(&self) -> Fault {
        let mut fault = self.fault.clone();
        if let Some(id) = &self.delivery_id {
            fault.note_id.clone_from(id);
        }
        fault
    }

    fn finding(&self, key: &str) -> Option<Finding> {
        let (host, build_id) = key.strip_prefix("overdue-build:")?.rsplit_once(':')?;
        Some(Finding::OverdueBuild {
            builder: host.to_owned(),
            build_id: build_id.to_owned(),
            elapsed_secs: self.elapsed_secs,
            timeout_secs: self.timeout_secs,
        })
    }
}

#[derive(Default)]
struct Observations {
    findings: Vec<Finding>,
    keep_active: BTreeSet<String>,
    shared_overdue: BTreeMap<String, OverdueIncident>,
}

/// What a round needs of the hub, so scripted ticks and fixtures run without one.
#[allow(async_fn_in_trait)]
trait Hub {
    async fn nightlies(&self, _now: i64, through: i64, _out: &mut Vec<Finding>) -> Result<i64> {
        Ok(through)
    }
    /// Current findings and keys of existing incidents that may still be active.
    async fn findings(
        &self,
        now: DateTime<Utc>,
        ledger: &Ledger,
        overdue: &OverdueLedger,
    ) -> Result<Observations>;
    /// The ledger and its revision (0: none yet).
    async fn load(&self) -> Result<(Ledger, u64)>;
    /// Replace the ledger at `revision`; returns the new revision.
    async fn save(&self, ledger: &Ledger, revision: u64) -> Result<u64>;
    async fn load_overdue(&self) -> Result<(OverdueLedger, u64)>;
    async fn save_overdue(&self, ledger: &OverdueLedger, revision: u64) -> Result<u64>;
    /// The controller already holds the note with this id.
    async fn sent(&self, note_id: &str) -> Result<bool>;
    async fn send(&self, note_id: &str, finding: &Finding, since: &str) -> Result<()>;
}

pub(crate) struct BusHub<'a> {
    pub(crate) bus: &'a Bus,
    pub(crate) settings: &'a Settings,
    pub(crate) fleet: &'a Fleet,
    pub(crate) turn_timeout: Duration,
}

impl Hub for BusHub<'_> {
    async fn nightlies(&self, now: i64, through: i64, out: &mut Vec<Finding>) -> Result<i64> {
        super::nightly::health(self.bus, self.settings, now, through, out).await
    }

    async fn findings(
        &self,
        now: DateTime<Utc>,
        ledger: &Ledger,
        overdue: &OverdueLedger,
    ) -> Result<Observations> {
        let report_fleet =
            !self.fleet.bridge_hosts.is_empty() || self.fleet.foreground_recipe_alerts;
        // With neither opt-in, keep the deployed nightly-only behavior.
        // A rollback still needs to recover or settle previously admitted builds.
        if !report_fleet
            && overdue.active.is_empty()
            && !ledger
                .active
                .keys()
                .any(|key| key.starts_with("overdue-build:"))
        {
            return Ok(Observations::default());
        }
        let snapshot = if self.fleet.foreground_recipe_alerts {
            fleet_health::read(self.bus, now).await
        } else {
            fleet_health::read_without_recipe_timeouts(self.bus, now).await
        }
        .map_err(|e| invalid(format!("reading fleet health: {e}")))?;
        let mut observations = Observations::default();
        if report_fleet {
            observations.findings =
                fleet_health::evaluate(self.fleet, self.turn_timeout, &snapshot, now);
            // Running precedes the second gate check. A claim can roll back
            // while we confirm another job. Wait for step evidence before
            // clearing its queue incident, without raising a new one.
            // Losing the start of a live wait to history trimming also cannot
            // prove that an already reported wait ended.
            observations.keep_active.extend(
                snapshot
                    .runs
                    .iter()
                    .filter(|r| r.status == BuildStatus::Running && r.steps.is_empty())
                    .map(|r| &r.id)
                    .chain(&snapshot.truncated_waits)
                    .map(|id| format!("queued-build:{id}")),
            );
        }
        // Losing a pinned recipe can raise the threshold while the same build
        // is still running. Keep its existing incident until the run settles.
        for run in snapshot
            .runs
            .iter()
            .filter(|r| r.status == BuildStatus::Running)
        {
            let key = Finding::overdue_build_key(&run.host, &run.id);
            observations.keep_active.insert(key.clone());
            if let Some(fault) = ledger.active.get(&key)
                && let Some(since) = parse_stamp(&fault.since)
                && let Some(started) = parse_stamp(&run.started_at)
                && let Ok(elapsed) = (since - started).to_std()
            {
                observations.shared_overdue.insert(
                    key,
                    OverdueIncident {
                        fault: fault.clone(),
                        elapsed_secs: elapsed.as_secs(),
                        timeout_secs: self.turn_timeout.as_secs(),
                        delivery_id: None,
                    },
                );
            }
        }
        Ok(observations)
    }

    async fn load(&self) -> Result<(Ledger, u64)> {
        let (entry, revision) = self.bus.state_last(KEY_FLEET_HEALTH).await?;
        let ledger = entry
            .map(|e| {
                serde_json::from_str(&e.value).map_err(|_| invalid("invalid fleet-health ledger"))
            })
            .transpose()?
            .unwrap_or_default();
        Ok((ledger, revision))
    }

    async fn save(&self, ledger: &Ledger, revision: u64) -> Result<u64> {
        let value = serde_json::to_string(ledger).expect("fleet-health ledger encodes");
        // Revision 0 creates the key and fails if another instance wrote first.
        Ok(self
            .bus
            .state_replace(KEY_FLEET_HEALTH, &value, revision)
            .await?)
    }

    async fn load_overdue(&self) -> Result<(OverdueLedger, u64)> {
        let (entry, revision) = self.bus.state_last(KEY_OVERDUE).await?;
        let ledger = entry
            .map(|e| {
                serde_json::from_str(&e.value).map_err(|_| invalid("invalid overdue-build ledger"))
            })
            .transpose()?
            .unwrap_or_default();
        Ok((ledger, revision))
    }

    async fn save_overdue(&self, ledger: &OverdueLedger, revision: u64) -> Result<u64> {
        let value = serde_json::to_string(ledger).expect("overdue-build ledger encodes");
        Ok(self
            .bus
            .state_replace(KEY_OVERDUE, &value, revision)
            .await?)
    }

    async fn sent(&self, note_id: &str) -> Result<bool> {
        // The hub's duplicate window runs on its own clock, so a retry looks for the note.
        Ok(self
            .bus
            .retained_note(Some(&self.settings.controller), 1, note_id)
            .await?
            .is_some())
    }

    async fn send(&self, note_id: &str, finding: &Finding, since: &str) -> Result<()> {
        let note = Note::new(
            self.settings.coord_seat.clone(),
            self.settings.controller.clone(),
            Kind::Note,
            body(finding, since),
        );
        self.bus.send_with_id(&note, note_id).await?;
        Ok(())
    }
}

/// The controller's note: the fault, its evidence and when it was first seen.
fn body(finding: &Finding, since: &str) -> String {
    if matches!(finding, Finding::Nightly { .. }) {
        return format!(
            "[coord] Priority: fleet-health fault: {finding}\n\nFirst seen {since}. Route missing runs and builder faults to the operator. Triage test failures and hold affected PRs for confirmed serious regressions."
        );
    }
    format!(
        "[coord] Priority: fleet-health fault: {finding}\n\n\
         First seen {since}. Not repeated while it lasts; a new note follows only if it clears \
         and returns. `hgl-ai fleet health` shows every current fault."
    )
}

/// One tick's comparison of the findings with the ledger.
async fn round<H: Hub>(hub: &H, now: DateTime<Utc>) -> Result<()> {
    let (mut ledger, mut revision) = hub.load().await?;
    let (mut overdue, mut overdue_revision) = hub.load_overdue().await?;
    let saved_overdue = overdue.clone();
    let Observations {
        mut findings,
        keep_active,
        shared_overdue,
    } = hub.findings(now, &ledger, &overdue).await?;
    let through = hub
        .nightlies(now.timestamp(), ledger.nightly_through, &mut findings)
        .await?;
    let mut current = BTreeMap::new();
    for finding in &findings {
        current.entry(finding.incident_key()).or_insert(finding);
    }
    let since = utc_stamp(now);
    let migrated = ledger.migrate_nightly_keys();
    let before = ledger.active.len();
    ledger
        .active
        .retain(|key, _| current.contains_key(key) || keep_active.contains(key));
    let mut changed = migrated || ledger.active.len() != before;
    overdue.active.retain(|key, _| keep_active.contains(key));
    for (key, incident) in shared_overdue {
        overdue.active.entry(key).or_insert(incident);
    }
    for (key, incident) in &mut overdue.active {
        let shared = ledger.active.get(key);
        if let Some(shared) = shared
            && !incident.fault.notified
        {
            // Reconcile a replacement while the shared ledger still names
            // it. A pending publisher may resume, so retry using its ID.
            if shared.notified {
                incident.fault.notified = true;
            } else {
                let reserved = incident
                    .delivery_id
                    .as_ref()
                    .unwrap_or(&incident.fault.note_id);
                if &shared.note_id != reserved {
                    if hub.sent(&shared.note_id).await? || hub.sent(reserved).await? {
                        incident.fault.notified = true;
                    } else {
                        incident.delivery_id = Some(shared.note_id.clone());
                    }
                }
            }
        }
        let projection = incident.shared_fault();
        if shared != Some(&projection) {
            ledger.active.insert(key.clone(), projection);
            changed = true;
        }
    }
    for (key, finding) in &current {
        if let Finding::OverdueBuild {
            elapsed_secs,
            timeout_secs,
            ..
        } = finding
        {
            if overdue.active.contains_key(key) {
                continue;
            }
            let fault = ledger.active.entry(key.clone()).or_insert_with(|| {
                let note_id = format!("fleet-health-overdue-{since}-{}", overdue.next);
                overdue.next += 1;
                changed = true;
                Fault {
                    note_id,
                    since: since.clone(),
                    notified: false,
                }
            });
            overdue.active.insert(
                key.clone(),
                OverdueIncident {
                    fault: fault.clone(),
                    elapsed_secs: *elapsed_secs,
                    timeout_secs: *timeout_secs,
                    delivery_id: None,
                },
            );
        } else if !ledger.active.contains_key(key) {
            let note_id = format!("fleet-health-{since}-{}", ledger.next);
            ledger.next += 1;
            ledger.active.insert(
                key.clone(),
                Fault {
                    note_id,
                    since: since.clone(),
                    notified: false,
                },
            );
            changed = true;
        }
    }
    // The companion must be durable before projecting the alert into the
    // shared ledger and before publishing. Rollback can erase the projection.
    if overdue != saved_overdue {
        overdue_revision = hub.save_overdue(&overdue, overdue_revision).await?;
    }
    // Record the faults before announcing them: a crash then resends under the same id.
    if changed {
        revision = hub.save(&ledger, revision).await?;
    }
    let mut failure = None;
    let mut delivered = false;
    let mut overdue_delivered = false;
    for (key, fault) in &mut ledger.active {
        if fault.notified {
            continue;
        }
        let original = overdue
            .active
            .get(key)
            .and_then(|incident| incident.finding(key));
        let Some(finding) = original.as_ref().or_else(|| current.get(key).copied()) else {
            // A retained incident can have no current finding to send.
            continue;
        };
        let result = async {
            if !hub.sent(&fault.note_id).await? {
                hub.send(&fault.note_id, finding, &fault.since).await?;
            }
            Ok::<_, Error>(())
        }
        .await;
        match result {
            Ok(()) => {
                fault.notified = true;
                delivered = true;
                if let Some(incident) = overdue.active.get_mut(key) {
                    incident.fault.notified = true;
                    overdue_delivered = true;
                }
            }
            Err(e) => {
                tracing::warn!("fleet-health note for {key}: {e}");
                failure.get_or_insert(e);
            }
        }
    }
    let advanced = failure.is_none() && through > ledger.nightly_through;
    if advanced {
        ledger.nightly_through = through;
    }
    if overdue_delivered {
        hub.save_overdue(&overdue, overdue_revision).await?;
    }
    if delivered || advanced {
        hub.save(&ledger, revision).await?;
    }
    failure.map_or(Ok(()), Err)
}

/// Serve `fleet-health` ticks beside the coordinator's other watches.
pub async fn watch(b: &Bus, s: &Settings, fleet: &Fleet, turn_timeout: Duration) {
    if fleet.bridge_hosts.is_empty() {
        tracing::warn!("missing-bridge detection needs the expected hosts in [fleet.bridge_hosts]");
    }
    let hub = BusHub {
        bus: b,
        settings: s,
        fleet,
        turn_timeout,
    };
    // Independent durables and reconnects keep one unavailable responder from blocking another.
    let serve_ticks = async |schedule| {
        loop {
            let result = match schedule {
                SCHEDULE_NIGHTLY => super::nightly::watch_ticks(b, s).await,
                SCHEDULE_GATE_SPEED => super::gate_speed::serve(b, s).await,
                _ => watch_ticks(b, &hub).await,
            };
            if let Err(e) = result {
                tracing::warn!(schedule, "reading coordinator ticks: {e}");
                tokio::time::sleep(RETRY).await;
            }
        }
    };
    tokio::join!(
        serve_ticks(SCHEDULE_FLEET_HEALTH),
        serve_ticks(SCHEDULE_NIGHTLY),
        serve_ticks(SCHEDULE_GATE_SPEED),
    );
}

async fn watch_ticks(b: &Bus, hub: &BusHub<'_>) -> Result<()> {
    let mut subscriber =
        TickSubscriber::durable(b, SCHEDULE_FLEET_HEALTH, [SCHEDULE_FLEET_HEALTH]).await?;
    serve(&mut subscriber, hub, &UtcClock).await
}

async fn serve<S: TickSource, C: TickClock>(
    subscriber: &mut TickSubscriber<S, C>,
    hub: &impl Hub,
    clock: &impl TickClock,
) -> Result<()> {
    loop {
        let Some(tick) = subscriber.next(WAIT).await? else {
            continue;
        };
        step(&tick, hub, clock).await?;
    }
}

/// Handle one delivered tick: ack when the round finished, retry it when it did not.
async fn step(
    tick: &hgl_ai_bus::TickDelivery<impl TickMessage>,
    hub: &impl Hub,
    clock: &impl TickClock,
) -> Result<()> {
    let now = DateTime::from_timestamp(clock.now_secs(), 0).expect("valid tick clock");
    match round(hub, now).await {
        Ok(()) => tick.ack().await?,
        Err(e) => {
            tracing::warn!("fleet-health round: {e}");
            tick.nak(RETRY).await?;
        }
    }
    Ok(())
}

/// [`step`] on the hub, for the live tests.
#[cfg(all(test, feature = "integration-tests"))]
pub(crate) async fn check_now(hub: &BusHub<'_>, now: i64) -> Result<()> {
    round(hub, DateTime::from_timestamp(now, 0).unwrap()).await
}

#[cfg(all(test, feature = "integration-tests"))]
pub(crate) async fn handle_tick(
    tick: &hgl_ai_bus::TickDelivery<impl TickMessage>,
    hub: &BusHub<'_>,
    clock: &impl TickClock,
) -> Result<()> {
    step(tick, hub, clock).await
}

#[cfg(test)]
mod tests;
