//! Subject-scoped access to the screen's KV records and the decision log.

use std::collections::BTreeMap;

use async_nats::jetstream::{
    self,
    consumer::{AckPolicy, DeliverPolicy, pull},
    context::{Publish, PublishErrorKind},
    message::StreamMessage,
    stream::{DirectGetErrorKind, LastRawMessageErrorKind, Stream},
};
use futures::{StreamExt, TryStreamExt};
use hgl_ai_proto::{
    HUB_API_PREFIX, KEY_DECISIONS, KV_SCREEN, KV_STATE, KV_THREADS, Note, SCREEN_LOG_COUNTER,
    STREAM_NOTES, parse_stamp,
    screen::{ScreenLog, ScreenMode, ScreenRule, check_rule_id, listing::RuleCounts},
};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::{APPEND_ATTEMPTS, Bus, BusError, Result, StateEntry, backoff, check_value_size, nats};

const RULE_IDS: &str = "rule._ids";
const DECISION_AT: &str = "Hgl-Screen-Decision-At";
const LEGACY_API: &str = "$JS.API";
const DIGEST: &str = "log._digest";

pub struct ScreenRuleEntry {
    pub rule: ScreenRule,
    pub revision: u64,
    /// When the rule was written, if its decision-log entry still needs recording.
    pub decision_at: Option<String>,
}

/// The totals per rule of the decision-log records counted so far, and the stream
/// sequence of the last record read, kept by a caller that refreshes them
/// ([`Bus::screen_rule_tally`]).
#[derive(Clone, Default)]
pub struct RuleTally {
    cursor: u64,
    counts: BTreeMap<String, RuleCounts>,
}

impl RuleTally {
    pub fn counts(&self) -> &BTreeMap<String, RuleCounts> {
        &self.counts
    }

    fn apply(&mut self, prefix: &str, message: &jetstream::Message) -> Result<()> {
        let info = message
            .info()
            .map_err(|e| nats("reading the screen log", e))?;
        let (stream_sequence, at) = (info.stream_sequence, info.published);
        if let Some(seq) = message
            .subject
            .strip_prefix(prefix)
            .and_then(|key| key.parse::<u64>().ok())
            && crate::kv_read::is_put(message.headers.as_ref())
        {
            let key = format!("log.{seq}");
            let entry: ScreenLog =
                serde_json::from_slice(&message.payload).map_err(|e| nats(&key, e))?;
            entry.validate()?;
            if entry.seq != seq {
                return Err(nats(&key, "record sequence differs from key"));
            }
            let at = chrono::DateTime::from_timestamp(at.unix_timestamp(), at.nanosecond())
                .ok_or_else(|| nats(&key, "invalid time"))?;
            self.add(&entry, at);
        }
        self.cursor = stream_sequence;
        Ok(())
    }

    fn add(&mut self, entry: &ScreenLog, at: chrono::DateTime<chrono::Utc>) {
        let Some(rule) = &entry.rule else { return };
        let counts = self.counts.entry(rule.clone()).or_default();
        counts.decisions += 1;
        if entry.mode == ScreenMode::Shadow {
            counts.shadow += 1;
            counts.first_shadow = Some(counts.first_shadow.map_or(at, |first| first.min(at)));
        }
    }
}

const COUNTING: &str = "reading the screen log";

fn counter_shared() -> BusError {
    nats(
        COUNTING,
        "the log counter is in use by another read; read again after it expires",
    )
}

/// A counter made for one [`RuleTally`] and not yet read ([`Bus::screen_rule_counter`]).
pub struct RuleCounter<'a> {
    bus: &'a Bus,
    consumer: jetstream::consumer::PullConsumer,
    subject: String,
    prefix: String,
    /// The tally's position when the counter was made.
    cursor: u64,
}

impl RuleCounter<'_> {
    /// Read every record pending for the counter into `tally`.
    ///
    /// Two creates that overlap share one consumer, and the check at create cannot tell:
    /// neither has pulled yet. So what is read must prove the counter was this caller's
    /// alone: every pending record, numbered by the consumer from one without a gap. A
    /// read that shared it fails and leaves `tally` as it was.
    pub async fn read(self, tally: &mut RuleTally) -> Result<()> {
        if tally.cursor != self.cursor {
            return Err(nats(COUNTING, "the counter was made for another position"));
        }
        let pending = self.consumer.cached_info().num_pending;
        let mut next = tally.clone();
        let mut read = 0;
        self.bus
            .guarded(&self.subject, async {
                while read < pending {
                    let count = (pending - read).min(crate::READ_BATCH as u64);
                    let before = read;
                    let mut batch = self
                        .consumer
                        .fetch()
                        .max_messages(count as usize)
                        .messages()
                        .await
                        .map_err(|e| nats(COUNTING, e))?;
                    while let Some(message) =
                        tokio::time::timeout(crate::CONNECT_TIMEOUT, batch.next())
                            .await
                            .map_err(|e| nats(COUNTING, e))?
                    {
                        let message = message.map_err(|e| nats(COUNTING, e))?;
                        let info = message.info().map_err(|e| nats(COUNTING, e))?;
                        if info.consumer_sequence != read + 1 {
                            return Err(counter_shared());
                        }
                        read += 1;
                        next.apply(&self.prefix, &message)?;
                    }
                    if read - before < count {
                        break;
                    }
                }
                Ok(())
            })
            .await?;
        if read != pending {
            return Err(counter_shared());
        }
        *tally = next;
        Ok(())
    }
}

/// How long the counter consumer lives without a pull; a read after it is made again.
pub const COUNTER_IDLE: std::time::Duration = std::time::Duration::from_secs(5);

pub struct ScreenAnswer {
    pub seq: u64,
    pub answered_at: chrono::DateTime<chrono::Utc>,
}

pub(crate) struct ScopedKv<'a> {
    bus: &'a Bus,
    pub(crate) api: &'static str,
    bucket: &'static str,
    js: jetstream::Context,
}

impl Bus {
    pub(crate) async fn scoped_kv(&self, bucket: &'static str, key: &str) -> Result<ScopedKv<'_>> {
        let prefix = self
            .scoped_api
            .get_or_try_init(|| async {
                let subject = format!("{HUB_API_PREFIX}.DIRECT.GET.KV_{bucket}.$KV.{bucket}.{key}");
                // A missing key still gets a 404 from the imported stream. In the
                // single-account layout the import does not exist.
                let answer = self
                    .guarded(&subject, async {
                        match self.client.request(subject.clone(), "".into()).await {
                            Ok(_) => Ok(HUB_API_PREFIX),
                            Err(e) if e.kind() == async_nats::RequestErrorKind::NoResponders => {
                                Ok(LEGACY_API)
                            }
                            Err(e) => Err(nats("checking the hub API", e)),
                        }
                    })
                    .await;
                match answer {
                    Err(BusError::Denied { .. }) => Ok(LEGACY_API),
                    other => other,
                }
            })
            .await?;
        Ok(ScopedKv {
            bus: self,
            api: prefix,
            bucket,
            js: jetstream::with_prefix(self.client.clone(), prefix),
        })
    }

    async fn screen_kv(&self) -> Result<ScopedKv<'_>> {
        self.scoped_kv(KV_SCREEN, RULE_IDS).await
    }

    /// Verify the controller's log listing grant, even for a bare NKey with no role label.
    pub async fn screen_check_controller(&self) -> Result<()> {
        let kv = self.screen_kv().await?;
        let name = format!("KV_{KV_SCREEN}");
        let subject = format!("{}.STREAM.INFO.{name}", kv.api);
        self.guarded(&subject, async {
            kv.js
                .get_stream(&name)
                .await
                .map(drop)
                .map_err(|e| nats("checking screen log listing permission", e))
        })
        .await
    }

    pub async fn screen_rule_get(&self, id: &str) -> Result<Option<ScreenRuleEntry>> {
        check_rule_id(id)?;
        self.screen_kv().await?.rule(id).await
    }

    /// All current rule records, including expired and retired ones, in ID order.
    /// The screen can enumerate them using just its rule-subject direct gets.
    pub async fn screen_rules(&self) -> Result<Vec<ScreenRule>> {
        let kv = self.screen_kv().await?;
        let (_, ids) = kv.rule_ids().await?;
        let mut rules = Vec::with_capacity(ids.len());
        for id in ids {
            if let Some(entry) = kv.rule(&id).await? {
                rules.push(entry.rule);
            }
        }
        Ok(rules)
    }

    /// Write one revision of a rule and its pending decision (if any).
    /// Create reserves the ID first, so an interrupted create can be retried
    /// and a successfully written rule is always discoverable.
    pub async fn screen_rule_update(
        &self,
        rule: &ScreenRule,
        revision: u64,
        decision_at: Option<&str>,
    ) -> Result<u64> {
        rule.validate()?;
        if decision_at.is_some_and(|stamp| parse_stamp(stamp).is_none()) {
            return Err(nats("screen rule decision", "invalid timestamp"));
        }
        let key = format!("rule.{}", rule.id);
        let payload = encode(&key, rule)?;
        let kv = self.screen_kv().await?;
        if revision == 0 {
            kv.reserve_rule_id(&rule.id).await?;
        }
        let mut publish = Publish::build().payload(payload.into());
        if let Some(stamp) = decision_at {
            publish = publish.header(DECISION_AT, stamp);
        }
        kv.update(&key, publish, revision).await
    }

    /// Record one result for an original note sequence; the first result wins
    /// if the screen processes the note again.
    pub async fn screen_log_put(&self, entry: &ScreenLog) -> Result<()> {
        entry.validate()?;
        let key = format!("log.{}", entry.seq);
        let payload = encode(&key, entry)?;
        let kv = self.screen_kv().await?;
        match kv
            .update(&key, Publish::build().payload(payload.into()), 0)
            .await
        {
            Ok(_) | Err(BusError::Conflict { .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }

    pub async fn screen_log_get(&self, seq: u64) -> Result<Option<ScreenLog>> {
        let key = format!("log.{seq}");
        let Some(m) = self.screen_kv().await?.get(&key).await?.filter(is_put) else {
            return Ok(None);
        };
        let entry: ScreenLog = decode(&key, &m)?;
        entry.validate()?;
        if entry.seq != seq {
            return Err(nats(&key, "record sequence differs from key"));
        }
        Ok(Some(entry))
    }

    pub async fn screen_digest_get<T: DeserializeOwned>(&self) -> Result<Option<(T, u64)>> {
        self.screen_kv()
            .await?
            .get(DIGEST)
            .await?
            .filter(is_put)
            .map(|m| Ok((decode(DIGEST, &m)?, m.sequence)))
            .transpose()
    }

    pub async fn screen_digest_put<T: Serialize>(&self, digest: &T, revision: u64) -> Result<u64> {
        let payload = encode(DIGEST, digest)?;
        self.screen_kv()
            .await?
            .update(DIGEST, Publish::build().payload(payload.into()), revision)
            .await
    }

    /// Most recent would-be answer for this matter (keyed by a digest of its identity).
    pub async fn screen_answered(&self, matter: &str) -> Result<Option<ScreenAnswer>> {
        let key = matter_key(matter)?;
        self.screen_kv()
            .await?
            .get(&key)
            .await?
            .filter(is_put)
            .map(|m| {
                Ok(ScreenAnswer {
                    seq: decode(&key, &m)?,
                    answered_at: message_time(&key, &m)?,
                })
            })
            .transpose()
    }

    /// Remember a would-be answer once, even if its intake acknowledgement was lost.
    pub async fn screen_mark_answered(&self, matter: &str, seq: u64) -> Result<()> {
        let key = matter_key(matter)?;
        let payload = encode(&key, &seq)?;
        let kv = self.screen_kv().await?;
        let revision = match kv.get(&key).await? {
            Some(m) if is_put(&m) && decode::<u64>(&key, &m)? >= seq => return Ok(()),
            Some(m) => m.sequence,
            None => 0,
        };
        kv.update(&key, Publish::build().payload(payload.into()), revision)
            .await?;
        Ok(())
    }

    /// Find the last screen note using the bridge's ordinary host credential. Publishing
    /// on the screen connection then checks this subject sequence at the broker.
    pub async fn screen_send_digest(&self, host: &Bus, note: &Note, id: &str) -> Result<()> {
        if !note.sender.is_screen() || note.kind != hgl_ai_proto::Kind::Note {
            return Err(nats("sending screen digest", "invalid envelope"));
        }
        let stream = host
            .js
            .get_stream_no_info(STREAM_NOTES)
            .await
            .map_err(|e| nats("opening the notes stream", e))?;
        let subject = note.subject();
        let latest = match stream.get_last_raw_message_by_subject(&subject).await {
            Ok(m) => Some(m),
            Err(e) if e.kind() == LastRawMessageErrorKind::NoMessageFound => None,
            Err(e) => return Err(nats("reading last screen digest", e)),
        };
        if latest
            .as_ref()
            .and_then(|m| m.headers.get(async_nats::header::NATS_MESSAGE_ID))
            .is_some_and(|value| value.as_str() == id)
        {
            return Ok(());
        }
        self.publish_note(note, id, Some(latest.map_or(0, |m| m.sequence)), None)
            .await?;
        Ok(())
    }

    // The seat credential can publish intake evidence, but cannot read or edit the
    // model's rules or shadow records. This log never authorizes a delivery decision.
    async fn intake_put(&self, key: &str, value: &impl Serialize) -> Result<()> {
        let subject = self.kv_subject(KV_SCREEN, key);
        let payload = encode(key, value)?;
        self.guarded(&subject, async {
            self.js
                .publish(subject.clone(), payload.into())
                .await
                .map_err(|e| nats("publishing controller intake", e))?
                .await
                .map_err(|e| nats("recording controller intake", e))?;
            Ok(())
        })
        .await
    }

    pub async fn screen_delivery(&self, entry: &ScreenLog) -> Result<()> {
        entry.validate_delivery()?;
        self.intake_put(&format!("intake.delivery.{}", entry.seq), entry)
            .await
    }

    pub async fn screen_turn(&self, trigger: hgl_ai_proto::Kind, seq: u64) -> Result<()> {
        let key = format!("intake.turn.{trigger}.{seq}.{}", crate::lease_token());
        self.intake_put(&key, &seq).await
    }

    pub async fn screen_turn_counts(&self, since: u64) -> Result<BTreeMap<String, usize>> {
        let kv = self.screen_kv().await?;
        let mut counts = BTreeMap::new();
        for key in kv.keys("intake.turn.").await? {
            let mut parts = key.split('.');
            if let (Some(kind), Some(seq), Some(_)) = (parts.next(), parts.next(), parts.next())
                && seq.parse::<u64>().is_ok_and(|s| s > since)
            {
                *counts.entry(kind.to_owned()).or_default() += 1;
            }
        }
        Ok(counts)
    }

    /// Both stages' decisions, ordered by original sequence, delivery stage first.
    pub async fn screen_log(&self, since: u64) -> Result<Vec<ScreenLog>> {
        let kv = self.screen_kv().await?;
        let mut entries = Vec::new();
        for prefix in ["intake.delivery.", "log."] {
            for key in kv.keys(prefix).await? {
                let Ok(seq) = key.parse::<u64>() else {
                    continue;
                };
                if seq <= since {
                    continue;
                }
                let key = format!("{prefix}{seq}");
                if let Some(m) = kv.get(&key).await?.filter(is_put) {
                    let entry: ScreenLog = decode(&key, &m)?;
                    if prefix == "intake.delivery." {
                        entry.validate_delivery()?;
                    } else {
                        entry.validate()?;
                    }
                    if entry.seq != seq {
                        return Err(nats(&key, "record sequence differs from key"));
                    }
                    entries.push(entry);
                }
            }
        }
        entries.sort_by_key(|entry| entry.seq);
        Ok(entries)
    }

    /// One owner thread by its ID, read by a role that may get that key and nothing else
    /// of `HGL_THREADS` (the controller's `screen-rules`, for `rule act`).
    pub async fn thread_get_by_key<T: DeserializeOwned>(&self, id: &str) -> Result<Option<T>> {
        let kv = self.scoped_kv(KV_THREADS, id).await?;
        kv.get(id)
            .await?
            .filter(is_put)
            .map(|m| decode(id, &m))
            .transpose()
    }

    /// What the model's log holds for each rule: decisions, those made in shadow, and
    /// when the first of those was logged. Delivery-stage records name no rule.
    pub async fn screen_rule_counts(&self) -> Result<BTreeMap<String, RuleCounts>> {
        let kv = self.screen_kv().await?;
        let seqs: Vec<u64> = kv
            .keys("log.")
            .await?
            .iter()
            .filter_map(|key| key.parse().ok())
            .collect();
        let kv = &kv;
        let entries: Vec<Option<(ScreenLog, chrono::DateTime<chrono::Utc>)>> =
            futures::stream::iter(seqs)
                .map(|seq| async move {
                    let key = format!("log.{seq}");
                    let Some(m) = kv.get(&key).await?.filter(is_put) else {
                        return Ok(None);
                    };
                    let entry: ScreenLog = decode(&key, &m)?;
                    entry.validate()?;
                    if entry.seq != seq {
                        return Err(nats(&key, "record sequence differs from key"));
                    }
                    Ok(Some((entry, message_time(&key, &m)?)))
                })
                .buffer_unordered(16)
                .try_collect()
                .await?;
        let mut counts: BTreeMap<String, RuleCounts> = BTreeMap::new();
        for (entry, at) in entries.into_iter().flatten() {
            let Some(rule) = entry.rule else { continue };
            let counts = counts.entry(rule).or_default();
            counts.decisions += 1;
            if entry.mode == ScreenMode::Shadow {
                counts.shadow += 1;
                counts.first_shadow = Some(counts.first_shadow.map_or(at, |first| first.min(at)));
            }
        }
        Ok(counts)
    }

    /// Bring `tally` up to date from the log records written after it, in stream order,
    /// whatever their keys: one ephemeral pull consumer started after the last record
    /// counted, so the work follows the new records and not the retained log. Records
    /// are written once (`screen_log_put` creates only), so none is counted twice. A
    /// failure leaves `tally` as it was; the next call reads again.
    pub async fn screen_rule_tally(&self, tally: &mut RuleTally) -> Result<()> {
        self.screen_rule_counter(tally).await?.read(tally).await
    }

    /// The first half of [`Bus::screen_rule_tally`]: make the counter for `tally`.
    pub async fn screen_rule_counter(&self, tally: &RuleTally) -> Result<RuleCounter<'_>> {
        let kv = self.screen_kv().await?;
        let stream = kv.stream().await?;
        let prefix = format!("$KV.{KV_SCREEN}.log.");
        // One counter at a time. A role cannot delete a consumer, so the earlier one
        // expires on its own after `COUNTER_IDLE`; until then this read fails (the create
        // is refused when its start differs, or finds a used counter) and the caller
        // reads again after that.
        let consumer = stream
            .create_consumer(pull::Config {
                // Named, so the create is the filtered form `CONSUMER.CREATE.<stream>.<name>.<filter>`
                // a role's grant can hold to this consumer and the log keys.
                name: Some(SCREEN_LOG_COUNTER.into()),
                description: Some("hgl-ai screen log counter".into()),
                filter_subject: format!("{prefix}>"),
                deliver_policy: if tally.cursor == 0 {
                    DeliverPolicy::All
                } else {
                    DeliverPolicy::ByStartSequence {
                        start_sequence: tally.cursor + 1,
                    }
                },
                ack_policy: AckPolicy::None,
                inactive_threshold: COUNTER_IDLE,
                memory_storage: true,
                ..Default::default()
            })
            .await
            .map_err(|e| nats(COUNTING, e))?;
        // The same create returns a counter that is already there. One that has delivered
        // was another read's: its position is not this tally's.
        if consumer.cached_info().delivered.consumer_sequence != 0 {
            return Err(counter_shared());
        }
        let subject = format!(
            "{}.CONSUMER.MSG.NEXT.KV_{KV_SCREEN}.{}",
            kv.api,
            consumer.cached_info().name
        );
        Ok(RuleCounter {
            bus: self,
            consumer,
            subject,
            prefix,
            cursor: tally.cursor,
        })
    }

    /// The decision log can be read by a role with access to that key alone.
    pub async fn decision_get(&self) -> Result<Option<StateEntry>> {
        let kv = self.scoped_kv(KV_STATE, KEY_DECISIONS).await?;
        kv.get(KEY_DECISIONS)
            .await?
            .filter(is_put)
            .map(|m| {
                let value = std::str::from_utf8(&m.payload)
                    .map_err(|e| nats("reading decisions.log", e))?;
                Ok(StateEntry {
                    value: value.to_owned(),
                    revision: m.sequence,
                    created: m.time.unix_timestamp(),
                    created_nanos: m.time.unix_timestamp_nanos(),
                })
            })
            .transpose()
    }

    /// Compare-and-set for the exact decision-log key.
    pub async fn decision_update(&self, value: &str, revision: u64) -> Result<u64> {
        check_value_size(KEY_DECISIONS, value.len())?;
        let kv = self.scoped_kv(KV_STATE, KEY_DECISIONS).await?;
        let expected = if revision == 0 {
            match kv.get(KEY_DECISIONS).await? {
                Some(m) if is_put(&m) => {
                    return Err(BusError::Conflict {
                        key: KEY_DECISIONS.into(),
                        expected: 0,
                    });
                }
                Some(m) => m.sequence,
                None => 0,
            }
        } else {
            revision
        };
        kv.update(
            KEY_DECISIONS,
            Publish::build().payload(value.as_bytes().to_vec().into()),
            expected,
        )
        .await
    }
}

fn message_time(key: &str, m: &StreamMessage) -> Result<chrono::DateTime<chrono::Utc>> {
    chrono::DateTime::from_timestamp(m.time.unix_timestamp(), m.time.nanosecond())
        .ok_or_else(|| nats(key, "invalid time"))
}

fn matter_key(matter: &str) -> Result<String> {
    if matter.len() != 64 || !matter.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(nats("screen matter", "invalid digest"));
    }
    Ok(format!("log.matter.{matter}"))
}

impl ScopedKv<'_> {
    pub(crate) fn with_bucket(mut self, bucket: &'static str) -> Self {
        self.bucket = bucket;
        self
    }

    pub(crate) async fn stream(&self) -> Result<Stream<()>> {
        self.js
            .get_stream_no_info(format!("KV_{}", self.bucket))
            .await
            .map_err(|e| nats("opening bucket", e))
    }

    pub(crate) async fn get(&self, key: &str) -> Result<Option<StreamMessage>> {
        let subject = format!("$KV.{}.{key}", self.bucket);
        let api = format!("{}.DIRECT.GET.KV_{}.{subject}", self.api, self.bucket);
        let stream = self.stream().await?;
        self.bus
            .guarded(&api, async {
                match stream.direct_get_last_for_subject(&subject).await {
                    Ok(m) => {
                        check_value_size(key, m.payload.len())?;
                        Ok(Some(m))
                    }
                    Err(e) if e.kind() == DirectGetErrorKind::NotFound => Ok(None),
                    Err(e) => Err(nats(&format!("reading {} {key}", self.bucket), e)),
                }
            })
            .await
    }

    /// Compare-and-set purge of `key` and all of its prior historical revisions in the KV
    /// stream via NATS subject rollup (`KV-Operation: PURGE`, `Nats-Rollup: sub`),
    /// asserting `expected_last_subject_sequence == revision` so a displaced writer cannot
    /// purge a reused slot.
    pub(crate) async fn purge_at(
        &self,
        key: &str,
        revision: u64,
        extra: &[(&str, &str)],
    ) -> Result<u64> {
        let mut headers = async_nats::HeaderMap::new();
        headers.insert("KV-Operation", "PURGE");
        headers.insert("Nats-Rollup", "sub");
        for (name, value) in extra {
            headers.insert(*name, *value);
        }
        self.update(key, Publish::build().headers(headers), revision)
            .await
    }

    pub(crate) async fn update(&self, key: &str, publish: Publish, revision: u64) -> Result<u64> {
        let kv_subject = format!("$KV.{}.{key}", self.bucket);
        let subject = if self.api == LEGACY_API {
            kv_subject
        } else {
            format!("{}.{kv_subject}", self.api)
        };
        self.bus
            .guarded(&subject, async {
                let ack = self
                    .js
                    .send_publish(
                        subject.clone(),
                        publish.expected_last_subject_sequence(revision),
                    )
                    .await
                    .map_err(|e| nats(&format!("writing {} {key}", self.bucket), e))?;
                match ack.await {
                    Ok(ack) => Ok(ack.sequence),
                    Err(e) if e.kind() == PublishErrorKind::WrongLastSequence => {
                        Err(BusError::Conflict {
                            key: key.into(),
                            expected: revision,
                        })
                    }
                    Err(e) => Err(nats(&format!("writing {} {key}", self.bucket), e)),
                }
            })
            .await
    }

    pub(crate) async fn keys(&self, prefix: &str) -> Result<Vec<String>> {
        let stream = self.stream().await?;
        let prefix = format!("$KV.{}.{prefix}", self.bucket);
        let info = format!("{}.STREAM.INFO.KV_{}", self.api, self.bucket);
        self.bus
            .guarded(&info, async {
                let mut subjects = stream
                    .info_with_subjects(format!("{prefix}>"))
                    .await
                    .map_err(|e| nats(&format!("listing {} records", self.bucket), e))?;
                let mut keys = Vec::new();
                while let Some((subject, _)) = subjects
                    .try_next()
                    .await
                    .map_err(|e| nats(&format!("listing {} records", self.bucket), e))?
                {
                    if let Some(key) = subject.strip_prefix(&prefix) {
                        keys.push(key.to_owned());
                    }
                }
                Ok(keys)
            })
            .await
    }

    async fn rule(&self, id: &str) -> Result<Option<ScreenRuleEntry>> {
        let key = format!("rule.{id}");
        self.get(&key)
            .await?
            .filter(is_put)
            .map(|m| {
                let rule: ScreenRule = decode(&key, &m)?;
                rule.validate()?;
                if rule.id != id {
                    return Err(nats(&key, "record ID differs from key"));
                }
                let decision_at = m.headers.get(DECISION_AT).map(|v| v.as_str().to_owned());
                Ok(ScreenRuleEntry {
                    rule,
                    revision: m.sequence,
                    decision_at,
                })
            })
            .transpose()
    }

    async fn rule_ids(&self) -> Result<(u64, Vec<String>)> {
        match self.get(RULE_IDS).await? {
            Some(m) if is_put(&m) => {
                let ids: Vec<String> = decode(RULE_IDS, &m)?;
                for id in &ids {
                    check_rule_id(id)?;
                }
                Ok((m.sequence, ids))
            }
            Some(m) => Ok((m.sequence, Vec::new())),
            None => Ok((0, Vec::new())),
        }
    }

    async fn reserve_rule_id(&self, id: &str) -> Result<()> {
        for attempt in 0..APPEND_ATTEMPTS {
            let (revision, mut ids) = self.rule_ids().await?;
            match ids.binary_search_by(|stored| stored.as_str().cmp(id)) {
                Ok(_) => return Ok(()),
                Err(at) => ids.insert(at, id.to_owned()),
            }
            let payload = encode(RULE_IDS, &ids)?;
            match self
                .update(RULE_IDS, Publish::build().payload(payload.into()), revision)
                .await
            {
                Err(BusError::Conflict { .. }) => tokio::time::sleep(backoff(attempt)).await,
                other => return other.map(|_| ()),
            }
        }
        Err(nats(
            "reserving a screen rule ID",
            "the index kept changing",
        ))
    }
}

pub(crate) fn is_put(m: &StreamMessage) -> bool {
    !m.headers
        .get("KV-Operation")
        .is_some_and(|op| matches!(op.as_str(), "DEL" | "PURGE"))
}

fn encode(key: &str, value: &impl Serialize) -> Result<Vec<u8>> {
    let payload = serde_json::to_vec(value).map_err(|e| nats(key, e))?;
    check_value_size(key, payload.len())?;
    Ok(payload)
}

fn decode<T: DeserializeOwned>(key: &str, m: &StreamMessage) -> Result<T> {
    serde_json::from_slice(&m.payload).map_err(|e| nats(key, e))
}
