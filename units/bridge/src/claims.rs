//! The claims on trees that turns of this host left (hgl-ai#5032).
//!
//! Roles takes a task's tree for a turn and frees it at the turn's end. A turn that
//! the bridge's stop cut short frees nothing, and tree clears a claim for its own user
//! alone. So the bridge frees it: that of each turn which a seat's document names as its
//! recovery reads it ([`left`]), and that of each turn in the first listing of the trees
//! which does not run here. Nothing starts in the tree until its claim is settled, as
//! the round end of the turn runs under another id.
//!
//! A run can outlive its role, and goes on writing. A claim is freed only once the locks
//! of roles show that nothing of the turn is left ([`ended`]). That takes the lock that a
//! role needs, so it is done only while no bridge of this host has a turn in the tree, nor
//! admits one ([`lock::alone`]).
use super::*;
use accounts::Adaptor;
use std::{
    fs::{File, TryLockError},
    io::{ErrorKind, Read as _, Write as _},
    path::Path,
};

#[cfg(target_os = "linux")]
/// Names a run in its environment (roles, `run_lock.rs`).
const RUN_ENV: &str = "HGL_AI_RUN";

/// A tree, and the turns that may have it.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Claim {
    key: String,
    users: Vec<Value>,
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
    /// The rows of the first listing.
    Listed(Vec<Value>),
    Freed(Claim, Freed),
}

/// For health: the claims that are held for longer than one try, and why. A tree can have
/// two, and is named until the last is settled.
#[derive(Clone, Default)]
pub(super) struct Shown(Arc<Mutex<Vec<(Claim, String)>>>);

impl Shown {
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
             and at `hgl-ai tree list --local --json` on the host",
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
    frees: tokio::task::JoinSet<(Claim, Freed)>,
    /// Tried again at the next beat.
    waiting: Vec<Claim>,
    /// Every claim that is not settled. Nothing starts in its tree.
    held: Vec<Claim>,
}

impl Claims {
    pub fn new(
        opts: &Options,
        tuning: &tuning::Shown,
        listed: oneshot::Receiver<Vec<Value>>,
    ) -> Self {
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

    fn end(&mut self, bus: &Bus, claim: Claim) {
        if self.tree.is_none() || claim.users.is_empty() || self.held.contains(&claim) {
            return;
        }
        self.held.push(claim.clone());
        self.free(bus, claim);
    }

    fn free(&mut self, bus: &Bus, claim: Claim) {
        let Some(tree) = self.tree.clone() else {
            return;
        };
        let bus = bus.clone();
        let dirs = (self.locks.clone(), self.data.clone());
        let limit = self.tuning.tuning().tree_limit_s;
        self.frees.spawn(async move {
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
        let Self { listed, frees, .. } = self;
        loop {
            let first = async {
                match listed.as_mut() {
                    Some(rows) => rows.await.ok(),
                    None => futures::future::pending().await,
                }
            };
            tokio::select! {
                Some(freed) = frees.join_next() => {
                    let (claim, freed) = freed?;
                    return Ok(Step::Freed(claim, freed));
                }
                rows = first => {
                    *listed = None;
                    if let Some(rows) = rows {
                        return Ok(Step::Listed(rows));
                    }
                }
            }
        }
    }

    fn settle(&mut self, claim: Claim, freed: Freed) {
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
            Freed::Yes => {}
        }
        if let Some(at) = self.held.iter().position(|held| *held == claim) {
            self.held.swap_remove(at);
        }
    }

    /// At a beat: try again what is not settled yet.
    pub fn again(&mut self, bus: &Bus) {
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

/// Whether nothing of a turn in the tree `key` is left, by the locks that roles keeps in
/// `dir`: the role's claim lock, and the run's, which every process of a run inherits.
/// The claim lock comes back held: no role begins there, nor takes this process for a
/// run, until it is dropped. A lock that is not there was never taken. The error says
/// what is left. The groups that roles recorded of a run it could not end count too.
fn ended(dir: &Path, key: &str) -> Result<std::result::Result<Option<File>, &'static str>> {
    let task = task(key);
    let open = |name: String| match File::options().read(true).write(true).open(dir.join(name)) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    };
    let taken = |file: &File| match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(e)) => Err(e),
    };
    let claim = open(format!("{task}.lock")).context("the lock of roles")?;
    if let Some(claim) = &claim
        && !taken(claim)?
    {
        return Ok(Err("a roles process of the task still runs"));
    }
    const RUNS: &str = "a run that outlived its role still goes on";
    if let Some(mut run) = open(format!("{task}.run.lock")).context("the lock of a run")? {
        if !taken(&run)? {
            return Ok(Err(RUNS));
        }
        // A child may close the lock before roles has ever seen a holder.
        let mut marker = String::new();
        (&mut run).take(1 << 20).read_to_string(&mut marker)?;
        if marker.len() == 1 << 20 {
            return Ok(Err(RUNS));
        }
        #[cfg(target_os = "linux")]
        {
            let (name, since) = kit::adaptor::run_marker::decode(&marker)?;
            if !name.is_empty() && carried(&format!("{RUN_ENV}={name}"), since.as_ref())? {
                return Ok(Err(RUNS));
            }
        }
        #[cfg(target_os = "macos")]
        if any_group(kit::adaptor::run_group::groups(&marker)?)? {
            return Ok(Err(RUNS));
        }
    }
    if recorded(&dir.join(format!("{task}.run.groups")))? {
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
    any_group(kept.groups.into_keys())
}

fn any_group(groups: impl IntoIterator<Item = i32>) -> Result<bool> {
    for group in groups {
        ensure!(group > 1, "a record of a run names no process group");
        // SAFETY: killpg(2) reads and writes no memory, and signal 0 is sent to nobody.
        let there = unsafe { libc::killpg(group, 0) } == 0;
        if there || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a live process has the marker or might have it. The bridge
/// cannot release the claim on a lookup that would make roles refuse it.
#[cfg(target_os = "linux")]
fn carried(variable: &str, since: Option<&kit::adaptor::proc::Since>) -> Result<bool> {
    scan_environments(variable, since, |path| std::fs::read(path))
}

#[cfg(target_os = "linux")]
fn scan_environments(
    variable: &str,
    since: Option<&kit::adaptor::proc::Since>,
    read: impl Fn(&Path) -> std::io::Result<Vec<u8>>,
) -> Result<bool> {
    use kit::adaptor::{proc, run_marker};
    use std::os::unix::fs::MetadataExt as _;
    // SAFETY: geteuid only returns the effective user ID.
    let uid = unsafe { libc::geteuid() };
    for entry in std::fs::read_dir("/proc")? {
        let entry = entry?;
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse().ok()) else {
            continue;
        };
        let env = match read(&entry.path().join("environ")) {
            Ok(env) => env,
            Err(e) => {
                match entry.metadata() {
                    Err(gone) if gone.kind() == ErrorKind::NotFound => continue,
                    Ok(meta) if e.kind() == ErrorKind::PermissionDenied && meta.uid() != uid => {
                        continue;
                    }
                    _ => {}
                }
                if let Some(since) = since
                    && let Some(token) = proc::started(pid)
                    && run_marker::older(since, pid, token)
                {
                    continue;
                }
                return Ok(true);
            }
        };
        if env
            .split(|byte| *byte == 0)
            .any(|v| v == variable.as_bytes())
        {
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
    let key = claim.key.clone();
    let look = move || -> Result<_> {
        let Some(tree) = lock::alone(&data, &task(&key)).context("the lock of the tree")? else {
            return Ok(Err(
                "a turn of the task runs, or another claim is being freed",
            ));
        };
        // The lock of roles goes first, before a turn can be admitted.
        Ok(ended(&locks, &key)?.map(|claim| (claim, tree)))
    };
    let _locks = match tokio::task::spawn_blocking(look).await?? {
        Ok(locks) => locks,
        Err(left) => return Ok(Freed::Later(left.into())),
    };
    let key = &claim.key;
    let mut owner = None;
    for user in &claim.users {
        let request = json!({"key":key,"user":user});
        let mut file = tempfile::NamedTempFile::new()?;
        file.write_all(request.to_string().as_bytes())?;
        let path = file.path().to_str().context("no path for the request")?;
        let said = tree.ask(&["free", "--request", path, "--json"]).await;
        let said = said.map_err(|fault| anyhow::anyhow!("tree free {}", fault.why))?;
        let record = json!({"args":["--request","free.json","--json"],"request":request,
            "exit":said.exit,"result":said.result});
        bus.check("cmd.tree.free.v1", &record)
            .context("tree free gave an invalid answer")?;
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

impl Bridge {
    /// Before anything starts: free what the recoveries since the last pass found.
    pub(super) fn free_left(&mut self) {
        let left = std::mem::take(&mut *self.bus.bound.left.lock().unwrap());
        self.free_ended(left);
    }

    /// Free those claims of `claims` whose turns do not run here.
    fn free_ended(&mut self, claims: Vec<Claim>) {
        // A turn is noted here before its command starts, so before it has a tree.
        let bound = self.bound.values().filter_map(|b| b.running.as_ref());
        let seats = self.seats.values().flat_map(|seat| {
            let ends = seat.ends.values().map(|(run, _)| run);
            seat.running.iter().chain(ends)
        });
        let running: std::collections::BTreeSet<_> =
            bound.chain(seats).map(|run| run.job.clone()).collect();
        for mut claim in claims {
            claim.users.retain(|user| {
                user["turn"]
                    .as_str()
                    .is_some_and(|id| !running.contains(id))
            });
            self.claims.end(&self.bus, claim);
        }
    }

    pub(super) fn claim_step(&mut self, step: Step) {
        let rows = match step {
            Step::Freed(claim, freed) => return self.claims.settle(claim, freed),
            Step::Listed(rows) => rows,
        };
        let turns = rows.iter().filter(|row| row["user"]["kind"] == "turn");
        let claims = turns.filter_map(|row| {
            Some(Claim {
                key: row["key"].as_str()?.to_owned(),
                users: vec![row["user"].clone()],
            })
        });
        self.free_ended(claims.collect());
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
        let state = |key: &str| ended(dir.path(), key).unwrap().map(|lock| lock.is_some());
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
        let held = ended(dir.path(), KEY).unwrap().unwrap();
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
            ended(dir.path(), KEY).map(|left| left.map(|lock| lock.is_some()))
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
        assert!(ended(dir.path(), KEY).is_err(), "cut short");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_command_group_keeps_the_claim_before_roles_first_scan() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(format!("{KEY}.run.lock"));
        let boot = kit::way::boot_id().unwrap();
        // SAFETY: getpgrp reads no memory. The supervisor group is already gone.
        let live = unsafe { libc::getpgrp() };
        let state = |session: &str, group: i32| {
            let marker = format!("{:032}:{session}:{:010}{group:010}", 1, i32::MAX);
            std::fs::write(&file, marker).unwrap();
            ended(dir.path(), KEY).unwrap().map(|lock| lock.is_some())
        };
        assert!(state(&boot, live).unwrap_err().contains("outlived"));
        assert_eq!(state(&boot, i32::MAX), Ok(false));
        assert_eq!(state("another boot", live), Ok(false));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_process_is_known_by_its_environment() {
        let own = std::fs::read("/proc/self/environ").unwrap();
        let first = own.split(|byte| *byte == 0).next().unwrap();
        let marker = kit::adaptor::run_marker::encode("no run has this name").unwrap();
        let (id, since) = kit::adaptor::run_marker::decode(&marker).unwrap();
        assert!(carried(std::str::from_utf8(first).unwrap(), since.as_ref()).unwrap());
        let missing = format!("{RUN_ENV}={id}");
        let me = PathBuf::from(format!("/proc/{}/environ", std::process::id()));
        let unreadable = |path: &Path| {
            if path == me {
                Err(std::io::Error::from_raw_os_error(libc::EMFILE))
            } else {
                Ok(Vec::new())
            }
        };
        assert!(scan_environments(&missing, None, unreadable).unwrap());
        assert!(!scan_environments(&missing, since.as_ref(), unreadable).unwrap());
    }

    /// A tree that gives these answers in turn, and the claims that ask it.
    struct T {
        bus: Bus,
        claims: Claims,
        dir: tempfile::TempDir,
        asked: Arc<Mutex<usize>>,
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
            }
        }

        /// The answer to the try that is under way.
        async fn step(&mut self) {
            let Step::Freed(claim, freed) = self.claims.next().await.unwrap() else {
                panic!("a listing");
            };
            self.claims.settle(claim, freed);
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
        let running = theirs.share(&data, KEY).unwrap().expect("free");
        let role = File::create(data.join(format!("{KEY}.lock"))).unwrap();
        let asked = data.clone();
        t.claims.tree = Some(ways::played(Arc::new(move |_| {
            let admits = lock::SeatLocks::default().share(&asked, KEY).unwrap();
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
        assert!(theirs.share(&data, KEY).unwrap().is_some());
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
}
