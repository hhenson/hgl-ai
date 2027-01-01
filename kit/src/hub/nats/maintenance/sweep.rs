//! The sweep of one bucket: old deletion markers go, whatever their key.
//!
//! A sweep holds the lock that replacement takes, and says in it that it is a sweep: its
//! stream takes `_maintenance.sweep.<id>`, where every other holder's has one token after
//! `_maintenance`. Each record there is a claim, published only if the claim before it is
//! still the last. So of two sweeps one has the lock, a sweep that lost it finds out, and
//! the stream stays throughout, which keeps replacement out.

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
        stream::{Config, Stream},
    },
};
use futures::{StreamExt, future::join_all};
use time::OffsetDateTime;

use super::{BucketMaintenance, bucket};
use crate::{
    Clock, Time,
    hub::{check_kv_key, is_id, is_token, nats::hub_time, new_id},
};

const SWEEPER: &str = "_maintenance.sweep.";
/// Records of one fetch.
const FETCH: usize = 1000;
/// Purges that the hub has at once. Few, as the services wait in the same line.
const AT_ONCE: usize = 8;
const READER_IDLE: Duration = Duration::from_secs(30);
/// The longest wait for one answer. The client itself can wait without end for one that
/// was lost.
const ANSWER: Duration = Duration::from_secs(10);
/// A lock is taken over only once no request of its holder can still be on its way.
const LEAST_RECOVERY: Duration = Duration::from_secs(60);

/// How one call of [`BucketMaintenance::sweep`] goes.
#[derive(Debug, Clone, Copy)]
pub struct Sweep {
    /// A record younger than this ends the call.
    pub min_age: Duration,
    /// The lock of a sweep that has not claimed it for this long is taken over. A minute
    /// at least.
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
}

/// Another holder has the bucket's lock. Nothing was read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{lock} is held by {} since {since}", if *sweep { "a sweep" } else { "another holder" })]
pub struct Busy {
    pub lock: String,
    /// A sweep's, which a later sweep takes over. No sweep takes any other.
    pub sweep: bool,
    /// A sweep's last claim, or when another holder took it.
    pub since: Time,
}

impl BucketMaintenance<'_> {
    /// Read up to `sweep.records` records of the bucket of `unit` from `from` on, without
    /// their values, and purge each key with a `DEL` or `PURGE` marker of `sweep.min_age`
    /// or older, up to that marker. What was written to the key since stays.
    ///
    /// Takes the bucket's lock as a sweep and gives it back, but keeps it where a purge has
    /// no answer: that one can still be carried out. After an error call again with the same
    /// `from`. One that is [`Busy`] read nothing.
    pub async fn sweep(
        admin: &Context,
        unit: &str,
        sweep: Sweep,
        from: Option<Resume>,
        clock: &dyn Clock,
    ) -> Result<Swept> {
        let mut hold = Hold::take(admin, unit, sweep.recover_after, clock).await?;
        let swept = pass(&mut hold, unit, sweep, from).await;
        if hold.purging {
            return swept.with_context(|| {
                format!(
                    "a purge has no answer: {} stays for a later sweep",
                    hold.lock
                )
            });
        }
        let released = hold.release().await;
        let swept = swept?;
        released?;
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
    /// A purge is on its way, and the lock has to stay.
    purging: bool,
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
        let mut claim = 0;
        match tokio::time::timeout(ANSWER, made).await {
            Ok(Ok(_)) => {}
            Ok(Err(e))
                if matches!(e.kind(), CreateStreamErrorKind::JetStream(e)
                    if e.error_code() == ErrorCode::STREAM_NAME_EXIST) =>
            {
                let held = answered("reading the lock", admin.get_stream(&lock)).await?;
                let info = held.cached_info();
                let sweeps = sweeper(&info.config.subjects);
                let since = match info.state.last_sequence {
                    0 => info.created,
                    _ => info.state.last_timestamp,
                };
                let age = nanos(clock.now()) - since.unix_timestamp_nanos();
                let Some(other) = sweeps.filter(|_| age >= span(recover_after)) else {
                    bail!(Busy {
                        sweep: sweeps.is_some(),
                        since: hub_time(since).context("invalid time of the lock")?,
                        lock,
                    });
                };
                subject = other.to_owned();
                claim = info.state.last_sequence;
            }
            Ok(Err(e)) => return Err(anyhow::Error::new(e).context(format!("taking {lock}"))),
            Err(_) => bail!("taking {lock}: no answer in {ANSWER:?}"),
        }
        let mut hold = Self {
            admin,
            clock,
            lock,
            subject,
            claim,
            claimed: 0,
            recover_after,
            purging: false,
        };
        hold.renew().await?;
        Ok(hold)
    }

    /// Claim the lock again. An error where another sweep has claimed it since.
    async fn renew(&mut self) -> Result<()> {
        let now = nanos(self.clock.now());
        let claim = Publish::build()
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

    /// Before each batch: no other sweep may take the lock while it is purged.
    async fn keep(&mut self) -> Result<()> {
        let since = nanos(self.clock.now()) - self.claimed;
        if (0..span(self.recover_after / 4)).contains(&since) {
            return Ok(());
        }
        self.renew().await
    }

    /// The hub deletes a stream by its name alone, so the lock is claimed first: until the
    /// recovery time is over it is then no other's.
    async fn release(mut self) -> Result<()> {
        self.renew().await?;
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
    hold.keep().await?;
    // The lock excludes a replacement from here on. This finds one that ignored it.
    let now = answered("checking the bucket", stream.get_info()).await?;
    ensure!(
        now.created == stream.cached_info().created,
        "bucket replaced"
    );
    hold.purging = true;
    let purges = batch.iter().map(|(subject, marker)| {
        let purge = stream.purge().sequence(marker + 1).filter(subject);
        purge.into_future()
    });
    let replies = tokio::time::timeout(ANSWER, join_all(purges)).await;
    let replies = replies.with_context(|| format!("purging: no answer in {ANSWER:?}"))?;
    let replies = replies.into_iter().collect::<Result<Vec<_>, _>>()?;
    hold.purging = false;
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
