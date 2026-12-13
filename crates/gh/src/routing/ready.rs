//! Independent reader of the retained Ready notes. A routing cursor proves
//! consumption, not that the later watchdog pass ran.

use std::time::Duration;

use chrono::Utc;

use super::*;

#[derive(Default)]
pub(crate) struct Wake {
    after: u64,
    // Empty batches are watchdog or set deadlines. New notes also carry the
    // exact sequences the leased pass may route ahead of the scheduled cursor.
    work: BTreeMap<String, BTreeMap<i64, Vec<u64>>>,
    retry: BTreeMap<String, i64>,
}

pub(crate) struct Batch {
    pub repo: String,
    pub seqs: Vec<u64>,
    pub until: i64,
}

impl Wake {
    fn record(&mut self, s: &Settings, c: &Checkpoint, item: StreamNote) {
        self.after = item.seq;
        let n = &item.note;
        let Some(repo) = n.repo.as_ref().filter(|r| s.repos.contains(r)) else {
            return;
        };
        if n.kind != Kind::Ready
            || forwarded_from(item.msg_id.as_deref()).is_some()
            || hgl_ai_proto::is_protected_build_subject(&item.subject)
        {
            return;
        }
        let work = self.work.entry(repo.clone()).or_default();
        if let Some(at) = hgl_ai_proto::parse_stamp(&n.created_at) {
            work.entry((at + watchdog::READY_ALERT_AFTER).timestamp())
                .or_default();
        }
        if s.coord_seat != s.controller
            && ((item.seq > c.after && !c.ahead.contains(&item.seq))
                || c.waiting.contains_key(&item.seq))
            && (n.recipient == s.coord_seat || direct_ready(s, n, item.msg_id.as_deref()))
        {
            work.entry(0).or_default().push(item.seq);
        }
    }

    fn earliest(&self, s: &Settings, c: &Checkpoint) -> Option<(i64, String)> {
        let notes = self
            .work
            .iter()
            .filter_map(|(repo, work)| Some((repo, *work.keys().next()?)));
        let sets = c.sets.iter().filter_map(|(repo, set)| {
            let pool = s.review_pools.get(repo)?;
            (s.coord_seat != s.controller && s.repos.contains(repo))
                .then(|| (repo, set.ends(pool.review_window_minutes)))
        });
        notes
            .chain(sets)
            .map(|(repo, at)| {
                (
                    at.max(self.retry.get(repo).copied().unwrap_or_default()),
                    repo.clone(),
                )
            })
            .min()
    }

    pub(crate) async fn next(&mut self, s: &Settings, bus: &Bus) -> Result<Batch> {
        self.next_at(s, bus, Utc::now).await
    }

    pub(crate) async fn next_at(
        &mut self,
        s: &Settings,
        bus: &Bus,
        clock: impl Fn() -> chrono::DateTime<Utc>,
    ) -> Result<Batch> {
        let mut seats = vec![s.controller.clone()];
        if s.controller != s.coord_seat {
            seats.push(s.coord_seat.clone());
        }
        // Rebuild deadlines even for notes consumed by an earlier process.
        // Coalesce old deadlines by repository before doing any forge reads.
        if self.after == 0 {
            let (c, _) = Checkpoint::load(bus).await?;
            let tail = bus.notes_tail().await?.1;
            while self.after < tail {
                let (notes, last) = bus.read_page(&seats, self.after + 1, HISTORY_PAGE).await?;
                for item in notes {
                    self.record(s, &c, item);
                }
                self.after = last.unwrap_or(tail);
            }
        }
        loop {
            let (c, _) = Checkpoint::load(bus).await?;
            let now = clock().timestamp();
            let next = self.earliest(s, &c);
            if let Some((at, repo)) = &next
                && *at <= now
            {
                let seqs = self
                    .work
                    .get(repo)
                    .into_iter()
                    .flat_map(|work| work.range(..=now))
                    .flat_map(|(_, seqs)| seqs.iter().copied())
                    .collect();
                return Ok(Batch {
                    repo: repo.clone(),
                    seqs,
                    until: now,
                });
            }
            let wait = next.map_or(crate::coord::MIN_INTERVAL, |(at, _)| {
                Duration::from_secs((at - now) as u64)
            });
            for item in bus
                .read_notes(&seats, self.after + 1, ROUND_NOTES, wait)
                .await?
            {
                self.record(s, &c, item);
            }
        }
    }

    pub(crate) fn finish(&mut self, batch: Batch, handled: bool, now: i64) {
        if !handled {
            // Keep the entire batch pending across holds, read errors and lease races.
            self.retry.insert(batch.repo, now + 10);
            return;
        }
        self.retry.remove(&batch.repo);
        let work = self.work.entry(batch.repo).or_default();
        work.retain(|at, _| *at > batch.until);
        if !batch.seqs.is_empty() {
            // An author's note precedes its mirror. Give parked pre-checks
            // another opportunity without waiting for the scheduled pass.
            work.entry(now + 10).or_default();
        }
    }
}
