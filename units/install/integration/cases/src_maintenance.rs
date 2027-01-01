#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use hgl_ai_kit::testing::layout::LaidOut;

    #[tokio::test]
    async fn replacement_blocks_pages_and_busy_pages_keep_their_place() -> Result<()> {
        let layout = crate::hub::contracts()?;
        let live = LaidOut::start(&layout, &["coordinator"]).await;
        let js = live.admin();
        let mut work = passes(&["coordinator"])?;
        let limit = NonZeroUsize::MIN;
        let store = js.get_key_value("doc_coordinator").await?;
        let part = |i| format!("evidence.{:064x}.{i}.{:064x}", 1, 2);
        for i in 0..2 {
            store.purge(part(i)).await?;
            store.put(format!("stuck.id{i}"), "pending".into()).await?;
        }
        assert_eq!(work[0].page(js, limit).await?, 0);
        assert_eq!(work[1].page(js, limit).await?, 1);
        let saved = work[1].cursor;
        assert!(saved.is_some() && work[0].cursor != saved);
        let replacement = BucketMaintenance::acquire(js, "coordinator").await?;
        assert!(work[1].page(js, limit).await.is_err());
        assert_eq!(work[1].cursor, saved);
        replacement.finish().await?;
        assert_eq!(work[1].page(js, limit).await?, 1);
        assert_eq!(work[1].page(js, limit).await?, 0);
        assert_eq!(work[1].cursor, None);
        store.purge(part(3)).await?;
        assert_eq!(work[1].page(js, limit).await?, 1);
        assert_eq!(store.stream.get_info().await?.state.messages, 2);

        // Reuse a marker sequence in a replacement while a page is due.
        let replacement = BucketMaintenance::acquire(js, "coordinator").await?;
        let config = store.stream.cached_info().config.clone();
        js.delete_stream(&config.name).await?;
        assert!(work[1].page(js, limit).await.is_err());
        let stream = js.create_stream(config).await?;
        assert_eq!(store.put(part(0), "new".into()).await?, 1);
        replacement.finish().await?;
        assert_eq!(work[1].page(js, limit).await?, 0);
        assert_eq!(stream.get_info().await?.state.messages, 1);
        Ok(())
    }

    #[tokio::test]
    async fn only_a_settled_retry_loses_its_earlier_records() -> Result<()> {
        use hgl_ai_kit::{Ctx, Draft, Handled, Hub, Message, ScriptedClock, Service, Unit};
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };

        struct RetryOnce(AtomicBool);
        #[async_trait::async_trait]
        impl Unit for RetryOnce {
            async fn handle(&self, _: &Ctx, _: &Message) -> Handled {
                if self.0.swap(true, Ordering::Relaxed) {
                    Handled::Done
                } else {
                    Handled::Stuck("retry".into())
                }
            }
        }

        let unit = "coordinator";
        let layout = crate::hub::contracts()?;
        let live = LaidOut::start(&layout, &[unit]).await;
        let js = live.admin();
        let clock = Arc::new(ScriptedClock::at_epoch());
        let hub = Arc::new(live.connect(unit, clock.clone()).await?);
        let stream = js.get_stream("KV_doc_coordinator").await?;
        let retry = chrono::Duration::seconds(30);
        let mut service = Service::new(unit, "test", hub.clone())
            .consume(&["evt.coordinator.jam"])
            .retry(retry)
            .start(RetryOnce(AtomicBool::new(false)))
            .await?;
        hub.publish(Draft::new("evt.coordinator.jam", serde_json::json!({})).id("jam"))
            .await?;
        service.wait(|s| s.stuck.is_some()).await;
        let mut work = passes(&[unit])?;
        let limit = 10.try_into()?;
        assert_eq!(work[0].page(js, limit).await?, 0);
        clock.advance(retry);
        service.wait(|s| !s.handled.is_empty()).await;
        service.stop().await?;
        let name = "doc.coordinator.stuck.jam";
        let past = hub.doc_get(name).await?.unwrap();
        assert_eq!(past.value["hold"], "past");
        let before = stream.get_info().await?.state.messages;
        assert_eq!(work[0].page(js, limit).await?, 2);
        assert_eq!(stream.get_info().await?.state.messages, before - 2);
        assert_eq!(hub.doc_get(name).await?.unwrap().revision, past.revision);
        Ok(())
    }
}
