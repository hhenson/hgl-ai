//! The precheck service uses the bridge's lease and usage accounting with a scoped mailbox.

pub mod model;

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_config::{Config, Resolved};
use hgl_ai_proto::{
    Seat,
    precheck::{ModelStatus, REQUEST_TIMEOUT, RunId, RunReply, RunRequest},
    utc_now_stamp,
};
use hgl_ai_tree::{Git, Trees, stale::Unknown};
use std::sync::Arc;
use tokio::{sync::watch, task::JoinSet, time::Instant};

use hgl_ai_bridge::{Bridge, BridgeError, Options, Result, Statvfs, down, proc::Limits};
use hgl_ai_seats::usage::{RefusedTurn, UsageQueues};

use crate::{Deps, Service};

const POLL: Duration = Duration::from_secs(1);

pub async fn serve(
    cfg: Config,
    host: Bus,
    mailbox: Bus,
    mut shutdown: watch::Receiver<bool>,
) -> Result<()> {
    let models: BTreeMap<_, _> = cfg
        .precheck
        .models
        .iter()
        .map(|name| Ok((name.clone(), cfg.precheck_binding(name)?)))
        .collect::<Result<_>>()?;
    let seat = Seat::precheck();
    let opts = Options::from_config(&cfg);
    let trees = Trees::new(&cfg, Git::default()).map_err(|e| BridgeError::Tree(Box::new(e)))?;
    let roles = Service::new(
        trees,
        Deps {
            closed: Arc::new(Unknown),
            title: Arc::new(|_: &str, _: u64| Err("precheck does not read GitHub".into())),
            pulls: Arc::new(hgl_ai_tree::stale::Unknown),
            ready: Arc::new(hgl_ai_tree::stale::Unknown),
            pr: Arc::new(Unknown),
        },
    );
    let bridge = Bridge::new(cfg, host, roles, Arc::new(Statvfs), opts);
    let (timing, mut lease) = bridge.acquire_worker_lease(&seat).await?;

    let (stop_usage, stopped) = watch::channel(false);
    let mut collectors = JoinSet::new();
    let (usage, refusals) = bridge.start_usage(
        models.values().map(|model| model.runtime),
        &mut collectors,
        stopped,
    );
    let result = {
        let worker = Worker {
            bridge: &bridge,
            mailbox: &mailbox,
            models,
            usage: &usage,
        };
        let (cancel, cancelled) = watch::channel(false);
        let work = worker.run(cancelled);
        tokio::pin!(work);
        let reason = tokio::select! {
            _ = down(&mut shutdown) => Ok(()),
            r = async {
                let mut refreshed = Instant::now();
                loop {
                    tokio::time::sleep(timing.every).await;
                    let result = tokio::time::timeout(timing.every, lease.refresh()).await;
                    if matches!(result, Ok(Ok(()))) {
                        refreshed = Instant::now();
                    } else if matches!(result, Ok(Err(BusError::LeaseLost { .. })))
                        || refreshed.elapsed() >= timing.deadline
                    {
                        return Err(BridgeError::Invalid("precheck seat lease lost".into()));
                    }
                }
            } => r,
            () = &mut work => unreachable!("only this service stops the worker"),
        };
        cancel.send_replace(true);
        work.await;
        reason
    };
    if lease.release().await.is_err() {
        tracing::warn!("precheck seat lease release failed");
    }
    stop_usage.send_replace(true);
    while collectors.join_next().await.is_some() {}
    refusals.drain().await;
    result
}

struct Worker<'a> {
    bridge: &'a Bridge<Bus>,
    mailbox: &'a Bus,
    models: BTreeMap<Seat, Resolved>,
    usage: &'a UsageQueues,
}

impl Worker<'_> {
    async fn run(&self, mut stop: watch::Receiver<bool>) {
        let mut handled = BTreeSet::new();
        loop {
            let wait = match self.pass(&mut handled, &stop).await {
                Ok(()) => POLL,
                Err(_) => {
                    tracing::warn!("precheck mailbox operation failed");
                    self.bridge.options().hub_retry
                }
            };
            tokio::select! {
                _ = down(&mut stop) => return,
                _ = tokio::time::sleep(wait) => {}
            }
        }
    }

    async fn pass(
        &self,
        handled: &mut BTreeSet<RunId>,
        stop: &watch::Receiver<bool>,
    ) -> Result<()> {
        let pending: BTreeSet<_> = self
            .mailbox
            .precheck_requests()
            .await?
            .into_iter()
            .filter(|id| self.models.contains_key(&id.binding))
            .collect();
        handled.retain(|id| pending.contains(id));
        for id in &pending {
            if *stop.borrow() {
                break;
            }
            if !handled.contains(id) {
                serve_request(
                    self.mailbox,
                    id,
                    stop.clone(),
                    |request, time, stop| async move { self.ask(&request, time, stop).await },
                )
                .await?;
                handled.insert(id.clone());
            }
        }
        Ok(())
    }

    async fn ask(
        &self,
        request: &RunRequest,
        timeout: Duration,
        stop: watch::Receiver<bool>,
    ) -> RunReply {
        let binding = &self.models[&request.id.binding];
        if request.model != binding.into() {
            return RunReply::unavailable(ModelStatus::Failed);
        }
        let Some(bin) = self.bridge.options().bins.get(&binding.runtime) else {
            return RunReply::unavailable(ModelStatus::Failed);
        };
        let seat = Seat::precheck();
        let marker = self.bridge.next_turn_id(&seat);
        let run = model::run(
            bin,
            binding,
            &request.prompt,
            Limits {
                deadline: tokio::time::Instant::now() + timeout,
                mem_bytes: self
                    .bridge
                    .config()
                    .limits
                    .memcap_gb
                    .saturating_mul(1 << 30),
                cpus: self.bridge.config().limits.turn_cpus,
                kill_grace: self.bridge.options().kill_grace,
                max_line: 0,
                method: self.bridge.options().cap_method,
            },
            stop,
            &marker,
            model::Login::Saved,
        )
        .await;
        if run.started
            && let Some(usage) = self.usage.get(&binding.runtime)
        {
            usage.after_turn(
                binding.runtime,
                run.quota.then(|| RefusedTurn {
                    profile: None,
                    seat,
                    family: binding.family,
                    model: binding.model.clone(),
                    at: utc_now_stamp(),
                    id: marker,
                }),
            );
        }
        run.reply
    }
}

async fn serve_request<F>(
    bus: &Bus,
    id: &RunId,
    mut stop: watch::Receiver<bool>,
    ask: impl FnOnce(RunRequest, Duration, watch::Receiver<bool>) -> F,
) -> Result<()>
where
    F: Future<Output = RunReply>,
{
    let queued = match bus.precheck_request_get(id).await {
        Ok(Some(queued)) => queued,
        Ok(None) | Err(BusError::Undecodable { .. }) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    let remaining = REQUEST_TIMEOUT.saturating_sub(
        (chrono::Utc::now() - queued.created)
            .to_std()
            .unwrap_or_default(),
    );
    let deadline = Instant::now() + remaining;
    if remaining.is_zero() || *stop.borrow() || !bus.precheck_claim(id).await? {
        return Ok(());
    }
    let remaining = deadline.saturating_duration_since(Instant::now());
    let reply = if remaining.is_zero() || *stop.borrow() {
        RunReply::unavailable(ModelStatus::TimedOut)
    } else {
        ask(queued.request, remaining, stop.clone()).await
    };
    // Retry an uncertain write with the same result. A second publish cannot replace it.
    loop {
        let result = bus.precheck_reply_create(id, &reply).await;
        match result {
            Ok(_) => return Ok(()),
            Err(error) if *stop.borrow() || Instant::now() >= deadline => return Err(error.into()),
            Err(_) => tokio::select! {
                _ = down(&mut stop) => {}
                _ = tokio::time::sleep_until(deadline.min(Instant::now() + POLL)) => {}
            },
        }
    }
}
