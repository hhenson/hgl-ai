//! Reconcile the durable capacity cursor with the notes stream and bridge markers.
use super::*;

#[cfg(all(test, feature = "integration-tests"))]
mod live_tests;

pub(super) fn created(stream: &str) -> Result<i128> {
    stream
        .parse()
        .map_err(|_| crate::invalid("invalid notes stream identity"))
}

pub(super) async fn check_stream(bus: &Bus, stream: &str) -> Result<()> {
    if bus.notes_tail().await?.0 != stream {
        return Err(crate::invalid("notes stream changed during admission"));
    }
    Ok(())
}

pub(super) async fn restore(bus: &Bus, stream: &str) -> Result<(Vec<Assignment>, u64)> {
    let Some(entry) = bus.state_get(KEY).await? else {
        return Ok((Vec::new(), 0));
    };
    let prior: Snapshot = serde_json::from_str(&entry.value)
        .map_err(|_| crate::invalid("unreadable capacity checkpoint"))?;
    if prior.stream == stream {
        return Ok((prior.pending, prior.through));
    }
    let start = created(stream)?;
    if prior.stream.is_empty() && entry.created_nanos >= start {
        // Legacy checkpoint. Recover reservations but replay the retained notes.
        return Ok((prior.pending, 0));
    }
    let previous = if prior.stream.is_empty() {
        0
    } else {
        created(&prior.stream)?
    };
    let mut kept = Vec::new();
    for mut a in prior.pending {
        // The old inbox no longer exists. Admit only completed deliveries
        // from that stream, and never compare its cursor with the new one.
        if a.in_flight
            && !bus
                .assign_done_marker(&a.seat, &a.task)
                .await?
                .is_some_and(|(seq, at)| seq == a.seq && (previous..start).contains(&at))
        {
            continue;
        }
        if bus
            .ended_marker(&a.seat, &a.task)
            .await?
            .is_some_and(|(seq, at)| at >= start || (at >= previous && seq >= a.seq))
        {
            continue;
        }
        // Surviving work predates every note in this stream.
        a.in_flight = false;
        a.seq = 0;
        kept.push(a);
    }
    Ok((kept, 0))
}

pub(super) async fn reservations(
    bus: &Bus,
    hosts: &[HostRecord],
    pending: &[Assignment],
    stream: &str,
) -> Result<Vec<Assignment>> {
    let (current, first, _) = bus.notes_window().await?;
    if current != stream {
        return Err(crate::invalid("notes stream changed during admission"));
    }
    let start = created(stream)?;
    let mut settled = BTreeMap::new();
    let mut by_task = BTreeMap::<_, Vec<_>>::new();
    for a in pending.iter().filter(|a| implementor(hosts, &a.seat)) {
        if a.in_flight && !settled.contains_key(&a.seat) {
            let floor = bus.inbox_settled_through(&a.seat).await?.unwrap_or(0);
            settled.insert(&a.seat, floor);
        }
        by_task.entry((&a.seat, &a.task)).or_default().push(a);
    }
    let mut queued = Vec::new();
    for ((seat, task), mut generations) in by_task {
        // Settlement alone cannot distinguish a terminated note from a
        // clean turn whose tree has disappeared. Read completion after it.
        let done = if generations.iter().any(|a| a.in_flight) {
            bus.assign_done_marker(seat, task)
                .await?
                .filter(|(_, at)| *at >= start)
                .map(|(seq, _)| seq)
        } else {
            None
        };
        let end = bus
            .ended_marker(seat, task)
            .await?
            .filter(|(_, at)| *at >= start)
            .map(|(seq, _)| seq);
        generations.sort_by_key(|a| std::cmp::Reverse(a.seq));
        for a in generations {
            if end.is_some_and(|seq| seq >= a.seq) {
                break;
            }
            if !a.in_flight || done == Some(a.seq) {
                queued.push(Assignment {
                    in_flight: false,
                    ..a.clone()
                });
                // An admitted generation covers its predecessors, never its successors.
                break;
            }
            if a.seq >= first && a.seq > settled[seat] {
                queued.push(a.clone());
            }
        }
    }
    Ok(queued)
}
