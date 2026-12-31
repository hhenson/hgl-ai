//! One renewal task per served desk. Only a write of that very desk
//! shares its lock. A request, a note claim or another desk can wait
//! while the renewal compares the last confirmed value and revision.
use super::*;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, watch};

pub(super) type Shared = Arc<AsyncMutex<Writer>>;

pub(super) struct Writer {
    revision: Revision,
    value: Value,
    confirmed: Time,
    pub pending: bool,
    unread: Option<seat::Unread>,
}

impl Writer {
    pub fn saved(&mut self, doc: &Record) {
        self.revision = doc.revision.expect("a served seat has a revision");
        self.value = doc.value.clone();
        self.pending = false;
    }
}

fn fresh(now: Time, began: Time) -> bool {
    (chrono::Duration::zero()..activity::GAP / 2).contains(&(now - began))
}

impl Record {
    /// The first lease starts at the comparison, never at a preceding
    /// read. Retry a slow success once at the revision it wrote. If the
    /// retry is slow too, leave the seat for the next pass.
    pub(super) async fn claim(&mut self, bus: &Bus, value: Value) -> Result<Option<Time>> {
        let began = bus.hub.clock().now();
        if !self.save_if_current(bus, value).await? {
            return Ok(None);
        }
        self.revalidate(bus, began).await
    }

    /// Recovery and opening the inbox can themselves outlast the claim.
    pub(super) async fn revalidate(&mut self, bus: &Bus, began: Time) -> Result<Option<Time>> {
        if fresh(bus.hub.clock().now(), began) {
            Ok(Some(began))
        } else {
            let retry = bus.hub.clock().now();
            let saved = self.save_if_current(bus, self.value.clone()).await?;
            Ok((saved && fresh(bus.hub.clock().now(), retry)).then_some(retry))
        }
    }

    /// Incorporate only revisions confirmed by this holder's own writes.
    pub(super) async fn writer(&mut self) -> Result<Option<OwnedMutexGuard<Writer>>> {
        let Some(lease) = &self.lease else {
            return Ok(None);
        };
        let writer = lease.clone().lock_owned().await;
        if let Some(unread) = &writer.unread {
            return Err(unread.clone().into());
        }
        self.revision = Some(writer.revision);
        Ok(Some(writer))
    }

    /// While the caller holds the record only renewals can advance it.
    /// A read between two such writes is still of this exact value.
    pub(super) async fn current(&self, live: &Doc) -> bool {
        if Some(live.revision) == self.revision {
            return true;
        }
        let Some(lease) = &self.lease else {
            return false;
        };
        let writer = lease.lock().await;
        Some(live.revision) > self.revision
            && live.revision <= writer.revision
            && live.value == self.value
            && writer.unread.is_none()
    }

    /// A note claim can be answered after a takeover. Do not launch on
    /// an old confirmation, even when the turn needs no further edits.
    pub(super) async fn before_start(&mut self, bus: &Bus) -> Result<()> {
        let Some(mut writer) = self.writer().await? else {
            return Ok(());
        };
        let clock = bus.hub.clock();
        if !fresh(clock.now(), writer.confirmed) {
            writer.renew(bus, &self.name).await?;
            self.revision = Some(writer.revision);
        }
        Ok(())
    }
}

impl Writer {
    async fn renew(&mut self, bus: &Bus, name: &str) -> Result<()> {
        let clock = bus.hub.clock();
        loop {
            let began = clock.now();
            self.revision = bus
                .hub
                .doc_update(name, self.value.clone(), self.revision)
                .await?;
            self.confirmed = began;
            // Even a success may have been delayed beyond the lease.
            if fresh(clock.now(), began) {
                return Ok(());
            }
        }
    }
}

pub(super) struct Keeper(tokio::task::JoinHandle<()>);

impl Drop for Keeper {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Keep the sweep between readers until every outstanding renewal answers.
struct Priority<'a>(&'a watch::Sender<usize>);

impl Drop for Priority<'_> {
    fn drop(&mut self) {
        self.0.send_modify(|n| *n -= 1);
    }
}

impl SeatRt {
    pub(super) async fn keep(&mut self, bus: &Bus, since: Time) -> Result<()> {
        let Some(link) = &bus.link else { return Ok(()) };
        let link = link.for_renewal();
        let mut bus = bus.clone();
        bus.hub = Arc::new(link.clone());
        let document = self.doc.clone();
        let mut doc = document.lock().await;
        let name = doc.name.clone();
        let lease = Arc::new(AsyncMutex::new(Writer {
            revision: doc.revision.context("no seat revision")?,
            value: doc.value.clone(),
            confirmed: since,
            pending: false,
            unread: None,
        }));
        doc.lease = Some(lease.clone());
        drop(doc);
        self.keeper = Some(Keeper(tokio::spawn(async move {
            let clock = bus.hub.clock();
            let mut last = since;
            loop {
                clock.until(last + tuning::beat()).await;
                let priority = Priority(link.renewals());
                priority.0.send_modify(|n| *n += 1);
                let renew = async {
                    let mut writer = lease.lock().await;
                    if writer.pending {
                        // A cancelled save has to be settled by its record.
                        drop(writer);
                        let settled = bus.record(&document).await?;
                        // No relay can start a second save between settlement
                        // and taking the writer back.
                        writer = lease.lock().await;
                        drop(settled);
                    }
                    if let Err(error) = writer.renew(&bus, &name).await {
                        return Err(seat::cause(&bus, seat::name_of(&name), error).await);
                    }
                    Ok(writer.confirmed)
                };
                match link.renewal(&name, last, renew).await {
                    Ok(at) => last = at,
                    Err(error) => {
                        if let Some(unread) = seat::Unread::of(&error) {
                            lease.lock().await.unread = Some(unread.clone());
                        } else {
                            tracing::error!(seat = name, "seat renewal failed: {error:#}");
                            link.over(
                                error
                                    .downcast()
                                    .unwrap_or_else(|e| kit::HubError::Invalid(format!("{e:#}"))),
                            );
                        }
                        return;
                    }
                }
            }
        })));
        Ok(())
    }
}
