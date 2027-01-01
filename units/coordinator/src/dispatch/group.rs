//! A prefix refusal names one queue admission, not a conflict with main.
use super::*;
use crate::{lander::What, refusal::Member};

#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Wait {
    pub at: At,
    member: Member,
    pub released: bool,
}

impl Wait {
    async fn gone(&self, hub: &dyn Hub, task: &Task) -> Result<bool> {
        let m = &self.member;
        let entry = landing::listed(hub, task, m.pr, &m.head).await?;
        Ok(entry.is_none_or(|e| e.request != m.request))
    }

    pub(super) async fn park(
        &self,
        hub: &dyn Hub,
        task: &Task,
        seconds: usize,
    ) -> Result<again::Later> {
        let id = format!("group-{}-{}", self.at.seq, crate::review::scope(task));
        let why = format!(
            "waits for {}#{}, which is in the landing group",
            task.repo, self.member.pr
        );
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
    rules: &Value,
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
    if newer.is_some_and(|id| id != r.request)
        || row.routing.replaced(&now, r)
        || rules["lander"]["group_conflict"][&task.repo] == "turn"
    {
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
        let Some((rows, _)) = self.reading.rows(hub).await? else {
            return Ok(());
        };
        let at = At::read(hub, m).await?;
        let matches = |w: &Wait| {
            let b = &w.member;
            Some(b.pr) == pr
                && head.is_none_or(|h| h == b.head)
                && request.is_none_or(|id| id == b.request)
                && (m.env.kind == "evt.lander.landed" || at.newer(&w.at))
        };
        for row in rows {
            if row.task.repo != *repo || !row.routing.group.as_deref().is_some_and(matches) {
                continue;
            }
            let task = &row.task;
            let (mut j, rev) = Journal::load(
                hub,
                &self.reading,
                task,
                None,
                self.tuning.get().history_reads,
            )
            .await?;
            let Some(w) = j.row.routing.group.as_deref_mut().filter(|w| matches(w)) else {
                continue;
            };
            if !w.released {
                w.released = true;
                j.save(hub, rev).await?;
            }
            // A landing routes the repository after freeing the member's seats.
            if m.env.kind != "evt.lander.landed" {
                boxed(|| self.route(hub, task, m.place.seq)).await?;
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
