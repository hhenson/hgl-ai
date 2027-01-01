#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use futures::channel::oneshot;
    use hgl_ai_kit::{
        ScriptedClock,
        testing::{hub_process::OwnedDir, layout::LaidOut},
    };
    use std::{cell::RefCell, fs::DirBuilder, os::unix::fs::DirBuilderExt};

    /// The installed hub, which asks the service to end during its second sweep.
    struct Cut<H> {
        hub: H,
        end: RefCell<Option<(usize, oneshot::Sender<()>)>>,
    }

    impl<H: Buckets> Buckets for Cut<H> {
        type Place = H::Place;
        fn settings(&self) -> Result<Settings> {
            self.hub.settings()
        }
        async fn size(&self, unit: &str) -> Result<Size> {
            self.hub.size(unit).await
        }
        async fn sweep(
            &self,
            unit: &str,
            how: Sweep,
            from: Option<H::Place>,
        ) -> Result<Page<H::Place>> {
            let page = self.hub.sweep(unit, how, from).await;
            let mut end = self.end.borrow_mut();
            if let Some((left, _)) = end.as_mut() {
                *left -= 1;
            }
            if let Some((_, end)) = end.take_if(|(left, _)| *left == 0) {
                end.send(()).unwrap();
            }
            page
        }
        async fn reclaim(&self, pass: &mut Pass<'_>, records: usize) -> Result<u64> {
            self.hub.reclaim(pass, records).await
        }
        fn keep(&self, record: &Record) -> Result<()> {
            self.hub.keep(record)
        }
        fn say(&self, line: &str) {
            self.hub.say(line);
        }
        fn replaced(&self) -> bool {
            self.hub.replaced()
        }
    }

    #[tokio::test]
    async fn two_buckets_reach_their_live_keys_also_over_an_interruption() -> Result<()> {
        const LIVE: u64 = 3;
        // The first has three pages of records.
        const MARKERS: [(&str, u64); 2] = [("forge", 250), ("state", 20)];
        let units = MARKERS.map(|(unit, _)| unit);
        let layout = crate::hub::contracts()?;
        let live = LaidOut::start(&layout, &units).await;
        let js = live.admin();
        for (unit, markers) in MARKERS {
            let store = js.get_key_value(bucket(unit)).await?;
            for i in 0..markers {
                store.put(format!("picture.{i}"), "x".into()).await?;
                store.purge(format!("picture.{i}")).await?;
            }
            for i in 0..LIVE {
                store.put(format!("live.{i}"), "x".into()).await?;
            }
        }
        let keys = async |unit: &str| -> Result<u64> {
            let stream = js.get_stream(format!("KV_{}", bucket(unit))).await?;
            Ok(stream.cached_info().state.subjects_count)
        };

        let dir = OwnedDir::new("sweep")?;
        let home = dir.path().join("service");
        for part in [".local/share/hgl-v3/nats", ".local/state/hgl-v3"] {
            let mut make = DirBuilder::new();
            make.mode(0o700).recursive(true).create(home.join(part))?;
        }
        // All that was written is old enough.
        let clock = ScriptedClock::new(UtcClock.now() + 2 * DAY);
        let connect = async || Ok((maintenance::shared(&home)?, js.clone()));
        // Ends in the middle of the first bucket, and then after a whole round.
        for (sweeps, done) in [(2, false), (2, true)] {
            let (end, asked) = oneshot::channel();
            let hub = Cut {
                hub: Installed::new(&home, connect, &clock),
                end: RefCell::new(Some((sweeps, end))),
            };
            let stop = Box::pin(async { asked.await.unwrap() });
            let record = kept(&hub.hub.managed(), &home)?.unwrap_or_default();
            let mut service = Service::new(hub, &clock, stop, &units, record)?;
            service.run().await?;
            if !done {
                let left = keys("forge").await?;
                assert!(left > LIVE && left < LIVE + 250, "{left}");
                assert_eq!(keys("state").await?, LIVE + 20);
            }
        }
        for unit in units {
            assert_eq!(keys(unit).await?, LIVE, "{unit}");
            let lock = js.get_stream(format!("MAINT_{}", bucket(unit))).await;
            assert!(lock.is_err(), "{unit}");
        }
        let managed = Managed::new(&home, unsafe { libc::geteuid() });
        let record = kept(&managed, &home)?.context("no record")?;
        assert!(record.buckets["forge"].swept.is_some());
        Ok(())
    }

    /// Doctor sees the kit's own locks, and says whose each is.
    #[tokio::test]
    async fn doctor_names_each_lock_and_guard_that_is_there_now() -> Result<()> {
        use async_nats::jetstream::stream::Config;
        let layout = crate::hub::contracts()?;
        let units = ["coordinator", "forge", "state"];
        let live = LaidOut::start(&layout, &units).await;
        let js = live.admin();
        let look = async || {
            let (found, failed) = locks(&units, async |name| lock(js, name).await).await;
            failed.map_or(Ok(found), Err)
        };
        assert!(look().await?.values().all(Vec::is_empty));

        let other = BucketMaintenance::acquire(js, "coordinator").await?;
        // As the kit's sweep leaves them that stopped as it released its lock.
        let id = "0123456789abcdef";
        for (name, subject) in [
            ("MAINT_doc_forge", format!("_maintenance.sweep.{id}")),
            (
                "MAINT_doc_forge=guard",
                "_maintenance.guard.doc_forge".to_owned(),
            ),
        ] {
            js.create_stream(Config {
                name: name.into(),
                subjects: vec![subject],
                ..Default::default()
            })
            .await?;
        }
        let now = UtcClock.now();
        let record = Record {
            buckets: units
                .map(|unit| {
                    let bucket = Bucket {
                        since: now,
                        swept: Some(now),
                        trouble: None,
                    };
                    (unit.to_owned(), bucket)
                })
                .into(),
        };
        let found = look().await?;
        let rows = rows(&Settings::default(), &units, Some(&record), &found, now);
        let [fine, coordinator, forge] = &rows[..] else {
            panic!("{rows:?}");
        };
        assert!(fine.line().starts_with("ok") && fine.line().contains("state last gone over"));
        for (row, parts) in [
            (
                coordinator,
                ["MAINT_doc_coordinator is held since", "holds the sweep up"],
            ),
            (
                forge,
                [&format!("by the sweep {id}"), "MAINT_doc_forge=guard"],
            ),
        ] {
            let line = row.line();
            assert!(line.starts_with("warn"), "{line}");
            assert!(parts.iter().all(|part| line.contains(part)), "{line}");
        }
        other.finish().await?;
        assert!(look().await?["coordinator"].is_empty());
        Ok(())
    }
}
