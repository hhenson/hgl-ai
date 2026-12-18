//! The owner channel's primitives (docs/owner.md §4): events on `HGL_OWNER`, a durable
//! feed of them for the console, reading a stream's recent history, and the
//! `HGL_THREADS` and `HGL_METRICS` buckets. The meaning of the events is the `owner`
//! crate's; this module moves bytes.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use async_nats::jetstream::consumer::{AckPolicy, DeliverPolicy, pull};
use async_nats::jetstream::{
    self, AckKind, ErrorCode,
    context::{Publish, PublishErrorKind},
    message::StreamMessage,
    response::Response,
    stream::{
        DirectGetErrorKind, LastRawMessageErrorKind, RawMessage, RawMessageErrorKind, Stream,
    },
};
use futures::StreamExt;
use hgl_ai_proto::{
    CONSOLE_PREFIX, KV_CONSOLE, KV_METRICS, KV_SLACK, KV_THREADS, MetricsSample, OWNER_PREFIX,
    STREAM_NOTES, STREAM_OWNER, Seat,
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{
    Bus, BusError, HUB_API_PREFIX, InboxNote, MAX_NOTE_BYTES, Result, SendReceipt,
    check_inbox_seat, check_kv_key, keys, kv_read, list_json, list_json_strict, live_entry,
    missing, nats, publish_error, put_json, reader,
};

// Separate the receipt event signature from ordinary signed notes.
fn approval_bytes(payload: &[u8]) -> Vec<u8> {
    [b"hgl-ai receipt approval v1\0".as_slice(), payload].concat()
}

fn receipt_ref(note: &hgl_ai_proto::Note, seq: u64) -> hgl_ai_proto::EventNoteRef {
    hgl_ai_proto::EventNoteRef {
        seq,
        kind: hgl_ai_proto::Kind::Receipt,
        from: note.sender.clone(),
    }
}

/// One message of a stream, as a feed or a history read returns it.
pub struct StreamMsg {
    pub seq: u64,
    pub subject: String,
    /// When the hub stored it.
    pub time: chrono::DateTime<chrono::Utc>,
    pub payload: Vec<u8>,
    handle: Option<jetstream::Message>,
}

impl StreamMsg {
    /// A message not bound to the hub, for tests.
    pub fn detached(seq: u64, subject: &str, payload: Vec<u8>) -> StreamMsg {
        StreamMsg {
            seq,
            subject: subject.to_string(),
            time: chrono::Utc::now(),
            payload,
            handle: None,
        }
    }

    pub async fn ack(&self) -> Result<()> {
        match &self.handle {
            Some(m) => m
                .double_ack()
                .await
                .map_err(|e| nats(&format!("acknowledging event {}", self.seq), e)),
            None => Ok(()),
        }
    }

    pub async fn nak(&self, delay: Duration) -> Result<()> {
        match &self.handle {
            Some(m) => m
                .ack_with(AckKind::Nak(Some(delay)))
                .await
                .map_err(|e| nats(&format!("returning event {}", self.seq), e)),
            None => Ok(()),
        }
    }
}

fn to_msg(m: jetstream::Message, keep: bool) -> Result<StreamMsg> {
    let info = m.info().map_err(|e| nats("reading message metadata", e))?;
    let seq = info.stream_sequence;
    let time = chrono::DateTime::from_timestamp(
        info.published.unix_timestamp(),
        info.published.nanosecond(),
    )
    .unwrap_or_else(chrono::Utc::now);
    Ok(StreamMsg {
        seq,
        subject: m.subject.to_string(),
        time,
        payload: m.payload.to_vec(),
        handle: keep.then_some(m),
    })
}

pub(crate) fn raw_time(m: &StreamMessage) -> chrono::DateTime<chrono::Utc> {
    chrono::DateTime::from_timestamp(m.time.unix_timestamp(), m.time.nanosecond())
        .unwrap_or(chrono::DateTime::UNIX_EPOCH)
}

fn raw_msg(m: StreamMessage) -> StreamMsg {
    StreamMsg {
        time: raw_time(&m),
        seq: m.sequence,
        subject: m.subject.to_string(),
        payload: m.payload.to_vec(),
        handle: None,
    }
}

const OWNER_GET: &str = "STREAM.MSG.GET.HGL_OWNER";

/// A durable consumer of `HGL_OWNER` (the console's): every event once, in order, one
/// in flight at a time.
pub struct Feed {
    consumer: jetstream::consumer::PullConsumer,
}

impl Feed {
    /// Wait up to `wait` for the next event. The feed holds one event in flight, so this
    /// asks for one: a request for more would wait out `wait` for events that cannot come
    /// before this one is acknowledged.
    pub async fn next(&mut self, wait: Duration) -> Result<Option<StreamMsg>> {
        let mut batch = self
            .consumer
            .fetch()
            .max_messages(1)
            .expires(wait.max(Duration::from_millis(10)))
            .messages()
            .await
            .map_err(|e| nats("reading the owner feed", e))?;
        match batch.next().await {
            Some(Ok(m)) => Ok(Some(to_msg(m, true)?)),
            Some(Err(e)) => Err(nats("reading the owner feed", e)),
            None => Ok(None),
        }
    }
}

static EVENT_PUBLISH_FAILURES: AtomicU64 = AtomicU64::new(0);

/// Number of sidecar event publishes this process could not confirm.
pub fn event_publish_failure_count() -> u64 {
    EVENT_PUBLISH_FAILURES.load(Ordering::Relaxed)
}

/// Count and alert on a failed sidecar publish without changing the note's outcome.
pub fn event_publish_failed(event: &hgl_ai_proto::Event, error: &BusError) {
    let failures = EVENT_PUBLISH_FAILURES.fetch_add(1, Ordering::Relaxed) + 1;
    tracing::error!(
        target: "hgl_ai_bus",
        event = %event.id,
        kind = %event.kind,
        failures,
        "ALERT: event publication failed beside its confirmed note or record: {error}"
    );
}

impl Bus {
    /// Read an immutable owner event by its stream sequence.
    pub async fn owner_event_at(&self, seq: u64) -> Result<StreamMsg> {
        let stream = self
            .js
            .get_stream_no_info(STREAM_OWNER)
            .await
            .map_err(|e| nats("opening the owner stream", e))?;
        self.stream_raw(STREAM_OWNER, &stream, seq, None)
            .await?
            .map(raw_msg)
            .ok_or_else(|| {
                nats(
                    "reading an owner event",
                    format!("no message at sequence {seq}"),
                )
            })
    }

    /// Read the last event on a subject from the owner stream leader.
    pub async fn owner_event_last(&self, subject: &str) -> Result<Option<StreamMsg>> {
        let stream = self
            .js
            .get_stream_no_info(STREAM_OWNER)
            .await
            .map_err(|e| nats("opening the owner stream", e))?;
        self.guarded(&self.api_subject(OWNER_GET), async {
            match stream.get_last_raw_message_by_subject(subject).await {
                Ok(message) => Ok(Some(raw_msg(message))),
                Err(e) if e.kind() == LastRawMessageErrorKind::NoMessageFound => Ok(None),
                Err(e) => Err(nats("reading the last owner event", e)),
            }
        })
        .await
    }

    /// Read the first event on a subject strictly after `seq`, from the stream leader.
    pub async fn owner_event_next(&self, subject: &str, seq: u64) -> Result<Option<StreamMsg>> {
        let Some(from) = seq.checked_add(1) else {
            return Ok(None);
        };
        let stream = self
            .js
            .get_stream_no_info(STREAM_OWNER)
            .await
            .map_err(|e| nats("opening the owner stream", e))?;
        self.stream_raw(STREAM_OWNER, &stream, from, Some(subject))
            .await
            .map(|message| message.map(raw_msg))
    }

    /// Observe the oldest eligible note beyond the inbox's acknowledgement floor. Use
    /// stream lookups alone, so no consumer is created and no delivery or ack is spent.
    /// As with `peek`, old broadcasts are excluded, and an absent inbox has no broadcasts.
    pub async fn oldest_inbox_note(&self, seat: &Seat) -> Result<Option<InboxNote>> {
        let (stream, info) = self.inbox_consumer(seat).await?;
        let from = match &info {
            Some(i) if i.num_ack_pending == 0 && i.num_pending == 0 => return Ok(None),
            Some(i) if i.num_ack_pending == 0 => i.delivered.stream_sequence + 1,
            Some(i) => i.ack_floor.stream_sequence + 1,
            None => 1,
        };
        self.first_inbox_note(&stream, seat, info.as_ref(), from)
            .await
    }

    /// The notes stream and `seat`'s durable inbox state, if the inbox exists.
    pub(crate) async fn inbox_consumer(
        &self,
        seat: &Seat,
    ) -> Result<(Stream<()>, Option<jetstream::consumer::Info>)> {
        use jetstream::context::ConsumerInfoErrorKind;

        check_inbox_seat(seat)?;
        let stream = self
            .js
            .get_stream_no_info(STREAM_NOTES)
            .await
            .map_err(|e| nats("opening the notes stream", e))?;
        let consumer = seat.consumer();
        let info = self
            .guarded(
                &self.api_subject(&format!("CONSUMER.INFO.{STREAM_NOTES}.{consumer}")),
                async {
                    match stream.consumer_info(&consumer).await {
                        Ok(info) => Ok(Some(info)),
                        Err(e) if e.kind() == ConsumerInfoErrorKind::NotFound => Ok(None),
                        Err(e) => Err(nats("reading inbox acknowledgement state", e)),
                    }
                },
            )
            .await?;
        Ok((stream, info))
    }

    /// The subjects an inbox reads, each with the earliest publish time it accepts there:
    /// broadcasts from before the inbox existed are skipped.
    pub(crate) fn inbox_subjects(
        seat: &Seat,
        info: Option<&jetstream::consumer::Info>,
    ) -> Vec<(String, Option<time::OffsetDateTime>)> {
        [
            seat.subject(),
            seat.owner_subject(),
            seat.screen_subject(),
            seat.builder_subject(),
            seat.build_recovery_subject(),
            seat.deploy_subject(),
        ]
        .into_iter()
        .map(|s| (s, None))
        .chain(info.map(|i| (Seat::broadcast().subject(), Some(i.created))))
        .collect()
    }

    /// The first note at or after `from` that the inbox would accept.
    pub(crate) async fn first_inbox_note(
        &self,
        stream: &Stream<()>,
        seat: &Seat,
        info: Option<&jetstream::consumer::Info>,
        from: u64,
    ) -> Result<Option<InboxNote>> {
        let mut oldest: Option<InboxNote> = None;
        for (subject, since) in Self::inbox_subjects(seat, info) {
            let mut seq = from;
            while let Some(m) = self
                .stream_raw(STREAM_NOTES, stream, seq, Some(&subject))
                .await?
            {
                if oldest.is_some_and(|o| m.sequence >= o.seq) {
                    break;
                }
                if since.is_none_or(|start| m.time >= start)
                    && self
                        .intake
                        .parse(
                            m.subject.as_str(),
                            &m.payload,
                            Some(&m.headers),
                            m.time.unix_timestamp(),
                        )
                        .is_ok()
                {
                    oldest = Some(InboxNote {
                        seq: m.sequence,
                        published_at: raw_time(&m),
                        known: true,
                    });
                    break;
                }
                seq = m.sequence + 1;
            }
        }
        Ok(oldest)
    }

    pub(super) async fn stream_raw<I>(
        &self,
        name: &str,
        stream: &Stream<I>,
        seq: u64,
        filter: Option<&str>,
    ) -> Result<Option<StreamMessage>> {
        self.guarded(
            &self.api_subject(&format!("STREAM.MSG.GET.{name}")),
            async {
                let message = match filter {
                    Some(filter) => stream.get_first_raw_message_by_subject(filter, seq).await,
                    None => stream.get_raw_message(seq).await,
                };
                match message {
                    Ok(m) => Ok(Some(m)),
                    Err(e) if e.kind() == RawMessageErrorKind::NoMessageFound => Ok(None),
                    Err(e) => Err(nats(&format!("reading {name} at sequence {seq}"), e)),
                }
            },
        )
        .await
    }

    /// The first match on `filter` at or after `since`, by sequence only. Older
    /// JetStream servers accept the subject and sequence form, so the caller can
    /// apply the time cutoff there.
    async fn first_match_by_sequence(
        &self,
        name: &str,
        stream: &Stream,
        filter: &str,
        since: chrono::DateTime<chrono::Utc>,
    ) -> Result<Option<StreamMessage>> {
        let state = &stream.cached_info().state;
        if (since.timestamp(), since.timestamp_subsec_nanos())
            > (
                state.first_timestamp.unix_timestamp(),
                state.first_timestamp.nanosecond(),
            )
        {
            #[derive(serde::Deserialize)]
            struct Reply {
                message: RawMessage,
            }
            let request = serde_json::json!({
                "start_time": since.to_rfc3339(),
                "next_by_subj": filter,
            });
            let api = format!("STREAM.MSG.GET.{name}");
            let response: Response<Reply> = self
                .guarded(&self.api_subject(&api), async {
                    self.js
                        .request(api, &request)
                        .await
                        .map_err(|e| nats("finding history by time", e))
                })
                .await?;
            match response {
                Response::Ok(reply) => {
                    return StreamMessage::try_from(reply.message)
                        .map(Some)
                        .map_err(|e| nats("decoding an event", e));
                }
                Response::Err { error } if error.error_code() == ErrorCode::NO_MESSAGE_FOUND => {
                    return Ok(None);
                }
                Response::Err { error } if error.error_code() == ErrorCode::INVALID_JSON => {}
                Response::Err { error } => {
                    return Err(nats("finding history by time", error));
                }
            }
        }
        self.stream_raw(name, stream, state.first_sequence, Some(filter))
            .await
    }

    /// Publish one owner-channel event to `subject` (under `hgl.owner.` or `hgl.console.`)
    /// with a message id, so a retry is dropped. The hub refuses a subject the
    /// connection's hub user may not publish (OWN-5).
    pub async fn publish_event(
        &self,
        subject: &str,
        payload: &[u8],
        msg_id: &str,
    ) -> Result<SendReceipt> {
        self.publish_owner_event(subject, payload, Publish::build().message_id(msg_id), None)
            .await
    }

    /// Publish a bounded routing decision with an idempotent message id.
    pub async fn publish_routing(
        &self,
        subject: &str,
        payload: &[u8],
        id: &str,
    ) -> Result<SendReceipt> {
        let parts: Vec<_> = subject.split('.').collect();
        if parts.len() != 5
            || parts[..3] != ["hgl", "routing", "event"]
            || parts[3].is_empty()
            || !parts[3]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-=".contains(&b))
            || parts[4].parse::<u64>().is_err()
            || payload.len() > crate::MAX_VALUE_BYTES
        {
            return Err(BusError::Nats("invalid routing event".into()));
        }
        let ack = self
            .guarded(subject, async {
                self.js
                    .send_publish(
                        subject.to_string(),
                        Publish::build()
                            .payload(payload.to_vec().into())
                            .message_id(id),
                    )
                    .await
                    .map_err(|e| publish_error(subject, e))?
                    .await
                    .map_err(|e| publish_error(subject, e))
            })
            .await?;
        Ok(SendReceipt {
            seq: ack.sequence,
            duplicate: ack.duplicate,
        })
    }

    /// Publish the event beside an already-confirmed note or record. The original path
    /// stays authoritative: a failed sidecar is counted and alerted, never returned.
    pub async fn publish_hub_event_best_effort(&self, event: &hgl_ai_proto::Event) {
        if let Err(e) = self.publish_hub_event(event).await {
            event_publish_failed(event, &e);
        }
    }

    /// Publish one hub event on its kind's one subject, with the event's `id` as the
    /// message id, so a retry or a redelivery is dropped (hub.md §2, §6). The envelope
    /// is validated; the hub refuses a subject the connection's hub user may not
    /// publish (the access table, hgl-ai#1006).
    pub async fn publish_hub_event(&self, event: &hgl_ai_proto::Event) -> Result<SendReceipt> {
        self.publish_checked_event(event, false).await
    }

    async fn publish_checked_event(
        &self,
        event: &hgl_ai_proto::Event,
        corroborated: bool,
    ) -> Result<SendReceipt> {
        event
            .check()
            .map_err(|e| BusError::Nats(format!("invalid event: {e}")))?;
        let subject = event.kind.subject();
        let payload = serde_json::to_vec(event)
            .map_err(|e| BusError::Nats(format!("encoding the event: {e}")))?;
        if payload.len() > crate::MAX_VALUE_BYTES {
            return Err(BusError::Nats(format!(
                "the event is {} bytes; the limit is {}",
                payload.len(),
                crate::MAX_VALUE_BYTES
            )));
        }
        let mut publish = Publish::build().message_id(&event.id);
        if corroborated && let Some(key) = &self.note_signer {
            publish = publish.header(
                crate::note_auth::SIGNATURE,
                crate::note_auth::sign(
                    key,
                    &event.id,
                    chrono::Utc::now().timestamp(),
                    &approval_bytes(&payload),
                    None,
                )?,
            );
        }
        let ack = self
            .guarded(&subject, async {
                self.js
                    .send_publish(subject.clone(), publish.payload(payload.into()))
                    .await
                    .map_err(|e| publish_error(&subject, e))?
                    .await
                    .map_err(|e| publish_error(&subject, e))
            })
            .await?;
        Ok(SendReceipt {
            seq: ack.sequence,
            duplicate: ack.duplicate,
        })
    }

    /// Only the bridge's post-ack observation can sign a receipt event.
    /// Ordinary event publishing never signs caller-supplied references.
    pub async fn publish_receipt_event(
        &self,
        note: &hgl_ai_proto::Note,
        sent: SendReceipt,
        after: Option<(u64, i64)>,
    ) -> Result<SendReceipt> {
        let Some(mut event) = hgl_ai_proto::Event::for_note(note)
            .filter(|e| e.kind == hgl_ai_proto::EventKind::Receipt)
        else {
            return Err(BusError::Nats("expected a receipt".into()));
        };
        if !sent.duplicate
            && let Some((id, updated)) = after
            && note.receipt_checkout.as_ref().and_then(|c| c.owner_approval) == Some(id)
            && let Ok(Some(stored)) = self.retained_note_on(&note.subject(), sent.seq, &event.id).await
            && stored.seq == sent.seq && stored.note == *note
            // A restoration updates the decision even if its ID stays the same.
            && stored.published_at.is_some_and(|at| updated < at)
        {
            event.note = Some(receipt_ref(note, sent.seq));
        }
        self.publish_checked_event(&event, event.note.is_some())
            .await
    }

    /// Corroborate an already authenticated original, never a forwarded copy.
    /// A missing or ordinary event provides no historical approval evidence.
    pub async fn confirmed_owner_approval(
        &self,
        source: &crate::StreamNote,
    ) -> Result<Option<u64>> {
        let Some(id) = source
            .note
            .receipt_checkout
            .as_ref()
            .and_then(|c| c.owner_approval)
        else {
            return Ok(None);
        };
        let Some(since) = source
            .published_at
            .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        else {
            return Ok(None);
        };
        let Some(mut expected) = hgl_ai_proto::Event::for_note(&source.note) else {
            return Ok(None);
        };
        if expected.kind != hgl_ai_proto::EventKind::Receipt
            || source.msg_id.as_ref() != Some(&expected.id)
        {
            return Ok(None);
        }
        let Some(key) = self.original_signer(source).await? else {
            return Ok(None);
        };
        expected.note = Some(receipt_ref(&source.note, source.seq));
        let name = hgl_ai_proto::STREAM_EVENTS;
        let subject = expected.kind.subject();
        let stream = self
            .js
            .get_stream(name)
            .await
            .map_err(|e| missing(name, e))?;
        let mut confirmed = None;
        self.scan_by_sequence(name, &stream, &[subject], since, |m| {
            if m.headers
                .get(async_nats::header::NATS_MESSAGE_ID)
                .is_none_or(|v| v.as_str() != expected.id)
            {
                return true;
            }
            if serde_json::from_slice::<hgl_ai_proto::Event>(&m.payload)
                .ok()
                .as_ref()
                == Some(&expected)
                && crate::note_auth::signed_by(
                    &key,
                    &m.headers,
                    &approval_bytes(&m.payload),
                    m.time.unix_timestamp(),
                )
            {
                confirmed = Some(id);
            }
            false
        })
        .await?;
        Ok(confirmed)
    }

    /// Find a retained event by id, irrespective of its age.
    pub async fn event_find(&self, id: &str) -> Result<Option<hgl_ai_proto::Event>> {
        let mut found = None;
        self.scan_history(
            hgl_ai_proto::STREAM_EVENTS,
            vec![format!("{}.>", hgl_ai_proto::EVENTS_PREFIX)],
            chrono::DateTime::UNIX_EPOCH,
            |message| {
                if let Ok(event) = serde_json::from_slice::<hgl_ai_proto::Event>(&message.payload)
                    && event.id == id
                {
                    found = Some(event);
                    return false;
                }
                true
            },
        )
        .await?;
        Ok(found)
    }

    /// The first event of `subject` after stream sequence `seq`, read by sequence and
    /// subject only: the oldest such event, so a reader can page forward without holding
    /// the history (hgl-ai#1023).
    pub async fn event_next(&self, subject: &str, seq: u64) -> Result<Option<StreamMsg>> {
        let Some(from) = seq.checked_add(1) else {
            return Ok(None);
        };
        let stream = self
            .js
            .get_stream_no_info(hgl_ai_proto::STREAM_EVENTS)
            .await
            .map_err(|e| nats("opening the events stream", e))?;
        self.stream_raw(hgl_ai_proto::STREAM_EVENTS, &stream, from, Some(subject))
            .await
            .map(|message| message.map(raw_msg))
    }

    /// Current stream tail sequence of `HGL_EVENTS` (`0` when empty), read via
    /// `STREAM.INFO.HGL_EVENTS` (`Target::BySequence(STREAM_EVENTS)`).
    pub async fn events_tail_seq(&self) -> Result<u64> {
        let stream = self
            .guarded(
                &self.api_subject(&format!("STREAM.INFO.{}", hgl_ai_proto::STREAM_EVENTS)),
                async {
                    self.js
                        .get_stream(hgl_ai_proto::STREAM_EVENTS)
                        .await
                        .map_err(|e| missing(&format!("stream {}", hgl_ai_proto::STREAM_EVENTS), e))
                },
            )
            .await?;
        Ok(stream.cached_info().state.last_sequence)
    }

    /// The provisioned durable of one event responder (hub.md §6): the admin makes it,
    /// the responder's role pulls from and acknowledges it; the access table grants no
    /// create. An event published while the responder is away waits there, and a
    /// republication with the same id was already dropped at publish.
    pub async fn events_feed(&self, responder: &str) -> Result<Feed> {
        let consumer = self
            .js
            .get_consumer_from_stream(
                hgl_ai_proto::responder_consumer(responder),
                hgl_ai_proto::STREAM_EVENTS,
            )
            .await
            .map_err(|e| nats(&format!("opening the events feed {responder}"), e))?;
        Ok(Feed { consumer })
    }

    /// Publish an owner event once on a subject unique to its source reply or action.
    /// Returns false if the subject has already been used, even after the dedup window.
    pub async fn publish_slack_event(&self, subject: &str, payload: &[u8]) -> Result<bool> {
        match self.publish_event_after(subject, payload, 0).await {
            Ok(_) => Ok(true),
            Err(BusError::Conflict { .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Compare-and-append an owner event with the previous sequence on its subject.
    /// Use zero when creating the first event on the subject.
    pub async fn publish_event_after(
        &self,
        subject: &str,
        payload: &[u8],
        previous: u64,
    ) -> Result<SendReceipt> {
        self.publish_event_after_with_id(subject, payload, previous, None)
            .await
    }

    /// Compare-and-append an owner event, with a stable ID for retries after a lost reply.
    pub async fn publish_event_after_with_id(
        &self,
        subject: &str,
        payload: &[u8],
        previous: u64,
        id: Option<&str>,
    ) -> Result<SendReceipt> {
        let publish = Publish::build().expected_last_subject_sequence(previous);
        self.publish_owner_event(
            subject,
            payload,
            if let Some(id) = id {
                publish.message_id(id)
            } else {
                publish
            },
            Some(previous),
        )
        .await
    }

    async fn publish_owner_event(
        &self,
        subject: &str,
        payload: &[u8],
        publish: Publish,
        previous: Option<u64>,
    ) -> Result<SendReceipt> {
        let ok = subject == hgl_ai_proto::GATE_SPEED_PAGE
            || [OWNER_PREFIX, CONSOLE_PREFIX]
                .iter()
                .any(|p| subject.strip_prefix(p).is_some_and(|r| r.starts_with('.')));
        if !ok {
            return Err(BusError::Nats(format!(
                "{subject} is not an owner-channel subject"
            )));
        }
        if payload.len() > MAX_NOTE_BYTES {
            return Err(BusError::Nats(format!(
                "the event is {} bytes; the limit is {MAX_NOTE_BYTES}",
                payload.len()
            )));
        }
        let publish = publish.payload(payload.to_vec().into());
        let ack = self
            .guarded(subject, async {
                self.js
                    .send_publish(subject.to_string(), publish)
                    .await
                    .map_err(|e| publish_error(subject, e))?
                    .await
                    .map_err(|e| {
                        if let Some(expected) = previous
                            && e.kind() == PublishErrorKind::WrongLastSequence
                        {
                            return BusError::Conflict {
                                key: subject.into(),
                                expected,
                            };
                        }
                        publish_error(subject, e)
                    })
            })
            .await?;
        Ok(SendReceipt {
            seq: ack.sequence,
            duplicate: ack.duplicate,
        })
    }

    /// The durable feed `name` over `HGL_OWNER` with these subject filters, created or
    /// updated on first use.
    pub async fn owner_feed(&self, name: &str, filters: Vec<String>) -> Result<Feed> {
        let stream = self
            .js
            .get_stream(STREAM_OWNER)
            .await
            .map_err(|e| missing(&format!("stream {STREAM_OWNER}"), e))?;
        let consumer = stream
            .create_consumer(pull::Config {
                durable_name: Some(name.to_string()),
                description: Some(format!("owner feed {name}")),
                deliver_policy: DeliverPolicy::All,
                ack_policy: AckPolicy::Explicit,
                ack_wait: Duration::from_secs(60),
                // One event at a time, so a thread's events fold in order: a later one is
                // never delivered while an earlier one waits for redelivery.
                max_ack_pending: 1,
                filter_subjects: filters,
                ..Default::default()
            })
            .await
            .map_err(|e| nats(&format!("opening the owner feed {name}"), e))?;
        Ok(Feed { consumer })
    }

    /// Open the separately provisioned page feed without changing the ordinary owner durable.
    pub async fn gate_speed_feed(&self) -> Result<Feed> {
        let consumer = self
            .js
            .get_consumer_from_stream(hgl_ai_proto::GATE_SPEED_FEED, STREAM_OWNER)
            .await
            .map_err(|e| nats("opening the protected gate-speed page feed", e))?;
        Ok(Feed { consumer })
    }

    /// The messages of `stream` on `filter` stored since `since`, oldest first, at most
    /// `max` (the newest `max` when there are more). Nothing is acknowledged.
    pub async fn history(
        &self,
        stream: &str,
        filter: &str,
        since: chrono::DateTime<chrono::Utc>,
        max: usize,
    ) -> Result<Vec<StreamMsg>> {
        self.history_filtered(stream, vec![filter.into()], since, max)
            .await
    }

    /// The first message on `filter` since `since` that `found` accepts: every retained
    /// message is visited, so no count of newer messages can hide it.
    pub async fn history_find(
        &self,
        stream: &str,
        filter: &str,
        since: chrono::DateTime<chrono::Utc>,
        mut found: impl FnMut(&StreamMsg) -> bool,
    ) -> Result<Option<StreamMsg>> {
        let mut hit = None;
        self.scan_history(stream, vec![filter.into()], since, |message| {
            if found(&message) {
                hit = Some(message);
                return false;
            }
            true
        })
        .await?;
        Ok(hit)
    }

    /// Find a retained routing event by ID, irrespective of its age.
    pub async fn routing_find(
        &self,
        id: &str,
    ) -> Result<Option<hgl_ai_proto::routing::RoutingEvent>> {
        let mut found = None;
        self.scan_history(
            hgl_ai_proto::STREAM_ROUTING,
            vec![format!("{}.>", hgl_ai_proto::ROUTING_PREFIX)],
            chrono::DateTime::UNIX_EPOCH,
            |message| {
                if let Ok(event) =
                    serde_json::from_slice::<hgl_ai_proto::routing::RoutingEvent>(&message.payload)
                    && event.id == id
                {
                    found = Some(event);
                    return false;
                }
                true
            },
        )
        .await?;
        Ok(found)
    }

    /// Find the last decision for a source note, including across replanned tasks.
    pub async fn routing_last(
        &self,
        trigger: u64,
    ) -> Result<Option<hgl_ai_proto::routing::RoutingEvent>> {
        let notes = self
            .js
            .get_stream_no_info(STREAM_NOTES)
            .await
            .map_err(|e| nats("opening the notes stream", e))?;
        let since = self
            .stream_raw(STREAM_NOTES, &notes, trigger, None)
            .await?
            .map(|message| raw_time(&message))
            .unwrap_or(chrono::DateTime::UNIX_EPOCH);
        let mut last = None;
        self.scan_history(
            hgl_ai_proto::STREAM_ROUTING,
            vec![format!("{}.>", hgl_ai_proto::ROUTING_PREFIX)],
            since,
            |message| {
                if let Ok(event) =
                    serde_json::from_slice::<hgl_ai_proto::routing::RoutingEvent>(&message.payload)
                    && event.trigger == trigger
                {
                    last = Some(event);
                }
                true
            },
        )
        .await?;
        Ok(last)
    }

    /// Read a stream's history across subject filters, in stream sequence order.
    pub async fn history_filtered(
        &self,
        stream: &str,
        filters: Vec<String>,
        since: chrono::DateTime<chrono::Utc>,
        max: usize,
    ) -> Result<Vec<StreamMsg>> {
        if max == 0 {
            return Ok(Vec::new());
        }
        let mut out = VecDeque::new();
        self.scan_history(stream, filters, since, |message| {
            out.push_back(message);
            if out.len() > max {
                out.pop_front();
            }
            true
        })
        .await?;
        Ok(out.into())
    }

    /// Visit owner events stored in `[since, before)` in sequence order, without
    /// holding the full event history in memory.
    pub async fn owner_window(
        &self,
        filters: Vec<String>,
        since: chrono::DateTime<chrono::Utc>,
        before: chrono::DateTime<chrono::Utc>,
        mut visit: impl FnMut(StreamMsg),
    ) -> Result<()> {
        self.scan_history(STREAM_OWNER, filters, since, |message| {
            if message.time >= before {
                return false;
            }
            if message.time >= since {
                visit(message);
            }
            true
        })
        .await
    }

    async fn scan_history(
        &self,
        stream: &str,
        filters: Vec<String>,
        since: chrono::DateTime<chrono::Utc>,
        mut visit: impl FnMut(StreamMsg) -> bool,
    ) -> Result<()> {
        let s = self
            .js
            .get_stream(stream)
            .await
            .map_err(|e| missing(&format!("stream {stream}"), e))?;
        if stream == STREAM_OWNER || stream == hgl_ai_proto::STREAM_EVENTS {
            return self
                .scan_by_sequence(stream, &s, &filters, since, |m| visit(raw_msg(m)))
                .await;
        }
        let start = time::OffsetDateTime::from_unix_timestamp(since.timestamp())
            .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
        let mut config = pull::Config {
            deliver_policy: DeliverPolicy::ByStartTime { start_time: start },
            ack_policy: AckPolicy::None,
            inactive_threshold: reader::READER_IDLE,
            memory_storage: true,
            ..Default::default()
        };
        match filters.as_slice() {
            [filter] => config.filter_subject = filter.clone(),
            _ => config.filter_subjects = filters,
        }
        let consumer = reader::open(&s, config)
            .await
            .map_err(|e| nats(&format!("reading {stream}"), e))?;
        loop {
            let mut batch = consumer
                .fetch()
                .max_messages(256)
                .expires(Duration::from_millis(500))
                .messages()
                .await
                .map_err(|e| nats(&format!("reading {stream}"), e))?;
            let mut got = 0;
            let mut pending = 0;
            while let Some(m) = batch.next().await {
                let m = m.map_err(|e| nats(&format!("reading {stream}"), e))?;
                pending = m.info().map(|i| i.pending).unwrap_or(0);
                got += 1;
                if !visit(to_msg(m, false)?) {
                    return Ok(());
                }
            }
            if got == 0 || pending == 0 {
                break;
            }
        }
        Ok(())
    }

    /// Visit `stream`'s messages on `filters` since `since` in sequence order, reading
    /// by sequence only (a role with `Target::BySequence`): no consumer, no ack. The
    /// owner channel and the events stream (`hgl-ai event tail`) read this way.
    async fn scan_by_sequence(
        &self,
        name: &str,
        stream: &Stream,
        filters: &[String],
        since: chrono::DateTime<chrono::Utc>,
        mut visit: impl FnMut(StreamMessage) -> bool,
    ) -> Result<()> {
        let state = &stream.cached_info().state;
        if state.messages == 0 {
            return Ok(());
        }
        // Merge one pending match per filter to visit the snapshot in sequence order.
        let mut pending = BTreeMap::new();
        for filter in filters
            .iter()
            .map(String::as_str)
            .chain(filters.is_empty().then_some(">"))
        {
            let filter = if filter.is_empty() { ">" } else { filter };
            if let Some(message) = self
                .first_match_by_sequence(name, stream, filter, since)
                .await?
                && message.sequence <= state.last_sequence
            {
                pending.insert((message.sequence, filter), message);
            }
        }
        let mut last = 0;
        let cutoff = (since.timestamp(), since.timestamp_subsec_nanos());
        while let Some(((seq, filter), message)) = pending.pop_first() {
            if seq != last
                && (message.time.unix_timestamp(), message.time.nanosecond()) >= cutoff
                && !visit(message)
            {
                break;
            }
            last = seq;
            if seq < state.last_sequence
                && let Some(message) = self.stream_raw(name, stream, seq + 1, Some(filter)).await?
                && message.sequence <= state.last_sequence
            {
                pending.insert((message.sequence, filter), message);
            }
        }
        Ok(())
    }

    /// One thread record and its revision.
    pub async fn thread_get<T: DeserializeOwned>(&self, id: &str) -> Result<Option<(T, u64)>> {
        let store = self.store(&self.threads, KV_THREADS).await?;
        get_record(store, id).await
    }

    /// A Slack delivery record or reverse thread mapping, with its revision.
    pub async fn slack_get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<(T, u64)>> {
        if self.api_prefix == HUB_API_PREFIX && key.starts_with("links.") {
            return self.slack_link(key).await;
        }
        let store = self.store(&self.slack, KV_SLACK).await?;
        get_record(store, key).await
    }

    async fn slack_link<T: DeserializeOwned>(&self, key: &str) -> Result<Option<(T, u64)>> {
        check_kv_key(key)?;
        // The console can see link keys, but has no STREAM.INFO for the Slack bucket.
        let stream_name = format!("KV_{KV_SLACK}");
        let stream = self
            .js
            .get_stream_no_info(&stream_name)
            .await
            .map_err(|e| nats("opening the Slack link index", e))?;
        let subject = format!("$KV.{KV_SLACK}.{key}");
        let api = self.api_subject(&format!("DIRECT.GET.{stream_name}.{subject}"));
        self.guarded(&api, async {
            match stream.direct_get_last_for_subject(&subject).await {
                Ok(m) if kv_read::is_put(Some(&m.headers)) => {
                    decode_record(key, &m.payload, m.sequence).map(Some)
                }
                Ok(_) => Ok(None),
                Err(e) if e.kind() == DirectGetErrorKind::NotFound => Ok(None),
                Err(e) => Err(nats(&format!("reading {key}"), e)),
            }
        })
        .await
    }

    /// Change a Slack delivery record or create a reverse thread mapping.
    pub async fn slack_put<T: Serialize>(
        &self,
        key: &str,
        value: &T,
        revision: u64,
    ) -> Result<u64> {
        let store = self.store(&self.slack, KV_SLACK).await?;
        self.put_record(store, KV_SLACK, key, value, revision).await
    }

    /// Write a thread record if it is still at `expected_revision` (0: only if absent).
    pub async fn thread_put<T: Serialize>(
        &self,
        id: &str,
        rec: &T,
        expected_revision: u64,
    ) -> Result<u64> {
        let store = self.store(&self.threads, KV_THREADS).await?;
        self.put_record(store, KV_THREADS, id, rec, expected_revision)
            .await
    }

    async fn put_record<T: Serialize>(
        &self,
        store: &jetstream::kv::Store,
        bucket: &str,
        id: &str,
        rec: &T,
        expected_revision: u64,
    ) -> Result<u64> {
        check_kv_key(id)?;
        let value = serde_json::to_vec(rec).map_err(|e| nats(&format!("encoding {id}"), e))?;
        let conflict = || BusError::Conflict {
            key: id.to_string(),
            expected: expected_revision,
        };
        let subject = self.kv_subject(bucket, id);
        self.guarded(&subject, async {
            if expected_revision == 0 {
                store
                    .create(id, value.into())
                    .await
                    .map_err(|e| match e.kind() {
                        async_nats::jetstream::kv::CreateErrorKind::AlreadyExists => conflict(),
                        _ => nats(&format!("writing thread {id}"), e),
                    })
            } else {
                store
                    .update(id, value.into(), expected_revision)
                    .await
                    .map_err(|e| match e.kind() {
                        async_nats::jetstream::kv::UpdateErrorKind::WrongLastRevision => conflict(),
                        _ => nats(&format!("writing thread {id}"), e),
                    })
            }
        })
        .await
    }

    /// Every thread record, ordered by id.
    pub async fn threads<T: DeserializeOwned>(&self) -> Result<Vec<T>> {
        let store = self.store(&self.threads, KV_THREADS).await?;
        list_json(self, store).await
    }

    /// Every live thread record. An unreadable record makes the whole read fail.
    pub async fn threads_strict<T: DeserializeOwned>(&self) -> Result<Vec<T>> {
        let store = self.store(&self.threads, KV_THREADS).await?;
        list_json_strict(self, store).await
    }

    /// Write `HGL_METRICS/<repo>.<date>` (the coordinator's daily sample).
    pub async fn metrics_put(&self, s: &MetricsSample) -> Result<()> {
        let store = self.store(&self.metrics, KV_METRICS).await?;
        self.guarded(
            &self.kv_subject(KV_METRICS, &s.key()),
            put_json(store, &s.key(), s),
        )
        .await
    }

    /// Write `HGL_CONSOLE/<key>` (the console's own state).
    pub async fn console_put<T: Serialize>(&self, key: &str, v: &T) -> Result<()> {
        let store = self.store(&self.console, KV_CONSOLE).await?;
        self.guarded(&self.kv_subject(KV_CONSOLE, key), put_json(store, key, v))
            .await
    }

    /// Delete `HGL_CONSOLE/<key>`; a missing key is fine.
    pub async fn console_del(&self, key: &str) -> Result<()> {
        check_kv_key(key)?;
        let store = self.store(&self.console, KV_CONSOLE).await?;
        store
            .purge(key)
            .await
            .map_err(|e| nats(&format!("deleting {key}"), e))
    }

    /// `HGL_CONSOLE/<key>`, if present.
    pub async fn console_get<T: DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        check_kv_key(key)?;
        let store = self.store(&self.console, KV_CONSOLE).await?;
        match live_entry(store, key).await? {
            None => Ok(None),
            Some(e) => serde_json::from_slice(&e.value)
                .map(Some)
                .map_err(|err| BusError::Nats(format!("{key} is unreadable: {err}"))),
        }
    }

    /// Every `HGL_CONSOLE` value whose key starts with `prefix`.
    pub async fn console_list<T: DeserializeOwned>(
        &self,
        prefix: &str,
    ) -> Result<Vec<(String, T)>> {
        let store = self.store(&self.console, KV_CONSOLE).await?;
        let names = keys(self, store, |key| key.starts_with(prefix)).await?;
        let mut out = Vec::new();
        for k in names {
            let Some(e) = live_entry(store, &k).await? else {
                continue;
            };
            match serde_json::from_slice(&e.value) {
                Ok(v) => out.push((k, v)),
                Err(err) => tracing::warn!(key = %k, "skipping an unreadable value: {err}"),
            }
        }
        Ok(out)
    }

    /// Every metrics sample, ordered by key (repository, then day).
    pub async fn metrics(&self) -> Result<Vec<MetricsSample>> {
        let store = self.store(&self.metrics, KV_METRICS).await?;
        list_json(self, store).await
    }
}

async fn get_record<T: DeserializeOwned>(
    store: &jetstream::kv::Store,
    key: &str,
) -> Result<Option<(T, u64)>> {
    check_kv_key(key)?;
    match live_entry(store, key).await? {
        None => Ok(None),
        Some(entry) => decode_record(key, &entry.value, entry.revision).map(Some),
    }
}

fn decode_record<T: DeserializeOwned>(key: &str, value: &[u8], revision: u64) -> Result<(T, u64)> {
    serde_json::from_slice(value)
        .map(|value| (value, revision))
        .map_err(|error| BusError::Nats(format!("{key} is unreadable: {error}")))
}
