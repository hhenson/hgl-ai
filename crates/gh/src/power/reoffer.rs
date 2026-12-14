//! Re-offer queued work on a free peer of the same platform (#1931).
//! The original inbox remains durable. Only the queued run CAS changes the
//! owner. Its embedded fence survives until the move journal is durable.
use super::build_err;
use crate::{Error, Result, invalid};
use hgl_ai_build_client::request::live_builders;
use hgl_ai_build_client::{
    request::{self, BuildMove, Load, Queued},
    store,
};
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_proto::{
    Kind, Note, Seat,
    build::{BuildStatus, BuilderRecord, RunRecord, builder_inbox, run_key, verdict_platform},
};
use serde::{Deserialize, Serialize};

// Freeze the validated dispatch before the run CAS. The source note can
// expire while we are down. Only a matching committed handoff authorizes
// publication, and an uncommitted cursor is discarded on recovery.
const PENDING: &str = "reoffer.pending";

#[derive(Serialize, Deserialize)]
struct Pending {
    id: String,
    revision: u64,
    through: u64,
    from: String,
    note: Note,
}

/// Finish a committed move even if the destination has since filled or
/// drained. Its normal admission and drain checks still apply. A later pass
/// can offer the queued replacement to another free peer.
pub(crate) async fn recover(bus: &Bus, sender: &Seat) -> Result<()> {
    let Some(entry) = bus.state_get(PENDING).await? else {
        return Ok(());
    };
    let pending: Pending = serde_json::from_str(&entry.value)
        .map_err(|_| invalid("invalid pending build re-offer"))?;
    hgl_ai_proto::build::check_build_id(&pending.id)?;
    let key = run_key(&pending.id);
    if let Some(raw) = bus.build_get(&key).await? {
        if raw.revision == pending.revision {
            // Interrupted before commit. Fence even a delayed CAS before
            // clearing its cursor. If that CAS won, the next pass resumes it.
            bus.build_update_revision(&key, &raw.value, raw.revision)
                .await?;
        } else {
            let current: RunRecord = serde_json::from_slice(&raw.value)
                .map_err(|_| invalid("invalid re-offered run"))?;
            if let Some(m) = current.handoff
                && m.through == pending.through
                && m.job.id == pending.id
                && m.to.as_ref() == Some(&current.summary.host)
            {
                Box::pin(publish(bus, sender, &m, pending)).await?;
            }
        }
    }
    bus.state_update(PENDING, "", entry.revision).await?;
    Ok(())
}

async fn publish(bus: &Bus, sender: &Seat, m: &BuildMove, pending: Pending) -> Result<()> {
    let (Some(from), Some(to)) = (&m.from, &m.to) else {
        return Err(invalid("incomplete build re-offer"));
    };
    let mut note = pending.note;
    if pending.from != *from
        || note.recipient != builder_inbox(to)?
        || note.kind != Kind::Build
        || m.job.worktree
        || m.job.check(&note).is_err()
        || serde_json::from_str(&note.body).ok().as_ref() != Some(&m.job)
    {
        return Err(invalid("re-offer differs from committed automatic request"));
    }
    let key = request::move_key(&m.job.id);
    let (previous, rev) = bus.state_last(&key).await?;
    if let Some(last) = &previous {
        let last: BuildMove = serde_json::from_str(&last.value)
            .map_err(|_| invalid("invalid previous build handoff"))?;
        if last != *m && !last.owns_delivery(&m.job, from, m.through) {
            return Ok(());
        }
    }
    let value = serde_json::to_string(m).map_err(|_| invalid("encoding build re-offer"))?;
    if previous.is_none_or(|e| e.value != value) {
        bus.state_replace(&key, &value, rev).await?;
    }
    note.sender = sender.clone();
    let msg_id = format!("reoffer-{}-{}", m.job.id, m.through);
    if bus
        .retained_note(Some(&note.recipient), m.through, &msg_id)
        .await?
        .is_none()
    {
        bus.send_with_id(&note, &msg_id).await?;
    }
    Ok(())
}

const GATE_WAIT_SECS: i64 = 5 * 60;

fn movable(source: &Load, q: &Queued, now: i64) -> bool {
    let s = &q.run;
    let job = &q.job;
    let lane = &source.lane;
    if !q.automatic
        || job.worktree
        || !s.builder_job
        || s.status != BuildStatus::Queued
        || s.repo != job.repo
        || s.head.as_ref() != Some(&job.head)
        || s.base != job.base
        || s.requester.as_ref() != Some(&job.requester)
        || s.platform != lane.platform
        || s.issue != (job.issue > 0).then_some(job.issue)
        || job
            .verdict
            .as_deref()
            .is_some_and(|v| verdict_platform(v) != Some(lane.platform))
        || s.reason.as_deref() == Some(store::SHUTDOWN_REQUEUE)
        || s.reason
            .as_deref()
            .is_some_and(|r| r.starts_with("attached to build "))
    {
        return false;
    }
    // A nominally free slot can be stalled in cleanup or readmission.
    // Only queued gates can outwait that reservation. Never split a rank.
    let aged_gate = job.verdict.is_some()
        && q.offered_at
            .is_some_and(|at| now.saturating_sub(at) > GATE_WAIT_SECS);
    if let Some(place) = s.queue_position {
        if source
            .queued
            .iter()
            .any(|other| other.seq != q.seq && other.run.queue_position == Some(place))
        {
            return false;
        }
        return aged_gate || !lane.ready() || place > lane.slots - lane.busy;
    }
    // Before intake, count distinct ranks ahead of this delivery. Repeated
    // subscribers on one rank need only one slot.
    aged_gate
        || !lane.ready()
        || source
            .queued
            .iter()
            .filter(|other| other.job.queue_order(other.seq) < job.queue_order(q.seq))
            .map(|other| {
                (
                    other.run.queue_position,
                    other.run.queue_position.is_none().then_some(other.seq),
                )
            })
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            >= (lane.slots - lane.busy) as usize
}

/// Reserve the restart cursor, then arbitrate with starts, queue updates and
/// cancellation at the source revision. Exposed separately to interrupt tests
/// exactly between the two durable writes and dispatch.
pub(crate) async fn commit(
    bus: &Bus,
    source: &Load,
    q: &Queued,
    dest: &BuilderRecord,
    now: i64,
) -> Result<bool> {
    let job = &q.job;
    let old = &source.lane;
    if !movable(source, q, now)
        || dest.label == old.label
        || dest.platform != old.platform
        || !dest.ready()
        || dest.waiting.is_some()
        || !request::owns_delivery(bus, job, &old.label, q.seq)
            .await
            .map_err(build_err)?
    {
        return Ok(false);
    }
    let Some(recipe) = store::recipe_get(bus, &job.repo, job.recipe_rev)
        .await
        .map_err(build_err)?
    else {
        return Ok(false);
    };
    if q.run.recipe_rev.is_some_and(|rev| rev != recipe.revision)
        || !request::eligible(&recipe.recipe, job, dest)
    {
        return Ok(false);
    }
    // Beyond the held limit there may be no run yet. Install the source
    // record first so even a restart before the move has a revision to fence.
    let revision = if q.revision == 0 {
        let bytes = serde_json::to_vec(&q.run).map_err(|_| invalid("encoding queued build"))?;
        match bus
            .build_update_revision(&run_key(&job.id), &bytes, 0)
            .await
        {
            Ok(rev) => rev,
            Err(BusError::Conflict { .. }) => return Ok(false),
            Err(e) => return Err(e.into()),
        }
    } else {
        q.revision
    };
    // Re-read the original before committing. A missing or changed
    // envelope cannot create a move. After the CAS we no longer need it.
    let (original, _) = bus
        .read_page_with_ids(std::slice::from_ref(&old.inbox), q.seq, 1)
        .await?;
    let Some((item, msg)) = original.into_iter().next() else {
        return Ok(false);
    };
    if item.seq != q.seq
        || item.note.recipient != old.inbox
        || item.note.kind != Kind::Build
        || !request::automatic(&job.id, msg.as_deref())
        || job.check(&item.note).is_err()
        || serde_json::from_str(&item.note.body).ok().as_ref() != Some(job)
        || dest.inbox != builder_inbox(&dest.label)?
    {
        return Ok(false);
    }
    let mut note = request::note(item.note.sender, dest, job).map_err(build_err)?;
    note.created_at = item.note.created_at;
    let pending = Pending {
        id: job.id.clone(),
        revision,
        through: q.seq,
        from: old.label.clone(),
        note,
    };
    let text = serde_json::to_string(&pending).map_err(|_| invalid("encoding re-offer cursor"))?;
    let cursor = bus.state_create(PENDING, &text).await?;
    // A heartbeat can change or a competing dispatch can take the last
    // spare place during the scan. Re-read before committing to the peer.
    let peer = live_builders(bus).await?.into_iter().find(|b| {
        b.label == dest.label
            && b.inbox == dest.inbox
            && b.platform == old.platform
            && b.ready()
            && b.waiting.is_none()
            && request::eligible(&recipe.recipe, job, b)
    });
    if let Some(peer) = peer {
        let fresh = request::load(bus, peer)
            .await
            .map_err(build_err)?
            .committed();
        if fresh.ready() {
            let mut summary = request::queued(job, &fresh);
            summary.started_at.clone_from(&q.run.started_at);
            summary.recipe_rev = Some(recipe.revision);
            summary.reoffered_from = Some(old.label.clone());
            let moved = RunRecord {
                summary,
                completion: None,
                handoff: Some(BuildMove {
                    through: q.seq,
                    job: job.clone(),
                    from: Some(old.label.clone()),
                    to: Some(fresh.label),
                }),
            };
            let bytes =
                serde_json::to_vec(&moved).map_err(|_| invalid("encoding re-offered run"))?;
            match bus
                .build_update_revision(&run_key(&job.id), &bytes, revision)
                .await
            {
                Ok(_) => return Ok(true),
                Err(BusError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    bus.state_update(PENDING, "", cursor).await?;
    Ok(false)
}

pub async fn sweep(bus: &Bus, sender: &Seat) -> Result<()> {
    sweep_at(bus, sender, chrono::Utc::now().timestamp()).await
}

pub(crate) async fn sweep_at(bus: &Bus, sender: &Seat, now: i64) -> Result<()> {
    Box::pin(recover(bus, sender)).await?;
    let live = live_builders(bus).await?;
    let mut lanes = Vec::new();
    for lane in &live {
        if lane.power.awake()
            && matches!(lane.state.as_str(), "active" | "draining")
            && live
                .iter()
                .any(|b| b.label != lane.label && b.platform == lane.platform && b.ready())
        {
            lanes.push(request::load(bus, lane.clone()).await.map_err(build_err)?);
        }
    }
    let mut work = Vec::new();
    for lane in &lanes {
        for q in &lane.queued {
            if movable(lane, q, now) {
                work.push((lane, q));
            }
        }
    }
    work.sort_by_key(|(_, q)| q.job.queue_order(q.seq));
    if work.is_empty() {
        return Ok(());
    }
    let mut peers =
        request::committed(bus, live.into_iter().filter(BuilderRecord::ready).collect())
            .await
            .map_err(build_err)?;
    for (source, q) in work {
        peers.sort_by_key(|b| {
            (
                u64::from(b.busy) * 1000 / b.slots.max(1) as u64,
                b.label.clone(),
            )
        });
        for dest in peers.iter_mut() {
            match Box::pin(commit(bus, source, q, dest, now)).await {
                Ok(true) => {
                    Box::pin(recover(bus, sender)).await?;
                    dest.busy += 1;
                    break;
                }
                Ok(false) => {}
                Err(Error::Bus(BusError::Conflict { .. })) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}
