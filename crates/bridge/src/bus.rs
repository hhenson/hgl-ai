//! The bus as the bridge sees it: a small seam over `hgl_ai_bus`, so the seat loops run
//! against an in-memory fake in tests.

use std::future::Future;
use std::time::Duration;

use hgl_ai_bus::Registry;
use hgl_ai_bus::{
    Result,
    power::{Claim, DisplacedTree, PowerEvent, Presence},
};
use hgl_ai_proto::build::{ReceiptCheck, ResolvedReceipt};
use hgl_ai_proto::{
    HostRecord, Kind, Note, ProviderTurnUsage, QuotaRefusal, Seat, TaskKey, TreeRecord, UsageRecord,
};

/// Outcome of validating a delivery as a protected build receipt or coordinator
/// build-recovery notice.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BuildDelivery {
    /// Not a protected build receipt or build-recovery notice; handle normally.
    Other,
    /// Validated and resolved protected builder receipt or build-recovery notice.
    Resolved(ResolvedReceipt),
    /// Invalid, unreferenced, stale, or fenced protected build delivery; reject without resuming.
    Rejected(String),
}

pub trait InboxBus: Send + Sync {
    type Inbox: InboxApi<Delivery = Self::Delivery>;
    type Delivery: DeliveryApi;
    #[cfg(feature = "test-util")]
    fn delivery_queued(&self, _seq: u64) {}
    fn inbox(&self, seat: &Seat) -> impl Future<Output = Result<Self::Inbox>> + Send;
    fn routing_last(
        &self,
        seq: u64,
    ) -> impl Future<Output = Result<Option<hgl_ai_proto::routing::RoutingEvent>>> + Send;
    fn screen_delivery(
        &self,
        log: &hgl_ai_proto::screen::ScreenLog,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Write the inbox watchdog's record for `seat`.
    fn inbox_held(
        &self,
        seat: &Seat,
        rec: &hgl_ai_bus::InboxHeld,
    ) -> impl Future<Output = Result<()>> + Send;
    /// The inbox watchdog's record for `seat`.
    fn inbox_held_get(
        &self,
        seat: &Seat,
    ) -> impl Future<Output = Result<hgl_ai_bus::InboxHeld>> + Send;
    /// Compare-and-set update of the durable, authenticated release index for `seat`
    /// (hgl-ai#764), returning the new KV revision.
    fn inbox_release_update(
        &self,
        seat: &Seat,
        rec: &hgl_ai_bus::InboxRelease,
        expected_revision: u64,
    ) -> impl Future<Output = Result<u64>> + Send;
    /// Read and authenticate the durable release index and its current KV revision (`0`
    /// when absent) for `seat` (hgl-ai#764).
    fn inbox_release_get(
        &self,
        seat: &Seat,
    ) -> impl Future<Output = Result<(hgl_ai_bus::InboxRelease, u64)>> + Send;
    /// Inspect reusable notice payload slot `slot`: returns `(is_live_put, current_rev)`.
    fn inbox_release_notice_state(
        &self,
        seat: &Seat,
        slot: u64,
    ) -> impl Future<Output = Result<(bool, u64)>> + Send;
    /// Compare-and-set write of one signed pending notice payload under
    /// `inbox.release.<seat>.n.<slot>` at `expected_revision`, returning its new KV revision.
    fn inbox_release_notice_put(
        &self,
        seat: &Seat,
        slot: u64,
        expected_revision: u64,
        notice: &hgl_ai_bus::PendingNotice,
    ) -> impl Future<Output = Result<u64>> + Send;
    /// Read and authenticate one persisted pending notice payload from `slot`, together
    /// with the observed KV slot revision (`0` when absent).
    fn inbox_release_notice_get(
        &self,
        seat: &Seat,
        slot: u64,
        notice_id: &str,
    ) -> impl Future<Output = Result<(Option<hgl_ai_bus::PendingNotice>, u64)>> + Send;
    /// Compare-and-set subject-rollup purge of `slot` at `expected_revision`, reclaiming
    /// storage immediately while fencing against a displaced bridge.
    fn inbox_release_notice_purge(
        &self,
        seat: &Seat,
        slot: u64,
        expected_revision: u64,
    ) -> impl Future<Output = Result<u64>> + Send;
    /// A lower bound recorded before the first publication of a cleanup receipt.
    fn cleanup_position(&self) -> impl Future<Output = Result<(i128, u64)>> + Send;
    /// Current generation for deferred acknowledgements, even before any
    /// delivery from a replacement consumer has reached this bridge.
    fn inbox_stream(&self, seat: &Seat) -> impl Future<Output = Result<i128>> + Send {
        async move { Ok(self.inbox_progress(seat).await?.stream_created) }
    }
    /// Consumer floor bound to its notes stream, including a zero floor.
    fn inbox_progress(
        &self,
        seat: &Seat,
    ) -> impl Future<Output = Result<hgl_ai_bus::DeliveryStamp>> + Send;
    /// Highest stream sequence guaranteed already settled on `seat`'s inbox consumer.
    fn inbox_settled_through(
        &self,
        _seat: &Seat,
    ) -> impl Future<Output = Result<Option<u64>>> + Send {
        async { Ok(None) }
    }
    /// Check whether a note with `msg_id` is already retained in `HGL_NOTES` for
    /// `recipient` at or after `from`, covering recovery beyond the duplicate window.
    fn retained_note(
        &self,
        _recipient: &Seat,
        _from: u64,
        _msg_id: &str,
    ) -> impl Future<Output = Result<Option<u64>>> + Send {
        async { Ok(None) }
    }
    /// Check whether a note with `msg_id` is already retained on exact `subject` in
    /// `HGL_NOTES` at or after `from`.
    fn retained_note_on(
        &self,
        subject: &str,
        from: u64,
        msg_id: &str,
    ) -> impl Future<Output = Result<Option<hgl_ai_bus::StreamNote>>> + Send;
    /// Validate and resolve a protected build receipt (`hgl.notes.builder.<seat>`) or
    /// coordinator build-recovery notice (`hgl.notes.build-recovery.<seat>`).
    fn resolve_build_delivery(
        &self,
        _delivery: &Self::Delivery,
    ) -> impl Future<Output = Result<BuildDelivery>> + Send {
        async { Ok(BuildDelivery::Other) }
    }
    fn send_with_id(&self, note: &Note, id: &str) -> impl Future<Output = Result<()>> + Send;
}

pub trait LeaseBus: Send + Sync {
    type Lease: LeaseApi;
    #[cfg(feature = "test-util")]
    fn seat_lease_stop(&self, _seat: &Seat, _finished: bool) {}
    /// How long a lease lives without a refresh (`HGL_LOCKS`' `max_age`).
    fn lease_max_age(&self) -> impl Future<Output = Result<Duration>> + Send;
    /// Take the lease `name` in `HGL_LOCKS` (create-if-absent; `BusError::Held` when held).
    fn lock_acquire(
        &self,
        name: &str,
        holder: &str,
    ) -> impl Future<Output = Result<Self::Lease>> + Send;
    /// Take over the lease `name` from `stale`, a holder known to be dead.
    fn lock_take_over(
        &self,
        name: &str,
        holder: &str,
        stale: &str,
    ) -> impl Future<Output = Result<Self::Lease>> + Send;
}

pub trait CheckoutBus: Registry {
    /// Compare the generation against a strict read and delete only that revision.
    fn deregister_if(
        &self,
        key: &str,
        matches: impl FnOnce(&TreeRecord) -> bool + Send,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Before republishing a local tree, skip malformed data but propagate read failures.
    fn tree_record(&self, key: &str) -> impl Future<Output = Result<Option<TreeRecord>>> + Send;
    /// Confirm absence or replacement, or remove the observed generation.
    /// An unreadable record or a concurrent change leaves cleanup pending.
    fn deregister_generation(
        &self,
        key: &str,
        tree: &DisplacedTree,
    ) -> impl Future<Output = Result<()>> + Send {
        self.deregister_if(key, move |record| DisplacedTree::from(record) == *tree)
    }
}

pub trait StateRead: Send + Sync {
    fn state_get(&self, key: &str) -> impl Future<Output = Result<Option<String>>> + Send;
}

pub trait PromptBus: StateRead {
    fn precheck_rules_get(&self) -> impl Future<Output = Result<Option<(String, u64)>>> + Send;
    /// The live host records (`HGL_HOSTS`).
    fn hosts(&self) -> impl Future<Output = Result<Vec<HostRecord>>> + Send;
}

pub trait EventBus: Send + Sync {
    #[cfg(feature = "test-util")]
    fn soft_limit_applied(&self, _warning: &str) {}
    /// Publish one hub event on its kind's subject (hub.md 2, 6); the id is the message
    /// id, so a retried publish is dropped.
    fn publish_event(&self, event: &hgl_ai_proto::Event)
    -> impl Future<Output = Result<()>> + Send;
    fn publish_event_best_effort(
        &self,
        event: hgl_ai_proto::Event,
    ) -> impl Future<Output = ()> + Send {
        async move {
            if let Err(e) = self.publish_event(&event).await {
                hgl_ai_bus::event_publish_failed(&event, &e);
            }
        }
    }
}

pub trait NoteBus: StateRead + EventBus {
    /// This bridge's connection for operations that need JetStream directly.
    /// In-memory test buses have no hub.
    fn jetstream_hub(&self) -> Option<&hgl_ai_bus::Bus> {
        None
    }
    fn send(&self, note: &Note) -> impl Future<Output = Result<()>> + Send;
    /// Send and report the stream sequence (the turn send endpoint, hgl-ai#475). A
    /// lost broker acknowledgement is [`hgl_ai_bus::NoteSendError::Unconfirmed`]: the
    /// note may be stored (hgl-ai#2275).
    fn send_receipt(
        &self,
        note: &Note,
    ) -> impl Future<
        Output = std::result::Result<hgl_ai_bus::SendReceipt, hgl_ai_bus::NoteSendError>,
    > + Send {
        async {
            self.send(note).await?;
            Ok(hgl_ai_bus::SendReceipt {
                seq: 0,
                duplicate: false,
            })
        }
    }
}

pub trait CompletionBus: StateRead + Registry {
    fn screen_turn(
        &self,
        trigger: hgl_ai_proto::Kind,
        seq: u64,
    ) -> impl Future<Output = Result<()>> + Send;
    fn provider_turn(
        &self,
        event: &ProviderTurnUsage,
        turn_id: &str,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Publish one completed turn's record to `HGL_TURNS` (hgl-ai#728).
    fn turn_put(
        &self,
        rec: &hgl_ai_proto::turns::TurnRecord,
    ) -> impl Future<Output = Result<()>> + Send;
}

pub trait TaskBus: Send + Sync {
    /// The exact receipt may have committed just before the bridge lost the
    /// shared cursor write. Capacity relies on that cursor after settlement.
    fn recover_assign_completion(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> impl Future<Output = Result<bool>> + Send {
        async move {
            if !self.completed_in_stream(seat, task, delivery).await? {
                return Ok(false);
            }
            // Replay the idempotent writes. The CAS keeps any later handoff.
            self.assign_done_put(seat, task, delivery).await?;
            Ok(true)
        }
    }

    /// Exact proof: the same stream and sequence.
    fn completed_in_stream(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> impl Future<Output = Result<bool>> + Send;
    fn repair_tree_assignment(
        &self,
        rec: &TreeRecord,
        seq: u64,
    ) -> impl Future<Output = Result<()>> + Send;
    /// An older bridge's unstamped completion of this sequence, written
    /// on the delivery's stream while it is still live (PROTO §8).
    fn legacy_completion(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> impl Future<Output = Result<bool>> + Send;
    fn assign_done_put(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> impl Future<Output = Result<()>> + Send;
    fn ended_delivery(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> impl Future<Output = Result<()>> + Send {
        self.ended_put(seat, task, delivery.seq)
    }
    /// The stream sequence of the note that ended `task` for `seat` (`HGL_ENDED`), if any.
    fn ended_get(
        &self,
        seat: &Seat,
        task: &TaskKey,
    ) -> impl Future<Output = Result<Option<u64>>> + Send;
    /// Record that `task` ended for `seat` at `seq`; a later end already recorded stands.
    fn ended_put(
        &self,
        seat: &Seat,
        task: &TaskKey,
        seq: u64,
    ) -> impl Future<Output = Result<()>> + Send;
}

pub trait HistoryBus: StateRead {
    /// Events of `filter` published since `since`, oldest first, with their stream
    /// sequence and publish time; used to put failed runs in the controller's batch.
    fn history_events(
        &self,
        filter: &str,
        since: chrono::DateTime<chrono::Utc>,
        max: usize,
    ) -> impl Future<Output = Result<Vec<(u64, chrono::DateTime<chrono::Utc>, hgl_ai_proto::Event)>>>
    + Send;
    /// The first event of `filter` after stream sequence `after`, with its publish time:
    /// the oldest such event, so a batch pages forward without holding the history.
    fn event_after(
        &self,
        filter: &str,
        after: u64,
    ) -> impl Future<
        Output = Result<Option<(u64, chrono::DateTime<chrono::Utc>, hgl_ai_proto::Event)>>,
    > + Send;
    /// Write one `HGL_STATE` key (the controller's failed-event cursor).
    fn state_put(&self, key: &str, value: &str) -> impl Future<Output = Result<()>> + Send;
}

pub trait HostBus: Send + Sync {
    fn host_put(&self, rec: &HostRecord) -> impl Future<Output = Result<()>> + Send;
    fn main_event(
        &self,
        _rec: &HostRecord,
        _event: PowerEvent,
    ) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }
    fn main_exit(&self, _host: &str, _id: &str) -> impl Future<Output = Result<()>> + Send {
        async { Ok(()) }
    }
    fn power_event(
        &self,
        id: &str,
        next: Presence,
        event: PowerEvent,
    ) -> impl Future<Output = Result<hgl_ai_proto::Power>> + Send;
    fn power_salvage(
        &self,
        host: &str,
        machine: &str,
        seat: &Seat,
    ) -> impl Future<Output = Result<Vec<(String, hgl_ai_bus::power::DisplacedTree)>>> + Send;
    fn power_salvaged(
        &self,
        key: &str,
        tree: &hgl_ai_bus::power::DisplacedTree,
    ) -> impl Future<Output = Result<()>> + Send;
    fn power_exit(&self, id: &str) -> impl Future<Output = Result<()>> + Send;
    fn host_del(&self, host: &str) -> impl Future<Output = Result<()>> + Send;
    fn host_del_if_unchanged(&self, rec: &HostRecord) -> impl Future<Output = Result<()>> + Send;
    /// The live host whose bridge serves `seat` (PROTO-6).
    fn bridge_host(&self, seat: &Seat) -> impl Future<Output = Result<Option<String>>> + Send;
    fn usage_put(&self, rec: UsageRecord) -> impl Future<Output = Result<()>> + Send;
    fn quota_refusal(
        &self,
        event: &QuotaRefusal,
        turn_id: &str,
    ) -> impl Future<Output = Result<()>> + Send;
}

/// The seat loop owns the whole connection. Turn phases take only their own capabilities.
pub trait BusApi:
    InboxBus
    + LeaseBus
    + CheckoutBus
    + StateRead
    + PromptBus
    + EventBus
    + NoteBus
    + CompletionBus
    + TaskBus
    + HistoryBus
    + HostBus
    + 'static
{
}

/// A held lease: refreshed at its revision (`BusError::LeaseLost` once it is not ours),
/// released when done.
pub trait LeaseApi: Send + Sync + 'static {
    fn claim(&self) -> Claim;
    fn refresh(&mut self) -> impl Future<Output = Result<()>> + Send;
    /// `false`: it was no longer ours, so nothing was deleted.
    fn release(self) -> impl Future<Output = Result<bool>> + Send;
}

pub trait InboxApi: Send + 'static {
    type Delivery: DeliveryApi;
    fn configure_headless(&mut self) {}
    /// Pre-existing unacknowledged deliveries still awaiting redelivery.
    fn startup_pending(&self) -> usize {
        0
    }
    fn startup_time_left(&self) -> Duration {
        Duration::MAX
    }
    fn fetch(
        &mut self,
        max: usize,
        wait: Duration,
    ) -> impl Future<Output = Result<Vec<Self::Delivery>>> + Send;
}

pub trait DeliveryApi: Send + Sync + 'static {
    fn note(&self) -> &Note;
    fn seq(&self) -> u64;
    fn delivered(&self) -> u64;
    /// Actual JetStream subject the hub stored this delivery under.
    fn subject(&self) -> &str;
    /// `Nats-Msg-Id` header stored with this delivery, if any.
    fn msg_id(&self) -> Option<&str> {
        None
    }
    /// When the hub stored it; an in-memory delivery says now.
    fn published_at(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::Utc::now()
    }
    fn stamp(&self) -> hgl_ai_bus::DeliveryStamp;
    fn same_delivery(&self, other: &Self) -> bool {
        self.stamp() == other.stamp()
            && self.note().kind == other.note().kind
            && self.note().recipient == other.note().recipient
            && self.note().task() == other.note().task()
    }
    fn ack(&self) -> impl Future<Output = Result<()>> + Send;
    fn nak(&self, delay: Duration) -> impl Future<Output = Result<()>> + Send;
    /// Stop redelivery without acknowledging: a note that can never be handled.
    fn term(&self) -> impl Future<Output = Result<()>> + Send;
    fn in_progress(&self) -> impl Future<Output = Result<()>> + Send;
}

async fn remember_bridge_seen(bus: &hgl_ai_bus::Bus, host: &str, stamp: &str) {
    // Display history is best effort. Keep its hub call bounded independently
    // of the live heartbeat and the power claim update.
    match tokio::time::timeout(
        Duration::from_secs(1),
        bus.remember_bridge_seen(host, stamp),
    )
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(error)) => tracing::warn!(%error, "recording the bridge's last-seen time"),
        Err(_) => tracing::warn!("recording the bridge's last-seen time timed out"),
    }
}

impl InboxBus for hgl_ai_bus::Bus {
    type Inbox = hgl_ai_bus::Inbox;
    type Delivery = hgl_ai_bus::Delivery;
    async fn inbox(&self, seat: &Seat) -> Result<Self::Inbox> {
        hgl_ai_bus::Bus::inbox(self, seat).await
    }
    async fn routing_last(&self, seq: u64) -> Result<Option<hgl_ai_proto::routing::RoutingEvent>> {
        self.routing_last(seq).await
    }
    async fn screen_delivery(&self, log: &hgl_ai_proto::screen::ScreenLog) -> Result<()> {
        self.screen_delivery(log).await
    }
    async fn inbox_held(&self, seat: &Seat, rec: &hgl_ai_bus::InboxHeld) -> Result<()> {
        self.inbox_held_put(seat, rec).await
    }
    async fn inbox_held_get(&self, seat: &Seat) -> Result<hgl_ai_bus::InboxHeld> {
        Ok(hgl_ai_bus::Bus::inbox_held(self, seat).await?.0)
    }
    async fn inbox_release_update(
        &self,
        seat: &Seat,
        rec: &hgl_ai_bus::InboxRelease,
        expected_revision: u64,
    ) -> Result<u64> {
        hgl_ai_bus::Bus::inbox_release_update(self, seat, rec, expected_revision).await
    }
    async fn inbox_release_get(&self, seat: &Seat) -> Result<(hgl_ai_bus::InboxRelease, u64)> {
        hgl_ai_bus::Bus::inbox_release_get(self, seat).await
    }
    async fn inbox_release_notice_state(&self, seat: &Seat, slot: u64) -> Result<(bool, u64)> {
        hgl_ai_bus::Bus::inbox_release_notice_state(self, seat, slot).await
    }
    async fn inbox_release_notice_put(
        &self,
        seat: &Seat,
        slot: u64,
        expected_revision: u64,
        notice: &hgl_ai_bus::PendingNotice,
    ) -> Result<u64> {
        hgl_ai_bus::Bus::inbox_release_notice_put(self, seat, slot, expected_revision, notice).await
    }
    async fn inbox_release_notice_get(
        &self,
        seat: &Seat,
        slot: u64,
        notice_id: &str,
    ) -> Result<(Option<hgl_ai_bus::PendingNotice>, u64)> {
        hgl_ai_bus::Bus::inbox_release_notice_get(self, seat, slot, notice_id).await
    }
    async fn inbox_release_notice_purge(
        &self,
        seat: &Seat,
        slot: u64,
        expected_revision: u64,
    ) -> Result<u64> {
        hgl_ai_bus::Bus::inbox_release_notice_purge(self, seat, slot, expected_revision).await
    }
    async fn inbox_settled_through(&self, seat: &Seat) -> Result<Option<u64>> {
        hgl_ai_bus::Bus::inbox_settled_through(self, seat).await
    }
    async fn cleanup_position(&self) -> Result<(i128, u64)> {
        let (stream, tail) = self.notes_tail().await?;
        Ok((
            stream
                .parse()
                .map_err(|_| hgl_ai_bus::BusError::Nats("invalid notes generation".into()))?,
            tail,
        ))
    }
    async fn inbox_stream(&self, _seat: &Seat) -> Result<i128> {
        self.notes_created().await
    }
    async fn inbox_progress(&self, seat: &Seat) -> Result<hgl_ai_bus::DeliveryStamp> {
        hgl_ai_bus::Bus::inbox_progress(self, seat).await
    }
    async fn retained_note(
        &self,
        recipient: &Seat,
        from: u64,
        msg_id: &str,
    ) -> Result<Option<u64>> {
        Ok(
            hgl_ai_bus::Bus::retained_note(self, Some(recipient), from.max(1), msg_id)
                .await?
                .map(|n| n.seq),
        )
    }
    async fn retained_note_on(
        &self,
        subject: &str,
        from: u64,
        msg_id: &str,
    ) -> Result<Option<hgl_ai_bus::StreamNote>> {
        hgl_ai_bus::Bus::retained_note_on(self, subject, from.max(1), msg_id).await
    }
    async fn resolve_build_delivery(
        &self,
        delivery: &hgl_ai_bus::Delivery,
    ) -> Result<BuildDelivery> {
        let is_protected_builder_receipt = delivery.subject
            == delivery.note.recipient.builder_subject()
            && delivery.note.kind == Kind::Receipt;
        let is_protected_recovery =
            delivery.subject == delivery.note.recipient.build_recovery_subject();
        if !is_protected_builder_receipt && !is_protected_recovery {
            return Ok(BuildDelivery::Other);
        }
        let item = hgl_ai_bus::StreamNote::with_meta(
            delivery.seq,
            delivery.subject.clone(),
            delivery.msg_id.clone(),
            delivery.note.clone(),
        );
        match hgl_ai_bus::Bus::resolve_build_receipt(self, &item, delivery.msg_id.as_deref(), None)
            .await?
        {
            ReceiptCheck::Valid(resolved) => Ok(BuildDelivery::Resolved(resolved)),
            ReceiptCheck::Invalid(why) => Ok(BuildDelivery::Rejected(why)),
        }
    }
    async fn send_with_id(&self, note: &Note, id: &str) -> Result<()> {
        hgl_ai_bus::Bus::send_with_id(self, note, id)
            .await
            .map(|_| ())
    }
}

impl LeaseBus for hgl_ai_bus::Bus {
    type Lease = hgl_ai_bus::Lease;
    async fn lease_max_age(&self) -> Result<Duration> {
        hgl_ai_bus::Bus::locks_max_age(self).await
    }
    async fn lock_acquire(&self, name: &str, holder: &str) -> Result<Self::Lease> {
        hgl_ai_bus::Bus::lock_acquire(self, name, holder).await
    }
    async fn lock_take_over(&self, name: &str, holder: &str, stale: &str) -> Result<Self::Lease> {
        hgl_ai_bus::Bus::lock_take_over(self, name, holder, stale).await
    }
}

impl CheckoutBus for hgl_ai_bus::Bus {
    async fn deregister_if(
        &self,
        key: &str,
        matches: impl FnOnce(&TreeRecord) -> bool + Send,
    ) -> Result<()> {
        if let Some(entry) = self.tree_entry(key).await?
            && entry.record.key() == key
            && matches(&entry.record)
        {
            self.tree_del_at(key, entry.revision).await?;
        }
        Ok(())
    }

    async fn tree_record(&self, key: &str) -> Result<Option<TreeRecord>> {
        self.tree_for_republish(key).await
    }
}

impl StateRead for hgl_ai_bus::Bus {
    async fn state_get(&self, key: &str) -> Result<Option<String>> {
        Ok(hgl_ai_bus::Bus::state_get(self, key)
            .await?
            .map(|e| e.value))
    }
}

impl PromptBus for hgl_ai_bus::Bus {
    async fn precheck_rules_get(&self) -> Result<Option<(String, u64)>> {
        hgl_ai_bus::Bus::precheck_rules_get(self).await
    }
    async fn hosts(&self) -> Result<Vec<HostRecord>> {
        hgl_ai_bus::Bus::hosts(self).await
    }
}

impl EventBus for hgl_ai_bus::Bus {
    async fn publish_event(&self, event: &hgl_ai_proto::Event) -> Result<()> {
        self.publish_hub_event(event).await.map(drop)
    }
}

impl NoteBus for hgl_ai_bus::Bus {
    fn jetstream_hub(&self) -> Option<&hgl_ai_bus::Bus> {
        Some(self)
    }
    async fn send(&self, note: &Note) -> Result<()> {
        hgl_ai_bus::Bus::send(self, note).await.map(|_| ())
    }
    async fn send_receipt(
        &self,
        note: &Note,
    ) -> std::result::Result<hgl_ai_bus::SendReceipt, hgl_ai_bus::NoteSendError> {
        self.send_tracked(note).await
    }
}

impl CompletionBus for hgl_ai_bus::Bus {
    async fn screen_turn(&self, trigger: hgl_ai_proto::Kind, seq: u64) -> Result<()> {
        self.screen_turn(trigger, seq).await
    }
    async fn provider_turn(&self, event: &ProviderTurnUsage, turn_id: &str) -> Result<()> {
        self.usage_provider_turn(event, turn_id).await.map(drop)
    }
    async fn turn_put(&self, rec: &hgl_ai_proto::turns::TurnRecord) -> Result<()> {
        hgl_ai_bus::Bus::turn_put(self, rec).await.map(drop)
    }
}

impl TaskBus for hgl_ai_bus::Bus {
    async fn completed_in_stream(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> Result<bool> {
        self.completed_in_stream(seat, task, delivery.seq, delivery.stream_created)
            .await
    }
    async fn repair_tree_assignment(&self, rec: &TreeRecord, seq: u64) -> Result<()> {
        hgl_ai_bus::Bus::repair_tree_assignment(self, rec, seq).await
    }
    async fn legacy_completion(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> Result<bool> {
        hgl_ai_bus::Bus::legacy_completion(self, seat, task, delivery).await
    }
    async fn ended_delivery(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> Result<()> {
        hgl_ai_bus::Bus::ended_delivery(self, seat, task, delivery)
            .await
            .map(drop)
    }
    async fn assign_done_put(
        &self,
        seat: &Seat,
        task: &TaskKey,
        delivery: hgl_ai_bus::DeliveryStamp,
    ) -> Result<()> {
        hgl_ai_bus::Bus::assign_done_delivery(self, seat, task, delivery)
            .await
            .map(drop)
    }
    async fn ended_get(&self, seat: &Seat, task: &TaskKey) -> Result<Option<u64>> {
        Ok(hgl_ai_bus::Bus::ended_get(self, seat, task)
            .await?
            .map(|r| r.seq))
    }
    async fn ended_put(&self, seat: &Seat, task: &TaskKey, seq: u64) -> Result<()> {
        hgl_ai_bus::Bus::ended_put(self, seat, task, seq)
            .await
            .map(drop)
    }
}

impl HistoryBus for hgl_ai_bus::Bus {
    async fn history_events(
        &self,
        filter: &str,
        since: chrono::DateTime<chrono::Utc>,
        max: usize,
    ) -> Result<Vec<(u64, chrono::DateTime<chrono::Utc>, hgl_ai_proto::Event)>> {
        let rows = self
            .history(hgl_ai_proto::STREAM_EVENTS, filter, since, max)
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|m| {
                serde_json::from_slice::<hgl_ai_proto::Event>(&m.payload)
                    .ok()
                    .map(|event| (m.seq, m.time, event))
            })
            .collect())
    }
    async fn event_after(
        &self,
        filter: &str,
        after: u64,
    ) -> Result<Option<(u64, chrono::DateTime<chrono::Utc>, hgl_ai_proto::Event)>> {
        // A malformed retained row is skipped, as `event tail` skips one, so it cannot
        // hide the valid events after it.
        let mut after = after;
        loop {
            let Some(message) = self.event_next(filter, after).await? else {
                return Ok(None);
            };
            after = message.seq;
            match serde_json::from_slice::<hgl_ai_proto::Event>(&message.payload) {
                Ok(event) => return Ok(Some((message.seq, message.time, event))),
                Err(e) => tracing::warn!(seq = message.seq, "skipping a malformed event: {e}"),
            }
        }
    }
    async fn state_put(&self, key: &str, value: &str) -> Result<()> {
        hgl_ai_bus::Bus::state_put(self, key, value).await.map(drop)
    }
}

impl HostBus for hgl_ai_bus::Bus {
    async fn host_put(&self, rec: &HostRecord) -> Result<()> {
        hgl_ai_bus::Bus::host_put(self, rec).await?;
        remember_bridge_seen(self, &rec.host, &rec.updated_at).await;
        Ok(())
    }
    async fn main_event(&self, rec: &HostRecord, event: PowerEvent) -> Result<()> {
        let id = rec.bridge.as_ref().expect("bridge record").id.as_str();
        self.main_event(
            &rec.host,
            rec.policy.portable,
            id,
            event,
            chrono::Utc::now().timestamp(),
        )
        .await
    }
    async fn main_exit(&self, host: &str, id: &str) -> Result<()> {
        self.main_exit(host, id).await
    }
    async fn power_event(
        &self,
        id: &str,
        next: Presence,
        event: PowerEvent,
    ) -> Result<hgl_ai_proto::Power> {
        let seen = match &next.member {
            hgl_ai_bus::power::ServiceRecord::Bridge(rec) => {
                Some((rec.host.clone(), rec.updated_at.clone()))
            }
            hgl_ai_bus::power::ServiceRecord::Builder(_) => None,
        };
        let power = self.power_event(id, next, event).await?;
        if power.awake()
            && let Some((host, stamp)) = seen
        {
            remember_bridge_seen(self, &host, &stamp).await;
        }
        Ok(power)
    }
    async fn power_salvage(
        &self,
        host: &str,
        machine: &str,
        seat: &Seat,
    ) -> Result<Vec<(String, hgl_ai_bus::power::DisplacedTree)>> {
        self.power_salvage(host, machine, seat).await
    }
    async fn power_salvaged(
        &self,
        key: &str,
        tree: &hgl_ai_bus::power::DisplacedTree,
    ) -> Result<()> {
        self.power_salvaged(key, tree).await
    }
    async fn power_exit(&self, id: &str) -> Result<()> {
        self.power_exit(id).await
    }
    async fn host_del(&self, host: &str) -> Result<()> {
        hgl_ai_bus::Bus::host_del(self, host).await
    }
    async fn host_del_if_unchanged(&self, rec: &HostRecord) -> Result<()> {
        hgl_ai_bus::Bus::host_del_if_unchanged(self, rec).await
    }
    async fn bridge_host(&self, seat: &Seat) -> Result<Option<String>> {
        hgl_ai_bus::Bus::bridge_host(self, seat).await
    }
    async fn usage_put(&self, mut rec: UsageRecord) -> Result<()> {
        match self.usage_account_label(&rec.account).await {
            Ok(label) => rec.label = label,
            Err(e) => tracing::warn!(account = %rec.account, "reading the usage label: {e}"),
        }
        hgl_ai_bus::Bus::usage_put(self, &rec).await?;
        // The host's other logins of the runtime are no longer current (hgl-ai#1219).
        if let Err(e) = hgl_ai_bus::Bus::usage_supersede(self, &rec).await {
            tracing::warn!(account = %rec.account, "marking replaced logins: {e}");
        }
        Ok(())
    }
    async fn quota_refusal(&self, event: &QuotaRefusal, turn_id: &str) -> Result<()> {
        self.usage_quota_refusal(event, turn_id).await.map(drop)
    }
}

impl BusApi for hgl_ai_bus::Bus {}

impl LeaseApi for hgl_ai_bus::Lease {
    fn claim(&self) -> Claim {
        self.claim()
    }
    async fn refresh(&mut self) -> Result<()> {
        hgl_ai_bus::Lease::refresh(self).await
    }
    async fn release(self) -> Result<bool> {
        hgl_ai_bus::Lease::release(self).await
    }
}

impl InboxApi for hgl_ai_bus::Inbox {
    fn configure_headless(&mut self) {
        self.allow_unknown_kinds();
        self.bind_release_decisions();
    }
    type Delivery = hgl_ai_bus::Delivery;
    fn startup_pending(&self) -> usize {
        hgl_ai_bus::Inbox::startup_pending(self)
    }
    fn startup_time_left(&self) -> Duration {
        hgl_ai_bus::Inbox::startup_time_left(self)
    }
    async fn fetch(&mut self, max: usize, wait: Duration) -> Result<Vec<Self::Delivery>> {
        hgl_ai_bus::Inbox::fetch(self, max, wait).await
    }
}

impl DeliveryApi for hgl_ai_bus::Delivery {
    fn stamp(&self) -> hgl_ai_bus::DeliveryStamp {
        self.stamp()
    }
    fn note(&self) -> &Note {
        &self.note
    }
    fn seq(&self) -> u64 {
        self.seq
    }
    fn delivered(&self) -> u64 {
        self.delivered
    }
    fn subject(&self) -> &str {
        &self.subject
    }
    fn msg_id(&self) -> Option<&str> {
        self.msg_id.as_deref()
    }
    fn published_at(&self) -> chrono::DateTime<chrono::Utc> {
        self.published_at
    }
    async fn ack(&self) -> Result<()> {
        hgl_ai_bus::Delivery::ack(self).await
    }
    async fn nak(&self, delay: Duration) -> Result<()> {
        hgl_ai_bus::Delivery::nak(self, delay).await
    }
    async fn term(&self) -> Result<()> {
        hgl_ai_bus::Delivery::term(self).await
    }
    async fn in_progress(&self) -> Result<()> {
        hgl_ai_bus::Delivery::in_progress(self).await
    }
}
