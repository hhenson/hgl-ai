//! Takes away what the kit wrote for each read of the builder's artifacts and logs
//! (hgl-ai#4857). Those requests change nothing, so nothing needs their documents once
//! they are answered.
//!
//! The administrator purges each key by its exact subject: that leaves no marker, and the
//! hub stops other work on the bucket for one key at a time. One purge of a wildcard would
//! hold the bucket until millions are gone, also with a sequence as its bound, since the
//! hub then still looks at every block.

use std::{collections::BTreeSet, time::Duration};

use anyhow::{Context as _, Result, anyhow};
use async_nats::jetstream::{
    Context,
    consumer::{AckPolicy, DeliverPolicy, PullConsumer, pull},
    stream::Stream,
};
use futures::{StreamExt, TryStreamExt};
use hgl_ai_kit::{Clock, UtcClock};

const BUCKET: &str = "KV_doc_builder";
/// The kit's documents of the two requests, and of no other (`kit/README.md`, "Kit
/// documents"). Those of `run`, `again` and the rest stop a second execution.
const READS: [&str; 4] = [
    "$KV.doc_builder.request-claim.req.builder.artifact.",
    "$KV.doc_builder.request-host.req.builder.artifact.",
    "$KV.doc_builder.request-claim.req.builder.log.",
    "$KV.doc_builder.request-host.req.builder.log.",
];
/// Younger ones stay: their request may still be on its way.
const KEPT_SECS: i64 = 3600;
/// Keys that are found before they are purged. No reader is open while they are: the hub
/// would count its pending messages again at each purge.
const PAGE: usize = 50_000;
const FETCH: usize = 1000;
/// Purges that the hub has at once. Few, as the services wait in the same line.
const AT_ONCE: usize = 8;
const READER_IDLE: Duration = Duration::from_secs(30);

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
        while let Some(done) = purges
            .try_next()
            .await
            .with_context(|| format!("stopped after {purged} records; run it again to go on"))?
        {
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
    bucket.delete_consumer(&reader.cached_info().name).await?;
    found
}

async fn read(reader: &PullConsumer, from: u64, before: i128, page: usize) -> Result<Found> {
    let failed = |e: String| anyhow!("reading the builder's bucket: {e}");
    let mut found = Found {
        subjects: BTreeSet::new(),
        next: from,
        end: false,
    };
    while found.subjects.len() < page {
        let batch = reader.fetch().max_messages(page.min(FETCH)).messages();
        let mut batch = batch.await.map_err(|e| failed(e.to_string()))?;
        let mut any = false;
        while let Some(record) = batch.next().await {
            let record = record.map_err(|e| failed(e.to_string()))?;
            let info = record.info().map_err(|e| failed(e.to_string()))?;
            if info.published.unix_timestamp_nanos() >= before {
                found.end = true;
                return Ok(found);
            }
            any = true;
            found.next = info.stream_sequence + 1;
            if READS.iter().any(|read| record.subject.starts_with(read)) {
                found.subjects.insert(record.subject.to_string());
            }
        }
        if !any {
            found.end = true;
            break;
        }
    }
    Ok(found)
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
        make("request-claim.req.builder.artifact.new").await;

        let bucket = js.get_stream(BUCKET).await.unwrap();
        let new = "$KV.doc_builder.request-claim.req.builder.artifact.new";
        let new = bucket.get_last_raw_message_by_subject(new).await.unwrap();
        let before = new.time.unix_timestamp_nanos();
        // Two at a time: a page ends between those that go and those that stay.
        assert_eq!(clear(js, before, 2).await.unwrap(), (6, 5));
        assert_eq!(clear(js, before, 2).await.unwrap(), (0, 5));
        // Once it is old too, it goes.
        assert_eq!(clear(js, i128::MAX, 2).await.unwrap(), (1, 4));
        assert_eq!(clear(js, i128::MAX, PAGE).await.unwrap(), (0, 4));
        let left = builder.doc_keys("doc.builder.").await.unwrap();
        assert_eq!(left, stay.map(|key| format!("doc.builder.{key}")));
    }
}
