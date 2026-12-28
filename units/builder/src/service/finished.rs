//! The places of finished tasks that no event has ended here: this host's builder did not
//! hear of the end, heard one half of a landing, or the task was opened again after its
//! place had gone (hgl-ai#6569). Beside a bridge its closing turn removes them. A build home
//! of its own has only this.
use super::*;
use hgl_ai_kit::{
    Time,
    hub::{EVENTS, Place, key_token},
};

const CLOSURE: &str = "evt.forge.issue";

fn look() -> chrono::Duration {
    chrono::Duration::minutes(10)
}

/// How long ago a task was closed before a look ends it: its own events come first. Also
/// how far the clocks of the forge and the hub can differ.
fn grace() -> chrono::Duration {
    chrono::Duration::hours(1)
}

/// A task's place that nobody uses, by tree's list.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct TaskPlace {
    pub repo: String,
    pub issue: u64,
    pub life: u64,
}

/// The state unit's document of a task, `doc.state.task.v1`.
fn task_doc(repo: &str, issue: u64) -> Result<String> {
    let repo = key_token(repo).map_err(anyhow::Error::msg)?;
    Ok(format!("doc.state.task.{repo}.{issue}"))
}

/// The place in EVT by which the document `task` has the task closed. A document tells of
/// no EVT, and one that was made again numbers from the start, so only a closure from after
/// `made` counts. Each opening before that place, in this EVT or an earlier one, is of a
/// life that has ended.
fn closed_by(task: &Value, made: Time, now: Time) -> Option<u64> {
    let at = chrono::DateTime::parse_from_rfc3339(task["closed_at"].as_str()?).ok()?;
    let sure =
        now.signed_duration_since(at) >= grace() && at.signed_duration_since(made) >= grace();
    task["folded"]["place"].as_u64().filter(|_| sure)
}

/// The task whose landing `m` tells.
fn landed_task(m: &Message) -> Option<(&str, u64)> {
    let about = m
        .env
        .about
        .as_ref()
        .filter(|_| m.env.kind == "evt.lander.landed")?;
    Some((about.repo.as_deref()?, about.issue.or(about.pr)?))
}

fn closes(m: &Message, repo: &str, issue: u64) -> bool {
    m.env.kind == CLOSURE
        && m.body["kind"] == "issue-closed"
        && m.body["number"] == issue
        && m.env.about.as_ref().and_then(|a| a.repo.as_deref()) == Some(repo)
}

/// Whether `m` decides that the task ended with `action`.
fn decides(m: &Message, repo: &str, issue: u64, action: &str) -> bool {
    m.env.kind == "evt.coordinator.decision"
        && m.body["state"] == "applied"
        && m.body["action"] == action
        && m.env
            .about
            .as_ref()
            .is_some_and(|a| a.repo.as_deref() == Some(repo) && a.issue == Some(issue))
}

fn ids(m: &Message) -> Result<Value> {
    Ok(landing::artifacts(m)?.into_iter().map(|a| a.id).collect())
}

/// What stands at a place in EVT.
enum Stored {
    Event(Box<Message>),
    /// Of this kind, which this unit does not read.
    Other(String),
    Nothing,
}

async fn stored(h: &dyn Hub, seq: u64) -> Result<Stored> {
    Ok(match h.read_at(&Place::new(EVENTS, seq)).await {
        Err(HubError::Denied { subject, .. }) => Stored::Other(subject),
        found => found?.map_or(Stored::Nothing, |m| Stored::Event(Box::new(m))),
    })
}

/// The event at `seq`, if this unit reads its kind.
async fn event(h: &dyn Hub, seq: u64) -> Result<Option<Message>> {
    Ok(match stored(h, seq).await? {
        Stored::Event(m) => Some(*m),
        Stored::Other(_) | Stored::Nothing => None,
    })
}

/// When the hub made its EVT: a place is one of that EVT only.
pub(super) async fn made(h: &dyn Hub) -> Result<Time> {
    Ok(h.stream_state("evt.coordinator.decision").await?.created)
}

/// What the decision `m` that the task ended adds to its landing. `end` is the place in EVT
/// up to which it ends lives, where that is sure.
pub(super) async fn ended(h: &dyn Hub, m: &Message, repo: &str, issue: u64) -> Result<Value> {
    let mut part = json!({"ended":true});
    if m.body["action"] == "closed" {
        part["builds"] = json!([]);
    }
    let made = made(h).await?;
    let place = match m.body["trigger"].as_u64() {
        // The operator's word answers no event.
        None | Some(0) => Some(m.place.seq),
        Some(seq) => {
            let sure = match stored(h, seq).await? {
                Stored::Event(cause) if landed_task(&cause) == Some((repo, issue)) => {
                    if m.body["action"] == "landed" {
                        part["builds"] = ids(&cause)?;
                    }
                    true
                }
                Stored::Event(cause) => closes(&cause, repo, issue),
                Stored::Nothing => false,
                // The closure, whose task only its reader sees. A decision that soon after
                // the EVT was made can be by an event of the one before.
                Stored::Other(kind) => {
                    let since = m.accepted_at().map(|at| at.signed_duration_since(made));
                    kind == CLOSURE && since.is_some_and(|since| since >= grace())
                }
            };
            sure.then_some(seq)
        }
    };
    match place {
        Some(place) => part["end"] = json!({"place":place,"evt":made}),
        None => {
            tracing::warn!(repo, issue, id = %m.env.id, "nothing shows which event this end is by")
        }
    }
    Ok(part)
}

impl Worker {
    pub(super) async fn follow_finished(&self, h: &dyn Hub) {
        let clock = h.clock();
        loop {
            clock.until(clock.now() + look()).await;
            if self.handed_over() || self.shutdown.is_cancelled() {
                continue;
            }
            if let Err(error) = self.end_finished(h).await {
                tracing::warn!(%error, "cannot look for the places of finished tasks");
            }
        }
    }

    /// Start the cleanup of each such place, by the rules of a task's end.
    pub(super) async fn end_finished(&self, h: &dyn Hub) -> Result<()> {
        let lane = self.lane.clone();
        let places = tokio::task::spawn_blocking(move || lane.task_places()).await??;
        let made = made(h).await?;
        for TaskPlace { repo, issue, life } in places {
            let Some(task) = h.doc_get(&task_doc(&repo, issue)?).await? else {
                continue;
            };
            let task = task.value;
            let Some(place) = closed_by(&task, made, h.clock().now()).filter(|p| *p >= life) else {
                continue;
            };
            // Without its builds the place stays: one of them can still need it.
            let Some(builds) = known_builds(h, &task, place, &repo, issue).await? else {
                continue;
            };
            let end = json!({"ended":true,"builds":builds,"end":{"place":place,"evt":made}});
            self.end_place(h, &repo, issue, end).await?;
        }
        Ok(())
    }

    async fn end_place(&self, h: &dyn Hub, repo: &str, issue: u64, end: Value) -> Result<()> {
        let name = landing::landing(h, repo, issue);
        loop {
            let old = h.doc_get(&name).await?;
            let row = match &old {
                Some(d) if d.value["done"] == true => landing::fresh(repo, issue, &end),
                // Its cleanup is under way, for this life or an earlier one, or the
                // operator has been asked to save its work.
                Some(d) if landing::whole(&d.value) && d.value["unproven"] != true => return Ok(()),
                _ => landing::fresh(repo, issue, &end),
            };
            let wrote = match old {
                Some(d) => h.doc_update(&name, row, d.revision).await,
                None => h.doc_create(&name, row).await,
            };
            match wrote {
                Ok(_) => break,
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
        let _lock = self.cleanup.lock().await;
        self.attempt_remove(h, &name).await;
        Ok(())
    }
}

/// The artifact builds of the end that the document `task` tells of, by the landing itself
/// or by the decision that there was none. `None`: neither is known.
async fn known_builds(
    h: &dyn Hub,
    task: &Value,
    folded: u64,
    repo: &str,
    issue: u64,
) -> Result<Option<Value>> {
    if task["landed"].is_null() {
        let last = event(h, folded).await?;
        let none = last.is_some_and(|m| decides(&m, repo, issue, "closed"));
        return Ok(none.then(|| json!([])));
    }
    let Some(seq) = task["landed"]["place"].as_u64().filter(|p| *p <= folded) else {
        return Ok(None);
    };
    let landing = event(h, seq).await?;
    let landing = landing.filter(|m| landed_task(m) == Some((repo, issue)));
    landing.map(|m| ids(&m)).transpose()
}
