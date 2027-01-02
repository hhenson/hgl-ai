//! The claims on trees that turns of this host left (hgl-ai#5032).
//!
//! Roles takes a task's tree for a turn and frees it at the turn's end. A turn that
//! the bridge's stop cut short frees nothing, and tree clears a claim for its own user
//! alone. So the bridge frees it: that of each turn which a seat's document names as its
//! recovery reads it ([`left`]), and that of each turn in the first listing of the trees
//! which does not run here. Nothing starts in the tree until its claim is settled, as
//! the round end of the turn runs under another id.
//!
//! The listing reads every place of the host, and waits for each that a command of tree has.
//! Until it has told, a turn that is to start has its own tree alone asked for
//! ([`Holders`], hgl-ai#8586).
//!
//! A run can outlive its role, and goes on writing. A claim is freed only once the locks
//! of roles show that nothing of the turn is left ([`ended`]). That takes the lock that a
//! role needs, so it is done only while no turn that can need it is in the tree, nor is
//! admitted ([`lock::FreeLock`]).
//!
//! A reader can have a tree of its own under the task's key (hgl-ai#8146). Each claim is
//! settled by itself, by the locks that its user has ([`ended`], [`reader`]).
use super::*;
use accounts::Adaptor;
use std::{
    fs::{File, TryLockError},
    io::{ErrorKind, Read as _},
    path::Path,
};

#[cfg(target_os = "linux")]
mod linux;

/// A tree, and the turns that may have it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Claim {
    key: String,
    users: Vec<Value>,
}

impl Claim {
    fn covers(&self, other: &Self) -> bool {
        self.key == other.key
            && other.users.iter().all(|user| {
                identity(user).is_some_and(|id| self.users.iter().any(|u| identity(u) == Some(id)))
            })
    }
}

pub(super) enum Freed {
    /// None of its turns has the tree.
    Yes,
    /// Not known yet, or something of the turn still runs.
    Later(String),
    /// Tree does not take the request, now or later.
    Refused(String),
}

pub(super) enum Step {
    /// The users in the first good listing, each with the key of its tree.
    Listed(Vec<Value>),
    Freed(Claim, Freed),
    /// Who has the tree that a start asked for, and `before_list`'s length when asked.
    Holder(Ask, usize, Has),
}

/// None: nobody. The error says why tree did not tell.
type Has = std::result::Result<Option<Value>, String>;

/// A tree by its key, and a seat that is to start in it: a reader can have one of its own.
#[derive(Clone, Debug)]
pub(super) struct Ask {
    key: String,
    seat: kit::hub::Seat,
}

impl Ask {
    /// Its row in [`Shown`]. It names no turn, so no claim covers it.
    fn row(&self) -> Claim {
        Claim {
            key: self.key.clone(),
            users: vec![json!({"seat":self.seat})],
        }
    }

    /// The seats that write share one answer, and each reader has its own.
    fn name(&self) -> (String, String) {
        (self.key.clone(), of(&task(&self.key), &json!(self.seat)))
    }

    /// Whether this seat can have a reader's tree beside the task's own (units/tree, `reader`).
    fn is_reader(&self) -> bool {
        self.key.split('=').count() == 3 && reader(&self.key, &json!(self.seat)).is_some()
    }
}

/// What starts know of who has their trees while no listing has told. Without a listing to
/// come, as with no host file, nobody is asked for.
#[derive(Default)]
pub(super) struct Holders(Mutex<Option<Asks>>);

#[derive(Default)]
struct Asks {
    /// For the next pass of the loop to ask.
    new: Vec<Ask>,
    /// Each that was asked for, and whether tree told and that was acted on.
    asked: BTreeMap<(String, String), bool>,
}

impl Holders {
    /// Whether `seat` may start in the tree `key`. If not, the loop asks who has it.
    pub fn known(&self, key: &str, seat: &kit::hub::Seat) -> bool {
        let mut asks = self.0.lock().unwrap();
        let Some(asks) = asks.as_mut() else {
            return true;
        };
        let ask = Ask {
            key: key.into(),
            seat: seat.clone(),
        };
        let name = ask.name();
        if let Some(known) = asks.asked.get(&name) {
            return *known;
        }
        asks.asked.insert(name, false);
        asks.new.push(ask);
        false
    }

    fn take(&self) -> Vec<Ask> {
        let mut asks = self.0.lock().unwrap();
        asks.as_mut()
            .map(|a| std::mem::take(&mut a.new))
            .unwrap_or_default()
    }

    /// No listing has told yet, so an answer counts.
    fn asks(&self) -> bool {
        self.0.lock().unwrap().is_some()
    }

    fn told(&self, ask: &Ask) {
        if let Some(asks) = self.0.lock().unwrap().as_mut() {
            asks.asked.insert(ask.name(), true);
        }
    }
}

/// For health: the claims that are held for longer than one try, and why. A tree can have
/// two, and is named until the last is settled. So is one of which tree did not tell who
/// has it ([`Ask::row`]).
#[derive(Clone, Default)]
pub(super) struct Shown(Arc<Mutex<Vec<(Claim, String)>>>);

impl Shown {
    /// What is wrong with `claim`, in place of what was before. It is logged once.
    fn set(&self, claim: &Claim, wrong: Option<&str>) {
        let mut shown = self.0.lock().unwrap();
        let row = shown.iter().position(|(held, _)| held == claim);
        let before = row.map(|at| shown.swap_remove(at).1);
        if let Some(why) = wrong {
            if before.as_deref() != Some(why) {
                tracing::warn!("nothing starts in {}: {why}", claim.key);
            }
            shown.push((claim.clone(), why.to_owned()));
        }
    }

    /// Leave out each [`Ask::row`], also of one that is being asked again. A claim names a turn.
    fn end_asks(&self) {
        let turn = |(claim, _): &(Claim, String)| claim.users.iter().any(|u| identity(u).is_some());
        self.0.lock().unwrap().retain(turn);
    }

    pub fn check(&self) -> kit::Check {
        const NAME: &str = "claims";
        let held = self.0.lock().unwrap();
        if held.is_empty() {
            return kit::Check::ok(NAME, "no tree waits for the claim of a turn cut short");
        }
        let rows = held
            .iter()
            .map(|(claim, why)| format!("nothing starts in {}: {why}", claim.key));
        let rows: std::collections::BTreeSet<_> = rows.collect();
        kit::Check::warn(
            NAME,
            rows.into_iter().collect::<Vec<_>>().join("; "),
            "it is tried again every 30 s; if it stays, look at the processes of that task \
             and at `hgl-ai tree list --local --no-size --json` on the host",
        )
    }
}

#[derive(Default)]
pub(super) struct Claims {
    /// None only where no loop serves (tests).
    tree: Option<Arc<dyn Adaptor>>,
    /// Where roles keeps its locks.
    locks: Option<PathBuf>,
    /// Has the locks of the trees.
    data: PathBuf,
    tuning: tuning::Shown,
    shown: Shown,
    listed: Option<oneshot::Receiver<Vec<Value>>>,
    /// Successful frees while the first listing could still name an old holder.
    before_list: Vec<Claim>,
    frees: tokio::task::JoinSet<(Claim, Freed)>,
    holders: tokio::task::JoinSet<(Ask, usize, Has)>,
    /// Tree did not tell who has them. Asked again at the next beat.
    unknown: Vec<Ask>,
    /// Reader probes whose found claim is being freed: asked again once it is freed, as a
    /// reader can have a second stale claim on its other tree (hgl-ai#8711).
    recheck: Vec<(Claim, Ask)>,
    /// By task: its claims are freed one after the other, as each takes the same locks.
    places: BTreeMap<String, Arc<tokio::sync::Mutex<()>>>,
    /// Tried again at the next beat.
    waiting: Vec<Claim>,
    /// Every claim that is not settled. Nothing starts in its tree.
    held: Vec<Claim>,
}

impl Claims {
    pub fn new(
        bus: &Bus,
        opts: &Options,
        tuning: &tuning::Shown,
        listed: oneshot::Receiver<Vec<Value>>,
    ) -> Self {
        if opts.file.is_some() {
            *bus.bound.holders.0.lock().unwrap() = Some(Asks::default());
        }
        Self {
            tree: Some(ways::tree(opts)),
            locks: locks(),
            data: opts.data_dir.clone(),
            tuning: tuning.clone(),
            listed: Some(listed),
            ..Default::default()
        }
    }

    pub fn shown(&self) -> Shown {
        self.shown.clone()
    }

    /// The trees in which nothing may start yet.
    pub fn held(&self) -> impl Iterator<Item = &String> {
        self.held.iter().map(|claim| &claim.key)
    }

    /// Each turn of a reader is a claim of its own: its lock names one turn, and two turns
    /// can have two trees, the task's and the reader's.
    fn end(&mut self, bus: &Bus, claim: Claim) {
        let Claim { key, users } = claim;
        let (readers, others) = users
            .into_iter()
            .partition::<Vec<_>, _>(|user| reader(&task(&key), &user["seat"]).is_some());
        let each = readers.into_iter().map(|user| vec![user]);
        for users in each.chain([others]) {
            let key = key.clone();
            let claim = Claim { key, users };
            if self.tree.is_none() || claim.users.is_empty() || self.held.contains(&claim) {
                continue;
            }
            self.held.push(claim.clone());
            self.free(bus, claim);
        }
    }

    /// It has told of every tree, so no start asks any longer.
    fn listed(&mut self, bus: &Bus, mut claims: Vec<Claim>) {
        *bus.bound.holders.0.lock().unwrap() = None;
        self.unknown.clear();
        self.recheck.clear();
        self.shown.end_asks();
        self.unsettled(&mut claims);
        self.before_list.clear();
        for claim in claims {
            self.end(bus, claim);
        }
    }

    /// What tree said can be older than a free.
    fn unsettled(&self, claims: &mut Vec<Claim>) {
        claims.retain(|claim| !self.before_list.iter().any(|done| done.covers(claim)));
    }

    /// Tree told who has the tree of `ask`, here the claims of it that have ended, or why it
    /// did not. Then the start waits on: a stale claim would end its turn busy.
    fn answered(
        &mut self,
        bus: &Bus,
        ask: Ask,
        at: usize,
        has: std::result::Result<Vec<Claim>, String>,
    ) {
        // The listing came first, and what it named can be settled since.
        if !bus.bound.holders.asks() {
            return;
        }
        match has {
            Err(why) => {
                let why = format!("who has it is not known: {why}");
                self.shown.set(&ask.row(), Some(&why));
                self.unknown.push(ask);
            }
            Ok(mut claims) => {
                self.shown.set(&ask.row(), None);
                claims.retain(|claim| !claim.users.is_empty());
                let recent = self.before_list.get(at..).unwrap_or_default();
                let raced = claims
                    .iter()
                    .any(|claim| recent.iter().any(|done| done.covers(claim)));
                self.unsettled(&mut claims);
                if ask.is_reader() {
                    // A reader has two trees (the task's and its own), and `tree free`
                    // names at most one holder (units/tree, `claim_for`). Ask again after
                    // freeing what it named so a second stale claim is not left behind
                    // (hgl-ai#8711).
                    if let Some(claim) = claims.first().cloned() {
                        for claim in claims {
                            self.end(bus, claim);
                        }
                        if self.held.iter().any(|held| held.covers(&claim)) {
                            self.recheck.push((claim, ask));
                            return;
                        }
                    } else if raced {
                        self.ask(bus, vec![ask]);
                        return;
                    }
                } else {
                    // Held before the start that waits for it is looked at again.
                    for claim in claims {
                        self.end(bus, claim);
                    }
                }
                bus.bound.holders.told(&ask);
            }
        }
    }

    /// Ask tree for each tree that a start of the last pass needs to know of.
    pub fn ask_holders(&mut self, bus: &Bus) {
        self.ask(bus, bus.bound.holders.take());
    }

    fn ask(&mut self, bus: &Bus, asks: Vec<Ask>) {
        for ask in asks {
            let Some(tree) = self.tree.clone() else {
                return;
            };
            let (bus, limit, at) = (
                bus.clone(),
                self.tuning.tuning().tree_limit_s,
                self.before_list.len(),
            );
            self.holders.spawn(async move {
                let clock = bus.hub.clock();
                let until = clock.now() + chrono::Duration::seconds(limit.into());
                let said = tokio::select! {
                    biased;
                    said = holder(&bus, &*tree, &ask) => said,
                    () = clock.until(until) => Err(anyhow::anyhow!("no result in {limit} s")),
                };
                (ask, at, said.map_err(|error| format!("{error:#}")))
            });
        }
    }

    fn free(&mut self, bus: &Bus, claim: Claim) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let bus = bus.clone();
        let dirs = (self.locks.clone(), self.data.clone());
        let limit = self.tuning.tuning().tree_limit_s;
        self.places.retain(|_, place| Arc::strong_count(place) > 1);
        let place = self.places.entry(task(&claim.key)).or_default().clone();
        self.frees.spawn(async move {
            // Before the limit, which is of this claim alone.
            let _place = place.lock().await;
            let clock = bus.hub.clock();
            let until = clock.now() + chrono::Duration::seconds(limit.into());
            let freed = tokio::select! {
                biased;
                freed = free(&bus, &*tree, dirs, &claim) => {
                    freed.unwrap_or_else(|error| Freed::Later(format!("{error:#}")))
                }
                () = clock.until(until) => Freed::Later(format!("no result in {limit} s")),
            };
            (claim, freed)
        });
    }

    /// The next thing to act on. It can be dropped and asked again.
    pub async fn next(&mut self) -> Result<Step> {
        let Self {
            listed,
            frees,
            holders,
            ..
        } = self;
        let first = async {
            match listed.as_mut() {
                Some(rows) => rows.await.ok(),
                None => futures::future::pending().await,
            }
        };
        tokio::select! {
            Some(freed) = frees.join_next() => {
                let (claim, freed) = freed?;
                Ok(Step::Freed(claim, freed))
            }
            Some(said) = holders.join_next() => {
                let (ask, at, has) = said?;
                Ok(Step::Holder(ask, at, has))
            }
            rows = first => {
                *listed = None;
                Ok(Step::Listed(rows.unwrap_or_default()))
            }
        }
    }

    fn settle(&mut self, bus: &Bus, claim: Claim, freed: Freed) {
        // A larger successful claim can settle a listing while its own
        // attempt is still in flight. Ignore that attempt's late failure.
        if !self.held.contains(&claim) {
            return;
        }
        let key = &claim.key;
        let mut shown = self.shown.0.lock().unwrap();
        let row = shown.iter().position(|(held, _)| *held == claim);
        let before = row.map(|at| shown.swap_remove(at).1);
        match freed {
            Freed::Later(why) => {
                if before.as_ref() != Some(&why) {
                    tracing::warn!("the claim of a turn cut short on {key} is kept: {why}");
                }
                shown.push((claim.clone(), why));
                self.waiting.push(claim);
                return;
            }
            Freed::Refused(why) => {
                tracing::warn!("the claim of a turn cut short on {key} is not freed: {why}");
            }
            Freed::Yes => {
                self.held.retain(|other| !claim.covers(other));
                self.waiting.retain(|other| !claim.covers(other));
                shown.retain(|(other, _)| !claim.covers(other));
                drop(shown);
                if self.listed.is_some() {
                    self.before_list.push(claim.clone());
                }
                let mut recheck = Vec::new();
                self.recheck.retain(|(held, ask)| {
                    if claim.covers(held) {
                        recheck.push(ask.clone());
                        false
                    } else {
                        true
                    }
                });
                if bus.bound.holders.asks() {
                    self.ask(bus, recheck);
                }
                return;
            }
        }
        drop(shown);
        if let Some(at) = self.held.iter().position(|held| *held == claim) {
            self.held.swap_remove(at);
        }
        let mut refused = Vec::new();
        self.recheck.retain(|(held, ask)| {
            if *held == claim {
                refused.push(ask.clone());
                false
            } else {
                true
            }
        });
        for ask in refused {
            bus.bound.holders.told(&ask);
        }
    }

    /// At a beat: try again what is not settled yet.
    pub fn again(&mut self, bus: &Bus) {
        let unknown = std::mem::take(&mut self.unknown);
        self.ask(bus, unknown);
        for claim in std::mem::take(&mut self.waiting) {
            self.free(bus, claim);
        }
    }
}

/// The state directory of roles, which runs with this process's environment.
fn locks() -> Option<PathBuf> {
    let absolute = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
    };
    absolute("XDG_STATE_HOME")
        .or_else(|| absolute("HOME").map(|home| home.join(".local/state")))
        .map(|state| state.join("hgl-ai/roles"))
}

/// The task's own tree, whose name its locks have also for its test or debug tree.
fn task(key: &str) -> String {
    key.split('=').take(3).collect::<Vec<_>>().join("=")
}

/// The name of the locks that a turn of this reader has in place of the task's: the task's
/// with the end that tree gives the reader's own tree (units/tree, `reads_in`). None: the
/// turn is no reader's, and has the task's locks.
fn reader(task: &str, seat: &Value) -> Option<String> {
    let end = match seat["kind"].as_str()? {
        "worker" => {
            let role = seat["role"].as_str()?;
            (role == "review" || role.starts_with("review-")).then(|| role.to_owned())
        }
        "topic" => Some(format!("topic-{}", seat["name"].as_str()?)),
        _ => None,
    };
    end.map(|end| format!("{task}=read-{end}"))
}

/// Whose turns in the tree `task` those of `seat` are ([`lock::SeatLocks::turn`]): each
/// reader's by the name of its locks, and one name for all who write.
pub(super) fn of(task: &str, seat: &Value) -> String {
    reader(task, seat).unwrap_or_else(|| format!("{task}=write"))
}

/// Whether nothing of the turns of `claim` is left, by the locks in `dir`. Their claim locks
/// come back held ([`unlocked`]).
///
/// A roles from before the readers' locks runs a reader under the task's. So these count for
/// a reader too, unless its own claim lock names the turn: roles writes the turn's ID there
/// before it asks for the tree. Then a writer that goes on keeps no reader's claim.
///
/// `shared` says whether the task's may be taken: a turn in the tree can still need them.
fn ended(
    dir: &Path,
    claim: &Claim,
    shared: impl FnOnce() -> std::io::Result<bool>,
) -> Result<std::result::Result<Vec<File>, &'static str>> {
    let task = task(&claim.key);
    let mut held = Vec::new();
    // A reader's claim has one user ([`Claims::end`]).
    for user in &claim.users {
        let Some(name) = reader(&task, &user["seat"]) else {
            break;
        };
        match unlocked(dir, &name)? {
            Err(left) => return Ok(Err(left)),
            Ok(None) => {}
            Ok(Some(lock)) => {
                let turn = turn_in(&lock)?;
                held.push(lock);
                if user["turn"] == turn.trim_end() {
                    return Ok(Ok(held));
                }
            }
        }
    }
    if !shared().context("the turns in the tree")? {
        return Ok(Err("a turn in the tree can need the locks of the task"));
    }
    match unlocked(dir, &task)? {
        Err(left) => return Ok(Err(left)),
        Ok(lock) => held.extend(lock),
    }
    Ok(Ok(held))
}

/// The text of a reader's claim lock. What is longer than any ID names no turn.
fn turn_in(lock: &File) -> std::io::Result<String> {
    let mut turn = Vec::new();
    lock.take(256).read_to_end(&mut turn)?;
    Ok(String::from_utf8_lossy(&turn).into_owned())
}

/// Whether the claim lock `name` in `dir` names `turn`, which then needs none of the task's.
/// The lock is only read: to try it could keep out the role that is about to take it. Who
/// writes has no such lock, and one that cannot be read names nobody.
fn on_its_own(dir: &Path, name: &str, turn: &str) -> bool {
    File::open(dir.join(format!("{name}.lock")))
        .and_then(|lock| turn_in(&lock))
        .is_ok_and(|text| text.trim_end() == turn)
}

/// Whether nobody has the locks `name` that roles keeps in `dir`: the role's claim lock, and
/// the run's, which every process of a run inherits.
/// The claim lock comes back held: no role begins there, nor takes this process for a
/// run, until it is dropped. A lock that is not there was never taken. The error says
/// what is left. The groups that roles recorded of a run it could not end count too.
fn unlocked(dir: &Path, name: &str) -> Result<std::result::Result<Option<File>, &'static str>> {
    let open = |file: String| match File::options().read(true).write(true).open(dir.join(file)) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let taken = |file: &File| match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    };
    let claim = open(format!("{name}.lock")).context("the lock of roles")?;
    if let Some(claim) = &claim
        && !taken(claim)?
    {
        return Ok(Err("a roles process of the task still runs"));
    }
    const RUNS: &str = "a run that outlived its role still goes on";
    if let Some(run) = open(format!("{name}.run.lock")).context("the lock of a run")? {
        if !taken(&run)? {
            return Ok(Err(RUNS));
        }
        #[cfg(target_os = "linux")]
        if linux::running(
            &run,
            &dir.join(format!("{name}.run.lock")),
            Path::new("/proc"),
            Path::new(kit::slice_record::CGROUP_ROOT),
        )? {
            return Ok(Err(RUNS));
        }
    }
    if recorded(&dir.join(format!("{name}.run.groups")))? {
        return Ok(Err(RUNS));
    }
    Ok(Ok(claim))
}

/// Whether a process group that roles recorded in `file` is still there (roles,
/// `run_lock.rs`, `Kept`). Roles writes it where the environment cannot be read, for a
/// child that closed the lock. A group number can be used again: then the tree waits
/// longer than it must, and never less.
fn recorded(file: &Path) -> Result<bool> {
    #[derive(serde::Deserialize)]
    struct Kept {
        boot: String,
        groups: BTreeMap<i32, Vec<Value>>,
    }
    let text = match std::fs::read(file) {
        Ok(text) => text,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e).context("the process groups of a run"),
    };
    let kept: Kept = serde_json::from_slice(&text).context("the process groups of a run")?;
    // The numbers hold for one boot.
    if kept.boot != kit::way::boot_id().context("no boot id")? {
        return Ok(false);
    }
    for group in kept.groups.into_keys() {
        ensure!(group > 1, "a record of a run names no process group");
        // SAFETY: killpg(2) reads and writes no memory, and signal 0 is sent to nobody.
        let there = unsafe { libc::killpg(group, 0) } == 0;
        if there || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Which user of a tree it is: its kind, and the id that one use alone has. Tree and its
/// contract let a user have more fields, which say nothing of who it is.
fn identity(user: &Value) -> Option<(&str, &str)> {
    let kind = user["kind"].as_str()?;
    Some((kind, user[kind].as_str()?))
}

/// The structured `holder` of tree's `in-use` reply when it names another user than
/// `asked` (cmd.tree.free.v1). `error` is for a person and is never read.
fn other(holder: &Value, asked: &Value) -> Option<Value> {
    let (owner, asked) = (identity(holder)?, identity(asked)?);
    (owner != asked).then(|| holder.clone())
}

/// `hgl-ai tree free` for each turn that may have the tree, once they all have ended.
async fn free(
    bus: &Bus,
    tree: &dyn Adaptor,
    (locks, data): (Option<PathBuf>, PathBuf),
    claim: &Claim,
) -> Result<Freed> {
    let locks = locks.context("no state directory of roles")?;
    let turns = claim.clone();
    let look = move || -> Result<_> {
        let tree = task(&turns.key);
        let seat = turns
            .users
            .first()
            .map_or(&Value::Null, |user| &user["seat"]);
        let lock = lock::free(&data, &tree, &of(&tree, seat));
        let Some(mut tree) = lock.context("the lock of the tree")? else {
            return Ok(Err(
                "a turn of its user or a follow has the tree, or another claim is being freed",
            ));
        };
        let shared = || tree.task(|user, turn| on_its_own(&locks, user, turn));
        // The lock of roles goes first, before a turn can be admitted.
        Ok(ended(&locks, &turns, shared)?.map(|held| (held, tree)))
    };
    let _locks = match tokio::task::spawn_blocking(look).await?? {
        Ok(locks) => locks,
        Err(left) => return Ok(Freed::Later(left.into())),
    };
    let key = &claim.key;
    let mut owner = None;
    for user in &claim.users {
        let request = json!({"key":key,"user":user});
        let said = ways::tree_request(bus, tree, "free", &request, |fault| {
            anyhow::anyhow!("tree free {}", fault.why)
        })
        .await?;
        if said.exit != 0 {
            // Its words can name a path or be masked: only the code and structured
            // `holder` are read.
            let code = said.result["code"].as_str().unwrap_or("no code");
            match code {
                // Another has the tree, so this turn owes no free (cmd.tree.free.v1).
                // Without `holder` (e.g. place-lock contention or an older tree), keep
                // the claim held and try again later.
                "in-use" => {
                    ensure!(said.exit == 1, "tree free: in-use with another exit");
                    let Some(holder) = said.result.get("holder") else {
                        return Ok(Freed::Later("tree free: in-use without a holder".into()));
                    };
                    let named = other(holder, user);
                    owner = Some(named.context("tree free: in-use, and no other user named")?);
                    continue;
                }
                "bad-request" => return Ok(Freed::Refused(format!("tree free: {code}"))),
                _ => anyhow::bail!("tree free failed: {code}"),
            }
        }
        ensure!(
            said.result["key"] == key.as_str(),
            "tree free answered for another tree"
        );
        // Freed now, or nobody has it.
        return Ok(Freed::Yes);
    }
    // One of these turns, asked before it was named.
    ensure!(
        owner.is_none_or(|owner| {
            let mut users = claim.users.iter();
            users.all(|user| identity(user) != identity(&owner))
        }),
        "a turn cut short still has the tree"
    );
    Ok(Freed::Yes)
}

/// Who has the tree of `ask`, by the one command that looks at no other place: a free in the
/// name of a turn that never was. It frees nothing, and tree's refusal names who is there
/// (cmd.tree.free.v1).
async fn holder(bus: &Bus, tree: &dyn Adaptor, ask: &Ask) -> Result<Option<Value>> {
    let turn = format!("{}-nobody-{}", utc_stamp(bus.hub.clock().now()), new_id());
    let user = json!({"kind":"turn","seat":ask.seat,"turn":turn});
    let request = json!({"key":ask.key,"user":user});
    let said = ways::tree_request(bus, tree, "free", &request, |fault| {
        anyhow::anyhow!("tree free {}", fault.why)
    })
    .await?;
    if said.exit == 0 {
        return Ok(None);
    }
    let code = said.result["code"].as_str().unwrap_or("no code");
    if code == "bad-request" {
        // Tree takes no such request, now or later: roles has the last word on the turn.
        tracing::warn!("who has {} is not known: tree free: {code}", ask.key);
        return Ok(None);
    }
    ensure!(code == "in-use", "tree free failed: {code}");
    let has = said.result.get("holder").and_then(|has| other(has, &user));
    Ok(Some(
        has.context("tree free: in-use, and no other user named")?,
    ))
}

/// What the turns of the seat document `value` may have left on `host`, the newest
/// first: its turn, with the round end alone that runs under an id of its own, each end
/// that is owed here, and the last ones where a restart cut them. A turn that is there
/// no more can have ended before its claim was freed.
pub(super) fn left(value: &Value, host: &str) -> Option<Claim> {
    let seat: kit::hub::Seat = serde_json::from_value(value["seat"].clone()).ok()?;
    let key = seat::tree(&seat, host).or_else(|| seat::task_tree(&seat::task(&seat), host))?;
    let mut ids = Vec::new();
    if bindings::host(value) == Some(host) {
        ids.extend([&value["turn"]["first"]["id"], &value["turn"]["id"]]);
    }
    let owing: Vec<_> = bindings::owing(value, host).collect();
    let turns = bindings::list(value, "turns").iter().rev().enumerate();
    ids.extend(
        turns
            .filter(|(back, end)| {
                let body = &end["body"];
                let cut = body["host"] == host && body["ending"]["kind"] == "restart";
                (*back < 2 && cut) || owing.contains(end)
            })
            .map(|(_, end)| &end["body"]["id"]),
    );
    let ids = ids.into_iter().filter(|id| id.is_string());
    let users: Vec<_> = ids
        .map(|id| json!({"kind":"turn","seat":seat,"turn":id}))
        .collect();
    (!users.is_empty()).then_some(Claim { key, users })
}

/// A claim for each turn that the first listing names, alone: one that goes on, or that
/// tree does not free, keeps no other.
fn named(rows: &[Value]) -> Vec<Claim> {
    let turns = rows.iter().filter(|row| row["user"]["kind"] == "turn");
    let claims = turns.filter_map(|row| {
        Some(Claim {
            key: row["key"].as_str()?.to_owned(),
            users: vec![row["user"].clone()],
        })
    });
    claims.collect()
}

/// The same for the answer to `ask`.
fn has_tree(ask: &Ask, user: Option<Value>) -> Vec<Claim> {
    named(&[json!({"key":ask.key,"user":user})])
}

impl Bridge {
    /// Before anything starts: free what the recoveries since the last pass found.
    pub(super) fn free_left(&mut self) {
        let left = std::mem::take(&mut *self.bus.bound.left.lock().unwrap());
        let left = self.ended_claims(left);
        for claim in left {
            self.claims.end(&self.bus, claim);
        }
    }

    /// Only claims whose turns do not run here.
    fn ended_claims(&self, mut claims: Vec<Claim>) -> Vec<Claim> {
        // A turn is noted here before its command starts, so before it has a tree.
        let bound = self.bound.values().filter_map(|b| b.running.as_ref());
        let seats = self.seats.values().flat_map(|seat| {
            let ends = seat.ends.values().map(|(run, _)| run);
            seat.running.iter().chain(ends)
        });
        let running: std::collections::BTreeSet<_> =
            bound.chain(seats).map(|run| run.job.clone()).collect();
        for claim in &mut claims {
            claim.users.retain(|user| {
                user["turn"]
                    .as_str()
                    .is_some_and(|id| !running.contains(id))
            });
        }
        claims
    }

    pub(super) fn claim_step(&mut self, step: Step) {
        let rows = match step {
            Step::Freed(claim, freed) => return self.claims.settle(&self.bus, claim, freed),
            Step::Holder(ask, at, has) => {
                let has = has.map(|user| self.ended_claims(has_tree(&ask, user)));
                return self.claims.answered(&self.bus, ask, at, has);
            }
            Step::Listed(rows) => rows,
        };
        let claims = self.ended_claims(named(&rows));
        self.claims.listed(&self.bus, claims);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kit::testing::player::Player;

    const KEY: &str = "host-a=demo=12";
    const CUT: &str = "20261224T220800Z-host-a-impl-demo-12-1-1";
    const ALONE: &str = "20261224T220900Z-host-a-impl-demo-12-1-2";

    fn user(id: &str) -> Value {
        json!({"kind":"turn","turn":id,
            "seat":{"kind":"worker","role":"impl","repo":"demo","issue":12}})
    }

    fn claim(ids: &[&str]) -> Claim {
        Claim {
            key: KEY.into(),
            users: ids.iter().map(|id| user(id)).collect(),
        }
    }

    #[test]
    fn a_document_names_the_turns_that_may_still_have_its_tree() {
        let mut doc = json!({"seat":user(CUT)["seat"],
            "bindings":[{"number":1,"host":"host-a"}]});
        assert_eq!(left(&doc, "host-a"), None, "no turn");
        doc["turn"] = json!({"id":CUT});
        assert_eq!(left(&doc, "host-a"), Some(claim(&[CUT])));
        doc["turn"]["first"] = json!({"id":ALONE});
        assert_eq!(left(&doc, "host-a"), Some(claim(&[ALONE, CUT])));
        assert_eq!(left(&doc, "host-b"), None, "another host's");

        // The turn is out of the document, and its round end is owed.
        doc.as_object_mut().unwrap().remove("turn");
        let body = json!({"id":CUT,"host":"host-a","binding":1});
        doc["turns"] = json!([{"id":"end","body":body,"owed":{"host":"host-a"}}]);
        assert_eq!(left(&doc, "host-a"), Some(claim(&[CUT])));
        doc["turns"][0]["owed"]["done"] = json!({});
        assert_eq!(left(&doc, "host-a"), None, "paid");
        // One that owed nothing was ended by a restart.
        doc["turns"][0]["body"]["ending"] = json!({"kind":"restart"});
        assert_eq!(left(&doc, "host-a"), Some(claim(&[CUT])));
    }

    #[test]
    fn a_turn_has_ended_once_nothing_holds_the_locks_of_roles() {
        let dir = tempfile::tempdir().unwrap();
        let state = |key: &str| {
            unlocked(dir.path(), &task(key))
                .unwrap()
                .map(|lock| lock.is_some())
        };
        assert_eq!(state(KEY), Ok(false), "roles never ran there");
        let role = File::create(dir.path().join(format!("{KEY}.lock"))).unwrap();
        let run = File::create(dir.path().join(format!("{KEY}.run.lock"))).unwrap();
        assert_eq!(state(KEY), Ok(true));
        role.lock().unwrap();
        assert!(state(KEY).unwrap_err().contains("roles process"));
        role.unlock().unwrap();
        run.lock().unwrap();
        for key in [KEY.to_owned(), format!("{KEY}=debug")] {
            assert!(state(&key).unwrap_err().contains("outlived"));
        }
        run.unlock().unwrap();
        assert_eq!(state(KEY), Ok(true));
        // While it is freed, no role begins there.
        let held = unlocked(dir.path(), KEY).unwrap().unwrap();
        assert!(role.try_lock().is_err());
        drop(held);
        role.try_lock().unwrap();
    }

    #[test]
    fn a_group_that_roles_recorded_keeps_the_claim_while_it_is_there() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(format!("{KEY}.run.groups"));
        let boot = kit::way::boot_id().unwrap();
        // SAFETY: getpgrp(2) reads and writes no memory.
        let live = unsafe { libc::getpgrp() }.to_string();
        // No system gives a process so high a number.
        let gone = i32::MAX.to_string();
        let state = |boot: &str, groups: &[&str]| {
            let known = json!([{"pid":4321,"token":7}]);
            let groups: BTreeMap<_, _> = groups.iter().map(|g| (*g, &known)).collect();
            let kept = json!({"boot":boot,"groups":groups});
            std::fs::write(&file, kept.to_string()).unwrap();
            unlocked(dir.path(), KEY).map(|left| left.map(|lock| lock.is_some()))
        };
        // Nobody holds a lock: the child closed it.
        let left = state(&boot, &[&gone, &live]).unwrap();
        assert!(left.unwrap_err().contains("outlived"));
        assert_eq!(state(&boot, &[&gone]).unwrap(), Ok(false));
        assert_eq!(state("another boot", &[&live]).unwrap(), Ok(false));
        for bad in ["0", "1", "-5", "x"] {
            assert!(state(&boot, &[bad]).is_err(), "{bad}");
        }
        std::fs::write(&file, "{").unwrap();
        assert!(unlocked(dir.path(), KEY).is_err(), "cut short");
    }

    /// A tree that gives these answers in turn, and the claims that ask it.
    struct T {
        bus: Bus,
        claims: Claims,
        dir: tempfile::TempDir,
        asked: Arc<Mutex<usize>>,
        /// Of a listing that waits for another place.
        listing: Option<oneshot::Sender<Vec<Value>>>,
    }

    impl T {
        fn new(answers: Vec<(i32, Value)>) -> Self {
            let paths = [PathBuf::from("../../contracts")];
            let p = Player::new(&paths).unwrap();
            let bus = Bus {
                hub: p.connect(&p.identity("bridge")),
                contracts: Arc::new(Mutex::new(Contracts::open(&paths).unwrap())),
                publications: Default::default(),
                bound: Default::default(),
                senders: Default::default(),
                link: None,
            };
            let dir = tempfile::tempdir().unwrap();
            let asked = Arc::new(Mutex::new(0));
            let count = asked.clone();
            let tree: PlayedTree = Arc::new(move |_| {
                let mut count = count.lock().unwrap();
                *count += 1;
                answers[*count - 1].clone()
            });
            let claims = Claims {
                tree: Some(ways::played(tree)),
                locks: Some(dir.path().into()),
                data: dir.path().into(),
                ..Default::default()
            };
            Self {
                bus,
                claims,
                dir,
                asked,
                listing: None,
            }
        }

        /// The answer to the try that is under way.
        async fn step(&mut self) {
            let Step::Freed(claim, freed) = self.claims.next().await.unwrap() else {
                panic!("a listing");
            };
            self.claims.settle(&self.bus, claim, freed);
        }

        /// A start asks who has the tree, as no listing has told yet.
        fn asks(&mut self) {
            self.asks_for(&serde_json::from_value(user(CUT)["seat"].clone()).unwrap());
        }

        fn asks_for(&mut self, seat: &kit::hub::Seat) {
            let (tx, rx) = oneshot::channel();
            (self.listing, self.claims.listed) = (Some(tx), Some(rx));
            *self.bus.bound.holders.0.lock().unwrap() = Some(Asks::default());
            assert!(!self.known_for(seat));
            self.claims.ask_holders(&self.bus);
        }

        /// Whether the start may go on.
        fn known(&self) -> bool {
            let seat = serde_json::from_value(user(CUT)["seat"].clone()).unwrap();
            self.known_for(&seat)
        }

        fn known_for(&self, seat: &kit::hub::Seat) -> bool {
            self.bus.bound.holders.known(KEY, seat)
        }

        /// What tree answers to the start, not acted on yet.
        async fn holder(&mut self) -> (Ask, usize, Has) {
            let Step::Holder(ask, at, has) = self.claims.next().await.unwrap() else {
                panic!("no answer on a holder");
            };
            (ask, at, has)
        }

        fn answered(&mut self, (ask, at, has): (Ask, usize, Has)) {
            let has = has.map(|user| has_tree(&ask, user));
            self.claims.answered(&self.bus, ask, at, has);
        }

        fn state(&self) -> (usize, usize) {
            (*self.asked.lock().unwrap(), self.claims.held().count())
        }
    }

    fn freed(freed: bool) -> (i32, Value) {
        (0, json!({"key":KEY,"freed":freed}))
    }

    fn in_use(why: &str) -> (i32, Value) {
        (1, json!({"code":"in-use","error":why}))
    }

    /// Printed `in-use` error without the structured `holder` field.
    fn printed_has(owner: &Value, key: &str) -> (i32, Value) {
        let why = format!("{owner} has {key}: its end frees it");
        in_use(&kit::redact::single_line(&why, 1024))
    }

    /// As tree says that `owner` has `key`, with its structured `holder` and masked error.
    fn has(owner: &Value, key: &str) -> (i32, Value) {
        let mut reply = printed_has(owner, key);
        reply.1["holder"] = owner.clone();
        reply
    }

    #[tokio::test]
    async fn a_failure_or_a_busy_place_keeps_the_tree_until_it_is_freed() {
        let mut t = T::new(vec![
            (1, json!({"code":"tree","error":"private words"})),
            (0, json!({"key":"host-a=demo=13","freed":true})),
            in_use("another command holds the place lock"),
            freed(true),
        ]);
        t.claims.end(&t.bus, claim(&[CUT]));
        // The same one again is one claim.
        t.claims.end(&t.bus, claim(&[CUT]));
        for tried in 1..4 {
            t.step().await;
            assert_eq!(t.state(), (tried, 1));
            let line = t.claims.shown().check().line();
            assert!(line.starts_with("warn") && line.contains(KEY), "{line}");
            assert!(!line.contains("private"), "{line}");
            t.claims.again(&t.bus);
        }
        t.step().await;
        assert_eq!(t.state(), (4, 0));
        assert!(t.claims.shown().check().line().starts_with("ok"));
    }

    #[tokio::test]
    async fn a_tree_of_another_user_is_not_held() {
        let build = json!({"kind":"build","build":"20261219-085000-4c2a19"});
        let mut t = T::new(vec![has(&user(CUT), KEY), has(&build, KEY)]);
        t.claims.end(&t.bus, claim(&[ALONE, CUT]));
        t.step().await;
        assert_eq!(t.state(), (2, 0));
    }

    /// A turn of the claim that was asked before is named with a field more.
    #[tokio::test]
    async fn a_turn_of_the_same_claim_is_no_other_user() {
        let mut first = user(ALONE);
        first["more"] = json!("x");
        let mut t = T::new(vec![has(&user(CUT), KEY), has(&first, KEY)]);
        t.claims.end(&t.bus, claim(&[ALONE, CUT]));
        t.step().await;
        assert_eq!(t.state(), (2, 1));
    }

    /// Tree masks what looks like a named secret in its errors, and some keys or holders do.
    #[tokio::test]
    async fn another_user_is_known_where_tree_masks_the_error() {
        let build = json!({"kind":"build","build":"20261219-085000-4c2a19"});
        let printed = concat!(
            r#"{\"build\":\"20261219-085000-4c2a19\",\"kind\":\"build\"} has host-a=[redacted] "#,
            "`hgl-ai build override end 20261219-085000-4c2a19 --reason TEXT` ends it"
        );
        let with_holder = (1, json!({"code":"in-use","error":printed,"holder":&build}));
        for (key, why) in [
            ("host-a=seed=12", with_holder),
            ("host-a=seed=12", has(&build, "host-a=seed=12")),
            (
                "host-a=my-token=12=debug",
                has(&build, "host-a=my-token=12=debug"),
            ),
            ("seed=demo=12", has(&build, "seed=demo=12")),
        ] {
            let text = why.1["error"].as_str().unwrap();
            assert!(text.contains("[redacted] "), "{text}");
            let mut t = T::new(vec![why]);
            let mut claim = claim(&[CUT]);
            claim.key = key.into();
            t.claims.end(&t.bus, claim);
            t.step().await;
            assert_eq!(t.state(), (1, 0), "{key}");
        }

        // Printed JSON alone without the structured `holder` stays held.
        let mut t = T::new(vec![in_use(printed)]);
        let mut seed_claim = claim(&[CUT]);
        seed_claim.key = "host-a=seed=12".into();
        t.claims.end(&t.bus, seed_claim);
        t.step().await;
        assert_eq!(t.state(), (1, 1));

        // A holder whose repository looks like an access key is masked in `error`,
        // while the structured `holder` keeps its identity intact (hgl-ai#5122).
        let repo = format!("AKIA{}", "0".repeat(16));
        let key = format!("host-a={repo}=12");
        let seat = json!({"kind":"worker","role":"impl","repo":&repo,"issue":12});
        let masked_turn = |suffix: &str| {
            let id = format!("20261219T090000Z-host-a-impl-{repo}-12-1-{suffix}");
            json!({"kind":"turn","seat":&seat,"turn":id})
        };
        let cut = masked_turn("1");
        let second = masked_turn("2");
        let foreign = masked_turn("3");

        let foreign_reply = has(&foreign, &key);
        let text = foreign_reply.1["error"].as_str().unwrap();
        assert!(!text.contains(&repo), "{text}");
        assert!(text.contains("[redacted]"), "{text}");

        // Foreign holder clears the claim even when `error` masks it.
        let mut t = T::new(vec![foreign_reply]);
        t.claims.end(
            &t.bus,
            Claim {
                key: key.clone(),
                users: vec![cut.clone()],
            },
        );
        t.step().await;
        assert_eq!(t.state(), (1, 0));

        // Same-claim masked holders stay held, and never emit the raw holder.
        let same_reply = has(&cut, &key);
        let text = same_reply.1["error"].as_str().unwrap();
        assert!(!text.contains(&repo), "{text}");
        assert!(text.contains("[redacted]"), "{text}");
        let mut t = T::new(vec![same_reply]);
        t.claims.end(
            &t.bus,
            Claim {
                key: key.clone(),
                users: vec![cut.clone()],
            },
        );
        t.step().await;
        assert_eq!(t.state(), (1, 1));
        let line = t.claims.shown().check().line();
        assert!(line.starts_with("warn"), "{line}");
        assert!(!line.contains(cut["turn"].as_str().unwrap()), "{line}");

        let mut t = T::new(vec![has(&second, &key), has(&cut, &key)]);
        t.claims.end(
            &t.bus,
            Claim {
                key,
                users: vec![cut.clone(), second.clone()],
            },
        );
        t.step().await;
        assert_eq!(t.state(), (2, 1));
        let line = t.claims.shown().check().line();
        assert!(line.starts_with("warn"), "{line}");
        assert!(!line.contains(cut["turn"].as_str().unwrap()), "{line}");
        assert!(!line.contains(second["turn"].as_str().unwrap()), "{line}");
    }

    #[tokio::test]
    async fn an_in_use_that_names_no_other_user_keeps_the_tree() {
        let build = json!({"kind":"build","build":"20261219-085000-4c2a19"});
        let printed = concat!(
            r#"{\"build\":\"20261219-085000-4c2a19\",\"kind\":\"build\"} has host-a=[redacted] "#,
            "`hgl-ai build override end 20261219-085000-4c2a19 --reason TEXT` ends it"
        );
        let bad = [
            (1, json!({"code":"in-use"})),
            (1, json!({"code":"in-use","holder":&build})),
            in_use(""),
            in_use("somebody has it"),
            in_use(r#"{"kind":"build""#),
            in_use(printed),
            printed_has(&build, KEY),
            (1, json!({"code":"in-use","error":"held","holder":null})),
            (1, json!({"code":"in-use","error":"held","holder":"build"})),
            has(&json!({"kind":"build"}), KEY),
            has(&json!({"kind":"build","build":"x"}), KEY),
            has(&json!({"kind":"turn","turn":CUT}), KEY),
            has(&user(CUT), KEY),
            (101, has(&build, KEY).1),
        ];
        let mut more = user(CUT);
        more["more"] = json!("x");
        let mut within = user(CUT);
        within["seat"]["more"] = json!("x");
        let same = [more, within].map(|user| has(&user, KEY));
        let exits = [2, 3, 10].map(|exit| (exit, has(&build, KEY).1));
        let bad: Vec<_> = bad.into_iter().chain(same).chain(exits).collect();
        let tries = bad.len();
        let mut t = T::new(bad.into_iter().chain([has(&build, KEY)]).collect());
        t.claims.end(&t.bus, claim(&[CUT]));
        for tried in 1..=tries {
            t.step().await;
            assert_eq!(t.state(), (tried, 1));
            let line = t.claims.shown().check().line();
            assert!(line.starts_with("warn"), "{line}");
            assert!(!line.contains("20261219-085000-4c2a19"), "{line}");
            assert!(!line.contains(CUT), "{line}");
            t.claims.again(&t.bus);
        }
        t.step().await;
        assert_eq!(t.state(), (tries + 1, 0));
    }

    #[tokio::test]
    async fn a_listing_cannot_restore_a_freed_claim() {
        let build = json!({"kind":"build","build":"20261219-085000-4c2a19"});
        for answer in [freed(true), has(&build, KEY)] {
            let mut t = T::new(vec![printed_has(&build, KEY), answer]);
            let (_tx, rx) = oneshot::channel();
            t.claims.listed = Some(rx);
            t.claims.end(&t.bus, claim(&[CUT]));
            t.step().await;
            // Printed text alone never settles a claim for a late listing.
            assert!(t.claims.before_list.is_empty());
            assert_eq!(t.state(), (1, 1));
            t.claims.again(&t.bus);
            t.step().await;
            let mut listed = claim(&[CUT]);
            listed.users[0]["extra"] = json!(true);
            t.claims.listed(&t.bus, vec![listed]);
            t.claims.again(&t.bus);
            assert_eq!(t.state(), (2, 0));
            assert!(t.claims.frees.is_empty());
        }
        // Nor can the answer to a start that tree gave before the free, whether the listing
        // or a document named the turn.
        for listed in [true, false] {
            let mut t = T::new(vec![has(&user(CUT), KEY), freed(true)]);
            t.asks();
            let late = t.holder().await;
            if listed {
                t.claims.listed = None;
                t.claims.listed(&t.bus, vec![claim(&[CUT])]);
            } else {
                t.claims.end(&t.bus, claim(&[CUT]));
            }
            t.step().await;
            t.answered(late);
            assert!(t.known());
            assert_eq!(t.state(), (2, 0), "{listed}");
            assert!(t.claims.frees.is_empty());
        }
    }

    /// Else its turn can end busy, with its note spent, as a stale claim has the tree.
    #[tokio::test]
    async fn a_start_waits_until_tree_tells_who_has_its_tree() {
        let failed = (1, json!({"code":"tree","error":"private words"}));
        let busy = in_use("another command holds the place lock");
        let stale = has(&user(CUT), KEY);
        let mut t = T::new(vec![failed, busy, stale, freed(true)]);
        t.asks();
        for tried in 1..3 {
            let said = t.holder().await;
            t.answered(said);
            assert!(!t.known());
            assert_eq!(t.state(), (tried, 0));
            let line = t.claims.shown().check().line();
            assert!(line.starts_with("warn") && line.contains(KEY), "{line}");
            assert!(!line.contains("private"), "{line}");
            // Only a beat asks again.
            t.claims.ask_holders(&t.bus);
            assert!(t.claims.holders.is_empty());
            t.claims.again(&t.bus);
        }
        let said = t.holder().await;
        t.answered(said);
        // The claim holds the tree before the start is let go.
        assert!(t.known());
        assert_eq!(t.state().1, 1);
        t.step().await;
        assert_eq!(t.state(), (4, 0));
        assert!(t.claims.shown().check().line().starts_with("ok"));
    }

    /// A good listing ends the wait of a start that tree never told, and its warning, also
    /// while tree is asked again. The warning of a claim stays.
    #[tokio::test]
    async fn a_listing_lets_a_start_go_that_tree_did_not_tell() {
        let busy = || in_use("another command holds the place lock");
        for retried in [false, true] {
            let mut t = T::new(vec![busy(), busy()]);
            t.asks();
            let said = t.holder().await;
            t.answered(said);
            assert!(!t.known());
            let mut other = claim(&[CUT]);
            other.key = "host-a=demo=13".into();
            t.claims.held.push(other.clone());
            t.claims
                .settle(&t.bus, other, Freed::Later("locked".into()));
            let waiting = std::mem::take(&mut t.claims.waiting);
            if retried {
                t.claims.again(&t.bus);
            }
            t.claims.listed = None;
            t.claims.listed(&t.bus, vec![]);
            assert!(t.known());
            let shows_the_claim_alone = |t: &T| {
                let line = t.claims.shown().check().line();
                assert!(line.contains("host-a=demo=13: locked"), "{line}");
                assert!(!line.contains(KEY), "{line}");
            };
            shows_the_claim_alone(&t);
            if retried {
                let late = t.holder().await;
                t.answered(late);
                shows_the_claim_alone(&t);
            }
            t.claims.again(&t.bus);
            assert!(t.claims.holders.is_empty());
            t.claims.settle(&t.bus, waiting[0].clone(), Freed::Yes);
            assert!(t.claims.shown().check().line().starts_with("ok"));
        }
    }

    #[tokio::test]
    async fn a_success_settles_an_overlapping_listing_in_either_order() {
        for late in [false, true] {
            let mut t = T::new(vec![]);
            let both = claim(&[ALONE, CUT]);
            let one = claim(&[ALONE]);
            t.claims.held = vec![both.clone(), one.clone()];
            if !late {
                t.claims
                    .settle(&t.bus, one.clone(), Freed::Later("locked".into()));
            }
            t.claims.settle(&t.bus, both, Freed::Yes);
            if late {
                t.claims.settle(&t.bus, one, Freed::Later("locked".into()));
            }
            assert!(t.claims.shown().check().line().starts_with("ok"));
            t.claims.again(&t.bus);
            assert_eq!(t.state(), (0, 0));
            assert!(t.claims.frees.is_empty());
        }
    }

    #[tokio::test]
    async fn health_names_a_tree_until_its_last_claim_is_settled() {
        let failed = (1, json!({"code":"tree","error":"no space"}));
        let mut t = T::new(vec![failed, freed(true), freed(false)]);
        // A document names both turns, and the listing the first.
        t.claims.end(&t.bus, claim(&[ALONE, CUT]));
        t.step().await;
        t.claims.end(&t.bus, claim(&[ALONE]));
        t.step().await;
        assert_eq!(t.state(), (2, 1));
        let line = t.claims.shown().check().line();
        assert!(line.starts_with("warn") && line.contains(KEY), "{line}");
        t.claims.again(&t.bus);
        t.step().await;
        assert_eq!(t.state(), (3, 0));
        assert!(t.claims.shown().check().line().starts_with("ok"));
    }

    /// Else the role of a turn that the other bridge starts meanwhile ends busy.
    #[tokio::test]
    async fn a_claim_is_freed_only_while_no_bridge_has_a_turn_in_the_tree() {
        let mut t = T::new(vec![]);
        // Each registry stands for a bridge.
        let theirs = lock::SeatLocks::default();
        let data = t.dir.path().to_owned();
        let writes = of(KEY, &user(CUT)["seat"]);
        let running = theirs.turn(&data, KEY, &writes).unwrap().expect("free");
        let role = File::create(data.join(format!("{KEY}.lock"))).unwrap();
        let (asked, user) = (data.clone(), writes.clone());
        t.claims.tree = Some(ways::played(Arc::new(move |_| {
            let admits = lock::SeatLocks::default().turn(&asked, KEY, &user).unwrap();
            assert!(admits.is_none(), "a turn is admitted meanwhile");
            freed(false)
        })));
        t.claims.end(&t.bus, claim(&[CUT]));
        t.step().await;
        assert_eq!(t.claims.held().count(), 1);
        role.try_lock().expect("the role's lock is not touched");
        role.unlock().unwrap();
        drop(running);
        t.claims.again(&t.bus);
        t.step().await;
        assert_eq!(t.claims.held().count(), 0);
        assert!(theirs.turn(&data, KEY, &writes).unwrap().is_some());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn an_unknown_run_state_defers_tree_free_until_the_next_look() {
        let mut t = T::new(vec![freed(true)]);
        let lock = t.dir.path().join(format!("{KEY}.run.lock"));
        let record = lock.with_extension("abc.slice");
        std::fs::write(lock, "abc").unwrap();
        std::fs::write(&record, "{").unwrap();
        t.claims.end(&t.bus, claim(&[CUT]));
        t.step().await;
        assert_eq!(t.state(), (0, 1));
        std::fs::write(record, "").unwrap();
        t.claims.again(&t.bus);
        t.step().await;
        assert_eq!(t.state(), (1, 0));
    }

    #[tokio::test]
    async fn a_run_that_outlived_its_role_keeps_its_claim() {
        let mut t = T::new(vec![freed(true)]);
        let run = File::create(t.dir.path().join(format!("{KEY}.run.lock"))).unwrap();
        run.lock().unwrap();
        t.claims.end(&t.bus, claim(&[CUT]));
        t.step().await;
        assert_eq!(t.state(), (0, 1), "tree is not asked");
        run.unlock().unwrap();
        t.claims.again(&t.bus);
        t.step().await;
        assert_eq!(t.state(), (1, 0));
    }

    const REVIEW: &str = "20261224T221000Z-host-a-review-demo-12-1-1";
    const FINAL: &str = "20261224T221100Z-host-a-review-final-demo-12-1-1";
    const DESK: &str = "20261224T221200Z-desk";

    fn reads(role: &str, id: &str) -> Value {
        json!({"kind":"turn","turn":id,
            "seat":{"kind":"worker","role":role,"repo":"demo","issue":12}})
    }

    fn one(user: Value) -> Claim {
        Claim {
            key: KEY.into(),
            users: vec![user],
        }
    }

    fn topic() -> Value {
        json!({"kind":"turn","turn":DESK,
            "seat":{"kind":"topic","name":"desk","repo":"demo","issue":12}})
    }

    /// The names are the contract with roles (README, `claims.rs`).
    #[test]
    fn a_reader_has_locks_of_its_own_and_no_other_user_has() {
        let name = |user: &Value| reader(KEY, &user["seat"]);
        let of = |end: &str| Some(format!("{KEY}=read-{end}"));
        assert_eq!(name(&reads("review", REVIEW)), of("review"));
        assert_eq!(name(&reads("review-final", FINAL)), of("review-final"));
        assert_eq!(name(&topic()), of("topic-desk"));
        for role in ["impl", "debug", "test", "pin"] {
            assert_eq!(name(&reads(role, CUT)), None, "{role}");
        }
        let desk = json!({"kind":"turn","turn":DESK,"seat":{"kind":"control","name":"desk"}});
        assert_eq!(name(&desk), None);
    }

    #[test]
    fn a_claim_goes_by_the_locks_of_its_own_user_in_both_layouts() {
        let dir = tempfile::tempdir().unwrap();
        let file = |name: &str| dir.path().join(name);
        let held = |name: &str| {
            let lock = File::create(file(name)).unwrap();
            lock.lock().unwrap();
            lock
        };
        let free = |user: Value| ended(dir.path(), &one(user), || Ok(true)).unwrap().is_ok();
        let review = || reads("review", REVIEW);
        let (claim, run) = (format!("{KEY}.lock"), format!("{KEY}.run.lock"));
        let own = format!("{KEY}=read-review.lock");
        let own_run = format!("{KEY}=read-review.run.lock");

        // An earlier roles ran the reader under the task's locks. A lock file that another
        // turn of the reader left does not say where this one ran.
        for left in [None, Some(""), Some(FINAL)] {
            if let Some(left) = left {
                std::fs::write(file(&own), left).unwrap();
            }
            for name in [&claim, &run] {
                let lock = held(name);
                assert!(!free(review()), "{name} {left:?}");
                drop(lock);
                assert!(free(review()), "{name} {left:?}");
            }
        }

        // This turn had its own locks: the writer's say nothing of it.
        std::fs::write(file(&own), format!("{REVIEW}\n")).unwrap();
        for name in [&claim, &run] {
            let _lock = held(name);
            assert!(free(review()), "{name}");
            assert!(!free(user(CUT)), "{name}");
        }
        // Its run goes on: that keeps its claim alone.
        let lock = held(&own_run);
        assert!(!free(review()));
        for other in [user(CUT), reads("review-final", FINAL), topic()] {
            assert!(free(other));
        }
        drop(lock);
        // While it is freed, its role does not begin, and another's can.
        let locks = ended(dir.path(), &one(review()), || Ok(true))
            .unwrap()
            .unwrap();
        let try_lock = |name: &str| File::open(file(name)).unwrap().try_lock();
        assert!(try_lock(&own).is_err());
        try_lock(&claim).unwrap();
        drop(locks);
        try_lock(&own).unwrap();
    }

    /// A tree whose users have it until they are freed, each in a tree of its own.
    fn place(t: &mut T, users: &[Value]) -> Arc<Mutex<Vec<Value>>> {
        let here = Arc::new(Mutex::new(users.to_vec()));
        let has = here.clone();
        t.claims.tree = Some(ways::played(Arc::new(move |args| {
            let request = std::fs::read(args[2]).unwrap();
            let request: Value = serde_json::from_slice(&request).unwrap();
            assert_eq!(request["key"], KEY);
            let mut has = has.lock().unwrap();
            let before = has.len();
            has.retain(|user| *user != request["user"]);
            freed(has.len() < before)
        })));
        here
    }

    #[tokio::test]
    async fn each_ended_claim_of_the_first_listing_is_freed_by_itself() {
        let (writer, review) = (user(CUT), reads("review", REVIEW));
        let (last, desk) = (reads("review-final", FINAL), topic());
        let all = [writer, review, last, desk];
        let build = json!({"kind":"build","build":"20261219-085000-4c2a19"});
        // Which has a run that outlived its role: none, a reader or the writer. And whether
        // the task's tree is idle.
        for (live, idle) in [
            (None, false),
            (None, true),
            (Some(1), false),
            (Some(1), true),
            (Some(0), false),
        ] {
            let mut t = T::new(vec![]);
            let users = &all[usize::from(idle)..];
            let here = place(&mut t, users);
            for user in &all[1..] {
                let lock = format!("{}.lock", reader(KEY, &user["seat"]).unwrap());
                std::fs::write(t.dir.path().join(lock), user["turn"].as_str().unwrap()).unwrap();
            }
            let run = live.map(|at: usize| {
                let name = reader(KEY, &all[at]["seat"]).unwrap_or_else(|| KEY.into());
                let run = File::create(t.dir.path().join(format!("{name}.run.lock"))).unwrap();
                run.lock().unwrap();
                run
            });
            let rows = users.iter().chain([&build]);
            let rows: Vec<_> = rows.map(|user| json!({"key":KEY,"user":user})).collect();
            let claims = named(&rows);
            assert_eq!(claims.len(), users.len(), "a build is no turn");
            t.claims.listed(&t.bus, claims);
            // One pass is enough: no claim waits for a beat because of another.
            for _ in users {
                t.step().await;
            }
            let left: Vec<_> = live.map(|at| all[at].clone()).into_iter().collect();
            assert_eq!(*here.lock().unwrap(), left, "{live:?} {idle}");
            assert_eq!(t.claims.held().count(), left.len());
            drop(run);
            t.claims.again(&t.bus);
            for _ in &left {
                t.step().await;
            }
            assert!(here.lock().unwrap().is_empty());
            assert_eq!(t.claims.held().count(), 0);
        }
    }

    /// The document names the current turn and one that an earlier restart cut. The lock has
    /// the current one's ID alone.
    #[tokio::test]
    async fn each_turn_of_a_readers_document_is_settled_by_itself() {
        let users = [reads("review", REVIEW), reads("review", CUT)];
        let mut t = T::new(vec![]);
        let here = place(&mut t, &users);
        let lock = format!("{}.lock", reader(KEY, &users[0]["seat"]).unwrap());
        std::fs::write(t.dir.path().join(lock), REVIEW).unwrap();
        let run = File::create(t.dir.path().join(format!("{KEY}.run.lock"))).unwrap();
        run.lock().unwrap();
        let both = Claim {
            key: KEY.into(),
            users: users.to_vec(),
        };
        t.claims.end(&t.bus, both);
        for _ in &users {
            t.step().await;
        }
        // A writer goes on, and nothing says that the earlier turn was not in its place.
        assert_eq!(*here.lock().unwrap(), users[1..]);
        assert_eq!(t.claims.held, [one(users[1].clone())]);
        // The writer has ended.
        drop(run);
        t.claims.again(&t.bus);
        t.step().await;
        assert!(here.lock().unwrap().is_empty());
        assert_eq!(t.claims.held().count(), 0);
    }

    /// The turn that `user` has in the tree from its admission, by a bridge beside this one.
    /// The free looks at the files alone, so it is the same for a turn here.
    fn admit(theirs: &lock::SeatLocks, t: &T, user: &Value) -> Option<lock::TurnLock> {
        let user = of(KEY, &user["seat"]);
        theirs.turn(t.dir.path(), KEY, &user).unwrap()
    }

    /// The turn of a bridge beside this one keeps its own claim alone, and its user out of
    /// what is freed.
    #[tokio::test]
    async fn a_live_turn_keeps_no_claim_of_another_user() {
        let (writer, review) = (user(CUT), reads("review", REVIEW));
        for (live, ended) in [(&writer, &review), (&review, &writer)] {
            let mut t = T::new(vec![]);
            let here = place(&mut t, &[live.clone(), ended.clone()]);
            let lock = format!("{}.lock", reader(KEY, &review["seat"]).unwrap());
            std::fs::write(t.dir.path().join(lock), REVIEW).unwrap();
            let theirs = Arc::new(lock::SeatLocks::default());
            let running = admit(&theirs, &t, live).expect("free");
            running.starts(live["turn"].as_str().unwrap()).unwrap();
            let free = t.claims.tree.take().unwrap();
            let (beside, data) = (theirs.clone(), t.dir.path().to_owned());
            let (other, same) = (live.clone(), ended.clone());
            t.claims.tree = Some(ways::played(Arc::new(move |args| {
                let admits = |user: &Value| {
                    let turn = beside.turn(&data, KEY, &of(KEY, &user["seat"]));
                    turn.unwrap().is_some()
                };
                assert!(!admits(&same), "its user is admitted meanwhile");
                // The next reader could be of a roles that takes the task's lock.
                assert_eq!(admits(&other), other["turn"] == CUT);
                let request = std::fs::read(args[2]).unwrap();
                let request: Value = serde_json::from_slice(&request).unwrap();
                assert_eq!(request["user"], same);
                freed(true)
            })));
            t.claims
                .listed(&t.bus, vec![one(live.clone()), one(ended.clone())]);
            t.step().await;
            t.step().await;
            assert_eq!(t.claims.held, [one(live.clone())]);
            // Its turn is over.
            drop(running);
            t.claims.tree = Some(free);
            t.claims.again(&t.bus);
            t.step().await;
            assert_eq!(t.claims.held().count(), 0);
            assert_eq!(
                *here.lock().unwrap(),
                std::slice::from_ref(ended),
                "the live one's is freed"
            );
            assert!(admit(&theirs, &t, ended).is_some());
        }
    }

    /// From its admission until roles has the lock: nothing there says yet which one it takes,
    /// and a roles from before the readers' locks takes the task's.
    #[tokio::test]
    async fn a_turn_that_can_still_need_the_tasks_lock_finds_it_free() {
        let (writer, review) = (user(CUT), reads("review", REVIEW));
        for (live, ended) in [(&review, &writer), (&writer, &review)] {
            let mut t = T::new(vec![]);
            let here = place(&mut t, std::slice::from_ref(ended));
            let role = File::create(t.dir.path().join(format!("{KEY}.lock"))).unwrap();
            // An earlier turn of the reader had locks of its own.
            let own = format!("{}.lock", reader(KEY, &review["seat"]).unwrap());
            std::fs::write(t.dir.path().join(own), FINAL).unwrap();
            let theirs = lock::SeatLocks::default();
            let running = admit(&theirs, &t, live).expect("free");
            t.claims.end(&t.bus, one(ended.clone()));
            t.step().await;
            running.starts(live["turn"].as_str().unwrap()).unwrap();
            t.claims.again(&t.bus);
            t.step().await;
            assert_eq!(*here.lock().unwrap(), std::slice::from_ref(ended));
            assert_eq!(t.claims.held().count(), 1);
            role.try_lock().expect("the role of the live turn gets it");
            assert!(
                admit(&theirs, &t, live).is_some(),
                "the try leaves nothing behind"
            );
            role.unlock().unwrap();
            drop(running);
            t.claims.again(&t.bus);
            t.step().await;
            assert!(here.lock().unwrap().is_empty());
        }
    }

    /// A follow command and a bridge from before this take the tree's lock alone. The turn that
    /// was there ends while tree is asked.
    #[tokio::test]
    async fn the_tree_stays_taken_until_the_claim_is_freed() {
        let (writer, review) = (user(CUT), reads("review", REVIEW));
        let mut t = T::new(vec![]);
        let lock = format!("{}.lock", reader(KEY, &review["seat"]).unwrap());
        std::fs::write(t.dir.path().join(lock), REVIEW).unwrap();
        let theirs = lock::SeatLocks::default();
        let running = admit(&theirs, &t, &review).expect("free");
        running.starts(REVIEW).unwrap();
        let running = Mutex::new(Some(running));
        let data = t.dir.path().to_owned();
        let taken = |data: &Path| {
            let follow = lock::alone(data, KEY).unwrap().is_none();
            let bridge = lock::SeatLocks::default();
            let turn = bridge.turn(data, KEY, &of(KEY, &reads("review", FINAL)["seat"]));
            (follow, turn.unwrap().is_none())
        };
        t.claims.tree = Some(ways::played(Arc::new(move |_| {
            assert_eq!(taken(&data), (true, true));
            drop(running.lock().unwrap().take().expect("asked once"));
            assert_eq!(taken(&data), (true, true), "its turn has ended");
            freed(true)
        })));
        t.claims.end(&t.bus, one(writer));
        t.step().await;
        assert_eq!(t.claims.held().count(), 0);
        assert_eq!(taken(t.dir.path()), (false, false));
    }

    /// A bridge from before this, a follow command or a cleanup.
    #[tokio::test]
    async fn who_has_the_tree_alone_keeps_every_claim() {
        let users = [user(CUT), reads("review", REVIEW)];
        let mut t = T::new(vec![]);
        let here = place(&mut t, &users);
        let data = t.dir.path().to_owned();
        let lock = format!("{}.lock", reader(KEY, &users[1]["seat"]).unwrap());
        std::fs::write(data.join(lock), REVIEW).unwrap();
        let old = lock::alone(&data, KEY).unwrap().expect("free");
        t.claims
            .listed(&t.bus, users.iter().cloned().map(one).collect());
        t.step().await;
        t.step().await;
        assert_eq!(*here.lock().unwrap(), users);
        assert_eq!(t.claims.held().count(), 2);
        drop(old);
        t.claims.again(&t.bus);
        t.step().await;
        t.step().await;
        assert!(here.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_listing_frees_a_writer_and_a_reader_but_no_reader_that_runs() {
        let (writer, review) = (user(CUT), reads("review", REVIEW));
        let live = reads("review-final", FINAL);
        let mut t = T::new(vec![]);
        for user in [&review, &live] {
            let lock = format!("{}.lock", reader(KEY, &user["seat"]).unwrap());
            std::fs::write(t.dir.path().join(lock), user["turn"].as_str().unwrap()).unwrap();
        }
        let asked = Arc::new(Mutex::new(Vec::new()));
        let asks = asked.clone();
        t.claims.tree = Some(ways::played(Arc::new(move |args| {
            let request = std::fs::read(args[2]).unwrap();
            let request: Value = serde_json::from_slice(&request).unwrap();
            asks.lock().unwrap().push((args[0].to_owned(), request));
            freed(true)
        })));
        let (mut bridge, _player) = service::tests::maintenance().await;
        let running = admit(&bridge.bus.bound.locks, &t, &live).expect("free");
        running.starts(FINAL).unwrap();
        let name = "worker.review-final.demo.12";
        let mut worker = bound::Bound::open(&bridge.bus, name, Value::Null, kit::Revision(0));
        worker.running = Some(RunningTurn::played(FINAL, mpsc::channel(1).0));
        bridge.bound.insert(name.into(), worker);
        bridge.claims = std::mem::take(&mut t.claims);
        // The runs of both outlived their roles.
        let runs = [KEY.to_owned(), reader(KEY, &review["seat"]).unwrap()].map(|name| {
            let run = File::create(t.dir.path().join(format!("{name}.run.lock"))).unwrap();
            run.lock().unwrap();
            run
        });

        let row = json!({"key":KEY,"user":writer,"reads":[{"user":review},{"user":live}]});
        bridge.claim_step(Step::Listed(host::users(&[row])));
        for _ in 0..2 {
            let step = bridge.claims.next().await.unwrap();
            bridge.claim_step(step);
        }
        assert!(asked.lock().unwrap().is_empty());
        assert_eq!(
            bridge.claims.held().count(),
            2,
            "none for the one that runs"
        );
        drop(runs);
        bridge.claims.again(&bridge.bus);
        for _ in 0..2 {
            let step = bridge.claims.next().await.unwrap();
            bridge.claim_step(step);
        }
        assert_eq!(bridge.claims.held().count(), 0);
        let mut asked = std::mem::take(&mut *asked.lock().unwrap());
        asked.sort_by_key(|(_, request)| request["user"] != writer);
        let free = |user: &Value| ("free".to_owned(), json!({"key":KEY,"user":user}));
        assert_eq!(asked, [free(&writer), free(&review)]);
    }

    /// A played tree with a task tree and one reader tree, matching `Place::claim_for`
    /// (`units/tree/src/place.rs`).
    fn two_trees(
        t: &mut T,
        task_owner: Option<Value>,
        own_owner: Option<Value>,
    ) -> Arc<Mutex<(Option<Value>, Option<Value>)>> {
        let state = Arc::new(Mutex::new((task_owner, own_owner)));
        let trees = state.clone();
        t.claims.tree = Some(ways::played(Arc::new(move |args| {
            let request = std::fs::read(args[2]).unwrap();
            let request: Value = serde_json::from_slice(&request).unwrap();
            assert_eq!(request["key"], KEY);
            let user = &request["user"];
            let mut state = trees.lock().unwrap();
            let is_reader = reader(KEY, &user["seat"]).is_some();
            // `Place::claim_for` followed by `claimed.unwrap_or(&place)`.
            let target = if !is_reader {
                &mut state.0
            } else if state.1.as_ref() == Some(user) {
                &mut state.1
            } else if state
                .0
                .as_ref()
                .is_some_and(|first| first["seat"] == user["seat"])
            {
                &mut state.0
            } else if state.1.is_some() {
                &mut state.1
            } else {
                &mut state.0
            };
            match target {
                Some(owner) if owner == user => {
                    *target = None;
                    freed(true)
                }
                Some(owner) => has(owner, KEY),
                None => freed(false),
            }
        })));
        state
    }

    /// hgl-ai#8711: reviewer 12 holds the task tree and reviewer 13 holds the separate review
    /// tree at the same key (`units/tree/integration/live/reading.rs`). The startup probe for
    /// 12 frees 12, then probes again and frees 13 before letting 12 start.
    #[tokio::test]
    async fn a_readers_probe_asks_again_after_freeing_a_stale_claim() {
        let mut other_review = reads("review", FINAL);
        other_review["seat"]["issue"] = json!(13);
        let mut other_topic = topic();
        other_topic["seat"]["issue"] = json!(13);
        other_topic["turn"] = json!(FINAL);
        for (first, second) in [
            (reads("review", REVIEW), other_review),
            (topic(), other_topic),
        ] {
            let mut t = T::new(vec![]);
            let trees = two_trees(&mut t, Some(first.clone()), Some(second.clone()));
            let seat: kit::hub::Seat = serde_json::from_value(first["seat"].clone()).unwrap();
            t.asks_for(&seat);

            // Probe 1 finds and queues the free of `first` on the task tree.
            let said = t.holder().await;
            t.answered(said);
            assert!(!t.known_for(&seat));
            assert_eq!(t.claims.held, [one(first)]);

            // Freeing `first` leaves `second` on the reader tree and triggers probe 2.
            t.step().await;
            assert!(!t.known_for(&seat));
            assert_eq!(*trees.lock().unwrap(), (None, Some(second.clone())));

            // Probe 2 finds and queues the free of `second` on the reader tree.
            let said = t.holder().await;
            t.answered(said);
            assert!(!t.known_for(&seat));
            assert_eq!(t.claims.held, [one(second)]);

            // Freeing `second` triggers probe 3, which sees both trees clear.
            t.step().await;
            assert!(!t.known_for(&seat));
            assert_eq!(*trees.lock().unwrap(), (None, None));
            let said = t.holder().await;
            t.answered(said);
            assert!(t.known_for(&seat));
            assert!(t.claims.holders.is_empty());
            assert!(t.claims.recheck.is_empty());
        }
    }

    /// If a reader's probe returns a claim that was freed while the probe was in flight,
    /// the probe runs once more so the reader's other tree is still checked.
    #[tokio::test]
    async fn a_readers_probe_rechecks_when_its_holder_was_freed_in_flight() {
        let first = reads("review", REVIEW);
        let mut second = reads("review", FINAL);
        second["seat"]["issue"] = json!(13);
        let mut t = T::new(vec![]);
        let trees = two_trees(&mut t, Some(first.clone()), Some(second.clone()));
        let seat: kit::hub::Seat = serde_json::from_value(first["seat"].clone()).unwrap();
        t.asks_for(&seat);

        // Probe 1 reads `first`, then a document recovery frees `first` before probe 1 is handled.
        let late = t.holder().await;
        t.claims.end(&t.bus, one(first));
        t.step().await;
        assert_eq!(*trees.lock().unwrap(), (None, Some(second.clone())));

        // Handling the late probe must re-probe rather than cache `true` while `second` remains.
        t.answered(late);
        assert!(!t.known_for(&seat));
        let said = t.holder().await;
        t.answered(said);
        assert_eq!(t.claims.held, [one(second)]);
        t.step().await;
        let said = t.holder().await;
        t.answered(said);
        assert!(t.known_for(&seat));
        assert_eq!(*trees.lock().unwrap(), (None, None));
    }

    /// A reader's re-probe terminates on a non-turn holder, a refused free, or a listing.
    #[tokio::test]
    async fn a_readers_probe_stops_on_non_turn_refusal_or_listing() {
        let review = reads("review", REVIEW);
        let seat: kit::hub::Seat = serde_json::from_value(review["seat"].clone()).unwrap();
        let build = json!({"kind":"build","build":"20261219-085000-4c2a19"});

        // Non-turn holder (build) on the task tree after freeing the reader tree.
        let mut t = T::new(vec![]);
        let trees = two_trees(&mut t, Some(build.clone()), Some(review.clone()));
        t.asks_for(&seat);
        let said = t.holder().await;
        t.answered(said);
        t.step().await;
        assert!(!t.known_for(&seat));
        let said = t.holder().await;
        t.answered(said);
        assert!(t.known_for(&seat));
        assert!(t.claims.holders.is_empty());
        assert_eq!(*trees.lock().unwrap(), (Some(build), None));

        // Refused free (`bad-request`) lets the start go on without looping.
        let refused = (1, json!({"code":"bad-request","error":"invalid"}));
        let mut t = T::new(vec![has(&review, KEY), refused]);
        t.asks_for(&seat);
        let said = t.holder().await;
        t.answered(said);
        assert!(!t.known_for(&seat));
        t.step().await;
        assert!(t.known_for(&seat));
        assert!(t.claims.holders.is_empty());
        assert!(t.claims.recheck.is_empty());

        // Listing arriving while a reader's claim is being freed clears `recheck`.
        let mut t = T::new(vec![has(&review, KEY), freed(true)]);
        t.asks_for(&seat);
        let said = t.holder().await;
        t.answered(said);
        assert_eq!(t.claims.recheck.len(), 1);
        t.claims.listed = None;
        t.claims.listed(&t.bus, vec![]);
        assert!(t.claims.recheck.is_empty());
        assert!(t.known_for(&seat));
        t.step().await;
        assert!(t.claims.holders.is_empty());
    }
}
