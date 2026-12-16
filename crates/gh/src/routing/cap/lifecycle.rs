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
        let origin = a.stream.unwrap_or(previous);
        // The old inbox no longer exists. Admit only completed deliveries
        // from that stream, and never compare its cursor with the new one.
        if a.in_flight
            && !bus
                .assign_done_marker(&a.seat, &a.task)
                .await?
                .is_some_and(|(seq, at)| (at, seq) == (origin, a.seq))
        {
            continue;
        }
        if bus
            .ended_marker(&a.seat, &a.task)
            .await?
            .is_some_and(|(seq, at)| (at, seq) >= (origin, a.seq))
        {
            continue;
        }
        // Preserve the original position across any number of replacements.
        a.in_flight = false;
        a.stream = Some(origin);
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

pub(super) fn origin(origins: &capacity::Registrations, id: &str) -> Option<i128> {
    origins.get(id)?.as_ref()?.parse().ok()
}

pub(super) fn tree_position(origins: &capacity::Registrations, t: &TreeRecord) -> (i128, u64) {
    (
        origin(origins, &capacity::tree_id(t)).unwrap_or(0),
        t.handoff_seq.max(t.seq).unwrap_or(0),
    )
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
        .unwrap_or_default();
    let mut origins = BTreeMap::new();
    let matches = |task: &hgl_ai_proto::TaskKey| {
        only.is_none_or(|(repo, issue)| task.issue == issue && task.repo.eq_ignore_ascii_case(repo))
    };
    let mut live = Vec::new();
    let mut newest = BTreeMap::new();
    let prior_stream = if previous.stream.is_empty() {
        0
    } else {
        created(&previous.stream)?
    };
    for a in previous
        .pending
        .iter()
        .filter(|a| !a.in_flight && matches(&a.task))
    {
        let position = (a.stream.unwrap_or(prior_stream), a.seq);
        let latest = newest.entry(a.task.clone()).or_insert(position);
        *latest = (*latest).max(position);
    }
    for t in trees.iter().filter(|t| !t.review && matches(&t.task)) {
        let seq = t.handoff_seq.max(t.seq);
        let key = t.key();
        let id = capacity::tree_id(t);
        let origin = registration(
            bus,
            &t.seat,
            &t.task,
            seq,
            start,
            previous.registrations.get(&id),
            bus.tree_stream(&key, &id, start),
        )
        .await?;
        origins.insert(id, origin.map(|s| s.to_string()));
        let Some(origin) = origin else { continue };
        let position = (origin, seq.unwrap_or(0));
        let latest = newest.entry(t.task.clone()).or_insert(position);
        *latest = (*latest).max(position);
        live.push(t.clone());
    }
    // Select the successor before exporting any holder or checkpoint. A
    // lower sequence in a later stream wins over every earlier handoff.
    live.retain(|t| {
        let current = newest[&t.task] == tree_position(&origins, t);
        if !current {
            // Removing the successor later does not undo a proven handoff.
            origins.insert(capacity::tree_id(t), None);
        }
        current
    });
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
            let id = capacity::turn_id(&key, &seat.seat, turn);
            let origin = registration(
                bus,
                &seat.seat,
                task,
                turn.through,
                start,
                previous.registrations.get(&id),
                bus.turn_stream(&key, &id, start),
            )
            .await?;
            origins.insert(id, origin.map(|s| s.to_string()));
            if origin.is_none() {
                seat.turn = None;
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
        None => written.await?.unwrap_or(start),
    };
    if let Some((end, at)) = bus.ended_marker(seat, task).await?
        && (at.min(start), end) >= (origin, seq.unwrap_or(0))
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
                .map(|(seq, at)| (at.min(start), seq))
        } else {
            None
        };
        let end = bus
            .ended_marker(seat, task)
            .await?
            .map(|(seq, at)| (at.min(start), seq));
        generations.sort_by_key(|a| std::cmp::Reverse((a.stream.unwrap_or(start), a.seq)));
        for a in generations {
            let position = (a.stream.unwrap_or(start), a.seq);
            if end.is_some_and(|end| end >= position) {
                break;
            }
            if !a.in_flight || done == Some(position) {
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
