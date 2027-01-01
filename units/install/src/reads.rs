//! Takes away what the kit wrote for each read of the builder's artifacts and logs
//! (hgl-ai#4857). Those requests change nothing, so nothing needs their documents once
//! they are answered.
//!
//! The administrator purges each key by its exact subject: that leaves no marker, and the
//! hub stops other work on the bucket for one key at a time. One purge of a wildcard would
//! hold the bucket until millions are gone, also with a sequence as its bound, since the
//! hub then still looks at every block.

use std::{collections::BTreeSet, time::Duration};

use anyhow::{Result, anyhow};
use async_nats::jetstream::{
    Context,
    consumer::{AckPolicy, DeliverPolicy, PullConsumer, pull},
    stream::Stream,
};
use futures::StreamExt;
use hgl_ai_kit::{
    Clock, HubError, UtcClock,
    hub::{is_id, nats::maintenance::BucketMaintenance},
};

const BUCKET: &str = "KV_doc_builder";
/// The kit's documents of the two requests, and of no other (`kit/README.md`, "Kit
/// documents"). Those of `run`, `again` and the rest stop a second execution.
const READS: [&str; 4] = [
    "$KV.doc_builder.request-claim.req.builder.artifact.",
    "$KV.doc_builder.request-host.req.builder.artifact.",
    "$KV.doc_builder.request-claim.req.builder.log.",
    "$KV.doc_builder.request-host.req.builder.log.",
];

/// Whether `subject` is one of [`READS`] and then the request's id alone. A kind can have
/// more words: `req.builder.artifact.publish` would be another request.
fn is_read(subject: &str) -> bool {
    let mut ids = READS.iter().filter_map(|read| subject.strip_prefix(read));
    ids.any(is_id)
}

/// Younger ones stay: their request may still be on its way.
const KEPT_SECS: i64 = 3600;
/// Keys that are found before they are purged. No reader is open while they are: the hub
/// would count its pending messages again at each purge.
const PAGE: usize = 50_000;
const FETCH: usize = 1000;
/// Purges that the hub has at once. Few, as the services wait in the same line.
const AT_ONCE: usize = 8;
const READER_IDLE: Duration = Duration::from_secs(30);
/// The longest wait for one batch. The client itself waits without end for an answer that
/// was lost.
const ANSWER: Duration = Duration::from_secs(10);

pub async fn run(js: &Context) -> Result<()> {
    let before = i128::from(UtcClock.now().timestamp() - KEPT_SECS) * 1_000_000_000;
    let (purged, keys) = clear(js, before, PAGE).await?;
    report!(
        "purged {purged} records of artifact and log reads; the builder's bucket now holds {keys} keys, markers included"
    );
    Ok(())
}

/// Purge the reads' records from before `before`, in nanoseconds since the epoch. Gives
/// how many went, and how many keys the bucket then holds, markers included.
async fn clear(js: &Context, before: i128, page: usize) -> Result<(u64, u64)> {
    let lock = BucketMaintenance::acquire(js, "builder").await?;
    let mut purging = false;
    let result = scan(js, before, page, &mut purging).await;
    if !purging {
        lock.finish().await?;
    }
    result
}

async fn scan(js: &Context, before: i128, page: usize, purging: &mut bool) -> Result<(u64, u64)> {
    let mut bucket = js.get_stream(BUCKET).await?;
    let (mut from, mut purged) = (1, 0);
    loop {
        let found = find(&bucket, from, before, page).await?;
        let purges = found.subjects.into_iter().map(|subject| {
            let purge = bucket.purge().sequence(found.next).filter(subject);
            purge.into_future()
        });
        let mut purges = futures::stream::iter(purges).buffer_unordered(AT_ONCE);
        let earlier = purged;
        // A failed request can also leave other buffered purges in flight.
        // Only a fully drained batch makes it safe to release on a read error.
        *purging = true;
        while let Some(reply) = purges.next().await {
            let recovery = || {
                format!(
                    "stopped after {purged} records, recover MAINT_doc_builder before retrying (Document maintenance)"
                )
            };
            let done = reply.map_err(|e| anyhow::Error::new(e).context(recovery()))?;
            anyhow::ensure!(done.success, "purge refused, {}", recovery());
            purged += done.purged;
        }
        drop(purges);
        *purging = false;
        if found.end {
            break;
        }
        if purged > earlier {
            report!("purged {purged} records so far");
        }
        from = found.next;
    }
    let keys = bucket.info().await?.state.subjects_count;
    Ok((purged, keys))
}

struct Found {
    subjects: BTreeSet<String>,
    /// The sequence after the last record that was read.
    next: u64,
    /// No older record comes after it.
    end: bool,
}

/// Reads the records of [`READS`] alone: the bucket keeps every older build, and a run
/// without a filter would read them all again.
fn reader(from: u64) -> pull::Config {
    pull::Config {
        deliver_policy: DeliverPolicy::ByStartSequence {
            start_sequence: from,
        },
        ack_policy: AckPolicy::None,
        filter_subjects: READS.map(|read| format!("{read}*")).into(),
        headers_only: true,
        inactive_threshold: READER_IDLE,
        ..Default::default()
    }
}

async fn find(bucket: &Stream, from: u64, before: i128, page: usize) -> Result<Found> {
    let reader = bucket.create_consumer(reader(from)).await?;
    let found = read(&reader, from, before, page).await;
    let deleted = bucket.delete_consumer(&reader.cached_info().name).await;
    // Why the read failed says more than why its reader stayed.
    let found = found?;
    deleted?;
    Ok(found)
}

/// What `batch` gives, or that the hub does not answer.
async fn answered<T>(batch: impl Future<Output = Result<T>>) -> Result<T> {
    let late = |_| HubError::Unreachable {
        url: "hub".into(),
        reason: format!("no answer in {ANSWER:?} while the builder's bucket was read"),
    };
    tokio::time::timeout(ANSWER, batch).await.map_err(late)?
}

async fn read(reader: &PullConsumer, from: u64, before: i128, page: usize) -> Result<Found> {
    let mut found = Found {
        subjects: BTreeSet::new(),
        next: from,
        end: false,
    };
    while !found.end && found.subjects.len() < page {
        answered(read_batch(reader, before, page.min(FETCH), &mut found)).await?;
    }
    Ok(found)
}

/// One batch into `found`, which it ends at a younger record or where none is left.
async fn read_batch(
    reader: &PullConsumer,
    before: i128,
    count: usize,
    found: &mut Found,
) -> Result<()> {
    let failed = |e: String| anyhow!("reading the builder's bucket: {e}");
    let batch = reader.fetch().max_messages(count).messages();
    let mut batch = batch.await.map_err(|e| failed(e.to_string()))?;
    let mut any = false;
    while let Some(record) = batch.next().await {
        let record = record.map_err(|e| failed(e.to_string()))?;
        let info = record.info().map_err(|e| failed(e.to_string()))?;
        if info.published.unix_timestamp_nanos() >= before {
            found.end = true;
            return Ok(());
        }
        any = true;
        found.next = info.stream_sequence + 1;
        if is_read(&record.subject) {
            found.subjects.insert(record.subject.to_string());
        }
    }
    found.end = !any;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_read_is_one_of_the_two_kinds_and_an_id_alone() {
        for of in ["request-claim", "request-host"] {
            let is = |rest: &str| is_read(&format!("$KV.doc_builder.{of}.req.builder.{rest}"));
            assert!(is("artifact.r1") && is("log.20261224T180000Z-a_b"));
            for other in [
                "artifact.publish.r1",
                "log.tail.r1",
                "artifact.",
                "artifacts.r1",
                "run.r1",
                "again.r1",
            ] {
                assert!(!is(other), "{other}");
            }
        }
        assert!(!is_read("$KV.doc_builder.build.artifact.r1"));
    }

    #[test]
    fn the_hub_gives_the_records_of_the_reads_alone() {
        let config = reader(7);
        let mut filters = config.filter_subjects.iter();
        assert!(filters.all(|f| {
            f.strip_suffix('*')
                .is_some_and(|read| READS.contains(&read))
        }));
        assert_eq!(config.filter_subjects.len(), READS.len());
        let from = DeliverPolicy::ByStartSequence { start_sequence: 7 };
        assert_eq!(config.deliver_policy, from);
    }

    #[tokio::test(start_paused = true)]
    async fn a_batch_that_the_hub_never_ends_is_an_unreachable_hub() {
        let lost = answered(std::future::pending::<Result<()>>()).await;
        assert!(crate::offline(&lost.unwrap_err()));
        assert_eq!(answered(async { Ok(1) }).await.unwrap(), 1);
    }
}

crate::integration_items!("src_reads.rs");
