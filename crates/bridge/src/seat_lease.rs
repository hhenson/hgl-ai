use super::*;

impl<B: BusApi> Bridge<B> {
    /// Take the seat: the seat lock on this host, then the hub lease `seat.<seat>` with no
    /// other host's bridge advertising the seat (PROTO-6). Waits, saying why once, while
    /// another holder has either; `None` at shutdown.
    pub(super) async fn take_seat(
        &self,
        seat: &Arc<SeatRt>,
        path: &std::path::Path,
        control: &mut watch::Receiver<RunState>,
    ) -> Option<FileLock> {
        let key = seat_lock_key(seat.name());
        let holder = holder::holder(&self.cfg.host, &self.host_id, "bridge");
        let mut told: Option<String> = None;
        loop {
            if *control.borrow() != RunState::Serving || control.has_changed().is_err() {
                return None;
            }
            let mut retry = self.opts.seat_retry;
            let why = match FileLock::try_exclusive(path) {
                Ok(Some(l)) => match self.acquire_seat_lease(&key, &holder).await {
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
                _ = control.wait_for(|state| *state != RunState::Serving) => return None,
            }
        }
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
        match self.bus.lock_acquire(key, holder).await {
            Err(BusError::Held { holder: h, .. })
                if holder::dead_own(&h, &self.cfg.host, &self.host_id) =>
            {
                tracing::warn!(target: "hgl_ai_bridge", lease = key, stale = %h, "taking over the seat lease of a holder of this host that is gone");
                self.bus.lock_take_over(key, holder, &h).await
            }
            r => r,
        }
    }

    /// Refresh every held seat lease (with the heartbeat), all at once: a round takes at
    /// most `every` at any seat count. A lease no longer ours stops its seat; so does one the
    /// hub has not confirmed for the deadline ([`LeaseTiming`]): in a partition no answer says
    /// it is lost, and it expires on its own while the seat would still run.
    pub(crate) async fn refresh_leases(&self) {
        let t = *lock(&self.lease_timing);
        let mut leases = self.leases.lock().await;
        let rounds = leases.iter_mut().map(|(seat, held)| async move {
            let r = tokio::time::timeout(t.every, held.lease.refresh()).await;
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

    pub(super) async fn keep_alive(&self, st: &SeatState<B::Delivery>) {
        let mut all: Vec<Arc<B::Delivery>> = st.pending.to_vec();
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
