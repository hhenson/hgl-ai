//! Coordinator recovery of a sleep-capable service. No GitHub reads are required.
use std::time::Duration;

use crate::{Error, Result, Settings, invalid};
use hgl_ai_build::{driver, request, store};
use hgl_ai_bus::{
    Bus,
    power::{ActiveBuild, DisplacedTree, PowerEntry, ServiceRecord},
};
use hgl_ai_proto::{Kind, Note, build::BuilderRecord};

pub async fn run(bus: &Bus, settings: &Settings, hub: Option<(&str, bool)>) {
    loop {
        if let Some((host, portable)) = hub
            && let Err(e) = bus
                .main_event(
                    host,
                    portable,
                    "coordinator",
                    hgl_ai_bus::power::PowerEvent::Heartbeat,
                    chrono::Utc::now().timestamp(),
                )
                .await
        {
            tracing::warn!("main node heartbeat: {e}");
        }
        if let Err(e) = reconcile(bus, settings, chrono::Utc::now().timestamp()).await {
            tracing::warn!("power recovery: {e}");
        }
        tokio::time::sleep(crate::tasks::TASKS_EVERY).await;
    }
}

/// A pass can be restarted after each write. A wake that wins the revision race
/// before expiry invalidates the entire recovery decision.
pub async fn reconcile(bus: &Bus, settings: &Settings, now: i64) -> Result<()> {
    let (held, rev) = bus.state_last("power").await?;
    let mut projection = Vec::new();
    let mut failure = None;
    for node in bus.main_nodes().await? {
        bus.main_check(&node.host, now).await?;
        if node.last_seen().is_some() {
            projection.push(ServiceRecord::Bridge(node.record()));
        }
        if let Some(alarm) = node.alerts.first()
            && let Err(e) = report_main(bus, settings, &node.host, alarm).await
        {
            failure = Some(e);
        }
    }
    for mut entry in bus.power_entries().await? {
        if entry.presence.released && entry.presence.recovery.as_ref().is_some_and(Vec::is_empty) {
            bus.state_update(&entry.key, "", entry.revision).await?;
            continue;
        }
        if entry.expired(now)
            && !entry.presence.released
            && let Err(e) = recover(bus, settings, &mut entry, now).await
        {
            failure = Some(e);
        }
        if !entry.effective(now).awake() && !entry.expired(now) {
            for claim in &entry.presence.claims {
                bus.confirm_power_claim(claim).await?;
            }
        }
        if !entry.presence.released {
            projection.push(entry.advertised(now));
        }
    }
    let text = if projection.is_empty() {
        String::new()
    } else {
        serde_json::to_string(&projection).map_err(|_| invalid("encoding power status"))?
    };
    if held.as_ref().map_or("", |e| &e.value) != text {
        bus.state_update("power", &text, rev).await?;
    }
    failure.map_or(Ok(()), Err)
}

async fn report_main(
    bus: &Bus,
    settings: &Settings,
    host: &str,
    alarm: &hgl_ai_bus::main_node::MainAlarm,
) -> Result<()> {
    use hgl_ai_owner::{Status, event::status_subject};
    let subject = status_subject();
    let Some(mut after) = alarm.after else {
        let last = bus.owner_event_last(&subject).await?.map_or(0, |e| e.seq);
        bus.main_reported(host, alarm.id, None, Some(last)).await?;
        return Ok(());
    };
    let why = if alarm.explicit {
        "reported sleep"
    } else {
        "stopped sending heartbeats"
    };
    let body = format!(
        "Main node {host} {why}. Keep it awake. (power incident {})",
        alarm.id
    );
    loop {
        if let Some(e) = bus.owner_event_next(&subject, after).await? {
            if serde_json::from_slice::<Status>(&e.payload)
                .is_ok_and(|s| s.sender == settings.coord_seat && s.body == body)
            {
                bus.main_reported(host, alarm.id, Some(after), None).await?;
                return Ok(());
            }
            bus.main_reported(host, alarm.id, Some(after), Some(e.seq))
                .await?;
            after = e.seq;
        } else {
            let checkpoint = if after == 0 {
                None
            } else {
                Status::checkpoint(&bus.owner_event_at(after).await?.payload)
            };
            match hgl_ai_owner::status_post_after(
                bus,
                &settings.coord_seat,
                &body,
                checkpoint,
                after,
            )
            .await
            {
                Ok(_) | Err(hgl_ai_owner::Error::Bus(hgl_ai_bus::BusError::Conflict { .. })) => {
                    continue;
                }
                Err(_) => return Err(invalid("publishing main node power alert")),
            }
        }
    }
}

async fn recover(bus: &Bus, settings: &Settings, entry: &mut PowerEntry, now: i64) -> Result<()> {
    if entry.presence.recovery.is_none() {
        let trees = match &entry.presence.member {
            ServiceRecord::Bridge(h) => bus
                .trees()
                .await?
                .iter()
                .filter(|t| t.host == h.host && h.seats.iter().any(|s| s.seat == t.seat))
                .map(DisplacedTree::from)
                .collect(),
            ServiceRecord::Builder(_) => vec![],
        };
        entry.presence.power = entry.effective(now);
        entry.presence.recovery = Some(trees);
        entry.revision = bus
            .power_save(&entry.key, &entry.presence, entry.revision)
            .await?;
    }
    for claim in &entry.presence.claims {
        if let Some(s) = bus.power_claim(claim).await?
            && !s.release_unchanged().await?
        {
            return Err(invalid("sleep claim changed during release"));
        }
    }
    for (index, tree) in entry.presence.recovery.iter().flatten().enumerate() {
        let id = format!("{}-tree-{index}", entry.key);
        let mut note = Note::new(
            settings.coord_seat.clone(),
            settings.controller.clone(),
            Kind::Note,
            format!(
                "[coord] Sleep grace expired for {} on {}#{}. Check current ownership and reassign from the pushed branch.",
                tree.seat, tree.task.repo, tree.task.issue
            ),
        );
        note.repo = Some(tree.task.repo.clone());
        note.issue = tree.task.issue;
        // Only retire work accepted by the old incarnation. A new assignment
        // queued during sleep can predate the recovery notice.
        let turn = match &entry.presence.member {
            ServiceRecord::Bridge(h) => h
                .seats
                .iter()
                .find(|s| s.seat == tree.seat)
                .and_then(|s| s.turn.as_ref())
                .filter(|t| t.task.as_ref() == Some(&tree.task) && t.review == tree.review)
                .and_then(|t| t.through),
            ServiceRecord::Builder(_) => None,
        };
        if let Some(through) = tree.seq.max(tree.handoff_seq).max(turn) {
            bus.ended_put(&tree.seat, &tree.task, through.saturating_add(1))
                .await?;
        }
        publish_once(bus, &note, &id).await?;
    }
    if entry.presence.recovery.as_ref().is_some_and(Vec::is_empty)
        && entry.presence.jobs.is_empty()
        && !entry.presence.claims.is_empty()
    {
        let service = match &entry.presence.member {
            ServiceRecord::Bridge(h) => &h.host,
            ServiceRecord::Builder(b) => &b.label,
        };
        let notice = Note::new(
            settings.coord_seat.clone(),
            settings.controller.clone(),
            Kind::Note,
            format!("[coord] Sleep grace expired for {service}. Released its idle claims."),
        );
        publish_once(bus, &notice, &format!("{}-idle", entry.key)).await?;
    }
    if let ServiceRecord::Builder(builder) = &entry.presence.member {
        for active in &entry.presence.jobs {
            recover_build(bus, settings, builder, active).await?;
        }
    }
    entry.presence.released = true;
    entry.revision = bus
        .power_save(&entry.key, &entry.presence, entry.revision)
        .await?;
    Ok(())
}

async fn publish_once(bus: &Bus, note: &Note, id: &str) -> Result<u64> {
    if let Some(sent) = bus.retained_note(Some(&note.recipient), 1, id).await? {
        return Ok(sent.seq);
    }
    Ok(bus.send_with_id(note, id).await?.seq)
}

async fn recover_build(
    bus: &Bus,
    s: &Settings,
    old: &BuilderRecord,
    active: &ActiveBuild,
) -> Result<()> {
    let job = &active.job;
    let note = request::note(s.coord_seat.clone(), old, job).map_err(build_err)?;
    job.check(&note)
        .map_err(|_| invalid("invalid displaced build"))?;
    let previous = request::movement(bus, &job.id).await.map_err(build_err)?;
    if let Some((m, _)) = &previous
        && (m.through > active.seq || m.job != *job)
    {
        return Ok(());
    }
    let dest = if let Some((m, _)) = &previous
        && m.through == active.seq
    {
        m.to.clone()
    } else {
        let run = store::run_get(bus, &job.id).await.map_err(build_err)?;
        if run.as_ref().is_some_and(|s| {
            s.id != job.id
                || s.repo != job.repo
                || s.head.as_ref() != Some(&job.head)
                || s.base != job.base
                || s.platform != old.platform
                || (s.host != old.label && s.status != hgl_ai_proto::build::BuildStatus::Queued)
        }) {
            return Ok(());
        }
        // Verify the original envelope before making another build request.
        let original = bus
            .read_notes(
                std::slice::from_ref(&old.inbox),
                active.seq,
                1,
                Duration::ZERO,
            )
            .await?;
        let verified = original.first().is_some_and(|n| {
            n.seq == active.seq
                && n.note.kind == Kind::Build
                && n.note.recipient == old.inbox
                && serde_json::from_str(&n.note.body).ok().as_ref() == Some(job)
                && job.check(&n.note).is_ok()
        });
        if original.first().is_some_and(|n| n.seq == active.seq) && !verified {
            return Err(invalid("displaced build differs from retained envelope"));
        }
        if let Some(done) = run.filter(|s| s.status.is_final()) {
            if verified {
                publish_result(bus, old, active, &done).await?;
            }
            return Ok(());
        }
        let mut builders = bus.builders().await?;
        builders.retain(|b| b.label != old.label && b.reachable);
        let selected = request::choose(&builders, old.platform, None).filter(|_| verified);
        let to = selected.map(|b| b.label);
        let movement = request::BuildMove {
            through: active.seq,
            job: job.clone(),
            to: to.clone(),
        };
        let value =
            serde_json::to_string(&movement).map_err(|_| invalid("encoding build handoff"))?;
        bus.state_update(
            &request::move_key(&job.id),
            &value,
            previous.map_or(0, |(_, r)| r),
        )
        .await?;
        to
    };
    let id = format!("sleep-build-{}", active.seq);
    let message = if let Some(dest) = dest {
        let mut next = note;
        next.recipient = hgl_ai_proto::build::builder_inbox(&dest)?;
        publish_once(bus, &next, &id).await?;
        format!("asked again on {dest}")
    } else {
        let summary = match store::run_get(bus, &job.id).await.map_err(build_err)? {
            Some(s) if s.status.is_final() => s,
            _ => {
                let summary = driver::not_run(
                    request::queued(job, old),
                    "sleep grace expired; no replacement builder available",
                );
                store::run_put(bus, &summary).await.map_err(build_err)?;
                summary
            }
        };
        publish_result(bus, old, active, &summary).await?;
        "not run".into()
    };
    let alert = Note::new(
        s.coord_seat.clone(),
        s.controller.clone(),
        Kind::Note,
        format!(
            "[coord] Build {} on {} exceeded sleep grace; {message}.",
            job.id, old.label
        ),
    );
    publish_once(bus, &alert, &format!("{id}-notice")).await?;
    Ok(())
}

async fn publish_result(
    bus: &Bus,
    old: &BuilderRecord,
    active: &ActiveBuild,
    summary: &hgl_ai_proto::build::Summary,
) -> Result<()> {
    let job = &active.job;
    for to in std::iter::once(&job.reply_to).chain(job.notify.as_ref()) {
        store::publish_receipt(bus, &old.inbox, to, summary, job.issue, Some(active.seq))
            .await
            .map_err(build_err)?;
    }
    Ok(())
}

fn build_err(e: store::StoreError) -> Error {
    match e {
        store::StoreError::Bus(b) => Error::Bus(b),
        _ => invalid("recovering displaced build"),
    }
}
