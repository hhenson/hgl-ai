//! Administrative operations on the kit's REQ work queue. Never grant these
//! to the processes that take deliveries.
use anyhow::{Result, ensure};
use async_nats::jetstream::{
    Context,
    consumer::{AckPolicy, Info},
    context::ConsumerInfoErrorKind,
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

pub(crate) async fn readers(req: &Stream) -> Result<Vec<Info>> {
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

/// Whether the `unit` of `host` waits for requests, as the hub sees it. Before its first
/// start it has no reader.
pub async fn waits(req: &Stream, unit: &str, host: &str) -> Result<bool> {
    let name = format!("{}~{host}", request_consumer(unit));
    match req.consumer_info(&name).await {
        Ok(reader) => Ok(reader.num_waiting > 0),
        Err(e) if e.kind() == ConsumerInfoErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// Whether nothing reads this worker's requests, under any name.
pub fn unread(rows: &[Info], unit: &str) -> bool {
    let name = request_consumer(unit);
    !rows
        .iter()
        .any(|c| c.name.starts_with(&name) || overlaps(c, unit))
}

pub fn diagnose(
    rows: &[Info],
    unit: &str,
    hosts: &[String],
    switching: bool,
) -> Result<Vec<Check>> {
    let mut checks = vec![];
    let name = request_consumer(unit);
    for c in rows {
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
    Ok(checks)
}

// Called with the installer lock and only after the old principals have lost
// access. External effects cannot be inferred from an empty work queue. The
// operator must attest them separately, including on retry.
//
// A worker that never ran has no reader yet. One that ran left state, and has lost its
// shared reader if that is missing.
async fn retirement(js: &Context, req: &Stream) -> Result<Vec<Info>> {
    let rows = readers(req).await?;
    let mut obsolete = vec![];
    for unit in WORKERS {
        let shared = request_consumer(unit);
        ensure!(
            rows.iter().any(|c| c.name == shared)
                || (unread(&rows, unit) && !crate::components::written(js, unit).await?),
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

/// Whether both workers are drained and nothing waits for them, before their settings
/// leave the singletons. It changes nothing.
pub async fn settled(js: &Context) -> Result<()> {
    let req = js.get_stream(REQUESTS).await?;
    retirement(js, &req).await.map(drop)
}

pub async fn retire(js: &Context, req: &Stream) -> Result<()> {
    for old in retirement(js, req).await? {
        ensure!(
            retirement(js, req)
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
    ensure!(
        retirement(js, req).await?.is_empty(),
        "legacy reader restarted"
    );
    Ok(())
}

// Read-only, before the removal intent or any authorization changes. A
// stopped host can still have delivered work that only it can finish.
pub async fn check_removal(req: &Stream, host: &str) -> Result<()> {
    removal_readers(req, host, false).await?;
    Ok(())
}

// A singleton wildcard can also own addressed work. The pending count
// does not identify its host. Never waive that check for a shared reader.
fn covers_host(filter: &str, host: &str) -> bool {
    let mut parts = filter.split('.');
    for wanted in ["_req", "*", host] {
        match parts.next() {
            Some(">") | Some("") => return true,
            Some("*") => (),
            Some(part) if wanted == "*" || part == wanted => (),
            _ => return false,
        }
    }
    parts.next().is_some()
}

async fn removal_readers(
    req: &Stream,
    host: &str,
    settled: bool,
) -> Result<Vec<(Info, &'static str)>> {
    ensure!(is_host(host), "invalid host");
    let mut addressed = vec![];
    'reader: for c in readers(req).await? {
        for unit in ["bridge", "builder", "tester"] {
            let filter = format!("_req.{unit}.{host}.>");
            let suffix = format!("~{host}");
            if c.name == format!("{}{suffix}", request_consumer(unit))
                || c.config.filter_subject == filter
                || c.config.filter_subjects.contains(&filter)
            {
                ensure!(
                    owned(&c, unit, &suffix, &filter) && c.num_waiting == 0 && !c.push_bound,
                    "active or foreign removed-host reader"
                );
                ensure!(
                    settled || (c.num_ack_pending == 0 && c.num_redelivered == 0),
                    "unsettled deliveries on {}, drain before revocation or reconcile effects before recover-removal",
                    c.name
                );
                addressed.push((c, unit));
                continue 'reader;
            }
        }
        let overlaps = if c.config.filter_subjects.is_empty() {
            covers_host(&c.config.filter_subject, host)
        } else {
            c.config
                .filter_subjects
                .iter()
                .any(|f| covers_host(f, host))
        };
        if overlaps {
            ensure!(
                c.num_waiting == 0
                    && c.num_ack_pending == 0
                    && c.num_redelivered == 0
                    && !c.push_bound,
                "drain overlapping reader {} before removing {host}",
                c.name
            );
        }
    }
    Ok(addressed)
}

// Only an explicit recovery of a verified, already revoked issuance can
// attest that outstanding deliveries have been reconciled externally.
pub async fn forget(req: &Stream, host: &str, settled: bool) -> Result<u64> {
    let addressed = removal_readers(req, host, settled).await?;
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
    for (old, unit) in addressed {
        let current = readers(req).await?;
        let Some(c) = current.iter().find(|c| c.name == old.name) else {
            continue;
        };
        ensure!(
            c.created == old.created
                && owned(
                    c,
                    unit,
                    &format!("~{host}"),
                    &format!("_req.{unit}.{host}.>")
                )
                && drained(c),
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
            tokio::pin!(doctor);
            let d = tokio::select! {
                out=&mut doctor => anyhow::bail!("skipped staged builder: {:?}",out?),
                d=stream.try_next()=>d.unwrap().context("missing delivery")?,
            };
            let m = &hgl_ai_kit::hub::Message::decode(
                &d.payload,
                hgl_ai_kit::Place::new(REQUESTS, d.info().unwrap().stream_sequence),
            )
            .map_err(anyhow::Error::msg)?;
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
            d.double_ack().await.unwrap();
            let checks = doctor.await?;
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
            "../../../contracts/common/health.v1.examples/ok/a-failed-check.json"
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
        // Even a complete reader set with outstanding pulls cannot prove
        // that a stopped local service or an unverified remote one is live.
        let mut pulls = Vec::new();
        for host in &hosts {
            let name = format!("req_builder~{host}");
            pulls.push(waiting_pull(js, &req, &name, format!("_req.builder.{host}.health")).await?);
        }
        let checks =
            crate::doctor::service_checks(&req, &operator, &layout, &hosts, &config, |_| {
                Local::Stopped
            })
            .await?;
        for (name, reason) in [
            ("req_builder~one", "worker inactive"),
            ("req_builder~two", "remote worker liveness unverified"),
        ] {
            assert!(
                checks.iter().any(|c| c.name == name
                    && c.level == hgl_ai_kit::Level::Fail
                    && c.detail.contains(reason)),
                "{checks:?}"
            );
        }
        assert_eq!(
            js.get_stream(REQUESTS).await?.cached_info().state.messages,
            0
        );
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
