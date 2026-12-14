//! Own the label, supervise the lane and release the hub lease before the host lock.
use super::*;

struct Ownership {
    flock: crate::lock::FileLock,
    lease: hgl_ai_bus::Lease,
}

async fn acquire(
    bus: &Bus,
    lane: &Lane,
    settings: &Settings,
    outer: &watch::Receiver<bool>,
    handing: &mut watch::Receiver<Handing>,
) -> Result<Option<Ownership>, ServiceError> {
    // One builder takes a label's jobs, before anything is cleaned, connected or fetched:
    // a `flock` on this host and the hub lease `HGL_LOCKS/builder.<label>` across hosts.
    // An outgoing builder (hgl-ai#1122) gives back the lease first, then the `flock`.
    let lock_path = lane.logs.with_extension("lock");
    let mut waiting = false;
    let flock = loop {
        match crate::lock::FileLock::try_lock(&lock_path) {
            Ok(Some(l)) => break l,
            Ok(None) if settings.wait_for_outgoing => {
                if !waiting {
                    tracing::info!(builder = %lane.label, "waiting for the outgoing builder of this host to hand the label over");
                    waiting = true;
                }
                let mut outer = outer.clone();
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    _ = outer.wait_for(|s| *s) => return Ok(None),
                    _ = handing.wait_for(|h| *h != Handing::No) => return Ok(None),
                }
            }
            Ok(None) => {
                return Err(ServiceError::Other(format!(
                    "builder {} already runs on this host (it holds {})",
                    lane.label,
                    lock_path.display()
                )));
            }
            Err(e) => {
                return Err(ServiceError::Other(format!(
                    "builder {}: locking {}: {e}",
                    lane.label,
                    lock_path.display()
                )));
            }
        }
    };
    lane.refresh_outgoing(true);
    if let Some((pid, jobs)) = lane.outgoing() {
        tracing::info!(builder = %lane.label, "taking the label over from PID {pid}, which finishes {jobs} builds");
    }
    let host = lane.proxy.clone().unwrap_or_else(|| lane.label.clone());
    let lease_name = lease_key(&lane.label);
    // `<host> pid <pid> (builder) id <host-id>` (PROTO-6): a host that shares the label
    // by mistake has another id and is never taken over.
    let holder = hgl_ai_bus::holder::holder(&host, &lane.host_id, "builder");
    let lease = loop {
        match bus.lock_acquire(&lease_name, &holder).await {
            Ok(l) => break l,
            // A builder of this host that is gone: this process holds the host's lock.
            Err(hgl_ai_bus::BusError::Held { holder: old, .. })
                if hgl_ai_bus::holder::dead_own(&old, &host, &lane.host_id) =>
            {
                break bus.lock_take_over(&lease_name, &holder, &old).await?;
            }
            // The outgoing builder of this host, whose release went unanswered: the lease
            // expires unless it is refreshed, which that builder no longer does.
            Err(hgl_ai_bus::BusError::Held { holder: old, .. })
                if settings.wait_for_outgoing && same_host(&old, &host, &lane.host_id) =>
            {
                tracing::info!(builder = %lane.label, "waiting for {old} to give back the lease");
                let mut outer = outer.clone();
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    _ = outer.wait_for(|s| *s) => return Ok(None),
                    _ = handing.wait_for(|h| *h != Handing::No) => return Ok(None),
                }
            }
            Err(hgl_ai_bus::BusError::Held {
                holder: old, since, ..
            }) => {
                return Err(ServiceError::Other(format!(
                    "builder {} is served by {old} since {since}",
                    lane.label
                )));
            }
            Err(e) => return Err(e.into()),
        }
    };
    tracing::info!(builder = %lane.label, "serving the label");

    Ok(Some(Ownership { flock, lease }))
}

async fn bind(bus: &Bus, lane: &Lane, lease: &hgl_ai_bus::Lease) -> Result<(), ServiceError> {
    let (own_locks, own_gen) = (lease.identity(), lease.generation());
    // Remote executors bind the marker within their retryable takeover.
    if lane.conn.is_none()
        && let Err(e) = lane.exec.set_owner(own_locks, own_gen)
    {
        return Err(ServiceError::Other(format!(
            "builder {}: {}",
            lane.label,
            hgl_ai_proto::redact::single_line(&format!("{e:?}"), 300)
        )));
    }
    if lane.sleep_grace.is_some() {
        lane.power_claim
            .set(lease.claim())
            .map_err(|_| ServiceError::Other("builder incarnation already started".into()))?;
        lane.power_event(bus, PowerEvent::Heartbeat).await?;
    }

    Ok(())
}

async fn provision(
    lane: &Arc<Lane>,
    shutdown: &watch::Receiver<bool>,
) -> Result<bool, ServiceError> {
    // BUILD-19: the commands former holders of this executor left, killed, and the roots
    // they may still write replaced (a session lane's rustup home provisioned again),
    // before anything is cleaned or a job is taken. The `flock` and the lease are this
    // process's now: a holder of this host is gone, or is the outgoing builder, whose
    // live records are left alone (hgl-ai#1122). After the refresher starts: a
    // provisioning can outlast half the lease's `max_age`.
    // A shutdown, a handover or a lost lease meanwhile stops it where it waits or runs a
    // child: a provisioning can take minutes (hgl-ai#778 r3 7203).
    //
    // A remote lane (`lane.conn.is_some()`) connects through `ssh::supervise` first (it
    // may start unreachable and advertise `reachable = false`) and runs its remote
    // takeover in the heartbeat loop once reachable and any outgoing same-host builder
    // has finished, before `clean_leftovers`, `probe`, or any job.
    if lane.conn.is_none() {
        let cancel = Cancel::default();
        let stopping = {
            let (c, mut stop) = (cancel.clone(), shutdown.clone());
            tokio::spawn(async move {
                if stop.wait_for(|s| *s).await.is_ok() {
                    c.cancel();
                }
            })
        };
        let taken = {
            let (l, c) = (lane.clone(), cancel.clone());
            blocking(move || take_over(&l, &c)).await
        };
        stopping.abort();
        if let Err(e) = taken {
            if cancel.is_cancelled() {
                tracing::info!(builder = %lane.label, "stopped during its takeover");
                return Ok(false);
            }
            return Err(ServiceError::Other(format!(
                "builder {}: {}",
                lane.label,
                hgl_ai_proto::redact::single_line(&format!("{e:?}"), 300)
            )));
        }
    }

    Ok(true)
}

async fn retire(
    bus: &Bus,
    lane: &Lane,
    lease: &tokio::sync::Mutex<Option<HubLease>>,
    handing_over: bool,
) {
    // Bounded: the hub may not answer (a partition ended this lane). The record and the
    // lease are this lane's only while it holds the lease: after a loss they are the new
    // holder's.
    let bounded = Duration::from_secs(10);
    if let Some(l) = lease.lock().await.take() {
        let retire = async {
            if let Some((host, _)) = &lane.main_node {
                bus.main_exit(host, &lane.power_id).await?;
            }
            if lane.sleep_grace.is_some() {
                bus.power_exit(&lane.power_id).await
            } else if handing_over {
                // The label stays `active`: the incoming builder rewrites its record.
                Ok(())
            } else {
                bus.builder_del(&lane.label).await
            }
        };
        match tokio::time::timeout(bounded, retire).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                tracing::warn!(builder = %lane.label, "removing the builder record: {e}")
            }
            Err(_) => {
                tracing::warn!(builder = %lane.label, "removing the builder record: no answer")
            }
        }
        let _ = tokio::time::timeout(bounded, l.lease.release()).await;
    }
}

pub(super) async fn lane_loop(
    bus: Arc<Bus>,
    lane: Arc<Lane>,
    settings: Settings,
    outer: watch::Receiver<bool>,
    mut handing: watch::Receiver<Handing>,
    drain: watch::Receiver<bool>,
    ticks: LaneTicks,
) -> Result<(), ServiceError> {
    let Some(Ownership { flock, lease }) =
        acquire(&bus, &lane, &settings, &outer, &mut handing).await?
    else {
        return Ok(());
    };
    if let Err(error) = bind(&bus, &lane, &lease).await {
        let _ = tokio::time::timeout(Duration::from_secs(10), lease.release()).await;
        return Err(error);
    }
    let (own_locks, own_gen) = (lease.identity(), lease.generation());
    // Refreshed on its own cadence; stopping the lane when it is lost, or when no refresh
    // has been confirmed for half the bucket's `max_age` (a partition: it could expire and
    // another builder take the label while this one still builds).
    let max_age = bus
        .locks_max_age()
        .await
        .unwrap_or(hgl_ai_bus::LOCKS_MAX_AGE);
    let LeaseTiming { every, deadline } = LeaseTiming::of(max_age, settings.heartbeat);
    let lease = Arc::new(tokio::sync::Mutex::new(Some(HubLease {
        bus: bus.clone(),
        lane: lane.clone(),
        lease,
    })));
    let lost: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    // Stops this lane taking jobs: the service's shutdown, a handover, or the lease lost.
    let (stop_tx, mut shutdown) = watch::channel(false);
    let handover = Arc::new(AtomicBool::new(false));
    let forward = {
        let (mut outer, tx) = (outer.clone(), stop_tx.clone());
        let (mut handing, handover) = (handing.clone(), handover.clone());
        tokio::spawn(async move {
            tokio::select! {
                _ = async {
                    while !*outer.borrow() {
                        if outer.changed().await.is_err() {
                            break;
                        }
                    }
                } => {}
                _ = requested(&mut handing) => handover.store(true, Ordering::SeqCst),
            }
            let _ = tx.send(true);
        })
    };
    let refresher = {
        let clock: Arc<dyn LeaseClock> = lane.lease_clock.clone().unwrap_or_else(|| {
            Arc::new(FnLeaseClock {
                origin: tokio::time::Instant::now(),
                sleep: |d| Box::pin(tokio::time::sleep(d)),
                timeout: |d, fut| Box::pin(async move { tokio::time::timeout(d, fut).await.ok() }),
            })
        });
        let (lease, lost, stop_tx, mut stop, label) = (
            lease.clone(),
            lost.clone(),
            stop_tx.clone(),
            shutdown.clone(),
            lane.label.clone(),
        );
        tokio::spawn(async move {
            run_lease_refresher(
                clock.as_ref(),
                &lease,
                &lost,
                &stop_tx,
                &mut stop,
                &label,
                every,
                deadline,
            )
            .await;
        })
    };

    let provisioned = provision(&lane, &shutdown).await;
    if !matches!(provisioned, Ok(true)) {
        refresher.abort();
        let _ = refresher.await;
        forward.abort();
        if let Some(l) = lease.lock().await.take() {
            let _ = tokio::time::timeout(Duration::from_secs(10), l.lease.release()).await;
        }
        drop(flock);

        if let Some(why) = lost.lock().unwrap_or_else(|e| e.into_inner()).take() {
            return Err(ServiceError::Other(format!(
                "builder {}: the lease {why}",
                lane.label
            )));
        }
        return provisioned.map(drop);
    }
    let (conn_stop_tx, conn_stop) = watch::channel(false);
    let mut supervisor = match (&lane.conn, &lane.kick) {
        (Some(c), Some(k)) => Some(tokio::spawn(ssh::supervise(
            c.clone(),
            settings.heartbeat,
            k.clone(),
            conn_stop,
        ))),
        _ => None,
    };
    // The inbox loop sweeps between pulls, when it knows all deliveries
    // still held locally even if the stream has just expired them.
    let (sweep_snapshots, snapshot_sweeps) = mpsc::channel(1);

    let hb = tokio::spawn(heartbeat::run(
        bus.clone(),
        lane.clone(),
        settings.clone(),
        shutdown.clone(),
        stop_tx.clone(),
        lost.clone(),
        lease.clone(),
        (own_locks, own_gen),
        ticks,
        sweep_snapshots,
    ));
    let inbox = queue::Queue::open(bus.clone(), lane.clone(), settings).await;
    let log_error = Arc::new(Mutex::new(None));
    let log_server = inbox.as_ref().ok().map(|_| {
        let (bus, lane, stop, stop_tx, log_error) = (
            bus.clone(),
            lane.clone(),
            shutdown.clone(),
            stop_tx.clone(),
            log_error.clone(),
        );
        tokio::spawn(async move {
            if let Err(e) = crate::log::serve(bus, lane, stop).await {
                *log_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e);
                let _ = stop_tx.send(true);
            }
        })
    });

    let mut active = queue::Active::default();
    let fatal = match inbox {
        Ok(queue) => {
            queue
                .run(&mut active, shutdown.clone(), drain, snapshot_sweeps)
                .await;
            None
        }
        Err(e) => Some(e),
    };
    let queue::Active { mut jobs, running } = active;
    // Draining (hgl-ai#1136): the running builds finish and publish first, unless a
    // shutdown (or a lost lease) comes before they do; a handover keeps them running.
    if !handover.load(Ordering::SeqCst) && !*shutdown.borrow() && !jobs.is_empty() {
        tracing::info!(builder = %lane.label, running = jobs.len(), "draining: finishing running builds");
        loop {
            tokio::select! {
                j = jobs.join_next() => if j.is_none() { break },
                _ = shutdown.changed() => break,
            }
        }
    }
    let handing_over = handover.load(Ordering::SeqCst)
        && fatal.is_none()
        && lost.lock().unwrap_or_else(|e| e.into_inner()).is_none()
        && log_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none();
    if handing_over {
        // From here the incoming builder speaks for the label: no presence, no record,
        // and the borrowers' link to an SSH master is its to set.
        lane.handed_over.store(true, Ordering::SeqCst);
        if let Some(conn) = &lane.conn {
            conn.retire_link();
        }
    } else {
        // Shutdown: stop running builds; they clean up and return their jobs.
        for (c, _) in running.lock().unwrap_or_else(|e| e.into_inner()).values() {
            c.cancel();
        }
        while jobs.join_next().await.is_some() {}
    }
    if let Some(log_server) = log_server {
        log_server.abort();
        let _ = log_server.await;
    }
    hb.abort();
    let _ = hb.await;
    if !handing_over {
        let _ = conn_stop_tx.send(true);
        if let Some(s) = &mut supervisor {
            let _ = s.await;
        }
    }
    refresher.abort();
    let _ = refresher.await;

    retire(&bus, &lane, &lease, handing_over).await;
    drop(flock);
    if handing_over {
        // The lease went first: the incoming builder takes the label with this lock.
        finish_handed_over(&lane, &mut jobs, &running, outer, handing).await;
        let _ = conn_stop_tx.send(true);
        if let Some(s) = supervisor {
            let _ = s.await;
        }
    }
    forward.abort();
    if let Some(why) = lost.lock().unwrap_or_else(|e| e.into_inner()).take() {
        return Err(ServiceError::Other(format!(
            "builder {}: the lease {why}",
            lane.label
        )));
    }
    if let Some(e) = log_error.lock().unwrap_or_else(|e| e.into_inner()).take() {
        return Err(ServiceError::Other(format!(
            "builder {}: log service failed: {e}",
            lane.label
        )));
    }
    match fatal {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// Until a handover is requested; never when nobody can request one any more.
async fn requested(handing: &mut watch::Receiver<Handing>) {
    if handing.wait_for(|h| *h != Handing::No).await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// After a lane is handed over: its running builds finish. At the deadline they are
/// stopped and end `stopped` (the sender may run them again); on a shutdown they are
/// stopped and their jobs go back to the inbox.
async fn finish_handed_over(
    lane: &Lane,
    jobs: &mut tokio::task::JoinSet<()>,
    running: &Mutex<std::collections::BTreeMap<String, (Cancel, u64)>>,
    mut outer: watch::Receiver<bool>,
    mut handing: watch::Receiver<Handing>,
) {
    let stop_all = || {
        let running = running.lock().unwrap_or_else(|e| e.into_inner());
        for (c, _) in running.values() {
            c.cancel();
        }
        running.len()
    };
    tracing::info!(builder = %lane.label, "handed over; finishing {} running builds", jobs.len());
    let (mut stopping, mut announced) = (false, true);
    loop {
        let until = match *handing.borrow() {
            Handing::Until(t) => Some(t),
            _ => None,
        };
        tokio::select! {
            j = jobs.join_next() => if j.is_none() { break },
            _ = async move {
                match until {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => std::future::pending().await,
                }
            }, if !stopping => {
                lane.expired.store(true, Ordering::SeqCst);
                let n = stop_all();
                tracing::warn!(builder = %lane.label, "the handover deadline passed: stopping {n} running builds");
                stopping = true;
            }
            r = handing.changed(), if announced => announced = r.is_ok(),
            _ = outer.wait_for(|s| *s), if !stopping => {
                let n = stop_all();
                tracing::info!(builder = %lane.label, "stopping: cancelling {n} running builds");
                stopping = true;
            }
        }
    }
}
