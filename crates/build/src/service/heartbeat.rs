//! Refresh lane health, take over remote markers and reconcile abandoned runs.
use super::*;

#[allow(clippy::too_many_arguments)]
pub(super) async fn run(
    bus: Arc<Bus>,
    lane: Arc<Lane>,
    settings: Settings,
    mut stop: watch::Receiver<bool>,
    fence: watch::Sender<bool>,
    lost: Arc<Mutex<Option<String>>>,
    lease: Arc<tokio::sync::Mutex<Option<HubLease>>>,
    (own_locks, own_gen): (i128, u64),
    mut ticks: LaneTicks,
    sweep_snapshots: mpsc::Sender<()>,
) {
    let mut was_ready = false;
    let mut probed = false;
    let mut probe_tick = None;
    let mut sweep_tick = None;
    let mut recipes = None;
    // The cleanup failures last logged.
    let mut reported = BTreeSet::new();
    let mut recovered = false;
    let mut taken_over = lane.conn.is_none();
    let mut adopted = false;
    let mut retry = TakeoverRetry::new(settings.heartbeat);
    while !*stop.borrow() {
        let gate = read_gate(&bus, &lane.label).await;
        *lane.gate.lock().unwrap_or_else(|e| e.into_inner()) = gate;
        lane.refresh_outgoing(false);
        // A step pool whose last ledger write failed rewrites its record even
        // while idle, so a peer is not stopped on it (hgl-ai#1530 r23).
        if let Some(pool) = lane.step_pool.clone() {
            let checking = pool.clone();
            match blocking(move || checking.repair()).await {
                Ok(()) => {}
                Err(e) => {
                    tracing::warn!(builder = %lane.label, "repairing the step pool ledger: {e}")
                }
            }
            // A serial pool probes again once nothing is left to clean up (hgl-ai#2364).
            let probing = pool.clone();
            match blocking(move || probing.reprobe()).await {
                Some(Ok(())) => {
                    tracing::info!(builder = %lane.label, "step profiles verified again: {}", lane.step_mode())
                }
                Some(Err(e)) => {
                    tracing::warn!(builder = %lane.label, "step profile probe failed again: {e}")
                }
                None => {}
            }
            if let Some(reason) = pool.fence.get() {
                tracing::error!(builder = %lane.label, "step admission fenced: {reason}");
                *lost.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason.clone());
                let _ = fence.send(true);
                break;
            }
        }
        let reachable = lane.reachable();
        let outgoing = lane.outgoing().is_some();
        let promoting = adopted && !outgoing;
        if reachable && (!taken_over || promoting) && retry.ready(tokio::time::Instant::now()) {
            let attempt = if !taken_over && outgoing {
                // Share the outgoing builder's active marker while it finishes.
                if let Some((locks, generation, roots)) = read_remote_owner(&lane.logs) {
                    let l = lane.clone();
                    let result =
                        blocking(move || l.exec.adopt_owner(locks, generation, roots)).await;
                    if result.is_ok() {
                        if let Some(cache) = &lane.cargo_cache {
                            cache.set_generation(roots);
                        }
                        adopted = true;
                    }
                    Some(("remote handover adopt", result))
                } else {
                    None
                }
            } else {
                // Drain builds under the adopted marker before switching owners: no
                // job starts while `promoting`, and jobs that fetched concurrently
                // recheck it under this lock. Never awaited here: those builds run
                // for as long as their steps take, and this heartbeat keeps the
                // lane's record on the hub meanwhile (hgl-ai#1712). The next
                // heartbeat tries again.
                let owner = if promoting {
                    lane.promoting.store(true, Ordering::SeqCst);
                    lane.owner_gate.clone().try_write_owned().ok().map(Some)
                } else {
                    Some(None)
                };
                match owner {
                    None => None,
                    Some(_owner) => {
                        let result = take_remote_owner(&lane, &stop, own_locks, own_gen).await;
                        if result.is_ok() {
                            adopted = false;
                            if promoting {
                                let l = lane.clone();
                                let cleaned = blocking(move || clean_leftovers(&l)).await.is_ok();
                                lane.cleaned.store(cleaned, Ordering::SeqCst);
                                lane.promoting.store(false, Ordering::SeqCst);
                            }
                        }
                        let step = if promoting {
                            "remote marker promotion"
                        } else {
                            "remote takeover"
                        };
                        Some((step, result))
                    }
                }
            };
            if *stop.borrow() {
                break;
            }
            if let Some((step, result)) = attempt {
                let pending = match result {
                    Ok(()) => {
                        taken_over = true;
                        retry = TakeoverRetry::new(settings.heartbeat);
                        None
                    }
                    Err(HostError::Failed(why) | HostError::Unreachable(why)) => {
                        let why = hgl_ai_proto::redact::single_line(&why, 250);
                        let delay = retry.failed(tokio::time::Instant::now());
                        tracing::warn!(builder = %lane.label, "{step} failed: {why}; retrying in {delay:?}");
                        Some(format!("{step} failed: {why}"))
                    }
                };
                *lane
                    .takeover_failure
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = pending;
            }
        }
        let ready = taken_over && lane.reachable() && !lane.promoting.load(Ordering::SeqCst);
        let scheduled = sweep_tick
            .take()
            .is_some_and(|not_after| UtcClock.now_secs() <= not_after);
        if (!recovered || scheduled) && ready && !adopted && lane.awake(&bus).await {
            if lane.snapshot_root.is_some() {
                let _ = sweep_snapshots.try_send(());
            }
            let timeout = recovered.then_some(lane.turn_timeout);
            match reconcile_runs(&bus, &lane, &lease, chrono::Utc::now(), timeout).await {
                Ok(()) => recovered = true,
                Err(e) => {
                    tracing::warn!(builder = %lane.label, "recovering builder runs: {e}")
                }
            }
        }
        if ready && (recovered || adopted) && !lane.cleaned.load(Ordering::SeqCst) {
            // Leftovers of an earlier run of this builder. Jobs wait for the first
            // pass only: a leftover that cannot be removed (a file a stray process
            // holds open on Windows) must not hold the lane's queue (hgl-ai#1250).
            let l = lane.clone();
            let done = blocking(move || clean_leftovers(&l)).await;
            let failed = done.err().map(leftover_lines);
            let why = failed.as_ref().map(leftover_reason);
            let was = std::mem::replace(
                &mut *lane.leftovers.lock().unwrap_or_else(|e| e.into_inner()),
                why.clone(),
            );
            match failed {
                None => {
                    lane.cleaned.store(true, Ordering::SeqCst);
                    reported.clear();
                    if was.is_some() {
                        tracing::info!(builder = %lane.label, "leftovers cleaned up");
                    }
                }
                // The record has room for a summary; the log names each one.
                Some(failed) if failed != reported => {
                    let n = failed.len();
                    for (i, line) in failed.iter().enumerate() {
                        let line = hgl_ai_proto::redact::single_line(line, 1000);
                        tracing::warn!(builder = %lane.label, "leftover {}/{n}: {line}", i + 1);
                    }
                    tracing::warn!(builder = %lane.label, "{n} leftover failures; jobs are taken meanwhile and the cleanup retried each heartbeat");
                    reported = failed;
                }
                Some(_) => {}
            }
            lane.swept.store(true, Ordering::SeqCst);
        } else if ready && let Some(cache) = lane.cargo_cache.as_ref().filter(|c| c.needs_retry()) {
            let (cache, ex) = (cache.clone(), lane.exec.clone());
            if let Err(e) = blocking(move || cache.prune(ex.as_ref())).await {
                tracing::warn!(builder = %lane.label, "retrying Cargo cache cleanup: {e:?}");
            }
        }
        let scheduled_probe = probe_tick.take();
        if ready {
            retry_stale(&lane).await;
            let changed = match preflight::active_recipe_tools(&bus, lane.exec.platform()).await {
                Ok(snapshot) if recipes.as_ref() != Some(&snapshot) => {
                    recipes = Some(snapshot);
                    true
                }
                _ => false,
            };
            if changed
                || !probed
                || !was_ready
                || scheduled_probe.is_some_and(|not_after| UtcClock.now_secs() <= not_after)
            {
                let (ex, configured) = (lane.exec.clone(), settings.toolchains.clone());
                let required = recipes
                    .as_ref()
                    .map(|snapshot| snapshot.tools.clone())
                    .unwrap_or_default();
                let result =
                    blocking(move || probe_tools(ex.as_ref(), &configured, required)).await;
                probed = result.is_ok();
                if let Ok(p) = result {
                    *lane.probe.lock().unwrap_or_else(|e| e.into_inner()) = p;
                }
            } else if lane.exec.sdk("hgraph-sdks").is_some() {
                // A successful install can precede the end of its build
                // by hours. Refresh both tags and write access on each heartbeat.
                let ex = lane.exec.clone();
                let inventory = blocking(move || ex.hgraph_sdks()).await;
                lane.probe
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .hgraph_sdks = inventory;
            }
        }
        was_ready = ready;
        lane.refresh_outgoing(false);
        if lost.lock().unwrap_or_else(|e| e.into_inner()).is_some() {
            // The record is the new holder's now.
            break;
        }
        let res = if lane.sleep_grace.is_some() {
            lane.power_event(&bus, PowerEvent::Heartbeat)
                .await
                .map(drop)
        } else if gate == Gate::Retired && lane.load() == 0 {
            bus.builder_del(&lane.label).await
        } else {
            bus.builder_put(&lane.record()).await
        };
        if let Err(e) = res {
            tracing::warn!(builder = %lane.label, "writing the builder record: {e}");
        }
        ticks.poll.notify_one();
        let mut rx = lane.conn.as_ref().map(|c| c.watch());
        tokio::select! {
            _ = tokio::time::sleep(settings.heartbeat) => {}
            _ = stop.changed() => break,
            Some(maintenance) = ticks.maintenance.recv() => match maintenance {
                Maintenance::Probe { not_after } => probe_tick = Some(not_after),
                Maintenance::Sweep { not_after } => sweep_tick = Some(not_after),
            },
            _ = async { match rx.as_mut() { Some(r) => { let _ = r.changed().await; } None => std::future::pending().await } } => {}
        }
    }
}
