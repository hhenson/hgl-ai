use super::*;
use kit::{Check, Ctx, Override, Service, Unit, WayOutcome};
use sha2::{Digest, Sha256};

pub(super) struct RunRequest {
    pub msg: Message,
    /// The seat that has the turn which the request names, as its document says.
    pub seat: Option<String>,
    /// None: another bridge of this host has the seat's lock.
    pub reply: oneshot::Sender<Option<Reply>>,
}

const UNCONFIRMED: &str = "cannot confirm outcome at serving bridge";

/// A read may span several passes. Only the seat loop polls it, and
/// each reply is consumed once for the revision it was started against.
#[derive(Default)]
pub(super) struct RulesCheck {
    revision: u64,
    read: Option<futures::future::BoxFuture<'static, Result<bool>>>,
}

impl RulesCheck {
    async fn current(&mut self, bus: &Bus, revision: u64, until: Option<Time>) -> Result<bool> {
        if self.revision != revision {
            self.read = None;
            self.revision = revision;
        }
        let read = self.read.get_or_insert_with(|| {
            let bus = bus.clone();
            Box::pin(async move { dispatch::current(&bus, revision).await })
        });
        let result = if let Some(until) = until {
            let clock = bus.hub.clock();
            tokio::select! {
                biased;
                result = read => result,
                () = clock.until(until) => return Ok(false),
            }
        } else {
            read.await
        };
        self.read = None;
        result
    }
}

/// The lock file that a bridge holds while it ends its last turns beside a new one
/// (hgl-ai#4089).
const FINISHING: &str = "bridge.finishing";

/// The task of the seat loop. It ends with the last that holds this: the request service,
/// and beside it a [`serve`], whose loop outlives that service.
struct SeatTask(tokio::task::AbortHandle);

struct Inbox {
    requests: mpsc::Sender<RunRequest>,
    task: Arc<SeatTask>,
    bus: Bus,
    shown: tuning::Shown,
    programs: program::Programs,
    accounts: accounts::Shown,
    load: load::Load,
    room: host::Room,
    repositories: repositories::Repositories,
    flow: flow::Shown,
    waiting: passed::Waiting,
    claims: claims::Shown,
    ways: ways::Ways,
    /// What the start did to a drain record that could not be read.
    rebuilt: Option<String>,
}

impl Drop for SeatTask {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[async_trait::async_trait]
impl Unit for Inbox {
    async fn checks(&self, _: &Ctx) -> Vec<Check> {
        let seats = if self.task.0.is_finished() {
            Check::fail("seats", "seat loop stopped", "restart the bridge")
        } else {
            Check::ok("seats", "watching rules")
        };
        let mut checks = vec![
            seats,
            self.shown.check(),
            self.programs.check(),
            self.load.check(),
            self.room.check(),
            self.repositories.check(),
            self.waiting.check(),
            self.claims.check(),
            self.waiting
                .check_seats(self.bus.host().unwrap_or_default()),
        ];
        let seats = self.waiting.seat_count();
        match self.bus.hub.note_readers().await {
            Ok(readers) => {
                let readers = readers
                    .iter()
                    .filter(|(reader, filter)| bound::reader_seat(reader, filter).is_some())
                    .count();
                checks.push(Check::ok(
                    "note-readers",
                    format!("{readers} seat note readers, {seats} seats"),
                ));
            }
            Err(error) => checks.push(Check::warn(
                "note-readers",
                format!("{seats} seats, reader count unavailable: {error}"),
                "check access to the note stream",
            )),
        }
        checks.extend(self.programs.formatter().await);
        match follow::health(&self.bus.direct()).await {
            Ok(check) => checks.extend(check),
            Err(_) => checks.push(Check::warn(
                "follow-check",
                "Cannot read outstanding branch checks",
                "Check access to bridge documents",
            )),
        }
        checks.extend(self.accounts.checks());
        checks.extend(self.flow.warning());
        checks.extend(self.bus.link.as_ref().and_then(outage::Link::room_check));
        checks.extend(self.rebuilt.as_ref().map(|what| {
            let fix = "nothing for the record itself: it can be read again";
            Check::warn("drains", what, fix)
        }));
        checks
    }

    /// A bind is for the bridge of the host that it names.
    async fn request_host(&self, _: &Ctx, msg: &Message) -> kit::hub::Result<Option<String>> {
        if msg.env.kind != "req.bridge.bind"
            || self.bus.check("req.bridge.bind.v1", &msg.body).is_err()
        {
            return Ok(None);
        }
        Ok(msg.body["host"].as_str().map(str::to_owned))
    }

    async fn way_or_later(&self, _: &Ctx, msg: &Message, ov: &Override) -> Option<WayOutcome> {
        self.ways.go(msg, ov).await
    }

    async fn request(&self, _: &Ctx, msg: &Message) -> Reply {
        let mut seat = None;
        if msg.env.kind != "req.bridge.bind" {
            if !routing::valid(&self.bus, msg) {
                return Reply::refused("invalid run request");
            }
            match routing::route(&self.bus, msg).await {
                Ok(routing::Route::Answered(reply)) => return reply,
                Err(_) => return Reply::refused(UNCONFIRMED),
                Ok(routing::Route::Here(of)) => seat = of,
            }
        }
        let (reply, rx) = oneshot::channel();
        let _ = self
            .requests
            .send(RunRequest {
                msg: msg.clone(),
                seat,
                reply,
            })
            .await;
        match rx.await {
            Ok(Some(reply)) => reply,
            Ok(None) => {
                let host = self.bus.host().unwrap_or_default();
                let asked = routing::ask(&self.bus, host, msg).await;
                asked.unwrap_or_else(|_| Reply::refused(UNCONFIRMED))
            }
            // A bind is answered by its document: the loop may have written it.
            Err(_) if msg.env.kind == "req.bridge.bind" => match bind_written(&self.bus, msg).await
            {
                Ok(true) => Reply::done(),
                Ok(false) => Reply::refused("seat loop stopped before the bind was written"),
                Err(_) => Reply::refused("seat loop stopped: the outcome is not known"),
            },
            Err(_) => Reply::refused("seat loop stopped"),
        }
    }
}

/// Whether a bind's step is written in its document. An error: that is not known, as
/// where the document cannot be read or is another seat's.
pub(super) async fn bind_written(bus: &Bus, msg: &Message) -> Result<bool> {
    let worker: kit::hub::Seat = serde_json::from_value(msg.body["worker"].clone())?;
    let name = seat::key(&worker)?;
    let Some(doc) = bound::readable(bus, &name).await? else {
        return Ok(false);
    };
    let list = |field: &str| bindings::list(&doc.value, field).to_vec();
    Ok(if msg.body["void"] == true {
        list("voided").contains(&msg.body["number"])
    } else {
        list("bindings")
            .iter()
            .any(|b| b["step"] == msg.body["step"] && bindings::asked(b, &msg.body))
    })
}

/// The next signal to stop. After the last one there is none.
pub(super) async fn asked(signals: &mut (impl Stream<Item = ()> + Unpin)) {
    if signals.next().await.is_none() {
        std::future::pending().await
    }
}

/// Serve until a signal, and then until the last turn has ended ([`leaving`]). A second
/// signal cuts the turns short.
pub(super) async fn serve(
    locks: &mut Locks,
    hub: Arc<dyn Hub>,
    opts: Options,
    boot: Boot,
    mut signals: impl Stream<Item = ()> + Unpin,
) -> Result<()> {
    let finishing = opts.data_dir.join(FINISHING);
    let mut started = tokio::select! {
        started = start(hub, opts, boot) => started?,
        () = asked(&mut signals) => return Ok(()),
    };
    tokio::select! {
        biased;
        () = asked(&mut signals) => {}
        // Before the service's own end, which the loop's end brings about.
        why = started.link.ended() => {
            // A request that still runs is cut short: its loop is gone.
            started.link.cut();
            started.running.stop_unless(std::future::ready(())).await;
            let _ = started.ended.await;
            return Err(stopped(why));
        }
        // The service's end closes its status channel, which ends this wait.
        _ = started.running.wait(|_| false) => {
            started.link.cut();
            let _ = started.ended.await;
            started.running.join().await.context("the request service stopped")?;
            anyhow::bail!("the request service stopped")
        }
    }
    locks.finishing = lock::try_exclusive(&finishing).unwrap_or_else(|error| {
        tracing::warn!("{FINISHING} cannot be taken: {error}");
        None
    });
    started.leave(locks, signals).await
}

fn stopped(why: kit::HubError) -> anyhow::Error {
    anyhow::Error::new(why).context("the seat loop stopped")
}

impl Started {
    /// Let the idle seats and `bridge.lock` go, and wait for the last turn.
    async fn leave(
        self,
        locks: &mut Locks,
        mut signals: impl Stream<Item = ()> + Unpin,
    ) -> Result<()> {
        let Self {
            running,
            link,
            stops,
            task: _task,
            documents,
            ended,
        } = self;
        // Where no turn runs, a hub that does not answer is not waited for any more: the
        // call that the loop waits in gives up, and `given` ends with the loop.
        link.stop();
        let leaves = async {
            let (done, given) = oneshot::channel();
            let _ = stops.send(Stop::Leave(done)).await;
            // At once, beside the loop's own step: what the service would still take, that
            // loop answers no more. A request that takes long goes back to the hub, for the
            // next bridge.
            let (let_go, service) = tokio::join!(given, running.stop_in_time_unless(link.forced()));
            // While a third bridge still ends its turns, the next one stays a standby.
            if let_go.is_ok() && locks.finishing.is_some() {
                // The next one may be of a version that knows only a seat's own lock file.
                match documents.locks.leave() {
                    Ok(()) => locks.serving = None,
                    Err(error) => tracing::warn!(
                        "bridge.lock stays until the last turn has ended: a seat's file is not \
                         taken: {error}"
                    ),
                }
            }
            let _ = stops.send(Stop::Alone).await;
            if !ended.await.unwrap_or(false) {
                let why = link.ended().await;
                if link.stopped_by(&why) {
                    tracing::warn!("stopped while the hub was away: {why}");
                    return Ok(());
                }
                return Err(stopped(why));
            }
            Ok(service.unwrap_or(Ok(()))?)
        };
        tokio::pin!(leaves);
        tokio::select! {
            biased;
            done = &mut leaves => {
                // The successor may already serve other trees. Keep the
                // runtime alive for commands and cleanup on this boot.
                tokio::select! {
                    () = documents.sessions.finish() => {}
                    () = asked(&mut signals) => tracing::warn!("forced stop during follow cleanup"),
                }
                return done;
            }
            () = asked(&mut signals) => {}
        }
        tracing::info!("asked to stop again: the running turns are cut short");
        link.cut();
        leaves.await
    }
}

pub(super) fn check_identity(hub: &dyn Hub, host: &str) -> kit::hub::Result<()> {
    if hub.identity() != format!("bridge.{host}") || !kit::hub::is_seat(host) || host.contains('_')
    {
        return Err(kit::HubError::Invalid("wrong host identity".into()));
    }
    Ok(())
}

/// The kit's service of a bridge that starts now.
pub(super) fn of_kit(hub: Arc<dyn Hub>, boot: &Boot, host: &str) -> Service {
    let now = hub.clock().now();
    let service = Service::new("bridge", env!("CARGO_PKG_VERSION"), hub)
        .boot(boot.at, Some(host))
        .started(now);
    // The kit reads no id itself where it is given the boot.
    match &boot.id {
        Some(id) => service.boot_id(id),
        None => service,
    }
}

/// The service and its seat loop.
pub(super) struct Started {
    pub running: kit::Running,
    documents: Arc<bound::Documents>,
    /// Tells when and why the loop ended.
    link: outage::Link,
    stops: mpsc::Sender<Stop>,
    task: Arc<SeatTask>,
    /// Whether the loop ended well, as after a stop.
    ended: tokio::task::JoinHandle<bool>,
}

pub(super) async fn start(
    hub: Arc<dyn Hub>,
    mut opts: Options,
    boot: Boot,
) -> kit::hub::Result<Started> {
    let host = opts.host.clone();
    check_identity(&*hub, &host)?;
    let base_logins = opts
        .file
        .as_deref()
        .and_then(|file| Options::load_host(file).ok().map(|h| h.logins))
        .unwrap_or_else(|| opts.logins.clone());
    let loaded = logins::load(&opts.data_dir);
    let empty = BTreeMap::new();
    let no_stamps = BTreeMap::new();
    let (merged, stamps) = loaded.apply(&base_logins, &empty, &no_stamps, &empty);
    opts.logins = merged;
    let (contracts, senders) = match &opts.tree {
        Some(dir) => (
            Contracts::open(std::slice::from_ref(dir)),
            Senders::read(dir),
        ),
        None => (Contracts::built(), Senders::built()),
    };
    let contracts = contracts.map_err(kit::HubError::Invalid)?;
    let shown = tuning::Shown::default();
    if !loaded.errors.is_empty() {
        tracing::warn!("login files: {}", loaded.errors.join("; "));
    }
    shown.set(opts.tuning, logins::format_errors(&loaded.errors));
    let link = outage::Link::new(hub.clone(), shown.clone());
    let bus = Bus {
        hub: hub.clone(),
        contracts: Arc::new(Mutex::new(contracts)),
        publications: Default::default(),
        bound: Default::default(),
        senders: senders.map_err(kit::HubError::Invalid)?,
        link: Some(link.clone()),
    };
    if let Some(played) = &opts.played_command {
        bus.bound.sessions.play(played.clone());
    }
    let (requests, rx) = mpsc::channel(16);
    let rules = hub.doc_watch(RULES).await?;
    let drain = Drain::load(&bus, &host, &boot).await?;
    let mut state = RunState {
        retiring_docs: hub.doc_keys(dispatch::CONTROL).await?,
        stopped: drain.stopped,
        tuning: opts.tuning,
        ..Default::default()
    };
    let programs = program::Programs::of(&opts);
    let waiting = passed::Waiting::default();
    let ways = ways::Ways::new(&bus, &opts, &shown, &waiting);
    let load = load::Load::start(&bus, &host, opts.file.clone(), &shown, &state.offer);
    let (first, listed) = oneshot::channel();
    let room = host::Room::start(&bus, &host, opts.file.clone(), &shown, first);
    let repositories = repositories::Repositories::start(
        hub.clock(),
        &host,
        opts.file.clone(),
        &state.repositories,
        &shown,
        opts.played_command.clone(),
    );
    let claims = claims::Claims::new(&bus, &opts, &shown, listed);
    let held = claims.shown();
    // Before the rules are read: they may name only a login that is reported.
    let mut reports = accounts::Accounts::of(link.logins().clone());
    reports.set_base_logins(base_logins);
    reports.set_stamps(stamps);
    reports.set_programs(programs.clone());
    reports.set(&bus, &opts, &opts.tuning, &Value::Null);
    let accounts = reports.shown();
    state.logins = accounts.clone();
    let flow = state.flow.clone();
    let mut bridge = Bridge {
        opts,
        bus: bus.clone(),
        boot: boot.clone(),
        seats: BTreeMap::new(),
        bound: BTreeMap::new(),
        astray: Default::default(),
        binds: Vec::new(),
        unrouted_mends: VecDeque::new(),
        chores: chores::Chores::new(),
        state,
        turns: Turns::new(),
        drain,
        shown: shown.clone(),
        waiting: waiting.clone(),
        accounts: reports,
        claims,
    };
    let rebuilt = bridge.drain.rebuilt.clone();
    let replay_bus = bus.clone();
    let (stops, stopped) = mpsc::channel(3);
    let serving = link.serving();
    // Beside the loop: a long history must not hold up a lease.
    let index = replies::follow(&bus);
    let (go, started) = oneshot::channel();
    let ended = tokio::spawn(async move {
        let _index = index;
        // No seat is taken before the service is up: a stop drops a start that still waits
        // for the hub, and a turn with it.
        if started.await.is_err() {
            return false;
        }
        let shutdown = bridge.bus.link.clone().expect("serving bridge");
        let sweep_bus = bridge.bus.clone();
        let sweep_data = bridge.opts.data_dir.clone();
        bridge.retune();
        let sweep_settings = bridge.shown.clone();
        let (stop_sweep, sweep_stopped) = tokio::sync::watch::channel(());
        // Dropping the sender stops the sweep between readers, even if this task is
        // aborted. The sweep still holds the seat lock through an active update.
        let sweep = tokio::spawn(async move {
            bound::sweep_readers(&sweep_bus, &sweep_data, &sweep_settings, sweep_stopped).await;
        });
        let serve = async {
            let served = tokio::select! {
                served = bridge.serve_inbox(rules, rx, stopped) => served,
                replayed = requests::serve_replays(replay_bus) => replayed.map(|()| None),
            };
            drop(stop_sweep);
            if let Some(leaving) = served? {
                leaving.run(&mut bridge).await?;
            }
            Ok::<_, anyhow::Error>(())
        };
        let result = tokio::select! {
            biased;
            () = shutdown.forced() => {
                // Give back what can be returned immediately. A blocked
                // settlement is recovered from the hub after this exit.
                let _ = futures::FutureExt::now_or_never(bridge.give_back());
                Ok(())
            }
            result = serve => result,
        };
        bridge.cut_short().await;
        // No step can start another retirement. A cancelled step may
        // still have an update in flight with its own seat lock.
        drop(bridge.bus.bound.retiring_reader.lock().await);
        if let Err(error) = sweep.await {
            tracing::warn!(%error, "note reader sweep stopped");
        }
        if let Err(e) = result {
            tracing::error!("seat loop stopped: {e:#}");
            serving.failed(e);
            return false;
        }
        true
    });
    let task = Arc::new(SeatTask(ended.abort_handle()));
    // The service ends with the seat loop, in its error: joining it joins both.
    let documents = bus.bound.clone();
    let running = of_kit(Arc::new(link.beside()), &boot, &host)
        .ways(&ways::WAYS)
        .override_versions(&[1, 2])
        .start(Inbox {
            requests,
            task: task.clone(),
            bus,
            shown,
            programs,
            accounts,
            load,
            room,
            repositories,
            flow,
            waiting,
            claims: held,
            ways,
            rebuilt,
        })
        .await?;
    let _ = go.send(());
    Ok(Started {
        documents,
        running,
        link,
        stops,
        task,
        ended,
    })
}

/// The boot of this host that the bridge runs in.
#[derive(Clone)]
pub(super) struct Boot {
    at: Time,
    /// Setting the clock changes `at` within one boot, and not this (hgl-ai#2983).
    id: Option<String>,
}

impl Boot {
    pub(super) fn new(at: Time, id: Option<String>) -> Self {
        Self { at, id }
    }

    /// Name this boot in `body`, and no other.
    fn name_in(&self, body: &mut Value) {
        body["boot"] = json!(utc_stamp(self.at));
        if let Some(id) = &self.id {
            body["boot_id"] = json!(id);
        } else if let Some(body) = body.as_object_mut() {
            body.remove("boot_id");
        }
    }

    /// Whether `body` names this boot: by the id, and by the time only where the body
    /// or the host has none.
    fn is_in(&self, body: &Value) -> bool {
        match (&self.id, body["boot_id"].as_str()) {
            (Some(own), Some(id)) => own == id,
            _ => body["boot"] == utc_stamp(self.at),
        }
    }

    fn stopped_in(&self, body: &Value) -> bool {
        body["outcome"] == "stopped" && self.is_in(body)
    }
}

// Private outbox, keyed by host. A hold id is never reused. A stopped
// decision protects the boot on which the drain actually finished.
pub(super) struct Drain {
    name: String,
    revision: Option<Revision>,
    rows: BTreeMap<u64, Value>,
    /// This boot has a stopped answer, or may have one: no turn starts in it.
    stopped: bool,
    /// The record could not be read at this start, and what was done, for health.
    rebuilt: Option<String>,
}

/// Names the boot of `host` whose answers are not all known.
fn unsure_mark(host: &str) -> String {
    format!("doc.bridge.drains-unsure.{host}")
}

/// The rows of the drain record of `host`. None: it cannot be read, or a row of it does
/// not say what its answer is, or could not be published as it is.
fn drain_rows(bus: &Bus, host: &str, value: &Value) -> Option<BTreeMap<u64, Value>> {
    let rows: BTreeMap<u64, Value> = serde_json::from_value(value.clone()).ok()?;
    let whole = |(hold, row): (&u64, &Value)| {
        let mut body = row["body"].clone();
        let decided = body.get("outcome").is_some();
        let marked = match row.get("published") {
            None => true,
            Some(mark) => *mark == true && decided,
        };
        // One that is not decided yet has all but its outcome.
        if let (false, Some(body)) = (decided, body.as_object_mut()) {
            body.insert("outcome".into(), json!("not-stopped"));
        }
        marked
            && row["id"].as_str().is_some_and(kit::hub::is_id)
            && body["hold"] == *hold
            && body["host"] == host
            && bus.check("evt.bridge.drain.v2", &body).is_ok()
    };
    rows.iter().all(whole).then_some(rows)
}

impl Drain {
    pub(super) async fn load(bus: &Bus, host: &str, boot: &Boot) -> kit::hub::Result<Self> {
        let name = format!("doc.bridge.drains.{host}");
        let doc = bus.hub.doc_get(&name).await?;
        let mark = bus.hub.doc_get(&unsure_mark(host)).await?;
        let mut drain = Self {
            name,
            revision: doc.as_ref().map(|d| d.revision),
            rows: BTreeMap::new(),
            stopped: mark.is_some_and(|mark| boot.is_in(&mark.value)),
            rebuilt: None,
        };
        if let Some(doc) = doc {
            match drain_rows(bus, host, &doc.value) {
                Some(rows) => drain.rows = rows,
                None => drain.rebuild(bus, host, boot, doc).await?,
            }
        }
        let mut rows = drain.rows.values();
        drain.stopped |= rows.any(|row| boot.stopped_in(&row["body"]));
        Ok(drain)
    }

    /// Write a record that cannot be read again (hgl-ai#4387). What this host answered is
    /// in its own events. What it had not published was told to nobody, so it is decided
    /// again, from the rules. The old value is kept first, and the record is written last:
    /// a start that is cut short does all of it again.
    async fn rebuild(
        &mut self,
        bus: &Bus,
        host: &str,
        boot: &Boot,
        old: Doc,
    ) -> kit::hub::Result<()> {
        let kept = format!("doc.bridge.drains-kept.{host}.{}", old.revision);
        match bus.hub.doc_create(&kept, old.value).await {
            Ok(_) | Err(kit::HubError::Conflict { .. }) => {}
            Err(error) => return Err(error),
        }
        // Every bridge's events: each tells when the hub had come to its place.
        let feed = feed::read(&*bus.hub, &["evt.bridge.>".into()]).await?;
        let own = |m: &&Message| {
            m.env.kind == "evt.bridge.drain"
                && m.env.sender == bus.hub.identity()
                && m.body["host"] == host
        };
        // Rebuilding must fit in a single value even if years of old
        // answers are still on the stream. Only this boot and live holds
        // need their full published answers.
        let rules = match bus.hub.doc_get(RULES).await {
            Ok(doc) => doc,
            Err(kit::HubError::Invalid(_)) => None,
            Err(error) => return Err(error),
        };
        let active = rules.and_then(|doc| {
            bus.check("doc.rules.v2", &doc.value).ok()?;
            Some((doc.revision.0, dispatch_hold::holds(&doc.value).ok()?))
        });
        for answer in feed.events.iter().filter(own) {
            if let Some(hold) = answer.body["hold"].as_u64() {
                // A later answer to the same hold takes its row.
                self.stopped |= boot.stopped_in(&answer.body);
                if !boot.is_in(&answer.body) {
                    if receipted(bus, host, hold).await? {
                        continue;
                    }
                    if let Some((revision, holds)) = &active
                        && answer.body["rules"].as_u64().is_none_or(|r| r <= *revision)
                        && !holds.iter().any(|h| h.id == hold && h.restart_for(host))
                    {
                        keep_receipt_id(bus, host, hold).await?;
                        continue;
                    }
                }
                let row = json!({"id":answer.env.id,"body":answer.body,"published":true});
                self.rows.insert(hold, row);
            }
        }
        // A gap before an event that is older than the boot is older than it too.
        let since = |(_, last): &(u64, u64)| {
            let next = feed.after(*last).and_then(Message::accepted_at);
            next.is_none_or(|at| at >= boot.at)
        };
        let unsure = feed.gaps.iter().any(since);
        if unsure {
            // The rows cannot say it, and a restart of the bridge alone has to know it.
            let name = unsure_mark(host);
            let at = bus.hub.doc_get(&name).await?.map(|d| d.revision);
            let mut mark = json!({});
            boot.name_in(&mut mark);
            bus.put(&name, mark, at).await?;
            self.stopped = true;
        }
        let gap = if unsure {
            ". The events have a gap since this host started, which can hide a stopped \
             answer, so no turn starts here until the host restarts"
        } else {
            ""
        };
        let what = format!(
            "the drain record could not be read: it is kept as {kept}, and written again \
             with the {} answers of this host that the hub holds{gap}",
            self.rows.len()
        );
        tracing::warn!("{what}");
        self.rebuilt = Some(what);
        let rows = json!(self.rows);
        self.revision = Some(bus.hub.doc_update(&self.name, rows, old.revision).await?);
        Ok(())
    }

    /// False: another bridge of this host wrote the record. Its rows are here now, and
    /// what was to be saved is decided again from them.
    async fn save(&mut self, bus: &Bus, boot: &Boot) -> Result<bool> {
        match bus.put(&self.name, json!(self.rows), self.revision).await {
            Ok(revision) => {
                self.revision = Some(revision);
                return Ok(true);
            }
            Err(kit::HubError::Conflict { .. }) => {}
            Err(error) => return Err(error.into()),
        }
        let live = bus.hub.doc_get(&self.name).await?;
        let live = live.context("the drain record is gone")?;
        self.rows =
            drain_rows(bus, bus.host()?, &live.value).context("the drain record cannot be read")?;
        self.revision = Some(live.revision);
        let mut rows = self.rows.values();
        self.stopped |= rows.any(|row| boot.stopped_in(&row["body"]));
        Ok(false)
    }
}

/// A hold ID is never reused. Write its receipt before removing the
/// answer by revision, so a stale rules reader cannot recreate the row.
fn receipt(host: &str, id: u64) -> String {
    format!("doc.bridge.drain-receipt.{host}.{id}")
}

async fn receipted(bus: &Bus, host: &str, id: u64) -> kit::hub::Result<bool> {
    match bus.hub.doc_get(&receipt(host, id)).await? {
        None => Ok(false),
        Some(doc) if doc.value == id => Ok(true),
        Some(_) => Err(kit::HubError::Invalid("invalid drain receipt".into())),
    }
}

async fn keep_receipt_id(bus: &Bus, host: &str, id: u64) -> kit::hub::Result<()> {
    match bus.hub.doc_create(&receipt(host, id), json!(id)).await {
        Err(kit::HubError::Conflict { .. }) if receipted(bus, host, id).await? => Ok(()),
        result => result.map(drop),
    }
}

impl Bridge {
    pub(super) async fn remember_holds(&mut self) -> Result<()> {
        let bus = self.bus.waiting();
        let host = &self.opts.host;
        loop {
            let mut changed = false;
            let active: std::collections::BTreeSet<_> = self
                .state
                .holds
                .iter()
                .filter(|h| h.restart_for(host))
                .map(|h| h.id)
                .collect();
            // A rebuilt record can protect this boot even where the
            // event that stopped it is missing. Leave it intact until reboot.
            if !self.drain.stopped {
                let mut old = Vec::new();
                for (&id, row) in &self.drain.rows {
                    if row["published"] == true
                        && !active.contains(&id)
                        && !self.boot.is_in(&row["body"])
                        && row["body"]["rules"]
                            .as_u64()
                            .is_none_or(|r| r <= self.state.revision)
                    {
                        keep_receipt_id(&bus, host, id).await?;
                        old.push(id);
                    }
                }
                for id in old {
                    self.drain.rows.remove(&id);
                    changed = true;
                }
            }
            for hold in self.state.holds.iter().filter(|h| h.restart_for(host)) {
                if !self.drain.rows.contains_key(&hold.id) && receipted(&bus, host, hold.id).await?
                {
                    continue;
                }
                self.drain.rows.entry(hold.id).or_insert_with(|| {
                    changed = true;
                    let mut body = json!({"hold":hold.id,"rules":self.state.revision,"host":host,
                        "draining_since":utc_stamp(bus.hub.clock().now())});
                    self.boot.name_in(&mut body);
                    json!({"id":new_id(),"body":body})
                });
            }
            if !changed || self.drain.save(&bus, &self.boot).await? {
                return Ok(());
            }
            self.state.stopped |= self.drain.stopped;
        }
    }

    /// Whether no seat is still to be taken or retired, but for those that their
    /// documents hold. Such a seat runs nothing, and keeps no host from its restart:
    /// the document is there after it.
    fn settled_but_unread(&self) -> bool {
        let unread = |name: &str| {
            self.state.unread.contains_key(name)
                || self.bound.get(name).is_some_and(|b| b.unread.is_some())
        };
        let mut retiring = self.state.retiring_docs.iter();
        !self.state.discovering
            && self
                .state
                .maintenance
                .iter()
                .all(|name| self.bound.contains_key(name) || unread(name))
            && self.astray.iter().all(|name| unread(name))
            && self.state.unavailable.iter().all(|s| unread(&s.name))
            && retiring.all(|key| unread(seat::name_of(key)))
    }

    async fn drain(&mut self, current: bool) -> Result<()> {
        let bus = self.bus.waiting();
        while !self.decide_drains(&bus, current).await? || !self.publish_drains(&bus).await? {
            self.state.stopped |= self.drain.stopped;
        }
        Ok(())
    }

    /// False: another bridge of this host wrote the record meanwhile, and it is to be
    /// looked at again.
    async fn decide_drains(&mut self, bus: &Bus, current: bool) -> Result<bool> {
        let host = &self.opts.host;
        let (mut changed, mut stops) = (false, false);
        let settled = self.settled_but_unread();
        for (id, row) in &mut self.drain.rows {
            if row["body"].get("outcome").is_none() && !self.state.invalid {
                // The other bridge of this host can have read newer rules, whose hold these
                // do not show yet.
                let seen = row["body"]["rules"].as_u64();
                if seen.is_some_and(|rules| rules > self.state.revision) {
                    continue;
                }
                if !self
                    .state
                    .holds
                    .iter()
                    .any(|h| h.id == *id && h.restart_for(host))
                {
                    row["body"]["outcome"] = json!("not-stopped");
                } else if current
                    && self.turns.is_empty()
                    && self.chores.is_empty()
                    && self.bound.values().all(|b| b.running.is_none())
                    && self
                        .bound
                        .values()
                        .all(|b| b.settled_for_drain(host, &self.state.rules))
                    && settled
                    && self
                        .seats
                        .values()
                        .all(|s| s.done.is_none() && s.ends.is_empty())
                    && self.state.retirements.is_empty()
                    && lock::is_free(&self.opts.data_dir.join(FINISHING))?
                {
                    self.boot.name_in(&mut row["body"]);
                    row["body"]["outcome"] = json!("stopped");
                    stops = true;
                    let workers = self
                        .bound
                        .values()
                        .filter(|b| b.listed(host))
                        .map(|b| b.seen["seat"].clone());
                    row["body"]["seats"] = json!(
                        self.seats
                            .values()
                            .filter(|s| s.held.is_none())
                            .map(|s| s.cfg.seat())
                            .chain(workers)
                            .collect::<Vec<_>>()
                    );
                } else {
                    continue;
                }
                changed = true;
            }
        }
        if changed && !self.drain.save(bus, &self.boot).await? {
            return Ok(false);
        }
        self.state.stopped |= stops;
        Ok(true)
    }

    /// False: as for [`Self::decide_drains`].
    async fn publish_drains(&mut self, bus: &Bus) -> Result<bool> {
        let mut published = false;
        for row in self.drain.rows.values_mut() {
            if row.get("published").is_none() && row["body"].get("outcome").is_some() {
                bus.publish_once(
                    "evt.bridge.drain",
                    2,
                    row["id"].as_str().context("no drain id")?,
                    &row["body"],
                )
                .await?;
                row["published"] = json!(true);
                published = true;
            }
        }
        Ok(!published || self.drain.save(bus, &self.boot).await?)
    }

    pub(super) async fn reconcile(&mut self) -> Result<()> {
        self.reconcile_with(None, &mut RulesCheck::default()).await
    }

    // A keeper never suspends this read. Bound the wait from its own
    // start, even when the local beat is already due. Only an inline
    // write interrupts polling and requires a new observation afterward.
    async fn confirm_restart(
        &mut self,
        bus: &Bus,
        leases: &bound::Leases,
        revision: u64,
    ) -> Result<bool> {
        let clock = bus.hub.clock();
        let until = if self.has_inline_renewal() {
            tokio::select! {
                biased;
                () = clock.until(leases.due()) => self.renew_due(Some(leases)).await?,
                result = dispatch::current(bus, revision) => return result,
            }
            leases.expiry() - tuning::beat()
        } else {
            bound::Leases::cutoff(clock.now())
        };
        tokio::select! {
            biased;
            () = clock.until(until) => Ok(false),
            result = dispatch::current(bus, revision) => result,
        }
    }

    pub(super) async fn reconcile_with(
        &mut self,
        leases: Option<&bound::Leases>,
        rules: &mut RulesCheck,
    ) -> Result<()> {
        let bus = self.bus.waiting();
        let waiting = self.waiting.clone();
        // Renewal can extend the lease, but a stuck pass or rules read
        // must give the loop back to completions and the next full beat.
        let clock = bus.hub.clock();
        let valid = !self.state.invalid;
        let revision = self.state.revision;
        let carried = rules.read.is_some() && rules.revision == revision;
        let before = leases.map(bound::Leases::expiry);
        let check = async {
            let until = clock.now() + tuning::beat();
            let pass = tokio::select! {
                biased;
                pass = waiting.pass() => pass,
                () = clock.until(until), if leases.is_some() => return Ok(None),
            };
            let current = valid && rules.current(&bus, revision, leases.map(|_| until)).await?;
            Ok(Some((pass, current)))
        };
        let Some((_pass, mut current)) = self.with_renewals(leases, check).await? else {
            return Ok(());
        };
        self.free_left();
        if !bus.stopping() {
            self.forget_sessions().await;
        }
        let retiring: Vec<_> = self
            .seats
            .values()
            // The lease stays here until the end of each topic's turn is on record.
            .filter(|s| s.retiring && s.idle() && s.ends.is_empty())
            .map(|s| s.cfg.name.clone())
            .collect();
        for name in retiring {
            let mut s = self.seats.remove(&name).unwrap();
            if s.held.is_none()
                && let Err(error) = s.beat(&bus, &self.state).await
            {
                s.failed(&bus, error).await?;
            }
            self.finish_retirement(s).await?;
        }
        // Advertise the held seats before answering stopped.
        let restarting = self
            .state
            .holds
            .iter()
            .any(|h| h.restart_for(&self.opts.host))
            && !self.state.stopped;
        if restarting {
            for s in self.seats.values_mut().filter(|s| s.held.is_none()) {
                if let Err(error) = s.beat(&bus, &self.state).await {
                    s.failed(&bus, error).await?;
                }
            }
            self.advertise_bound().await;
        }
        // The watch may still be behind a clear that followed a parked
        // reply. A stopped decision, unlike a turn, has no later rollback.
        if current
            && restarting
            && let Some(leases) = leases
            && (carried || Some(leases.expiry()) != before)
        {
            current = self.confirm_restart(&bus, leases, revision).await?;
        }
        // Invalid rules block new decisions, never replay of a durable one.
        self.drain(current).await?;
        self.judge_after_renewal(leases).await?;
        let names: Vec<_> = self.seats.keys().cloned().collect();
        for name in names {
            // Read for each seat: one before it can have taken a tree.
            let trees = self.trees().await;
            self.renew_due(leases).await?;
            let seat = self.seats.get_mut(&name).unwrap();
            if seat.held.is_some() {
                continue;
            }
            let mut done = Ok(());
            if current && !self.state.stopped && !bus.stopping() {
                let (state, opts, turns) = (&self.state, &self.opts, &mut self.turns);
                done = seat.start_next(&bus, state, opts, turns, &trees).await;
            }
            if done.is_ok() {
                done = seat.beat(&bus, &self.state).await;
            }
            if let Err(error) = done {
                seat.failed(&bus, error).await?;
            }
        }
        if self.state.stopped {
            for seat in self.seats.values_mut() {
                seat.known.refuse(&bus).await?;
            }
            for bound in self.bound.values_mut() {
                bound.refuse_ways(&bus, &self.opts).await;
            }
        }
        self.reconcile_bound(current && !self.state.stopped, leases)
            .await?;
        self.claims.ask_holders(&self.bus);
        self.list_unread();
        Ok(())
    }

    async fn finish_retirement(&mut self, mut seat: SeatRt) -> Result<()> {
        let bus = self.bus.waiting();
        // The next holder is given them soon, and not after the acknowledgement wait.
        let held = seat.close();
        leaving::return_notes(held, self.state.tuning.return_after()).await;
        seat.replays.shutdown().await;
        // Cancellation can drop a save between the commit and its reply.
        // Keep the local lock and use the hub's matching value and revision.
        seat.keeper = None;
        let mut doc = seat.doc.lock().await;
        if let Some(lease) = doc.lease.take() {
            drop(lease.lock().await);
        }
        let live = match bus.hub.doc_get(&doc.name).await {
            Ok(live) => live,
            Err(error) => {
                self.state.retiring_docs.push(doc.name.clone());
                return self.hold_unread(seat::Unread::undecoded(&doc.name, error));
            }
        };
        let Some(live) = live else {
            return Ok(());
        };
        if live.value["serving"] != self.opts.host {
            return Ok(());
        }
        if !deputy::sessions_on(&live.value, &self.opts.host).is_empty() {
            self.state.left_behind.insert(doc.name.clone());
        }
        let name = &seat.cfg.name;
        if let Err(error) = seat::check(&bus, name, Some(live.revision), &live.value) {
            self.state.retiring_docs.push(doc.name.clone());
            return self.hold_unread(error);
        }
        // Whoever made a held document readable again left a turn or an end in it. That is
        // settled as for a seat that a bridge before this one left.
        let ends = bindings::list(&live.value, "turns");
        let owed = ends.iter().any(|end| end["published"] == false);
        if owed || live.value.get("turn").is_some() {
            self.state.retiring_docs.push(doc.name.clone());
            return Ok(());
        }
        doc.value = live.value;
        doc.revision = Some(live.revision);
        doc.writing = None;
        drop(doc);
        bound::retire_reader(
            &bus,
            name,
            format!("control-{name}"),
            true,
            seat._lock.clone(),
        )
        .await;
        self.retire(seat.doc, seat._lock).await
    }

    /// A request's answer. A seat that moves or changes under it is the
    /// request's failure alone: the asker asks again, and a saved reply
    /// answers a repeat of one that was decided.
    ///
    /// `seat`: the one whose document has the turn that the request names. None: another
    /// bridge of this host has the seat, and answers.
    pub(super) async fn answer_run(&mut self, msg: &Message, seat: Option<&str>) -> Option<Reply> {
        let answer = match self.other_has(&msg.body, seat) {
            Ok(true) => return None,
            Ok(false) => self.answer_soft_limit(msg).await,
            Err(error) => Err(error),
        };
        Some(answer.unwrap_or_else(|error| {
            tracing::warn!("run request {} not answered: {error:#}", msg.env.id);
            if let Some(unread) = seat::Unread::of(&error) {
                return Reply::refused(unread.to_string());
            }
            Reply::refused("the seat changed while answering: ask again")
        }))
    }

    /// Whether another bridge of this host has the lock of the seat that a request is
    /// about.
    fn other_has(&self, body: &Value, seat: Option<&str>) -> Result<bool> {
        if self.state.leaving {
            // Also a seat that nobody has yet is the next bridge's to answer for.
            return Ok(!self.still_has(body)?);
        }
        let seat = match (body.get("wait"), seat) {
            (Some(wait), _) => serde_json::from_value(wait["seat"].clone())?,
            (None, Some(name)) if !self.runs(&body["turn"]) => seat::parts(name)?,
            _ => return Ok(false),
        };
        let locks = &self.bus.bound.locks;
        Ok(locks.elsewhere(&self.opts.data_dir, &seat::lock(&seat)?)?)
    }

    /// Whether the turn runs in this process.
    pub(super) fn runs(&self, turn: &Value) -> bool {
        let workers = self.bound.values().filter_map(|b| b.running.as_ref());
        let seats = self.seats.values().filter_map(|s| s.running.as_ref());
        workers
            .chain(seats)
            .any(|run| run.id == *turn || run.job == *turn)
    }

    async fn answer_soft_limit(&mut self, msg: &Message) -> Result<Reply> {
        let body = &msg.body;
        if let Some(wait) = body.get("wait") {
            let Some(record) = self.document_of(&wait["seat"])? else {
                return Ok(Reply::refused("seat is not served here"));
            };
            // An idle topic of a desk that moved keeps its old binding until
            // its next note. Its desk's lease lets this bridge write it, held
            // through the write as a seat's own pass holds it.
            let seat: kit::hub::Seat = serde_json::from_value(wait["seat"].clone())?;
            let desk = match &seat {
                kit::hub::Seat::Topic { name, .. } => {
                    let doc = self.seats.get(name).map(|s| s.doc.clone());
                    Some(desk(&self.bus, doc.context("seat not served")?).await?)
                }
                _ => None,
            };
            let mut doc = record.lock().await;
            if desk.is_some() {
                seat::read(&self.bus, &mut doc).await?;
            } else {
                doc.reconcile(&self.bus).await?;
            }
            if let Some(reply) = replay_wait(&doc.value, msg) {
                return Ok(reply);
            }
            let mut scoped = doc.value.clone();
            replies::scope_waits(&self.bus, &mut scoped).await?;
            let Some(asks) = scoped.get("asks").and_then(Value::as_array) else {
                return Ok(Reply::refused("seat is not waiting"));
            };
            let Some(i) = asks.iter().position(|a| {
                dispatch::waiting(a)
                    && a["id"] == wait["ask"]
                    && dispatch::ask_task(&doc.value, a) == wait["task"]
            }) else {
                let ids = asks
                    .iter()
                    .filter(|a| dispatch::waiting(a))
                    .filter_map(|a| a["id"].as_str())
                    .collect::<Vec<_>>();
                return Ok(Reply::refused(if ids.is_empty() {
                    "seat is not waiting".to_owned()
                } else {
                    format!("seat is waiting on {}", ids.join(", "))
                }));
            };
            // Keep every other wait as originally asked, including omitted selectors.
            let mut next = doc.value.clone();
            next["asks"].as_array_mut().unwrap().remove(i);
            let most = self.state.tuning.wait_receipts;
            keep_receipt(&mut next, msg, self.bus.hub.clock().now(), most)?;
            doc.save(&self.bus, next).await?;
            return Ok(Reply::done());
        }
        let by = msg.env.sender.as_str();
        let named = |run: &RunningTurn| run.id == body["turn"] || run.job == body["turn"];
        for seat in self.seats.values_mut() {
            let Some(run) = seat.running.as_mut().filter(|run| named(run)) else {
                continue;
            };
            let of_lines = |d: &Delivery| d.message.as_ref().is_ok_and(gather::is);
            let kept =
                run.topic.is_none() && (deputy::is(&seat.cfg) || run.deliveries().any(of_lines));
            let decided = match run.decide(body, by) {
                Ok(decided) => decided,
                Err(reply) => return Ok(reply),
            };
            if !(kept && decided.ends) {
                return Ok(run.send(decided));
            }
            return seat.keep_end(&self.bus.waiting(), decided, by).await;
        }
        let mut workers = self.bound.values_mut().filter_map(|b| b.running.as_mut());
        if let Some(run) = workers.find(|run| named(run)) {
            return Ok(run.answer(body, by));
        }
        Ok(Reply::value(json!({"running":false})))
    }
}

impl Bridge {
    /// The document of a seat that this bridge serves now.
    fn document_of(&self, seat: &Value) -> Result<Option<Document>> {
        let seat: kit::hub::Seat = serde_json::from_value(seat.clone())?;
        let key = seat::key(&seat)?;
        let served = |name: &str| {
            self.seats
                .get(name)
                .filter(|s| !s.retiring && s.held.is_none())
        };
        Ok(match &seat {
            kit::hub::Seat::Control { name } => served(name).map(|s| s.doc.clone()),
            kit::hub::Seat::Topic { name, .. } => {
                served(name).and_then(|s| s.topics.get(&key).cloned())
            }
            kit::hub::Seat::Worker { .. } => self
                .bound
                .get(&key)
                .filter(|b| b.attends(&self.opts.host))
                .map(|b| b.doc.clone()),
        })
    }
}

/// The record of a control seat, whose lease the hub shows here.
async fn desk(bus: &Bus, doc: Document) -> Result<tokio::sync::OwnedMutexGuard<Record>> {
    let mut desk = doc.lock_owned().await;
    desk.reconcile(bus).await?;
    let live = bus.hub.doc_get(&desk.name).await?;
    ensure!(
        live.is_some_and(|d| bindings::holder(&d.value) == bus.host().ok()),
        "seat not held"
    );
    Ok(desk)
}

/// The most bytes of a request that its receipt keeps as asked. A request can
/// have fields that no contract bounds, up to a whole message of the hub.
const WHOLE_REQUEST: usize = 4 << 10;

/// The digest of a larger one. The keys of a JSON object are in one order here,
/// so the same request has the same digest however it was written.
fn digest(env: &Value, body: &Value) -> Option<String> {
    let request = json!({"env":env,"body":body}).to_string();
    (request.len() > WHOLE_REQUEST).then(|| hex::encode(Sha256::digest(request)))
}

/// Put the digest of a request that is too large to keep in its place.
fn shorten(receipt: &mut Value) {
    if let Some(digest) = digest(&receipt["env"], &receipt["body"])
        && let Some(fields) = receipt.as_object_mut()
    {
        fields.remove("env");
        fields.remove("body");
        fields.insert("sha256".into(), json!(digest));
    }
}

/// Keep the receipt of the wait that `msg` ends, among the `most` newest. The
/// request IDs give no order, so each has its time, later than any before it
/// also where the clock is not. One without a time is the oldest.
fn keep_receipt(value: &mut Value, msg: &Message, now: Time, most: u32) -> Result<()> {
    let receipts = value
        .as_object_mut()
        .context("invalid seat")?
        .entry("wait_ends")
        .or_insert(json!({}))
        .as_object_mut()
        .context("invalid wait receipts")?;
    let mut held: Vec<_> = receipts
        .iter()
        .map(|(id, receipt)| (receipt["at_us"].as_i64(), id.clone()))
        .collect();
    held.sort();
    let after = held.last().and_then(|(at, _)| *at);
    let now = now.timestamp_micros();
    let at = after.map_or(now, |last| now.max(last.saturating_add(1)));
    let beyond = (held.len() + 1).saturating_sub(most as usize);
    for (_, id) in held.into_iter().take(beyond) {
        receipts.remove(&id);
    }
    receipts.insert(
        msg.env.id.clone(),
        json!({"env":msg.env.fixed(),"body":msg.body,"reply":Reply::done(),"at_us":at}),
    );
    // Also those of a bridge before this one, which kept every request whole.
    receipts.values_mut().for_each(shorten);
    Ok(())
}

pub(super) fn replay_wait(value: &Value, msg: &Message) -> Option<Reply> {
    let saved = value.get("wait_ends")?.get(&msg.env.id)?;
    let env = msg.env.fixed();
    let same = match saved["sha256"].as_str() {
        Some(kept) => digest(&env, &msg.body).as_deref() == Some(kept),
        None => saved["env"] == env && saved["body"] == msg.body,
    };
    if same && saved["reply"]["state"] == "done" {
        Some(Reply::done().repeated())
    } else {
        Some(Reply::refused("request ID already used"))
    }
}

/// A decision that the turn's command gets, whatever comes between.
pub(super) struct Decided {
    place: mpsc::OwnedPermit<Value>,
    line: Value,
    ends: bool,
    /// The warning that there was as it was judged.
    warning: Option<String>,
}

impl RunningTurn {
    /// Judge a decision for the turn, once, and reserve its place on the way to the command.
    /// The error is the reply where there is nothing to send.
    pub(super) fn decide(&self, body: &Value, by: &str) -> std::result::Result<Decided, Reply> {
        let ends = body["decision"]["action"] == "end";
        if self.ending {
            return Err(if ends {
                Reply::done()
            } else {
                Reply::refused("turn is ending")
            });
        }
        let mut line = json!({"v":1,"by":by,"turn":self.job,"decision":body["decision"],"reason":body["reason"]});
        let warning = self.warning.lock().unwrap().clone();
        if let Some(id) = body["warning"].as_str() {
            if warning.as_deref() != Some(id) {
                return Err(Reply::refused("warning is no longer current"));
            }
            // An end is sent without it: roles leaves out a line of an older warning, and a
            // new one can come before the line does. The end was judged, and holds.
            if !ends {
                line["warning"] = json!(id);
            }
        }
        match self.decision.clone().try_reserve_owned() {
            Ok(place) => Ok(Decided {
                place,
                line,
                ends,
                warning,
            }),
            Err(_) => Err(Reply::refused("turn no longer listening")),
        }
    }

    pub(super) fn send(&mut self, decided: Decided) -> Reply {
        decided.place.send(decided.line);
        self.ending = decided.ends;
        let mut warning = self.warning.lock().unwrap();
        // One that came since has no answer yet.
        if *warning == decided.warning {
            *warning = None;
        }
        Reply::accepted()
    }

    pub(super) fn answer(&mut self, body: &Value, by: &str) -> Reply {
        match self.decide(body, by) {
            Ok(decided) => self.send(decided),
            Err(reply) => reply,
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use kit::Clock;

    pub(crate) async fn maintenance() -> (Bridge, kit::testing::player::Player) {
        use kit::testing::player::{PLAYED_HOST, Player};
        let p = Player::new(&["../../contracts".into()]).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            ..Bus::test_bus()
        };
        let boot = Boot::new(bus.hub.clock().now(), None);
        let opts =
            serde_json::from_value(json!({"host":PLAYED_HOST,"roles":"roles","data_dir":"."}))
                .unwrap();
        (empty_bridge(bus, opts, boot).await, p)
    }

    pub(crate) async fn empty_bridge(bus: Bus, opts: Options, boot: Boot) -> Bridge {
        Bridge {
            drain: Drain::load(&bus, &opts.host, &boot).await.unwrap(),
            opts,
            bus,
            boot,
            shown: Default::default(),
            waiting: Default::default(),
            accounts: Default::default(),
            claims: Default::default(),
            seats: Default::default(),
            state: Default::default(),
            bound: Default::default(),
            astray: Default::default(),
            binds: Vec::new(),
            unrouted_mends: VecDeque::new(),
            chores: Default::default(),
            turns: Turns::new(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn graceful_stop_waits_for_follow_cleanup_between_retries() -> Result<()> {
        let (mut successor, player) = maintenance().await;
        let data = tempfile::tempdir()?;
        successor.opts.data_dir = data.path().into();
        let hub = player.connect(&player.identity("bridge"));
        let started = start(
            hub.clone(),
            successor.opts.clone(),
            Boot::new(hub.clock().now(), None),
        )
        .await?;
        let task = json!({"repo":"demo","issue":40});
        let tree = seat::task_tree(&task, &successor.opts.host).unwrap();
        let admission = successor.trees().await.admission(&seat::author(&task), &[]);
        let reservation = Arc::new(lock::alone(data.path(), &tree)?.unwrap());
        let active = started.documents.sessions.register()?;
        let mut closing = active.clone();
        let (first, expired) = oneshot::channel();
        let clock = hub.clock();
        let until = clock.now() + tuning::beat();
        tokio::spawn(chores::keep_reserved(
            (reservation, active),
            first,
            async { anyhow::bail!("cleanup expired") },
            async move { clock.until(until).await },
        ));
        assert!(expired.await?.is_err());
        let mut locks = Locks::default();
        let stop = started.leave(&mut locks, futures::stream::pending());
        tokio::pin!(stop);
        tokio::select! {
            result = &mut stop => panic!("left during cleanup: {result:?}"),
            signal = closing.changed() => signal?,
        }
        drop(closing);
        assert!(futures::poll!(&mut stop).is_pending());
        assert!(admission.hold(&successor.bus).await.is_none());
        player.clock.advance(tuning::beat());
        stop.await?;
        assert!(admission.hold(&successor.bus).await.unwrap().tree.is_some());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_long_renewal_polls_the_admission_before_another_pass() {
        let (bridge, p) = maintenance().await;
        let bus = &bridge.bus;
        let doc = bus.bound.open("desk");
        let key = seat::document("desk");
        let value = json!({"seat":{"kind":"control","name":"desk"}});
        bus.hub.doc_create(&key, value).await.unwrap();
        seat::read(bus, &mut *doc.lock().await).await.unwrap();
        let admission = bound::Admission::with_control(doc.clone());
        let controls = [("desk".into(), doc)];
        let now = p.clock.now();
        let leases = bound::Leases::new(now, bound::Leases::cutoff(now));
        let first = p.hub.gate(&format!("put:{key}"));
        let second = p.hub.gate(&format!("put:{key}"));
        let pass = admission.during(bus, &leases, &controls, admission.hold(bus));
        tokio::pin!(pass);
        tokio::select! { ()=first.reached()=>{}, _=&mut pass=>panic!("missed renewal") }
        p.clock.advance(tuning::beat());
        first.open();
        tokio::select! {
            ()=second.reached()=>panic!("renewal starved the admission"),
            result=&mut pass=>assert!(result.unwrap().is_some()),
        }
    }

    pub(crate) async fn control(bridge: &Bridge, name: &str) -> SeatRt {
        let cfg = SeatConfig {
            name: name.into(),
            role: "designer".into(),
            text: String::new(),
            binding: json!({"host":bridge.opts.host,"account":"login","runtime":"codex","family":"gpt","model":"model-a"}),
        };
        SeatRt::take_seat(&bridge.opts, &bridge.bus, cfg)
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn a_rules_read_survives_a_beat_only_for_the_same_revision() {
        for changed in [false, true] {
            let (bridge, p) = maintenance().await;
            let writer = p.connect("rules");
            let first = writer.doc_create(RULES, json!({})).await.unwrap();
            let mut check = RulesCheck::default();
            let gate = p.hub.gate(&format!("get:{RULES}"));
            let until = p.clock.now() + tuning::beat();
            {
                let read = check.current(&bridge.bus, first.0, Some(until));
                tokio::pin!(read);
                tokio::select! {
                    () = gate.reached() => {},
                    _ = &mut read => panic!("missed rules read"),
                }
                p.clock.set(until);
                assert!(!read.await.unwrap());
            }
            let revision = if changed {
                writer.doc_update(RULES, json!({}), first).await.unwrap()
            } else {
                first
            };
            gate.open();
            let repeated = p.hub.gate(&format!("get:{RULES}"));
            let read = check.current(&bridge.bus, revision.0, Some(until + tuning::beat()));
            tokio::pin!(read);
            tokio::select! {
                () = repeated.reached() => {
                    assert!(changed);
                    repeated.open();
                    assert!(read.await.unwrap());
                }
                done = &mut read => {
                    assert!(!changed);
                    assert!(done.unwrap());
                }
            }
        }
    }

    async fn park_restart_read(
        bridge: &mut Bridge,
        player: &kit::testing::player::Player,
        writer: &dyn Hub,
    ) -> (Revision, bound::Leases, RulesCheck) {
        let holds = json!([{"id":7,"host":bridge.opts.host,"restart":true,"reason":"restart"}]);
        let first = writer
            .doc_create(RULES, json!({"dispatch_hold":{"holds":holds}}))
            .await
            .unwrap();
        bridge.state.revision = first.0;
        bridge.state.holds = serde_json::from_value(holds).unwrap();
        bridge.remember_holds().await.unwrap();
        let beat = player.clock.now() + tuning::beat();
        let leases = bound::Leases::new(beat, bound::Leases::cutoff(beat));
        let mut check = RulesCheck::default();
        let gate = player.hub.gate(&format!("get:{RULES}"));
        {
            let pass = bridge.reconcile_with(Some(&leases), &mut check);
            tokio::pin!(pass);
            tokio::select! {
                () = gate.reached() => {},
                _ = &mut pass => panic!("missed rules read"),
            }
            player.clock.set(beat);
            pass.await.unwrap();
        }
        assert!(!bridge.state.stopped);
        player.clock.advance(chrono::Duration::seconds(1));
        gate.open();
        (first, leases, check)
    }

    pub(crate) async fn install_keeper(bridge: &mut Bridge) {
        let link = outage::Link::new(bridge.bus.hub.clone(), Default::default());
        link.serves();
        bridge.bus.link = Some(link);
        let desk = control(bridge, "desk").await;
        assert!(desk.keeper.is_some());
        bridge.seats.insert("desk".into(), desk);
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_restart_confirmation_yields_without_authorizing_a_stop() {
        let (mut bridge, p) = maintenance().await;
        let now = p.clock.now();
        let leases = bound::Leases::new(now, bound::Leases::cutoff(now));
        let gate = p.hub.gate(&format!("get:{RULES}"));
        let bus = bridge.bus.waiting();
        let confirmation = bridge.confirm_restart(&bus, &leases, 1);
        tokio::pin!(confirmation);
        tokio::select! {
            () = gate.reached() => {},
            _ = &mut confirmation => panic!("missed restart confirmation"),
        }
        p.clock.set(bound::Leases::cutoff(now));
        assert!(!confirmation.await.unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn a_keeper_renews_while_the_final_restart_read_crosses_a_beat() {
        let (mut bridge, p) = maintenance().await;
        let dir = tempfile::tempdir().unwrap();
        bridge.opts.data_dir = dir.path().into();
        install_keeper(&mut bridge).await;
        let writer = p.connect("rules");
        let (_, _, mut check) = park_restart_read(&mut bridge, &p, &*writer).await;
        let due = p.clock.now() + tuning::beat();
        let leases = bound::Leases::new(due, bound::Leases::cutoff(due));
        let read = p.hub.gate(&format!("get:{RULES}"));
        {
            let pass = bridge.reconcile_with(Some(&leases), &mut check);
            tokio::pin!(pass);
            tokio::select! {
                () = read.reached() => {},
                _ = &mut pass => panic!("missing fresh check of the carried reply"),
            }
            let renewal = p.hub.gate(&format!("put:{}", seat::document("desk")));
            let repeated = p.hub.gate(&format!("get:{RULES}"));
            p.clock.set(due);
            renewal.reached().await;
            assert!(futures::poll!(&mut pass).is_pending());
            renewal.open();
            p.clock.advance(chrono::Duration::seconds(1));
            read.open();
            tokio::select! {
                biased;
                () = repeated.reached() => panic!("keeper interrupted the final read"),
                result = &mut pass => result.unwrap(),
            }
        }
        assert!(bridge.state.stopped);
        assert_eq!(bridge.drain.rows[&7]["body"]["outcome"], "stopped");
        assert_eq!(bridge.drain.rows[&7]["published"], true);
    }

    #[tokio::test(start_paused = true)]
    async fn a_carried_rules_reply_cannot_stop_after_a_clear_before_the_watch() {
        for during in [false, true] {
            let (mut bridge, p) = maintenance().await;
            let dir = tempfile::tempdir().unwrap();
            bridge.opts.data_dir = dir.path().into();
            let writer = p.connect("rules");
            let (first, leases, mut check) = park_restart_read(&mut bridge, &p, &*writer).await;
            let cleared = if during {
                let desk = control(&bridge, "desk").await;
                bridge.seats.insert("desk".into(), desk);
                let next = p.clock.now() + chrono::Duration::seconds(1);
                let leases = bound::Leases::new(next, bound::Leases::cutoff(next));
                let read = p.hub.gate(&format!("get:{RULES}"));
                let write = p.hub.gate(&format!("put:{}", seat::document("desk")));
                let pass = bridge.reconcile_with(Some(&leases), &mut check);
                tokio::pin!(pass);
                tokio::select! {
                    ()=read.reached()=>{},
                    _=&mut pass=>panic!("missing final hold check"),
                }
                p.clock.set(next);
                tokio::select! {
                    ()=write.reached()=>{},
                    _=&mut pass=>panic!("missed renewal"),
                }
                read.open();
                let cleared = writer.doc_update(RULES, json!({}), first).await.unwrap();
                p.clock.advance(chrono::Duration::seconds(29));
                write.open();
                pass.await.unwrap();
                cleared
            } else {
                let cleared = writer.doc_update(RULES, json!({}), first).await.unwrap();
                bridge
                    .reconcile_with(Some(&leases), &mut check)
                    .await
                    .unwrap();
                cleared
            };
            assert!(!bridge.state.stopped);
            assert!(bridge.drain.rows[&7]["body"].get("outcome").is_none());
            bridge.state.revision = cleared.0;
            bridge.state.holds.clear();
            bridge
                .reconcile_with(Some(&leases), &mut check)
                .await
                .unwrap();
            assert_eq!(bridge.drain.rows[&7]["body"]["outcome"], "not-stopped");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_stalled_rules_read_yields_even_when_the_seat_renews() {
        let (mut bridge, p) = maintenance().await;
        let dir = tempfile::tempdir().unwrap();
        bridge.opts.data_dir = dir.path().into();
        let seat = control(&bridge, "desk").await;
        bridge.seats.insert("desk".into(), seat);
        let beat = p.clock.now() + tuning::beat();
        let cutoff = bound::Leases::cutoff(beat);
        let leases = bound::Leases::new(beat, cutoff);
        let rules = p.hub.gate(&format!("get:{RULES}"));
        let mut check = RulesCheck::default();
        let pass = bridge.reconcile_with(Some(&leases), &mut check);
        tokio::pin!(pass);
        tokio::select! {
            () = rules.reached() => {},
            _ = &mut pass => panic!("missed the rules read"),
        }
        p.clock.set(beat);
        pass.await.unwrap();
        assert!(leases.expiry() > cutoff);
        rules.open();
    }

    #[tokio::test(start_paused = true)]
    async fn a_slow_desk_renews_before_giving_workers_a_fresh_pass() {
        for (count, write_s, read_s) in [(5, 0, 9), (1, 29, 2)] {
            let (mut bridge, p) = maintenance().await;
            let dir = tempfile::tempdir().unwrap();
            bridge.opts.data_dir = dir.path().into();
            let mut seat = control(&bridge, "desk").await;
            let mut reads = Vec::new();
            for seq in 1..=count {
                let id = format!("held-{seq}");
                reads.push(p.hub.gate(&format!("get:{}", dispatch::note_key(&id))));
                let (env, body) = Draft::new("note.assign", json!({"text":"work"}))
                    .id(id)
                    .stamp("coordinator", &p.clock);
                seat.pending.push_back(Delivery::detached(Message {
                    env,
                    body,
                    place: kit::Place::new("notes", seq),
                }));
            }
            bridge.seats.insert("desk".into(), seat);
            let bus = bridge.bus.waiting();
            let beat = p.clock.now() + tuning::beat();
            let cutoff = bound::Leases::cutoff(beat);
            let leases = bound::Leases::new(beat, cutoff);
            let until = {
                let put = format!("put:{}", seat::document("desk"));
                let first = p.hub.gate(&put);
                let second = p.hub.gate(&put);
                let refresh = bridge.refresh_for_workers(&bus, beat, &leases);
                tokio::pin!(refresh);
                tokio::select! {
                    () = first.reached() => {},
                    _ = &mut refresh => panic!("missed lease write"),
                }
                p.clock.advance(chrono::Duration::seconds(write_s));
                first.open();
                for read in reads {
                    tokio::select! {
                        () = read.reached() => {},
                        _ = &mut refresh => panic!("missed a pending note"),
                    }
                    p.clock.advance(chrono::Duration::seconds(read_s));
                    read.open();
                }
                tokio::select! {
                    () = second.reached() => {},
                    _ = &mut refresh => panic!("missed overdue lease write"),
                }
                p.clock.advance(chrono::Duration::seconds(write_s));
                second.open();
                refresh.await.unwrap()
            };
            assert!(leases.expiry() > cutoff);
            assert!(until > p.clock.now());
            let name = "worker.impl.demo.1";
            bridge.astray.insert(name.into());
            bridge.beat_bound(until).await;
            assert!(!bridge.astray.contains(name));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn slow_controls_overlap_and_renew_through_reconciliation() {
        for (count, seconds) in [(4, 8), (5, 9)] {
            let (mut bridge, p) = maintenance().await;
            let dir = tempfile::tempdir().unwrap();
            bridge.opts.data_dir = dir.path().into();
            for i in 0..count {
                let name = format!("desk-{i}");
                let seat = control(&bridge, &name).await;
                bridge.seats.insert(name, seat);
            }
            let bus = bridge.bus.waiting();
            let gates = || {
                (0..count)
                    .map(|i| {
                        p.hub
                            .gate(&format!("put:{}", seat::document(&format!("desk-{i}"))))
                    })
                    .collect::<Vec<_>>()
            };
            let beat = p.clock.now() + tuning::beat();
            let cutoff = bound::Leases::cutoff(beat);
            let leases = bound::Leases::new(beat, cutoff);
            let first = gates();
            {
                let refresh = bridge.beat_seats(&bus);
                tokio::pin!(refresh);
                for gate in &first {
                    tokio::select! {
                        ()=gate.reached()=>{},
                        _=&mut refresh=>panic!("missing control renewal"),
                    }
                }
                p.clock.advance(chrono::Duration::seconds(seconds));
                for gate in first {
                    gate.open();
                }
                refresh.await.unwrap();
            }
            leases.renewed(beat);
            let until = bridge.after_refresh(beat, cutoff);
            let name = "worker.impl.demo.1";
            bridge.astray.insert(name.into());
            bridge.beat_bound(until).await;
            assert!(!bridge.astray.contains(name));
            // One pass exhausts maintenance, one crosses the beat in rules.
            let delay = chrono::Duration::seconds(3);
            p.clock.set(if count == 4 { until } else { beat - delay });
            let rules = p.hub.gate(&format!("get:{RULES}"));
            let second = gates();
            let mut check = RulesCheck::default();
            let reconcile = bridge.reconcile_with(Some(&leases), &mut check);
            tokio::pin!(reconcile);
            if count == 5 {
                tokio::select! {
                    ()=rules.reached()=>{},
                    _=&mut reconcile=>panic!("missing rules read"),
                }
                p.clock.advance(delay);
            }
            for gate in &second {
                tokio::select! {
                    ()=gate.reached()=>{},
                    _=&mut reconcile=>panic!("missing second renewal"),
                }
            }
            p.clock.advance(chrono::Duration::seconds(seconds));
            for gate in second {
                gate.open();
            }
            if count == 4 {
                tokio::select! {
                    ()=rules.reached()=>{},
                    _=&mut reconcile=>panic!("missing rules read"),
                }
                p.clock.advance(delay);
            }
            rules.open();
            reconcile.await.unwrap();
            assert!(p.clock.now() < cutoff);
            assert!(leases.expiry() > cutoff);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_control_renewal_isolates_only_an_unreadable_replacement() {
        for malformed in [true, false] {
            let (mut bridge, p) = maintenance().await;
            let dir = tempfile::tempdir().unwrap();
            bridge.opts.data_dir = dir.path().into();
            let seat = control(&bridge, "desk").await;
            let key = seat::document("desk");
            let live = bridge.bus.hub.doc_get(&key).await.unwrap().unwrap();
            let mut replacement = live.value;
            if malformed {
                replacement = json!({});
            } else {
                replacement["serving"] = json!("other");
            }
            bridge
                .bus
                .hub
                .doc_update(&key, replacement, live.revision)
                .await
                .unwrap();
            let controls = [("desk".into(), seat.doc.clone())];
            bridge.seats.insert("desk".into(), seat);
            let now = p.clock.now();
            let leases = bound::Leases::new(now, bound::Leases::cutoff(now));
            let failure = bound::Admission::default()
                .during(
                    &bridge.bus,
                    &leases,
                    &controls,
                    std::future::pending::<()>(),
                )
                .await
                .unwrap_err();
            assert_eq!(bridge.renewal_failed(failure).await.is_ok(), malformed);
            assert_eq!(bridge.seats["desk"].held.is_some(), malformed);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_unfinished_worker_yields_and_the_next_gets_a_beat() {
        let (mut bridge, p) = maintenance().await;
        let first = "worker.impl.demo.1";
        let next = "worker.impl.demo.2";
        bridge.astray.extend([first.into(), next.into()]);
        let gate = p.hub.gate(&format!("get:{}", seat::document(first)));
        let beat = p.clock.now() + tuning::beat();
        let until = bridge.worker_deadline(beat, beat + tuning::beat());
        assert!(until < beat);
        {
            let pass = bridge.beat_bound(until);
            tokio::pin!(pass);
            tokio::select! { ()=gate.reached()=>{}, ()=&mut pass=>panic!("missed first worker") }
            p.clock.set(until);
            assert!(futures::poll!(pass).is_ready());
        }
        assert!(bridge.astray.contains(first));
        gate.open();
        bridge.beat_bound(p.clock.now() + tuning::beat()).await;
        assert!(!bridge.astray.contains(next));
    }

    #[tokio::test(start_paused = true)]
    async fn an_unverified_candidate_reserves_its_tree() {
        let (mut bridge, _) = maintenance().await;
        let name = "worker.impl.demo.1";
        bridge.state.maintenance.push_back(name.into());
        let tree = seat::tree(&seat::parts(name).unwrap(), &bridge.opts.host).unwrap();
        assert!(bridge.trees().await.others(&tree, &[]) == bound::Tree::Busy);
        bridge
            .beat_bound(bridge.bus.hub.clock().now() + tuning::beat())
            .await;
        assert!(bridge.trees().await.others(&tree, &[]) == bound::Tree::Free);
    }

    #[tokio::test(start_paused = true)]
    async fn slow_successful_reads_finish_tracking_over_several_beats() {
        use kit::testing::player::PLAYED_HOST;
        let (mut bridge, p) = maintenance().await;
        let dir = tempfile::tempdir().unwrap();
        bridge.opts.data_dir = dir.path().into();
        let name = "worker.impl.demo.12";
        let key = seat::document(name);
        let seat = json!(seat::parts(name).unwrap());
        let binding = json!({"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a","step":"dec-1"});
        let value = json!({"seat":seat,"repo":"demo","issue":12,"bindings":[binding]});
        bridge.bus.hub.doc_create(&key, value).await.unwrap();
        bridge.state.rules = json!({"models":{"model-a":{"family":"gpt"}},
            "accounts":{"login":{"host":PLAYED_HOST,"runtime":"codex"}}});
        // Observe, settle and recover each have a chance to finish.
        // Keep the reads slow until the inbox itself has opened.
        for _ in 0..3 {
            let gates: Vec<_> = (0..3).map(|_| p.hub.gate(&format!("get:{key}"))).collect();
            let until = bridge.worker_deadline(
                p.clock.now() + tuning::beat(),
                p.clock.now() + tuning::beat() + tuning::beat(),
            );
            let pass = bridge.beat_bound(until);
            tokio::pin!(pass);
            for gate in gates {
                tokio::select! {
                    ()=gate.reached()=>{p.clock.advance(chrono::Duration::seconds(10));gate.open();}
                    ()=&mut pass=>panic!("worker did not reach slow read"),
                }
            }
            pass.await;
        }
        assert!(bridge.bound[name].serves(PLAYED_HOST));
        assert!(p.hub.stored().iter().any(
            |m| m.subject == "evt.bridge.seat" && m.decode().unwrap().body["state"] == "bound"
        ));
        bridge.beat_bound(p.clock.now() + tuning::beat()).await;
        assert!(bridge.astray.is_empty());

        // Reporting an overdue helper is part of the same bounded sweep.
        bridge.bound.get_mut(name).unwrap().seen["asks"] = json!([{
            "id":"missing","kind":"debug","task":{"repo":"demo","issue":12}
        }]);
        let gate = p
            .hub
            .gate(&format!("get:{}", seat::document("worker.debug.demo.12")));
        let until = p.clock.now() + tuning::beat();
        {
            let pass = bridge.beat_bound(until);
            tokio::pin!(pass);
            tokio::select! { ()=gate.reached()=>{}, ()=&mut pass=>panic!("missed helper check") }
            p.clock.set(until);
            assert!(futures::poll!(pass).is_ready());
        }
        assert!(bridge.bound[name].serves(PLAYED_HOST));
        assert!(!bridge.state.told.contains("missing"));
        // The helper still has not answered. Ordinary maintenance runs
        // again and the same lookup remains pending across this beat.
        let reload = p.hub.gate(&format!("get:{key}"));
        let repeated = p
            .hub
            .gate(&format!("get:{}", seat::document("worker.debug.demo.12")));
        let until = p.clock.now() + tuning::beat();
        {
            let pass = bridge.beat_bound(until);
            tokio::pin!(pass);
            tokio::select! {
                ()=reload.reached()=>{},
                ()=&mut pass=>panic!("missing worker refresh"),
            }
            p.clock.advance(chrono::Duration::seconds(15));
            reload.open();
            assert!(futures::poll!(&mut pass).is_pending());
            p.clock.set(until);
            pass.await;
        }
        gate.open();
        tokio::select! {
            biased;
            ()=repeated.reached()=>panic!("restarted the helper lookup"),
            ()=bridge.beat_bound(p.clock.now()+tuning::beat())=>{},
        }
        assert!(bridge.state.told.contains("missing"));
    }

    #[tokio::test(start_paused = true)]
    async fn inventory_skips_remote_workers_before_the_live_read() {
        let (mut bridge, p) = maintenance().await;
        let key = seat::document("worker.impl.demo.1");
        let binding = json!({"number":1,"host":"other","account":"login","model":"model-a"});
        let seat = json!({"kind":"worker","role":"impl","repo":"demo","issue":1});
        let value = json!({"seat":seat,"repo":"demo","issue":1,"bindings":[binding]});
        bridge.bus.hub.doc_create(&key, value).await.unwrap();
        let gate = p.hub.gate(&format!("get:{key}"));
        tokio::select! { ()=gate.reached()=>panic!("read a remote worker"), result=bridge.find_bound()=>assert!(result.unwrap().is_empty()) }
        assert!(bridge.bound.is_empty());
        gate.open();
        let invalid = seat::document("worker.impl.demo.2");
        bridge
            .bus
            .hub
            .doc_create(&invalid, json!({}))
            .await
            .unwrap();
        let fallback = bridge.inventory_by_key().await.unwrap();
        assert_eq!(fallback, ["worker.impl.demo.2"]);
        // With no usable snapshot on a beat, reserve the keys first.
        let gate = p.hub.gate(&format!("get:{key}"));
        tokio::select! {
            ()=gate.reached()=>panic!("discovery tried a serial live scan"),
            result=bridge.keys_for_discovery()=>assert!(result.unwrap().contains(&"worker.impl.demo.1".to_string())),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_previous_boot_leaves_no_inactive_answer_in_the_outbox() {
        let (mut bridge, _) = maintenance().await;
        let host = bridge.opts.host.clone();
        let body =
            json!({"hold":7,"host":host,"boot":"20250101T000000Z","outcome":"stopped","seats":[]});
        bridge
            .drain
            .rows
            .insert(7, json!({"id":"drain-seven","body":body,"published":true}));
        assert!(bridge.drain.save(&bridge.bus, &bridge.boot).await.unwrap());
        bridge.state.revision = 10;
        bridge.remember_holds().await.unwrap();
        let loaded = Drain::load(&bridge.bus, &host, &bridge.boot).await.unwrap();
        assert!(loaded.rows.is_empty());
        bridge.drain = loaded;
        bridge.state.holds =
            serde_json::from_value(json!([{"id":7,"host":host,"restart":true,"reason":"restart"}]))
                .unwrap();
        bridge.remember_holds().await.unwrap();
        assert!(bridge.drain.rows.is_empty());
    }

    #[test]
    fn the_oldest_receipts_go_first_whatever_the_clock_says() {
        let request = |id: &str| {
            let message = json!({"env":{"id":id,"kind":"req.bridge.run","v":1,
                "time":"20261219T120000Z","sender":"operator"},"body":{"reason":"cancel"}});
            let bytes = serde_json::to_vec(&message).unwrap();
            Message::decode(&bytes, kit::Place::new("requests", 0)).unwrap()
        };
        let now = kit::clock::parse_stamp("20261219T120000Z").unwrap();
        // One of a bridge before this one has no time.
        let mut value = json!({"wait_ends":{"z":{"reply":{"state":"done"}}}});
        let held = |value: &Value| {
            let rows = value["wait_ends"].as_object().unwrap();
            let mut ids: Vec<_> = rows.keys().cloned().collect();
            ids.sort();
            ids
        };
        keep_receipt(&mut value, &request("y"), now, 3).unwrap();
        // The clock stands still, then goes back.
        keep_receipt(&mut value, &request("x"), now, 3).unwrap();
        assert_eq!(held(&value), ["x", "y", "z"]);
        let back = now - chrono::Duration::seconds(5);
        keep_receipt(&mut value, &request("w"), back, 3).unwrap();
        assert_eq!(held(&value), ["w", "x", "y"]);
        // A lowered number takes as many as it has to.
        keep_receipt(&mut value, &request("v"), back, 2).unwrap();
        assert_eq!(held(&value), ["v", "w"]);
    }

    #[test]
    fn a_large_request_leaves_a_small_receipt_that_still_tells_it_from_another() {
        let request = |id: &str, field: &str, byte: &str| {
            let mut message = json!({"env":{"id":id,"kind":"req.bridge.run","v":1,
                "time":"20261219T120000Z","sender":"operator","about":{"repo":"demo"}},
                "body":{"reason":"cancel"}});
            let place = message.pointer_mut(field).unwrap();
            place["later"] = json!(format!("{}{byte}", "x".repeat(600_000)));
            let bytes = serde_json::to_vec(&message).unwrap();
            Message::decode(&bytes, kit::Place::new("requests", 0)).unwrap()
        };
        let now = kit::clock::parse_stamp("20261219T120000Z").unwrap();
        // One that a bridge before this one kept whole.
        let old = request("old", "/body", "a");
        let mut value = json!({"wait_ends":{"old":{"env":old.env.fixed(),"body":old.body,
            "reply":Reply::done()}}});
        let done = Some(Reply::done().repeated());
        assert_eq!(replay_wait(&value, &old), done);
        for (id, field) in [("body", "/body"), ("env", "/env/about")] {
            let msg = request(id, field, "a");
            keep_receipt(&mut value, &msg, now, 32).unwrap();
            assert_eq!(replay_wait(&value, &msg), done);
            let other = replay_wait(&value, &request(id, field, "b")).unwrap();
            assert_eq!(other, Reply::refused("request ID already used"));
        }
        assert_eq!(replay_wait(&value, &old), done);
        assert!(value.to_string().len() < 3 * WHOLE_REQUEST);
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_bind_is_done_only_for_the_binding_that_its_step_wrote() {
        let contracts = PathBuf::from("../../contracts");
        let p = kit::testing::player::Player::new(std::slice::from_ref(&contracts)).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let worker = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        let binding = json!({"number":1,"host":"one","account":"login","model":"model-a",
            "step":"dec-1","request":"r"});
        let doc = json!({"seat":worker,"repo":"demo","issue":12,"bindings":[binding]});
        bus.hub
            .doc_create("doc.bridge.seat.worker.impl.demo.12", doc.clone())
            .await
            .unwrap();
        let ask = |body: Value| {
            let (env, body) = Draft::new("req.bridge.bind", body)
                .stamp("coordinator", &kit::ScriptedClock::at_epoch());
            Message {
                env,
                body,
                place: kit::Place::new("requests", 1),
            }
        };
        let same = json!({"worker":worker,"number":1,"host":"one","account":"login",
            "model":"model-a","step":"dec-1"});
        assert!(bind_written(&bus, &ask(same.clone())).await.unwrap());
        for (key, other) in [("host", "two"), ("account", "other"), ("model", "model-b")] {
            let mut body = same.clone();
            body[key] = json!(other);
            assert!(!bind_written(&bus, &ask(body)).await.unwrap(), "{key}");
        }
        // Another worker's document under the key confirms nothing.
        let key = "doc.bridge.seat.worker.impl.demo.14";
        bus.hub.doc_create(key, doc.clone()).await.unwrap();
        let mut other = same.clone();
        other["worker"]["issue"] = json!(14);
        assert!(bind_written(&bus, &ask(other)).await.is_err());
        // The life counts as where the bind is decided: none is asked of any.
        let mut later = doc.clone();
        later["seat"]["issue"] = json!(13);
        later["issue"] = json!(13);
        later["bindings"][0]["life"] = json!(118204);
        bus.hub
            .doc_create("doc.bridge.seat.worker.impl.demo.13", later)
            .await
            .unwrap();
        for (issue, life, done) in [(12, 118204, false), (13, 118204, true), (13, 118205, false)] {
            let mut body = same.clone();
            body["worker"]["issue"] = json!(issue);
            assert!(bind_written(&bus, &ask(body.clone())).await.unwrap());
            body["life"] = json!(life);
            let written = bind_written(&bus, &ask(body)).await.unwrap();
            assert_eq!(written, done, "{issue} {life}");
        }
    }

    /// The service's own stop waits for the request that it is at, so the loop lets go
    /// of every request before it says that it has stopped.
    #[tokio::test(start_paused = true)]
    async fn startup_retires_the_reader_left_after_a_worker_drained() {
        let p = kit::testing::player::Player::new(&["../../contracts".into()]).unwrap();
        let data = tempfile::tempdir().unwrap();
        let hub = p.connect(&p.identity("bridge"));
        let host = hub.host().unwrap();
        let opts: Options = serde_json::from_value(json!({
            "host":host,"roles":"roles","data_dir":data.path()
        }))
        .unwrap();
        let name = "worker.impl.demo.12";
        let seat = seat::parts(name).unwrap();
        let key = seat::document(name);
        let durable = bound::durable(name);
        let mut record = json!({"seat":seat,"repo":"demo","issue":12,
            "bindings":[{"number":1,"host":host,"account":"login","model":"model-a"}]});
        let revision = hub.doc_create(&key, record.clone()).await.unwrap();
        let old = hub
            .expiring_note_inbox(&durable, &seat, opts.tuning.note_reader_idle())
            .await
            .unwrap();
        // The previous process stopped after recording the drain and before
        // submitting the retirement update.
        record["cleared_by"] = json!({"revision":revision.0,"drained":true});
        hub.doc_update(&key, record, revision).await.unwrap();
        drop(old);
        assert!(
            hub.note_readers()
                .await
                .unwrap()
                .iter()
                .any(|(name, _)| name == &durable)
        );

        // Hold ordinary seat discovery so the call for this seat is the sweep.
        let rules = p.hub.gate(&format!("get:{RULES}"));
        let lookup = p.hub.gate(&format!("get:{key}"));
        let bridge = start(hub.clone(), opts, Boot::new(hub.clock().now(), None))
            .await
            .unwrap();
        lookup.reached().await;
        let other = lock::SeatLocks::default();
        let name = seat::lock(&seat).unwrap();
        assert!(other.elsewhere(data.path(), &name).unwrap());
        lookup.open();
        rules.open();
        bridge
            .leave(&mut Locks::default(), futures::stream::pending())
            .await
            .unwrap();
        p.clock.advance(chrono::Duration::minutes(1));
        assert!(
            !hub.note_readers()
                .await
                .unwrap()
                .iter()
                .any(|(name, _)| name == &durable)
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_stop_during_the_start_lets_go_of_a_bind_that_waits() {
        use kit::testing::player::{PLAYED_HOST, Player};
        let dir = tempfile::tempdir().unwrap();
        let opts = Options {
            host: PLAYED_HOST.into(),
            roles: "roles".into(),
            data_dir: dir.path().into(),
            staged: None,
            tree: None,
            models: Default::default(),
            adaptors: Default::default(),
            tuning: Default::default(),
            hub: None,
            logins: Default::default(),
            file: None,
            played: None,
            played_tree: None,
            played_command: None,
            played_user: None,
        };
        let p = Player::new(&["../../contracts".into()]).unwrap();
        let hub = p.connect(&p.identity("bridge"));
        let bus = Bus {
            hub: hub.clone(),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let ask = || {
            let (env, body) = Draft::new("req.bridge.bind", json!({}))
                .stamp("coordinator", &kit::ScriptedClock::at_epoch());
            let place = kit::Place::new("requests", 1);
            let (reply, asked) = oneshot::channel();
            let msg = Message { env, body, place };
            let seat = None;
            (RunRequest { msg, seat, reply }, asked)
        };
        let (unknown, mut again) = ask();
        let bridge = Bridge {
            shown: Default::default(),
            waiting: Default::default(),
            accounts: Default::default(),
            claims: Default::default(),
            drain: Drain::load(&bus, PLAYED_HOST, &Boot::new(bus.hub.clock().now(), None))
                .await
                .unwrap(),
            opts,
            bus,
            boot: Boot::new(hub.clock().now(), None),
            seats: BTreeMap::new(),
            state: RunState::default(),
            bound: BTreeMap::new(),
            astray: Default::default(),
            binds: vec![unknown],
            unrouted_mends: VecDeque::new(),
            chores: Default::default(),
            turns: Turns::new(),
        };
        let rules = hub.doc_watch(RULES).await.unwrap();
        let (requests, waiting) = mpsc::channel(16);
        let (stops, stopped) = mpsc::channel(1);
        let starts = p.hub.gate(&format!("get:{RULES}"));
        let serving = tokio::spawn(async move {
            let mut bridge = bridge;
            bridge.serve_inbox(rules, waiting, stopped).await
        });
        starts.reached().await;
        let (bind, mut asked) = ask();
        assert!(requests.send(bind).await.is_ok());
        let (done, given) = oneshot::channel();
        assert!(stops.send(Stop::Leave(done)).await.is_ok());
        given.await.unwrap();
        // Closed, and not only empty: nobody waits for a reply any more.
        for reply in [&mut asked, &mut again] {
            let left = reply.try_recv().unwrap_err();
            assert_eq!(left, oneshot::error::TryRecvError::Closed);
        }
        assert!(requests.send(ask().0).await.is_err());
        serving.abort();
    }

    #[derive(Clone, Copy)]
    enum ReplayPhase {
        Proposing,
        Confirming,
        Confirmed,
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_retirement_proposal_does_not_block_closure() {
        closure_during_retired_replay(ReplayPhase::Proposing).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_retirement_confirmation_does_not_block_closure() {
        closure_during_retired_replay(ReplayPhase::Confirming).await;
    }

    #[tokio::test(start_paused = true)]
    async fn takeover_preserves_an_authorized_retirement_replay() {
        closure_during_retired_replay(ReplayPhase::Confirmed).await;
    }

    async fn closure_during_retired_replay(phase: ReplayPhase) {
        use kit::testing::player::{PLAYED_HOST, Player};
        let dir = tempfile::tempdir().unwrap();
        let opts = Options {
            host: PLAYED_HOST.into(),
            roles: "roles".into(),
            data_dir: dir.path().into(),
            staged: None,
            tree: None,
            models: Default::default(),
            adaptors: Default::default(),
            tuning: Default::default(),
            hub: None,
            logins: Default::default(),
            file: None,
            played: None,
            played_tree: None,
            played_command: None,
            played_user: None,
        };
        let p = Player::new(&["../../contracts".into()]).unwrap();
        let bus = Bus {
            hub: p.connect(&p.identity("bridge")),
            contracts: Arc::new(Mutex::new(
                Contracts::open(&["../../contracts".into()]).unwrap(),
            )),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let key = "doc.bridge.seat.control.desk";
        let journal = "doc.bridge.recovery.desk";
        let about = json!({"repo":"demo","issue":12,"ask":"pending"});
        let event = json!({"kind":"evt.roles.asked","v":1,"id":"pending","role":"designer",
            "sender":bus.hub.identity(),"turn":"20261219T120000Z-first-desk-1","about":about,
            "body":{"ask":"debug","run":"20261218-170500-9c2e41","text":"Investigate"}});
        let ask = json!({"id":"pending","event_id":"pending","kind":"debug","task":{"repo":"demo","issue":12}});
        bus.hub
            .doc_create(
                key,
                json!({"seat":{"kind":"control","name":"desk"},
            "serving":PLAYED_HOST,"asks":[ask],"events":[event]}),
            )
            .await
            .unwrap();
        let rules = p
            .connect("rules")
            .doc_create(RULES, json!({}))
            .await
            .unwrap();
        let mut bridge = Bridge {
            shown: Default::default(),
            waiting: Default::default(),
            accounts: Default::default(),
            claims: Default::default(),
            drain: Drain::load(&bus, PLAYED_HOST, &Boot::new(bus.hub.clock().now(), None))
                .await
                .unwrap(),
            opts: opts.clone(),
            boot: Boot::new(bus.hub.clock().now(), None),
            seats: BTreeMap::new(),
            state: RunState {
                retiring_docs: vec![key.into()],
                ..Default::default()
            },
            bound: BTreeMap::new(),
            astray: Default::default(),
            binds: Vec::new(),
            unrouted_mends: VecDeque::new(),
            chores: Default::default(),
            turns: Turns::new(),
            bus,
        };
        // These gates apply to the replay. Recording retirement creates the
        // journal, which does not pass the update gates.
        let confirmed = matches!(phase, ReplayPhase::Confirmed);
        let (before_write, mut after_write) = match phase {
            ReplayPhase::Proposing => (Some(p.hub.gate(&format!("put:{journal}"))), None),
            ReplayPhase::Confirming => {
                p.hub.gate(&format!("put:{journal}")).open(); // Proposal.
                (Some(p.hub.gate(&format!("put:{journal}"))), None)
            }
            ReplayPhase::Confirmed => {
                p.hub.gate(&format!("wrote:{journal}")).open(); // Proposal reply.
                (None, Some(p.hub.gate(&format!("wrote:{journal}"))))
            }
        };
        bridge.recover_retired().await.unwrap();
        match &before_write {
            Some(gate) => gate.reached().await,
            None => after_write.as_ref().unwrap().reached().await,
        }

        let opts = Options {
            host: "second".into(),
            data_dir: dir.path().join("second"),
            ..opts
        };
        let successor = Bus {
            hub: p.connect("bridge.second"),
            contracts: bridge.bus.contracts.clone(),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let cfg = SeatConfig {
            name: "desk".into(),
            role: "designer".into(),
            text: String::new(),
            binding: json!({"host":"second","account":"login","runtime":"codex","family":"gpt","model":"model-a"}),
        };
        let mut seat = SeatRt::take_seat(&opts, &successor, cfg)
            .await
            .unwrap()
            .unwrap();
        // B's prepare stays unanswered while A is unavailable.
        let mailbox = format!("doc.bridge.replay.{PLAYED_HOST}");
        p.hub
            .until(|hub| hub.writes().iter().any(|write| write.name == mailbox))
            .await;
        if let Some(gate) = before_write {
            let reply = p.hub.gate(&format!("wrote:{journal}"));
            gate.open();
            reply.reached().await;
            after_write = Some(reply);
        }
        p.connect("coordinator")
            .send_note(
                "desk",
                Draft::new("note.closed", json!({"text":"Closed"}))
                    .id("closed")
                    .about(kit::About {
                        repo: Some("demo".into()),
                        issue: Some(12),
                        ..Default::default()
                    }),
            )
            .await
            .unwrap();
        let close = successor.hub.fetch("closed").await.unwrap().unwrap();
        seat.on_delivery(&successor, Delivery::detached(close))
            .await
            .unwrap();
        let state = RunState {
            revision: rules.0,
            ..Default::default()
        };
        let mut turns = Turns::new();
        seat.start_next(&successor, &state, &opts, &mut turns, &Default::default())
            .await
            .unwrap();
        turns.abort_all();
        let live = successor.hub.doc_get(key).await.unwrap().unwrap();
        assert_eq!(live.value["serving"], "second");
        if confirmed {
            assert!(live.value.get("turn").is_none());
            assert_eq!(live.value["asks"], json!([ask]));
        } else {
            // The task's closure ends its topic and starts no turn.
            let topic = successor
                .hub
                .doc_get("doc.bridge.seat.topic.desk.demo.12")
                .await
                .unwrap()
                .unwrap();
            assert!(topic.value["ended"].is_object());
            assert_eq!(live.value["asks"], json!([]));
            assert!(live.value.get("events").is_none());
        }

        after_write.unwrap().open();
        let (_, result) = bridge.state.retirements.join_next().await.unwrap().unwrap();
        assert!(result.is_err());
        assert!(successor.hub.fetch("pending").await.unwrap().is_none());
        assert_eq!(
            successor.hub.doc_get(key).await.unwrap().unwrap().revision,
            live.revision
        );
        seat.replays.shutdown().await;
    }

    enum RetirementCase {
        MarkedHandoff,
        UnmarkedHandoff,
        FullUnmarked,
        RevisionGrowth,
    }

    #[tokio::test(start_paused = true)]
    async fn a_legacy_successor_can_claim_during_retirement_retries() {
        retire_legacy_seat(RetirementCase::MarkedHandoff).await;
        retire_legacy_seat(RetirementCase::UnmarkedHandoff).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_unmarked_seat_keeps_claim_space_after_failed_replays() {
        retire_legacy_seat(RetirementCase::FullUnmarked).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_full_legacy_seat_can_retire_an_already_published_event() {
        retire_legacy_seat(RetirementCase::RevisionGrowth).await;
    }

    async fn retire_legacy_seat(case: RetirementCase) {
        use kit::testing::player::{PLAYED_HOST, Player};
        let retained = matches!(case, RetirementCase::RevisionGrowth);
        let full_unmarked = matches!(case, RetirementCase::FullUnmarked);
        let unmarked_handoff = matches!(case, RetirementCase::UnmarkedHandoff);
        let marked = !full_unmarked && !unmarked_handoff;
        let host = if full_unmarked {
            "played-host2"
        } else {
            PLAYED_HOST
        };
        let successor_host = match case {
            RetirementCase::RevisionGrowth => "second-host".into(),
            RetirementCase::FullUnmarked => "played-node2".into(),
            RetirementCase::UnmarkedHandoff => "a".repeat(32),
            RetirementCase::MarkedHandoff => "second".into(),
        };
        let dir = tempfile::tempdir().unwrap();
        let opts = Options {
            host: host.into(),
            roles: "roles".into(),
            data_dir: dir.path().into(),
            staged: None,
            tree: None,
            models: Default::default(),
            adaptors: Default::default(),
            tuning: Default::default(),
            hub: None,
            logins: Default::default(),
            file: None,
            played: None,
            played_tree: None,
            played_command: None,
            played_user: None,
        };
        let p = Player::new(&["../../contracts".into()]).unwrap();
        let bus = Bus {
            hub: p.connect(&format!("bridge.{host}")),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let boot = Boot::new(bus.hub.clock().now(), None);
        let mut bridge = empty_bridge(bus, opts, boot).await;
        let key = "doc.bridge.seat.control.desk";
        let task = json!({"repo":"demo","issue":12});
        let ask = json!({"id":"pending","event_id":"pending","kind":"debug","task":task});
        let mut event = json!({"kind":"evt.roles.asked","v":1,"id":"pending","role":"designer",
            "sender":bridge.bus.hub.identity(),"turn":"20261219T120000Z-first-desk-1",
            "about":{"repo":"demo","issue":12,"ask":"pending"},
            "body":{"ask":"debug","run":"20261218-170500-9c2e41","text":"Investigate"},"publishing":true});
        if !marked {
            event.as_object_mut().unwrap().remove("publishing");
        }
        let mut value = json!({"seat":{"kind":"control","name":"desk"},
            "serving":host,"asks":[ask],"events":[event]});
        let hub = &bridge.bus.hub;
        let limit = kit::hub::nats::MAX_DOC_BYTES
            - match case {
                RetirementCase::RevisionGrowth => 52,
                RetirementCase::FullUnmarked => 64,
                // At this size the longest successor fits with a 20-digit revision.
                RetirementCase::UnmarkedHandoff | RetirementCase::MarkedHandoff => {
                    71 + 32 - host.len()
                }
            };
        value["padding"] = json!("");
        let size = serde_json::to_vec(&value).unwrap().len();
        value["padding"] = json!("a".repeat(limit - size));
        if retained {
            let about = serde_json::from_value(event["about"].clone()).unwrap();
            hub.publish(
                Draft::new("evt.roles.asked", event["body"].clone())
                    .id("pending")
                    .from_seat("desk", "designer")
                    .about(about),
            )
            .await
            .unwrap();
        }
        let initial = if retained {
            for i in 1..9 {
                hub.doc_create(&format!("doc.bridge.test.{i}"), json!({}))
                    .await
                    .unwrap();
            }
            let previous = hub.doc_create(key, value.clone()).await.unwrap();
            assert_eq!(previous, Revision(9));
            let revision = hub.doc_update(key, value, previous).await.unwrap();
            assert_eq!(revision, Revision(10));
            revision
        } else {
            if unmarked_handoff {
                for i in 1..100 {
                    hub.doc_create(&format!("doc.bridge.test.{i}"), json!({}))
                        .await
                        .unwrap();
                }
            }
            hub.doc_create(key, value).await.unwrap()
        };
        if retained {
            bridge.state.retiring_docs.push(key.into());
            let legacy = p.hub.connect(&format!("bridge.{successor_host}"));
            let wrote = p.hub.gate(&format!("wrote:{key}"));
            let retiring = async {
                bridge.recover_retired().await.unwrap();
                let (_, result) = bridge.state.retirements.join_next().await.unwrap().unwrap();
                result.unwrap();
            };
            tokio::pin!(retiring);
            tokio::select! {
                () = &mut retiring => panic!("missed retirement write"),
                () = wrote.reached() => {}
            }
            // A legacy successor reads the commit before the old holder sees
            // its reply. The existing lease lasts through the shrinking write.
            let settled = legacy.doc_get(key).await.unwrap().unwrap();
            assert_eq!(settled.value["serving"], host);
            assert!(legacy.clock().now() - settled.created < activity::GAP);
            assert!(settled.value.get("events").is_none());
            let mut candidate = settled.value.clone();
            candidate["serving"] = json!(successor_host);
            assert!(recovery::seat_write_fits(&candidate, settled.revision).unwrap());
            wrote.open();
            retiring.await;
            let released = legacy.doc_get(key).await.unwrap().unwrap();
            let mut value = released.value;
            assert!(value.get("serving").is_none());
            assert!(value.get("retired").is_none());
            assert!(value.get("events").is_none());
            assert_eq!(value["asks"], json!([ask]));
            assert!(
                p.hub
                    .writes()
                    .iter()
                    .filter(|w| w.name == key)
                    .all(|w| serde_json::to_vec(&w.value).unwrap().len() <= limit)
            );
            let handoff = p
                .hub
                .writes()
                .into_iter()
                .find(|w| w.name == key && w.revision > initial)
                .unwrap();
            assert!(
                serde_json::to_vec(&handoff.value).unwrap().len() + 53
                    <= kit::hub::nats::MAX_DOC_BYTES
            );
            value["serving"] = json!(successor_host);
            assert!(recovery::seat_write_fits(&value, released.revision).unwrap());
            legacy
                .doc_update(key, value, released.revision)
                .await
                .unwrap();
            return;
        }

        let mut surrendered = None;
        bridge.state.retiring_docs.push(key.into());
        for _ in 0..if full_unmarked { 4 } else { 2 } {
            p.hub.cut("evt.roles.asked", 0);
            bridge.recover_retired().await.unwrap();
            let (key, result) = bridge.state.retirements.join_next().await.unwrap().unwrap();
            assert!(result.is_err());
            bridge.state.retiring_docs.push(key.clone());
            let live = bridge.bus.hub.doc_get(&key).await.unwrap().unwrap();
            if full_unmarked {
                assert_eq!(live.value["serving"], host);
                assert_eq!(live.revision, initial);
            } else {
                assert!(live.value.get("serving").is_none());
            }
            surrendered.get_or_insert(live.revision);
            assert_eq!(live.value["events"][0]["publishing"] == true, marked);
            p.clock.advance(chrono::Duration::seconds(30));
        }

        let successor = Bus {
            hub: Arc::new(p.hub.connect(&format!("bridge.{successor_host}"))),
            publications: Default::default(),
            bound: Default::default(),
            contracts: bridge.bus.contracts.clone(),
            senders: Default::default(),
            link: None,
        };
        let live = successor.hub.doc_get(key).await.unwrap().unwrap();
        assert!(
            live.value.get("serving").is_none()
                || successor.hub.clock().now() - live.created >= activity::GAP
        );
        let mut claimed = live.value;
        claimed["serving"] = json!(successor_host);
        let header = format!(
            "NATS/1.0\r\nNats-Expected-Last-Subject-Sequence: {}\r\n\r\n",
            live.revision.0
        )
        .len();
        assert!(
            serde_json::to_vec(&claimed).unwrap().len() + header <= kit::hub::nats::MAX_DOC_BYTES
        );
        assert_eq!(Some(live.revision), surrendered);
        successor
            .hub
            .doc_update(key, claimed, live.revision)
            .await
            .unwrap();
        let live = successor.hub.doc_get(key).await.unwrap().unwrap();
        assert_eq!(live.value["serving"], successor_host);
        assert!(live.value.get("retired").is_none());
        assert_eq!(live.value["asks"], json!([ask]));
        assert_eq!(live.value["events"][0]["id"], "pending");
        let sender = &bridge.bus;
        let legacy_prepare = requests::exchange(
            &successor,
            sender.hub.identity(),
            "desk",
            json!({"event":"pending","prepare":true}),
        );
        tokio::select! {
            reply = legacy_prepare => assert_eq!(reply.unwrap(), Value::Null),
            result = requests::serve_replays(sender.clone()) => panic!("sender stopped: {result:?}"),
        }
        let opts = Options {
            host: successor_host.clone(),
            data_dir: dir.path().join("second"),
            ..bridge.opts.clone()
        };
        let cfg = SeatConfig {
            name: "desk".into(),
            role: "designer".into(),
            text: String::new(),
            binding: json!({"host":successor_host,"account":"login","runtime":"codex","family":"gpt","model":"model-a"}),
        };
        let mut upgraded = SeatRt::take_seat(&opts, &successor, cfg)
            .await
            .unwrap()
            .unwrap();
        tokio::select! {
            result = upgraded.replays.join_next() => result.unwrap().unwrap().unwrap(),
            result = requests::serve_replays(sender.clone()) => panic!("sender stopped: {result:?}"),
        }
        let live = successor.hub.doc_get(key).await.unwrap().unwrap();
        assert!(live.value.get("events").is_none());
        assert_eq!(live.value["asks"], json!([ask]));
        assert!(successor.hub.fetch("pending").await.unwrap().is_some());
        bridge.recover_retired().await.unwrap();
        assert!(bridge.state.retiring_docs.is_empty());
        assert!(bridge.state.retirements.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn retirement_releases_after_a_test_replay_commits_but_loses_its_reply() {
        use kit::testing::player::{PLAYED_HOST, Player};
        let dir = tempfile::tempdir().unwrap();
        let opts = Options {
            host: PLAYED_HOST.into(),
            roles: "roles".into(),
            data_dir: dir.path().into(),
            staged: None,
            tree: None,
            models: Default::default(),
            adaptors: Default::default(),
            tuning: Default::default(),
            hub: None,
            logins: Default::default(),
            file: None,
            played: None,
            played_tree: None,
            played_command: None,
            played_user: None,
        };
        let p = Player::new(&["../../contracts".into()]).unwrap();
        let clock = p.clock.clone();
        let hub = p.connect(&p.identity("bridge"));
        let tester = p.connect(&p.identity("tester"));
        let coordinator = p.connect("coordinator");
        let mut tests = tester.requests("tester").await.unwrap();
        let bus = Bus {
            hub: hub.clone(),
            contracts: Arc::new(Mutex::new(p.contracts)),
            publications: Default::default(),
            bound: Default::default(),
            senders: Default::default(),
            link: None,
        };
        let boot = Boot::new(bus.hub.clock().now(), None);
        let mut bridge = empty_bridge(bus, opts, boot).await;
        let key = "doc.bridge.seat.control.desk";
        let id = "20261218-170500-9c2e41";
        let mut ask =
            json!({"id":"test-y","kind":"test","ref":id,"task":{"repo":"demo","issue":12}});
        ask["request"] = json!({"sender":hub.identity(),"role":"designer",
            "about":{"repo":"demo","issue":12,"ask":"test-y"},
            "body":{"repo":"demo","id":id,"kind":"custom","build":"20261127-083000-3fa9c1",
                "steps":["unit"],"notify":"desk"}});
        hub.doc_create(
            key,
            json!({"seat":{"kind":"control","name":"desk"},"asks":[ask]}),
        )
        .await
        .unwrap();
        let cfg = |name: &str| SeatConfig {
            name: name.into(),
            role: "designer".into(),
            binding: json!({"host":PLAYED_HOST,"account":"login","runtime":"codex","family":"gpt","model":"model-a"}),
            text: String::new(),
        };
        bridge
            .take_seats(vec![cfg("desk"), cfg("other")])
            .await
            .unwrap();
        let delivery = tests.next().await.unwrap().unwrap();
        let msg = delivery.message.as_ref().unwrap();
        let mut seat = bridge.seats.remove("desk").unwrap();
        seat.retiring = true;
        seat.beat(&bridge.bus, &bridge.state).await.unwrap();

        // The off beat has dropped the record lock. Abort the writer after
        // the hub has committed acceptance but before save sees the revision.
        let committed = p.hub.gate(&format!("wrote:{key}"));
        tester
            .answer(
                msg,
                json!({"id":msg.env.id,"state":"accepted","value":{"id":id}}),
            )
            .await
            .unwrap();
        delivery.ack().await.unwrap();
        committed.reached().await;
        bridge.finish_retirement(seat).await.unwrap();
        let released = hub.doc_get(key).await.unwrap().unwrap().value;
        assert!(released.get("serving").is_none());
        ask.as_object_mut().unwrap().remove("request");
        assert_eq!(released["asks"], json!([ask]));

        coordinator
            .send_note(
                "other",
                Draft::new("note.assign", json!({"text":"work"})).id("more"),
            )
            .await
            .unwrap();
        let (name, next) = next_delivery(&mut bridge.seats).await;
        let other = bridge.seats.get_mut(&name).unwrap();
        other
            .on_delivery(&bridge.bus, next.unwrap().unwrap())
            .await
            .unwrap();
        assert_eq!(other.pending.len(), 1);
        bridge.reconcile().await.unwrap();

        // Someone wrote a turn into the document of a seat that is over: it is recovered
        // as one that a stopped bridge left, and only then released.
        let other = bridge.seats.remove("other").unwrap();
        let key = "doc.bridge.seat.control.other";
        let live = hub.doc_get(key).await.unwrap().unwrap();
        let mut value = live.value;
        value["turn"] = json!({"id":"20261219T120000Z-other-1","started_at":"20261219T120000Z",
            "notes":["gone"],"end_id":"end"});
        hub.doc_update(key, value, live.revision).await.unwrap();
        bridge.finish_retirement(other).await.unwrap();
        assert_eq!(bridge.state.retiring_docs, [key]);
        bridge.recover_retired().await.unwrap();
        assert!(bridge.state.retiring_docs.is_empty());
        let released = hub.doc_get(key).await.unwrap().unwrap().value;
        assert!(released.get("serving").is_none() && released.get("turn").is_none());

        // A worker whose document was held, and whose next look failed at the hub, is only
        // astray. Notes can have come since, so its asks wait once its inbox opens.
        let name = "worker.impl.demo.12";
        let seat = json!({"kind":"worker","role":"impl","repo":"demo","issue":12});
        let binding = json!({"number":1,"host":PLAYED_HOST,"account":"login","model":"model-a"});
        let worker = json!({"seat":seat,"repo":"demo","issue":12,"bindings":[binding]});
        hub.doc_create(&seat::document(name), worker).await.unwrap();
        bridge.state.rules = json!({"models":{"model-a":{"family":"gpt"}},
            "accounts":{"login":{"host":PLAYED_HOST,"runtime":"codex"}}});
        bridge.astray.insert(name.into());
        bridge.beat_bound(p.clock.now() + tuning::beat()).await;
        assert!(bridge.astray.is_empty());
        let now = hub.clock().now();
        let worker = &bridge.bound[name];
        assert!(worker.serves(PLAYED_HOST) && !worker.asks_here(PLAYED_HOST, now));
        let later = now + kit::hub::nats::ACK_WAIT;
        assert!(worker.asks_here(PLAYED_HOST, later));
        let handover = cfg("handover");
        let returning = cfg("returning");
        bridge
            .take_seats(vec![handover.clone(), returning.clone()])
            .await
            .unwrap();
        coordinator
            .send_note(
                "handover",
                Draft::new("note.assign", json!({"text":"work"})).id("handover-note"),
            )
            .await
            .unwrap();
        let (_send, mut requests) = mpsc::channel(1);
        bridge.step_down(&mut requests).await;
        let sibling = Bus {
            bound: Default::default(),
            ..bridge.bus.clone()
        };
        let _returning = SeatRt::take_seat(&bridge.opts, &sibling, returning)
            .await
            .unwrap()
            .unwrap();
        clock.advance(chrono::Duration::seconds(11));
        let readers = hub.note_readers().await.unwrap();
        assert!(
            readers
                .iter()
                .any(|(reader, _)| reader == "control-returning")
        );
        assert!(
            readers
                .iter()
                .any(|(reader, _)| reader == "control-handover")
        );
        assert!(
            !readers
                .iter()
                .any(|(reader, filters)| reader.starts_with("seat-")
                    && filters == &["note.worker.impl.demo.12"])
        );
        let mut successor = SeatRt::take_seat(&bridge.opts, &sibling, handover)
            .await
            .unwrap()
            .unwrap();
        let note = successor.inbox.next().await.unwrap().unwrap();
        assert_eq!(note.message.as_ref().unwrap().env.id, "handover-note");
    }

    #[tokio::test(start_paused = true)]
    async fn go_on_applies_to_the_live_warning_and_rejects_stale_and_duplicate_answers() {
        let (decision, mut answers) = mpsc::channel(4);
        let (env, body) = Draft::new("note.assign", json!({}))
            .stamp("coordinator", &kit::ScriptedClock::at_epoch());
        let delivery = Delivery::detached(Message {
            env,
            body,
            place: kit::Place::new("notes", 1),
        });
        let mut run = RunningTurn {
            id: "turn".into(),
            job: "turn".into(),
            decision,
            delivery: Some(delivery),
            mend: None,
            more: Vec::new(),
            topic: None,
            claims: None,
            login: Value::Null,
            moved: false,
            warning: Arc::new(Mutex::new(Some("soft-limit-current".into()))),
            ending: false,
        };
        let mut answer = json!({"warning":"soft-limit-old","decision":{"action":"go-on","after_secs":30},"reason":"finishing"});
        assert_eq!(
            run.answer(&answer, "coordinator").state,
            kit::State::Refused
        );
        answer["warning"] = json!("soft-limit-current");
        assert_eq!(
            run.answer(&answer, "coordinator").state,
            kit::State::Accepted
        );
        assert_eq!(
            run.answer(&answer, "coordinator").state,
            kit::State::Refused
        );
        // An end whose command is gone meanwhile is refused before anything is kept of it. One
        // that was judged in time is sent, whatever became of the warning since.
        let end = json!({"decision":{"action":"end"},"reason":"finished"});
        let (gone, _) = mpsc::channel(1);
        let live = std::mem::replace(&mut run.decision, gone);
        let refused = run.decide(&end, "operator").err().unwrap();
        assert_eq!(refused.state, kit::State::Refused);
        assert!(!run.ending);
        run.decision = live;
        assert!(
            run.decide(&end, "operator")
                .is_ok_and(|decided| decided.ends)
        );
        let reply = answers.recv().await.unwrap();
        assert_eq!(reply["turn"], "turn");
        assert_eq!(reply["decision"]["after_secs"], 30);
        // A newer warning comes between the judgement of an answer and its line.
        let warn = |run: &RunningTurn, id: &str| *run.warning.lock().unwrap() = Some(id.into());
        warn(&run, "soft-limit-current");
        let decided = run.decide(&answer, "operator").ok().unwrap();
        warn(&run, "soft-limit-newer");
        assert_eq!(run.send(decided).state, kit::State::Accepted);
        let shown = run.warning.lock().unwrap().clone();
        assert_eq!(shown.as_deref(), Some("soft-limit-newer"));
        assert_eq!(
            answers.recv().await.unwrap()["warning"],
            "soft-limit-current"
        );
        let mut end = end;
        end["warning"] = json!("soft-limit-newer");
        let decided = run.decide(&end, "operator").ok().unwrap();
        warn(&run, "soft-limit-newest");
        assert_eq!(run.send(decided).state, kit::State::Accepted);
        assert_eq!(run.answer(&end, "operator").state, kit::State::Done);
        assert_eq!(run.answer(&answer, "operator").state, kit::State::Refused);
        let reply = answers.recv().await.unwrap();
        assert_eq!(reply["decision"]["action"], "end");
        assert!(reply.get("warning").is_none());
        assert!(answers.try_recv().is_err());
    }
}
