//! Administrative operations on the kit's REQ work queue. Never grant these
//! to the processes that take deliveries.
use anyhow::{Result, ensure};
use async_nats::jetstream::{
    consumer::{AckPolicy, Info},
    stream::Stream,
};
use futures::TryStreamExt;
use hgl_ai_kit::{
    Check,
    hub::{
        is_host,
        nats::{ACK_WAIT, REQUESTS, request_consumer},
    },
};

pub const WORKERS: [&str; 2] = ["builder", "tester"];

fn owned(c: &Info, unit: &str, suffix: &str, filter: &str) -> bool {
    let cfg = &c.config;
    c.stream_name == REQUESTS
        && c.name == format!("{}{suffix}", request_consumer(unit))
        && cfg.durable_name.as_ref() == Some(&c.name)
        && cfg.description.as_deref() == Some(&format!("the requests of {unit}"))
        && cfg.filter_subject == filter
        && cfg.filter_subjects.is_empty()
        && cfg.deliver_subject.is_none()
        && cfg.ack_policy == AckPolicy::Explicit
        && cfg.ack_wait == ACK_WAIT
        && cfg.max_deliver == -1
}

fn drained(c: &Info) -> bool {
    c.num_pending == 0
        && c.num_ack_pending == 0
        && c.num_waiting == 0
        && c.num_redelivered == 0
        && !c.push_bound
}

async fn readers(req: &Stream) -> Result<Vec<Info>> {
    Ok(req.consumers().try_collect().await?)
}

fn overlaps(c: &Info, unit: &str) -> bool {
    let cfg = &c.config;
    let may_match = |filter: &str| {
        let mut parts = filter.split('.');
        match parts.next() {
            Some("req" | "_req" | "*") => parts
                .next()
                .is_some_and(|part| matches!(part, "*" | ">") || part == unit),
            Some(">") | Some("") | None => true,
            _ => false,
        }
    };
    if cfg.filter_subjects.is_empty() {
        may_match(&cfg.filter_subject)
    } else {
        cfg.filter_subjects.iter().any(|f| may_match(f))
    }
}

pub async fn diagnose(req: &Stream, hosts: &[String], switching: bool) -> Result<Vec<Check>> {
    let rows = readers(req).await?;
    let mut checks = vec![];
    for unit in WORKERS {
        let name = request_consumer(unit);
        for c in &rows {
            if c.name == format!("{name}~") {
                let detail = format!(
                    "10100: _req.{unit}.> blocks addressed consumers (pending {}, unacked {}, waiting {})",
                    c.num_pending, c.num_ack_pending, c.num_waiting
                );
                let fix = "quiesce asks and automatic work, reconcile effects and replies, drain and disable both singletons before switching";
                checks.push(
                    if !owned(c, unit, "~", &format!("_req.{unit}.>")) || switching {
                        Check::fail(&c.name, detail, fix)
                    } else {
                        Check::warn(&c.name, detail, fix)
                    },
                );
            } else if c.name == name {
                ensure!(
                    owned(c, unit, "", &format!("req.{unit}.>")),
                    "foreign shared reader"
                );
            } else if let Some(host) = c.name.strip_prefix(&format!("{name}~")) {
                ensure!(
                    switching
                        && hosts.iter().any(|h| h == host)
                        && owned(
                            c,
                            unit,
                            &format!("~{host}"),
                            &format!("_req.{unit}.{host}.>")
                        ),
                    "unexpected addressed reader"
                );
            } else {
                ensure!(!overlaps(c, unit), "foreign reader overlaps worker traffic");
            }
        }
        if !rows.iter().any(|c| c.name == name) {
            checks.push(Check::fail(
                &name,
                "missing shared reader",
                "restore the shared request consumer",
            ));
        }
        if !switching && !rows.iter().any(|c| c.name == format!("{name}~")) {
            checks.push(Check::fail(
                format!("{name}~"),
                "missing singleton reader",
                "check the running service",
            ));
        }
        if switching {
            for host in hosts {
                let id = format!("{name}~{host}");
                checks.push(if rows.iter().any(|r| r.name == id) {
                    Check::ok(id, "addressed filter verified")
                } else {
                    Check::fail(
                        id,
                        "missing addressed reader",
                        "check reviewed host layout before admission",
                    )
                });
            }
        }
    }
    Ok(checks)
}

// Called with the installer lock and only after the old principals have lost
// access. External effects cannot be inferred from an empty work queue. The
// operator must attest them separately, including on retry.
async fn retirement(req: &Stream) -> Result<Vec<Info>> {
    let rows = readers(req).await?;
    let mut obsolete = vec![];
    for unit in WORKERS {
        let shared = request_consumer(unit);
        ensure!(
            rows.iter().any(|c| c.name == shared),
            "missing shared reader"
        );
        for c in &rows {
            if c.name == shared {
                ensure!(
                    owned(c, unit, "", &format!("req.{unit}.>")) && drained(c),
                    "shared reader not drained or foreign"
                );
            } else if c.name == format!("{shared}~") {
                ensure!(
                    owned(c, unit, "~", &format!("_req.{unit}.>")) && drained(c),
                    "legacy reader not drained or foreign"
                );
                obsolete.push(c.clone());
            } else {
                // Reject any unknown filter that could own this traffic.
                ensure!(
                    !c.name.starts_with(&format!("{shared}~")) && !overlaps(c, unit),
                    "ambiguous request reader"
                );
            }
        }
        for prefix in ["req", "_req"] {
            ensure!(
                req.info_with_subjects(format!("{prefix}.{unit}.>"))
                    .await?
                    .try_next()
                    .await?
                    .is_none(),
                "outstanding work in REQ"
            );
        }
    }
    Ok(obsolete)
}

pub async fn retire(req: &Stream) -> Result<()> {
    for old in retirement(req).await? {
        ensure!(
            retirement(req)
                .await?
                .iter()
                .any(|c| c.name == old.name && c.created == old.created),
            "reader changed during switch"
        );
        ensure!(
            req.delete_consumer(&old.name).await?.success,
            "consumer retirement failed"
        );
    }
    ensure!(retirement(req).await?.is_empty(), "legacy reader restarted");
    Ok(())
}

pub async fn forget(req: &Stream, host: &str) -> Result<u64> {
    ensure!(is_host(host), "invalid host");
    let mut addressed = vec![];
    for c in readers(req).await? {
        for unit in ["bridge", "builder", "tester"] {
            let filter = format!("_req.{unit}.{host}.>");
            let suffix = format!("~{host}");
            if c.name == format!("{}{suffix}", request_consumer(unit))
                || c.config.filter_subject == filter
                || c.config.filter_subjects.contains(&filter)
            {
                ensure!(
                    owned(&c, unit, &suffix, &filter)
                        && c.num_waiting == 0
                        && c.num_ack_pending == 0
                        && !c.push_bound,
                    "active or foreign removed-host reader"
                );
                addressed.push((c, unit, filter, suffix));
                break;
            }
        }
    }
    // Both direct asks and pass-ons, never the unaddressed original.
    let filter = format!("_req.*.{host}.>");
    let response = req.purge().filter(&filter).await?;
    ensure!(
        response.success
            && req
                .info_with_subjects(filter)
                .await?
                .try_next()
                .await?
                .is_none(),
        "host still has addressed requests"
    );
    for (old, unit, filter, suffix) in addressed {
        let current = readers(req).await?;
        let Some(c) = current.iter().find(|c| c.name == old.name) else {
            continue;
        };
        ensure!(
            c.created == old.created && owned(c, unit, &suffix, &filter) && drained(c),
            "removed-host reader changed or not drained"
        );
        ensure!(
            req.delete_consumer(&c.name).await?.success,
            "host reader removal failed"
        );
    }
    Ok(response.purged)
}

#[cfg(all(test, feature = "integration"))]
mod tests {
    use super::*;
    use async_nats::jetstream::consumer::pull;
    use hgl_ai_kit::{Draft, Hub, HubError, UtcClock, testing::layout::LaidOut};
    use std::sync::Arc;

    #[tokio::test]
    async fn service_health_keeps_failed_checks() -> Result<()> {
        let layout = crate::hub::contracts()?;
        let hub = LaidOut::start(&layout, &["operator", "builder"]).await;
        let operator = hub.connect("operator", Arc::new(UtcClock)).await?;
        let builder = hub.connect("builder", Arc::new(UtcClock)).await?;
        let mut stream = builder.requests("builder").await?;
        let reply = async {
            let d = stream.try_next().await?.context("missing delivery")?;
            let m = d.message.as_ref().unwrap();
            assert_eq!(m.env.kind, "req.builder.health");
            let value: serde_json::Value = serde_json::from_str(include_str!(
                "../../../contracts/common/health.v1.examples/ok/a-failed-check.json"
            ))?;
            builder
                .answer(
                    m,
                    serde_json::json!({"id":m.env.id,"state":"done","value":value}),
                )
                .await?;
            d.ack().await?;
            Ok::<_, anyhow::Error>(())
        };
        let (checks, ()) =
            tokio::try_join!(crate::doctor::service(&operator, "builder", None), reply)?;
        assert!(
            checks
                .iter()
                .any(|c| c.name == "builder forge" && c.level == hgl_ai_kit::Level::Fail)
        );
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
    async fn stopped_singletons_block_both_hosts_until_retired() -> Result<()> {
        let mut layout = crate::hub::contracts()?;
        for u in &mut layout.units {
            if WORKERS.contains(&u.unit.as_str()) {
                u.per_host = true;
            }
        }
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
        let report = diagnose(&req, &hosts, true).await?;
        for unit in WORKERS {
            assert!(
                report
                    .iter()
                    .any(|c| c.name == format!("req_{unit}~") && c.detail.contains("10100"))
            );
        }
        js.publish("_req.tester.one.ask.run", "wait".into())
            .await?
            .await?;
        assert!(retire(&req).await.is_err());
        assert_eq!(readers(&req).await?.len(), 4);
        let consumer = req
            .get_consumer::<pull::Config>("req_tester~")
            .await
            .unwrap();
        let msg = consumer
            .fetch()
            .max_messages(1)
            .messages()
            .await?
            .try_next()
            .await
            .unwrap()
            .unwrap();
        assert!(retire(&req).await.is_err());
        msg.double_ack().await.map_err(|_| anyhow::anyhow!("ack"))?;
        // Crash after just the first deletion. The shared durables survive.
        let first = retirement(&req).await?.remove(0);
        req.delete_consumer(&first.name).await?;
        let operator = hub.connect("operator", Arc::new(UtcClock)).await?;
        let config = crate::client::stage_workers(&layout)?;
        let checks =
            crate::doctor::service_checks(&req, &operator, &layout, &hosts, &config).await?;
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
        assert!(retire(&req).await.is_err());
        req.create_consumer(singleton(unit, false)).await?;
        let mut foreign = singleton(unit, true);
        foreign.durable_name = Some("unknown".into());
        req.create_consumer(foreign).await?;
        assert!(diagnose(&req, &hosts, true).await.is_err());
        assert!(retire(&req).await.is_err());
        req.delete_consumer("unknown").await?;
        retire(&req).await?;
        retire(&req).await?;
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
        assert_eq!(readers(&req).await?.len(), 6);
        assert!(
            diagnose(&req, &hosts, true)
                .await?
                .iter()
                .all(|c| c.level == hgl_ai_kit::Level::Ok)
        );
        assert_eq!(kv.get("keep").await?, Some("work".into()));
        Ok(())
    }

    use anyhow::Context;

    #[tokio::test]
    async fn removal_preserves_other_hosts_and_shared_work() -> Result<()> {
        let hub = LaidOut::start(&crate::hub::contracts()?, &[]).await;
        let js = hub.admin();
        let req = js.get_stream(REQUESTS).await?;
        let mut cfg = singleton("builder", true);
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
        assert!(forget(&req, "*").await.is_err());
        assert_eq!(forget(&req, "one").await?, 2);
        assert_eq!(forget(&req, "one").await?, 0);
        assert!(readers(&req).await?.is_empty());
        assert_eq!(
            js.get_stream(REQUESTS).await?.cached_info().state.messages,
            2
        );
        Ok(())
    }
}
