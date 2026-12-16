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

/// Compare sequence numbers only within their original notes stream. The
/// checkpoint keeps the first binding through tree republishes and heartbeats,
/// even while a matching end suppresses a registration awaiting cleanup.
pub(in crate::routing) struct Registered {
    pub trees: Vec<TreeRecord>,
    pub hosts: Vec<HostRecord>,
    pub origins: capacity::Registrations,
}

impl Registered {
    pub fn holders(&self, repo: &str, issue: u64) -> Vec<Seat> {
        crate::routing::worker::holding_seats(
            &self.trees,
            &self.hosts,
            repo,
            issue,
            &BTreeMap::new(),
        )
    }
}

pub(in crate::routing) async fn registered(
    bus: &Bus,
    trees: &[TreeRecord],
    hosts: &[HostRecord],
    stream: &str,
    only: Option<(&str, u64)>,
) -> Result<Registered> {
    let start = created(stream)?;
    let previous = bus
        .state_get(KEY)
        .await?
        .map(|entry| serde_json::from_str::<Snapshot>(&entry.value))
        .transpose()
        .map_err(|_| crate::invalid("unreadable capacity checkpoint"))?
        .unwrap_or_default()
        .registrations;
    let mut origins = BTreeMap::new();
    let matches = |task: &hgl_ai_proto::TaskKey| {
        only.is_none_or(|(repo, issue)| task.issue == issue && task.repo.eq_ignore_ascii_case(repo))
    };
    let mut live = Vec::new();
    for t in trees.iter().filter(|t| !t.review && matches(&t.task)) {
        let seq = t.handoff_seq.max(t.seq);
        let key = t.key();
        let id =
            serde_json::to_string(&("tree", &key, &t.created_at, t.seq, t.handoff_seq)).unwrap();
        let origin = registration(
            bus,
            &t.seat,
            &t.task,
            seq,
            start,
            previous.get(&id),
            bus.tree_written_at(&key),
        )
        .await?;
        origins.insert(id, origin.map(|s| s.to_string()));
        let Some(origin) = origin else { continue };
        let mut t = t.clone();
        if origin < start {
            t.seq = Some(0);
            t.handoff_seq = None;
        }
        live.push(t);
    }
    let mut hosts = hosts.to_vec();
    for host in &mut hosts {
        let key = host.key();
        for seat in &mut host.seats {
            let Some(turn) = seat.turn.as_mut().filter(|t| !t.review) else {
                continue;
            };
            let Some(task) = turn.task.as_ref().filter(|t| matches(t)) else {
                continue;
            };
            let id =
                serde_json::to_string(&("turn", &key, &seat.seat, task, &turn.started_at)).unwrap();
            let origin = registration(
                bus,
                &seat.seat,
                task,
                turn.through,
                start,
                previous.get(&id),
                bus.host_written_at(&key),
            )
            .await?;
            origins.insert(id, origin.map(|s| s.to_string()));
            match origin {
                None => seat.turn = None,
                Some(s) if s < start => turn.through = Some(0),
                Some(_) => {}
            }
        }
    }
    Ok(Registered {
        trees: live,
        hosts,
        origins,
    })
}

async fn registration(
    bus: &Bus,
    seat: &Seat,
    task: &hgl_ai_proto::TaskKey,
    seq: Option<u64>,
    start: i128,
    previous: Option<&Option<String>>,
    written: impl Future<Output = hgl_ai_bus::Result<Option<i128>>>,
) -> Result<Option<i128>> {
    let origin = match previous {
        Some(None) => return Ok(None),
        Some(Some(stream)) => created(stream)?,
        // The KV write can prove a registration predates this stream even
        // on the first observation, without trusting the bridge's clock.
        None if written.await?.is_some_and(|at| at < start) => 0,
        None => start,
    };
    if let Some((end, at)) = bus.ended_marker(seat, task).await?
        && ((origin < start && at >= start) || (at >= origin && end >= seq.unwrap_or(0)))
    {
        return Ok(None);
    }
    Ok(Some(origin))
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
