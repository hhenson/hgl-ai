//! The sweep of one bucket: old deletion markers go, whatever their key.
//!
//! A sweep holds the lock that replacement takes, and says in it that it is a sweep: its
//! stream takes `_maintenance.sweep.<id>`, where every other holder's has one token after
//! `_maintenance`. Each record there is a [`Claim`], published only if the claim before it is
//! still the last. So of two sweeps one has the lock, a sweep that lost it finds out, and
//! the stream stays throughout, which keeps replacement out.
//!
//! The hub carries out a purge, or the deletion of a stream, whenever it comes, and no
//! condition can be put on either. A holder can stop for any time before it sends one. So
//! none is sent before a claim says that it can be on its way, and what a claim says so
//! outlives its holder. A lock with a purge on its way is never released by another sweep.
//! Nor is one that was being released, and since it can go at any time, the sweep that takes
//! it over first makes the [`guard`], which keeps replacement out in its place.

use std::{
    collections::{BTreeMap, HashMap},
    num::NonZeroUsize,
    time::Duration,
};

use anyhow::{Context as _, Result, bail, ensure};
use async_nats::{
    HeaderMap,
    jetstream::{
        Context, ErrorCode,
        consumer::{AckPolicy, DeliverPolicy, PullConsumer, pull},
        context::{CreateStreamErrorKind, Publish},
        stream::{Config, PurgeErrorKind, RawMessageErrorKind, Stream},
    },
};
use futures::{StreamExt, future::join_all};
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::{BucketMaintenance, bucket, exists, guard};
use crate::{
    Clock, Time,
    hub::{
        check_kv_key, is_id, is_token,
        nats::{UNREAD, hub_time},
        new_id,
    },
};

const SWEEPER: &str = "_maintenance.sweep.";
/// The subjects of the guards, each with its bucket.
const GUARD: &str = "_maintenance.guard.";
/// Records of one fetch.
const FETCH: usize = 1000;
/// Purges that the hub has at once. Few, as the services wait in the same line.
const AT_ONCE: usize = 8;
const READER_IDLE: Duration = Duration::from_secs(30);
/// The longest wait for one answer. The client itself can wait without end for one that
/// was lost.
const ANSWER: Duration = Duration::from_secs(10);
/// So that a sweep at work, which claims its lock again meanwhile, keeps it.
const LEAST_RECOVERY: Duration = Duration::from_secs(60);

/// How one call of [`BucketMaintenance::sweep`] goes.
#[derive(Debug, Clone, Copy)]
pub struct Sweep {
    /// A record younger than this ends the call. At least twice the time that a watch may
    /// be behind ([`Hub::doc_watch`](crate::Hub::doc_watch)).
    pub min_age: Duration,
    /// The lock of a sweep that has not claimed it for this long is taken over, and for as
    /// long as that sweep was given itself. A minute at least.
    pub recover_after: Duration,
    /// The most records that the call reads.
    pub records: NonZeroUsize,
}

/// Where a later call goes on. In a bucket made since, that call begins at the first record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resume {
    created: OffsetDateTime,
    next: u64,
}

/// What was read of the keys with one first word.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Family {
    pub records: u64,
    /// Of subjects and values, without headers and what the store adds.
    pub bytes: u64,
}

#[derive(Debug)]
pub struct Swept {
    pub next: Resume,
    /// No record old enough is left after `next`.
    pub end: bool,
    /// By the first word of the key, live records too.
    pub families: BTreeMap<String, Family>,
    /// Keys purged up to a marker, and the records that went with that.
    pub keys: u64,
    pub purged: u64,
    /// A request of an earlier sweep may still be on its way. The lock stays and keeps
    /// replacement out until an administrator recovers it. Sweeps go on meanwhile.
    pub lock_kept: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holder {
    /// A later sweep takes the lock over.
    Sweep,
    /// A sweep that is about to delete the lock. If it stopped there, a later one takes the
    /// lock over as well.
    Releasing,
    /// No sweep.
    Other,
}

impl std::fmt::Display for Holder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Sweep => "a sweep",
            Self::Releasing => "a sweep that is releasing it",
            Self::Other => "another holder",
        })
    }
}

/// Another holder has the bucket's lock. Nothing was read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{lock} is held by {} since {since}", .holder)]
pub struct Busy {
    pub lock: String,
    pub holder: Holder,
    /// A sweep's last claim, or when another holder took it.
    pub since: Time,
}

impl BucketMaintenance<'_> {
    /// Read up to `sweep.records` records of the bucket of `unit` from `from` on, without
    /// their values, and purge each key with a `DEL` or `PURGE` marker of `sweep.min_age`
    /// or older, up to that marker. What was written to the key since stays.
    ///
    /// Takes the bucket's lock as a sweep and gives it back, but keeps it where a purge has
    /// no answer, its own or an earlier sweep's: that one can still be carried out.
    /// After an error call again with the same `from`. One that is [`Busy`] read nothing.
    pub async fn sweep(
        admin: &Context,
        unit: &str,
        sweep: Sweep,
        from: Option<Resume>,
        clock: &dyn Clock,
    ) -> Result<Swept> {
        ensure!(
            sweep.min_age >= UNREAD * 2,
            "a marker stays for {:?} at least",
            UNREAD * 2
        );
        let mut hold = Hold::take(admin, unit, sweep.recover_after, clock).await?;
        let swept = pass(&mut hold, unit, sweep, from).await;
        if hold.unanswered {
            return swept.with_context(|| format!("a purge has no answer: {} stays", hold.lock));
        }
        let kept = hold.release().await;
        let mut swept = swept?;
        swept.lock_kept = kept?;
        Ok(swept)
    }
}

fn nanos(t: Time) -> i128 {
    i128::from(t.timestamp()) * 1_000_000_000 + i128::from(t.timestamp_subsec_nanos())
}

/// A [`Duration`] is below 2^95 nanoseconds.
fn span(d: Duration) -> i128 {
    d.as_nanos() as i128
}

async fn answered<T, E>(what: &str, asked: impl Future<Output = Result<T, E>>) -> Result<T>
where
    E: Into<anyhow::Error>,
{
    let answer = tokio::time::timeout(ANSWER, asked).await;
    answer
        .with_context(|| format!("{what}: no answer in {ANSWER:?}"))?
        .map_err(|e| e.into().context(what.to_owned()))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Held,
    /// The sweep is over and the lock had to stay. The next one need not wait.
    Idle,
    /// The deletion of the lock can be on its way.
    Releasing,
}

/// What a record of the lock says, to whoever finds it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Claim {
    phase: Phase,
    /// A purge can be on its way, of this holder or of one before it.
    purging: bool,
    /// The holder's.
    recover_after: Duration,
}

impl Claim {
    fn new(phase: Phase, purging: bool, recover_after: Duration) -> Self {
        Self {
            phase,
            purging,
            recover_after,
        }
    }

    /// Who has the lock for a sweep that finds this claim at `age` and would wait for
    /// `recover_after`. `None`: it takes the lock over.
    fn holder(self, age: i128, recover_after: Duration) -> Option<Holder> {
        let wait = recover_after.max(self.recover_after);
        match self.phase {
            Phase::Idle => None,
            _ if age >= span(wait) => None,
            Phase::Held => Some(Holder::Sweep),
            Phase::Releasing => Some(Holder::Releasing),
        }
    }
}

/// The bucket's lock in the hands of this sweep.
struct Hold<'a> {
    admin: &'a Context,
    clock: &'a dyn Clock,
    lock: String,
    /// Of this lock stream alone: one made later under the same name has another.
    subject: String,
    /// The sequence of this sweep's claim, and when it was made.
    claim: u64,
    claimed: i128,
    recover_after: Duration,
    /// A request of an earlier holder can be on its way, for good.
    inherited: bool,
    /// The claim says that a purge can be on its way.
    purging: bool,
    /// One of this sweep's is.
    unanswered: bool,
}

impl<'a> Hold<'a> {
    async fn take(
        admin: &'a Context,
        unit: &str,
        recover_after: Duration,
        clock: &'a dyn Clock,
    ) -> Result<Self> {
        ensure!(is_token(unit), "invalid unit");
        ensure!(
            recover_after >= LEAST_RECOVERY,
            "a sweep's lock is not taken over before {LEAST_RECOVERY:?}"
        );
        let lock = format!("MAINT_{}", bucket(unit));
        let mut subject = format!("{SWEEPER}{}", new_id());
        let made = admin.create_stream(Config {
            name: lock.clone(),
            subjects: vec![subject.clone()],
            max_messages_per_subject: 1,
            ..Default::default()
        });
        let guard = guard(&lock);
        let (mut claim, mut inherited, mut going) = (0, false, false);
        match tokio::time::timeout(ANSWER, made).await {
            Ok(Ok(_)) => {}
            Ok(Err(e))
                if matches!(e.kind(), CreateStreamErrorKind::JetStream(e)
                    if e.error_code() == ErrorCode::STREAM_NAME_EXIST) =>
            {
                let held = answered("reading the lock", admin.get_stream(&lock)).await?;
                let info = held.cached_info();
                let (holder, since) = match sweeper(&info.config.subjects) {
                    None => (Some(Holder::Other), info.created),
                    Some(other) => {
                        subject = other.to_owned();
                        let last = held.get_last_raw_message_by_subject(other);
                        let last = match tokio::time::timeout(ANSWER, last).await {
                            Ok(Ok(last)) => Some(last),
                            Ok(Err(e)) if e.kind() == RawMessageErrorKind::NoMessageFound => None,
                            Ok(Err(e)) => return Err(e.into()),
                            Err(_) => bail!("reading {lock}: no answer in {ANSWER:?}"),
                        };
                        // Made, and not claimed: nothing was done under it.
                        let (said, since) = match last {
                            None => (Claim::new(Phase::Held, false, recover_after), info.created),
                            Some(last) => {
                                claim = last.sequence;
                                let said = serde_json::from_slice(&last.payload);
                                (said.context("a claim that cannot be read")?, last.time)
                            }
                        };
                        inherited = said.purging;
                        going = said.phase == Phase::Releasing;
                        let age = nanos(clock.now()) - since.unix_timestamp_nanos();
                        (said.holder(age, recover_after), since)
                    }
                };
                if let Some(holder) = holder {
                    let since = hub_time(since).context("invalid time of the lock")?;
                    bail!(Busy {
                        lock,
                        holder,
                        since
                    });
                }
            }
            Ok(Err(e)) => return Err(anyhow::Error::new(e).context(format!("taking {lock}"))),
            Err(_) => bail!("taking {lock}: no answer in {ANSWER:?}"),
        }
        if going {
            // Before the claim: that one succeeds only while the lock is there.
            let made = admin.create_stream(Config {
                name: guard.clone(),
                subjects: vec![format!("{GUARD}{}", bucket(unit))],
                ..Default::default()
            });
            answered("making the guard", made).await?;
        }
        // The lock can also be a new one, in place of one that went under its guard.
        inherited |= going || answered("looking for the guard", exists(admin, &guard)).await?;
        let mut hold = Self {
            admin,
            clock,
            lock,
            subject,
            claim,
            claimed: 0,
            recover_after,
            inherited,
            purging: false,
            unanswered: false,
        };
        hold.say(Phase::Held).await?;
        Ok(hold)
    }

    /// Claim the lock again, with what is so now. An error where another sweep has claimed
    /// it since.
    async fn say(&mut self, phase: Phase) -> Result<()> {
        let now = nanos(self.clock.now());
        let said = Claim::new(phase, self.inherited || self.purging, self.recover_after);
        let claim = Publish::build()
            .payload(serde_json::to_vec(&said)?.into())
            .expected_stream(&self.lock)
            .expected_last_sequence(self.claim);
        let what = format!("claiming {}", self.lock);
        let ack = answered(&what, async {
            self.admin
                .send_publish(self.subject.clone(), claim)
                .await?
                .await
        });
        self.claim = ack.await?.sequence;
        self.claimed = now;
        Ok(())
    }

    /// Before each batch. The first time it puts on record that purges are on their way,
    /// which is what holds however long this sweep then stops. Later it only shows other
    /// sweeps that this one is at work.
    async fn before_purge(&mut self) -> Result<()> {
        let since = nanos(self.clock.now()) - self.claimed;
        if self.purging && (0..span(self.recover_after / 4)).contains(&since) {
            return Ok(());
        }
        self.purging = true;
        self.say(Phase::Held).await
    }

    /// Once each purge has its answer. Whether the lock has to stay.
    async fn release(mut self) -> Result<bool> {
        self.purging = false;
        if self.inherited {
            self.say(Phase::Idle).await?;
            return Ok(true);
        }
        // From here on no other sweep releases the lock, so what is deleted is this one.
        self.say(Phase::Releasing).await?;
        self.delete().await?;
        Ok(false)
    }

    async fn delete(&self) -> Result<()> {
        let what = format!("releasing {}", self.lock);
        let gone = answered(&what, self.admin.delete_stream(&self.lock)).await?;
        ensure!(gone.success, "{} not released", self.lock);
        Ok(())
    }
}

/// The subject of a sweep's lock, and none of any other holder's.
fn sweeper(subjects: &[String]) -> Option<&str> {
    match subjects {
        [one] if one.strip_prefix(SWEEPER).is_some_and(is_id) => Some(one),
        _ => None,
    }
}

async fn pass(
    hold: &mut Hold<'_>,
    unit: &str,
    sweep: Sweep,
    from: Option<Resume>,
) -> Result<Swept> {
    let bucket = bucket(unit);
    let stream = hold.admin.get_stream(format!("KV_{bucket}"));
    let stream = answered("reading the bucket", stream).await?;
    let until = nanos(hold.clock.now()) - span(sweep.min_age);
    let stem = format!("$KV.{bucket}.");
    let mut page = find(&stream, &stem, from, until, sweep.records.get()).await?;
    let marked: Vec<_> = std::mem::take(&mut page.marked).into_iter().collect();
    for batch in marked.chunks(AT_ONCE) {
        page.swept.purged += purge(hold, &stream, batch).await?;
        page.swept.keys += batch.len() as u64;
    }
    Ok(page.swept)
}

struct Found {
    swept: Swept,
    /// The last old marker of each subject.
    marked: HashMap<String, u64>,
}

/// Read one page. Its reader is closed before anything is purged: the hub would count its
/// pending messages again at each purge.
async fn find(
    stream: &Stream,
    stem: &str,
    from: Option<Resume>,
    until: i128,
    records: usize,
) -> Result<Found> {
    let info = stream.cached_info();
    // A store put back from files keeps its creation time and can end earlier.
    let from = from.filter(|r| r.created == info.created && r.next <= info.state.last_sequence + 1);
    let start_sequence = from.map_or(1, |r| r.next);
    let mut found = Found {
        swept: Swept {
            next: Resume {
                created: info.created,
                next: start_sequence,
            },
            end: start_sequence > info.state.last_sequence,
            families: BTreeMap::new(),
            keys: 0,
            purged: 0,
            lock_kept: false,
        },
        marked: HashMap::new(),
    };
    if found.swept.end {
        return Ok(found);
    }
    let reader = stream.create_consumer(pull::Config {
        deliver_policy: DeliverPolicy::ByStartSequence { start_sequence },
        ack_policy: AckPolicy::None,
        headers_only: true,
        inactive_threshold: READER_IDLE,
        ..Default::default()
    });
    let reader = answered("making a reader of the bucket", reader).await?;
    let read = read(&reader, stem, until, records, &mut found).await;
    let closed = stream.delete_consumer(&reader.cached_info().name);
    let closed = answered("closing the reader of the bucket", closed).await;
    // Why the read failed says more than why its reader stayed.
    read?;
    closed?;
    Ok(found)
}

async fn read(
    reader: &PullConsumer,
    stem: &str,
    until: i128,
    records: usize,
    found: &mut Found,
) -> Result<()> {
    let mut read = 0;
    while read < records && !found.swept.end {
        let count = FETCH.min(records - read);
        let batch = answered("reading the bucket", async {
            let mut batch = reader.fetch().max_messages(count).messages().await?;
            let mut given = Vec::with_capacity(count);
            while let Some(m) = batch.next().await {
                given.push(m.map_err(|e| anyhow::anyhow!(e))?);
            }
            anyhow::Ok(given)
        });
        let batch = batch.await?;
        found.swept.end = batch.is_empty();
        for m in batch {
            let info = m.info().map_err(|e| anyhow::anyhow!(e))?;
            read += 1;
            // One that was lost on its way would never be read again.
            ensure!(
                info.consumer_sequence == read as u64,
                "a record of the bucket was lost on its way"
            );
            let key = m.subject.strip_prefix(stem).unwrap_or_default();
            let choice = choose(key, m.headers.as_ref(), info.published, until);
            if choice == Choice::Stop {
                found.swept.end = true;
                return Ok(());
            }
            let family = key.split('.').next().unwrap_or_default();
            let family = found.swept.families.entry(family.to_owned()).or_default();
            family.records += 1;
            family.bytes += m.subject.len() as u64 + value_bytes(m.headers.as_ref())?;
            if choice == Choice::Purge {
                found
                    .marked
                    .insert(m.subject.to_string(), info.stream_sequence);
            }
            found.swept.next.next = info.stream_sequence + 1;
            found.swept.end = info.pending == 0;
        }
    }
    Ok(())
}

/// What the hub says of a value that it leaves out.
fn value_bytes(headers: Option<&HeaderMap>) -> Result<u64> {
    let size = headers.and_then(|h| h.get("Nats-Msg-Size"));
    let size = size.context("a record of the bucket has no size")?;
    Ok(size.as_str().parse()?)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    /// Too young, as what comes after it is.
    Stop,
    Keep,
    /// The key, up to this record.
    Purge,
}

/// What becomes of a record written at `written`, where `until` is the newest old enough.
fn choose(key: &str, headers: Option<&HeaderMap>, written: OffsetDateTime, until: i128) -> Choice {
    if written.unix_timestamp_nanos() > until {
        return Choice::Stop;
    }
    let marker = headers
        .and_then(|h| h.get("KV-Operation"))
        .is_some_and(|op| matches!(op.as_str(), "DEL" | "PURGE"));
    // The hub stores what is published to a name such as `a.>`, and would purge it as a
    // wildcard.
    match marker && check_kv_key(key).is_ok() {
        true => Choice::Purge,
        false => Choice::Keep,
    }
}

/// Purge each subject up to its marker. Returns once the hub has answered each.
async fn purge(hold: &mut Hold<'_>, stream: &Stream, batch: &[(String, u64)]) -> Result<u64> {
    hold.before_purge().await?;
    // The lock excludes a replacement from here on. This finds one that ignored it.
    let now = answered("checking the bucket", stream.get_info()).await?;
    ensure!(
        now.created == stream.cached_info().created,
        "bucket replaced"
    );
    hold.unanswered = true;
    let purges = batch.iter().map(|(subject, marker)| {
        let purge = stream.purge().sequence(marker + 1).filter(subject);
        purge.into_future()
    });
    let replies = tokio::time::timeout(ANSWER, join_all(purges)).await;
    let replies = replies.with_context(|| format!("purging: no answer in {ANSWER:?}"))?;
    // A refusal is an answer.
    hold.unanswered = replies
        .iter()
        .any(|r| matches!(r, Err(e) if !matches!(e.kind(), PurgeErrorKind::JetStream(_))));
    let replies = replies.into_iter().collect::<Result<Vec<_>, _>>()?;
    ensure!(replies.iter().all(|r| r.success), "purge refused");
    Ok(replies.iter().map(|r| r.purged).sum())
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: i128 = 1_798_761_600_000_000_000;

    fn op(op: &str) -> Option<HeaderMap> {
        let mut headers = HeaderMap::new();
        headers.insert("KV-Operation", op);
        Some(headers)
    }

    fn chosen(key: &str, headers: Option<HeaderMap>, age: i128, least: i128) -> Choice {
        let written = OffsetDateTime::from_unix_timestamp_nanos(AT - age).unwrap();
        choose(key, headers.as_ref(), written, AT - least)
    }

    #[test]
    fn a_marker_of_either_kind_goes_at_its_age_and_a_value_never() {
        const DAY: i128 = 86_400_000_000_000;
        for marker in ["DEL", "PURGE"] {
            let of = |age| chosen("picture.a.b", op(marker), age, DAY);
            assert_eq!(of(DAY - 1), Choice::Stop, "{marker}");
            assert_eq!(of(DAY), Choice::Purge, "{marker}");
            assert_eq!(of(30 * DAY), Choice::Purge, "{marker}");
            // Written after the hub's clock went back: young, whatever its place.
            assert_eq!(of(-1), Choice::Stop, "{marker}");
        }
        for value in [None, Some(HeaderMap::new()), op("PUT")] {
            let of = |age| chosen("picture.a.b", value.clone(), age, DAY);
            assert_eq!(of(DAY - 1), Choice::Stop);
            assert_eq!(of(DAY), Choice::Keep);
            assert_eq!(of(30 * DAY), Choice::Keep);
        }
    }

    #[test]
    fn a_marker_that_would_purge_as_a_wildcard_stays() {
        for key in ["", ">", "a.>", "*", "a.*.b", "a..b"] {
            assert_eq!(chosen(key, op("PURGE"), 2, 1), Choice::Keep, "{key}");
        }
    }

    #[test]
    fn a_claim_says_who_may_take_the_lock_and_when() {
        let (short, long) = (Duration::from_secs(60), Duration::from_secs(600));
        for purging in [false, true] {
            let claim = |phase, recover| Claim::new(phase, purging, recover);
            // The longer of the two times counts, whoever has it.
            for (theirs, ours) in [(long, short), (short, long), (long, long)] {
                let held = |age| claim(Phase::Held, theirs).holder(age, ours);
                assert_eq!(held(span(long) - 1), Some(Holder::Sweep));
                assert_eq!(held(span(long)), None);
            }
            assert_eq!(claim(Phase::Idle, long).holder(0, long), None);
            let releasing = claim(Phase::Releasing, long);
            let age = span(long);
            assert_eq!(releasing.holder(age - 1, short), Some(Holder::Releasing));
            assert_eq!(releasing.holder(age, short), None);
            // To the nanosecond, and as it is read back.
            let longer = short + Duration::from_nanos(1);
            let said = serde_json::to_vec(&claim(Phase::Held, longer)).unwrap();
            let said: Claim = serde_json::from_slice(&said).unwrap();
            assert_eq!(said.holder(span(short), short), Some(Holder::Sweep));
            assert_eq!(said.holder(span(longer), short), None);
        }
    }

    #[test]
    fn only_a_sweep_s_lock_is_a_sweep_s() {
        let id = new_id();
        let lock = |subjects: &[String]| sweeper(subjects).is_some();
        assert!(lock(&[format!("{SWEEPER}{id}")]));
        for other in [
            format!("_maintenance.{id}"),
            "_maintenance.sweep".into(),
            SWEEPER.into(),
            format!("{SWEEPER}{id}.a"),
            format!("{SWEEPER}>"),
        ] {
            assert!(!lock(std::slice::from_ref(&other)), "{other}");
        }
        assert!(!lock(&[]));
        assert!(!lock(&[format!("{SWEEPER}{id}"), format!("{SWEEPER}b")]));
    }
}

#[cfg(all(test, feature = "integration"))]
mod live;
