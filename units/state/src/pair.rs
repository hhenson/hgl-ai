//! The service lease covers the lifetime of the event consumer, including drain.
//! The writer revision still fences individual picture writes.
use super::*;
use chrono::Duration;
use futures::{Stream, StreamExt, TryStreamExt};
use hgl_ai_kit::{
    Clock, Lease, LeaseError, Revisions, Running, hub::new_id, lock_acquire, lock_get,
};

const OWNER: &str = "doc.state.service";
const HANDOFF: &str = "doc.state.handoff";
/// How far the standby is, for the writer that waits for it.
const PROGRESS: &str = "doc.state.handoff.progress";
const TTL: Duration = Duration::seconds(120);
/// Without a limit: how long the writer waits for a standby that gets no further. Also for
/// one of a version that tells no progress.
const STALLED: Duration = Duration::hours(2);

/// Run until a stop with no replacement, or a successful handoff.
/// A failed handoff leaves this instance serving until another stop.
/// Without a limit it waits as long as the standby gets on with its reading.
pub async fn serve(
    hub: Arc<dyn Hub>,
    projector: Projector,
    limit: impl Into<Option<Duration>>,
    stops: impl Stream<Item = ()>,
) -> Result<()> {
    let limit = limit.into();
    let mut stops = Box::pin(stops.fuse());
    let id = new_id();
    let (mut lease, listener) = match lock_acquire(hub.clone(), OWNER, &id, TTL).await {
        Ok(lease) => (lease, None),
        Err(LeaseError::Held { .. }) => {
            register(hub.as_ref(), &id).await?;
            let Some(mut listener) = wait_turn(&hub, &id, &projector, &mut stops).await? else {
                return Ok(());
            };
            let acquire = lock_acquire(hub.clone(), OWNER, &id, TTL);
            tokio::pin!(acquire);
            loop {
                tokio::select! {
                    biased;
                    result = &mut acquire => match result {
                        Ok(lease) => break (lease, Some(listener)),
                        Err(e) => {
                            let _ = listener.0.stop_in_time().await;
                            return Err(e.into());
                        }
                    },
                    () = recover(&hub, &projector, &mut listener) => {}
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
    limit: Option<Duration>,
    stops: &mut (impl Stream<Item = ()> + Unpin),
    lease: &mut Lease,
    listener: Option<(Running, reading::Gate)>,
) -> Result<()> {
    let token = lease.record().token.clone();
    let clock = hub.clock();
    let renew = renew(lease, clock.as_ref());
    tokio::pin!(renew);
    let cold = listener.is_none();
    let mut listener = match listener {
        Some(pair) => pair,
        None => tokio::select! {
            biased;
            r = &mut renew => return r,
            _ = stops.next() => return Ok(()),
            r = listen(hub.clone(),&projector,false) => r?,
        },
    };
    let start = async {
        let current = lock_get(hub.as_ref(), OWNER).await?;
        ensure!(
            current.is_some_and(|l| l.token == token),
            "lost lease before activation"
        );
        projector.load(hub.as_ref()).await
    };
    let work = async {
        // Keep the in-memory picture and the same writer claim in flight
        // while replacing a failed standby listener. Only its new gate opens.
        tokio::pin!(start);
        loop {
            tokio::select! {
                biased;
                _ = stops.next(), if cold => return Ok(()),
                _ = listener.0.wait(|_| false) => {
                    if cold {
                        return Ok(());
                    }
                    replace_listener(&hub, &projector, &mut listener).await;
                }
                r = &mut start => { r?; break; }
            }
        }
        if !cold {
            // Stops queued during committed transfer belong to the standby.
            // A spent Tokio budget must not hide a pending SIGTERM here.
            while let std::task::Poll::Ready(Some(())) =
                futures::poll!(tokio::task::unconstrained(stops.next()))
            {}
        }
        open_listener(hub.as_ref(), &projector, &listener.1).await?;
        let shutdown = async {
            while stops.next().await.is_some() {
                match handoff(hub.as_ref(), &token, limit).await {
                    Ok(accepted) => {
                        if accepted {
                            projector.0.reading.handoff_failed(None);
                        }
                        break;
                    }
                    Err(e) => {
                        tracing::warn!(%e, "handoff failed; continuing to serve");
                        projector.0.reading.handoff_failed(Some(&format!("{e:#}")));
                    }
                }
            }
        };
        tokio::select! {
            biased;
            _ = listener.0.wait(|_| false) => (),
            () = shutdown => (),
        }
        Ok(())
    };
    let result: Result<()> = tokio::select! {
        biased;
        r = &mut renew => {
            listener.0.stop_unless(std::future::ready(())).await;
            return r;
        },
        r = work => r,
    };
    // The kit cuts work at its configured deadline and waits for returns.
    // Only lease loss aborts and joins the entire runner, including cleanup.
    let mut renewal = Ok(());
    let lost = async { renewal = renew.await };
    if let Some(ended) = listener.0.stop_in_time_unless(lost).await {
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

async fn handoff(hub: &dyn Hub, token: &str, limit: Option<Duration>) -> Result<bool> {
    let clock = hub.clock();
    let mut until = clock.now() + limit.unwrap_or(STALLED);
    let request = new_id();
    let (mut progress, mut furthest) = (None, reading::Furthest::default());
    let reply = {
        let asked = ask(hub, token, &request);
        tokio::pin!(asked);
        loop {
            tokio::select! {
                biased;
                () = clock.until(until) => anyhow::bail!("standby did not catch up in time"),
                r = &mut asked => break r?,
                () = moved(hub, &request, &mut furthest, &mut progress), if limit.is_none() => {
                    until = clock.now() + STALLED;
                }
            }
        }
    };
    // The deadline bounds the wait, never cancels a commit in flight.
    if let Some(mut ticket) = reply {
        ticket.value["accepted"] = json!(true);
        if let Err(error) = hub
            .doc_update(HANDOFF, ticket.value.clone(), ticket.revision)
            .await
        {
            // The acknowledgement can be lost after the CAS. Only this exact
            // offer and acceptance authorize release. Keep serving meanwhile.
            loop {
                match hub.doc_get(HANDOFF).await {
                    Ok(Some(current)) if current.value == ticket.value => break,
                    Ok(_) => return Err(error.into()),
                    Err(e) => tracing::warn!(%e, "cannot confirm handoff acceptance"),
                }
                clock.until(clock.now() + Duration::seconds(1)).await;
            }
        }
        return Ok(true);
    }
    Ok(false)
}

/// Once the standby has told for `request` that it is further than each time before. A watch
/// that is opened again gives the last word once more, which then counts for nothing.
async fn moved(
    hub: &dyn Hub,
    request: &str,
    furthest: &mut reading::Furthest,
    progress: &mut Option<Revisions>,
) {
    let clock = hub.clock();
    loop {
        let told = match progress {
            Some(told) => told.try_next().await.and_then(|told| {
                told.ok_or_else(|| HubError::Invalid("the watch of the progress ended".into()))
            }),
            None => match hub.doc_watch(PROGRESS).await {
                Ok(told) => {
                    *progress = Some(told);
                    continue;
                }
                Err(e) => Err(e),
            },
        };
        match told {
            Ok(told) => {
                // The word for another request is of another wait, or of another standby.
                if told.value["request"] == request
                    && let Ok(told) = serde_json::from_value(told.value["progress"].clone())
                    && furthest.take(told)
                {
                    return;
                }
                continue;
            }
            Err(e) => tracing::warn!(%e, "cannot see how far the standby is"),
        }
        *progress = None;
        clock.until(clock.now() + Duration::seconds(1)).await;
    }
}

/// Take each minute the pace that the rules have by then, as a first round can be long. Tell
/// a writer that waits how far the round is, if that has changed.
async fn tell(hub: &dyn Hub, id: &str, projector: &Projector) -> std::convert::Infallible {
    let clock = hub.clock();
    let mut told = Value::Null;
    loop {
        clock.until(clock.now() + Duration::minutes(1)).await;
        let Some(progress) = projector.progress(hub).await else {
            continue;
        };
        let written = async {
            let ticket = hub.doc_get(HANDOFF).await?.map(|d| d.value);
            let Some(ticket) = ticket.filter(|t| t["next"] == id && t["request"].is_string())
            else {
                return Ok(());
            };
            let value = json!({"next":id,"request":ticket["request"],"progress":progress});
            if value == told {
                return Ok(());
            }
            match hub.doc_get(PROGRESS).await? {
                Some(d) => hub.doc_update(PROGRESS, value.clone(), d.revision).await?,
                None => hub.doc_create(PROGRESS, value.clone()).await?,
            };
            told = value;
            Ok::<_, HubError>(())
        };
        if let Err(e) = written.await {
            tracing::warn!(%e, "cannot tell the progress of the standby");
        }
    }
}

async fn ask(hub: &dyn Hub, token: &str, request: &str) -> Result<Option<Doc>> {
    let Some(mut ticket) = hub.doc_get(HANDOFF).await? else {
        return Ok(None);
    };
    // Never replace a request that this owner already accepted.
    if ticket.value["owner"] != token || ticket.value["accepted"] == true {
        return Ok(None);
    }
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
    hub: &Arc<dyn Hub>,
    id: &str,
    projector: &Projector,
    stops: &mut (impl Stream<Item = ()> + Unpin),
) -> Result<Option<(Running, reading::Gate)>> {
    let mut listener = listen(hub.clone(), projector, true).await?;
    let released = released(hub.as_ref());
    tokio::pin!(released);
    let clock = hub.clock();
    let mut committed = false;
    loop {
        // A failed runner must withdraw just as a deliberate stop would.
        // After acceptance only the listener can be replaced, not the standby.
        let reason = tokio::select! {
            biased;
            _ = listener.0.wait(|_| false) => None,
            _ = stops.next(), if !committed => Some(Ok(())),
            () = &mut released => return Ok(Some(listener)),
            r = answer(hub.as_ref(),id,projector), if !committed => Some(r),
            never = tell(hub.as_ref(),id,projector), if !committed => match never {},
        };
        while !committed {
            match withdraw(hub.as_ref(), id).await {
                Ok(true) => {
                    listener.0.stop_in_time().await?;
                    return reason.unwrap_or(Ok(())).map(|_| None);
                }
                Ok(false) => committed = true,
                Err(e) => {
                    tracing::warn!(%e, "cannot confirm withdrawal");
                    clock.until(clock.now() + Duration::seconds(1)).await;
                }
            }
        }
        if reason.is_none() {
            replace_listener(hub, projector, &mut listener).await;
        }
    }
}

async fn recover(
    hub: &Arc<dyn Hub>,
    projector: &Projector,
    listener: &mut (Running, reading::Gate),
) {
    listener.0.wait(|_| false).await;
    replace_listener(hub, projector, listener).await;
}

async fn replace_listener(
    hub: &Arc<dyn Hub>,
    projector: &Projector,
    listener: &mut (Running, reading::Gate),
) {
    let clock = hub.clock();
    loop {
        match listen(hub.clone(), projector, true).await {
            Ok(pair) => {
                let (ended, _) = std::mem::replace(listener, pair);
                if let Err(e) = ended.join().await {
                    tracing::warn!(%e,"committed standby lost its listener");
                }
                return;
            }
            Err(e) => tracing::warn!(%e,"cannot restore standby listener"),
        }
        clock.until(clock.now() + Duration::seconds(1)).await;
    }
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
