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
use futures::{StreamExt, TryStreamExt};
use hgl_ai_kit::{Clock, HubError, UtcClock, hub::is_id};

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
        while let Some(done) = purges.try_next().await.map_err(|e| {
            let why = format!("stopped after {purged} records, run it again to go on: {e}");
            anyhow::Error::new(e).context(why)
        })? {
            purged += done.purged;
        }
        drop(purges);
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

async fn find(bucket: &Stream, from: u64, before: i128, page: usize) -> Result<Found> {
    let config = pull::Config {
        deliver_policy: DeliverPolicy::ByStartSequence {
            start_sequence: from,
        },
        ack_policy: AckPolicy::None,
        headers_only: true,
        inactive_threshold: READER_IDLE,
        ..Default::default()
    };
    let reader = bucket.create_consumer(config).await?;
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

    #[tokio::test(start_paused = true)]
    async fn a_batch_that_the_hub_never_ends_is_an_unreachable_hub() {
        let lost = answered(std::future::pending::<Result<()>>()).await;
        assert!(crate::offline(&lost.unwrap_err()));
        assert_eq!(answered(async { Ok(1) }).await.unwrap(), 1);
    }
}

#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use hgl_ai_kit::{Hub, testing::layout::LaidOut};
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn old_reads_of_the_builder_go_with_their_markers_and_the_rest_stays() {
        let layout = crate::hub::workers(false).unwrap();
        let laid = LaidOut::start(&layout, &["builder"]).await;
        let builder = laid.connect("builder", Arc::new(UtcClock)).await.unwrap();
        let js = laid.admin();
        let make = async |key: &str| {
            let name = format!("doc.builder.{key}");
            builder.doc_create(&name, json!({"n": 1})).await.unwrap()
        };
        let stay = [
            "build.b1",
            "request-claim.req.builder.again.g1",
            // A longer kind is another request.
            "request-claim.req.builder.artifact.publish.p1",
            "request-claim.req.builder.run.r1",
            "request-host.req.builder.run.r1",
        ];
        make(stay[0]).await;
        make("request-claim.req.builder.artifact.a1").await;
        make(stay[1]).await;
        let host = "doc.builder.request-host.req.builder.artifact.a1";
        let first = make("request-host.req.builder.artifact.a1").await;
        builder
            .doc_update(host, json!({"n": 2}), first)
            .await
            .unwrap();
        make("request-claim.req.builder.log.l1").await;
        make(stay[2]).await;
        make("request-host.req.builder.log.l1").await;
        // One that was deleted by its key has left a marker.
        let gone = make("request-claim.req.builder.log.l2").await;
        builder
            .doc_delete("doc.builder.request-claim.req.builder.log.l2", gone)
            .await
            .unwrap();
        make(stay[3]).await;
        make(stay[4]).await;
        make("request-claim.req.builder.artifact.new").await;

        let bucket = js.get_stream(BUCKET).await.unwrap();
        let new = "$KV.doc_builder.request-claim.req.builder.artifact.new";
        let new = bucket.get_last_raw_message_by_subject(new).await.unwrap();
        let before = new.time.unix_timestamp_nanos();
        // Two at a time: a page ends between those that go and those that stay.
        assert_eq!(clear(js, before, 2).await.unwrap(), (6, 6));
        assert_eq!(clear(js, before, 2).await.unwrap(), (0, 6));
        // Once it is old too, it goes.
        assert_eq!(clear(js, i128::MAX, 2).await.unwrap(), (1, 5));
        assert_eq!(clear(js, i128::MAX, PAGE).await.unwrap(), (0, 5));
        let left = builder.doc_keys("doc.builder.").await.unwrap();
        assert_eq!(left, stay.map(|key| format!("doc.builder.{key}")));
    }
}
