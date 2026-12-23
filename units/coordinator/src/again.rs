//! A land ask that the lander has yet to answer has no event of its own to
//! try it again (#3407). The asks document lists each such task with the time
//! of its next try. The watcher publishes one decision for it at that time,
//! which the coordinator consumes in EVT order and routes the task by. An
//! ask without an answer holds back all others until then, so a lander that
//! is down costs the coordinator one wait for a reply, not one per change.
use crate::Task;
use anyhow::Result;
use futures::StreamExt;
use hgl_ai_kit::{Check, Hub, HubError, Time};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

const ASKS: &str = "doc.coordinator.asks";
pub(crate) const RULE: &str = "land-again";

/// Why a land ask is tried again, and when.
#[derive(Clone, Copy)]
pub(crate) enum Later {
    /// The lander did not answer. No other ask goes out before this time.
    Unanswered(Time),
    /// Another ask had no answer, so this one was not sent.
    Held(Time),
    /// The lander's record has yet to move on.
    Record(Time),
    /// The lander could not take it for a fault of its own.
    Fault(Time),
}

#[derive(Default, PartialEq, Serialize, Deserialize)]
struct Asks {
    /// No ask goes out before this time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    quiet_until: Option<Time>,
    #[serde(default)]
    asks: Vec<Ask>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct Ask {
    #[serde(flatten)]
    task: Task,
    /// The event that left the ask here. It names the one wake.
    trigger: u64,
    since: Time,
    at: Time,
    /// The ask waits for a lander that gave no answer.
    unanswered: bool,
    /// The lander could not take it, twice or more in a row.
    #[serde(default)]
    failing: bool,
}

impl Asks {
    async fn read(hub: &dyn Hub) -> Result<(Self, Option<hgl_ai_kit::Revision>)> {
        Ok(match hub.doc_get(ASKS).await? {
            Some(d) if d.is_deleted() => (Self::default(), Some(d.revision)),
            Some(d) => (serde_json::from_value(d.value)?, Some(d.revision)),
            None => (Self::default(), None),
        })
    }

    fn set(&mut self, task: &Task, trigger: u64, later: Option<Later>, now: Time) {
        let old = self.asks.iter().position(|a| a.task == *task);
        let Some(later) = later else {
            if let Some(i) = old {
                self.asks.remove(i);
            }
            return;
        };
        let mut failing = false;
        let (at, unanswered) = match later {
            Later::Unanswered(at) => {
                self.quiet_until = Some(at);
                (at, true)
            }
            Later::Held(at) => (at, true),
            Later::Record(at) => (at, false),
            // A push that is under way refuses an ask too, but not for long.
            Later::Fault(at) => {
                failing = old.is_some();
                (at, false)
            }
        };
        let since = old.map_or(now, |i| self.asks[i].since);
        let ask = Ask {
            task: task.clone(),
            trigger,
            since,
            at,
            unanswered,
            failing,
        };
        match old {
            Some(i) => self.asks[i] = ask,
            None => self.asks.push(ask),
        }
    }

    /// Publish a wake for each ask whose time has come. Gives the time of the
    /// next one.
    async fn wake(&self, hub: &dyn Hub) -> Result<Option<Time>> {
        let now = hub.clock().now();
        for a in self.asks.iter().filter(|a| a.at <= now) {
            let id = format!("{RULE}-{}-{}", a.trigger, crate::review::scope(&a.task));
            let reason = "the land ask is due again".into();
            crate::wake::once(hub, &a.task, id, a.trigger, RULE, "again", reason).await?;
        }
        Ok(self.asks.iter().map(|a| a.at).filter(|at| *at > now).min())
    }
}

/// Until when no ask goes out, if the lander left one without an answer.
pub(crate) async fn quiet(hub: &dyn Hub) -> Result<Option<Time>> {
    let (asks, _) = Asks::read(hub).await?;
    Ok(asks.quiet_until.filter(|at| *at > hub.clock().now()))
}

/// Record when this task's ask is tried again, or that none is due.
pub(crate) async fn set(
    hub: &dyn Hub,
    task: &Task,
    trigger: u64,
    later: Option<Later>,
) -> Result<()> {
    loop {
        let (before, revision) = Asks::read(hub).await?;
        let mut asks = Asks {
            quiet_until: before.quiet_until,
            asks: before.asks.clone(),
        };
        asks.set(task, trigger, later, hub.clock().now());
        if asks == before {
            return Ok(());
        }
        let value = serde_json::to_value(&asks)?;
        let written = match revision {
            Some(r) => hub.doc_update(ASKS, value, r).await,
            None => hub.doc_create(ASKS, value).await,
        };
        match written {
            Ok(_) => return Ok(()),
            // Another writer moved the list: read it again.
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Follow the asks document and wake each ask at its time. As in `wake`, a
/// read follows the opened watch, and a restart resumes from the document.
pub(crate) async fn watch(hub: Arc<dyn Hub>) -> Result<()> {
    let mut docs = hub.doc_watch(ASKS).await?;
    let clock = hub.clock();
    let (mut asks, _) = Asks::read(hub.as_ref()).await?;
    loop {
        let next = asks.wake(hub.as_ref()).await?;
        let due = async {
            match next {
                Some(at) => clock.until(at).await,
                None => futures::future::pending().await,
            }
        };
        tokio::select! {
            doc = docs.next() => {
                let Some(doc) = doc else { return Ok(()) };
                let doc = doc?;
                asks = if doc.is_deleted() {
                    Asks::default()
                } else {
                    serde_json::from_value(doc.value)?
                };
            }
            () = due => (),
        }
    }
}

/// The land asks that wait for the lander, for the health check.
pub(crate) async fn check(hub: &dyn Hub) -> Check {
    let asks = match Asks::read(hub).await {
        Ok((asks, _)) => asks.asks,
        Err(_) => {
            return Check::warn(
                "land-asks",
                format!("{ASKS} cannot be read"),
                "check the hub and the coordinator's documents",
            );
        }
    };
    let first = |waits: fn(&&Ask) -> bool| {
        let of = || asks.iter().filter(waits);
        let since = of().map(|a| a.since).min()?;
        Some((since, of().map(|a| a.at).min()?, of().count()))
    };
    let (what, (since, at, n)) = if let Some(found) = first(|a| a.unanswered) {
        ("no answer from the lander", found)
    } else if let Some(found) = first(|a| a.failing) {
        ("the lander could not take an ask", found)
    } else {
        return Check::ok("land-asks", format!("{} to try again", asks.len()));
    };
    Check::warn(
        "land-asks",
        format!(
            "{what} since {}: {n} waiting, next try at {}",
            since.format("%FT%TZ"),
            at.format("%FT%TZ")
        ),
        "check that the lander runs, and its health",
    )
}
