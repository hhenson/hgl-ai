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
    remaining: Remaining,
    // Bind once, including when recovery has no original request ID.
    outstanding: BTreeMap<u64, Option<String>>,
}

impl Member {
    fn task(&self) -> u64 {
        self.issue.unwrap_or(self.pr)
    }

    fn entry<'a>(&'a self, row: &'a Row, suffix: &Remaining) -> Option<&'a str> {
        let after = suffix.bound();
        let now = row.review.visit()?;
        if row.work.ended
            || row.task.issue != self.task()
            || now.pr != self.pr
            || now.head != self.head
            || !now.holds(after)
            || now.after.newer(&after)
            || now.ready_after.newer(&after)
            || row.closing.started > suffix.after
        {
            return None;
        }
        row.routing
            .train_entry(&now, suffix.created, suffix.after, self.request.as_deref())
    }
}

impl Remaining {
    /// The place that it was read through, with its EVT.
    fn bound(&self) -> At {
        At {
            seq: self.after,
            origin: Some(Origin::of(self.created)),
        }
    }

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
    // Lander publishes in order, but the consumer can skip a stuck
    // delivery. Check the member against its original neighbours even
    // when some of those neighbours have already closed.
    fn matches(&self, i: usize, m: &Message, l: &Landing, rest: Option<&Remaining>) -> bool {
        let members = &self.remaining.members;
        let member = &members[i];
        let previous = members[..i]
            .last()
            .map_or(&self.previous, |n| &n.merge_commit);
        l.issue == member.issue
            && l.head == member.head
            && l.base == member.merge_commit
            && m.body["merge"]["previous_main"] == *previous
            && matches!(m.body["mark"].as_str(), None | Some("rules"))
            && match rest {
                Some(s) => {
                    s.created == self.remaining.created
                        && s.after == self.remaining.after
                        && s.members == members[i + 1..]
                }
                None => i + 1 == members.len(),
            }
    }

    fn waiting(&self, row: &Row, listed: Option<&str>) -> Option<&Member> {
        self.remaining.members.iter().find(|n| {
            let Some(Some(entry)) = self.outstanding.get(&n.pr) else {
                return false;
            };
            listed.is_none_or(|id| id == entry)
                && n.entry(row, &self.remaining) == Some(entry.as_str())
        })
    }
}

// Keyed by resulting_main. Even a skipped delivery from an older
// train must still be able to close after a subsequent push.
type Trains = BTreeMap<String, Pending>;

pub(super) enum Advance {
    Refuse,
    Save,
    Retire(Value),
}

/// Validate before the revisioned main write. The watermark prevents a
/// replay from installing a new snapshot. It never settles a skipped PR.
/// Only a place on the current stream can advance that watermark.
pub(super) async fn advance(
    hub: &dyn Hub,
    value: &mut Value,
    m: &Message,
    l: &Landing,
    stream: Option<Time>,
) -> Result<Advance> {
    let suffix = match m.body.get("train_remaining") {
        None => None,
        Some(group) => {
            let Some(s) = Remaining::read(m, l, group) else {
                return Ok(Advance::Refuse);
            };
            if stream == Some(s.created) && s.after >= m.place.seq {
                return Ok(Advance::Refuse);
            }
            Some(s)
        }
    };
    let mut trains = read(value)?;
    let tip = m.body["merge"]["resulting_main"]
        .as_str()
        .context("missing train tip")?;
    let last = value["landed_at"].as_u64().unwrap_or_default();
    for (end, train) in &mut trains {
        let members = &train.remaining.members;
        // A brought PR can share even the same merge. A task alone
        // cannot stand in for the identity of an outstanding member.
        if l.pr.is_none()
            && members
                .iter()
                .any(|n| train.outstanding.contains_key(&n.pr) && l.issue == Some(n.task()))
        {
            return Ok(Advance::Refuse);
        }
        let Some(i) = members.iter().position(|n| l.pr == Some(n.pr)) else {
            continue;
        };
        // An undated set-aside cannot prove it belongs to the stream
        // that witnessed this push, even if the merge fields match.
        if stream != Some(train.remaining.created)
            || end != tip
            || !train.matches(i, m, l, suffix.as_ref())
        {
            return Ok(Advance::Refuse);
        }
        if train.outstanding.remove(&members[i].pr).is_none() {
            return Ok(Advance::Save);
        }
        // The tip is already known. Commit this delivery's progress
        // and retire its binding together, only after the pool write.
        let mut retired = value.clone();
        retired["landed_at"] = json!(last.max(m.place.seq));
        if train.outstanding.is_empty() {
            trains.remove(tip);
        }
        if trains.is_empty() {
            retired.as_object_mut().unwrap().remove("train");
        } else {
            retired["train"] = serde_json::to_value(trains)?;
        }
        return Ok(Advance::Retire(retired));
    }
    let Some(created) = stream else {
        return Ok(Advance::Save);
    };
    if last >= m.place.seq {
        return Ok(Advance::Save);
    }
    value["landed_at"] = json!(m.place.seq);
    // A saved push reported after stream replacement still landed,
    // but its earlier bound cannot identify a visit in the new stream.
    let Some(remaining) = suffix.filter(|s| s.created == created) else {
        return Ok(Advance::Save);
    };
    if trains.contains_key(tip) {
        return Ok(Advance::Refuse);
    }
    let mut outstanding = BTreeMap::new();
    for member in &remaining.members {
        let task = Task {
            repo: l.repo.clone(),
            issue: member.task(),
        };
        if trains
            .values()
            .any(|t| t.remaining.members.iter().any(|n| n.pr == member.pr))
        {
            return Ok(Advance::Refuse);
        }
        if let Owner::Task(owner) = Observation::task_of(hub, (&l.repo, member.pr)).await?
            && owner != task
        {
            return Ok(Advance::Refuse);
        }
        let row = Row::newest(hub, &task).await?;
        let entry = member.entry(&row, &remaining).map(str::to_owned);
        outstanding.insert(member.pr, entry);
    }
    trains.insert(
        tip.into(),
        Pending {
            previous: l.base.clone(),
            remaining,
            outstanding,
        },
    );
    value["train"] = serde_json::to_value(trains)?;
    Ok(Advance::Save)
}

fn read(saved: &Value) -> Result<Trains> {
    Ok(match saved.get("train") {
        Some(v) => serde_json::from_value(v.clone())?,
        None => Trains::new(),
    })
}

/// Visit evidence must still be on the same stream. Check the places
/// between the mark and now, including pushes awaiting delivery here.
pub(super) async fn defers(
    hub: &dyn Hub,
    saved: &Value,
    row: &Row,
    listed: Option<&str>,
) -> Result<bool> {
    let trains = read(saved)?;
    let Some((member, suffix)) = trains
        .values()
        .find_map(|t| t.waiting(row, listed).map(|n| (n, &t.remaining)))
    else {
        return Ok(false);
    };
    let Some(then) = row.review.open_at(&member.head, suffix.bound()) else {
        return Ok(false);
    };
    let push = then.push;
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
                        || matches!(
                            m.body["kind"].as_str(),
                            Some("pull-request-closed" | "pull-request-reopened")
                        )
                        || (m.body["kind"] == "pull-request-synchronized"
                            && push.is_none_or(|id| m.body["push"] != id)))
                {
                    return Ok(false);
                }
                at = m.place;
            }
        }
    }
    Ok(hub.stream_state(PR).await?.created == suffix.created)
}
