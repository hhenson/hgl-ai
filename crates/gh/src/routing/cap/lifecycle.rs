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
        // Only completion promotes a buffered delivery to an admission.
        if a.in_flight
            && bus
                .completed_in_stream(&a.seat, &a.task, a.seq, origin)
                .await?
        {
            a.in_flight = false;
        }
        if bus
            .ended_marker(&a.seat, &a.task)
            .await?
            .is_some_and(|(seq, at)| (at, seq) >= (origin, a.seq))
        {
            continue;
        }
        // Preserve the original position across any number of replacements.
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
        origin(origins, &capacity::tree_generation(t)).unwrap_or(0),
        t.handoff_position().1.unwrap_or(0),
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
    let mut newest_tree = BTreeMap::new();
    let mut observe = |task: &hgl_ai_proto::TaskKey, seat: &Seat, position: (i128, u64)| {
        let latest = newest
            .entry(task.clone())
            .or_insert((position, seat.clone()));
        if latest.0 < position {
            *latest = (position, seat.clone());
        }
    };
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
        observe(&a.task, &a.seat, position);
    }
    for t in trees.iter().filter(|t| !t.review && matches(&t.task)) {
        let seq = t.handoff_position().1;
        let key = t.key();
        let id = capacity::tree_id(t);
        let generation = capacity::tree_generation(t);
        if origins.contains_key(&generation) {
            continue;
        }
        let origin = registration(
            bus,
            &t.seat,
            &t.task,
            seq,
            start,
            previous
                .registrations
                .get(&generation)
                .or_else(|| previous.registrations.get(&id)),
            async {
                match t.notes_stream {
                    Some(stream) => Ok(Some(stream)),
                    None => bus.tree_stream(&key, &id, start).await,
                }
            },
        )
        .await?;
        origins.insert(generation, origin.map(|s| s.to_string()));
        let Some(origin) = origin else { continue };
        let position = (origin, seq.unwrap_or(0));
        observe(&t.task, &t.seat, position);
        let tree = newest_tree.entry((&t.task, &t.seat)).or_insert(position);
        *tree = (*tree).max(position);
        live.push(t.clone());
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
            // The cursor includes ordinary follow-ups. Only a delivered
            // Assign or Sendback can establish a new owner. Older bridges
            // have no explicit handoff field, so corroborate their cursor
            // against the retained note in the same stream.
            let id = capacity::turn_id(&key, &seat.seat, turn);
            let origin = registration(
                bus,
                &seat.seat,
                task,
                turn.handoff_seq.or(turn.through),
                start,
                previous.registrations.get(&id),
                async {
                    match turn.notes_stream {
                        Some(stream) => Ok(Some(stream)),
                        None => bus.turn_stream(&key, &id, start).await,
                    }
                },
            )
            .await?;
            origins.insert(id, origin.map(|s| s.to_string()));
            let Some(stream) = origin else {
                seat.turn = None;
                continue;
            };
            if turn.handoff_seq.is_none()
                && stream == start
                && let Some(seq) = turn.through
                && bus.handoff_at(&seat.seat, task, seq, stream).await?
            {
                turn.handoff_seq = Some(seq);
                let handoff_id = capacity::turn_id(&key, &seat.seat, turn);
                if previous.registrations.get(&handoff_id) == Some(&None) {
                    origins.insert(handoff_id, None);
                    seat.turn = None;
                    continue;
                }
                origins.insert(handoff_id, Some(stream.to_string()));
            }
            if let Some(seq) = turn.handoff_seq {
                observe(task, &seat.seat, (stream, seq));
            }
        }
    }
    // A surviving heartbeat and a tree compete in the same sequence space.
    // A follow-up turn on the winning seat must preserve its tree's branch.
    // Remember displaced IDs so removing the successor cannot revive them.
    live.retain(|t| {
        let (position, winner) = &newest[&t.task];
        let tree = tree_position(&origins, t);
        let current =
            *position == tree || (*winner == t.seat && newest_tree[&(&t.task, &t.seat)] == tree);
        if !current {
            origins.insert(capacity::tree_generation(t), None);
        }
        current
    });
    for host in &mut hosts {
        let key = host.key();
        for seat in &mut host.seats {
            let Some(turn) = seat.turn.as_ref().filter(|t| !t.review) else {
                continue;
            };
            let Some(task) = turn.task.as_ref().filter(|t| matches(t)) else {
                continue;
            };
            let id = capacity::turn_id(&key, &seat.seat, turn);
            // A lone active turn still signals a busy seat to the picker.
            // It cannot displace a proven owner or grant a resend exemption.
            if let Some((position, winner)) = newest.get(task)
                && *winner != seat.seat
                && turn
                    .handoff_seq
                    .is_none_or(|seq| *position > (origin(&origins, &id).unwrap_or(0), seq))
            {
                origins.insert(id, None);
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
                    buffered: false,
                    ..a.clone()
                });
                // An admitted generation covers its predecessors, never its successors.
                break;
            }
            if position.0 != start || a.seq < first {
                let stamp = hgl_ai_bus::DeliveryStamp {
                    stream_created: position.0,
                    seq: a.seq,
                };
                if a.buffered || bus.buffered_handoff(seat, task, stamp).await? {
                    queued.push(Assignment {
                        buffered: true,
                        ..a.clone()
                    });
                }
            } else if a.seq > settled[seat] {
                queued.push(a.clone());
            }
        }
    }
    Ok(queued)
}
