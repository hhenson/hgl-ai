//! A land ask that the lander has yet to answer has no event of its own to
//! try it again (#3407). The asks document lists each such task with the time
//! of its next try. The watcher publishes one decision for it at that time,
//! which the coordinator consumes in EVT order and routes the task by. An
//! ask without an answer holds back all others until then, so a lander that
//! is down costs the coordinator one wait for a reply, not one per change.
//!
//! An operator's step whose bind no bridge answered is the same (#3585): it
//! holds a place in N, and a request that came too late has no event. It is
//! listed in a document of its own.
use crate::Task;
use anyhow::Result;
use futures::StreamExt;
use hgl_ai_kit::{Check, Hub, HubError, Time};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

/// What waits for an answer, and how it is tried again.
pub(crate) struct List {
    doc: &'static str,
    pub rule: &'static str,
    /// The reason of each wake.
    why: &'static str,
    pub check: &'static str,
    unanswered: &'static str,
    fix: &'static str,
}

/// Land asks.
pub(crate) const LAND: List = List {
    doc: "doc.coordinator.asks",
    rule: "land-again",
    why: "the land ask is due again",
    check: "land-asks",
    unanswered: "no answer from the lander",
    fix: "check that the lander runs, and its health",
};

/// Operators' steps that are not finished.
pub(crate) const STEP: List = List {
    doc: "doc.coordinator.steps",
    rule: "step-again",
    why: "an operator's step is still open, so it is tried again",
    check: "open-steps",
    unanswered: "no answer to an operator's step",
    fix: "check that the bridge of the task's worker runs, and its health",
};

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
    async fn read(list: &List, hub: &dyn Hub) -> Result<(Self, Option<hgl_ai_kit::Revision>)> {
        Ok(match hub.doc_get(list.doc).await? {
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
    async fn wake(&self, list: &List, hub: &dyn Hub) -> Result<Option<Time>> {
        let now = hub.clock().now();
        for a in self.asks.iter().filter(|a| a.at <= now) {
            let id = format!(
                "{}-{}-{}",
                list.rule,
                a.trigger,
                crate::review::scope(&a.task)
            );
            let why = list.why.into();
            crate::wake::once(hub, &a.task, id, a.trigger, list.rule, "again", why).await?;
        }
        Ok(self.asks.iter().map(|a| a.at).filter(|at| *at > now).min())
    }
}

/// Until when no ask goes out, if the lander left one without an answer.
pub(crate) async fn quiet(hub: &dyn Hub) -> Result<Option<Time>> {
    let (asks, _) = Asks::read(&LAND, hub).await?;
    Ok(asks.quiet_until.filter(|at| *at > hub.clock().now()))
}

/// Record when this task's ask is tried again, or that none is due.
pub(crate) async fn set(
    list: &List,
    hub: &dyn Hub,
    task: &Task,
    trigger: u64,
    later: Option<Later>,
) -> Result<()> {
    let now = hub.clock().now();
    update(list, hub, |asks| asks.set(task, trigger, later, now)).await
}

/// Mark that this task's entry, if it has one, got no answer.
pub(crate) async fn silent(list: &List, hub: &dyn Hub, task: &Task) -> Result<()> {
    update(list, hub, |asks| {
        if let Some(ask) = asks.asks.iter_mut().find(|a| a.task == *task) {
            ask.unanswered = true;
        }
    })
    .await
}

async fn update(list: &List, hub: &dyn Hub, edit: impl Fn(&mut Asks)) -> Result<()> {
    loop {
        let (before, revision) = Asks::read(list, hub).await?;
        let mut asks = Asks {
            quiet_until: before.quiet_until,
            asks: before.asks.clone(),
        };
        edit(&mut asks);
        if asks == before {
            return Ok(());
        }
        let value = serde_json::to_value(&asks)?;
        let written = match revision {
            Some(r) => hub.doc_update(list.doc, value, r).await,
            None => hub.doc_create(list.doc, value).await,
        };
        match written {
            Ok(_) => return Ok(()),
            // Another writer moved the list: read it again.
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

/// Follow the list's document and wake each ask at its time. As in `wake`, a
/// read follows the opened watch, and a restart resumes from the document.
pub(crate) async fn watch(list: &List, hub: Arc<dyn Hub>) -> Result<()> {
    let mut docs = hub.doc_watch(list.doc).await?;
    let clock = hub.clock();
    let (mut asks, _) = Asks::read(list, hub.as_ref()).await?;
    loop {
        let next = asks.wake(list, hub.as_ref()).await?;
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

/// What waits, for the health check.
pub(crate) async fn check(list: &List, hub: &dyn Hub) -> Check {
    let asks = match Asks::read(list, hub).await {
        Ok((asks, _)) => asks.asks,
        Err(_) => {
            return Check::warn(
                list.check,
                format!("{} cannot be read", list.doc),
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
        (list.unanswered, found)
    } else if let Some(found) = first(|a| a.failing) {
        ("the lander could not take an ask", found)
    } else {
        return Check::ok(list.check, format!("{} to try again", asks.len()));
    };
    Check::warn(
        list.check,
        format!(
            "{what} since {}: {n} waiting, next try at {}",
            since.format("%FT%TZ"),
            at.format("%FT%TZ")
        ),
        list.fix,
    )
}
