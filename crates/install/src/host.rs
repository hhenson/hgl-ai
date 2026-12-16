//! Host management. The local journal is the replay authority. Hub reports
//! are outputs only, including when a daemon has to resume after a reboot.
mod agent;
pub mod deploy;

use std::path::Path;
use std::time::Duration;

use agent::{Action, Journal, Status};
use async_nats::jetstream::consumer::PullConsumer;
use futures::StreamExt;
use hgl_ai_bus::{Credential, upgrade};
use hgl_ai_config::Config;
use hgl_ai_proto::host::{BUCKET, ORDERS, Service, SignedOrder, consumer, record, subject};
use serde_json::json;

use crate::hub::{Plain, connect_as, probe_boundary};
use crate::{Cmd, Result, System, io_at, other};

fn error(e: impl std::fmt::Display) -> crate::Error {
    other(e.to_string())
}

pub(crate) fn matches_host(cfg: &Config, cred: Option<&Credential>) -> bool {
    matches!(cred, Some(Credential::Nkey { user: Some(u), role: Some(r), .. })
        if r == "host" && u == &format!("{}-host", cfg.host))
}

pub async fn probe(cfg: &Config, cred: Option<Credential>) -> Result<()> {
    if !matches_host(cfg, cred.as_ref()) {
        return Err(other("expected LABEL-host credential"));
    }
    let c = connect_as(cfg, cred).await.map_err(other)?;
    if !c.accounts {
        return Err(other("host requires one account per role"));
    }
    Ok(())
}

/// This is the entire interface to the fixed helper (#2043). In particular
/// the reason, signer and operation id never become arguments.
fn helper(sys: &dyn System, action: &Action) -> std::result::Result<String, String> {
    let cmd = Cmd::new("/usr/bin/sudo").args(["-n", "--", "/usr/local/libexec/hgl-ai-host-helper"]);
    let cmd = match action {
        Action::Status => cmd.arg("status"),
        Action::Install(v) => cmd.arg("install").arg(v),
        Action::Rollback(v) => cmd.arg("rollback").arg(v),
        Action::Restart(service, pid) => cmd
            .arg("restart")
            .arg(match service {
                Service::Bridge => "bridge",
                Service::Builder => "builder",
            })
            .arg(pid.to_string()),
    };
    let out = sys
        .run(&cmd.bounded_output(64 * 1024))
        .map_err(|_| "host helper unavailable")?;
    if !out.ok() || out.stdout_invalid {
        return Err("host helper failed".into());
    }
    if matches!(action, Action::Restart(..)) {
        let signal = out.stdout.split_whitespace().next().unwrap_or_default();
        if !matches!(signal, "SIGTERM" | "SIGKILL") {
            return Err("invalid restart receipt".into());
        }
        return Ok(signal.into());
    }
    Ok(out.stdout)
}

fn status(sys: &dyn System) -> Result<Status> {
    serde_json::from_str(&helper(sys, &Action::Status).map_err(other)?)
        .map_err(|_| other("invalid host helper status"))
}

struct Store<'a> {
    sys: &'a dyn System,
    path: &'a Path,
}

impl Store<'_> {
    fn load(&self) -> Result<Journal> {
        match self.sys.read_to_string(self.path) {
            Ok(data) => serde_json::from_str(&data).map_err(error),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Journal::default()),
            Err(e) => Err(io_at(self.path)(e)),
        }
    }

    fn save(&self, journal: &Journal) -> Result<()> {
        self.sys
            .write(
                self.path,
                &serde_json::to_vec(journal).map_err(error)?,
                0o600,
            )
            .map_err(io_at(self.path))
    }

    fn apply(&self, journal: &mut Journal, action: Action) -> Result<()> {
        self.save(journal)?;
        journal.called(&action, helper(self.sys, &action));
        self.save(journal)
    }
}

async fn put(c: &Plain, key: &str, value: &impl serde::Serialize) -> Result<()> {
    let subject = format!("$KV.{BUCKET}.{key}");
    let route = if c.accounts {
        crate::users::local_subject(&subject)
    } else {
        subject
    };
    c.js.publish(route, serde_json::to_vec(value).map_err(error)?.into())
        .await
        .map_err(error)?
        .await
        .map_err(error)?;
    Ok(())
}

async fn report(
    c: &Plain,
    label: &str,
    status: Option<&Status>,
    journal: &Journal,
    blocked: Option<&str>,
) -> Result<()> {
    let body = report_body(
        status,
        journal,
        blocked,
        upgrade::BUILD_COMMIT,
        upgrade::started_at(),
        &hgl_ai_proto::utc_now_stamp(),
    );
    put(c, &record(label), &body).await
}

fn report_body(
    status: Option<&Status>,
    journal: &Journal,
    blocked: Option<&str>,
    commit: Option<&str>,
    started_at: &str,
    updated_at: &str,
) -> serde_json::Value {
    let active: std::collections::BTreeMap<_, _> = journal
        .active()
        .map(|id| (id, &journal.results[id].state))
        .collect();
    let mut body = json!({
        "running_version": env!("CARGO_PKG_VERSION"), "pid": std::process::id(),
        "started_at": started_at, "updated_at": updated_at,
        "status": status, "active": active, "blocked": blocked
    });
    if let Some(sha) = commit {
        body["running_commit"] = sha.into();
    }
    body
}

async fn boundary(c: &Plain) -> Result<()> {
    if !c.accounts {
        return Err(other("host requires one account per role"));
    }
    match probe_boundary(c.clone()).await.map_err(other)? {
        Some(b) if b.accounts && b.wrote.is_empty() => Ok(()),
        Some(b) => Err(other(format!(
            "host boundary failed: {}",
            b.wrote.join(", ")
        ))),
        None => Err(other("host boundary was not checked")),
    }
}

/// Look up and validate the durable without starting a pull.
pub(crate) async fn feed(c: &Plain, label: &str) -> Result<PullConsumer> {
    let feed: PullConsumer =
        c.js.get_consumer_from_stream(consumer(label), ORDERS)
            .await
            .map_err(error)?;
    let info = &feed.cached_info().config;
    let filters = [subject(label, false), subject(label, true)];
    if !info.filter_subject.is_empty()
        || info.filter_subjects.len() != 2
        || !filters.iter().all(|f| info.filter_subjects.contains(f))
    {
        return Err(other("host consumer has wrong filters"));
    }
    Ok(feed)
}

pub async fn run(cfg: &Config, cred: Option<Credential>, sys: &dyn System) -> Result<i32> {
    let label = &cfg.host;
    let host = matches_host(cfg, cred.as_ref());
    let c = connect_as(cfg, cred).await.map_err(other)?;
    let dir = cfg.data_dir()?;
    sys.mkdir(&dir).map_err(io_at(&dir))?;
    let lock = dir.join("host.lock");
    let _guard = sys.lock_exclusive(&lock).map_err(io_at(&lock))?;
    let store = Store {
        sys,
        path: &dir.join("host.json"),
    };
    let mut journal = store.load()?;
    let result = if host {
        serve(cfg, &c, &store, &mut journal).await
    } else {
        Err(other("host requires its LABEL-host NKey, no shared token"))
    };
    if let Err(e) = &result {
        let _ = report(&c, label, None, &journal, Some(&e.to_string())).await;
    }
    result
}

async fn serve(cfg: &Config, c: &Plain, store: &Store<'_>, journal: &mut Journal) -> Result<i32> {
    let label = &cfg.host;
    boundary(c).await?;
    let keys = cfg
        .host_keys
        .as_ref()
        .ok_or_else(|| other("missing local host_keys"))?;
    let feed = feed(c, label).await?;
    let mut orders = feed
        .stream()
        .max_messages_per_batch(1)
        .messages()
        .await
        .map_err(error)?;
    let mut watch = upgrade::watch_binary();
    let mut heartbeat = tokio::time::interval(Duration::from_secs(10));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut message: Option<async_nats::jetstream::Message> = None;
    loop {
        if message.is_some() {
            // Recheck the direct and reply routes after any reconnect.
            boundary(c).await?;
        }
        let mut current = status(store.sys)?;
        if let Some(action) = journal.observe(&current, chrono::Utc::now().timestamp()) {
            store.apply(journal, action)?;
            current = status(store.sys)?;
        }
        if let Some(m) = &message {
            // Bind a restart to the latest published PID. The helper checks
            // it again locally before signalling the daemon.
            report(c, label, Some(&current), journal, None).await?;
            match serde_json::from_slice::<SignedOrder>(&m.payload) {
                Ok(order) => {
                    if let Some(action) = journal.accept(
                        order,
                        label,
                        m.subject.as_str(),
                        keys,
                        &current,
                        chrono::Utc::now().timestamp(),
                    ) {
                        store.apply(journal, action)?;
                        current = status(store.sys)?;
                    }
                }
                Err(_) => journal.malformed(&m.payload),
            }
        }
        if !journal.dirty.is_empty() {
            store.save(journal)?;
            for id in &journal.dirty {
                put(
                    c,
                    &format!("{}.result.{id}", record(label)),
                    journal.report(id),
                )
                .await?;
            }
            journal.dirty.clear();
            store.save(journal)?;
        }
        report(c, label, Some(&current), journal, None).await?;
        if let Some(m) = message.take() {
            m.double_ack().await.map_err(error)?;
        }
        tokio::select! {
            _ = upgrade::fired(&mut watch), if journal.idle() && current.ready() => return Ok(upgrade::EXIT_RESTART),
            _ = heartbeat.tick() => {}
            next = orders.next() => {
                message = Some(next.ok_or_else(|| other("host feed ended"))?.map_err(error)?);
            }
        }
    }
}

#[cfg(all(test, feature = "integration-tests"))]
mod live;
#[cfg(test)]
mod tests;
