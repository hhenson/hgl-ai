//! Detect an installed service's unsettled event backlog using the broker's ack floor.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeDelta, Utc};
use hgl_ai_kit::clock::utc_stamp;
use hgl_ai_kit::hub::nats::consumer_name;
use hgl_ai_kit::hub::{EVENTS, ReaderState};
use hgl_ai_kit::{Hub, HubError};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::service::read_prefixed;
use crate::stall::{Stall, limit_secs};

pub(crate) const DEPLOY_PREFIX: &str = "doc.deploy.host.";
pub type Observations = BTreeMap<String, ReaderState>;
pub type Waits = BTreeMap<String, Wait>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Wait {
    created: DateTime<Utc>,
    settled: u64,
    since: DateTime<Utc>,
}

pub(crate) async fn read(hub: &dyn Hub) -> Result<Observations, HubError> {
    let hosts = read_prefixed(hub, DEPLOY_PREFIX, "doc.deploy.host.v1").await?;
    let mut expected = BTreeSet::new();
    for host in &hosts {
        if let Some(units) = host["units"].as_object() {
            expected.extend(
                units
                    .iter()
                    .filter_map(|(service, record)| record["installed"].as_str().map(|_| service)),
            );
        }
    }

    let mut observations = Observations::new();
    for service in expected {
        // Service::consume uses the unit name as its durable name.
        if let Some(state) = hub.reader_state(service, service, EVENTS).await? {
            observations.insert(service.clone(), state);
        }
    }
    Ok(observations)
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
    waits.retain(|service, _| observations.get(service).is_some_and(|r| r.waiting > 0));

    let mut stalls = Vec::new();
    for (service, state) in observations.iter().filter(|(_, r)| r.waiting > 0) {
        let next = Wait {
            created: state.created,
            settled: state.settled,
            since: now,
        };
        let wait = waits.entry(service.clone()).or_insert_with(|| next.clone());
        if wait.created != next.created || wait.settled != next.settled {
            *wait = next;
        }
        if now - wait.since < limit {
            continue;
        }

        let since = utc_stamp(wait.since);
        let reader = consumer_name(service, service);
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
    use crate::ledger::{self, Ledger};
    use futures::StreamExt;
    use hgl_ai_kit::clock::parse_stamp;
    use hgl_ai_kit::hub::memory::MemoryHub;
    use hgl_ai_kit::{Clock, Draft};

    #[tokio::test]
    async fn installed_services_are_observed_even_without_a_running_service() {
        let (bus, clock) = MemoryHub::scripted();
        clock.set(parse_stamp("20261229T022200Z").unwrap());
        let watcher = bus.connect("watcher");
        let filters = ["evt.watcher.stall".to_owned()];
        for service in ["state", "notifier"] {
            let reader = bus
                .connect(service)
                .consume(service, &filters)
                .await
                .unwrap();
            drop(reader);
        }
        watcher
            .publish(
                Draft::new("evt.watcher.stall", json!({}))
                    .v(2)
                    .id("backlog"),
            )
            .await
            .unwrap();
        let installed = json!({
            "running_version": "1",
            "updated_at": "20261229T022200Z",
            "units": { "state": {
                "installed": "a".repeat(40),
                "last_round": "20261229T022200Z",
                "state": "idle",
                "failed": {},
                "seconds": {},
                "since_us": 0
            } }
        });
        bus.connect("deploy")
            .doc_create("doc.deploy.host.host-a", installed)
            .await
            .unwrap();

        let observed = read(&watcher).await.unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed["state"].waiting, 1);
        let retired = watcher
            .reader_state("notifier", "notifier", EVENTS)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(retired.waiting, 1);

        let mut events = bus
            .connect("state")
            .consume("check", &filters)
            .await
            .unwrap();
        let delivery = events.next().await.unwrap().unwrap();
        assert_eq!(delivery.message.as_ref().unwrap().env.id, "backlog");
        delivery.ack().await.unwrap();

        let (mut ledger, revision) = ledger::load(&watcher).await.unwrap();
        let limit = Some(TimeDelta::minutes(3));
        assert!(evaluate(&observed, &mut ledger.readers, limit, clock.now()).is_empty());
        clock.advance(TimeDelta::minutes(3));
        let stalls = evaluate(&observed, &mut ledger.readers, limit, clock.now());
        assert_eq!(
            ledger::publish_stalls(&watcher, &mut ledger, revision, &stalls, clock.now(), true)
                .await
                .unwrap(),
            1
        );
        let delivery = events.next().await.unwrap().unwrap();
        let message = delivery.message.as_ref().unwrap();
        assert_eq!(message.env.v, 4);
        assert_eq!(message.body["service"], "state");
        delivery.ack().await.unwrap();
    }

    #[test]
    fn backlog_ages_until_progress_drain_removal_or_recreation() {
        let start = parse_stamp("20261229T022200Z").unwrap();
        let at = |secs| start + TimeDelta::seconds(secs);
        let limit = Some(TimeDelta::minutes(3));
        let mut ledger = Ledger::default();
        let mut observed = Observations::from([(
            "state".into(),
            ReaderState {
                created: at(-60),
                settled: 42,
                waiting: 11,
            },
        )]);
        assert!(evaluate(&observed, &mut ledger.readers, limit, start).is_empty());
        observed.get_mut("state").unwrap().waiting = 12;
        assert!(evaluate(&observed, &mut ledger.readers, limit, at(179)).is_empty());
        let stalls = evaluate(&observed, &mut ledger.readers, limit, at(180));
        assert_eq!(stalls.len(), 1);
        let body = &stalls[0].body;
        assert_eq!(body["service"], "state");
        assert_eq!(body["reader"], "state~state");
        assert_eq!(body["waiting"], 12);
        assert_eq!(body["since"], "20261229T022200Z");
        assert!(crate::schema::accepts("evt.watcher.stall.v4", body));
        assert!(ledger.reconcile(&stalls, at(180)));
        let stalls = evaluate(&observed, &mut ledger.readers, limit, at(181));
        assert!(!ledger.reconcile(&stalls, at(181)));

        observed.get_mut("state").unwrap().settled += 1;
        let stalls = evaluate(&observed, &mut ledger.readers, limit, at(182));
        assert!(stalls.is_empty());
        assert!(ledger.reconcile(&stalls, at(182)));

        observed.get_mut("state").unwrap().created = at(362);
        assert!(evaluate(&observed, &mut ledger.readers, limit, at(362)).is_empty());
        observed.get_mut("state").unwrap().waiting = 0;
        assert!(evaluate(&observed, &mut ledger.readers, limit, at(542)).is_empty());
        assert!(ledger.readers.is_empty());

        observed.get_mut("state").unwrap().waiting = 1;
        assert!(evaluate(&observed, &mut ledger.readers, limit, at(543)).is_empty());
        observed.clear();
        assert!(evaluate(&observed, &mut ledger.readers, limit, at(723)).is_empty());
        assert!(ledger.readers.is_empty());
    }
}
