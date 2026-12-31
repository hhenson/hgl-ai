//! The service lease covers the lifetime of the event consumer, including drain.
//! The writer revision still fences individual picture writes.
use super::*;
use chrono::Duration;
use futures::{Stream, StreamExt, TryStreamExt};
use hgl_ai_kit::{Clock, Lease, LeaseError, Running, hub::new_id, lock_acquire, lock_get};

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
    let (mut lease, listener) = match lock_acquire(hub.clone(), OWNER, &id, TTL).await {
        Ok(lease) => (lease, None),
        Err(LeaseError::Held { .. }) => {
            register(hub.as_ref(), &id).await?;
            let (mut running, gate) = listen(hub.clone(), &projector, true).await?;
            let turn = tokio::select! {
                biased;
                _ = running.wait(|_| false) => return Ok(running.join().await?),
                r = wait_turn(hub.as_ref(), &id, &projector, &mut stops) => r,
            };
            let acquired = match turn {
                Ok(true) => lock_acquire(hub.clone(), OWNER, &id, TTL)
                    .await
                    .map_err(anyhow::Error::from),
                Ok(false) => return Ok(running.stop_in_time().await?),
                Err(e) => Err(e),
            };
            match acquired {
                Ok(lease) => (lease, Some((running, gate))),
                Err(e) => {
                    let _ = running.stop_in_time().await;
                    return Err(e);
                }
            }
        }
        Err(e) => return Err(e.into()),
    };
    let result = own(hub, projector, limit, &mut stops, &mut lease, listener).await;
    let released = lease.release().await;
    result?;
    ensure!(released?, "lost the state service lease");
    Ok(())
}

// One renewal future spans setup, activation and drain. Always poll expiry
// before allowing work that woke in the same turn to proceed.
async fn own(
    hub: Arc<dyn Hub>,
    projector: Projector,
    limit: Duration,
    stops: &mut (impl Stream<Item = ()> + Unpin),
    lease: &mut Lease,
    listener: Option<(Running, reading::Gate)>,
) -> Result<()> {
    let token = lease.record().token.clone();
    let clock = hub.clock();
    let renew = renew(lease, clock.as_ref());
    tokio::pin!(renew);
    let cold = listener.is_none();
    let (mut running, gate) = match listener {
        Some(pair) => pair,
        None => tokio::select! {
            biased;
            r = &mut renew => return r,
            _ = stops.next() => return Ok(()),
            r = listen(hub.clone(),&projector,false) => r?,
        },
    };
    let drain = program::stop_for(Duration::seconds(60));
    let start = async {
        let current = lock_get(hub.as_ref(), OWNER).await?;
        ensure!(
            current.is_some_and(|l| l.token == token),
            "lost lease before activation"
        );
        activate(hub.as_ref(), &projector, gate).await?;
        Ok::<_, anyhow::Error>(())
    };
    let work = async {
        tokio::select! {
            biased;
            _ = stops.next(), if cold => return Ok(()),
            r = start => r?,
        }
        while stops.next().await.is_some() {
            match handoff(hub.as_ref(), &token, limit).await {
                Ok(()) => break,
                Err(e) => tracing::warn!(%e, "handoff failed; continuing to serve"),
            }
        }
        Ok(())
    };
    let result: Result<()> = tokio::select! {
        biased;
        r = &mut renew => {
            running.stop_unless(std::future::ready(())).await;
            return r;
        },
        _ = running.wait(|_| false) => Ok(()),
        r = work => r,
    };
    // Dropping a stop future detaches the runner. Let stop_unless abort
    // and join it on either lease loss or the kit's drain deadline.
    let until = clock.now() + program::stop_for(drain);
    let mut renewal = Ok(());
    let cut = async {
        tokio::select! {
            biased;
            r = &mut renew => renewal = r,
            () = clock.until(until) => tracing::warn!("state drain deadline reached"),
        }
    };
    if let Some(ended) = running.stop_unless(cut).await {
        ended?;
    }
    renewal?;
    result
}

async fn renew(lease: &mut Lease, clock: &dyn Clock) -> Result<()> {
    loop {
        let until = lease.record().until;
        clock.until(until - TTL / 2).await;
        tokio::select! {
            biased;
            () = clock.until(until) => anyhow::bail!("state service lease expired"),
            r = lease.refresh() => r?,
        }
    }
}

// Register before up. An accepted ticket belongs to the successor until
// the writer releases its lease, even if another version starts meanwhile.
async fn register(hub: &dyn Hub, id: &str) -> Result<()> {
    if let Some(active) = lock_get(hub, OWNER).await? {
        let ticket = json!({"owner":active.token,"next":id});
        match hub.doc_get(HANDOFF).await? {
            Some(d) => {
                ensure!(
                    d.value["owner"] != active.token || d.value["accepted"] != true,
                    "another standby is taking over"
                );
                hub.doc_update(HANDOFF, ticket, d.revision).await?;
            }
            None => {
                hub.doc_create(HANDOFF, ticket).await?;
            }
        }
    }
    Ok(())
}

async fn handoff(hub: &dyn Hub, token: &str, limit: Duration) -> Result<()> {
    let clock = hub.clock();
    let until = clock.now() + limit;
    let reply = tokio::select! {
        biased;
        () = clock.until(until) => anyhow::bail!("standby did not catch up in time"),
        r = ask(hub,token) => r?,
    };
    // The deadline bounds the wait, never cancels a commit in flight.
    if let Some(mut ticket) = reply {
        ticket.value["accepted"] = json!(true);
        hub.doc_update(HANDOFF, ticket.value, ticket.revision)
            .await?;
    }
    Ok(())
}

async fn ask(hub: &dyn Hub, token: &str) -> Result<Option<Doc>> {
    let Some(mut ticket) = hub.doc_get(HANDOFF).await? else {
        return Ok(None);
    };
    if ticket.value["owner"] != token {
        return Ok(None);
    }
    let request = new_id();
    ticket.value["request"] = json!(request);
    hub.doc_update(HANDOFF, ticket.value, ticket.revision)
        .await?;
    let mut replies = hub.doc_watch(HANDOFF).await?;
    while let Some(d) = replies.try_next().await? {
        ensure!(d.value["request"] == request, "standby changed");
        if d.value["ready"] == request && d.value["withdrawn"] != true {
            return Ok(Some(d));
        }
    }
    anyhow::bail!("handoff watch ended")
}

// The same revision can be accepted or withdrawn, never both. This also
// fences a ready write whose reply was lost when the stop arrived.
async fn withdraw(hub: &dyn Hub, id: &str) -> Result<bool> {
    while let Some(mut d) = hub.doc_get(HANDOFF).await? {
        if d.value["next"] != id {
            break;
        }
        if d.value["accepted"] == true {
            return Ok(false);
        }
        d.value["withdrawn"] = json!(true);
        match hub.doc_update(HANDOFF, d.value, d.revision).await {
            Err(HubError::Conflict { .. }) => continue,
            r => {
                r?;
                break;
            }
        }
    }
    Ok(true)
}

async fn wait_turn(
    hub: &dyn Hub,
    id: &str,
    projector: &Projector,
    stops: &mut (impl Stream<Item = ()> + Unpin),
) -> Result<bool> {
    let released = released(hub);
    tokio::pin!(released);
    let reason = tokio::select! {
        biased;
        _ = stops.next() => Ok(()),
        () = &mut released => return Ok(true),
        r = answer(hub,id,projector) => r,
    };
    let clock = hub.clock();
    loop {
        match withdraw(hub, id).await {
            Ok(true) => return reason.map(|_| false),
            Ok(false) => break,
            Err(e) => {
                tracing::warn!(%e,"cannot confirm withdrawal");
                tokio::select! {
                    () = &mut released => return Ok(true),
                    () = clock.until(clock.now()+Duration::seconds(1)) => {}
                }
            }
        }
    }
    // The writer accepted. Keep answering even on stop or watch failure.
    released.await;
    Ok(true)
}

async fn released(hub: &dyn Hub) {
    let clock = hub.clock();
    loop {
        match watch_owner(hub).await {
            Ok(()) => return,
            Err(e) => tracing::warn!(%e,"reopening service watch"),
        }
        clock.until(clock.now() + Duration::seconds(1)).await;
    }
}

async fn watch_owner(hub: &dyn Hub) -> Result<()> {
    let mut changes = hub.doc_watch(OWNER).await?;
    let clock = hub.clock();
    while let Some(owner) = lock_get(hub, OWNER).await? {
        tokio::select! {
            () = clock.until(owner.until) => {},
            d = changes.try_next() => {d?.context("service watch ended")?;}
        }
    }
    Ok(())
}

async fn answer(hub: &dyn Hub, id: &str, projector: &Projector) -> Result<()> {
    let clock = hub.clock();
    if hub.doc_get(WRITER).await?.is_some() {
        projector.read_beside(hub).await?;
    }
    let mut requests = hub.doc_watch(HANDOFF).await?;
    while let Some(mut ticket) = requests.try_next().await? {
        ensure!(ticket.value["next"] == id, "another standby started");
        if ticket.value["accepted"] == true {
            return std::future::pending().await;
        }
        if ticket.value["request"] == ticket.value["ready"] {
            continue;
        }
        loop {
            let round = projector.read_beside(hub).await?;
            if round.waits.is_some() {
                clock.until(clock.now() + Duration::seconds(1)).await;
            } else if projector.caught_up(hub).await? {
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
