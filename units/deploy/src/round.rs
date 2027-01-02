//! Recovery follows the helper's journal, never the exit code of a switch.
use super::*;
use agent::{Daemon, Status};
use futures::StreamExt;
use hgl_ai_kit::service::{BUILD_COMMIT, started_at, tell_ready};
use limits::Live;
use local::{Helper, Image, Inspection, Report, Settled};
use marker::{Marker, OWN};
use proof::{Flight, Proof};
use takeover::{Answer, Takeover};

use std::time::Duration;

async fn wait_for_evidence<T, F: Future<Output = Option<T>>>(
    budget: Duration,
    every: Duration,
    mut observe: impl FnMut() -> F,
) -> Option<T> {
    let mut retry = tokio::time::interval(every);
    retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    tokio::time::timeout(budget, async {
        loop {
            retry.tick().await;
            if let Some(result) = observe().await {
                return result;
            }
        }
    })
    .await
    .ok()
}

const ENDED: &str = "the order was ended";
const CUT_OFF: &str = "interrupted install";
/// No setting: what the hub takes in one document, less room for what an order adds.
pub(crate) const ADMIT_LIMIT: usize = 1024 * 1024 - 16384;

/// What the process to verify does, once the old one was asked to hand over.
enum Look {
    Serves,
    /// It is not up yet, or stands by.
    Waits,
    /// With the reason, where it is not simply unhealthy.
    Failed(Option<String>),
}

pub struct Store<'a> {
    hub: &'a dyn Hub,
    name: String,
    revision: Revision,
    host: Host,
    /// No wait ran since the last save, which was then.
    saved: bool,
    saved_at: hgl_ai_kit::Time,
    /// The last save failed, which ends the pass.
    lost: bool,
    live: Live,
}
impl<'h> Store<'h> {
    pub async fn load(hub: &'h dyn Hub, label: &str) -> Result<Self> {
        let name = host_key(label);
        let doc = hub.doc_get(&name).await?.context("missing host report")?;
        Ok(Self {
            hub,
            name,
            revision: doc.revision,
            host: serde_json::from_value(doc.value)?,
            saved: false,
            saved_at: hub.clock().now(),
            lost: false,
            live: Live::default(),
        })
    }
    /// Work on this host's order, or else on its restarts. A broken unit
    /// ends all work on the order, so it holds no restart back: a reboot
    /// leaves the order and the stop as they are. Returns the reboot helper,
    /// once the report says that it runs.
    pub async fn turn<'l>(
        &mut self,
        p: &Plan,
        options: &Options,
        schemas: &Schemas,
        units: impl FnOnce(&str) -> Option<&'l dyn Helper>,
    ) -> Result<Option<PathBuf>> {
        if let Some((f, _)) = p.order_of(&options.host) {
            let unit = &f.op().unit;
            let Some(local) = units(unit) else {
                // Its order can have ended before the settings lost the unit.
                let record = self.host.units.get(unit);
                let over = record.is_some_and(|r| r.completed.as_deref() == Some(f.id()));
                ensure!(
                    over,
                    "unknown unit {unit}: the settings lost it while order {} is under way, \
                     so put it back until that has ended",
                    f.id()
                );
                return Ok(None);
            };
            self.apply(p, options, schemas, local).await?;
            if self.host.units[unit].state != State::Broken {
                return Ok(None);
            }
        } else {
            self.refresh(options).await?;
        }
        let reboot = restart::step(self.hub, &mut self.host, p, options).await?;
        self.save().await?;
        Ok(reboot)
    }
    pub async fn apply(
        &mut self,
        p: &Plan,
        options: &Options,
        schemas: &Schemas,
        local: &dyn Helper,
    ) -> Result<()> {
        let mine = p.order_of(&options.host);
        let other = || p.flight.as_ref().map(|f| (f, false));
        let (f, ended) = mine.or_else(other).context("missing order")?;
        ensure!(
            options.host == f.op().host && self.name == host_key(&options.host),
            "wrong order subject"
        );
        // The report can be as old as the wait for this pass.
        self.saved = false;
        self.refresh(options).await?;
        let unit = &f.op().unit;
        let record = self.host.units.remove(unit).context("missing unit")?;
        let hub = self.hub;
        let mut d = Deployer {
            store: self,
            record,
            local,
            marker: options
                .agent
                .as_ref()
                .filter(|_| *unit == OWN)
                .map(|agent| Marker::beside(&agent.lock)),
            flight: f,
            ended,
            plan: p,
            authorised_until: None,
            answer: None,
            failed_handoff: Default::default(),
            drained: false,
            proof: Proof {
                hub,
                schemas,
                repo: &options.repo,
                files: options.files(),
            },
        };
        let revision = d.store.revision;
        let result = d.recover(&options.keys).await;
        let record = d.record;
        self.host.units.insert(unit.clone(), record);
        result?;
        // Even an already completed or still reserved order is a live round.
        if self.revision == revision {
            self.save().await?;
        }
        Ok(())
    }
    // Save at once: what follows can fail, and a bad file can come next.
    async fn refresh(&mut self, options: &Options) -> Result<()> {
        let changed = take_limits(self.hub, &mut self.host, options, &self.live).await;
        if changed {
            self.save().await?;
        }
        Ok(())
    }
    /// Look at the observed units with the effective limits. No save comes
    /// between the two, as it would give the last look a new time.
    async fn observe(
        &mut self,
        options: &Options,
        look: impl AsyncFnOnce(limits::Limits) -> Map<String, Observed>,
    ) -> Result<()> {
        let changed = take_limits(self.hub, &mut self.host, options, &self.live).await;
        self.host.observed = look(self.host.limits.values).await;
        if changed {
            self.save().await?;
        }
        Ok(())
    }
    async fn save(&mut self) -> Result<()> {
        self.host.updated_at = stamp(self.hub);
        for record in self.host.units.values_mut() {
            record.last_round.clone_from(&self.host.updated_at);
        }
        self.host.active = self
            .host
            .units
            .values()
            .flat_map(|r| {
                r.journal
                    .active()
                    .map(|id| (id.to_owned(), r.journal.report(id).state.clone()))
            })
            .collect();
        self.lost = true;
        self.revision = put(self.hub, &self.name, json!(self.host), self.revision).await?;
        self.lost = false;
        self.saved = true;
        self.saved_at = self.hub.clock().now();
        Ok(())
    }
}

/// Refresh the effective limits in this process. True means
/// that the report no longer shows them.
async fn take_limits(h: &dyn Hub, host: &mut Host, options: &Options, live: &Live) -> bool {
    let changed = host
        .limits
        .refresh(options.file.as_deref(), h.doc_get(RULES).await);
    let values = host.limits.values;
    live.set(values);
    for local in options.agent.iter().flat_map(|agent| agent.units.values()) {
        local.live.set(values);
    }
    changed
}

fn report_body(host: &mut Host, commit: Option<&str>, started: &str, boot: &restart::Boot) {
    host.running_version = env!("CARGO_PKG_VERSION").into();
    host.running_commit = commit
        .filter(|s| hgl_ai_kit::hub::is_head(&s.to_ascii_lowercase()))
        .map(str::to_ascii_lowercase);
    host.started_at = started.into();
    host.pid = std::process::id();
    // Only v2 set it. Nothing here would ever clear it, and it stops each roll of the host.
    host.blocked = None;
    // Together: the ID of an earlier boot must not stay.
    host.boot.clone_from(&boot.at);
    host.boot_id.clone_from(&boot.id);
}

// A v2 report may already contain history but no artifact identity. Recover
// that identity only from a completed local transaction matching the report.
fn bootstrap(record: &mut Record, inspection: Inspection) -> Result<()> {
    let Inspection::Complete {
        installed,
        previous,
    } = inspection
    else {
        bail!("incomplete install")
    };
    ensure!(
        record
            .installed
            .as_ref()
            .is_none_or(|v| *v == installed.version),
        "installed version differs from host report"
    );
    record.installed = Some(installed.version);
    record.build = installed.build;
    record.prior = previous.as_ref().map(|image| image.version.clone());
    record.prior_build = previous.map(|image| image.build);
    Ok(())
}

impl Host {
    /// At the agent's start: the units of its settings, each with whether it is a
    /// service. One without a version gets it from its helper.
    pub async fn take_units(
        &mut self,
        units: &Map<&str, (bool, &dyn Helper)>,
        label: &str,
        p: &Plan,
    ) -> Result<()> {
        self.forget_left(|unit| units.contains_key(unit), label, p);
        self.services.clear();
        for (unit, (service, local)) in units {
            if *service {
                self.services.insert((*unit).into());
            }
            let r = self.units.entry((*unit).into()).or_default();
            if r.build.is_empty() && r.at_rest() {
                bootstrap(r, local.inspect().await?)
                    .with_context(|| format!("cannot bootstrap {unit}"))?;
            }
        }
        Ok(())
    }

    /// No order for deploy itself is open. A `broken` one is.
    fn own_is_idle(&self) -> bool {
        let own = self.units.get(OWN);
        own.is_none_or(|r| r.state == State::Idle)
    }

    /// A unit that the settings no longer hold loses its version, as another can be
    /// installed before it comes back. Its journal and what failed stay. So does all of
    /// it while the service still has to read how its last order ended.
    fn forget_left(&mut self, held: impl Fn(&str) -> bool, label: &str, p: &Plan) {
        let order = p.order_of(label).map(|(f, _)| f.id());
        for (unit, r) in &mut self.units {
            let unread = order.is_some() && r.completed.as_deref() == order;
            if held(unit) || !r.at_rest() || r.left() || unread {
                continue;
            }
            tracing::info!(%unit, "not in the settings: its installed version is forgotten");
            r.installed = None;
            r.build.clear();
            r.prior = None;
            r.prior_build = None;
            r.without.clear();
            r.prior_without.clear();
        }
    }
}

pub async fn serve(h: Arc<dyn Hub>, options: &Options, boot: &restart::Boot) -> Result<()> {
    let began = tokio::time::Instant::now();
    ensure!(h.identity() == "deploy", "requires deploy identity");
    let cfg = options
        .agent
        .as_ref()
        .context("missing agent configuration")?;
    let _reservation = reserve_handover(&cfg.lock)?;
    let schemas = Schemas::built()?;
    let name = host_key(&options.host);
    let (mut host, revision) = match h.doc_get(&name).await? {
        Some(d) => (serde_json::from_value::<Host>(d.value)?, d.revision),
        None => (Host::default(), Revision(0)),
    };
    report_body(&mut host, BUILD_COMMIT, started_at(), boot);
    host.platform = cfg.platform.clone();
    let (plan, _) = Plan::load_agent(h.as_ref(), &options.host).await?;
    // Before the first call of a helper. The save below stores them.
    let live = Live::default();
    take_limits(h.as_ref(), &mut host, options, &live).await;
    let units = cfg.units.iter();
    let units = units.map(|(unit, l)| (unit.as_str(), (l.service, l as &dyn Helper)));
    host.take_units(&units.collect(), &options.host, &plan)
        .await?;
    // Before the first save: another program can have come while no agent ran, and a unit
    // that left `units` above can be observed from now on.
    let mut observer = Observer::default();
    let most = observe::first_look(began, &host.limits);
    host.observed = observer.look(cfg, &plan, &schemas, most).await;
    // An older agent leaves the marker, and a crash of this one must not go by it.
    let marker = Marker::beside(&cfg.lock);
    if host.own_is_idle() {
        marker.tidy();
    }
    host.prune(&plan)?;
    let mut store = Store {
        hub: h.as_ref(),
        name,
        revision,
        host,
        saved: false,
        saved_at: h.clock().now(),
        lost: false,
        live: live.clone(),
    };
    store.save().await?;
    let mut feed = h.doc_watch(SET).await?;
    let mut flights = h
        .doc_watch_all(&flight::host_prefix(&options.host)?)
        .await?;
    let mut rules = h.doc_watch(RULES).await?;
    let mut watch = upgrade::watch_binary(live);
    // The report is saved: only now is this agent ready for the service manager.
    let clock = h.clock();
    let mut ready = std::pin::pin!(tell_ready(clock.as_ref()));
    let mut told = false;
    // The same for the guard that runs this agent on a Mac.
    crate::mac::guard::tell_ready();
    loop {
        tokio::select! {
            // In this order: a turn can take longer than a start may.
            biased;
            ()=&mut ready,if !told=>{told=true;continue;}
            _=upgrade::fired(&mut watch)=>return Ok(()),
            next=feed.next()=>{next.context("set watch ended")??;}
            next=flights.next()=>{next.context("flight watch ended")??;}
            next=rules.next()=>{next.context("rules watch ended")??;}
        }
        let (p, _) = Plan::load_agent(h.as_ref(), &options.host).await?;
        if store.host.own_is_idle() && marker.there() {
            marker.tidy();
        }
        // Each turn without an order for this host saves the report.
        let held = |unit: &str| cfg.units.contains_key(unit);
        store.host.forget_left(held, &options.host, &p);
        let look = async |limits: limits::Limits| {
            let most = limits.command_health();
            observer.look(cfg, &p, &schemas, most).await
        };
        store.observe(options, look).await?;
        let turn = store.turn(&p, options, &schemas, |unit| {
            cfg.units.get(unit).map(|local| local as &dyn Helper)
        });
        if let Some(path) = turn.await? {
            local::reboot(&local::host(), &path, &store.host.limits).await?;
        }
    }
}

fn reserve_handover(path: &std::path::Path) -> Result<std::fs::File> {
    let f = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    f.try_lock()?;
    Ok(f)
}

struct Deployer<'a, 'h> {
    store: &'a mut Store<'h>,
    record: Record,
    local: &'a dyn Helper,
    /// For a roll of deploy itself.
    marker: Option<Marker>,
    flight: &'a Flight,
    /// The service ended it while this host was gone: give it up.
    ended: bool,
    plan: &'a Plan,
    /// When the look at the set that the hand-over rests on stops authorising a start.
    authorised_until: Option<hgl_ai_kit::Time>,
    /// The last answer of the process to verify, if it was healthy.
    answer: Option<Answer>,
    /// What another process of the unit answered of its last handoff in this pass.
    failed_handoff: std::sync::Mutex<Option<String>>,
    /// The old process was told to go in this pass.
    drained: bool,
    proof: Proof<'a>,
}

// A save changes neither the stage nor its start. It can fail as any other, so the
// pass can end at each one: `reconcile` then goes on from what the helper reports.
#[async_trait::async_trait]
impl Report for Deployer<'_, '_> {
    async fn before_wait(&mut self) -> Result<()> {
        if !self.store.saved {
            self.save().await?;
        }
        self.store.saved = false;
        Ok(())
    }
    async fn before_start(&mut self) -> Result<()> {
        // From before the save: all that follows must start within `authorisation_seconds`.
        let most = Duration::from_secs(self.store.host.limits.authorisation_seconds);
        self.authorised_until =
            Some(self.proof.hub.clock().now() + chrono::Duration::from_std(most)?);
        self.before_wait().await?;
        // The end of a flight changes no report, so only the set says so.
        // A failed read says nothing of the flight: look again at the next pass, with no
        // failure pin on the build.
        match self.ended_meanwhile().await {
            Ok(true) => Err(local::Withdrawn.into()),
            Ok(false) => Ok(()),
            Err(e) => {
                tracing::warn!(error = %e, "cannot read the set before the hand-over");
                Err(local::Deferred.into())
            }
        }
    }
    fn authority(&self) -> Result<local::Authority> {
        let until = self.authorised_until.context("no look at the set")?;
        Ok(local::Authority::new(until, self.proof.hub.clock()))
    }
    async fn while_waiting(&mut self) -> Result<()> {
        let every = Duration::from_secs(self.store.host.limits.fetch_save_seconds);
        if self.proof.hub.clock().now() - self.store.saved_at < chrono::Duration::from_std(every)? {
            return Ok(());
        }
        self.store.saved = false;
        self.before_wait().await
    }
}

impl Deployer<'_, '_> {
    fn now(&self) -> i64 {
        self.proof.hub.clock().now().timestamp_micros()
    }
    fn in_stage(&self) -> Duration {
        self.spent(self.record.since_us)
    }
    fn spent(&self, since_us: i64) -> Duration {
        let spent = self.now().saturating_sub(since_us).max(0);
        Duration::from_micros(spent as u64)
    }
    fn health_budget(&self) -> Duration {
        Duration::from_secs(self.store.host.limits.health_seconds)
    }
    /// For an inspection with its retries, and between two of them.
    fn inspect_wait(&self) -> (Duration, Duration) {
        let limits = self.store.host.limits.values;
        (
            Duration::from_secs(limits.inspect_seconds),
            Duration::from_secs(limits.inspect_every_seconds),
        )
    }
    /// Twice what one call of a helper can take. Nothing waits any longer for an install
    /// that is still under way then.
    fn install_limit(&self) -> Duration {
        self.store.host.limits.helper_wait() * 2
    }
    fn ask_wait(&self) -> Duration {
        self.store.host.limits.ask_wait()
    }
    /// The set now no longer has this flight under way on this host.
    async fn ended_meanwhile(&self) -> Result<bool> {
        let (live, _) = Plan::load_agent(self.proof.hub, &self.flight.op().host).await?;
        let live = live.order_of(&self.flight.op().host);
        Ok(!live.is_some_and(|(f, ended)| !ended && f.id() == self.flight.id()))
    }
    /// The least time for an agent to see its new program and end.
    fn own_end(&self) -> Duration {
        Duration::from_secs(self.store.host.limits.own_end_seconds)
    }
    async fn save(&mut self) -> Result<()> {
        let unit = &self.flight.op().unit;
        self.store
            .host
            .units
            .insert(unit.clone(), std::mem::take(&mut self.record));
        let result = self.store.save().await;
        self.record = self.store.host.units.remove(unit).unwrap();
        result
    }
    // Every unit's journal can make room, so the host needs this record too.
    fn make_room(&mut self) -> Result<()> {
        let unit = &self.flight.op().unit;
        let units = &mut self.store.host.units;
        units.insert(unit.clone(), std::mem::take(&mut self.record));
        let result = self.store.host.make_room();
        self.record = self.store.host.units.remove(unit).unwrap();
        result
    }
    async fn enter(&mut self, state: State) -> Result<()> {
        let now = self.now();
        if let Some(stage) = self.record.state.stage() {
            let elapsed = now.saturating_sub(self.record.since_us).max(0) as u64;
            self.record
                .seconds
                .insert(stage.into(), elapsed / 1_000_000);
        }
        self.record.since_us = now;
        self.record.state = state;
        self.record.takeover = None;
        self.record.unjudged &= state == State::Broken;
        self.record.order = (!self.record.at_rest()).then(|| self.flight.clone());
        self.save().await
    }

    fn change(&self) -> (Image, Image) {
        let op = self.flight.op();
        (
            Image {
                version: op.version.clone(),
                build: op.build.clone(),
            },
            Image {
                version: op.prior.clone(),
                build: self.flight.prior_build.clone(),
            },
        )
    }

    async fn verify(&self) -> Result<(Value, Option<String>)> {
        let f = self.flight;
        let op = f.op();
        let (mut p, _) = Plan::load_agent(self.proof.hub, &op.host).await?;
        ensure!(
            p.flight
                .as_ref()
                .is_some_and(|active| json!(active) == json!(f)),
            "lost reservation"
        );
        if let Some(id) = &f.request {
            let request = p.asks.get(id).context("lost request")?;
            ensure!(
                json!(self.plan.asks.get(id)) == json!(request),
                "changed request"
            );
        }
        ensure!(self.store.host.platform == f.platform, "wrong platform");
        self.proof
            .target_manifest(&p, &op.unit, &op.version, &f.platform)
            .await?;
        if f.force.is_none() {
            p.restore_attempts(self.proof.hub, self.proof.repo).await?;
            let rules = self.proof.schemas.order_rules(self.proof.hub).await?.value;
            service::allowed(op, &self.record, &rules, &stamp(self.proof.hub))?;
            let signed = f
                .request
                .as_ref()
                .and_then(|id| p.asks.get(id))
                .and_then(|r| r.signed.as_ref())
                .map(|s| &s.order.operation);
            if let Some(target) = signed {
                ensure!(target == op, "changed signed target");
            }
            let entry = p.candidate(&op.unit, signed)?;
            ensure!(
                entry.version == op.version
                    && entry.builds.get(&f.platform) == Some(&op.build)
                    && f.without.is_empty(),
                "changed target"
            );
            // Compare both the original reservation and the live set. Older
            // services stored other units and platforms with signed orders.
            for plan in [self.plan, &p] {
                let mut reserved = plan
                    .release
                    .units
                    .get(&op.unit)
                    .context("missing target")?
                    .clone();
                if signed.is_some() {
                    reserved.builds.retain(|key, _| key == &f.platform);
                    reserved.runs.retain(|key, _| key == &f.platform);
                }
                ensure!(entry == reserved, "release set changed");
            }
            // A second event for the same ID can change the evidence even
            // if the producer also updated its document to match.
            for id in entry.builds.values() {
                ensure!(
                    self.plan
                        .builds
                        .get(id)
                        .is_some_and(|b| b.evidence == p.builds[id].evidence),
                    "changed build {id}"
                );
            }
            for id in entry.runs.values() {
                ensure!(
                    self.plan.verdicts.get(id) == p.verdicts.get(id),
                    "changed verdict {id}"
                );
            }
            let mut checked = self.proof.check(&p, &op.unit, &entry).await?;
            ensure!(
                f.proof
                    .as_ref()
                    .is_none_or(|reserved| reserved == &checked.proof),
                "changed deployment proof"
            );
            let record = checked
                .records
                .remove(&f.platform)
                .context("missing target build")?;
            return Ok((record, Some(checked.proof)));
        }
        let build = self.proof.build(&p, op, &f.platform, &f.without).await?;
        if op.unit == "release"
            && let Some(ask) = f.request.as_ref().and_then(|id| p.asks.get(id))
        {
            self.proof.check_together(&ask.builds).await?;
        }
        Ok((build.record, None))
    }

    async fn recover(&mut self, keys: &proto::HostKeys) -> Result<()> {
        let f = self.flight;
        let op = f.op();
        let id = f.id();
        // What was decided stays, also for an order that this host does not accept: the
        // agent can have another pass before the service reads it.
        if self.record.completed.as_deref() == Some(id) {
            return Ok(());
        }
        // A restored set can name another order than the one that this unit is in the middle
        // of. The next round of the service puts that one first, see `Plan::take_lost`.
        if let Some(open) = &self.record.order {
            if open.id() != id {
                tracing::warn!(open = open.id(), named = id, "waits for its own order");
                return Ok(());
            }
            ensure!(open.op() == op, "different active order");
        }
        if self.record.state != State::Broken && self.record.cancelling.as_deref() == Some(id) {
            return self.cancelled().await;
        }
        if self.record.at_rest()
            && (self.ended || !self.record.journal.taken(id))
            && let Some(why) = self.superseded().await?
        {
            tracing::warn!(named = id, "does not begin the order: {why}");
            return Ok(());
        }
        if let Err(why) = f.signed.verify(&op.host, keys) {
            // Nothing of it is on this host, and it never will be. An error alone would
            // leave the order open, and it holds the rolls of all hosts.
            ensure!(self.untouched(), "{why}");
            return self.cancel(why, false).await;
        }
        ensure!(self.store.name == host_key(&op.host), "wrong host");
        if self.record.state == State::Broken {
            // An ended order is taken back, as it would have been before the unit broke.
            // Until the helper is gone, nothing that it leaves is accepted.
            if self.ended && self.record.unjudged {
                if !matches!(self.local.install_in_flight(), Ok(false)) {
                    return Ok(());
                }
                self.record.state = State::Installing;
                return self.reconcile(false).await;
            }
            return self.mend().await;
        }
        if self.record.pending.is_some() {
            return self.notify().await;
        }
        if self.record.state != State::Idle {
            // The report of an older agent has it only in the journal. That can have
            // dropped its entry while the unit was broken.
            let journal = &self.record.journal.results;
            let taken = journal.get(id).and_then(|o| o.operation.as_ref());
            ensure!(
                self.record.order.is_some() || taken == Some(op),
                "different active order"
            );
            return self.reconcile(false).await;
        }
        if self.ended {
            return self.cancel(ENDED, false).await;
        }
        if self.record.journal.taken(id) {
            bail!("repeated completed order");
        }
        self.record.prune(&op.unit, self.plan);
        self.make_room()?;
        if serde_json::to_vec(&self.store.host)?.len() + serde_json::to_vec(&self.record)?.len()
            > ADMIT_LIMIT
        {
            return self.halt(proto::DEPLOY_HISTORY_FULL).await;
        }
        let (main, base) = self.change();
        let known = self.record.build == base.build
            && self.record.installed.as_ref() == Some(&base.version);
        // An error of the helper here would end the agent, and its next start would come
        // to the same one.
        let Some(found) = self.inspect().await? else {
            return self
                .cancel("no install status before the install", true)
                .await;
        };
        let interrupted = match found {
            Inspection::Complete { installed, .. } if known && installed == base => false,
            Inspection::Incomplete { candidate, prior }
                if known && candidate == main && prior == base =>
            {
                true
            }
            _ => {
                self.record.installed = None;
                self.record.prior = None;
                self.record.prior_build = None;
                return self
                    .halt("unknown or ambiguous installed transaction")
                    .await;
            }
        };
        // Confirm delivery on req.deploy.roll under the signed envelope id.
        // The service and its agents share one identity and request consumer.
        let mut body = json!(op);
        body["signer"] = json!(f.signed.signer);
        body["signature"] = json!(f.signed.signature);
        self.before_wait().await?;
        let draft = Draft::new("req.deploy.roll", body).id(id);
        if let Err(e) = ask(self.proof.hub, self.ask_wait(), draft).await {
            // The hub gives a refusal again under this ID for a day, also one that only
            // came late. So the order ends here, and the unit gets another one.
            if e.is::<Refusal>() && !self.ended_meanwhile().await? {
                let why = format!("not confirmed: {e}");
                if interrupted {
                    // The switch is half done, so this is not the version before.
                    self.record.installed = None;
                    return self.halt(&format!("incomplete install, {why}")).await;
                }
                return self.cancel(&why, true).await;
            }
            return Err(e);
        }
        let status = Status {
            installed: base.version.clone(),
            previous: self.record.prior.clone(),
            daemon: None,
        };
        ensure!(
            self.record
                .journal
                .accept(f.signed.clone(), &op.host, keys, &status)
                .is_some(),
            "order refused"
        );
        self.record.status = Some(status);
        self.record.seconds.clear();
        self.record.repair = None;
        self.record.withdrawn = false;
        self.record.work = Some(main.version.clone());
        self.record.reason = None;
        self.record.install_failure = None;
        self.enter(State::Checking).await?;
        if interrupted {
            // The privileged journal survived a lost report. Only repair
            // the exact signed pair, never issue a new install over it.
            return self.reconcile(false).await;
        }
        let (build, staged) = match self.verify().await {
            Ok(v) => v,
            Err(e) => return self.cancel(&e.to_string(), passing(&e)).await,
        };
        let (local, hub) = (self.local, self.proof.hub);
        self.before_wait().await?;
        if let Err(e) = local.check(hub, &build, &main, &base, self).await {
            if self.store.lost {
                return Err(e);
            }
            return self.cancel(&local::check_refused(&e), passing(&e)).await;
        }
        self.record.switch_seq = Plan::load(self.proof.hub).await?.0.seq;
        self.enter(State::Installing).await?;
        // The ticket and intent can both outlive an earlier proof.
        match self.verify().await {
            // Orders saved before proof fingerprints still need a stable
            // selection over both sides of the helper call.
            Ok((_, live)) if live != staged => {
                return self.cancel("changed deployment proof", false).await;
            }
            Err(e) => return self.cancel(&e.to_string(), passing(&e)).await,
            Ok(_) => {}
        }
        self.before_wait().await?;
        if let Some(marker) = &self.marker
            && let Err(e) = marker.write(&main.stamp())
        {
            return self
                .cancel(&format!("cannot note the roll: {e}"), false)
                .await;
        }
        if let Err(error) = self.local.install().await {
            self.record.install_failure = local::switch_cause("install", &error);
        }
        self.reconcile(true).await
    }

    /// Why this unit does not begin the order now. A later one was taken since: the set was
    /// restored, and the next round of the service drops it. Or a report that could show a
    /// later one cannot be read: the next pass looks again.
    async fn superseded(&self) -> Result<Option<String>> {
        let later = || Ok(Some("a later one was taken since".into()));
        let id = self.flight.id();
        let sequence = crate::prune::sequence(id);
        let own = self.store.host.newest().max(self.record.newest());
        if sequence.is_some_and(|n| n < own) {
            return later();
        }
        // An ended one is only given up here, whatever the other hosts have had.
        if self.ended {
            return Ok(None);
        }
        if self.plan.old_flight.as_deref() == Some(id) {
            return later();
        }
        // An order from elsewhere has the place of the set's newest one. An older service
        // leaves none.
        let place = sequence.unwrap_or(self.plan.orders);
        let mut newest = own;
        for (name, host) in self.proof.hosts().await? {
            match host {
                Ok(host) => newest = newest.max(host.newest()),
                Err(e) => return Ok(Some(format!("cannot read the report of {name}: {e}"))),
            }
        }
        if place != 0 && place < newest {
            return later();
        }
        Ok(None)
    }

    /// The agent has done nothing for this order, and has nothing else under way.
    fn untouched(&self) -> bool {
        let r = &self.record;
        r.at_rest() && r.cancelling.is_none() && !r.journal.taken(self.flight.id())
    }

    /// Before an order for deploy itself ends. If the marker cannot go, the order stays
    /// open for the next round. An error here would end the agent, and with the marker
    /// there that alone puts the version before back.
    fn unmarked(&self) -> bool {
        let marker = self.marker.as_ref();
        let removed = marker.map_or(Ok(()), |m| self.local.unmark(m.path()));
        if let Err(e) = &removed {
            tracing::warn!(error = %e, "the order stays open: cannot remove the marker");
        }
        removed.is_ok()
    }

    // Nothing is installed. An interrupted order can be given again.
    async fn cancel(&mut self, why: &str, interrupted: bool) -> Result<()> {
        self.record.reason = Some(why.chars().take(200).collect());
        self.record.interrupted = interrupted.then(|| self.flight.id().into());
        self.cancelled().await
    }

    // What `cancel` decided stays, however many rounds the marker takes, and also if the
    // agent is killed at its removal: so the decision is saved first.
    async fn cancelled(&mut self) -> Result<()> {
        let id = Some(self.flight.id());
        if self.marker.is_some() && self.record.cancelling.as_deref() != id {
            self.record.cancelling = id.map(Into::into);
            self.save().await?;
        }
        if !self.unmarked() {
            return self.save().await;
        }
        self.cancelled_unmarked().await
    }

    async fn cancelled_unmarked(&mut self) -> Result<()> {
        self.record.cancelling = None;
        self.record.journal.finish("not installed");
        self.record.completed = Some(self.flight.id().into());
        self.record.work = None;
        self.enter(State::Idle).await
    }

    // The marker stays: what is installed can be a version that does not start.
    async fn halt(&mut self, why: &str) -> Result<()> {
        self.record.reason = Some(why.chars().take(200).collect());
        self.record.journal.finish("broken");
        self.enter(State::Broken).await
    }

    // The unit is broken, so an operator repairs it. Look at it for a request to end the
    // order, once, or at each round for an order that has ended. Nothing changes here
    // but the record.
    async fn mend(&mut self) -> Result<()> {
        let request = self.plan.end_of(self.flight.id()).map(String::from);
        let last = self.record.repair.as_ref();
        let answered = last.is_some_and(|r| r.request == request);
        if !self.ended && (request.is_none() || answered) {
            return Ok(());
        }
        let found = self.repaired().await?;
        // Before the answer is noted, as that is asked for once. So the ends below must not
        // try it again: a failure there would leave the unit broken with its answer spent.
        if found.is_ok() && !self.unmarked() {
            return self.save().await;
        }
        let refused = found.as_ref().err().cloned();
        self.record.repair = Some(end::Repair { request, refused });
        let Ok((installed, previous)) = found else {
            return self.save().await;
        };
        self.record.install_failure = None;
        let (main, _) = self.change();
        let main_in = installed == main;
        let fell_back = self.fell_back();
        self.note_images(installed, previous);
        // Why the build failed, and not what broke the roll-back.
        if main_in {
            self.record.reason = None;
        } else if let Some(why) = self.record.failed.get(&main.version).filter(|_| fell_back) {
            self.record.reason = Some(why.clone());
        }
        if main_in || fell_back {
            return self.finish_unmarked(!main_in).await;
        }
        self.record.reason.get_or_insert_with(|| ENDED.into());
        self.record.interrupted = None;
        self.cancelled_unmarked().await
    }

    /// What the helper found installed, one of the two builds of the order.
    fn note_images(&mut self, installed: Image, previous: Option<Image>) {
        if self.record.build != installed.build {
            let without = match installed == self.change().0 {
                true => self.flight.without.clone(),
                false => std::mem::take(&mut self.record.prior_without),
            };
            self.record.prior_without = std::mem::replace(&mut self.record.without, without);
        }
        self.record.installed = Some(installed.version);
        self.record.build = installed.build;
        self.record.prior = previous.as_ref().map(|image| image.version.clone());
        self.record.prior_build = previous.map(|image| image.build);
    }

    /// This order was rolled back as its build failed. The stages are those of the last
    /// order that the journal took, which can have dropped its outcome to make room.
    fn fell_back(&self) -> bool {
        let stage = |s: State| {
            self.record
                .seconds
                .contains_key(s.stage().unwrap_or_default())
        };
        !self.record.withdrawn
            && self.record.journal.taken(self.flight.id())
            && (stage(State::RollingBack) || stage(State::Restoring))
    }

    /// The image that a repair left, healthy, and the one before it. Or what is wrong.
    async fn repaired(&mut self) -> Result<Result<(Image, Option<Image>), String>> {
        let (main, base) = self.change();
        // The helper can still switch after a look that finds all well. No other install
        // starts while the unit is broken, so once this one is over it stays so.
        match self.local.install_in_flight() {
            Ok(false) => {}
            Ok(true) => return Ok(Err("the install is still under way".into())),
            Err(e) => {
                return Ok(Err(format!(
                    "cannot tell whether the install is still under way: {e}"
                )));
            }
        }
        let (installed, previous) = match self.inspect().await? {
            None => return Ok(Err("the helper gives no install status".into())),
            Some(Inspection::Incomplete { .. }) => {
                return Ok(Err("the install is not complete".into()));
            }
            Some(Inspection::Complete {
                installed,
                previous,
            }) => (installed, previous),
        };
        let stamp = installed.stamp();
        if installed != main && installed != base {
            return Ok(Err(format!(
                "{stamp} is installed, neither {} of the order nor {} before it",
                main.stamp(),
                base.stamp()
            )));
        }
        let service = self.store.host.services.contains(&self.flight.op().unit);
        if service && !self.alone(&installed) && self.started(self.plan, &installed).is_none() {
            return Ok(Err(format!(
                "{stamp} is installed, but did not start since the switch"
            )));
        }
        self.before_wait().await?;
        let healthy = self.healthy(&installed).await;
        if let Some(answer) = self.answer.take()
            && self.takes_over(Some(&answer))
            && answer.standby != Some(false)
        {
            return Ok(Err(format!(
                "{stamp} is installed, but has not taken over: {}",
                answer.says
            )));
        }
        Ok(match healthy {
            Some(true) => Ok((installed, previous)),
            _ => Err(format!("{stamp} is installed, but not healthy")),
        })
    }

    /// The process to ask runs a version that was put back.
    fn put_back(&self, image: &Image) -> bool {
        match self.record.state {
            State::Restoring => true,
            State::Broken => *image == self.change().1,
            _ => false,
        }
    }

    /// Of a version put back: its process runs alone, since before the roll or not.
    fn alone(&self, image: &Image) -> bool {
        self.record.alone.as_deref() == Some(self.flight.id()) && self.put_back(image)
    }

    // A dying probe can retain the lock. Retry observations only, sharing
    // one deadline across them, never the mutating command on a read error.
    async fn inspect(&mut self) -> Result<Option<Inspection>> {
        self.before_wait().await?;
        let (budget, every) = self.inspect_wait();
        let deadline = tokio::time::Instant::now() + budget;
        let found = wait_for_evidence(budget, every, || async {
            self.local.inspect_before(deadline).await.ok()
        });
        Ok(found.await)
    }

    async fn reconcile(&mut self, just_invoked: bool) -> Result<()> {
        let (main, base) = self.change();
        if self.record.state == State::Installing && self.local.install_in_flight()? {
            if self.in_stage() < self.install_limit() {
                if just_invoked && self.record.install_failure.is_some() {
                    return self.save().await;
                }
                return Ok(());
            }
            // Broken, the operator can end the order once the helper is done or gone.
            self.record.unjudged = true;
            return self.halt("the install does not end").await;
        }
        let reverting = matches!(self.record.state, State::RollingBack | State::Restoring);
        let Some(status) = self.inspect().await? else {
            self.record.installed = None;
            if matches!(self.record.state, State::Checking | State::Installing) {
                self.record.unjudged = true;
            }
            return self.halt("install status unavailable").await;
        };
        let install_failure = self.record.install_failure.take();
        match status {
            Inspection::Incomplete { candidate, prior } if candidate == main && prior == base => {
                self.record.installed = None;
                let installing = matches!(self.record.state, State::Checking | State::Installing);
                if installing && !just_invoked {
                    // A stop of the agent or a reboot cut the helper off, and nothing has
                    // judged the version. `restore` keeps to this also after a restart.
                    self.record.withdrawn = true;
                    self.record.reason = Some(CUT_OFF.into());
                    self.record.interrupted = Some(self.flight.id().into());
                } else {
                    self.record.reason = Some("incomplete transaction".into());
                }
            }
            Inspection::Complete {
                installed,
                previous,
            } if installed == main && previous.as_ref() == Some(&base) => {
                self.record.installed = Some(main.version.clone());
                if self.record.build != main.build {
                    self.record.prior = Some(base.version.clone());
                    self.record.prior_build = Some(base.build.clone());
                    self.record.prior_without =
                        std::mem::replace(&mut self.record.without, self.flight.without.clone());
                    self.record.build = main.build.clone();
                }
                // `ended` is from the start of the pass, and the operator can have ended the
                // flight since: ending it changes no report, so no save notices. Look at
                // the set again, saved just before, so that no hand-over follows an end.
                if !self.ended && !reverting && self.record.state != State::Verifying {
                    self.before_wait().await?;
                    self.ended = self.ended_meanwhile().await?;
                }
                if self.ended && !reverting && self.record.state != State::Verifying {
                    self.record.withdrawn = true;
                    self.record.reason = Some(ENDED.into());
                } else if !reverting {
                    if self.record.state != State::Verifying {
                        let local = self.local;
                        self.before_wait().await?;
                        if let Err(e) = local.hand_over(self).await {
                            if self.store.lost {
                                return Err(e);
                            }
                            // Suspended since the look at the set, and nothing started: look again.
                            if e.is::<local::Deferred>() {
                                return self.save().await;
                            }
                            // Ended while it waited, and nothing started: no failure.
                            if e.is::<local::Withdrawn>() {
                                self.ended = true;
                                self.record.withdrawn = true;
                                self.record.reason = Some(ENDED.into());
                                return self.restore(false).await;
                            }
                            self.record.reason = Some("incoming service failed".into());
                            return self.restore(false).await;
                        }
                        self.enter(State::Verifying).await?;
                    }
                    self.before_wait().await?;
                    match self.look(&main).await? {
                        // The proof of an agent is that it starts. This one ends once it
                        // sees the new file, and the new one goes on from here.
                        Look::Serves if self.marker.is_some() && !self.local.runs_here() => {
                            if self.in_stage() < self.health_budget().max(self.own_end()) {
                                return self.save().await;
                            }
                            self.record.reason = Some("the new agent did not start".into());
                        }
                        Look::Serves => {
                            // It came before a wait, and is not repeated after it.
                            if !self.drained && self.record.takeover.is_none() {
                                self.drain().await?;
                            }
                            return self.finish(false).await;
                        }
                        Look::Waits => return self.save().await,
                        Look::Failed(why) => {
                            let why = why.map(|why| takeover::reason("the new version", &why));
                            self.record.reason =
                                Some(why.unwrap_or_else(|| "daemon verification failed".into()));
                        }
                    }
                }
            }
            Inspection::Complete {
                installed,
                previous,
            } if reverting && installed == base && previous.as_ref() == Some(&main) => {
                return self.restore(true).await;
            }
            // The new agent did not start, and the service that reads the marker put this
            // version back.
            Inspection::Complete {
                installed,
                previous,
            } if self.marker.is_some()
                && self.record.state == State::Verifying
                && installed == base
                && previous.as_ref() == Some(&main) =>
            {
                self.record.reason = Some("the new agent did not start".into());
                self.mark_failed();
                return self.restore(true).await;
            }
            Inspection::Complete {
                installed,
                previous,
            } if matches!(self.record.state, State::Checking | State::Installing)
                && installed == base =>
            {
                // A look that failed before had left it unknown.
                if self.record.build == base.build {
                    self.record.installed = Some(base.version);
                } else {
                    self.note_images(installed, previous);
                }
                let reason = match install_failure {
                    Some(cause) => format!("install did not commit: {cause}"),
                    None if just_invoked => "install did not commit".into(),
                    None => "interrupted ticket".into(),
                };
                return self.cancel(&reason, !just_invoked).await;
            }
            _ => {
                self.record.installed = None;
                // Nothing to take back: an operator repairs it.
                self.record.unjudged = false;
                return self.halt("cannot identify installed transaction").await;
            }
        }
        self.restore(false).await
    }

    async fn restore(&mut self, already_restored: bool) -> Result<()> {
        let (main, base) = self.change();
        let mut rollback = Ok(());
        if !already_restored {
            if self.record.state != State::RollingBack {
                self.record.switch_seq = Plan::load(self.proof.hub).await?.0.seq;
                // One of an earlier roll-back can be in the future, if the clock was set back.
                self.record.works_us = None;
                // It stays failed where the roll-back breaks, too.
                if !self.record.withdrawn {
                    self.mark_failed();
                }
                self.enter(State::RollingBack).await?;
            }
            self.before_wait().await?;
            rollback = self.local.rollback().await;
        }
        let Some(Inspection::Complete {
            installed,
            previous,
        }) = self.inspect().await?
        else {
            self.record.installed = None;
            let reason = local::switch_reason("rollback", "rollback status failed", rollback);
            return self.halt(&reason).await;
        };
        if installed != base || previous.as_ref() != Some(&main) {
            let reason = local::switch_reason("rollback", "rollback failed", rollback);
            return self.halt(&reason).await;
        }
        if self.record.state != State::Restoring {
            if self.record.build != base.build {
                self.record.without = std::mem::take(&mut self.record.prior_without);
            }
            self.record.installed = Some(base.version);
            self.record.build = base.build;
            self.record.prior = Some(main.version);
            self.record.prior_build = Some(main.build);
            self.record.prior_without = self.flight.without.clone();
            self.before_wait().await?;
            // The helper can repeat this, so ask again in the next rounds.
            match self.local.settle(false).await {
                Ok(Settled::Done) => self.record.alone = None,
                Ok(Settled::Alone) => self.record.alone = Some(self.flight.id().into()),
                // As long as the work of that process takes. The limit below is for a helper
                // that fails, and begins again after this.
                Ok(Settled::Pending) => {
                    self.record.works_us = Some(self.now());
                    return self.save().await;
                }
                Err(e) => {
                    tracing::warn!(error = %e, "cannot restore the service");
                    let since = self.record.since_us.max(self.record.works_us.unwrap_or(0));
                    if self.spent(since) < self.health_budget() {
                        return self.save().await;
                    }
                    return self
                        .halt("cannot restore the service on the previous version")
                        .await;
                }
            }
            self.enter(State::Restoring).await?;
        }
        let (_, base) = self.change();
        self.before_wait().await?;
        match self.look(&base).await? {
            Look::Serves if self.record.withdrawn => {
                let cut_off = self.record.interrupted.as_deref() == Some(self.flight.id());
                match cut_off && !self.ended {
                    true => self.cancel(CUT_OFF, true).await,
                    false => self.cancel(ENDED, false).await,
                }
            }
            Look::Serves => self.finish(true).await,
            Look::Waits => self.save().await,
            Look::Failed(why) => {
                let why = why.map(|why| takeover::reason("the version put back", &why));
                let plain = "previous daemon not healthy after rollback";
                self.halt(why.as_deref().unwrap_or(plain)).await
            }
        }
    }

    /// The new process is healthy: the old one may go.
    async fn drain(&mut self) -> Result<Settled> {
        self.before_wait().await?;
        let status = self.record.status.as_ref();
        if let Some(daemon) = status.and_then(|s| s.daemon.as_ref()) {
            self.local.prove(daemon.pid).await?;
        }
        let settled = self.local.settle(true).await?;
        self.drained = true;
        Ok(settled)
    }

    /// What is left of the wait for a takeover. The version put back has no other to give way
    /// to, so it can also take over later.
    fn takeover_left(&self) -> Option<Duration> {
        let wait = self.record.takeover.as_ref()?;
        let verifying = self.record.state == State::Verifying;
        verifying.then(|| wait.left(self.now(), &self.store.host.limits))
    }

    /// The unit's roll is over only once its new process says that it took over: by its name,
    /// by what the process says, or as it was seen in this stage.
    fn takes_over(&self, answer: Option<&Answer>) -> bool {
        self.local.takes_over(&self.flight.op().unit)
            || self.record.takeover.is_some()
            || answer.is_some_and(|answer| answer.standby.is_some())
    }

    /// Ask for its health, and have the old process hand over if it stands by.
    async fn look(&mut self, image: &Image) -> Result<Look> {
        let mut healthy = self.healthy(image).await;
        let mut answer = self.answer.take();
        if !self.takes_over(answer.as_ref()) || (healthy != Some(true) && !self.waits()) {
            return Ok(match healthy {
                Some(true) => Look::Serves,
                Some(false) => Look::Failed(None),
                None => Look::Waits,
            });
        }
        let verifying = self.record.state == State::Verifying;
        if let Some(first) = answer.as_ref().filter(|_| !self.waits()) {
            // From here on only this process can prove it, and only after the switch. That of
            // a roll is still to come. That of a roll-back is over.
            let wait = Takeover::new(first, self.now());
            let took = first.standby == Some(false);
            if verifying {
                self.drain().await?;
            }
            self.record.takeover = Some(wait);
            if verifying {
                if !took {
                    return Ok(Look::Waits);
                }
                self.before_wait().await?;
                healthy = self.healthy(image).await;
                answer = self.answer.take();
            }
        }
        let (seen, limits) = (self.now(), self.store.host.limits.values);
        let late = self.takeover_left().is_some_and(|left| left.is_zero());
        let mut failed = self.failed_handoff.lock().unwrap().take();
        let Some(wait) = &self.record.takeover else {
            return Ok(Look::Waits);
        };
        let proved = answer.as_ref().is_some_and(|answer| {
            !answer.process.is_empty()
                && answer.process == wait.process
                && answer.standby == Some(false)
        });
        if healthy == Some(true) && proved && !late {
            if let Some(why) = failed {
                tracing::warn!(%why, "a handoff failed before the new process took over");
            }
            return Ok(Look::Serves);
        }
        let stands_by = answer
            .as_ref()
            .filter(|answer| answer.standby == Some(true));
        if let Some(answer) = stands_by.filter(|_| failed.is_none() && !late) {
            failed = self.hear_old(&answer.process).await;
        }
        let (asks, now) = (stands_by.is_some(), self.now());
        let wait = self.record.takeover.as_mut().expect("it waits");
        if let Err(why) = wait.look(answer.as_ref(), failed, [seen, now], &limits) {
            return Ok(Look::Failed(Some(why)));
        }
        // One that is asked already does nothing more. One whose handoff failed serves on
        // until it is asked again.
        if asks {
            self.before_wait().await?;
            if let Err(e) = self.local.ask_again().await {
                tracing::warn!(error = %e, "cannot ask the old process again to hand over");
            }
        }
        Ok(Look::Waits)
    }

    fn waits(&self) -> bool {
        self.record.takeover.is_some()
    }

    /// Why the last handoff failed, as the old process says. Either process can take a
    /// question, so a few are asked at once, until one that is not `new` answers. Where none
    /// does, the next pass asks again.
    async fn hear_old(&self, new: &str) -> Option<String> {
        let op = self.flight.op();
        let most = self.store.host.limits.values.ask_wait();
        let most = self.takeover_left().map_or(most, |left| most.min(left));
        let heard = tokio::time::timeout(most, async {
            for _ in 0..8 {
                let request = Draft::new(format!("req.{}.health", op.unit), json!({}));
                let answer = ask(self.proof.hub, most, request.host(&op.host)).await;
                let health = answer.ok()?;
                if health["id"].as_str().is_some_and(|id| id != new) {
                    return takeover::failed_handoff(&health);
                }
            }
            None
        });
        heard.await.ok().flatten()
    }

    // The start of the process to verify, not of the one it replaces.
    fn started<'p>(&self, p: &'p Plan, image: &Image) -> Option<&'p Value> {
        let op = self.flight.op();
        p.up.get(&op.host)?.get(&op.unit).filter(|u| {
            self.store.host.boot().has(u)
                && (self.runs(p, image, u)
                    // The version put back can be from before the stamp. It runs
                    // alone, and the one that failed was proved to have a stamp.
                    || (self.put_back(image) && u["running_commit"].is_null()))
                && u["seq"]
                    .as_u64()
                    .is_some_and(|seq| seq > self.record.switch_seq)
        })
    }

    /// By the commit in an `up` or a health answer. None there is no proof.
    fn runs(&self, p: &Plan, image: &Image, v: &Value) -> bool {
        let commit = &v["running_commit"];
        *commit == image.version
            // A stamp names the commit that was built, or the version.
            || *commit == p.head(&self.flight.op().unit, &image.version)
    }

    // A roll never passes after its deadline. A version already put back
    // has no other to give way to, so an agent that was away still asks.
    // Nor has a repaired one. The proof of an agent is that it starts, which
    // can be later than that, as on a host that was off.
    fn answer_budget(&self) -> Duration {
        let own = self.marker.is_some();
        let mut most = self.health_budget();
        if own {
            most = most.max(self.own_end());
        }
        let left = most.saturating_sub(self.in_stage());
        // A standby proved its health in time, and the old process serves meanwhile.
        let waits = self.record.takeover.is_some();
        if own || waits || matches!(self.record.state, State::Restoring | State::Broken) {
            let least = self.store.host.limits.health_restored_seconds;
            let budget = left.max(Duration::from_secs(least));
            return self.takeover_left().map_or(budget, |left| budget.min(left));
        }
        left
    }

    // Two processes run until the drain, and either can take the request.
    // Ask until the one that published this `up` answers. A process that
    // restarts meanwhile publishes another. One that was put back and runs alone is known
    // by the commit in its answer: its own `up` can be from before the roll, and that of
    // the failed one has taken its place in the set.
    async fn ask_started(&self, image: &Image, up: Option<&Value>) -> Option<(Value, Value)> {
        let op = self.flight.op();
        let h = self.proof.hub;
        let limits = self.store.host.limits.values;
        let budget = self.answer_budget();
        if budget.is_zero() {
            return None;
        }
        let every = Duration::from_secs(limits.health_every_seconds);
        let answer = wait_for_evidence(budget, every, || async {
            let (p, _) = Plan::load(h).await.ok()?;
            let up = self.started(&p, image).or(up);
            let request = Draft::new(format!("req.{}.health", op.unit), json!({}));
            let answer = ask(h, limits.ask_wait(), request.host(&op.host)).await;
            let v = answer.ok()?;
            // The helper stopped the other process before a restored one
            // is asked. So that one can be built on a kit without IDs.
            // Where the old one serves on meanwhile, such an answer can be its own.
            let same = |up: &&Value| match v["id"].is_null() {
                true => self.put_back(image) && !self.takes_over(None),
                false => v["id"] == up["id"],
            };
            if let Some(up) = up.filter(same) {
                return Some((up.clone(), v));
            }
            if let Some(why) = takeover::failed_handoff(&v) {
                *self.failed_handoff.lock().unwrap() = Some(why);
            }
            let own = self.alone(image) && self.runs(&p, image, &v);
            own.then(|| (json!({"running_version": v["version"]}), v))
        })
        .await;
        if answer.is_none() {
            tracing::warn!(
                unit = %op.unit,
                ?budget,
                health_every_seconds = limits.health_every_seconds,
                health_restored_seconds = limits.health_restored_seconds,
                "the process to verify did not answer"
            );
        }
        answer
    }

    async fn healthy(&mut self, image: &Image) -> Option<bool> {
        let op = self.flight.op();
        let service = self.store.host.services.contains(&op.unit);
        let mut up = self.started(self.plan, image).cloned();
        let mut status = Status {
            installed: image.version.clone(),
            previous: self.record.prior.clone(),
            daemon: None,
        };
        if service && up.is_none() && !self.alone(image) {
            let (now, late) = (self.now(), self.in_stage() >= self.health_budget());
            self.record.status = Some(status.clone());
            let ready = self.store.host.limits.ready_seconds;
            if self.record.state == State::Verifying
                && self
                    .record
                    .journal
                    .observe(&status, now / 1_000_000, ready)
                    .is_some()
            {
                return Some(false);
            }
            if late {
                return Some(false);
            }
            return None;
        }
        let result = if service {
            let answer = self.ask_started(image, up.as_ref()).await;
            answer.map(|(own, v)| {
                up = Some(own);
                v
            })
        } else {
            let until = tokio::time::Instant::now() + self.answer_budget();
            let answer = tokio::time::timeout_at(until, self.local.command_health()).await;
            // One that is there only when the time is over is late too.
            let answer = answer.ok().and_then(Result::ok);
            answer.filter(|_| tokio::time::Instant::now() < until)
        };
        let answer = result.as_ref().filter(|_| service).map(Answer::of);
        let healthy = result.is_some_and(|v| {
            self.proof.schemas.check("health.v1", &v).is_ok()
                && (v["unit"].is_null() || v["unit"] == op.unit)
                && up
                    .as_ref()
                    .is_none_or(|u| u["running_version"] == v["version"])
                && v["checks"]
                    .as_array()
                    .is_some_and(|checks| checks.iter().all(|c| c["level"] != "fail"))
        });
        status.daemon = up.map(|u| Daemon {
            running_version: image.version.clone(),
            pid: u["pid"].as_u64().unwrap_or_default() as u32,
            started_at: string(&u["started_at"]).into(),
            ready: healthy,
            work: vec![],
        });
        self.record.status = Some(status);
        self.answer = answer.filter(|_| healthy);
        Some(healthy)
    }

    fn mark_failed(&mut self) -> String {
        let op = self.flight.op();
        let why = self.record.rollback_reason().to_owned();
        self.record.failed.insert(op.version.clone(), why.clone());
        self.record.failed_builds.insert(op.build.clone());
        why
    }

    // Unlike a refusal, this is judged again while the marker is there: a crash of the
    // new agent then still puts the version before back.
    async fn finish(&mut self, restored: bool) -> Result<()> {
        if !self.unmarked() {
            return self.save().await;
        }
        self.finish_unmarked(restored).await
    }

    // Commit an outbox entry before either publication. Reuse the event ID
    // after a crash and check the pin again before announcing a rollback.
    async fn finish_unmarked(&mut self, restored: bool) -> Result<()> {
        let op = self.flight.op();
        if restored {
            let why = self.mark_failed();
            self.record.rollback =
                Some(json!({"version":op.version,"build":op.build,"reason":why}));
            self.record.journal.finish("rolled back");
        } else {
            if self
                .record
                .rollback
                .as_ref()
                .is_some_and(|r| r["version"] != op.version || r["build"] != op.build)
            {
                self.record.rollback = None;
            }
            self.record.journal.finish("running");
        }
        self.record.pending = Some(self.flight.id().into());
        self.enter(State::Idle).await?;
        self.notify().await
    }

    async fn pin(&self) -> Result<bool> {
        use service::RollbackPin;
        let unit = &self.flight.op().unit;
        let h = self.proof.hub;
        let rules = self.proof.schemas.order_rules(h).await?;
        let pin = match service::rollback_pin(&rules.value, self.flight, &self.record, &stamp(h))? {
            RollbackPin::Confirmed => return Ok(true),
            RollbackPin::Conflict => return Ok(false),
            RollbackPin::Set(pin) => pin,
        };
        // A lost answer reuses the ID only while if_revision is unchanged.
        // A refusal spends the ID even if the revision stays the same.
        let id = digest((
            "pin",
            self.flight.id(),
            rules.revision,
            self.record.refused_pins,
        ));
        let why = self.record.rollback_reason();
        let body = json!({"key":format!("pins.{unit}"),"value":pin,"by":"deploy","reason":why,"if_revision":rules.revision.0});
        let draft = Draft::new("req.rules.set", body).id(id);
        let answer = ask(h, self.ask_wait(), draft).await?;
        // An old rules reader can replay a refusal as Done(null). A real
        // success can also have been superseded before we see its reply.
        if matches!(answer["state"].as_str(), Some("changed" | "unchanged"))
            && let Some(rev) = answer["revision"].as_u64()
            && rev > 0
        {
            let current = self.proof.schemas.order_rules(h).await?;
            if current.revision.0 >= rev && current.value["pins"][unit] == pin {
                return Ok(true);
            }
        }
        Err(Refusal("req.rules.set".into(), "unconfirmed rollback pin".into()).into())
    }

    async fn notify(&mut self) -> Result<()> {
        let f = self.flight;
        let op = f.op();
        ensure!(
            self.record.pending.as_deref() == Some(f.id()),
            "wrong outbox"
        );
        let mut body = json!(op);
        body["platform"] = json!(f.platform);
        if let Some(id) = &f.force {
            body["override"] = json!(id);
        }
        let h = self.proof.hub;
        let event = if self.record.build == op.build {
            if !f.without.is_empty() {
                body["without"] = json!(f.without);
            }
            "evt.deploy.rolled"
        } else {
            body["reason"] = json!(self.record.rollback_reason());
            body["prior_build"] = json!(f.prior_build);
            self.before_wait().await?;
            match self.pin().await {
                Ok(true) => (),
                Ok(false) => return Ok(()),
                Err(e) if e.is::<Refusal>() => {
                    tracing::warn!(unit = op.unit, error = %e, "cannot pin after the roll-back");
                    // Save the count before the next round asks by it.
                    self.record.refused_pins += 1;
                    return self.save().await;
                }
                Err(e) => return Err(e),
            }
            "evt.deploy.rolled_back"
        };
        self.proof.schemas.check(&format!("{event}.v1"), &body)?;
        h.publish(Draft::new(event, body).id(digest((event, f.id()))))
            .await?;
        self.record.refused_pins = 0;
        self.record.completed = self.record.pending.take();
        self.record.order = None;
        self.record.work = None;
        self.save().await
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bootstrap_preserves_legacy_history_and_checks_the_installed_version() {
        let mut record = Record::default();
        let installed = Image {
            version: "a".repeat(40),
            build: "20261218-021501-7f3a01".into(),
        };
        let previous = Image {
            version: "b".repeat(40),
            build: "20261218-021500-7f3a02".into(),
        };
        record
            .failed
            .insert(previous.version.clone(), "health".into());
        record.installed = Some(previous.version.clone());
        let status = Inspection::Complete {
            installed: installed.clone(),
            previous: Some(previous.clone()),
        };
        assert!(bootstrap(&mut record, status.clone()).is_err());
        assert!(record.build.is_empty());
        record.installed = Some(installed.version);
        bootstrap(&mut record, status).unwrap();
        assert_eq!(record.build, installed.build);
        assert_eq!(record.prior_build, Some(previous.build));
        assert_eq!(record.failed[&previous.version], "health");
    }
    #[test]
    fn host_report_only_includes_a_known_running_commit() {
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let started_at = "19700101T000000Z";
        for commit in [None, Some(sha)] {
            let mut host = Host {
                boot_id: Some("earlier".into()),
                ..Host::default()
            };
            let boot = restart::Boot::from(started_at.to_owned());
            report_body(&mut host, commit, started_at, &boot);
            let body = json!(host);
            assert_eq!(
                (&body["boot"], &body["boot_id"]),
                (&json!(started_at), &Value::Null)
            );
            assert_eq!(body["started_at"], started_at);
            assert_eq!(body["running_version"], env!("CARGO_PKG_VERSION"));
            assert_eq!(body.get("running_commit"), commit.map(Value::from).as_ref());
        }
    }
    /// The look has the figures of the file as it is now, and the one save after it has
    /// both.
    #[tokio::test(start_paused = true)]
    async fn observed_units_are_looked_at_by_the_new_limits() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("host.toml");
        let mut options: Options = serde_json::from_value(json!({
            "repo": "hgl-ai", "host": "demo", "hub": "", "credential": "",
        }))
        .unwrap();
        options.file = Some(file.clone());
        let (hub, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        let rules_writer = hub.connect("rules");
        let hub = hub.connect("deploy");
        let seen = |version: &str| {
            let (version, place) = (version.repeat(40), "program hgl-ai-roles".into());
            Map::from([("roles".to_owned(), Observed { version, place })])
        };
        let host = Host {
            observed: seen("1"),
            ..Host::default()
        };
        let key = host_key("demo");
        let first = hub.doc_create(&key, json!(host)).await.unwrap();
        let mut store = Store::load(&hub, "demo").await.unwrap();
        let limits = "[deploy]\nhost = 'demo'\n[deploy.limits]\ncommand_health_seconds = 77\n";
        std::fs::write(&file, limits).unwrap();
        let look = async |limits: limits::Limits| {
            assert_eq!(limits.command_health_seconds, 77);
            // Nothing was saved before it.
            let doc = hub.doc_get(&key).await.unwrap().unwrap();
            assert_eq!(doc.revision, first);
            seen("2")
        };
        store.observe(&options, look).await.unwrap();
        let report = hub.doc_get(&key).await.unwrap().unwrap().value;
        assert_eq!(report["limits"]["command_health_seconds"], 77);
        assert_eq!(report["observed"], json!(seen("2")));
        let mut revision = rules_writer.doc_create(RULES, json!({})).await.unwrap();
        for (rules, expected, refused) in [
            (
                json!({"deploy": {"limits": {"command_health_seconds": 88}}}),
                88,
                false,
            ),
            (
                json!({"deploy": {"limits": {"command_health_seconds": 99}}}),
                99,
                false,
            ),
            (
                json!({"deploy": {"limits": {"command_health_seconds": 601}}}),
                99,
                true,
            ),
            (json!({}), 77, false),
        ] {
            revision = rules_writer
                .doc_update(RULES, rules, revision)
                .await
                .unwrap();
            store
                .observe(&options, async |limits| {
                    assert_eq!(limits.command_health_seconds, expected);
                    seen("2")
                })
                .await
                .unwrap();
            let report = hub.doc_get(&key).await.unwrap().unwrap().value;
            assert_eq!(report["limits"]["command_health_seconds"], expected);
            assert_eq!(report["limits"].get("refused").is_some(), refused);
            assert_eq!(store.live.get().command_health_seconds, expected);
        }
    }
    #[test]
    fn competing_local_installers_cannot_change_the_selection_together() {
        let d = tempfile::tempdir().unwrap();
        let path = d.path().join("selection");
        let reservation = reserve_handover(&path).unwrap();
        assert!(reserve_handover(&path).is_err());
        drop(reservation);
        assert!(reserve_handover(&path).is_ok());
    }
}
