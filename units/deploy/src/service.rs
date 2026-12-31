use super::*;
use end::EndState;
use hgl_ai_kit::{
    Changed, Ctx, Handled, Override, Running, Service, Unit, WayOutcome,
    command::{Done, Usage},
    hub::is_id,
    way::{SKIP, UNSKIP},
};
use limits::{Limits, Live};
use nkeys::KeyPair;
use proof::{Cancelled, Flight, Proof, Replaced, Roll, Spoilt, Unprovided};
use rights::{Installer, Program};
use std::sync::atomic::{AtomicBool, Ordering};
use ways::{Fit, Refused};

pub(crate) type Hosts = Map<String, Host>;

/// Where install stages its own command, in the home of a login (units/install).
const INSTALLER: &str = ".local/bin/v3/units/install/bin/hgl-ai-install";

#[derive(Deserialize)]
pub struct Options {
    pub repo: String,
    pub host: String,
    /// What install staged, each file reviewed. Empty: there is no archive.
    #[serde(default)]
    pub manifests: PathBuf,
    /// Deploy's own copies of what it took from build records. Where the host file does
    /// not name it, `load` puts it beside `manifests`, or beside the host file.
    #[serde(default)]
    pub taken: Option<PathBuf>,
    #[serde(default)]
    pub keys: proto::HostKeys,
    pub hub: String,
    pub credential: PathBuf,
    pub signer: Option<PathBuf>,
    /// The staged `hgl-ai-install` of the hub's login, for the service. Where the host file
    /// does not name it, `load` takes the place where install stages it. `None`: only an
    /// override rolls.
    #[serde(default)]
    pub installer: Option<PathBuf>,
    pub agent: Option<local::Config>,
    /// The service orders nothing by itself. Overrides go on.
    #[serde(default)]
    pub held: bool,
    /// The host file, for the settings that a running process reads again.
    #[serde(skip)]
    pub file: Option<PathBuf>,
}

impl Options {
    pub fn load(path: &std::path::Path) -> Result<Self> {
        Ok(Self::load_checked(path)?.0)
    }

    pub(crate) fn load_checked(path: &std::path::Path) -> Result<(Self, bool, bool)> {
        let mut options: Self = hgl_ai_kit::settings::load_from(path, "deploy")?;
        let explicit_taken = options.taken.is_some();
        let explicit_installer = options.installer.is_some();
        // The agent may have selected a different file with --host-file.
        if let Some(agent) = &mut options.agent {
            for local in agent.units.values_mut() {
                local.host_file = path.to_owned();
            }
            for program in agent.observed.values_mut() {
                program.host_file = path.to_owned();
            }
        }
        if options.taken.is_none() {
            let archive = &options.manifests;
            let beside = if archive.as_os_str().is_empty() {
                path
            } else {
                archive
            };
            options.taken = Some(beside.with_file_name("manifests-taken"));
        }
        if options.installer.is_none() {
            let home = std::env::var_os("HOME").map(PathBuf::from);
            options.installer = home.map(|home| home.join(INSTALLER));
        }
        options.file = Some(path.to_owned());
        Ok((options, explicit_taken, explicit_installer))
    }

    pub(crate) fn files(&self) -> files::Files<'_> {
        files::Files {
            archive: (!self.manifests.as_os_str().is_empty()).then_some(&*self.manifests),
            taken: self.taken.as_deref(),
            keep: true,
        }
    }

    // Only an operator can request fresh work for a still-current parent.
    // Use that caller's hub directly. The service never holds this right.
    pub async fn recover(&self, h: &dyn Hub, id: &str, reason: &str) -> Result<Value> {
        ensure!(h.identity() == "operator", "operator required");
        ensure!(
            build_id(id) && !reason.trim().is_empty(),
            "expected ID and reason"
        );
        let (p, _) = Plan::load(h).await?;
        let schemas = Schemas::built()?;
        let proof = Proof {
            hub: h,
            schemas: &schemas,
            repo: &self.repo,
            // The copies are the service's, which can have another login.
            files: files::Files {
                keep: false,
                ..self.files()
            },
        };
        let draft = proof.fresh_request(&p, id, reason).await?;
        ask(h, p.limits.ask_wait(), draft).await
    }
}

// A lost revision means that another writer got further. Admit the request
// again on its plan. The request ID there shows whether it was taken.
async fn admitted<T, F: Future<Output = Result<T>>>(admit: impl Fn() -> F) -> Result<T> {
    loop {
        match admit().await {
            Err(e) if conflict(&e) => {}
            result => return result,
        }
    }
}

pub struct Deploy {
    pub schemas: Arc<Schemas>,
    pub options: Options,
    signer: KeyPair,
    live: Live,
    installer: Option<Arc<dyn Installer>>,
    /// The newest event at the start. No round comes before it.
    newest: u64,
    /// The last good `held` of this process.
    held: AtomicBool,
    /// A round of this process was saved, so `would` in the set is its own.
    looked: AtomicBool,
}

impl Deploy {
    pub fn new(options: Options, signer: KeyPair) -> Result<Self> {
        ensure!(
            options.keys.install.contains(&signer.public_key())
                && !options.keys.restart.contains(&signer.public_key()),
            "not an install key"
        );
        let program = options.installer.clone().map(Program);
        let held = AtomicBool::new(options.held);
        Ok(Self {
            installer: program.map(|program| Arc::new(program) as Arc<dyn Installer>),
            schemas: Arc::new(Schemas::built()?),
            options,
            signer,
            live: Live::default(),
            newest: 0,
            held,
            looked: AtomicBool::new(false),
        })
    }

    /// Another way to `install rights` than the program of the options.
    pub fn with_installer(mut self, installer: Arc<dyn Installer>) -> Self {
        self.installer = Some(installer);
        self
    }

    /// The figures in force in this process, for what runs beside its events.
    pub fn live(&self) -> Live {
        self.live.clone()
    }

    fn refresh(&self, p: &mut Plan) -> bool {
        let file = self.options.file.as_deref();
        let limits = p.limits.refresh(file);
        self.live.set(p.limits.values);
        let before = p.hold.held;
        let hold = p.hold.refresh(file, &self.held);
        // What it would order is only known by a look since the start and since the hold.
        let old = before != p.hold.held || !self.looked.load(Ordering::Relaxed);
        let forgot = old && p.would.take().is_some();
        limits || hold || forgot
    }

    pub async fn start(
        mut self,
        h: Arc<dyn Hub>,
        boot: hgl_ai_kit::Time,
        boot_id: Option<&str>,
    ) -> hgl_ai_kit::hub::Result<Running> {
        if h.identity() != "deploy" {
            return Err(hgl_ai_kit::HubError::Invalid(
                "requires deploy identity".into(),
            ));
        }
        self.newest = h.events_tail().await?.seq;
        // Every event saves the set, so make room before the first one. A
        // process that is still draining can win the save. Then it had room.
        if let Err(e) = self.reduce(h.as_ref()).await {
            tracing::warn!(error = %e, "cannot prune the deploy set");
        }
        self.forget_preview(h.as_ref()).await?;
        let mut service = Service::new("deploy", env!("CARGO_PKG_VERSION"), h.clone())
            .boot(boot, Some(&self.options.host));
        if let Some(id) = boot_id {
            service = service.boot_id(id);
        }
        service
            .started(h.clock().now())
            .consume(&[
                "evt.lander.landed",
                "evt.builder.built",
                "evt.builder.not_run",
                "evt.tester.verdict",
                "evt.tester.not_run",
                "evt.scheduler.tick",
                "evt.bridge.drain",
                "evt.*.up",
            ])
            .ways(&["roll", "end"])
            .start(self)
            .await
    }

    fn proof<'a>(&'a self, h: &'a dyn Hub) -> Proof<'a> {
        Proof {
            hub: h,
            schemas: &self.schemas,
            repo: &self.options.repo,
            files: self.options.files(),
        }
    }

    // The plan, with the limits that now apply to it. Changed ones are saved
    // before the caller edits the plan: it can still refuse the request, and
    // the next file can be a bad one.
    async fn load(&self, h: &dyn Hub) -> Result<(Plan, Revision)> {
        let (mut p, mut rev) = Plan::load(h).await?;
        if self.refresh(&mut p) {
            rev = p.save(h, rev).await?;
        }
        Ok((p, rev))
    }

    // Status shows what the set has, so no preview of an earlier start may be left in it.
    // A save that another process wins is tried again on what that one wrote.
    async fn forget_preview(&self, h: &dyn Hub) -> hgl_ai_kit::hub::Result<()> {
        loop {
            let saved = async {
                let (mut p, rev) = Plan::load(h).await?;
                if p.would.is_some() && self.refresh(&mut p) {
                    p.save(h, rev).await?;
                }
                anyhow::Ok(())
            };
            match saved.await {
                Err(e) if conflict(&e) => {}
                Err(e) => match e.downcast::<hgl_ai_kit::HubError>() {
                    Ok(e) => return Err(e),
                    // Each event says so again.
                    Err(e) => {
                        tracing::warn!(error = %e, "cannot read the deploy set");
                        return Ok(());
                    }
                },
                Ok(()) => return Ok(()),
            }
        }
    }

    async fn reduce(&self, h: &dyn Hub) -> Result<()> {
        // A full set has no room for new limits until it is pruned.
        let (mut p, rev) = Plan::load(h).await?;
        let limits = self.refresh(&mut p);
        let before = json!(p);
        let pruned = async {
            // An older service named a pending attempt only in its retries.
            // The prune follows `runs`, and would drop that name.
            p.restore_attempts(h, &self.options.repo).await?;
            self.proof(h).reduce(&mut p).await
        };
        if let Err(e) = pruned.await {
            // Not read again: the file can be a bad one by now.
            if limits {
                put(h, SET, before, rev).await?;
            }
            return Err(e);
        }
        if limits || json!(p) != before {
            p.save(h, rev).await?;
        }
        Ok(())
    }

    // Save the plan that admitted the roll. One read again could have lost
    // the landing or the build to a prune of another process.
    async fn queue(
        &self,
        h: &dyn Hub,
        m: &Message,
        (mut p, rev): (Plan, Revision),
        roll: Roll,
    ) -> Result<()> {
        if p.take_request(&m.env.id, utc_stamp(m.env.time), stamp(h), roll)? {
            p.save(h, rev).await?;
        }
        Ok(())
    }

    async fn order(&self, h: &dyn Hub, m: &Message) -> Result<()> {
        ensure!(
            m.env.kind == "req.deploy.roll" && m.env.v == 1,
            "unknown request"
        );
        self.schemas.check("req.deploy.roll.v1", &m.body)?;
        let b = &m.body;
        let mut roll = Roll {
            unit: string(&b["unit"]).into(),
            version: string(&b["version"]).into(),
            prior: b["prior"].as_str().map(String::from),
            ..Default::default()
        };
        let (plan, rev) = self.load(h).await?;
        if b.get("host").is_some() {
            ensure!(m.env.sender == "deploy", "agent orders require deploy");
            let signed = SignedOrder {
                order: Order {
                    id: m.env.id.clone(),
                    operation: serde_json::from_value(b.clone())?,
                },
                signer: string(&b["signer"]).into(),
                signature: string(&b["signature"]).into(),
            };
            signed
                .verify(string(&b["host"]), &self.options.keys)
                .map_err(anyhow::Error::msg)?;
            if let Some(f) = plan.flight.as_ref().filter(|f| f.id() == m.env.id) {
                ensure!(
                    f.signed.order == signed.order && f.signed.signature == signed.signature,
                    "wrong order"
                );
                return Ok(());
            }
            // A delayed confirmation of an order we already issued must
            // never be interpreted as a fresh request to roll the unit.
            ensure!(
                !prune::own_order(&m.env.id) && !plan.seen.contains(&m.env.id),
                "inactive signed order"
            );
            roll.signed = Some(signed);
        } else {
            // As the hub has it (contracts/deploy/hub.toml). The console and Slack asked
            // before the owner unit did. One of theirs taken then can be given again.
            let sender = m.env.sender.as_str();
            ensure!(
                matches!(sender, "owner" | "operator" | "deploy")
                    || (matches!(sender, "console" | "slack") && plan.took_request(&m.env.id)),
                "unknown sender"
            );
        }
        // It would wait for a landing that is not coming.
        ensure!(
            plan.landed
                .get(&roll.unit)
                .is_some_and(|versions| versions.contains_key(&roll.version)),
            "{} {} has not landed or is no longer kept",
            roll.unit,
            roll.version
        );
        // Its build would never come, and the other rolls would wait for it.
        if let Some(s) = &roll.signed {
            let op = &s.order.operation;
            let key = host_key(&op.host);
            let host = match h.doc_get(&key).await? {
                Some(_) => Some(self.proof(h).host(&key).await?),
                None => None,
            };
            roll.awaits = plan.awaits(op, host.as_ref())?;
        }
        self.queue(h, m, (plan, rev), roll).await
    }

    async fn event(&self, h: &dyn Hub, m: &Message) -> Result<()> {
        // The save below stores the limits, once there is room for them.
        let (mut p, rev) = Plan::load(h).await?;
        let limits = self.refresh(&mut p);
        // The kit gives an event again after a lost acknowledgement, and at
        // its old place after `unskip`. Only `ingest` can tell them apart.
        let before = (!limits && m.place.seq <= p.seq).then(|| json!(p));
        let tick = p.next_tick(m);
        // What is wanted by a part of the past can be older than what runs.
        let round = tick && m.place.seq >= self.newest;
        if tick {
            p.unread = (!round).then_some(self.newest);
        }
        p.restore_attempts(h, &self.options.repo).await?;
        p.ingest(m, &self.options.repo);
        if before.is_some_and(|before| before == json!(p)) {
            return Ok(());
        }
        if round && let Err(e) = self.round(h, &mut p).await {
            if let Some(r) = e.downcast_ref::<Replaced>() {
                r.recover(&mut p);
            }
            p.blocked = Some(e.to_string());
            p.put_back_override();
        }
        if round {
            let fits = self.proof(h).fitting(&mut p).await;
            p.name_ways(&fits);
        }
        self.proof(h).relieve(&mut p).await?;
        p.save(h, rev).await?;
        self.looked.fetch_or(round, Ordering::Relaxed);
        Ok(())
    }

    /// `end FLIGHT`: taken into the set, which also wakes the agent, and decided by the
    /// rounds. `None`: not yet.
    async fn end(&self, h: &dyn Hub, m: &Message) -> Result<Option<WayOutcome>> {
        let id = &m.env.id;
        let (mut p, rev) = self.load(h).await?;
        if let Some(end) = p.ends.get(id) {
            return Ok(match end.state {
                EndState::Pending => None,
                EndState::Done => Some(WayOutcome::Done(Changed {
                    before: end.before.clone(),
                    after: Some(Value::Null),
                    ..Changed::default()
                })),
                EndState::Refused => {
                    let why = end.reason.clone().unwrap_or_default();
                    Some(WayOutcome::Refused(why))
                }
            });
        }
        ensure!(m.env.sender == "operator", "unknown way");
        self.schemas.check("override.deploy.v1", &m.body)?;
        let report = match &p.flight {
            Some(f) => h.doc_get(&host_key(&f.op().host)).await?,
            None => None,
        };
        let report = report.map_or(0, |doc| doc.revision.0);
        p.take_end(id, string(&m.body["item"]["id"]), report, &stamp(h))?;
        p.save(h, rev).await?;
        Ok(None)
    }

    // After a restore, the agent still drains the outbox of an ended order.
    // Name its repair even while another host has the flight.
    async fn pin_repairs(
        &self,
        h: &dyn Hub,
        p: &mut Plan,
        hosts: &Hosts,
    ) -> Result<Option<String>> {
        let pending: Vec<_> = p
            .flight
            .iter()
            .chain(p.ended.values())
            .filter_map(|f| {
                let op = f.op();
                let r = hosts.get(&op.host)?.units.get(&op.unit)?;
                (r.pending.as_deref() == Some(f.id())
                    && r.build != op.build
                    && !p.health.missing(&op.host))
                .then_some((f, r))
            })
            .collect();
        if pending.is_empty() {
            return Ok(None);
        }
        let rules = self.schemas.doc(h, RULES, "doc.rules.v2").await?;
        let now = stamp(h);
        let mut blocked = None;
        for (f, r) in pending {
            let op = f.op();
            let why = match rollback_pin(&rules.value, f, r, &now)? {
                RollbackPin::Conflict => "a manual pin conflicts with the restored build",
                RollbackPin::Set(_) if r.refused_pins > 0 => "rules refuse its pin",
                _ => continue,
            };
            // One command per unit. The active flight takes precedence.
            let std::collections::btree_map::Entry::Vacant(entry) = p.ways.entry(op.unit.clone())
            else {
                continue;
            };
            let pin = ways::pin(&op.unit, &op.prior, &f.prior_build, &now);
            if blocked.is_none()
                && p.flight
                    .as_ref()
                    .is_none_or(|active| active.op().host == op.host)
            {
                blocked = Some(format!(
                    "{} was rolled back on {}, and {why}. `{pin}` sets the restored pin",
                    op.unit, op.host
                ));
            }
            p.pin_orders.insert(op.unit.clone(), f.id().into());
            entry.insert(pin);
        }
        Ok(blocked)
    }

    async fn round(&self, h: &dyn Hub, p: &mut Plan) -> Result<()> {
        if let Some(path) = &self.options.file {
            p.take_settings(path);
        }
        let proof = self.proof(h);
        p.ways.clear();
        p.pin_orders.clear();
        p.no_way.clear();
        p.turn = None;
        p.targets.clear();
        p.would = None;
        p.last_round = stamp(h);
        let mut hosts = Hosts::new();
        let mut unreadable = Vec::new();
        let limits = p.limits.values;
        let reports = proof.hosts().await?.into_iter();
        let reports: Vec<_> = reports.map(|(host, r)| (host, r.ok())).collect();
        // Before health, which counts no newer version as behind.
        let readable = || {
            let all = reports.iter();
            all.filter_map(|(name, r)| Some((name, r.as_ref()?)))
        };
        proof.find_installed(p, readable().map(|(_, r)| r)).await;
        p.note_running(readable());
        let sought = p.wanted.clone();
        for (host, record) in reports {
            let now = h.clock().now();
            let wanted = record.as_ref().map(|host| p.wanted_on(host));
            let wanted = wanted.unwrap_or_default();
            p.health
                .observe(&host, record.as_ref(), &p.main, &wanted, now, &limits);
            match record {
                Some(host_doc) => {
                    hosts.insert(host, host_doc);
                }
                None => unreadable.push(host),
            }
        }
        p.health
            .retain(|name| hosts.contains_key(name) || unreadable.iter().any(|u| u == name));
        // First of all: what stops the round below can be the flight's own host.
        p.decide_end(&hosts, &unreadable, h.clock().now());
        p.settle_ended(&hosts, &unreadable);
        p.take_lost(&hosts, &stamp(h));
        p.drop_ends(h).await?;
        let pin_block = self.pin_repairs(h, p, &hosts).await?;
        ensure!(
            unreadable.is_empty(),
            "unreadable host reports for {}",
            unreadable.join(", ")
        );
        for host in hosts.values() {
            for unit in host.units.keys() {
                let platforms = p.targets.entry(unit.clone()).or_default();
                platforms.insert(host.platform.clone());
            }
        }
        proof.prune(p, &hosts).await?;
        let newest = prune::newest_order(&hosts);
        if newest > p.orders {
            p.drop_old_overrides(newest, &stamp(h));
        }
        let flight = p.flight.as_ref().map(|f| f.id());
        let restored = flight.is_some() && flight == p.old_flight.as_deref();
        if !restored {
            p.old_flight = None;
        }
        if let Some(f) = &p.flight {
            let op = f.op();
            let end = ways::end(f.id());
            let host = hosts.get(&op.host);
            let r = host.and_then(|v| v.units.get(&op.unit));
            let (Some(host), Some(r)) = (host, r) else {
                p.ways.insert(op.unit.clone(), end.clone());
                bail!(
                    "missing host: {} has no report of {}, `{end}` ends its order",
                    op.host,
                    op.unit
                );
            };
            // The set is older than the report, as after it was restored. Where the order
            // never began there, the hosts have had later orders all the same.
            let past = host.past(&op.unit, f.id()) || restored && !r.open(f.id());
            // Also where it is the last one of this host: a later one of another host shows
            // that its request went on from here.
            let later = restored || r.completed.as_deref() != Some(f.id());
            let spent = (past && later).then(|| {
                format!(
                    "order {} for {} is from before the set was restored",
                    f.id(),
                    op.host
                )
            });
            if let Some(why) = &spent
                && r.build != op.build
            {
                let request = f.request.clone();
                p.flight = None;
                p.unprovided.clear();
                p.blocked = None;
                // Or the next round would give the same order again.
                if let Some(id) = request {
                    p.close(&id, why, &stamp(h));
                }
                return Ok(());
            }
            if !past && p.ended.contains_key(&op.host) {
                p.blocked = pin_block.or_else(|| p.away(&op.host));
                return Ok(());
            }
            if !past && r.state == State::Broken {
                p.ways.insert(op.unit.clone(), end.clone());
                bail!(
                    "{} broken on {}: {}. Repair it there, then `{end}`",
                    op.unit,
                    op.host,
                    r.reason.as_deref().unwrap_or("no reason")
                );
            }
            if !past {
                p.blocked = pin_block;
                if p.health.missing(&op.host) {
                    p.blocked = Some(format!(
                        "{} does not report, `{end}` ends its order for {}",
                        op.host, op.unit
                    ));
                    p.ways.insert(op.unit.clone(), end);
                }
                return Ok(());
            }
            let request = f.request.clone();
            let op = op.clone();
            let moved = r.build == op.build;
            let interrupted = r.interrupted.as_deref() == Some(f.id());
            p.flight = None;
            p.unprovided.clear();
            if !moved {
                let why = r.reason.as_deref().unwrap_or("the roll failed");
                if !r.failed_builds.contains(&op.build) {
                    let cancelled = Cancelled {
                        build: op.build,
                        order: p.orders,
                        reason: format!("cancelled on {}: {why}", op.host),
                    };
                    p.stalled.insert(op.unit.clone(), cancelled.reason.clone());
                    p.cancelled.insert(op.unit, cancelled);
                }
                if let Some(id) = request
                    && !(interrupted && p.order_again(&id))
                {
                    p.close(&id, why, &stamp(h));
                }
                p.blocked.clone_from(&r.reason);
                return Ok(());
            }
            p.cancelled.remove(&op.unit);
            p.rolled(&op, request.as_deref(), &hosts, &stamp(h));
            // It was carried out before, also on the other hosts. What they have now came
            // after it.
            if let (Some(why), Some(id)) = (spent, request) {
                p.close(&id, &why, &stamp(h));
            }
        }
        p.close_requests(&hosts, h.clock().now());
        // The end of an order or of a request can have changed what is wanted.
        if p.wanted != sought {
            proof.find_installed(p, hosts.values()).await;
        }
        let mut selected = proof.refresh_waits(p).await;
        let mut stalled = None;
        let mut proofs = Map::new();
        // A signed order and an override pin exact builds. Once a retry
        // was accepted for a replaced build, only a new order can name
        // the successor. Keep the original pin out of scheduling.
        let pinned = |id: &str, tests| !p.retried.contains_key(id) && !p.waiting_for(id, tests);
        let mut waiting: Vec<_> = p
            .asks
            .iter()
            .filter(|(_, r)| {
                r.builds.values().all(|id| pinned(id, false))
                    && r.signed
                        .as_ref()
                        .is_none_or(|s| pinned(&s.order.operation.build, true))
            })
            .collect();
        // One that could not go lets the other overrides go first.
        waiting.sort_by_key(|(_, r)| (r.force.is_none(), r.put_back));
        // An ordinary request has done its part once it has set the target. While
        // that has no proof it gives no order, so the next request goes first.
        let mut first = 0;
        if waiting.len() > 1 {
            for (n, (_, r)) in waiting.iter().enumerate() {
                let ordinary = r.signed.is_none() && r.force.is_none();
                if !ordinary
                    || r.set_at.is_none()
                    || proof.admit(p, &r.unit, None, &hosts).await.is_ok()
                {
                    first = n;
                    break;
                }
            }
        }
        let request = waiting
            .get(first)
            .map(|(id, r)| ((*id).clone(), (*r).clone()));
        let override_roll = request
            .as_ref()
            .map(|(_, r)| r)
            .filter(|r| r.force.is_some());
        let forced = override_roll.is_some();
        // Look for the next order as ever, but ask nobody for anything and give none.
        let held = p.hold.held && !forced;
        p.turn = request
            .as_ref()
            .filter(|_| forced)
            .map(|(id, _)| id.clone());
        let signed_target = request
            .as_ref()
            .and_then(|(_, r)| r.signed.as_ref())
            .map(|s| &s.order.operation);
        if let Some(target) = override_roll
            .map(|r| &r.unit)
            .or_else(|| signed_target.map(|op| &op.unit))
        {
            p.stalled.remove(target);
            p.stalled_orders.remove(target);
        } else {
            p.stalled.clear();
            p.stalled_orders.clear();
        }
        if let Some(op) = signed_target {
            p.stalled_orders.insert(op.unit.clone(), op.version.clone());
        }
        let queued = !p.retries.is_empty();
        if let Some(roll) = override_roll {
            proof
                .retry_pending(p, roll.builds.values().cloned().collect(), false)
                .await?;
        } else if let Some(op) = signed_target
            && !held
            && (queued || p.candidate(&op.unit, Some(op)).is_err())
        {
            proof
                .retry_pending(p, Set::from([op.build.clone()]), true)
                .await?;
        }
        p.blocked = None;
        let rules = self.schemas.doc(h, RULES, "doc.rules.v2").await?.value;
        if let Some(roll) = override_roll {
            for host in hosts.values().filter(|h| h.units.contains_key(&roll.unit)) {
                proof
                    .target_manifest(p, &roll.unit, &roll.version, &host.platform)
                    .await?;
            }
        } else {
            if let Some((id, r)) = &request {
                ensure!(
                    p.landed
                        .get(&r.unit)
                        .is_some_and(|v| v.contains_key(&r.version)),
                    "waiting for landing {}",
                    r.version
                );
                if let Some(op) = signed_target {
                    let host = hosts
                        .get(&op.host)
                        .filter(|host| host.units.contains_key(&op.unit))
                        .context("unknown signed host or unit")?;
                    let (_, artifact) =
                        p.artifact(&op.unit, &op.version, &host.platform, Some(&op.build))?;
                    if !artifact.without.is_empty() {
                        let reason = "marked build requires override";
                        p.close(id, reason, &stamp(h));
                        bail!(reason);
                    }
                    // The next tick would undo it for what the fleet wants.
                    if p.wanted.get(&op.unit) != Some(&op.version)
                        && hosts.iter().any(|(name, host)| {
                            *name != op.host
                                && host
                                    .units
                                    .get(&op.unit)
                                    .is_some_and(|rec| rec.installed.as_ref() != Some(&op.version))
                        })
                        && pin(&rules, &op.unit, &stamp(h))
                            .is_none_or(|pin| pin["version"] != op.version)
                    {
                        let reason = format!(
                            "other hosts want another version, pin {} at {} first",
                            op.unit, op.version
                        );
                        p.close(id, &reason, &stamp(h));
                        bail!(reason);
                    }
                }
                if hosts
                    .iter()
                    .filter(|(name, _)| signed_target.is_none_or(|op| op.host == **name))
                    .any(|(_, host)| {
                        host.units.get(&r.unit).is_some_and(|rec| {
                            r.prior.as_ref().is_some_and(|prior| {
                                rec.installed.as_ref() != Some(prior)
                                    && (rec.installed.as_ref() != Some(&r.version)
                                        || signed_target.is_some_and(|op| rec.build != op.build))
                            })
                        })
                    })
                {
                    let reason = "wrong prior version";
                    p.close(id, reason, &stamp(h));
                    bail!(reason);
                }
                if signed_target.is_none() {
                    p.set_target(id);
                }
            }
            let units: Vec<_> = if let Some(op) = signed_target {
                vec![op.unit.clone()]
            } else {
                // A missing verdict can hide a replaced input. Discover
                // retries for incomplete units even with an empty queue.
                for (unit, version) in &p.wanted {
                    if queued || p.candidate(unit, None).is_err() {
                        p.select_builds(unit, version, &mut selected);
                    }
                }
                if !held && (!selected.is_empty() || queued) {
                    // A refused retry must not veto another unit's proof.
                    stalled = proof.retry_pending(p, selected, true).await.err();
                }
                p.wanted.keys().cloned().collect()
            };

            let mut release = Release::default();
            for unit in units {
                match proof.admit(p, &unit, signed_target, &hosts).await {
                    Ok((entry, fingerprint)) => {
                        proofs.insert(unit.clone(), fingerprint);
                        release.units.insert(unit, entry);
                    }
                    Err(e) => {
                        if let Some(r) = e.downcast_ref::<Replaced>() {
                            r.recover(p);
                        }
                        // What is wrong with an older version matters only to the hosts
                        // that can still get it.
                        let (mut stays, mut lacks) = (None, false);
                        let wanted = p.wanted.get(&unit).filter(|_| signed_target.is_none());
                        for (name, host) in &hosts {
                            let Some((r, wanted)) = host.units.get(&unit).zip(wanted) else {
                                continue;
                            };
                            match p.stays(name, &unit, r.installed.as_ref(), wanted) {
                                Some(why) => stays = Some(why),
                                None => lacks |= r.installed.as_ref() != Some(wanted),
                            }
                        }
                        match stays {
                            Some(why) if !lacks => {
                                p.stalled.insert(unit, why);
                            }
                            Some(why) => {
                                p.stalled
                                    .insert(unit, format!("{e}. On another host, {why}"));
                                stalled.get_or_insert(e);
                            }
                            None => {
                                p.stalled.entry(unit).or_insert_with(|| e.to_string());
                                stalled.get_or_insert(e);
                            }
                        }
                    }
                }
            }
            p.release = release;
        }
        let targets = match override_roll {
            Some(r) => Map::from([(r.unit.clone(), r.version.clone())]),
            None => p
                .release
                .units
                .iter()
                .map(|(name, entry)| (name.clone(), entry.version.clone()))
                .collect(),
        };
        let orders = prune::next_order(p, &hosts)?;
        // Finish a partially rolled unit before considering its successors.
        // One whose order was cancelled lets every other unit go first.
        let mut jobs = Vec::new();
        for (unit, version) in targets {
            let req = request.as_ref().filter(|(_, r)| r.unit == unit);
            // The candidate already pins signed orders to the requested build.
            // Overrides carry their own selection outside the release set.
            let builds = match req {
                Some((_, r)) if forced => r.builds.clone(),
                _ => {
                    let entry = p.release.units.get(&unit);
                    entry.context("missing rollout target")?.builds.clone()
                }
            };
            let done: Vec<_> = hosts
                .iter()
                .filter(|(name, _)| signed_target.is_none_or(|op| op.host == **name))
                .filter_map(|(_, host)| {
                    let r = host.units.get(&unit)?;
                    let same = r.installed.as_ref() == Some(&version);
                    Some(same && builds.get(&host.platform) == Some(&r.build))
                })
                .collect();
            let started = done.contains(&true);
            let mut cancelled = 0;
            if let Some(last) = p.cancelled.get(&unit)
                && done.contains(&false)
                && builds.values().any(|build| *build == last.build)
            {
                cancelled = last.order;
                p.stalled.insert(unit.clone(), last.reason.clone());
            }
            jobs.push((cancelled, started, unit, version, req, builds));
        }
        jobs.sort_by_key(|(cancelled, started, ..)| (*cancelled, !*started));
        p.would = held.then(Map::new);
        for (_, started, unit, version, req, builds) in jobs {
            let roll = req.map(|(_, r)| r);
            let mut pending = false;
            let (mut runs, mut away) = (false, None);
            // Said beside what the round finds on the other hosts, whichever comes first.
            let requested = forced || roll.is_some_and(|r| r.signed.is_some());
            let mut units = hosts
                .iter()
                .filter_map(|(name, host)| Some((name, host.units.get(&unit)?)));
            let stays = units.find_map(|(name, r)| {
                p.stays(name, &unit, r.installed.as_ref(), &version)
                    .filter(|_| !requested)
            });
            let beside = |why: &str| match &stays {
                Some(stays) => format!("{why}. On another host, {stays}"),
                None => why.to_owned(),
            };
            if let Some(stays) = &stays {
                let cancelled = p.stalled.get(&unit).map(|why| beside(why));
                let why = cancelled.unwrap_or_else(|| stays.clone());
                p.stalled.insert(unit.clone(), why);
            }
            for (name, host) in &hosts {
                let Some(r) = host.units.get(&unit) else {
                    continue;
                };
                let signed = roll.and_then(|r| r.signed.as_ref());
                if signed.is_some_and(|s| s.order.operation.host != *name) {
                    continue;
                }
                runs = true;
                let target = builds
                    .get(&host.platform)
                    .with_context(|| format!("no build named for {}", host.platform))?;
                let (build, a) = p.artifact(&unit, &version, &host.platform, Some(target))?;
                let (build, without) = (build.to_owned(), a.without.clone());
                if r.build == build && r.installed.as_ref() == Some(&version) {
                    continue;
                }
                // A host that has a later one waits for the next landing.
                if !requested
                    && p.stays(name, &unit, r.installed.as_ref(), &version)
                        .is_some()
                {
                    continue;
                }
                if let Some(why) = p.away(name) {
                    if p.stalled
                        .get(&unit)
                        .is_none_or(|now| Some(now) == stays.as_ref())
                    {
                        p.stalled.insert(unit.clone(), beside(&why));
                    }
                    p.no_way.insert(unit.clone());
                    away = Some(why);
                    continue;
                }
                // No order is under way, so nothing here ends this. It holds its own host.
                if let Some(why) = host.busy(name) {
                    p.stalled.insert(unit.clone(), beside(&why));
                    p.no_way.insert(unit.clone());
                    stalled.get_or_insert_with(|| anyhow::anyhow!(why.clone()));
                    away = Some(why);
                    continue;
                }
                pending = true;
                let mut unprovided = Set::new();
                let op = Operation {
                    unit: unit.clone(),
                    version: version.clone(),
                    host: name.clone(),
                    prior: r.installed.clone().context("unknown installed version")?,
                    build,
                };
                if !forced {
                    let judged = match allowed(&op, r, &rules, &stamp(h)) {
                        Ok(()) => proof.compatible(&op, &hosts, p).await,
                        Err(e) => Err(e),
                    };
                    match judged {
                        Ok(contracts) => unprovided = contracts,
                        Err(e) => {
                            p.stalled.insert(unit.clone(), beside(&e.to_string()));
                            if started && !p.has_next() {
                                return Err(e);
                            }
                            stalled.get_or_insert(e);
                            break;
                        }
                    }
                }
                ensure!(
                    build_id(&r.build),
                    "unknown prior build for {unit} on {name}"
                );
                proof.build(p, &op, &host.platform, &without).await?;
                if forced && unit == "release" {
                    proof.check_together(&builds).await?;
                }
                // Last of all, so that only an order that is due changes the hub.
                let given = match &self.installer {
                    Some(_) if held => Ok(()),
                    Some(installer) => proof.give_rights(installer.as_ref(), p, &hosts, &op).await,
                    None => Err(anyhow::anyhow!(
                        "no `installer` in [deploy], so nobody can give {unit} its rights on the hub"
                    )),
                };
                if let Err(e) = given {
                    p.stalled.insert(unit.clone(), beside(&e.to_string()));
                    if !forced {
                        if started && !p.has_next() {
                            return Err(e);
                        }
                        stalled.get_or_insert(e);
                        break;
                    }
                    tracing::warn!(%unit, %version, error = %e, "an override goes on without");
                }
                if held {
                    let next = !p.has_next();
                    let Operation {
                        version,
                        host,
                        build,
                        ..
                    } = op;
                    let would = Would {
                        version,
                        host,
                        build,
                        next,
                    };
                    p.would.get_or_insert_default().insert(unit.clone(), would);
                    break;
                }
                let fingerprint = if forced {
                    None
                } else {
                    Some(proofs.remove(&unit).context("missing admission proof")?)
                };
                let signed = if let Some(s) = signed {
                    ensure!(s.order.operation == op, "signed target changed");
                    s.clone()
                } else {
                    Order {
                        id: prune::order_id(orders, &digest((&p.tick, &op))),
                        operation: op,
                    }
                    .sign(&self.signer)
                    .map_err(anyhow::Error::msg)?
                };
                p.flight = Some(Flight {
                    signed,
                    platform: host.platform.clone(),
                    prior_build: r.build.clone(),
                    without,
                    force: roll.and_then(|r| r.force.clone()),
                    request: req.map(|(id, _)| id.clone()),
                    proof: fingerprint,
                });
                p.orders = orders;
                if !unprovided.is_empty() {
                    let contracts = unprovided;
                    p.unprovided.insert(unit, Unprovided { version, contracts });
                }
                if let Some(ask) = req.and_then(|(id, _)| p.asks.get_mut(id)) {
                    ask.since = stamp(h);
                }
                return Ok(());
            }
            if !pending && let Some((id, _)) = req {
                // An override does not change what is wanted before it moves a host.
                if forced && !runs {
                    away = Some(format!("no host runs {unit}"));
                }
                // It would hold the other rolls until that host is back.
                match away {
                    Some(why) => p.close(id, &why, &stamp(h)),
                    None => {
                        p.asks.remove(id);
                    }
                }
            }
        }
        // With an order to give, the round would have ended there.
        if let Some(e) = stalled.filter(|_| !p.has_next()) {
            return Err(e);
        }
        p.blocked = pin_block;
        Ok(())
    }
}

impl Proof<'_> {
    async fn admit(
        &self,
        p: &Plan,
        unit: &str,
        signed: Option<&Operation>,
        hosts: &Map<String, Host>,
    ) -> Result<(Entry, String)> {
        let entry = p.candidate(unit, signed)?;
        for (name, host) in hosts {
            if signed.is_none_or(|op| op.host == *name) && host.units.contains_key(unit) {
                ensure!(
                    entry.builds.contains_key(&host.platform),
                    "missing platform build for {unit} on {}",
                    host.platform
                );
            }
        }
        let checked = self.check(p, unit, &entry).await?;
        Ok((entry, checked.proof))
    }

    pub(crate) async fn host(&self, key: &str) -> Result<Host> {
        let doc = self
            .schemas
            .doc(self.hub, key, "doc.deploy.host.v1")
            .await?;
        let mut host: Host = serde_json::from_value(doc.value)?;
        host.revision = doc.revision.0;
        // Deploy rolls such a unit on this host no more than one it never had, and the
        // others do not wait for it.
        let units = std::mem::take(&mut host.units).into_iter();
        (host.left, host.units) = units.partition(|(_, r)| r.left());
        // One that left can have been installed by another hand since. In every other case
        // its record is what counts.
        let units = &host.units;
        host.observed.retain(|unit, _| !units.contains_key(unit));
        Ok(host)
    }

    // Select retries without requiring a complete candidate: a missing
    // build or verdict can itself be the reason we need a retry.
    async fn retry_pending(
        &self,
        p: &mut Plan,
        mut selected: Set<String>,
        tests: bool,
    ) -> Result<()> {
        let packages = if tests {
            self.packed_inputs(p, &selected).await
        } else {
            Map::new()
        };
        selected.extend(packages.keys().cloned());
        // Recompute the invalid dependency from live proof. Older queues
        // can name a still-current package or verdict instead.
        let mut needed = Map::new();
        let mut side_roots = Set::new();
        let queued = p.retries.clone();
        for build in &selected {
            let run = p.runs.get(build).filter(|_| tests).cloned();
            let root = match self.retry_root(p, build, run.as_ref()).await {
                Ok(root) => root,
                Err(e) => {
                    let Some(r) = e.downcast_ref::<Replaced>() else {
                        // Proof admission reports the error. No retry is justified.
                        continue;
                    };
                    // A missing verdict can prevent candidate construction
                    // from reaching this replaced build.
                    r.recover(p);
                    if r.side_build() {
                        side_roots.insert(r.id.clone());
                    }
                    r.retry().then(|| r.id.clone())
                }
            };
            for id in
                std::iter::once(build).chain(run.as_ref().filter(|id| p.verdicts.contains_key(*id)))
            {
                if root.as_ref() != Some(id) {
                    p.retries.remove(id);
                }
            }
            let Some(root) = root else { continue };
            // When only the package selected this input, a refused retry
            // stalls the package. The input unit may be rolling a newer build.
            let target = packages.get(build).unwrap_or(build);
            // Older plans may only identify the next not-run attempt
            // through a prior dispatch, even for historical packed inputs.
            let mut id = &root;
            while !needed.contains_key(id) {
                needed.insert(id.clone(), (root.clone(), target));
                let Some(next) = p.retried.get(id) else {
                    break;
                };
                id = next;
            }
        }
        for (id, unit) in queued {
            if !p.retries.contains_key(&id) {
                continue;
            }
            let tested = if unit == "tester" {
                if !tests {
                    continue;
                }
                let Some(build) = proof::retry_build(self.hub, self.repo, &id).await? else {
                    p.retries.remove(&id);
                    continue;
                };
                if p.runs.get(&build) != Some(&id) {
                    p.retries.remove(&id);
                    continue;
                }
                if !selected.contains(&build) || !needed.contains_key(&id) {
                    continue;
                }
                Some(build)
            } else if needed.contains_key(&id) {
                None
            } else {
                // A producer can supersede an input between discovery and
                // dispatch. Keep deferred pins and unsequenced legacy work.
                if let Some(a) = p.builds.get(&id)
                    && a.seq != 0
                    && a.without.is_empty()
                    && p.latest_attempt(&a.unit, &a.version, &a.platform, None)
                        .is_some_and(|(latest, _)| *latest != id)
                    && !p.pinned_build(&id)
                {
                    p.retries.remove(&id);
                }
                continue;
            };
            // The producer can have accepted an ask whose answer was lost.
            // Until there is an answer, each tick asks under the same ID.
            let refused = p.refused_retries.get(&id).copied().unwrap_or_default();
            let draft = Draft::new(format!("req.{unit}.again"), json!({"id":id}))
                .v(if unit == "builder" { 2 } else { 1 })
                .id(digest(("again", &unit, &id, refused)));
            let reply = request_reply(self.hub, p.limits.ask_wait(), draft).await?;
            if reply.state == hgl_ai_kit::State::Refused {
                p.refused_retries.insert(id.clone(), refused + 1);
                // Each producer adds its own command after these words.
                let current = |why: &str| {
                    why.starts_with("build is still in force")
                        || why.starts_with("run is still in force")
                };
                if reply.reason.as_deref().is_some_and(current) {
                    p.retries.remove(&id);
                    // A legacy selection can still point at the start of
                    // the chain. It must yield on the same refusal.
                    let root = &needed[&id].0;
                    p.waiting.insert(root.clone(), root.clone());
                    p.waiting.insert(id.clone(), id);
                    continue;
                }
                let reason = format!("req.{unit}.again refused");
                if let Some(a) = p.builds.get(needed[&id].1) {
                    p.stalled.insert(a.unit.clone(), reason.clone());
                }
                bail!(reason);
            }
            let reply = reply.value.unwrap_or_default();
            let new = reply["id"]
                .as_str()
                .filter(|s| build_id(s))
                .context("missing retry id")?;
            p.retried.insert(id.clone(), new.into());
            if unit == "builder" {
                if side_roots.contains(&needed[&id].0) {
                    p.side_attempts.entry(new.into()).or_default();
                } else if !p.builds.contains_key(new) {
                    p.build_dispatches.entry(new.into()).or_insert(p.seq);
                }
            }
            p.retries.remove(&id);
            if let Some(build) = tested
                && !p.verdicts.contains_key(new)
            {
                p.select_run(&build, new);
            }
        }
        Ok(())
    }

    async fn manifest(
        &self,
        plan: &Plan,
        unit: &str,
        version: &str,
    ) -> Result<hgl_ai_kit::testing::player::UnitToml> {
        let text = self.landed_file(plan, unit, version, "unit.toml").await?;
        let value: toml::Value = toml::from_str(&text)?;
        self.schemas.check("file.unit.v1", &json!(value))?;
        let manifest: hgl_ai_kit::testing::player::UnitToml = value.try_into()?;
        ensure!(manifest.name == unit, "wrong manifest");
        Ok(manifest)
    }

    // A gate can prove platforms where this version is never installed.
    pub(crate) async fn target_manifest(
        &self,
        plan: &Plan,
        unit: &str,
        version: &str,
        platform: &str,
    ) -> Result<hgl_ai_kit::testing::player::UnitToml> {
        ensure!(
            plan.landed
                .get(unit)
                .and_then(|versions| versions.get(version))
                .is_some_and(|platforms| platforms.iter().any(|p| p == platform)),
            "{unit} {version} not landed on {platform}"
        );
        let manifest = self.manifest(plan, unit, version).await?;
        ensure!(
            manifest.platforms.iter().any(|p| p == platform),
            "unsupported platform {platform} for {unit} {version}"
        );
        Ok(manifest)
    }

    /// The stalled units whose version can be installed on each host that runs them: that of
    /// the stalled order, see `Plan::stalled_version`.
    /// Each with what an override takes now: the set does not see that a build was replaced.
    async fn fitting(&self, plan: &mut Plan) -> Map<String, Fit> {
        let mut fits = Map::new();
        let stalled: Vec<_> = plan.stalled.keys().cloned().collect();
        for unit in &stalled {
            let (Some(version), Some(platforms)) =
                (plan.stalled_version(unit), plan.targets.get(unit))
            else {
                continue;
            };
            let (version, platforms) = (&version.clone(), &platforms.clone());
            let mut all = true;
            for platform in platforms {
                let target = self.target_manifest(plan, unit, version, platform).await;
                all &= target.is_ok();
            }
            if !all {
                continue;
            }
            let passed = plan.builds.iter().filter(|(_, a)| {
                a.passed
                    && !a.without.is_empty()
                    && (&a.unit, &a.version) == (unit, version)
                    && platforms.contains(&a.platform)
            });
            let mut passed: Set<_> = passed.map(|(id, _)| id.clone()).collect();
            for platform in platforms {
                let last = plan.latest_attempt(unit, version, platform, None);
                passed.extend(last.filter(|(_, a)| a.passed).map(|(id, _)| id.clone()));
            }
            if unit == "release" {
                self.find_origins(plan, &passed).await;
            }
            let plan = &*plan;
            let (mut marked, mut refused) = (Set::new(), Map::new());
            for id in &passed {
                let a = &plan.builds[id];
                let op = Operation {
                    unit: unit.clone(),
                    version: version.clone(),
                    build: id.clone(),
                    host: String::new(),
                    prior: String::new(),
                };
                match self.build(plan, &op, &a.platform, &a.without).await {
                    Ok(_) if a.without.is_empty() => {}
                    Ok(_) => {
                        marked.insert(id.clone());
                    }
                    Err(e) => {
                        let replaced = e.downcast_ref::<Replaced>().filter(|r| r.retry());
                        let why = if let Some(r) = replaced {
                            Refused::Replaced(r.id.clone())
                        } else if let Some(r) = e.downcast_ref::<Spoilt>() {
                            Refused::Spoilt(r.id.clone())
                        } else {
                            Refused::Other
                        };
                        refused.insert(id.clone(), why);
                    }
                }
            }
            let of = (unit.as_str(), version.as_str());
            let fit = self.select(plan, of, platforms, &marked, refused);
            fits.insert(unit.clone(), fit.await);
        }
        fits
    }

    /// The build of each platform that an override can select now: the complete one before the
    /// marked ones, and of these the newest first. Packages must come from one tree.
    async fn select(
        &self,
        plan: &Plan,
        (unit, version): (&str, &str),
        platforms: &Set<String>,
        marked: &Set<String>,
        refused: Map<String, Refused>,
    ) -> Fit {
        let mut together = true;
        // Each tree that the packages so far can come from, with the first ones from it.
        let mut trees = vec![(Map::<String, String>::new(), Map::<String, String>::new())];
        for platform in platforms {
            let last = plan.latest_attempt(unit, version, platform, None);
            let complete = last.filter(|(id, a)| a.passed && !refused.contains_key(*id));
            let complete = complete.map(|(id, _)| id);
            let mut ids: Vec<_> = marked
                .iter()
                .map(|id| (&plan.builds[id], id))
                .filter(|(a, _)| a.platform == *platform)
                .map(|(a, id)| (a.seq, id))
                .collect();
            ids.sort_unstable();
            let ids = ids.into_iter().rev().map(|(_, id)| id);
            let ids: Vec<_> = complete.into_iter().chain(ids).collect();
            // Builder has the way of this platform, or makes its complete build again.
            if ids.is_empty() {
                together = false;
                continue;
            }
            let mut packages = Vec::new();
            for id in ids {
                if let Ok(package) = self.packed_versions(id).await {
                    packages.push((id, package));
                }
            }
            let mut longer: Vec<(Map<String, String>, Map<String, String>)> = Vec::new();
            for (tree, chosen) in &trees {
                for (id, package) in &packages {
                    let mut held = package.iter();
                    if held.any(|(unit, v)| tree.get(unit).is_some_and(|other| other != v)) {
                        continue;
                    }
                    let mut tree = tree.clone();
                    tree.extend(package.clone());
                    if longer.iter().all(|(known, _)| *known != tree) {
                        let mut chosen = chosen.clone();
                        chosen.insert(platform.clone(), (*id).clone());
                        longer.push((tree, chosen));
                    }
                }
            }
            trees = longer;
        }
        together &= !trees.is_empty();
        Fit {
            chosen: trees.into_iter().next().unwrap_or_default().1,
            refused,
            together,
        }
    }

    /// The contracts that the target consumes and no other unit is known to
    /// provide. An error holds the roll.
    async fn compatible(
        &self,
        op: &Operation,
        hosts: &Map<String, Host>,
        plan: &Plan,
    ) -> Result<Set<String>> {
        let platform = &hosts[&op.host].platform;
        let new = self
            .target_manifest(plan, &op.unit, &op.version, platform)
            .await?;
        let old = self.manifest(plan, &op.unit, &op.prior).await?;
        // No external requirement and no withdrawn contract means there
        // is no dependency on another unit's manifest.
        if new
            .consumes
            .iter()
            .chain(&old.provides)
            .all(|c| new.provides.contains(c))
        {
            return Ok(Set::new());
        }
        // Start from what the target needs of other units. A contract can
        // have alternative providers. Require one to be installed and check
        // every installed instance for readiness.
        let needs: Set<_> = new
            .consumes
            .iter()
            .filter(|c| !new.provides.contains(c) && !self.schemas.shared(c))
            .collect();
        let offered = |provides: &[String]| {
            needs
                .iter()
                .copied()
                .filter(|c| provides.contains(c))
                .collect::<Set<_>>()
        };
        let mut providers = Map::<_, Set<_>>::new();
        // A contract that a wanted, installed or kept version of another
        // unit provides must be installed.
        let mut known = Set::new();
        // The wanted ones whose `unit.toml` nobody has, and what each unit keeps.
        let mut unknown = Vec::new();
        let mut kept_by = Map::<_, Set<_>>::new();
        // A signed order narrows the proof, but does not waive readiness
        // of providers elsewhere in the fleet.
        for (name, version) in &plan.wanted {
            if *name == op.unit {
                continue;
            }
            let provides = match self.manifest(plan, name, version).await {
                Ok(target) => target.provides,
                Err(e) if files::absent(&e) => {
                    unknown.push((name, version, e));
                    Vec::new()
                }
                Err(e) => return Err(e),
            };
            providers.insert(name, offered(&provides));
        }
        let still_consumes = |name: &str, consumes: &[String]| -> Result<()> {
            for c in consumes {
                ensure!(
                    !old.provides.contains(c) || new.provides.contains(c),
                    "{name} still consumes {c}"
                );
            }
            Ok(())
        };
        let mut instances = Vec::new();
        for (key, host) in hosts {
            for (name, r) in &host.units {
                if *name == op.unit {
                    continue;
                }
                // A broken install can leave the version unknown. Once its flight has
                // ended, it holds no other roll for that. Either version of the flight can
                // be there, or the reported prior one kept beside them, so all count as
                // kept ones, and none as installed.
                let ended = plan.ended.get(key).map(Flight::op);
                if r.installed.is_none()
                    && let Some(over) = ended.filter(|over| over.unit == *name)
                {
                    for version in [&over.version, &over.prior].into_iter().chain(&r.prior) {
                        let kept = self.manifest(plan, name, version).await?;
                        let offers = offered(&kept.provides);
                        kept_by.entry(name).or_default().extend(&offers);
                        known.extend(offers);
                        still_consumes(name, &kept.consumes)?;
                    }
                    continue;
                }
                let installed = r.installed.as_deref();
                let installed = installed.context("unknown installed version")?;
                let installed = self.manifest(plan, name, installed).await?;
                // An untouched provider can satisfy the same contract, and
                // a wanted downgrade can hide one that is installed.
                // Discover all installed versions before checking any.
                providers
                    .entry(name)
                    .or_default()
                    .extend(offered(&installed.provides));
                let prior = match &r.prior {
                    Some(version) => Some(self.manifest(plan, name, version).await?),
                    None => None,
                };
                if let Some(prior) = &prior {
                    let offers = offered(&prior.provides);
                    kept_by.entry(name).or_default().extend(&offers);
                    known.extend(offers);
                }
                for other in std::iter::once(&installed).chain(prior.as_ref()) {
                    still_consumes(name, &other.consumes)?;
                }
                instances.push((name, installed.provides));
            }
            // It gets no order here, and nothing is kept to go back to.
            for (name, o) in &host.observed {
                if *name == op.unit {
                    continue;
                }
                let installed = self.manifest(plan, name, &o.version).await?;
                let offers = offered(&installed.provides);
                providers.entry(name).or_default().extend(offers);
                still_consumes(name, &installed.consumes)?;
                instances.push((name, installed.provides));
            }
        }
        // Such a version can drop what the unit provides now. It holds nobody else.
        for (name, version, e) in unknown {
            let mut offers = providers[name]
                .iter()
                .chain(kept_by.get(name).into_iter().flatten());
            if let Some(contract) = offers.next() {
                bail!(
                    "cannot tell if {name} {version}, which is wanted, provides {contract}: {e:#}"
                );
            }
        }
        known.extend(providers.values().flatten().copied());
        let mut missing = known.clone();
        for (name, provides) in instances {
            for c in &providers[name] {
                ensure!(provides.contains(c), "{name} does not yet provide {c}");
                missing.remove(c);
            }
        }
        if let Some(contract) = missing.first() {
            bail!("missing provider for {contract}");
        }
        // A reader can land before its provider. Notes and files that a
        // person writes never have one.
        Ok(needs.difference(&known).map(|c| (*c).clone()).collect())
    }
}

/// The pin of a unit, if it is in force.
pub(crate) fn pin<'r>(rules: &'r Value, unit: &str, now: &str) -> Option<&'r Value> {
    let pin = rules["pins"].get(unit).filter(|pin| !pin.is_null())?;
    let ended = pin["until"].as_str().is_some_and(|end| end <= now);
    (!ended).then_some(pin)
}

pub(crate) enum RollbackPin {
    Confirmed,
    Conflict,
    Set(Value),
}

/// Status and the agent must agree on which manual decisions block a rollback.
pub(crate) fn rollback_pin(
    rules: &Value,
    f: &Flight,
    r: &Record,
    now: &str,
) -> Result<RollbackPin> {
    let op = f.op();
    let at =
        utc_stamp(hgl_ai_kit::Time::from_timestamp_micros(r.since_us).context("invalid time")?);
    let wanted = json!({"version":op.prior,"build":f.prior_build,"reason":r.rollback_reason(),"by":"deploy","at":at});
    if let Some(current) = pin(rules, &op.unit, now) {
        if *current == wanted {
            return Ok(RollbackPin::Confirmed);
        }
        if current["by"] != "deploy" && string(&current["at"]) >= at.as_str() {
            let restored = current["version"] == op.prior && current["build"] == f.prior_build;
            return Ok(if restored {
                RollbackPin::Confirmed
            } else {
                RollbackPin::Conflict
            });
        }
    }
    Ok(RollbackPin::Set(wanted))
}

pub(crate) fn allowed(op: &Operation, r: &Record, rules: &Value, now: &str) -> Result<()> {
    ensure!(
        !r.failed_builds.contains(&op.build),
        "{} failed before",
        op.build
    );
    if let Some(pin) = pin(rules, &op.unit, now) {
        ensure!(
            pin["version"] == op.version && (pin["build"].is_null() || pin["build"] == op.build),
            "{} pinned",
            op.unit
        );
    }
    Ok(())
}

#[async_trait::async_trait]
impl Unit for Deploy {
    async fn checks(&self, ctx: &Ctx) -> Vec<hgl_ai_kit::Check> {
        use hgl_ai_kit::Check;
        let Ok((plan, _)) = Plan::load(ctx.hub.as_ref()).await else {
            return vec![Check::fail(
                "deploy-set",
                "unreadable release set",
                "check deploy status",
            )];
        };
        let mut checks = vec![];
        let installer = self.options.installer.as_deref();
        if !installer.is_some_and(std::path::Path::is_file) {
            checks.push(Check::warn(
                "rights",
                "no installer is there, so only an override rolls",
                "set `installer` in [deploy] of the service, see units/deploy/README.md",
            ));
        }
        if plan.hold.held || plan.hold.refused.is_some() {
            let now = if plan.hold.held {
                "only an override rolls"
            } else {
                "rolls go on"
            };
            let refused = plan.hold.refused.iter();
            let refused: String = refused.map(|why| format!(", {why}")).collect();
            checks.push(Check::warn(
                "held",
                format!("held is {}: {now}{refused}", plan.hold.held),
                "set `held` in [deploy] of the service's host file, no restart is needed",
            ));
        }
        let mut documents = vec![("set".to_owned(), prune::size(&plan), plan.limits.clone())];
        for host in plan.health.active.keys() {
            if let Some(d) = ctx.hub.doc_get(&host_key(host)).await.ok().flatten() {
                let limits = serde_json::from_value(d.value["limits"].clone()).unwrap_or_default();
                documents.push((host.clone(), prune::size(d.value), limits));
            }
        }
        for (name, bytes, limits) in documents {
            checks.push(match &limits.refused {
                None => Check::ok(format!("{name}-limits"), limits.to_string()),
                Some(why) => Check::warn(
                    format!("{name}-limits"),
                    format!("{why}. Still in force: {}", limits.values),
                    "correct [deploy.limits] in the host file, no restart is needed",
                ),
            });
            let warn = Limits::bytes(limits.warn);
            if let Some(bytes) = bytes.ok().filter(|n| *n > warn) {
                checks.push(Check::warn(
                    format!("{name}-size"),
                    format!(
                        "{bytes} bytes, above limit warn {} ({warn} bytes), the hub refuses more than {}",
                        limits.warn,
                        hgl_ai_kit::hub::nats::MAX_DOC_BYTES
                    ),
                    "repair unreadable host reports or delete those of retired hosts, then see Limits in units/deploy/README.md",
                ));
            }
        }
        for (host, conditions) in plan.health.active {
            for condition in conditions {
                checks.push(Check::warn(
                    format!("{host}-{condition}"),
                    format!("deployment on {host} needs attention"),
                    "hgl-ai deploy status: `ways` names the command",
                ));
            }
        }
        checks
    }
    async fn handle(&self, ctx: &Ctx, m: &Message) -> Handled {
        let kind = &m.env.kind;
        let (contract, versions) = match kind.as_str() {
            "evt.bridge.drain" => (kind.as_str(), 2..=2),
            "evt.builder.built" => (kind.as_str(), 1..=2),
            up if up.ends_with(".up") => ("up", 1..=1),
            _ => (kind.as_str(), 1..=1),
        };
        if !versions.contains(&m.env.v)
            || self
                .schemas
                .check(&format!("{contract}.v{}", m.env.v), &m.body)
                .is_err()
            || (kind == "evt.builder.built"
                && (proof::check_asker(&m.body).is_err()
                    || (m.env.v == 1 && !m.body["notify_parts"].is_null())))
            || (kind == "evt.lander.landed"
                && m.env
                    .about
                    .as_ref()
                    .and_then(|a| a.head.as_deref())
                    .is_none_or(|s| s.bytes().all(|c| c == b'0')))
            || (kind == "evt.bridge.drain"
                && m.env.sender != format!("bridge.{}", string(&m.body["host"])))
        {
            return Handled::Refused("invalid event".into());
        }
        match self.event(ctx.hub.as_ref(), m).await {
            Ok(()) => Handled::Done,
            Err(e) => Handled::Stuck(e.to_string()),
        }
    }
    async fn request(&self, ctx: &Ctx, m: &Message) -> Reply {
        match admitted(|| self.order(ctx.hub.as_ref(), m)).await {
            Ok(()) => Reply::accepted(),
            Err(e) => Reply::refused(e.to_string()),
        }
    }
    async fn way_or_later(&self, ctx: &Ctx, m: &Message, ov: &Override) -> Option<WayOutcome> {
        if ov.way != "end" {
            return Some(self.way(ctx, m, ov).await);
        }
        match admitted(|| self.end(ctx.hub.as_ref(), m)).await {
            Ok(outcome) => outcome,
            // It says nothing of the flight, and the request comes again.
            Err(e) if passing(&e) => None,
            Err(e) => Some(WayOutcome::Refused(e.to_string())),
        }
    }
    async fn way(&self, ctx: &Ctx, m: &Message, ov: &Override) -> WayOutcome {
        let result: Result<_> = admitted(|| async {
            ensure!(
                ov.way == "roll" && m.env.sender == "operator",
                "unknown way"
            );
            self.schemas.check("override.deploy.v1", &m.body)?;
            let (unit, version) = string(&m.body["item"]["id"])
                .split_once('@')
                .context("expected UNIT@VERSION")?;
            let builds: Map<String, String> = m
                .body
                .get("builds")
                .map(|b| serde_json::from_value(b.clone()))
                .transpose()?
                .unwrap_or_default();
            let h = ctx.hub.as_ref();
            let (mut p, rev) = self.load(h).await?;
            let proof = self.proof(h);
            let landed = p
                .landed
                .get(unit)
                .and_then(|m| m.get(version))
                .context("not landed")?;
            // The gate can prove platforms where no host runs the unit. Only
            // the hosts' own platforms need a build.
            let mut targets = Set::new();
            for key in h.doc_keys("doc.deploy.host.").await? {
                let host = proof.host(&key).await?;
                if host.units.contains_key(unit) {
                    proof
                        .target_manifest(&p, unit, version, &host.platform)
                        .await?;
                    targets.insert(host.platform);
                }
            }
            ensure!(!targets.is_empty(), "no host runs {unit}");
            if !builds.is_empty() {
                let unnamed: Vec<_> = targets
                    .iter()
                    .filter(|platform| !builds.contains_key(*platform))
                    .cloned()
                    .collect();
                ensure!(
                    unnamed.is_empty(),
                    "name a build for {}",
                    unnamed.join(", ")
                );
                // A build named for another platform is checked, too.
                for platform in builds.keys() {
                    ensure!(
                        landed.contains(platform),
                        "{unit} {version} not landed on {platform}"
                    );
                    targets.insert(platform.clone());
                }
            }
            let mut selected = Map::new();
            let mut skipped = vec![
                "contract order".to_string(),
                "pin and previous failure checks".into(),
                "the wait for its rights on the hub".into(),
            ];
            if unit == "release" {
                // The packages can be newer than the last tick.
                let mut packages = Set::new();
                for platform in &targets {
                    let (id, _) = p.artifact(unit, version, platform, builds.get(platform))?;
                    packages.insert(id.to_owned());
                }
                proof.find_origins(&mut p, &packages).await;
            }
            for platform in &targets {
                let (id, a) = p.artifact(unit, version, platform, builds.get(platform))?;
                proof
                    .build(
                        &p,
                        &Operation {
                            unit: unit.into(),
                            version: version.into(),
                            build: id.into(),
                            host: String::new(),
                            prior: String::new(),
                        },
                        platform,
                        &a.without,
                    )
                    .await?;
                selected.insert(platform.clone(), id.to_owned());
                skipped.push(format!("release tests of {id} on {platform}"));
                skipped.extend(a.without.iter().map(|step| format!("{id} without {step}")));
            }
            if unit == "release" {
                proof.check_together(&selected).await?;
            }
            self.queue(
                h,
                m,
                (p, rev),
                Roll {
                    unit: unit.into(),
                    version: version.into(),
                    builds: selected,
                    force: Some(m.env.id.clone()),
                    ..Default::default()
                },
            )
            .await?;
            Ok(Changed {
                set_aside: skipped,
                ..Changed::default()
            })
        })
        .await;
        match result {
            Ok(c) => WayOutcome::Done(c),
            Err(e) => WayOutcome::Refused(e.to_string()),
        }
    }
}

const OVERRIDE_WAYS: [&str; 4] = ["roll", "end", SKIP, UNSKIP];
const MAX_REASON_CHARS: usize = 4096;

const OVERRIDE_USAGE: &str = "\
usage: hgl-ai deploy override WAY ITEM --reason TEXT [--thread ID] [--id ID]
  roll UNIT@VERSION [--build BUILD ...]   roll a landed version past a missing or failed proof
  end FLIGHT                              end a flight whose unit is broken or whose host is gone
  skip MESSAGE                            set a stuck message aside
  unskip MESSAGE                          give a set-aside message again";

const COMMAND_USAGE: &str = "expected deploy status, deploy rollback UNIT, \
    deploy override [roll UNIT@VERSION | end FLIGHT | skip MESSAGE | unskip MESSAGE], \
    or restart HOST";

/// `deploy override` (or bare `override`) alone lists the unit's override ways offline.
pub fn override_ways(args: &[String]) -> Option<Done> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    if matches!(words.as_slice(), ["deploy", "override"] | ["override"]) {
        let text = format!("{OVERRIDE_USAGE}\n");
        Some(Done::new(json!(OVERRIDE_WAYS), text))
    } else {
        None
    }
}

fn override_usage(why: impl std::fmt::Display) -> anyhow::Error {
    Usage(format!("{why}\n{OVERRIDE_USAGE}")).into()
}

fn skip_override_draft(way: &str, args: &[&str]) -> Result<Draft> {
    let [message, options @ ..] = args else {
        return Err(override_usage(format!("{way} needs a message")));
    };
    if !is_id(message) {
        return Err(override_usage(format!("{message:?} is not a message id")));
    }
    let (mut reason, mut thread, mut id) = (None, None, None);
    let mut rest = options;
    while let [flag, tail @ ..] = rest {
        let slot = match *flag {
            "--reason" => &mut reason,
            "--thread" => &mut thread,
            "--id" => &mut id,
            _ => return Err(override_usage(format!("unknown override option {flag:?}"))),
        };
        let [value, tail @ ..] = tail else {
            return Err(override_usage(format!("{flag} needs a value")));
        };
        if value.starts_with("--") {
            return Err(override_usage(format!("{flag} needs a value")));
        }
        if slot.replace(*value).is_some() {
            return Err(override_usage(format!("{flag} is given twice")));
        }
        rest = tail;
    }
    let reason = reason
        .filter(|r| !r.trim().is_empty())
        .ok_or_else(|| override_usage("--reason required"))?;
    if reason.chars().count() > MAX_REASON_CHARS {
        let why = format!("--reason is over {MAX_REASON_CHARS} characters");
        return Err(override_usage(why));
    }
    if let Some(id) = id.filter(|id| !is_id(id)) {
        return Err(override_usage(format!("--id {id:?} is not a request id")));
    }
    let mut body = json!({ "way": way, "item": { "id": message }, "reason": reason });
    if let Some(thread) = thread {
        body["thread"] = json!(thread);
    }
    let ov: Override = serde_json::from_value(body.clone())?;
    ov.check().map_err(override_usage)?;
    if let Err(why) = Schemas::built()?.check("override.deploy.v1", &body) {
        let detail = match thread {
            Some(t) => format!("{why} (check --thread {t:?})"),
            None => why.to_string(),
        };
        return Err(override_usage(detail));
    }
    let mut draft = Draft::new("req.deploy.override", body);
    if let Some(id) = id {
        draft = draft.id(id);
    }
    Ok(draft)
}

async fn rollback_command(h: &dyn Hub, unit: &str) -> Result<Value> {
    let mut pair = None;
    for key in h.doc_keys("doc.deploy.host.").await? {
        let d = h.doc_get(&key).await?.context("missing report")?;
        let r = &d.value["units"][unit];
        // One that the host's settings no longer hold has no version to go back
        // from, and gets no order (`Proof::host`).
        let left = !r.is_null() && serde_json::from_value::<Record>(r.clone())?.left();
        if !r.is_null() && !left {
            let version = r["prior"].as_str().context("no previous version")?;
            let installed = r["installed"].as_str();
            let prior = installed.context("unknown installed version")?;
            let body = json!({ "unit": unit, "version": version, "prior": prior });
            ensure!(
                pair.as_ref().is_none_or(|p| *p == body),
                "hosts disagree on rollback, `hgl-ai deploy override roll {unit}@VERSION \
                 --reason TEXT` names one version for all"
            );
            pair = Some(body);
        }
    }
    let body = pair.context("unknown unit")?;
    ask(h, ask_wait(h).await, Draft::new("req.deploy.roll", body)).await
}

async fn roll_override_command(h: &dyn Hub, target: &str, flags: &[&str]) -> Result<Value> {
    let (pairs, rest) = flags.as_chunks::<2>();
    ensure!(rest.is_empty(), "missing option value");
    let body = json!({ "way": "roll", "item": { "id": target } });
    let mut draft = Draft::new("req.deploy.override", body);
    let mut builds = Map::new();
    for &[flag, value] in pairs {
        match flag {
            "--build" => {
                ensure!(build_id(value), "invalid build");
                let key = format!("doc.builder.build.{value}");
                let d = h.doc_get(&key).await?.context("unknown build")?;
                let prev = builds.insert(proof::platform(&d.value), value);
                ensure!(prev.is_none(), "duplicate platform");
            }
            "--reason" => draft.body["reason"] = json!(value),
            "--thread" => draft.body["thread"] = json!(value),
            "--id" => draft = draft.id(value),
            _ => bail!("unknown override option"),
        }
    }
    let reason = string(&draft.body["reason"]);
    ensure!(!reason.trim().is_empty(), "--reason required");
    if !builds.is_empty() {
        draft.body["builds"] = json!(builds);
    }
    ask(h, ask_wait(h).await, draft).await
}

async fn end_override_command(h: &dyn Hub, flight: &str, flags: &[&str]) -> Result<Value> {
    let (pairs, rest) = flags.as_chunks::<2>();
    ensure!(rest.is_empty(), "missing option value");
    let mut body = json!({ "way": "end", "item": { "id": flight } });
    let mut id = hgl_ai_kit::hub::new_id();
    for &[flag, value] in pairs {
        match flag {
            "--reason" => body["reason"] = json!(value),
            "--thread" => body["thread"] = json!(value),
            "--id" => id = value.into(),
            _ => bail!("unknown override option"),
        }
    }
    let reason = string(&body["reason"]);
    ensure!(!reason.trim().is_empty(), "--reason required");
    let draft = Draft::new("req.deploy.override", body).id(&id);
    match ask(h, ask_wait(h).await, draft).await {
        // It is taken, or will be. Asked again under this ID, it is not another.
        Err(e) if e.is::<NoAnswer>() => Ok(json!({ "id": id, "state": "pending" })),
        Ok(done) => Ok(json!({ "id": id, "state": "done", "result": done })),
        Err(e) => Err(e),
    }
}

pub async fn command(h: &dyn Hub, args: &[String]) -> Result<Value> {
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    match words.as_slice() {
        ["deploy", "status", flags @ ..] => {
            let filter = status::StatusFilter::parse(flags)?;
            status::query(h, &filter).await
        }
        ["deploy", "rollback", unit] => rollback_command(h, unit).await,
        ["deploy", "override"] | ["override"] => Ok(json!(OVERRIDE_WAYS)),
        ["deploy", "override", "roll", target, flags @ ..] => {
            roll_override_command(h, target, flags).await
        }
        ["deploy", "override", "end", flight, flags @ ..] => {
            end_override_command(h, flight, flags).await
        }
        ["deploy", "override", way @ (SKIP | UNSKIP), rest @ ..]
        | ["override", way @ (SKIP | UNSKIP), rest @ ..] => {
            let draft = skip_override_draft(way, rest)?;
            ask(h, ask_wait(h).await, draft).await
        }
        ["restart", host] => restart::request(h, host).await,
        _ => Err(Usage(COMMAND_USAGE.into()).into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt as _;
    use hgl_ai_kit::command::{Command, Ctx as CliCtx, EXIT_OK, run as run_cli};
    use hgl_ai_kit::hub::memory::MemoryHub;

    struct OfflineOnly;

    impl Command for OfflineOnly {
        fn unit(&self) -> &str {
            "deploy"
        }
        fn version(&self) -> &str {
            "0.1.0"
        }
        fn run(&self, ctx: &CliCtx) -> Result<Done> {
            override_ways(&ctx.args).context("would connect to hub")
        }
    }

    fn words(args: &[&str]) -> Vec<String> {
        args.iter().map(|a| (*a).to_owned()).collect()
    }

    fn call_offline(args: &[String]) -> (i32, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let mut input = std::io::empty();
        let code = run_cli(&OfflineOnly, args, &mut input, &mut out, &mut err);
        let out = String::from_utf8(out).unwrap();
        let err = String::from_utf8(err).unwrap();
        (code, out, err)
    }

    #[tokio::test(start_paused = true)]
    async fn override_ways_lists_all_ways_offline_as_text_and_json() {
        let expected = json!(["roll", "end", "skip", "unskip"]);

        let (code, plain, err) = call_offline(&words(&["deploy", "override"]));
        assert_eq!(code, EXIT_OK);
        assert!(err.is_empty(), "{err}");
        assert!(plain.contains("usage: hgl-ai deploy override"), "{plain}");
        for way in ["roll", "end", "skip", "unskip"] {
            assert!(plain.contains(way), "{plain}");
        }

        let (code, bare, err) = call_offline(&words(&["override"]));
        assert_eq!(code, EXIT_OK);
        assert!(err.is_empty(), "{err}");
        assert_eq!(bare, plain);

        for args in [
            words(&["deploy", "override", "--json"]),
            words(&["override", "--json"]),
        ] {
            let (code, out, err) = call_offline(&args);
            assert_eq!(code, EXIT_OK);
            assert!(err.is_empty(), "{err}");
            let parsed: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(parsed, expected);
        }

        for other in [
            words(&[]),
            words(&["deploy"]),
            words(&["deploy", "status"]),
            words(&["deploy", "override", "skip", "m1", "--reason", "stuck"]),
        ] {
            assert!(override_ways(&other).is_none(), "{other:?}");
        }

        let (mem, _clock) = MemoryHub::scripted();
        let hub = mem.connect("operator");
        let deploy_ov = words(&["deploy", "override"]);
        let bare_ov = words(&["override"]);
        assert_eq!(command(&hub, &deploy_ov).await.unwrap(), expected);
        assert_eq!(command(&hub, &bare_ov).await.unwrap(), expected);
    }

    #[tokio::test(start_paused = true)]
    async fn skip_and_unskip_validate_arguments_before_sending() {
        let (mem, _clock) = MemoryHub::scripted();
        mem.only("req.deploy.override", &["operator"]);
        let hub = mem.connect("operator");
        for line in [
            "deploy override skip",
            "deploy override unskip",
            "override skip",
            "deploy override skip bad.id --reason stuck",
            "deploy override skip msg-1",
            "deploy override skip msg-1 --reason",
            "deploy override skip msg-1 --reason a --thread",
            "deploy override skip msg-1 --reason a --id",
            "deploy override skip msg-1 --reason a --reason b",
            "deploy override skip msg-1 --reason a --thread q-0123abcd --thread q-0123abcd",
            "deploy override skip msg-1 --reason a --id r1 --id r2",
            "deploy override skip msg-1 --build 20261218-021505-7f3a05 --reason a",
            "deploy override skip msg-1 --reason a --id bad.id",
            "deploy override skip msg-1 --reason a --thread not-a-thread",
            "deploy override skip msg-1 --reason --id",
            "deploy override unskip msg-1 --reason --thread",
            "deploy override skip msg-1 --reason --id r1",
            "deploy override skip msg-1 --thread --reason stuck",
            "deploy override skip msg-1 --id --reason stuck",
        ] {
            let args: Vec<String> = line.split(' ').map(str::to_owned).collect();
            let err = command(&hub, &args).await.unwrap_err();
            assert!(err.is::<Usage>(), "{line}: {err:#}");
        }

        let empty_id = words(&["deploy", "override", "unskip", "", "--reason", "stuck"]);
        let blank_reason = words(&["deploy", "override", "unskip", "m", "--reason", "   "]);
        let mut long_id = words(&["deploy", "override", "skip", "m", "--reason", "stuck"]);
        long_id[3] = "x".repeat(161);
        let mut long_reason = words(&["deploy", "override", "skip", "m", "--reason", "r"]);
        long_reason[5] = "r".repeat(MAX_REASON_CHARS + 1);
        for args in [empty_id, blank_reason, long_id, long_reason] {
            let err = command(&hub, &args).await.unwrap_err();
            assert!(err.is::<Usage>(), "{args:?}: {err:#}");
        }

        let max_reason = "r".repeat(MAX_REASON_CHARS);
        let ok = skip_override_draft(SKIP, &["msg-1", "--reason", &max_reason]);
        assert!(ok.is_ok(), "{ok:?}");

        let bogus = words(&["deploy", "override", "bogus"]);
        let err = command(&hub, &bogus).await.unwrap_err();
        assert!(err.is::<Usage>(), "{err:#}");
        let msg = err.to_string();
        assert!(msg.contains("skip MESSAGE"), "{msg}");
        assert!(msg.contains("unskip MESSAGE"), "{msg}");
    }

    #[tokio::test(start_paused = true)]
    async fn skip_and_unskip_send_validated_override_requests() {
        let (mem, _clock) = MemoryHub::scripted();
        mem.only("req.deploy.override", &["operator"]);
        let operator = mem.connect("operator");
        let deploy_hub = mem.connect("deploy");
        let mut reqs = deploy_hub.requests("deploy").await.unwrap();
        let schemas = Schemas::built().unwrap();

        let msg = "01JFH7000000000000000000E1";
        let skip_args = words(&["deploy", "override", "skip", msg, "--reason", "stuck"]);
        let (res, seen) = tokio::join!(command(&operator, &skip_args), async {
            let req = reqs.next().await.unwrap().unwrap();
            let m = req.message.as_ref().unwrap().clone();
            let reply = Reply::done().body(&m.env.id);
            deploy_hub.answer(&m, reply).await.unwrap();
            req.ack().await.unwrap();
            m
        });
        assert_eq!(res.unwrap(), Value::Null);
        assert_eq!(seen.env.kind, "req.deploy.override");
        assert_eq!(seen.env.v, 1);
        schemas.check("override.deploy.v1", &seen.body).unwrap();
        let want = json!({ "way": "skip", "item": { "id": msg }, "reason": "stuck" });
        assert_eq!(seen.body, want);

        let mut unskip_args = words(&["deploy", "override", "unskip", msg, "--reason", "retry"]);
        unskip_args.extend(words(&["--thread", "q-0123abcd", "--id", "req-unskip-1"]));
        let (res, seen) = tokio::join!(command(&operator, &unskip_args), async {
            let req = reqs.next().await.unwrap().unwrap();
            let m = req.message.as_ref().unwrap().clone();
            let reply = Reply::done().body(&m.env.id);
            deploy_hub.answer(&m, reply).await.unwrap();
            req.ack().await.unwrap();
            m
        });
        assert_eq!(res.unwrap(), Value::Null);
        assert_eq!(seen.env.kind, "req.deploy.override");
        assert_eq!(seen.env.v, 1);
        assert_eq!(seen.env.id, "req-unskip-1");
        schemas.check("override.deploy.v1", &seen.body).unwrap();
        let want = json!({
            "way": "unskip",
            "item": { "id": msg },
            "reason": "retry",
            "thread": "q-0123abcd",
        });
        assert_eq!(seen.body, want);

        let mut bare_args = words(&["override", "skip", "msg-2", "--reason", "bare form"]);
        bare_args.extend(words(&["--id", "req-bare-1"]));
        let (res, seen) = tokio::join!(command(&operator, &bare_args), async {
            let req = reqs.next().await.unwrap().unwrap();
            let m = req.message.as_ref().unwrap().clone();
            let reply = Reply::refused("not set aside");
            let body = reply.body(&m.env.id);
            deploy_hub.answer(&m, body).await.unwrap();
            req.ack().await.unwrap();
            m
        });
        assert_eq!(seen.env.id, "req-bare-1");
        let err = res.unwrap_err().to_string();
        assert!(err.contains("not set aside"), "{err}");
    }
}
