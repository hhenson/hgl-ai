#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use futures::TryStreamExt;
    use hgl_ai_kit::{Hub, testing::layout::LaidOut};
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn a_failed_lookup_releases_the_builder_lock() -> Result<()> {
        let layout = crate::hub::workers(false)?;
        let laid = LaidOut::start(&layout, &["builder"]).await;
        let js = laid.admin();
        let replacement = BucketMaintenance::acquire(js, "builder").await?;
        js.delete_stream(BUCKET).await?;
        replacement.finish().await?;
        assert!(clear(js, i128::MAX, PAGE).await.is_err());
        BucketMaintenance::acquire(js, "builder")
            .await?
            .finish()
            .await
    }

    #[tokio::test]
    async fn a_failed_purge_retains_the_builder_lock() -> Result<()> {
        let layout = crate::hub::workers(false)?;
        let laid = LaidOut::start(&layout, &["builder"]).await;
        let js = laid.admin();
        let store = js.get_key_value("doc_builder").await?;
        store
            .put("request-claim.req.builder.log.a", "1".into())
            .await?;
        let mut config = store.stream.cached_info().config.clone();
        config.allow_rollup = false;
        config.deny_purge = true;
        js.update_stream(config).await?;
        let err = clear(js, i128::MAX, PAGE).await.unwrap_err();
        assert!(
            err.to_string().contains("recover MAINT_doc_builder"),
            "{err:#}"
        );
        assert!(BucketMaintenance::acquire(js, "builder").await.is_err());
        Ok(())
    }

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
        // The hub gives the reader these alone.
        let reads = bucket.create_consumer(reader(1)).await.unwrap();
        let batch = reads.fetch().max_messages(100).messages().await.unwrap();
        let given: BTreeSet<String> = batch
            .map_ok(|record| record.subject.to_string())
            .try_collect()
            .await
            .unwrap();
        let expected = [
            "request-claim.req.builder.artifact.a1",
            "request-claim.req.builder.artifact.new",
            "request-claim.req.builder.log.l1",
            "request-claim.req.builder.log.l2",
            "request-host.req.builder.artifact.a1",
            "request-host.req.builder.log.l1",
        ];
        assert_eq!(
            given,
            expected.map(|key| format!("$KV.doc_builder.{key}")).into()
        );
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
