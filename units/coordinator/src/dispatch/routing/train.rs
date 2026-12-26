//! One confirmed push, reported in landing order (#6065). The remaining
//! members travel with the published main, even across other lander events.
use super::*;
use crate::{
    events::Landing,
    pull::{Observation, Owner},
};
use hgl_ai_kit::{EventStep, Place, Time, hub::EVENTS};

const PR: &str = "evt.forge.pr";

#[derive(Serialize, Deserialize, PartialEq)]
struct Member {
    pr: u64,
    issue: Option<u64>,
    head: String,
    merge_commit: String,
    request: Option<String>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Remaining {
    created: Time,
    after: u64,
    members: Vec<Member>,
}

#[derive(Serialize, Deserialize)]
struct Pending {
    previous: String,
    tip: String,
    remaining: Remaining,
    // Bind once, including when recovery has no original request ID.
    entries: BTreeMap<u64, String>,
}

impl Member {
    fn task(&self) -> u64 {
        self.issue.unwrap_or(self.pr)
    }

    fn entry<'a>(&self, row: &'a Row, after: u64) -> Option<&'a str> {
        let now = row.review.visit()?;
        if row.work.ended
            || row.task.issue != self.task()
            || now.pr != self.pr
            || now.head != self.head
            || !now.holds(after)
            || now.after > after
            || row.closing.started > after
        {
            return None;
        }
        row.routing
            .land
            .as_ref()?
            .train_entry(&now, after, self.request.as_deref())
    }
}

impl Remaining {
    // The schema checks each field. These checks need the envelope,
    // the event's original place and comparisons between members.
    fn read(m: &Message, l: &Landing, body: &Value) -> Option<Self> {
        let mut prs = BTreeSet::from([l.pr?]);
        let mut merges = BTreeSet::from([l.base.as_str()]);
        let suffix: Self = serde_json::from_value(body.clone()).ok()?;
        if m.place.stream != EVENTS
            || suffix.members.last()?.merge_commit != m.body["merge"]["resulting_main"]
            || !suffix.members.iter().all(|member| {
                member.issue != Some(member.pr)
                    && prs.insert(member.pr)
                    && merges.insert(member.merge_commit.as_str())
            })
        {
            return None;
        }
        Some(suffix)
    }
}

impl Pending {
    fn advance(&mut self, m: &Message, l: &Landing, rest: Option<&Remaining>) -> bool {
        let Some(next) = self.remaining.members.first() else {
            return false;
        };
        if l.pr != Some(next.pr)
            || l.issue != next.issue
            || l.head != next.head
            || l.base != next.merge_commit
            || m.body["merge"]["previous_main"] != self.previous
            || m.body["merge"]["resulting_main"] != self.tip
            || !matches!(m.body["mark"].as_str(), None | Some("rules"))
        {
            return false;
        }
        self.entries.remove(&next.pr);
        self.previous.clone_from(&l.base);
        self.remaining.members.remove(0);
        match rest {
            Some(rest) => rest == &self.remaining,
            None => self.remaining.members.is_empty(),
        }
    }
}

/// Update a proposed main document. A replay finishes the normal closure
/// but must never take a second snapshot of a member's entry.
pub(super) async fn advance(
    hub: &dyn Hub,
    value: &mut Value,
    m: &Message,
    l: &Landing,
) -> Result<bool> {
    let suffix = match m.body.get("train_remaining") {
        None => None,
        Some(group) => {
            let Some(s) = Remaining::read(m, l, group) else {
                return Ok(false);
            };
            Some(s)
        }
    };
    if value["landed_at"]
        .as_u64()
        .is_some_and(|at| at >= m.place.seq)
    {
        return Ok(true);
    }

    if let Some(saved) = value.get("train") {
        let mut train: Pending = serde_json::from_value(saved.clone())?;
        // A separate PR can be brought by the very same merge. Only a
        // listed PR has to continue this sequence, even at the same tip.
        if suffix.is_none() && !train.remaining.members.iter().any(|n| l.pr == Some(n.pr)) {
            return Ok(true);
        }
        if !train.advance(m, l, suffix.as_ref()) {
            return Ok(false);
        }
        value["landed_at"] = json!(m.place.seq);
        if train.remaining.members.is_empty() {
            value.as_object_mut().unwrap().remove("train");
        } else {
            value["train"] = serde_json::to_value(train)?;
        }
        return Ok(true);
    }
    value["landed_at"] = json!(m.place.seq);
    let Some(remaining) = suffix else {
        return Ok(true);
    };
    // EVT places are comparable only within one stream. A saved push
    // reported after stream replacement is still a landing, but cannot
    // identify a visit on this stream.
    if hub.stream_state(PR).await?.created != remaining.created {
        return Ok(true);
    }
    if remaining.after >= m.place.seq {
        return Ok(false);
    }
    let mut entries = BTreeMap::new();
    for member in &remaining.members {
        let task = Task {
            repo: l.repo.clone(),
            issue: member.task(),
        };
        if let Owner::Task(owner) = Observation::task_of(hub, (&l.repo, member.pr)).await?
            && owner != task
        {
            return Ok(false);
        }
        let row = Row::newest(hub, &task).await?;
        if let Some(entry) = member.entry(&row, remaining.after) {
            entries.insert(member.pr, entry.to_owned());
        }
    }
    value["train"] = serde_json::to_value(Pending {
        previous: l.base.clone(),
        tip: m.body["merge"]["resulting_main"]
            .as_str()
            .context("missing train tip")?
            .to_owned(),
        remaining,
        entries,
    })?;
    Ok(true)
}

/// Visit evidence must still be on the same stream. Check the places
/// between the mark and now, including pushes awaiting delivery here.
pub(super) async fn defers(hub: &dyn Hub, saved: &Value, row: &Row) -> Result<bool> {
    let train: Pending = serde_json::from_value(saved["train"].clone())?;
    let suffix = train.remaining;
    let Some(member) = suffix.members.iter().find(|n| {
        n.entry(row, suffix.after)
            .is_some_and(|entry| train.entries.get(&n.pr).is_some_and(|id| id == entry))
    }) else {
        return Ok(false);
    };
    let state = hub.stream_state(PR).await?;
    if state.created != suffix.created
        || state.last < saved["landed_at"].as_u64().context("missing train place")?
    {
        return Ok(false);
    }
    let mut at = Place::new(EVENTS, suffix.after);
    let tail = Place::new(EVENTS, state.last);
    let filters = [PR.to_owned()];
    loop {
        let step = hub.event_next(&filters, &at, &tail).await?;
        match step {
            EventStep::End => break,
            EventStep::Gap { .. } | EventStep::Unread(_) => return Ok(false),
            EventStep::Passed(place) => at = place,
            EventStep::Event(m) => {
                if let Some(a) = &m.env.about
                    && a.repo.as_ref() == Some(&row.task.repo)
                    && a.pr == Some(member.pr)
                    && (a.head.as_ref().is_some_and(|h| h != &member.head)
                        || m.body["kind"] == "pull-request-synchronized")
                {
                    return Ok(false);
                }
                at = m.place;
            }
        }
    }
    Ok(hub.stream_state(PR).await?.created == suffix.created)
}
