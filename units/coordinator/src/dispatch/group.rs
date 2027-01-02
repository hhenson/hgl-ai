//! A prefix refusal names one queue admission, not a conflict with main.
use super::*;
use crate::{lander::What, refusal::Member};

// A release can precede the waiting PR's first proved owner. Keep it
// independently of the task pool, also across replay and queue lag.
#[derive(Default, Serialize, Deserialize)]
struct Releases {
    closed: Option<At>,
    landed: BTreeSet<String>,
    // A return to the group can reuse the entry. Only a later missing
    // batch line (or an end of the entry) releases a new refusal.
    entries: BTreeMap<String, At>,
}

impl Releases {
    fn key(repo: &str, pr: u64) -> Result<String> {
        Ok(format!("doc.coordinator.group.{}.{pr}", token(repo)?))
    }

    fn releases(&self, wait: &Wait) -> bool {
        let m = &wait.member;
        self.landed.contains(&m.head)
            || self.closed.is_some_and(|at| at.newer(&wait.at))
            || self
                .entries
                .get(&format!("{}:{}", m.head, m.request))
                .is_some_and(|at| at.newer(&wait.at))
    }

    fn record(&mut self, head: Option<&str>, request: Option<&str>, at: At) -> bool {
        match (head, request) {
            (Some(head), None) => self.landed.insert(head.into()),
            (Some(head), Some(request)) => {
                let latest = self.entries.entry(format!("{head}:{request}")).or_default();
                if !at.newer(latest) {
                    return false;
                }
                *latest = at;
                true
            }
            (None, _) if self.closed.is_none_or(|old| at.newer(&old)) => {
                self.closed = Some(at);
                true
            }
            _ => false,
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Wait {
    pub at: At,
    member: Member,
    pub released: bool,
}

impl Wait {
    pub(super) fn pr(&self) -> u64 {
        self.member.pr
    }

    async fn gone(&self, hub: &dyn Hub, task: &Task) -> Result<bool> {
        let m = &self.member;
        let entry = landing::listed(hub, task, m.pr, &m.head).await?;
        if entry.is_none_or(|e| e.request != m.request) {
            return Ok(true);
        }
        let key = Releases::key(&task.repo, m.pr)?;
        Ok(crate::evidence::recover::<Releases>(hub, &key)
            .await?
            .is_some_and(|(events, _)| events.releases(self)))
    }

    pub(super) fn why(&self, task: &Task) -> String {
        format!(
            "waits for {}#{}, which is in the landing group",
            task.repo, self.member.pr
        )
    }

    pub(super) async fn park(
        &self,
        hub: &dyn Hub,
        task: &Task,
        seconds: usize,
    ) -> Result<again::Later> {
        let id = format!("group-{}-{}", self.at.seq, crate::review::scope(task));
        let why = self.why(task);
        crate::wake::once(hub, task, id, self.at.seq, "group-conflict", "park", why).await?;
        // Queue replacement need not publish an event.
        Ok(again::Later::Record(
            hub.clock().now() + chrono::Duration::seconds(seconds as i64),
        ))
    }
}

pub(super) async fn current(
    hub: &dyn Hub,
    row: &Row,
    newer: Option<&str>,
) -> Result<Option<Box<Wait>>> {
    let task = &row.task;
    let Some(now) = row.review.visit().filter(|_| !row.work.ended) else {
        return Ok(None);
    };
    let Some(r) = row.refusals.last(&now, task.issue) else {
        return Ok(None);
    };
    let Some(member) = r.blocking_member.as_deref() else {
        return Ok(None);
    };
    if newer.is_some_and(|id| id != r.request) || row.routing.replaced(&now, r) || row.member_turn {
        return Ok(None);
    }
    let at = r.at();
    let released = row
        .routing
        .group
        .as_ref()
        .is_some_and(|w| w.at == at && w.released);
    let mut wait = Box::new(Wait {
        at,
        member: member.clone(),
        released,
    });
    wait.released = released || wait.gone(hub, task).await?;
    Ok(Some(wait))
}

impl Handling<'_> {
    // A close after a batch push need not carry a forge merge. It just
    // releases the wait. Only the new land ask judges the waiting head.
    pub(super) async fn release_group(
        &self,
        hub: &dyn Hub,
        m: &Message,
        fact: &Fact,
    ) -> Result<()> {
        let (repo, pr, head, request) = match fact {
            Fact::Closed(_, Some(_)) | Fact::Other if m.env.kind == "evt.lander.landed" => {
                let a = m.env.about.as_ref().context("missing landing")?;
                (
                    a.repo.as_ref().context("missing repository")?,
                    a.pr,
                    a.head.as_deref(),
                    None,
                )
            }
            Fact::Pull(p)
                if matches!(
                    m.body["kind"].as_str(),
                    Some("pull-request-closed" | "pull-request-merged")
                ) =>
            {
                (&p.repo, Some(p.number), None, None)
            }
            Fact::Refusal(r) if !r.retry => (
                &r.repo,
                Some(r.pr),
                Some(r.head.as_str()),
                Some(r.request.as_str()),
            ),
            Fact::Lander(a)
                if a.request.is_some()
                    && a.head.is_some()
                    && (!matches!(a.what, What::Status(..))
                        || m.body["lines"].as_array().is_some_and(|lines| {
                            lines
                                .iter()
                                .any(|l| l["item"] == 9 && l["status"] == "missing")
                        })) =>
            {
                (&a.repo, Some(a.pr), a.head.as_deref(), a.request.as_deref())
            }
            _ => return Ok(()),
        };
        let Some(pr) = pr else { return Ok(()) };
        let key = Releases::key(repo, pr)?;
        let (mut events, rev) = match crate::evidence::recover::<Releases>(hub, &key).await? {
            Some((saved, rev)) => (saved, Some(rev)),
            None => (Releases::default(), None),
        };
        if events.record(head, request, At::read(hub, m).await?) {
            crate::evidence::save(hub, &key, rev, serde_json::to_value(&events)?).await?;
        }
        // Landings route the repository after freeing the member's seats.
        // Other releases must wake every waiter, even on redelivery after
        // a cut between saving the evidence and routing the last task.
        if m.env.kind != "evt.lander.landed" {
            self.route_group_waiters(hub, (repo, pr), &events, m.place.seq)
                .await?;
        }
        Ok(())
    }

    /// Route what waited for this member of a landing group, once its end is on record.
    pub(super) async fn route_released(
        &self,
        hub: &dyn Hub,
        repo: &str,
        pr: u64,
        trigger: u64,
    ) -> Result<()> {
        let key = Releases::key(repo, pr)?;
        if let Some((events, _)) = crate::evidence::recover::<Releases>(hub, &key).await? {
            self.route_group_waiters(hub, (repo, pr), &events, trigger)
                .await?;
        }
        Ok(())
    }

    async fn route_group_waiters(
        &self,
        hub: &dyn Hub,
        (repo, pr): (&str, u64),
        events: &Releases,
        trigger: u64,
    ) -> Result<()> {
        let Some((rows, _)) = self.reading.rows(hub).await? else {
            return Ok(());
        };
        for row in rows {
            if row.task.repo == repo
                && let Some(w) = &row.routing.group
                && w.member.pr == pr
                && events.releases(w)
                // A bind with no answer has its own next try, which sees the release too.
                && !again::held(&BIND, hub).await?.contains(&row.task)
            {
                boxed(|| self.route(hub, &row.task, trigger)).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn group_health(&self, hub: &dyn Hub) -> Result<Option<Check>> {
        let Some((rows, _)) = self.reading.rows(hub).await? else {
            return Ok(None);
        };
        for row in rows {
            if let Some(w) = &row.routing.group
                && !row.work.ended
                && (w.released || w.gone(hub, &row.task).await?)
            {
                return Ok(Some(Check::warn(
                    "group-conflict",
                    format!(
                        "{}#{} still waits after #{} left the landing group",
                        row.task.repo, row.task.issue, w.member.pr
                    ),
                    "check the next land ask and the lander queue",
                )));
            }
        }
        Ok(None)
    }
}
