//! What a unit says of itself on the hub: that it is up, and its health.
use super::{Process, json};
use anyhow::Result;
use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::{Answer, Draft, EventStep, Hub, Level, Place, Reply, Time, Up};
use serde::Deserialize;
use std::sync::Arc;
use std::time::Duration;

/// `health.v1`, as far as the pair needs it.
#[derive(Clone, Debug, Deserialize)]
pub(super) struct Said {
    pub(super) id: Option<String>,
    pub(super) running_commit: Option<String>,
    checks: Vec<SaidCheck>,
}

/// The kit's `Check` needs a detail, and the contract does not.
#[derive(Clone, Debug, Deserialize)]
struct SaidCheck {
    name: String,
    level: Level,
    #[serde(default)]
    detail: String,
}

impl Said {
    /// The first check that fails.
    pub(super) fn failing(&self) -> Option<String> {
        let failing = self.checks.iter().find(|c| c.level == Level::Fail);
        failing.map(|check| format!("its check {} fails: {}", check.name, check.detail))
    }
}

/// Of one unit on this host.
#[async_trait::async_trait]
pub(super) trait Evidence: Send + Sync {
    fn now(&self) -> Time;
    /// The last event that the hub has.
    async fn tail(&self) -> Result<Place>;
    /// The `up` of this process after `since`, which moves to the last event that was read.
    async fn up(&self, since: &mut Place, of: Process) -> Result<Option<Up>>;
    /// The answer of whichever process of the unit takes the request. None: none in time,
    /// which is `most` or the time for one answer, if that is shorter.
    async fn health(&self, most: Duration) -> Result<Option<Said>>;
}

pub(super) struct HubEvidence {
    hub: Arc<dyn Hub>,
    unit: String,
    host: String,
    ask: Duration,
}

impl HubEvidence {
    pub(super) fn new(hub: Arc<dyn Hub>, unit: &str, host: &str, ask: Duration) -> Self {
        Self {
            hub,
            unit: unit.into(),
            host: host.into(),
            ask,
        }
    }

    /// The ID can be of a process of another boot, so the start counts too. The stamp has
    /// whole seconds.
    fn is_of(&self, up: &Up, process: Process) -> bool {
        let started = parse_stamp(&up.started_at);
        up.host.as_deref() == Some(&self.host)
            && up.pid == process.pid
            && started.is_some_and(|at| at.timestamp() >= process.began.timestamp())
    }
}

#[async_trait::async_trait]
impl Evidence for HubEvidence {
    fn now(&self) -> Time {
        self.hub.clock().now()
    }

    async fn tail(&self) -> Result<Place> {
        Ok(self.hub.events_tail().await?)
    }

    async fn up(&self, since: &mut Place, of: Process) -> Result<Option<Up>> {
        let filters = [format!("evt.{}.up", self.unit)];
        let tail = self.hub.events_tail().await?;
        loop {
            let step = self.hub.event_next(&filters, since, &tail).await?;
            let Some(place) = step.place() else {
                return Ok(None);
            };
            *since = place.clone();
            if let EventStep::Event(event) = step
                && let Ok(up) = serde_json::from_value::<Up>(event.body.clone())
                && self.is_of(&up, of)
            {
                return Ok(Some(up));
            }
        }
    }

    async fn health(&self, most: Duration) -> Result<Option<Said>> {
        let request = Draft::new(format!("req.{}.health", self.unit), json!({})).host(&self.host);
        let until = self.now() + self.ask.min(most);
        let Answer::Reply(reply) = self.hub.request(request, until).await? else {
            return Ok(None);
        };
        let value = Reply::of(&reply.body).and_then(|(_, reply)| reply.value);
        let said = value.and_then(|value| serde_json::from_value(value).ok());
        if said.is_none() {
            tracing::warn!(unit = %self.unit, "an answer that is no health.v1");
        }
        Ok(said)
    }
}

#[cfg(test)]
#[path = "evidence_tests.rs"]
mod tests;
