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
                    let lease = self.acquire_seat_lease(&key, &holder).await?;
                    if self.cfg.power.can_sleep
                        && let Err(e) = self.salvage_power(seat.name()).await
                    {
                        lease.release().await?;
                        return Err(e);
                    }
                    Ok(lease)
                }
                .await
                {
                    Ok(lease) => match self.bus.bridge_host(seat.name()).await {
                        Ok(Some(h)) if h != self.cfg.host => {
                            if let Err(e) = lease.release().await {
                                tracing::warn!(target: "hgl_ai_bridge", seat = %seat.name(), "releasing the seat lease: {e}");
                            }
                            format!("the bridge of host {h} still advertises this seat")
                        }
                        advertised => {
                            seat.lost.send_replace(false);
                            self.leases.lock().await.insert(
                                seat.name().clone(),
                                HeldLease {
                                    lease,
                                    seat: seat.clone(),
                                    ok_at: Instant::now(),
                                },
                            );
                            if matches!(advertised, Ok(Some(_))) {
                                self.retire_dead_heartbeats().await;
                            }
                            if told.is_some() {
                                tracing::info!(target: "hgl_ai_bridge", seat = %seat.name(), "seat lock and lease taken; serving");
                            }
                            return Some(l);
                        }
                    },
                    Err(BusError::Held { holder, since, .. }) => {
                        // We hold this host's file lock. The successor owns
                        // delivery and acknowledgement, but cannot retire a
                        // checkout on this host.
                        // Only publish results already committed under the
                        // local seat lock. The lease owner handles new work.
                        self.flush_cleanup_reports(seat).await;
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

    /// Refresh every held seat lease (with the heartbeat), all at once: a round takes at
    /// most `every` at any seat count. A lease no longer ours stops its seat; so does one the
    /// hub has not confirmed for the deadline ([`LeaseTiming`]): in a partition no answer says
    /// it is lost, and it expires on its own while the seat would still run.
    pub(crate) async fn refresh_leases(&self) {
        let t = *lock(&self.lease_timing);
        let confirmed = if self.cfg.power.can_sleep {
            match self
                .power_event(hgl_ai_bus::power::PowerEvent::Heartbeat)
                .await
            {
                Ok(power) if !power.awake() => return,
                Ok(_) => true,
                Err(_) => false,
            }
        } else {
            true
        };
        let mut leases = self.leases.lock().await;
        let rounds = leases.iter_mut().map(|(seat, held)| async move {
            let r = if confirmed { tokio::time::timeout(t.every, held.lease.refresh()).await }
                else { Ok(Err(BusError::Nats("power claim unconfirmed".into()))) };
            let failed = match r {
                Ok(Ok(())) => {
                    held.ok_at = Instant::now();
                    return None;
                }
                Ok(Err(BusError::LeaseLost { .. })) => {
                    return Some((
                        seat.clone(),
                        "is no longer ours (it expired or another bridge took it)".to_string(),
                    ));
                }
                Ok(Err(e)) => e.to_string(),
                Err(_) => format!("no answer within {:?}", t.every),
            };
            let since = held.ok_at.elapsed();
            if since >= t.deadline {
                Some((
                    seat.clone(),
                    format!(
                        "was not refreshed for {since:?} ({failed}), so it could expire and another host take the seat"
                    ),
                ))
            } else {
                tracing::warn!(target: "hgl_ai_bridge", %seat, "refreshing the seat lease: {failed}; trying again (unrefreshed for {since:?} of {:?})", t.deadline);
                None
            }
        });
        let lost: Vec<_> = futures::future::join_all(rounds)
            .await
            .into_iter()
            .flatten()
            .collect();
        for (seat, why) in lost {
            if let Some(held) = leases.remove(&seat) {
                tracing::error!(
                    target: "hgl_ai_bridge",
                    %seat, "the seat lease {why}; stopping the seat"
                );
                *lock(&held.seat.lost_why) = why;
                held.seat.lost.send_replace(true);
            }
        }
    }

    /// How often the seat leases are refreshed.
    pub(crate) fn lease_every(&self) -> Duration {
        lock(&self.lease_timing).every
    }

    /// Confirm this bridge still holds `seat`'s lease on the hub, returning its unique
    /// acquisition token. Marks `seat.lost` if the lease is gone or taken over.
    pub async fn confirm_seat_lease(&self, seat: &Arc<SeatRt>) -> hgl_ai_bus::Result<String> {
        let name = seat_lock_key(seat.name());
        if *seat.lost.borrow() {
            return Err(BusError::LeaseLost { name });
        }
        let mut leases = self.leases.lock().await;
        let Some(held) = leases.get_mut(seat.name()) else {
            drop(leases);
            self.mark_seat_displaced(seat, "seat lease is no longer held".into())
                .await;
            return Err(BusError::LeaseLost { name });
        };
        match held.lease.refresh().await {
            Ok(()) => {
                held.ok_at = Instant::now();
                Ok(held.lease.claim().record.token)
            }
            Err(BusError::LeaseLost { .. }) => {
                let held = leases.remove(seat.name()).expect("held lease");
                drop(leases);
                let why = "is no longer ours (it expired or another bridge took it)".to_string();
                tracing::error!(
                    target: "hgl_ai_bridge",
                    seat = %seat.name(),
                    "the seat lease {why}; stopping the seat"
                );
                *lock(&held.seat.lost_why) = why;
                held.seat.lost.send_replace(true);
                Err(BusError::LeaseLost { name })
            }
            Err(e) => Err(e),
        }
    }

    /// Stop `seat` immediately after detecting that another bridge took over its lease or
    /// release fence.
    pub(crate) async fn mark_seat_displaced(&self, seat: &Arc<SeatRt>, why: String) {
        self.leases.lock().await.remove(seat.name());
        tracing::error!(
            target: "hgl_ai_bridge",
            seat = %seat.name(),
            "stopping displaced seat: {why}"
        );
        *lock(&seat.lost_why) = why;
        seat.lost.send_replace(true);
    }

    pub(super) async fn keep_alive(&self, st: &SeatState<B::Delivery>) {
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
        // Bounded: with the hub gone, the seat loop must still see a lost lease.
        let sent = tokio::time::timeout(self.opts.in_progress_every / 2, async {
            for d in all {
                if let Err(e) = d.in_progress().await {
                    tracing::warn!(target: "hgl_ai_bridge", seq = d.seq(), "in_progress: {e}");
                }
            }
        })
        .await;
        if sent.is_err() {
            tracing::warn!(target: "hgl_ai_bridge", "in_progress: the hub did not answer in time");
        }
    }
}
