//! Look ahead once per EVT place, however many PRs are waiting. Only routing
//! is deferred. Each answer still records the first sight of its request,
//! the review evidence and what was known of main at its place.
use super::*;
use crate::lander::{Review, Signoff, What};
use hgl_ai_kit::EventStep;
use std::num::NonZeroUsize;

/// Places read in one batch. It bounds the memory of a long look ahead: the hub is
/// asked for each status, and not for what is between them.
const BATCH: NonZeroUsize = NonZeroUsize::new(4096).unwrap();

#[derive(Default)]
pub(super) struct Statuses {
    created: Option<Time>,
    through: u64,
    latest: BTreeMap<(String, u64), Later>,
}

struct Later {
    seq: u64,
    id: String,
    issue: Option<u64>,
}

pub(super) struct Status {
    key: (String, u64),
    at: At,
    denial: bool,
    retier: bool,
}

impl Status {
    pub(super) fn of(fact: &Fact) -> Option<Self> {
        let Fact::Lander(a) = fact else { return None };
        let What::Status(review, signoff) = &a.what else {
            return None;
        };
        Some(Self {
            key: (a.repo.clone(), a.pr),
            at: a.at(),
            denial: !matches!(review, Review::Holds | Review::Unjudged)
                || *signoff == Signoff::Missing,
            retier: a.minimum_tier == Some(3),
        })
    }
}

impl Handling<'_> {
    /// Whether other tasks need routing too. Check the record first so
    /// replay of an old place need not read the stream from there.
    pub(super) async fn status_reviews(
        &self,
        hub: &dyn Hub,
        status: Status,
        row: Option<&Row>,
        write: &routing::MainWrite,
    ) -> Result<bool> {
        if !status.retier && row.is_some_and(|r| r.refusals.later_status(status.key.1, status.at)) {
            return Ok(false);
        }
        let trigger = status.at.seq;
        let task = row.map(|r| &r.task);
        let act_now = status.denial || status.retier;
        let later = self
            .kept
            .statuses
            .lock()
            .await
            .later(hub, status, task)
            .await?;
        // A later check can stop before judging the tier, review or signoff.
        // Act on this task's new requirements even then.
        if later && !act_now {
            return Ok(false);
        }
        if !later && write.reviews_due() {
            return Ok(true);
        }
        // The same candidates as route_reviews, restricted to this PR.
        if let Some(row) = row.filter(|r| !r.work.ended) {
            let review = if row.review.step.is_some() {
                !self.landing.followed(&row.task.repo)
            } else {
                row.has_pin_correction()
            };
            if review {
                boxed(|| self.route(hub, &row.task, trigger)).await?;
            }
        }
        Ok(false)
    }
}

impl Statuses {
    async fn later(
        &mut self,
        hub: &dyn Hub,
        Status { key, at, .. }: Status,
        task: Option<&Task>,
    ) -> Result<bool> {
        let Some(created) = at.origin.and_then(Origin::created) else {
            return Ok(false);
        };
        let state = hub.stream_state("evt.lander.status").await?;
        if state.created != created {
            return Ok(false);
        }
        if self.created != Some(created) {
            *self = Self {
                created: Some(created),
                ..Self::default()
            };
        }
        let filter = ["evt.lander.status".to_owned()];
        let last = Place::new(EVENTS, state.last);
        let mut after = Place::new(EVENTS, self.through.max(at.seq));
        while after.seq < last.seq {
            let steps = hub.event_batch(&filter, &after, &last, BATCH).await?;
            let Some(place) = steps.last().and_then(EventStep::place) else {
                break;
            };
            after = place.clone();
            for step in steps {
                if let EventStep::Event(m) = step
                    && let Ok(Some(a)) = crate::lander::read(&m)
                {
                    self.latest.insert(
                        (a.repo, a.pr),
                        Later {
                            seq: a.seq,
                            id: m.env.id,
                            issue: a.issue,
                        },
                    );
                }
            }
        }
        self.through = self.through.max(state.last);
        let Some(Later { seq, id, issue }) = self.latest.get(&key) else {
            return Ok(false);
        };
        if *seq <= at.seq {
            self.latest.remove(&key);
            return Ok(false);
        }
        // A duplicate delivery counts at its original place. A missing or
        // conflicting event cannot stand in for the one in hand.
        Ok((issue.is_none() || *issue == task.map(|t| t.issue))
            && hub
                .fetch(id)
                .await?
                .is_some_and(|m| m.place.stream == EVENTS && m.place.seq == *seq)
            && hub.stream_state("evt.lander.status").await?.created == created)
    }
}
