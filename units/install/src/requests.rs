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
        && (std::time::Duration::from_secs(90)..=ACK_WAIT).contains(&cfg.ack_wait)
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

crate::integration_items!("src_requests.rs");
