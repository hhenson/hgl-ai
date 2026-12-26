use super::*;

/// Caller holds the local seat lock. Both bridge and interactive receivers may take
/// over a crashed process's lease only on the same host, fencing on its exact holder.
pub async fn take_seat_lease<B: bus::LeaseBus>(
    bus: &B,
    key: &str,
    holder: &str,
    host: &str,
    host_id: &str,
    taking_over: impl FnOnce(&str),
) -> hgl_ai_bus::Result<B::Lease> {
    match bus.lock_acquire(key, holder).await {
        Err(BusError::Held { holder: stale, .. }) if holder::dead_own(&stale, host, host_id) => {
            taking_over(&stale);
            bus.lock_take_over(key, holder, &stale).await
        }
        result => result,
    }
}

impl<B: BusApi> Bridge<B> {
    /// Take the seat: the seat lock on this host, then the hub lease `seat.<seat>` with no
    /// other host's bridge advertising the seat (PROTO-6). Waits, saying why once, while
    /// another holder has either; `None` at shutdown.
    pub(super) async fn take_seat(
        &self,
        seat: &Arc<SeatRt>,
        path: &std::path::Path,
        data: &std::path::Path,
        control: &mut SeatControl,
    ) -> Option<FileLock> {
        let key = seat_lock_key(seat.name());
        let holder = holder::holder(&self.cfg.host, &self.host_id, "bridge");
        let mut told: Option<String> = None;
        let mut lost = self.power_lost.subscribe();
        loop {
            if *self.power_lost.borrow() || *control.borrow() != RunState::Serving {
                return None;
            }
            let mut retry = self.opts.seat_retry;
            // A failed read is retried under the seat lock before any
            // operation can replace the journal (including audit retirement).
            let local = FileLock::try_exclusive(path).and_then(|held| {
                if held.is_some() {
                    seat.load_cleanup(data).map_err(|e| {
                        std::io::Error::other(format!("reading cleanup journal: {e}"))
                    })?;
                }
                Ok(held)
            });
            let why = match local {
                Ok(Some(l)) => match async {
                    // A returning machine salvages even if another host now holds
                    // the seat. Check again after acquisition in case recovery just won.
                    if self.cfg.power.can_sleep {
                        self.salvage_power(seat.name()).await?;
                    }
                    let mut lease = self.acquire_seat_lease(&key, &holder).await?;
                    match self.confirm_admission(seat.name(), &mut lease).await {
                        Ok(ok_at) => Ok((lease, ok_at)),
                        Err(e) => {
                            if let Err(err) = lease.release().await {
                                tracing::warn!(seat = %seat.name(), "releasing unconfirmed lease: {err}");
                            }
                            Err(e)
                        }
                    }
                }
                .await
                {
                    Ok((lease, ok_at)) => {
                        seat.lost.send_replace(false);
                        lock(&self.leases).insert(
                            seat.name().clone(),
                            HeldLease {
                                claim: lease.claim(),
                                lease: Arc::new(tokio::sync::Mutex::new(Some(lease))),
                                seat: seat.clone(),
                                ok_at,
                            },
                        );
                        if told.is_some() {
                            tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), "seat lock and lease taken; serving");
                        }
                        return Some(l);
                    }
                    Err(BusError::Held { holder, since, .. }) => {
                        // The local file lock protects the journal while the
                        // successor owns all delivery and acknowledgement.
                        self.reconcile_local_cleanup(seat).await;
                        self.retire_ended_audits(seat).await;
                        format!("the seat lease {key} is held by {holder} since {since}")
                    }
                    Err(e) => format!("taking the seat lease {key}: {e}"),
                },
                Ok(None) => {
                    // A local predecessor can release at any time during handover.
                    retry = retry.min(Duration::from_millis(200));
                    format!(
                        "seat is served elsewhere on this host (holder {:?}; interactive session?)",
                        lock::holder(path)
                    )
                }
                Err(e) => format!("seat lock {}: {e}", path.display()),
            };
            if told.as_deref() != Some(why.as_str()) {
                tracing::warn!(target: "hgl_ai_bridge", seat = %seat.name(), "{why}; waiting");
                told = Some(why);
            }
            tokio::select! {
                _ = tokio::time::sleep(retry) => {}
                _ = lost.wait_for(|v| *v) => return None,
                _ = control.changed() => {},
            }
        }
    }

    /// Called with the local seat lock held, after any old runtime has stopped.
    pub(crate) async fn salvage_power(&self, seat: &Seat) -> hgl_ai_bus::Result<()> {
        for (key, tree) in self
            .bus
            .power_salvage(&self.cfg.host, &self.host_id, seat)
            .await?
        {
            self.roles.salvage_generation(self, seat, &tree).await?;
            self.bus.power_salvaged(&key, &tree).await?;
        }
        Ok(())
    }

    /// Acquire the lease and its refresh timing for a host-local worker.
    pub async fn acquire_worker_lease(
        &self,
        seat: &Seat,
    ) -> hgl_ai_bus::Result<(LeaseTiming, B::Lease)> {
        let timing = LeaseTiming::of(self.bus.lease_max_age().await?, self.opts.heartbeat_every);
        let lease = self
            .acquire_seat_lease(
                &seat_lock_key(seat),
                &holder::holder(&self.cfg.host, &self.host_id, "bridge"),
            )
            .await?;
        Ok((timing, lease))
    }

    /// Take the seat lease, under the seat lock. A lease that names a holder of this host
    /// (its label and id, [`holder`]) whose process is gone (a crashed bridge or `note wait`;
    /// or this process, after a refresh whose answer was lost) is taken over at once rather
    /// than left to expire.
    pub(super) async fn acquire_seat_lease(
        &self,
        key: &str,
        holder: &str,
    ) -> hgl_ai_bus::Result<B::Lease> {
        take_seat_lease(&self.bus, key, holder, &self.cfg.host, &self.host_id, |stale| {
            tracing::warn!(target: "hgl_ai_bridge", lease = key, stale = %stale, "taking over the seat lease of a holder of this host that is gone");
        }).await
    }

    pub(super) async fn read_lease_timing(&self) -> LeaseTiming {
        loop {
            match self.bus.lease_max_age().await {
                Ok(age) => {
                    let t = LeaseTiming::of(age, self.opts.heartbeat_every);
                    tracing::info!(?age, refresh = ?t.every, deadline = ?t.deadline, "seat leases");
                    return t;
                }
                Err(e) => tracing::warn!("reading the leases' max_age: {e}; deferring service"),
            }
            tokio::time::sleep(self.opts.hub_retry).await;
        }
    }

    pub(super) fn lease_timing(&self) -> LeaseTiming {
        lock(&self.lease_timing).expect("lifetime read before serving seats")
    }

    /// Salvage and host discovery can take longer than the entire lifetime.
    /// Fence admission on a fresh write after both, before advertising.
    async fn confirm_admission(
        &self,
        seat: &Seat,
        lease: &mut B::Lease,
    ) -> hgl_ai_bus::Result<Instant> {
        if self.cfg.power.can_sleep {
            self.salvage_power(seat).await?;
        }
        if let Some(host) = self.bus.bridge_host(seat).await? {
            if host != self.cfg.host {
                return Err(BusError::Nats(format!(
                    "the bridge of host {host} still advertises this seat"
                )));
            }
            self.retire_dead_heartbeats().await;
        }
        let started = Instant::now();
        tokio::time::timeout(self.lease_timing().every, lease.refresh())
            .await
            .map_err(|_| BusError::Nats("seat lease confirmation timed out".into()))??;
        Ok(started)
    }

    /// Snapshot only the acquisition handles. Each renewal applies its own
    /// result immediately, including while a peer is still waiting on the hub.
    pub(crate) async fn refresh_leases(&self) {
        let confirmed = if self.cfg.power.can_sleep {
            let power = self.power_event(hgl_ai_bus::power::PowerEvent::Heartbeat);
            match tokio::time::timeout(self.lease_timing().every, power).await {
                Ok(Ok(power)) if !power.awake() => return,
                Ok(Ok(_)) => true,
                _ => false,
            }
        } else {
            true
        };
        let round: Vec<_> = lock(&self.leases)
            .values()
            .map(|held| (held.seat.clone(), held.lease.clone()))
            .collect();
        futures::future::join_all(round.into_iter().map(|(seat, slot)| async move {
            let _ = self.renew(&seat, &slot, confirmed).await;
        }))
        .await;
    }

    /// Bound both queueing behind a direct confirmation and the write itself.
    /// Time from request start, since the write can precede its reply.
    async fn renew(
        &self,
        seat: &SeatRt,
        slot: &LeaseSlot<B::Lease>,
        confirmed: bool,
    ) -> hgl_ai_bus::Result<String> {
        let t = self.lease_timing();
        let lost = || BusError::LeaseLost {
            name: seat_lock_key(seat.name()),
        };
        let attempt = async {
            if !confirmed {
                return Err(BusError::Nats("power claim unconfirmed".into()));
            }
            let mut guard = slot.lock().await;
            let lease = guard.as_mut().ok_or_else(lost)?;
            let started = Instant::now();
            lease.refresh().await?;
            Ok(started)
        };
        let result = tokio::time::timeout(t.every, attempt)
            .await
            .unwrap_or_else(|_| Err(BusError::Nats(format!("no answer within {:?}", t.every))));
        let mut leases = lock(&self.leases);
        // A stopped seat may already have reacquired under the same name.
        let held = leases
            .get_mut(seat.name())
            .filter(|h| Arc::ptr_eq(&h.lease, slot) && !*seat.lost.borrow())
            .ok_or_else(lost)?;
        let why = match result {
            Ok(at) => {
                held.ok_at = held.ok_at.max(at);
                return Ok(held.claim.record.token.clone());
            }
            Err(BusError::LeaseLost { .. }) => {
                "is no longer ours (it expired or another bridge took it)".into()
            }
            Err(e) => {
                let since = held.ok_at.elapsed();
                if since < t.deadline {
                    tracing::warn!(seat = %seat.name(), "refreshing the seat lease: {e}; trying again (unrefreshed for {since:?} of {:?})", t.deadline);
                    return Err(e);
                }
                format!(
                    "was not refreshed for {since:?} ({e}), so it could expire and another host take the seat"
                )
            }
        };
        leases.remove(seat.name());
        seat.displaced(why);
        Err(lost())
    }

    /// Confirm this bridge still holds the seat on the hub and return its acquisition token.
    pub async fn confirm_seat_lease(&self, seat: &Arc<SeatRt>) -> hgl_ai_bus::Result<String> {
        let slot = lock(&self.leases)
            .get(seat.name())
            .filter(|h| Arc::ptr_eq(&h.seat, seat))
            .map(|h| h.lease.clone());
        if let Some(slot) = slot
            && !*seat.lost.borrow()
        {
            return self.renew(seat, &slot, true).await;
        }
        if !*seat.lost.borrow() {
            seat.displaced("seat lease is no longer held".into());
        }
        Err(BusError::LeaseLost {
            name: seat_lock_key(seat.name()),
        })
    }

    pub(crate) fn mark_seat_displaced(&self, seat: &Arc<SeatRt>, why: String) {
        lock(&self.leases).remove(seat.name());
        seat.displaced(why);
    }

    pub(super) async fn keep_alive(
        &self,
        st: &SeatState<B::Delivery>,
        lost: &mut watch::Receiver<bool>,
    ) {
        let mut all: Vec<Arc<B::Delivery>> = st.pending.to_vec();
        all.extend(st.tick_batch.values().cloned());
        all.extend(st.releasing.iter().map(|r| r.delivery.clone()));
        all.extend(
            st.failed_reports
                .iter()
                .flat_map(|r| r.deliveries.iter().cloned()),
        );
        all.extend(st.deferred.iter().map(|(d, _)| d.clone()));
        if let Some(r) = &st.running {
            all.extend(lock(&r.deliveries).iter().cloned());
        }
        // Even one flush can outlast a short lease. Drop it on loss so the
        // seat loop can stop the turn and return its original deliveries.
        let sent = tokio::time::timeout(self.opts.in_progress_every / 2, async {
            for d in all {
                if let Err(e) = d.in_progress().await {
                    tracing::warn!(target: "hgl_ai_bridge", seq = d.seq(), "in_progress: {e}");
                }
            }
        });
        tokio::select! {
            biased;
            _ = down(lost) => {}
            result = sent => if result.is_err() {
                tracing::warn!(target: "hgl_ai_bridge", "in_progress: the hub did not answer in time");
            }
        }
    }
}

impl SeatRt {
    fn displaced(&self, why: String) {
        tracing::error!(seat = %self.name(), "stopping displaced seat: {why}");
        *lock(&self.lost_why) = why;
        self.lost.send_replace(true);
    }
}
