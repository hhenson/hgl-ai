//! Detect an installed service's unsettled event backlog using the broker's ack floor.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_kit::Hub;
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_kit::hub::nats::consumer_name;
use hgl_ai_kit::hub::{EVENTS, ReaderState};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::schema;
use crate::stall::{Stall, limit_secs};

pub(crate) const DEPLOY_PREFIX: &str = "doc.deploy.host.";
/// Expected placements, keyed by host, then unit, with the hub identity as the value.
pub type Placements = BTreeMap<String, BTreeMap<String, String>>;

pub(crate) const MISSING_PLACEMENTS: &str =
    "reader_stopped is enabled but watcher.placements has no readers";

pub(crate) fn placements_missing(placements: &Placements) -> bool {
    placements.values().all(BTreeMap::is_empty)
}

#[derive(Debug, Default)]
pub struct Observations {
    states: BTreeMap<String, (String, ReaderState)>,
    unknown: BTreeSet<String>,
}

impl Observations {
    pub(crate) fn incomplete(&self) -> Option<String> {
        (!self.unknown.is_empty()).then(|| {
            let readers = self.unknown.iter().cloned().collect::<Vec<_>>().join(", ");
            format!("could not observe EVT readers: {readers}")
        })
    }

    pub(crate) fn reconciles(&self, key: &str) -> bool {
        !key.strip_prefix("reader_stopped:EVT:")
            .and_then(|tail| tail.split_once(':'))
            .is_some_and(|(reader, _)| self.unknown.contains(reader))
    }
}

pub type Waits = BTreeMap<String, Wait>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wait {
    created: DateTime<Utc>,
    settled: u64,
    since: DateTime<Utc>,
}

pub(crate) async fn read(hub: &dyn Hub, placements: &Placements) -> Observations {
    let mut observed = Observations::default();
    let mut installed = BTreeMap::new();
    for (host, units) in placements {
        let key = format!("{DEPLOY_PREFIX}{host}");
        let units_on_host = match hub.doc_get(&key).await {
            Ok(Some(doc)) if schema::accepts("doc.deploy.host.v1", &doc.value) => doc.value,
            result => {
                tracing::warn!(%key, error = ?result.err(), "deployment report unavailable or invalid");
                observed.unknown.extend(
                    units
                        .iter()
                        .map(|(unit, identity)| consumer_name(identity, unit)),
                );
                continue;
            }
        };
        for (unit, identity) in units {
            if units_on_host["units"][unit]["installed"].is_string() {
                installed.insert(consumer_name(identity, unit), (unit, identity));
            }
        }
    }
    for (reader, (unit, identity)) in installed {
        match hub.reader_state(identity, unit, EVENTS).await {
            Ok(state) => {
                observed.unknown.remove(&reader);
                if let Some(state) = state {
                    observed.states.insert(reader, (unit.clone(), state));
                }
            }
            Err(error) => {
                tracing::warn!(%reader, %error, "event reader observation failed");
                observed.unknown.insert(reader);
            }
        }
    }
    observed
}

pub(crate) fn evaluate(
    observations: &Observations,
    waits: &mut Waits,
    limit: Option<TimeDelta>,
    now: DateTime<Utc>,
) -> Vec<Stall> {
    let Some(limit) = limit else {
        waits.clear();
        return Vec::new();
    };
    waits.retain(|reader, _| {
        observations.unknown.contains(reader)
            || observations
                .states
                .get(reader)
                .is_some_and(|(_, r)| r.waiting > 0)
    });

    let mut stalls = Vec::new();
    for (reader, (service, state)) in observations
        .states
        .iter()
        .filter(|(_, (_, r))| r.waiting > 0)
    {
        let next = Wait {
            created: state.created,
            settled: state.settled,
            since: now,
        };
        let wait = waits.entry(reader.clone()).or_insert_with(|| next.clone());
        if wait.created != next.created || wait.settled != next.settled {
            *wait = next;
        }
        if now - wait.since < limit {
            continue;
        }

        let since = utc_stamp(wait.since);
        let waiting = state.waiting;
        stalls.push(Stall::simple(
            format!(
                "reader_stopped:{EVENTS}:{reader}:{}:{}:{}",
                wait.created.to_rfc3339(),
                wait.settled,
                wait.since.to_rfc3339(),
            ),
            None,
            json!({
                "kind": "reader_stopped",
                "service": service,
                "stream": EVENTS,
                "reader": reader,
                "waiting": waiting,
                "since": since,
                "limit": limit_secs("reader_stopped", limit),
            }),
            format!("{service} has {waiting} events waiting since {since}"),
        ));
    }
    stalls
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ledger, ledger::Ledger, service};
    use hgl_ai_kit::clock::parse_stamp;
    use hgl_ai_kit::hub::memory::MemoryHub;
    use hgl_ai_kit::{Clock, Draft, Handled};
    use std::sync::Arc;

    #[tokio::test]
    async fn ticks_report_expected_host_readers_once_despite_observation_errors() {
        let (bus, clock) = MemoryHub::scripted();
        clock.set(parse_stamp("20261229T022200Z").unwrap());
        let watcher = Arc::new(bus.connect("watcher"));
        let scheduler = bus.connect("scheduler");
        let deploy = bus.connect("deploy");
        let filters = ["evt.watcher.stall".to_owned()];
        for host in ["host-a", "host-b", "retired"] {
            let reader = bus
                .connect(&format!("builder.{host}"))
                .consume("builder", &filters)
                .await
                .unwrap();
            drop(reader);
            deploy
                .doc_create(
                    &format!("doc.deploy.host.{host}"),
                    json!({
                        "running_version": "1",
                        "updated_at": "20261229T022200Z",
                        "units": { "builder": {
                            "installed": "a".repeat(40),
                            "last_round": "20261229T022200Z",
                            "state": "idle",
                            "failed": {},
                            "seconds": {},
                            "since_us": 0
                        } }
                    }),
                )
                .await
                .unwrap();
        }
        let rules = bus.connect("rules");
        let mut body = json!({
            "stall_limits": {"reader_stopped": "3m"},
            "watcher": {"placements": {
                "host-a": {"builder": "builder.host-a"},
                "host-b": {"builder": "builder.host-b"}
            }}
        });
        let revision = rules
            .doc_create(crate::rules::RULES_KEY, body.clone())
            .await
            .unwrap();
        let mut running = service::start(watcher.clone()).await.unwrap();
        for n in 1..=5 {
            if n == 5 {
                body.as_object_mut().unwrap().remove("watcher");
                rules
                    .doc_update(crate::rules::RULES_KEY, body.clone(), revision)
                    .await
                    .unwrap();
            }
            match n {
                2 => clock.advance(TimeDelta::seconds(179)),
                3 | 4 => clock.advance(TimeDelta::seconds(1)),
                _ => (),
            }
            if n <= 2 {
                watcher
                    .publish(Draft::new("evt.watcher.stall", json!({})).id(format!("backlog-{n}")))
                    .await
                    .unwrap();
            }
            if n == 2 || n == 4 {
                bus.cut("reader:EVT/builder+host-a~builder", 0);
            }
            if n == 4 {
                let key = "doc.deploy.host.host-b";
                let previous = deploy.doc_get(key).await.unwrap().unwrap();
                deploy
                    .doc_update(key, json!({}), previous.revision)
                    .await
                    .unwrap();
            }
            let id = format!("reader-tick-{n}");
            scheduler
                .publish(
                    Draft::new(
                        service::TICK_KIND,
                        json!({
                            "schedule": "watch",
                            "seq": n,
                            "due": utc_stamp(clock.now()),
                            "not_after": utc_stamp(clock.now() + TimeDelta::minutes(5)),
                        }),
                    )
                    .id(&id),
                )
                .await
                .unwrap();
            let snapshot = running
                .wait(|s| s.stuck.is_some() || s.handled.iter().any(|(_, done, _)| *done == id))
                .await;
            assert!(
                snapshot
                    .handled
                    .iter()
                    .any(|(_, done, result)| *done == id && *result == Handled::Done)
            );
            let events: Vec<_> = bus
                .stored()
                .iter()
                .filter(|m| m.subject == "evt.watcher.stall")
                .map(|m| m.decode().unwrap())
                .filter(|m| m.body["kind"] == "reader_stopped")
                .collect();
            if n < 3 {
                assert!(events.is_empty());
            } else {
                assert_eq!(events.len(), 2);
                assert!(events.iter().all(|m| m.env.v == 10));
                assert!(
                    events
                        .iter()
                        .all(|m| m.body["waiting"] == 2 && m.body["since"] == "20261229T022200Z")
                );
                let names: BTreeSet<_> = events
                    .iter()
                    .map(|m| m.body["reader"].as_str().unwrap())
                    .collect();
                assert_eq!(
                    names,
                    BTreeSet::from(["builder+host-a~builder", "builder+host-b~builder"])
                );
            }
            let (saved, _) = ledger::load(watcher.as_ref()).await.unwrap();
            assert_eq!(saved.readers.len(), if n == 5 { 0 } else { 2 });
            assert_eq!(saved.active.len(), if (3..=4).contains(&n) { 2 } else { 0 });
        }
        running.stop().await.unwrap();
    }

    #[test]
    fn backlog_ages_until_progress_drain_removal_or_recreation() {
        let start = parse_stamp("20261229T022200Z").unwrap();
        let at = |secs| start + TimeDelta::seconds(secs);
        let limit = Some(TimeDelta::minutes(3));
        let mut ledger = Ledger::default();
        let mut observed = Observations::default();
        observed.states.insert(
            "state~state".into(),
            (
                "state".into(),
                ReaderState {
                    created: at(-60),
                    settled: 42,
                    waiting: 11,
                },
            ),
        );
        assert!(evaluate(&observed, &mut ledger.readers, limit, start).is_empty());
        observed.states.get_mut("state~state").unwrap().1.waiting = 12;
        assert!(evaluate(&observed, &mut ledger.readers, limit, at(179)).is_empty());
        let stalls = evaluate(&observed, &mut ledger.readers, limit, at(180));
        assert_eq!(stalls.len(), 1);
        let body = &stalls[0].body;
        assert_eq!(body["service"], "state");
        assert_eq!(body["reader"], "state~state");
        assert_eq!(body["waiting"], 12);
        assert_eq!(body["since"], "20261229T022200Z");
        assert!(crate::schema::accepts(crate::stall::CONTRACT, body));
        assert!(ledger.reconcile_scoped(&stalls, at(180), |_| true));
        let stalls = evaluate(&observed, &mut ledger.readers, limit, at(181));
        assert!(!ledger.reconcile_scoped(&stalls, at(181), |_| true));

        observed.states.get_mut("state~state").unwrap().1.settled += 1;
        let stalls = evaluate(&observed, &mut ledger.readers, limit, at(182));
        assert!(stalls.is_empty());
        assert!(ledger.reconcile_scoped(&stalls, at(182), |_| true));

        observed.states.get_mut("state~state").unwrap().1.created = at(362);
        assert!(evaluate(&observed, &mut ledger.readers, limit, at(362)).is_empty());
        observed.states.get_mut("state~state").unwrap().1.waiting = 0;
        assert!(evaluate(&observed, &mut ledger.readers, limit, at(542)).is_empty());
        assert!(ledger.readers.is_empty());

        observed.states.get_mut("state~state").unwrap().1.waiting = 1;
        assert!(evaluate(&observed, &mut ledger.readers, limit, at(543)).is_empty());
        observed.states.clear();
        assert!(evaluate(&observed, &mut ledger.readers, limit, at(723)).is_empty());
        assert!(ledger.readers.is_empty());
    }
}
