//! Placement counts a job from publication, even before its first heartbeat or run.
use std::collections::{BTreeMap, BTreeSet};

use super::{BuildJob, BuildStatus, BuilderRecord, StoreError, Summary, store};
use hgl_ai_bus::Bus;
use hgl_ai_proto::build::{Platform, run_key};

pub struct Queued {
    pub seq: u64,
    pub job: BuildJob,
    pub run: Summary,
    pub revision: u64,
    pub automatic: bool,
    /// Unix seconds when this lane could start the current attempt.
    pub offered_at: Option<i64>,
}

pub struct Load {
    /// Running slots only. Include running jobs newer than the heartbeat.
    pub lane: BuilderRecord,
    pub queued: Vec<Queued>,
}

impl Load {
    /// Charge both recorded and in-flight deliveries against available slots.
    pub fn committed(&self) -> BuilderRecord {
        let mut lane = self.lane.clone();
        lane.busy = lane.busy.saturating_add(self.queued.len() as u32);
        lane
    }
}

/// Only these publications permit a re-offer. Older CLI jobs could have been
/// explicitly pinned, so an unmarked delivery stays where the sender put it.
pub fn automatic(id: &str, msg_id: Option<&str>) -> bool {
    msg_id.is_some_and(|m| {
        m == format!("auto-build-{id}")
            || m == format!("train-build-{id}")
            || m.strip_prefix(&format!("reoffer-{id}-"))
                .is_some_and(|s| s.parse::<u64>().is_ok())
    })
}

fn offer_time(msg: Option<&str>, dispatched: &str, published: i64) -> Option<i64> {
    if msg.is_some_and(|id| id.starts_with("reoffer-")) {
        // Recovery can publish long after the move journal was written.
        Some(published)
    } else {
        hgl_ai_proto::parse_stamp(dispatched).map(|at| at.timestamp())
    }
}

pub async fn load(bus: &Bus, mut lane: BuilderRecord) -> Result<Load, StoreError> {
    let mut queued = BTreeMap::new();
    let mut running = BTreeSet::new();
    if matches!(lane.state.as_str(), "active" | "draining") && lane.power.awake() {
        for delivery in bus.builder_deliveries(&lane.inbox).await? {
            let job = delivery.job;
            // A trimmed record retains a revision. Read before the record
            // so a writer between these two reads is never taken for none.
            let revision = bus.build_revision(&run_key(&job.id)).await?;
            let (run, rev) = match store::run_revision(bus, &job.id).await? {
                Some((run, _)) if run.host != lane.label => continue,
                Some((run, _)) if run.status == BuildStatus::Running => {
                    running.insert(job.id);
                    continue;
                }
                Some((run, rev)) if run.status == BuildStatus::Queued => (run, rev),
                None if revision == 0 => {
                    let mut s = super::queued(&job, &lane);
                    s.recipe_rev = job.recipe_rev;
                    s.started_at.clone_from(&delivery.dispatched_at);
                    (s, 0)
                }
                _ => continue,
            };
            // A job can return to this label. Ignore its retired
            // generations, even those still above the ACK floor.
            if super::owns_delivery(bus, &job, &lane.label, delivery.seq).await? {
                let msg = delivery.msg_id.as_deref();
                let automatic = automatic(&job.id, msg);
                let mut offered_at =
                    offer_time(msg, &delivery.dispatched_at, delivery.published_at);
                if automatic
                    && job.verdict.is_some()
                    && run.reason.as_deref() == Some(store::SHUTDOWN_REQUEUE)
                {
                    // Old shutdown writers kept the prior execution's start.
                    let history = bus.build_history(&run_key(&job.id)).await?;
                    offered_at = store::queue_origin(rev, &history)
                        .and_then(|origin| {
                            hgl_ai_proto::parse_stamp(origin.stamp(&delivery.dispatched_at))
                        })
                        .zip(offered_at)
                        .map(|(at, offer)| at.timestamp().max(offer));
                }
                queued.entry(job.id.clone()).or_insert(Queued {
                    offered_at,
                    seq: delivery.seq,
                    job,
                    run,
                    revision: rev,
                    automatic,
                });
            }
        }
    }
    lane.busy = lane.busy.max(running.len() as u32);
    Ok(Load {
        lane,
        queued: queued.into_values().collect(),
    })
}

pub async fn committed(
    bus: &Bus,
    builders: Vec<BuilderRecord>,
) -> Result<Vec<BuilderRecord>, StoreError> {
    let mut out = Vec::new();
    for lane in builders {
        out.push(load(bus, lane).await?.committed());
    }
    Ok(out)
}

/// The number of queued build IDs, independent of the list's display limit.
/// Include sent requests not yet taken, and idle platforms with zero waiting.
pub async fn queue_depth(
    bus: &Bus,
    builders: &[BuilderRecord],
) -> Result<BTreeMap<Platform, u32>, StoreError> {
    let mut depth = BTreeMap::<Platform, u32>::new();
    let mut activity = bus.build_activity(builders).await?;
    for lane in builders {
        let count = depth.entry(lane.platform).or_default();
        if let Some(jobs) = activity.pending.remove(&lane.label) {
            *count += jobs.len() as u32;
        }
    }
    for run in activity.runs {
        if run.status == BuildStatus::Queued {
            *depth.entry(run.platform).or_default() += 1;
        }
    }
    Ok(depth)
}

/// The builders heard from lately. JetStream expires each record two minutes after its
/// last heartbeat; stale timestamps are rejected on hubs retaining records for longer.
pub async fn live_builders(bus: &Bus) -> Result<Vec<BuilderRecord>, hgl_ai_bus::BusError> {
    let cutoff = hgl_ai_proto::utc_stamp(
        chrono::Utc::now() - chrono::Duration::seconds(hgl_ai_bus::HOSTS_TTL.as_secs() as i64),
    );
    Ok(bus
        .builders()
        .await?
        .into_iter()
        .filter(|b| !b.power.awake() || b.updated_at >= cutoff)
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delayed_publication_starts_a_new_offer_window() {
        let dispatch = "20261207T101500Z";
        let journal = hgl_ai_proto::parse_stamp("20261207T102100Z")
            .unwrap()
            .timestamp();
        let published = journal + 6 * 60;
        assert_eq!(
            offer_time(
                Some("reoffer-20261207-101500-aabbcc-9"),
                dispatch,
                published
            ),
            Some(published)
        );
    }
}
