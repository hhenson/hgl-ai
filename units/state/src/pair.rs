//! The service lease covers the lifetime of the event consumer, including drain.
//! The writer revision still fences individual picture writes.
use super::*;
use chrono::Duration;
use futures::{Stream, StreamExt, TryStreamExt};
use hgl_ai_kit::{Lease, LeaseError, hub::new_id, lock_acquire, lock_get};

const OWNER: &str = "doc.state.service";
const HANDOFF: &str = "doc.state.handoff";
const TTL: Duration = Duration::seconds(120);

/// Run until a stop with no replacement, or a successful handoff.
/// A failed handoff leaves this instance serving until another stop.
pub async fn serve(
    hub: Arc<dyn Hub>,
    projector: Projector,
    limit: Duration,
    stops: impl Stream<Item = ()>,
) -> Result<()> {
    let mut stops = Box::pin(stops);
    let id = new_id();
    let owner = match lock_acquire(hub.clone(), OWNER, &id, TTL).await {
        Ok(lease) => Some(lease),
        Err(LeaseError::Held { .. }) => None,
        Err(e) => return Err(e.into()),
    };
    let standby = owner.is_none();
    if standby {
        // Register before up: the old process may get its signal immediately.
        if let Some(active) = lock_get(hub.as_ref(), OWNER).await? {
            let ticket = json!({"owner":active.token,"next":id});
            match hub.doc_get(HANDOFF).await? {
                Some(d) => hub.doc_update(HANDOFF, ticket, d.revision).await?,
                None => hub.doc_create(HANDOFF, ticket).await?,
            };
        }
    }
    let (mut running, gate) = match listen(hub.clone(), &projector, standby).await {
        Ok(pair) => pair,
        Err(e) => {
            if let Some(lease) = owner {
                let _ = lease.release().await;
            }
            return Err(e.into());
        }
    };
    let mut lease = match owner {
        Some(lease) => lease,
        None => {
            let started = tokio::select! {
                biased;
                _ = running.wait(|_| false) => return Ok(running.join().await?),
                _ = stops.next() => return Ok(running.stop_in_time().await?),
                r = wait_turn(&hub,&id,&projector) => r,
            };
            match started {
                Ok(lease) => lease,
                Err(e) => {
                    let _ = running.stop_in_time().await;
                    return Err(e);
                }
            }
        }
    };
    let token = lease.record().token.clone();
    let clock = hub.clock();
    let work = async {
        activate(hub.as_ref(), &projector, gate).await?;
        while stops.next().await.is_some() {
            let until = clock.now() + limit;
            tokio::select! {
                biased;
                () = clock.until(until) => tracing::warn!("standby did not catch up in time; continuing to serve"),
                result = handoff(hub.as_ref(), &token) => match result {
                    Ok(()) => break,
                    Err(e) => tracing::warn!(%e, "handoff failed; continuing to serve"),
                }
            }
        }
        Ok(())
    };
    let result: Result<()> = tokio::select! {
        _ = running.wait(|_| false) => Ok(()),
        r = work => r,
        r = renew(&mut lease, clock.as_ref()) => {
            running.stop_unless(std::future::ready(())).await;
            return r;
        },
    };
    // Keep renewing through the last delivery. On loss, stop immediately.
    let drained = tokio::select! {
        r = running.stop_in_time() => r,
        r = renew(&mut lease, clock.as_ref()) => return r,
    };
    let released = lease.release().await;
    result?;
    drained?;
    ensure!(released?, "lost the state service lease");
    Ok(())
}

async fn renew(lease: &mut Lease, clock: &dyn hgl_ai_kit::Clock) -> Result<()> {
    loop {
        let until = lease.record().until;
        clock.until(until - TTL / 2).await;
        tokio::select! {
            () = clock.until(until) => anyhow::bail!("state service lease expired"),
            r = lease.refresh() => r?,
        }
    }
}

// Only a reply to this stop from this successor counts. A previous ready
// message can survive both a timeout and the death of the standby.
async fn handoff(hub: &dyn Hub, token: &str) -> Result<()> {
    let Some(mut ticket) = hub.doc_get(HANDOFF).await? else {
        return Ok(());
    };
    if ticket.value["owner"] != token {
        return Ok(());
    }
    let request = new_id();
    ticket.value["request"] = json!(request);
    hub.doc_update(HANDOFF, ticket.value, ticket.revision)
        .await?;
    let mut replies = hub.doc_watch(HANDOFF).await?;
    while let Some(d) = replies.try_next().await? {
        ensure!(d.value["request"] == request, "standby changed");
        if d.value["ready"] == request {
            return Ok(());
        }
    }
    anyhow::bail!("handoff watch ended")
}

async fn wait_turn(hub: &Arc<dyn Hub>, id: &str, projector: &Projector) -> Result<Lease> {
    let mut changes = hub.doc_watch(OWNER).await?;
    let clock = hub.clock();
    let released = async {
        while let Some(owner) = lock_get(hub.as_ref(), OWNER).await? {
            tokio::select! {
                () = clock.until(owner.until) => {},
                d = changes.try_next() => {d?.context("service watch ended")?;}
            }
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::select! {
        biased;
        r = released => r?,
        r = answer(hub.as_ref(),id,projector) => r?,
    }
    Ok(lock_acquire(hub.clone(), OWNER, id, TTL).await?)
}

async fn answer(hub: &dyn Hub, id: &str, projector: &Projector) -> Result<()> {
    let clock = hub.clock();
    if hub.doc_get(WRITER).await?.is_some() {
        projector.read_beside(hub).await?;
    }
    let pace = projector
        .0
        .reading
        .beside_reads
        .unwrap_or_default()
        .per_second();
    let mut requests = hub.doc_watch(HANDOFF).await?;
    while let Some(mut ticket) = requests.try_next().await? {
        ensure!(ticket.value["next"] == id, "another standby started");
        if ticket.value["request"] == ticket.value["ready"] {
            continue;
        }
        // At least one fresh round after the request. A large round may
        // itself have taken a long time, so check the tail again.
        loop {
            let round = projector.read_beside(hub).await?;
            if round.waits.is_some() {
                clock.until(clock.now() + Duration::seconds(1)).await;
            } else if round.added <= pace {
                break;
            }
        }
        ticket.value["ready"] = ticket.value["request"].clone();
        match hub.doc_update(HANDOFF, ticket.value, ticket.revision).await {
            Ok(_) | Err(HubError::Conflict { .. }) => (),
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!("handoff watch ended")
}
