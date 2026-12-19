//! Usage probes and quota refusals run independently of each other and of seat turns.

use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hgl_ai_config::{Binding, Config, SeatConfig};
use hgl_ai_proto::{Family, QuotaRefusal, Runtime, Seat, UsageRecord};
use hgl_ai_usage::{
    ClaudeAccount, Sources, claude_account, collect_claude, collect_runtime, fingerprint,
};
use tokio::sync::{Notify, mpsc, watch};
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep_until};

use hgl_ai_config::login;

pub fn configured_sources(cfg: &Config) -> Sources {
    Sources::from_env().with_kimi(cfg.usage.kimi.clone())
}

pub struct FallbackAccounts<'a> {
    cfg: &'a Config,
    sources: &'a Sources,
    current: &'a Binding,
    current_source: Option<Sources>,
    current_account: Option<String>,
}

impl<'a> FallbackAccounts<'a> {
    pub async fn new(
        cfg: &'a Config,
        sources: &'a Sources,
        current: &'a Binding,
        mut later: impl Iterator<Item = &'a Binding>,
    ) -> Self {
        let current_source = login_source(cfg, sources, current);
        let compare_accounts = login::supported(current.runtime)
            && (current.profile.is_some()
                || later.any(|b| b.runtime == current.runtime && b.profile.is_some()));
        let current_account =
            if let Some(source) = current_source.as_ref().filter(|_| compare_accounts) {
                fingerprint(source, current.runtime).await.ok()
            } else {
                None
            };
        Self {
            cfg,
            sources,
            current,
            current_source,
            current_account,
        }
    }

    /// A fallback must have a usable login from a different account when necessary.
    pub async fn rejection(&self, next: &Binding) -> Option<&'static str> {
        // Two logins of one runtime: a fallback must reach a different account.
        let same_login_runtime =
            next.runtime == self.current.runtime && login::supported(next.runtime);
        if same_login_runtime
            && login_profile(self.cfg, self.current)
            && self.current_source.is_none()
            && login_source(self.cfg, self.sources, next).is_some()
        {
            return Some("refused login unavailable");
        }
        if login_profile(self.cfg, next) {
            match login_source(self.cfg, self.sources, next) {
                None => return Some("invalid login directory"),
                // Whatever the runtimes: a signed-out login cannot start the next turn,
                // and would hold the seat where quota failover cannot move it on.
                Some(source) if !source.credentials.present(next.runtime) => {
                    return Some("login not signed in");
                }
                Some(_) => {}
            }
        }
        if same_login_runtime
            && (next.profile.is_some() || self.current.profile.is_some())
            && self.current_source.is_some()
            && let Some(source) = login_source(self.cfg, self.sources, next)
        {
            let other = fingerprint(&source, next.runtime).await.ok();
            if self.current_account.is_none() || other.is_none() || other == self.current_account {
                return Some("same or unresolved account");
            }
        }
        None
    }
}

fn login_profile(cfg: &Config, binding: &Binding) -> bool {
    binding.profile.as_ref().is_some_and(|name| {
        cfg.profile
            .get(name)
            .is_some_and(|p| p.config_dir.is_some())
    })
}

fn login_source(cfg: &Config, sources: &Sources, binding: &Binding) -> Option<Sources> {
    match binding.profile.as_ref() {
        None => Some(sources.clone()),
        Some(name) => login::checked_dir(cfg, name)
            .ok()
            .map(|(runtime, dir)| sources.login(runtime, &dir)),
    }
}

pub struct RefusedTurn {
    pub seat: Seat,
    pub profile: Option<String>,
    pub family: Family,
    pub model: String,
    pub at: String,
    pub id: String,
}

pub type UsageQueues = BTreeMap<Runtime, RuntimeUsage>;

/// Each login profile's coalesced collector, by profile name (hgl-ai#2453).
type LoginCollections = Mutex<BTreeMap<String, Arc<CollectionRequests>>>;

#[derive(Clone)]
pub struct RuntimeUsage {
    collection: Arc<CollectionRequests>,
    logins: Arc<LoginCollections>,
    refusals: mpsc::UnboundedSender<RefusedTurn>,
}

impl RuntimeUsage {
    pub fn after_turn(&self, runtime: Runtime, refusal: Option<RefusedTurn>) {
        // The refusal worker probes a refused Claude login itself. A refused login
        // profile of another runtime wakes its own collector; the refusal is published
        // without waiting for that collection (protocol §10).
        let profile = refusal.as_ref().and_then(|r| r.profile.as_deref());
        match (&refusal, profile) {
            (None, _) => self.collection.request(CollectRequest::FinishedTurn),
            (Some(_), None) if runtime != Runtime::Claude => {
                self.collection.request(CollectRequest::FinishedTurn)
            }
            (Some(_), Some(name)) if runtime != Runtime::Claude => self.after_login_turn(name),
            _ => {}
        }
        if let Some(refusal) = refusal
            && self.refusals.send(refusal).is_err()
        {
            tracing::warn!(%runtime, "bridge quota-refusal worker stopped");
        }
    }

    /// A turn of login profile `profile` ended: collect that login soon, coalesced
    /// with other turns, so rotation limits do not wait for the periodic collection.
    pub fn after_login_turn(&self, profile: &str) {
        let requests = self
            .logins
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(profile)
            .cloned();
        if let Some(requests) = requests {
            requests.request(CollectRequest::FinishedTurn);
        }
    }
}

enum CollectRequest {
    FinishedTurn,
    Claude(Result<ClaudeAccount, String>),
}

#[derive(Default)]
struct CollectionRequests {
    pending: Mutex<Option<CollectRequest>>,
    wake: Notify,
}

impl CollectionRequests {
    fn request(&self, request: CollectRequest) {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        // Keep a resolved login for the coalesced probe when an ordinary turn also ends.
        if !matches!(
            (&*pending, &request),
            (
                Some(CollectRequest::Claude(Ok(_))),
                CollectRequest::FinishedTurn
            )
        ) {
            *pending = Some(request);
        }
        self.wake.notify_one();
    }

    async fn run<F: Future<Output = ()>>(
        &self,
        every: Duration,
        minimum: Duration,
        mut collect: impl FnMut(Option<CollectRequest>) -> F,
    ) {
        let every = every.max(minimum);
        let mut earliest = Instant::now();
        let mut periodic = earliest + every;
        loop {
            let after_turn = tokio::select! {
                _ = sleep_until(periodic) => false,
                _ = self.wake.notified() => {
                    sleep_until(earliest).await;
                    true
                }
            };
            let request = self
                .pending
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            // A timer can consume the pending turn request before its wakeup is read.
            if after_turn && request.is_none() {
                continue;
            }
            collect(request).await;
            let finished = Instant::now();
            earliest = finished + minimum;
            periodic = finished + every;
        }
    }
}

pub struct RefusalTasks {
    close: watch::Sender<bool>,
    tasks: JoinSet<()>,
}

pub struct UsageWorkers {
    queues: UsageQueues,
    collecting: BTreeSet<Runtime>,
    profiles: BTreeSet<String>,
    logins: Arc<LoginCollections>,
    refusals: RefusalTasks,
}

impl Default for UsageWorkers {
    fn default() -> Self {
        Self {
            queues: BTreeMap::new(),
            collecting: BTreeSet::new(),
            profiles: BTreeSet::new(),
            logins: Arc::default(),
            refusals: RefusalTasks {
                close: watch::channel(false).0,
                tasks: JoinSet::new(),
            },
        }
    }
}

impl UsageWorkers {
    pub fn queues(&self) -> Arc<UsageQueues> {
        Arc::new(self.queues.clone())
    }

    pub async fn drain(self) {
        self.refusals.drain().await;
    }
}

impl RefusalTasks {
    /// Called after the seats have finished, so the workers can drain all accepted events.
    pub async fn drain(mut self) {
        self.close.send_replace(true);
        while let Some(result) = self.tasks.join_next().await {
            if let Err(e) = result {
                tracing::warn!("bridge quota-refusal task failed: {e}");
            }
        }
    }
}

/// Host configuration and the sink for seat usage observations.
pub trait UsagePublisher: Send + Sync + 'static {
    type Error: std::fmt::Display;

    fn config(&self) -> &Config;
    fn usage_sources(&self) -> &Sources;
    fn usage_cadence(&self) -> (Duration, Duration);
    fn usage_put(
        &self,
        record: UsageRecord,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
    fn quota_refusal(
        &self,
        event: &QuotaRefusal,
        id: &str,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send;
}

pub struct UsageCollector<P>(Arc<P>);

impl<P: UsagePublisher> UsageCollector<P> {
    pub fn new(publisher: Arc<P>) -> Self {
        Self(publisher)
    }

    pub fn start_usage(
        &self,
        runtimes: impl IntoIterator<Item = Runtime>,
        collectors: &mut JoinSet<()>,
        shutdown: watch::Receiver<bool>,
    ) -> (Arc<UsageQueues>, RefusalTasks) {
        let mut workers = UsageWorkers::default();
        self.ensure_usage(&mut workers, runtimes, |_| true, collectors, shutdown);
        (Arc::new(workers.queues), workers.refusals)
    }

    pub fn ensure_seat_usage<'a>(
        &self,
        workers: &mut UsageWorkers,
        seats: impl Iterator<Item = &'a SeatConfig> + Clone,
        collectors: &mut JoinSet<()>,
        shutdown: watch::Receiver<bool>,
    ) {
        let bindings = seats
            .clone()
            .flat_map(|s| std::iter::once(&s.binding).chain(&s.fallback));
        // A runtime that takes login profiles collects its native login only when a
        // binding uses it; each profile's login has its own collector.
        let native: BTreeSet<Runtime> = bindings
            .clone()
            .filter(|b| b.profile.is_none() || !login::supported(b.runtime))
            .map(|b| b.runtime)
            .collect();
        let profiles = bindings
            .filter_map(|b| b.profile.clone())
            .filter(|name| workers.profiles.insert(name.clone()))
            .collect();
        self.start_login_usage(&workers.logins, profiles, collectors, shutdown.clone());
        self.ensure_usage(
            workers,
            seats.flat_map(SeatConfig::runtimes),
            |runtime| native.contains(&runtime),
            collectors,
            shutdown,
        );
    }

    fn ensure_usage(
        &self,
        workers: &mut UsageWorkers,
        runtimes: impl IntoIterator<Item = Runtime>,
        native: impl Fn(Runtime) -> bool,
        collectors: &mut JoinSet<()>,
        shutdown: watch::Receiver<bool>,
    ) {
        for runtime in runtimes {
            let channel = workers.queues.entry(runtime).or_insert_with(|| {
                let collection = Arc::new(CollectionRequests::default());
                let (tx, rx) = mpsc::unbounded_channel();
                workers
                    .refusals
                    .tasks
                    .spawn(Self(self.0.clone()).refusal_loop(
                        runtime,
                        rx,
                        collection.clone(),
                        workers.refusals.close.subscribe(),
                    ));
                RuntimeUsage {
                    collection,
                    logins: workers.logins.clone(),
                    refusals: tx,
                }
            });
            if native(runtime) && workers.collecting.insert(runtime) {
                let requests = channel.collection.clone();
                let collector = Self(self.0.clone());
                let mut shutdown = shutdown.clone();
                collectors.spawn(async move {
                    tokio::select! {
                        biased;
                        _ = down(&mut shutdown) => {}
                        _ = collector.collect_loop(runtime, &requests) => {}
                    }
                });
            }
        }
    }

    fn start_login_usage(
        &self,
        logins: &LoginCollections,
        names: BTreeSet<String>,
        collectors: &mut JoinSet<()>,
        shutdown: watch::Receiver<bool>,
    ) {
        for name in names {
            if self
                .0
                .config()
                .profile
                .get(&name)
                .is_none_or(|p| p.config_dir.is_none())
            {
                continue;
            }
            let requests = Arc::new(CollectionRequests::default());
            logins
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(name.clone(), requests.clone());
            let collector = Self(self.0.clone());
            let mut shutdown = shutdown.clone();
            collectors.spawn(async move {
                tokio::select! {
                    biased;
                    _ = down(&mut shutdown) => {}
                    _ = collector.login_loop(&name, &requests) => {}
                }
            });
        }
    }

    /// One login profile's collector: periodic, and soon after each of its turns.
    async fn login_loop(&self, name: &str, requests: &CollectionRequests) {
        let collect = |_| async move {
            let cfg = self.0.config();
            let Ok((runtime, path)) = login::checked_dir(cfg, name) else {
                return;
            };
            let source = self.0.usage_sources().login(runtime, &path);
            match collect_runtime(&source, runtime, &cfg.host).await {
                Ok(mut record) => {
                    record.profile = Some(name.to_string());
                    if let Err(e) = self.0.usage_put(record).await {
                        tracing::warn!("publishing login usage: {e}");
                    }
                }
                Err(e) => tracing::debug!(profile = name, "collecting login usage: {e}"),
            }
        };
        let (every, minimum) = self.0.usage_cadence();
        requests.run(every, minimum, collect).await;
    }

    async fn collect_loop(&self, runtime: Runtime, requests: &CollectionRequests) {
        let sources = self.0.usage_sources();
        let collect = |request| async move {
            let observed = match request {
                Some(CollectRequest::Claude(Ok(login))) => {
                    collect_claude(sources, &self.0.config().host, login).await
                }
                Some(CollectRequest::Claude(Err(e))) => Err(e),
                _ => collect_runtime(sources, runtime, &self.0.config().host).await,
            };
            match observed {
                Ok(record) => {
                    if let Err(e) = self.0.usage_put(record).await {
                        tracing::warn!(%runtime, "publishing a usage observation: {e}");
                    }
                }
                Err(why) if why == "not signed in" => {
                    tracing::info!(%runtime, "skipping usage collection: not signed in")
                }
                Err(why) => tracing::debug!(%runtime, "skipping usage collection: {why}"),
            }
        };
        let (every, minimum) = self.0.usage_cadence();
        requests.run(every, minimum, collect).await;
    }

    async fn refusal_loop(
        self,
        runtime: Runtime,
        mut turns: mpsc::UnboundedReceiver<RefusedTurn>,
        collection: Arc<CollectionRequests>,
        mut closed: watch::Receiver<bool>,
    ) {
        loop {
            let turn = tokio::select! {
                biased;
                _ = down(&mut closed), if !turns.is_closed() => {
                    turns.close();
                    continue;
                }
                turn = turns.recv() => turn,
            };
            let Some(turn) = turn else { return };
            let source = self.0.usage_sources();
            let login_source = match &turn.profile {
                Some(name) => match login::checked_dir(self.0.config(), name) {
                    Ok((login_runtime, dir)) if login_runtime == runtime => {
                        Some(source.login(runtime, &dir))
                    }
                    Ok((login_runtime, _)) => {
                        tracing::warn!(%runtime, seat = %turn.seat, "refusal login is a {login_runtime} profile");
                        continue;
                    }
                    Err(e) => {
                        tracing::warn!(%runtime, seat = %turn.seat, "refusal login unavailable: {e}");
                        continue;
                    }
                },
                None => None,
            };
            let source = login_source.as_ref().unwrap_or(source);
            let account = if runtime == Runtime::Claude {
                let login = claude_account(source).await;
                let account = login
                    .as_ref()
                    .map(|login| login.account.clone())
                    .map_err(Clone::clone);
                if turn.profile.is_none() {
                    collection.request(CollectRequest::Claude(login));
                } else if let Ok(login) = login {
                    match collect_claude(source, &self.0.config().host, login).await {
                        Ok(mut record) => {
                            record.profile = turn.profile.clone();
                            if let Err(e) = self.0.usage_put(record).await {
                                tracing::warn!("publishing login usage: {e}");
                            }
                        }
                        Err(e) => tracing::debug!("collecting login usage: {e}"),
                    }
                }
                account
            } else {
                // A refused login profile's usage comes from its own collector, which
                // `after_turn` woke; the refusal does not wait for it.
                fingerprint(source, runtime).await
            };
            match account {
                Ok(account) => self.publish_refusal(runtime, turn, account).await,
                Err(e) => {
                    tracing::warn!(%runtime, seat = %turn.seat, "resolving the account of a quota refusal: {e}")
                }
            }
        }
    }

    async fn publish_refusal(&self, runtime: Runtime, turn: RefusedTurn, account: String) {
        let event = QuotaRefusal {
            profile: turn.profile.clone(),
            runtime,
            account,
            host: self.0.config().host.clone(),
            seat: turn.seat,
            family: turn.family,
            model: turn.model,
            at: turn.at,
        };
        if let Err(e) = self.0.quota_refusal(&event, &turn.id).await {
            tracing::warn!(%runtime, seat = %event.seat, "publishing a quota refusal: {e}");
        }
    }
}

async fn down(shutdown: &mut watch::Receiver<bool>) {
    let _ = shutdown.wait_for(|d| *d).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::oneshot;

    #[tokio::test(start_paused = true)]
    async fn a_burst_of_turns_coalesces_and_collection_moves_the_periodic_deadline() {
        let requests = Arc::new(CollectionRequests::default());
        let (started, mut probes) = mpsc::unbounded_channel();
        let periodic = Duration::from_secs(15 * 60);
        let minimum = Duration::from_secs(60);
        let worker = tokio::spawn({
            let requests = requests.clone();
            async move {
                requests
                    .run(periodic, minimum, |_| async {
                        let (release, end) = oneshot::channel();
                        started.send((Instant::now(), release)).unwrap();
                        end.await.unwrap();
                    })
                    .await
            }
        });
        let start = Instant::now();
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(10 * 60)).await;
        requests.request(CollectRequest::FinishedTurn);
        let (first, release) = probes.recv().await.unwrap();
        assert_eq!(first - start, Duration::from_secs(10 * 60));

        for _ in 0..16 {
            requests.request(CollectRequest::FinishedTurn);
        }
        tokio::time::advance(Duration::from_secs(30)).await;
        let first_ended = Instant::now();
        release.send(()).unwrap();
        tokio::task::yield_now().await;
        for _ in 0..16 {
            requests.request(CollectRequest::FinishedTurn);
        }
        let (second, release) = probes.recv().await.unwrap();
        assert_eq!(second - first_ended, minimum);
        release.send(()).unwrap();

        let (third, _release) = probes.recv().await.unwrap();
        assert_eq!(
            third - second,
            periodic,
            "the next probe is the reset timer"
        );
        worker.abort();
    }
}
