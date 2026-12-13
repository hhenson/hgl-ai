//! Ready is a wake-up. Only the leased routing pass consumes notes and changes the
//! checkpoint, including on restart and when two coordinators see the same event.

use std::time::Duration;

use chrono::Utc;

use super::*;

#[derive(Default)]
pub(crate) struct Wake {
    after: u64,
    // A scheduled round also checks every standing Ready, including after restart.
    alerts: BTreeSet<i64>,
    tried_set: Option<i64>,
    fresh: Vec<u64>,
}

impl Wake {
    pub(crate) async fn next(&mut self, s: &Settings, bus: &Bus) -> Result<()> {
        let seats = [s.coord_seat.clone(), s.controller.clone()];
        loop {
            let (c, _) = Checkpoint::load(bus).await?;
            // One early retry if a round held the lease, or the Ready beat its
            // mirror to the forge. Subsequent retries belong to the regular round.
            if self
                .fresh
                .drain(..)
                .any(|seq| seq > c.after || c.waiting.contains_key(&seq))
            {
                self.alerts.insert(Utc::now().timestamp() + 10);
            }
            self.after = self.after.max(c.after);
            let set = c
                .sets
                .iter()
                .filter_map(|(repo, set)| {
                    let pool = s.review_pools.get(repo)?;
                    Some(set.ends(pool.review_window_minutes))
                })
                .filter(|end| self.tried_set.is_none_or(|last| *end > last))
                .min();
            let next = set.into_iter().chain(self.alerts.first().copied()).min();
            let wait = next.map_or(crate::coord::MIN_INTERVAL, |end| {
                Duration::from_secs(end.saturating_sub(Utc::now().timestamp()).max(0) as u64)
            });
            let notes = bus
                .read_notes(&seats, self.after + 1, ROUND_NOTES, wait)
                .await?;
            let mut route = false;
            for item in notes {
                self.after = item.seq;
                let n = &item.note;
                if n.kind != Kind::Ready
                    || forwarded_from(item.msg_id.as_deref()).is_some()
                    || hgl_ai_proto::is_protected_build_subject(&item.subject)
                    || !n.repo.as_ref().is_some_and(|repo| s.repos.contains(repo))
                {
                    continue;
                }
                if let Some(at) = hgl_ai_proto::parse_stamp(&n.created_at) {
                    self.alerts
                        .insert((at + watchdog::READY_ALERT_AFTER).timestamp());
                }
                if n.recipient == s.coord_seat || direct_ready(s, n, item.msg_id.as_deref()) {
                    self.fresh.push(item.seq);
                    route = true;
                }
            }
            let now = Utc::now().timestamp();
            if set.is_some_and(|end| end <= now) {
                // On a hold or a lost race leave retries to the scheduled pass.
                self.tried_set = set;
                route = true;
            }
            if self.alerts.first().is_some_and(|end| *end <= now) {
                self.alerts.retain(|end| *end > now);
                route = true;
            }
            if route {
                return Ok(());
            }
        }
    }
}
