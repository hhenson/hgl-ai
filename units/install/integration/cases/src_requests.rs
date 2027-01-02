#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;
    use crate::components::Local;
    use async_nats::jetstream::consumer::pull;
    use hgl_ai_kit::{Draft, Hub, HubError, UtcClock, testing::layout::LaidOut};
    use std::sync::Arc;

    // The consumer can process a pull after an immediately following INFO.
    // Wait for the first delivery and its ack before observing the second slot.
    async fn waiting_pull(
        js: &async_nats::jetstream::Context,
        req: &Stream,
        name: &str,
        subject: String,
    ) -> Result<pull::Batch> {
        let consumer = req.get_consumer::<pull::Config>(name).await.unwrap();
        let mut batch = consumer.batch().max_messages(2).messages().await?;
        js.publish(subject, "prime".into()).await?.await?;
        let first = batch
            .try_next()
            .await
            .unwrap()
            .context("missing first delivery")?;
        assert_eq!(&first.payload[..], b"prime");
        first.double_ack().await.unwrap();
        assert_eq!(req.consumer_info(name).await?.num_waiting, 1);
        Ok(batch)
    }

    async fn failed_builder_health(
        doctor: impl Future<Output = Result<Vec<hgl_ai_kit::Check>>>,
        stream: &mut pull::Batch,
        builder: &dyn Hub,
    ) -> Result<Vec<hgl_ai_kit::Check>> {
        // test-sleeps: exception: guard a hang while waiting for the health request and reply.
        tokio::time::timeout(std::time::Duration::from_secs(60), async {
            tokio::pin!(doctor);
            let delivery = tokio::select! {
                out = &mut doctor => anyhow::bail!("skipped builder health: {:?}", out?),
                d = stream.try_next() => d.map_err(anyhow::Error::msg)?.context("missing health request")?,
            };
            let request = hgl_ai_kit::Message::decode(
                &delivery.payload,
                hgl_ai_kit::Place::new(REQUESTS, delivery.info().unwrap().stream_sequence),
            )
            .map_err(anyhow::Error::msg)?;
            assert_eq!(request.env.kind, "req.builder.health");
            let value: serde_json::Value = serde_json::from_str(include_str!(
                "../../../../contracts/common/health.v1.examples/ok/a-failed-check.json"
            ))?;
            builder
                .answer(
                    &request,
                    serde_json::json!({"id": request.env.id, "state": "done", "value": value}),
                )
                .await?;
            delivery.double_ack().await.unwrap();
            doctor.await
        })
        .await
        .context("builder health exchange hung")?
    }

    #[tokio::test]
    async fn singleton_health_keeps_builder_results_with_absent_or_unready_tester() -> Result<()> {
        let layout = crate::hub::workers(false)?;
        let hub = LaidOut::start(&layout, &["operator", "builder"]).await;
        let operator = hub.connect("operator", Arc::new(UtcClock)).await?;
        let builder = hub.connect("builder", Arc::new(UtcClock)).await?;
        drop(builder.requests("builder").await?);
        let req = hub.admin().get_stream(REQUESTS).await?;
        let hosts = ["one".into()];
        let mut settings = crate::client::Settings::default();
        for unit in WORKERS {
            let mut stream = waiting_pull(
                hub.admin(),
                &req,
                "req_builder",
                "req.builder.health".into(),
            )
            .await?;
            settings.program.insert(unit.into(), String::new());
            let inactive =
                crate::doctor::service_checks(&req, &operator, &layout, &hosts, &settings, |_| {
                    Local::Stopped
                })
                .await?;
            assert!(
                inactive
                    .iter()
                    .any(|c| c.detail.contains("worker inactive"))
            );
            assert_eq!(
                hub.admin()
                    .get_stream(REQUESTS)
                    .await?
                    .cached_info()
                    .state
                    .messages,
                0
            );
            let doctor =
                crate::doctor::service_checks(&req, &operator, &layout, &hosts, &settings, |_| {
                    Local::Running
                });
            let checks = failed_builder_health(doctor, &mut stream, &builder).await?;
            assert!(
                checks
                    .iter()
                    .any(|c| c.name == "builder forge" && c.level == hgl_ai_kit::Level::Fail)
            );
            assert_eq!(
                checks.iter().any(|c| c.name.contains("tester")),
                unit == "tester"
            );
            assert_eq!(
                checks
                    .iter()
                    .any(|c| c.name == "tester" && c.detail.contains("health skipped")),
                unit == "tester"
            );
        }
        Ok(())
    }

    fn singleton(unit: &str, addressed: bool) -> pull::Config {
        pull::Config {
            durable_name: Some(format!("req_{unit}{}", if addressed { "~" } else { "" })),
            filter_subject: format!("{}{unit}.>", if addressed { "_req." } else { "req." }),
            description: Some(format!("the requests of {unit}")),
            ack_policy: AckPolicy::Explicit,
            ack_wait: ACK_WAIT,
            max_deliver: -1,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn doctor_accepts_the_kits_ack_wait_range() -> Result<()> {
        let hub = LaidOut::start(&crate::hub::workers(false)?, &[]).await;
        let req = hub.admin().get_stream(REQUESTS).await?;
        let mut config = singleton("builder", false);
        config.ack_wait = std::time::Duration::from_secs(90);
        req.create_consumer(config).await?;
        let rows = readers(&req).await?;
        let checks = diagnose(&rows, "builder", &[], false)?;
        assert!(checks.iter().any(|c| c.name == "req_builder~"));
        let reader = rows.iter().find(|c| c.name == "req_builder").unwrap();
        for seconds in [89, 301] {
            let mut reader = reader.clone();
            reader.config.ack_wait = std::time::Duration::from_secs(seconds);
            assert!(!owned(&reader, "builder", "", "req.builder.>"));
        }
        Ok(())
    }

    // The hub sees which bridge of another host waits. An ask to the other would stay.
    #[tokio::test]
    async fn the_running_bridge_of_another_host_is_asked_and_a_stopped_one_is_not() -> Result<()> {
        let layout = crate::hub::contracts()?;
        let all = ["operator", "bridge.one", "bridge.two", "bridge.three"];
        let hub = LaidOut::start(&layout, &all).await;
        let operator = hub.connect("operator", Arc::new(UtcClock)).await?;
        let two = hub.connect("bridge.two", Arc::new(UtcClock)).await?;
        // That of `two` ran before. That of `three` never did.
        drop(two.requests("bridge").await?);
        let req = hub.admin().get_stream(REQUESTS).await?;
        let hosts = ["one", "two", "three"].map(str::to_owned);
        let mut settings = crate::client::Settings::default();
        settings.host = "one".into();
        settings.program.insert("bridge".into(), String::new());
        let ask = || {
            let stopped = |_: &str| Local::Stopped;
            crate::doctor::service_checks(&req, &operator, &layout, &hosts, &settings, stopped)
        };
        let waits = async || -> Result<u64> {
            Ok(hub
                .admin()
                .get_stream(REQUESTS)
                .await?
                .cached_info()
                .state
                .messages)
        };
        let skipped = |checks: &[Check]| -> Vec<String> {
            let warned = checks
                .iter()
                .filter(|c| c.detail.contains("not seen waiting"));
            warned.map(|c| c.name.clone()).collect()
        };
        assert_eq!(skipped(&ask().await?), ["two bridge", "three bridge"]);
        assert_eq!(waits().await?, 0);

        let subject = "_req.bridge.two.health".to_owned();
        let mut stream = waiting_pull(hub.admin(), &req, "req_bridge~two", subject).await?;
        let doctor = ask();
        tokio::pin!(doctor);
        let d = tokio::select! {
            out = &mut doctor => anyhow::bail!("the bridge was not asked: {:?}", out?),
            d = stream.try_next() => d.unwrap().context("missing delivery")?,
        };
        let place = hgl_ai_kit::Place::new(REQUESTS, d.info().unwrap().stream_sequence);
        let m = hgl_ai_kit::hub::Message::decode(&d.payload, place).map_err(anyhow::Error::msg)?;
        let value: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../contracts/common/health.v1.examples/ok/a-failed-check.json"
        ))?;
        let answer = serde_json::json!({"id": m.env.id, "state": "done", "value": value});
        two.answer(&m, answer).await?;
        d.double_ack().await.unwrap();
        let checks = doctor.await?;
        // Its own report, with the check that fails there.
        let failed = checks.iter().find(|c| c.name == "two bridge forge");
        assert_eq!(
            failed.map(|c| c.level),
            Some(hgl_ai_kit::Level::Fail),
            "{checks:?}"
        );
        assert_eq!(skipped(&checks), ["three bridge"]);
        assert_eq!(waits().await?, 0);
        Ok(())
    }

    #[tokio::test]
    async fn stopped_singletons_block_both_hosts_until_retired() -> Result<()> {
        let layout = crate::hub::workers(true)?;
        let hosts = ["one".to_owned(), "two".to_owned()];
        let hub = LaidOut::start(
            &layout,
            &[
                "builder.one",
                "tester.one",
                "builder.two",
                "tester.two",
                "operator",
            ],
        )
        .await;
        let js = hub.admin();
        let req = js.get_stream(REQUESTS).await?;
        let kv = js.get_key_value("doc_builder").await?;
        kv.put("keep", "work".into()).await?;
        for unit in WORKERS {
            req.create_consumer(singleton(unit, false)).await?;
            req.create_consumer(singleton(unit, true)).await?;
            let client = hub
                .connect(&format!("{unit}.one"), Arc::new(UtcClock))
                .await?;
            let err = client
                .requests(unit)
                .await
                .err()
                .context("unexpected overlap")?;
            assert!(err.to_string().contains("10100"), "{err:?}");
        }
        let mut staged = crate::client::Settings::default();
        for unit in WORKERS {
            staged.program.insert(unit.into(), String::new());
        }
        let operator = hub.connect("operator", Arc::new(UtcClock)).await?;
        let stopped = crate::doctor::service_checks(
            &req,
            &operator,
            &crate::hub::workers(false)?,
            &hosts,
            &staged,
            |_| Local::Running,
        )
        .await?;
        assert_eq!(
            stopped
                .iter()
                .filter(|c| c.detail.contains("no waiting worker"))
                .count(),
            2
        );
        assert_eq!(
            js.get_stream(REQUESTS).await?.cached_info().state.messages,
            0
        );
        let rows = readers(&req).await?;
        for unit in WORKERS {
            let report = diagnose(&rows, unit, &hosts, true)?;
            assert!(
                report
                    .iter()
                    .any(|c| c.name == format!("req_{unit}~") && c.detail.contains("10100"))
            );
        }
        js.publish("_req.tester.one.ask.run", "wait".into())
            .await?
            .await?;
        assert!(retire(js, &req).await.is_err());
        assert_eq!(readers(&req).await?.len(), 4);
        let consumer = req
            .get_consumer::<pull::Config>("req_tester~")
            .await
            .unwrap();
        let msg = consumer
            .batch()
            .max_messages(1)
            .messages()
            .await?
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert!(retire(js, &req).await.is_err());
        msg.double_ack().await.map_err(|_| anyhow::anyhow!("ack"))?;
        // Crash after just the first deletion. The shared durables survive.
        let first = retirement(js, &req).await?.remove(0);
        req.delete_consumer(&first.name).await?;
        let operator = hub.connect("operator", Arc::new(UtcClock)).await?;
        let config = crate::client::stage_workers(&layout)?;
        let checks =
            crate::doctor::service_checks(&req, &operator, &layout, &hosts, &config, |_| {
                Local::Running
            })
            .await?;
        assert_eq!(
            checks
                .iter()
                .filter(|c| c.detail.contains("health skipped"))
                .count(),
            2
        );
        assert_eq!(
            js.get_stream(REQUESTS).await?.cached_info().state.messages,
            0
        );
        let unit = first
            .name
            .strip_prefix("req_")
            .unwrap()
            .trim_end_matches('~');
        req.delete_consumer(&request_consumer(unit)).await?;
        assert!(retire(js, &req).await.is_err());
        req.create_consumer(singleton(unit, false)).await?;
        let mut foreign = singleton(unit, true);
        foreign.durable_name = Some("unknown".into());
        req.create_consumer(foreign).await?;
        assert!(diagnose(&readers(&req).await?, unit, &hosts, true).is_err());
        assert!(retire(js, &req).await.is_err());
        req.delete_consumer("unknown").await?;
        retire(js, &req).await?;
        retire(js, &req).await?;
        for unit in WORKERS {
            for host in &hosts {
                let client = hub
                    .connect(&format!("{unit}.{host}"), Arc::new(UtcClock))
                    .await?;
                drop(client.requests(unit).await?);
                let wrong = if unit == "builder" {
                    "tester"
                } else {
                    "builder"
                };
                assert!(matches!(
                    client
                        .publish(Draft::new(
                            format!("evt.{wrong}.check"),
                            serde_json::json!({})
                        ))
                        .await,
                    Err(HubError::Denied { .. })
                ));
                client
                    .publish(Draft::new(
                        format!("evt.{unit}.check"),
                        serde_json::json!({}),
                    ))
                    .await?;
            }
        }
        let rows = readers(&req).await?;
        assert_eq!(rows.len(), 6);
        for unit in WORKERS {
            assert!(
                diagnose(&rows, unit, &hosts, true)?
                    .iter()
                    .all(|c| c.level == hgl_ai_kit::Level::Ok)
            );
        }
        // Outstanding pulls can remain after a worker goes away. The remote
        // build-only host has no bridge credential in this layout.
        let mut pulls = Vec::new();
        for host in &hosts {
            let name = format!("req_builder~{host}");
            pulls.push(waiting_pull(js, &req, &name, format!("_req.builder.{host}.health")).await?);
        }
        let clock = hgl_ai_kit::ScriptedClock::at_epoch();
        let operator = hub.connect("operator", Arc::new(clock.clone())).await?;
        let builder = hub.connect("builder.two", Arc::new(clock.clone())).await?;
        let key = "doc.builder.alive.two";
        let at = hgl_ai_kit::clock::utc_stamp(hgl_ai_kit::Clock::now(&clock));
        let heartbeat = serde_json::json!({
            "unit": "builder", "host": "two", "version": "test", "id": "worker",
            "started_at": at, "at": at, "every_s": 10
        });
        let revision = builder.doc_create(key, heartbeat.clone()).await?;
        clock.set(
            operator
                .doc_get(key)
                .await?
                .context("missing heartbeat")?
                .created
                + std::time::Duration::from_secs(31),
        );
        let mut config = config;
        config
            .intermittent_hosts
            .insert("two".into(), String::new());
        let checks =
            crate::doctor::service_checks(&req, &operator, &layout, &hosts, &config, |_| {
                Local::Stopped
            })
            .await?;
        use hgl_ai_kit::Level;
        for (name, reason, level) in [
            ("req_builder~one", "worker inactive", Level::Fail),
            ("req_builder~two", "remote worker away", Level::Warn),
        ] {
            assert!(
                checks
                    .iter()
                    .any(|c| c.name == name && c.level == level && c.detail.contains(reason)),
                "{checks:?}"
            );
        }
        assert_eq!(
            js.get_stream(REQUESTS).await?.cached_info().state.messages,
            0
        );
        builder.doc_update(key, heartbeat, revision).await?;
        clock.set(
            operator
                .doc_get(key)
                .await?
                .context("missing heartbeat")?
                .created,
        );
        let doctor =
            crate::doctor::service_checks(&req, &operator, &layout, &hosts, &config, |_| {
                Local::Stopped
            });
        let checks = failed_builder_health(doctor, &mut pulls[1], &builder).await?;
        assert!(
            checks
                .iter()
                .any(|c| c.name == "two builder" && c.level == Level::Ok)
        );
        assert!(
            checks
                .iter()
                .any(|c| c.name == "two builder forge" && c.level == Level::Fail)
        );
        kv.put("alive.two", "not JSON".into()).await?;
        let checks =
            crate::doctor::service_checks(&req, &operator, &layout, &hosts, &config, |_| {
                Local::Stopped
            })
            .await?;
        assert!(checks.iter().any(|c| c.name == "req_builder~two"
            && c.level == Level::Fail
            && c.detail.contains("malformed")));
        assert!(checks.iter().any(|c| c.name == "req_builder~two"
            && c.level == Level::Ok
            && c.detail.contains("addressed filter")));
        drop(pulls);
        assert_eq!(kv.get("keep").await?, Some("work".into()));
        Ok(())
    }

    use anyhow::Context as _;

    #[tokio::test]
    async fn removal_preserves_other_hosts_and_shared_work() -> Result<()> {
        let hub = LaidOut::start(&crate::hub::contracts()?, &[]).await;
        let js = hub.admin();
        let req = js.get_stream(REQUESTS).await?;
        let mut cfg = singleton("builder", true);
        cfg.ack_wait = std::time::Duration::from_secs(90);
        cfg.filter_subject = "_req.builder.one.>".into();
        cfg.durable_name = Some("req_builder~one".into());
        req.create_consumer(cfg).await?;
        for subject in [
            "_req.builder.one.ask.run",
            "_req.bridge.one.pass.run",
            "_req.tester.one-two.ask.run",
            "req.builder.run",
        ] {
            js.publish(subject, "work".into()).await?.await?;
        }
        let wildcard = req.create_consumer(singleton("tester", true)).await?;
        let message = wildcard
            .fetch()
            .max_messages(1)
            .messages()
            .await?
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert!(check_removal(&req, "one").await.is_err());
        assert!(forget(&req, "one", true).await.is_err());
        message
            .double_ack()
            .await
            .map_err(|_| anyhow::anyhow!("ack"))?;
        js.publish("_req.tester.one-two.ask.run", "other".into())
            .await?
            .await?;
        check_removal(&req, "one").await?;
        assert!(forget(&req, "*", false).await.is_err());
        assert_eq!(forget(&req, "one", false).await?, 2);
        assert_eq!(forget(&req, "one", false).await?, 0);
        let remaining = readers(&req).await?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].name, "req_tester~");
        assert_eq!(
            js.get_stream(REQUESTS).await?.cached_info().state.messages,
            2
        );
        Ok(())
    }
}
