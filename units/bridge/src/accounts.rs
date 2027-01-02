//! What each login that install registered here has left (evt.bridge.account).
//!
//! v2's collectors (`UsageCollector`), with the seat adaptors' `describe` and
//! `usage` in place of its in-process reads. Each login has a task of its own:
//! a slow or failed one holds up no other login, no seat and no drain.
//! No model starts under a login that its last reading does not allow
//! ([`Shown::bar`]).
use super::*;
use kit::{
    Check, HubError,
    clock::{Clock, parse_stamp},
};
use std::{collections::BTreeSet, process::Stdio};
use tokio::{
    io::AsyncReadExt,
    process::Command,
    sync::{Notify, watch},
    task::AbortHandle,
};

/// Install's fixed helper, which runs another user's own adaptor (#2412).
const HELPER: [&str; 4] = ["/usr/bin/sudo", "-n", "-H", "-u"];
const SEAT: &str = "/usr/local/libexec/hgl-v3-seat";
const MAX_OUTPUT: u64 = 1 << 20;

/// Private field on a seat document's `turn`: the vendor account fingerprint
/// from the login's `usage` reading that let the model start (hgl-ai#5247).
pub(super) const TURN_ACCOUNT: &str = "account";

/// Whether `value` is a vendor account fingerprint (`cmd.seat.usage.v1`,
/// `evt.roles.run.v2`): 12 lowercase hex digits.
pub(super) fn is_fingerprint(value: &str) -> bool {
    value.len() == 12
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn login_name(cfg: &SeatConfig) -> Option<&str> {
    // A role that runs no model has no family and no login.
    cfg.binding.get("family")?;
    Some(cfg.binding["account"].as_str().unwrap_or(&cfg.name))
}

fn fingerprint_of(found: &Value) -> Option<String> {
    (found["signed_in"] == true && found.get("replaced_by").is_none())
        .then(|| found["account"].as_str())
        .flatten()
        .filter(|s| is_fingerprint(s))
        .map(str::to_owned)
}

/// The fields of a usage record that the event carries as they are. The bridge
/// itself says whose they are.
const FIGURES: [&str; 12] = [
    "account",
    "profile",
    "label",
    "plan",
    "observed_at",
    "collected_at",
    "source_age_s",
    "buckets",
    "exhaustion",
    "limit_reached",
    "unparsed",
    "replaced_by",
];
const DECLARED: [&str; 5] = ["runtime", "version", "login_dir", "proven", "fork"];

/// Why a reading gave nothing: this file's words and an adaptor's short code,
/// never its output.
#[derive(Debug)]
pub(super) struct Fault {
    pub why: String,
    /// The answer was malformed or not of this login: what was read before it
    /// does not stand either. A command that failed leaves that as it is.
    wrong: bool,
}

impl Fault {
    fn wrong(why: impl Into<String>) -> Self {
        Self {
            why: why.into(),
            wrong: true,
        }
    }

    pub fn of(self, command: &str) -> Self {
        Self {
            why: format!("{command} {}", self.why),
            ..self
        }
    }
}

impl<T: Into<String>> From<T> for Fault {
    fn from(why: T) -> Self {
        Self {
            why: why.into(),
            wrong: false,
        }
    }
}

pub(super) struct Said {
    pub exit: i32,
    pub result: Value,
}

#[async_trait::async_trait]
pub(super) trait Adaptor: Send + Sync {
    async fn ask(&self, words: &[&str]) -> Result<Said, Fault>;
}

struct Scripted(Played, String, Login);

#[async_trait::async_trait]
impl Adaptor for Scripted {
    async fn ask(&self, words: &[&str]) -> Result<Said, Fault> {
        let (exit, result) = (self.0)(&self.1, &self.2, words);
        Ok(Said { exit, result })
    }
}

/// The process that answers an adaptor command.
#[derive(Debug, PartialEq)]
pub(super) struct Program {
    executable: PathBuf,
    args: Vec<String>,
    host_file: Option<PathBuf>,
}

impl Program {
    pub fn new(executable: PathBuf, args: Vec<String>) -> Self {
        Self {
            executable,
            args,
            host_file: None,
        }
    }

    // A host file selected with --host-file need not be in the bridge's
    // environment. Verification and checkout must use the same origin.
    fn local(opts: &Options, executable: PathBuf, args: Vec<String>) -> Self {
        Self {
            executable,
            args,
            host_file: opts.file.clone(),
        }
    }

    pub fn tree(opts: &Options) -> Self {
        Self::local(opts, "hgl-ai".into(), vec!["tree".into()])
    }

    pub fn roles(opts: &Options) -> Self {
        Self::local(opts, opts.roles.clone(), Vec::new())
    }

    pub fn command(&self, words: &[&str]) -> Command {
        let mut cmd = Command::new(&self.executable);
        cmd.args(&self.args).args(words);
        if let Some(path) = &self.host_file {
            cmd.env(kit::settings::HOST_FILE_ENV, path);
        }
        nofile::keep(&mut cmd);
        cmd
    }

    fn of(opts: &Options, login: &Login, own: Option<&str>) -> Self {
        let runtime = &login.runtime;
        if own == Some(login.user.as_str()) {
            let set = opts.adaptors.get(runtime).cloned();
            let executable = set.unwrap_or_else(|| format!("seat-{runtime}").into());
            return Self::local(opts, executable, Vec::new());
        }
        let words = HELPER[1..]
            .iter()
            .copied()
            .chain([&login.user, "--", SEAT, runtime]);
        // The helper selects the other user's own host file.
        Self::new(HELPER[0].into(), words.map(str::to_owned).collect())
    }
}

#[async_trait::async_trait]
impl Adaptor for Program {
    async fn ask(&self, words: &[&str]) -> Result<Said, Fault> {
        let run = async {
            let mut child = self
                .command(words)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true)
                .spawn()?;
            let mut out = Vec::new();
            let pipe = child.stdout.take().unwrap();
            pipe.take(MAX_OUTPUT + 1).read_to_end(&mut out).await?;
            if out.len() as u64 > MAX_OUTPUT {
                return Ok(None);
            }
            std::io::Result::Ok(Some((child.wait().await?, out)))
        };
        let (status, out) = run
            .await
            .map_err(|e| format!("cannot run ({})", e.kind()))?
            .ok_or_else(|| Fault::wrong("said too much"))?;
        let exit = status.code().ok_or("was killed")?;
        // A usage error has no result.
        let result = if out.iter().all(u8::is_ascii_whitespace) {
            Value::Null
        } else {
            serde_json::from_slice(&out).map_err(|_| Fault::wrong("gave no JSON"))?
        };
        Ok(Said { exit, result })
    }
}

/// The user of each unit test of the gate, which looks up none.
#[cfg(all(test, not(feature = "integration")))]
pub fn own_user() -> Option<String> {
    Some("played-user".into())
}

/// The user that this process runs as.
#[cfg(any(not(test), feature = "integration"))]
pub fn own_user() -> Option<String> {
    let mut buffer = vec![0; 16 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: a passwd is plain data, for which zero is a value; every pointer
    // is to live memory of the length given, and the name is read before the
    // buffer goes.
    unsafe {
        let mut row: libc::passwd = std::mem::zeroed();
        let uid = libc::geteuid();
        let failed = libc::getpwuid_r(uid, &mut row, buffer.as_mut_ptr(), buffer.len(), &mut found);
        if failed != 0 || found.is_null() {
            return None;
        }
        let name = std::ffi::CStr::from_ptr(row.pw_name);
        name.to_str().ok().map(str::to_owned)
    }
}

/// How often a login is read, and with whom it shares its user and runtime.
#[derive(Clone, Debug, PartialEq)]
struct Pace {
    every: chrono::Duration,
    least: chrono::Duration,
    limit: chrono::Duration,
    beside: Vec<String>,
}

/// Whether the login's adaptor renews its sign-in within a window that it takes from the
/// host file alone: no live interval reaches it.
pub(super) fn renews_by_file(login: &Login) -> bool {
    login.runtime == "claude"
}

impl Pace {
    /// `renewal`: the longest interval, in seconds, at which an adaptor that
    /// [`renews_by_file`] still gets a reading within its window.
    fn of(
        name: &str,
        logins: &BTreeMap<String, Login>,
        tuning: &Tuning,
        rules: &Value,
        renewal: Option<u32>,
    ) -> Self {
        let login = &logins[name];
        let most = renewal.filter(|_| renews_by_file(login));
        let most = most.map_or(i64::MAX, i64::from);
        let guards = rules["usage_dispatch"]["guards"].as_object();
        // Half of the least age that a turn's check or a guard takes: one
        // failed reading leaves time for the next.
        let aged = guards
            .into_iter()
            .flatten()
            .filter(|(_, g)| g["profile"] == name && g["runtime"] == login.runtime.as_str())
            .filter_map(|(_, g)| g["max_age_s"].as_i64())
            .chain([i64::from(tuning.usage_age_s)])
            .map(|age| age / 2);
        let least = i64::from(tuning.usage_min_s).min(most);
        let every = aged.fold(i64::from(tuning.usage_every_s).min(most), i64::min);
        let beside = logins
            .iter()
            .filter(|(other, l)| {
                *other != name && l.user == login.user && l.runtime == login.runtime
            })
            .map(|(other, _)| other.clone())
            .collect();
        Self {
            every: chrono::Duration::seconds(every.max(least)),
            least: chrono::Duration::seconds(least),
            limit: chrono::Duration::seconds(tuning.usage_limit_s.into()),
            beside,
        }
    }
}

/// What was last read of each login: for health, and for the check before a
/// turn.
#[derive(Clone, Default)]
pub(super) struct Shown(
    Arc<Mutex<BTreeMap<String, Seen>>>,
    Arc<Notify>,
    Arc<Mutex<BTreeSet<String>>>,
);

struct Seen {
    login: Login,
    /// It is of the bridge's own user, under whom `roles` runs a turn.
    own: bool,
    /// Bumped when a per-login file is replaced (renewed), fencing out any
    /// older in-flight reading from restoring stale figures.
    generation: u64,
    /// The last report that the hub took.
    last: Option<(bool, String)>,
    /// The last reading that stands, whether or not the hub has it.
    found: Option<Value>,
    /// When a turn under it last ended because its allowance was spent.
    ran_out: Option<Time>,
    fault: Option<String>,
    /// The adaptor reported a missing directory in its latest standing reading.
    missing_directory: bool,
    /// The other names of the one native login.
    shared: Vec<String>,
}

impl Shown {
    fn change(&self, name: &str, change: impl FnOnce(&mut Seen)) {
        // A login that was dropped meanwhile is not shown again.
        if let Some(seen) = self.0.lock().unwrap().get_mut(name) {
            change(seen);
            self.1.notify_one();
        }
    }

    fn change_if(&self, name: &str, generation: u64, change: impl FnOnce(&mut Seen)) -> bool {
        let mut map = self.0.lock().unwrap();
        let Some(seen) = map.get_mut(name) else {
            return false;
        };
        if seen.generation != generation {
            return false;
        }
        change(seen);
        self.1.notify_one();
        true
    }

    fn is_current(&self, name: &str, generation: u64) -> bool {
        self.0
            .lock()
            .unwrap()
            .get(name)
            .is_some_and(|seen| seen.generation == generation)
    }

    /// No turn can start under the login before its next reading: none stands, for a
    /// fault that may pass, or it is signed out and may be signed in again (#3803).
    fn waits(&self, name: &str) -> bool {
        let seen = self.0.lock().unwrap();
        seen.get(name).is_some_and(|s| {
            let out = |found: &Value| found["signed_in"] == false;
            s.found.as_ref().is_none_or(out) && s.shared.is_empty()
        })
    }

    /// Whether the login ran out at `at`, and later than is known here.
    fn behind(&self, name: &str, at: Option<Time>) -> bool {
        let seen = self.0.lock().unwrap();
        seen.get(name).is_some_and(|seen| at > seen.ran_out)
    }

    /// Something was read since this last returned.
    pub async fn changed(&self) {
        self.1.notified().await;
    }

    #[cfg(test)]
    pub(super) fn allow_for_test(&self, name: &str, runtime: &str, user: &str, now: Time) {
        let mut seen = Seen::new(
            &Login {
                runtime: runtime.into(),
                user: user.into(),
                login_dir: false,
            },
            true,
        );
        let at = utc_stamp(now);
        seen.found = Some(json!({
            "signed_in": true,
            "observed_at": at,
            "collected_at": at,
            "buckets": [{"scope": "all", "used_pct": 10.0}]
        }));
        self.0.lock().unwrap().insert(name.into(), seen);
    }

    /// Whether a model may start now under the login of a turn's binding, and
    /// the vendor account fingerprint from that reading when it may (hgl-ai#5247).
    /// `Ok(None)` is a role that runs no model (no `family`).
    pub fn admit(
        &self,
        cfg: &SeatConfig,
        task: &Value,
        state: &RunState,
        now: Time,
    ) -> std::result::Result<Option<String>, Bar> {
        let Some(name) = login_name(cfg) else {
            return Ok(None);
        };
        let seen = self.0.lock().unwrap();
        match seen.get(name) {
            Some(seen) => seen
                .admit(name, &cfg.binding, task, state, now)
                .map_err(|bar| bar.of(name)),
            None => Err(Bar::Not("not registered on this host".into()).of(name)),
        }
    }

    /// Why no model may start now under the login of a turn's binding.
    pub fn bar(&self, cfg: &SeatConfig, task: &Value, state: &RunState, now: Time) -> Option<Bar> {
        self.admit(cfg, task, state, now).err()
    }

    /// The vendor account fingerprint from the standing `usage` reading of
    /// `cfg`'s login, if signed in.
    pub fn account(&self, cfg: &SeatConfig) -> Option<String> {
        let name = login_name(cfg)?;
        let seen = self.0.lock().unwrap();
        let found = seen.get(name)?.found.as_ref()?;
        fingerprint_of(found)
    }

    #[cfg(test)]
    pub(super) fn set_reading(&self, name: &str, login: &Login, own: bool, found: Option<Value>) {
        let mut seen = Seen::new(login, own);
        seen.found = found;
        self.0.lock().unwrap().insert(name.to_owned(), seen);
        self.1.notify_one();
    }

    /// When the last of the windows that keep the login of `binding` from its model is
    /// over: the spent ones, and those at a stop of the rules. None: there is none, or one
    /// of them states no end.
    pub fn resets(&self, login: &str, binding: &Value, rules: &Value, now: Time) -> Option<Time> {
        let seen = self.0.lock().unwrap();
        let found = seen.get(login)?.found.as_ref()?;
        let left = Left { found, now };
        let model = &binding["model"];
        let guards = rules["usage_dispatch"]["guards"].as_object();
        let limits: Vec<_> = guards
            .into_iter()
            .flat_map(|all| all.values())
            .filter(|g| g["profile"] == login && g["runtime"] == binding["runtime"])
            .flat_map(|g| limits_on(g, model))
            .collect();
        let ours = |row: &Value| row["scope"] == "all" || row["scope"] == *model;
        let of_bucket = |b: &Value| {
            let named = |l: &&&Value| l["scope"] == b["scope"] && l["window"] == b["window"];
            let mut stops = limits.iter().filter(named).peekable();
            let counts = ours(b) || stops.peek().is_some();
            let stop = stops
                .filter_map(|l| l["stop_at_pct"].as_f64())
                .fold(100.0, f64::min);
            counts && b["used_pct"].as_f64().unwrap_or(100.0) >= stop
        };
        let of_scope = |e: &Value| ours(e) || limits.iter().any(|l| l["scope"] == e["scope"]);
        let buckets = bindings::list(found, "buckets").iter();
        let spent = bindings::list(found, "exhaustion").iter();
        let mut last: Option<Time> = None;
        for row in buckets
            .filter(|b| of_bucket(b))
            .chain(spent.filter(|e| of_scope(e)))
        {
            if !left.over(row) {
                last = last.max(Some(row["resets_at"].as_str().and_then(parse_stamp)?));
            }
        }
        last
    }

    pub fn checks(&self) -> Vec<Check> {
        let seen = self.0.lock().unwrap();
        let missing = self.2.lock().unwrap();
        seen.iter()
            .map(|(name, seen)| seen.check(name))
            .chain(
                missing
                    .iter()
                    .filter(|name| !seen.contains_key(*name))
                    .map(|name| {
                        Check::warn(
                            format!("login {name}"),
                            "named in the rules but not registered on this host",
                            format!("check this host's login registration for {name}"),
                        )
                    }),
            )
            .collect()
    }
}

/// Why no model may start under a login.
#[derive(Debug, PartialEq)]
pub(super) enum Bar {
    /// Its first reading is not done.
    Unread,
    /// Its allowance is spent, or is at the stop that the rules set.
    Spent(String),
    Not(String),
}

impl Bar {
    fn of(self, login: &str) -> Self {
        match self {
            Self::Unread => self,
            Self::Spent(why) => Self::Spent(format!("login {login}: {why}")),
            Self::Not(why) => Self::Not(format!("login {login}: {why}")),
        }
    }
}

impl Seen {
    fn new(login: &Login, own: bool) -> Self {
        Self {
            login: login.clone(),
            own,
            generation: 0,
            last: None,
            found: None,
            ran_out: None,
            fault: None,
            missing_directory: false,
            shared: Vec::new(),
        }
    }

    /// The login itself, then the account behind it, then what it has left.
    fn admit(
        &self,
        name: &str,
        binding: &Value,
        task: &Value,
        state: &RunState,
        now: Time,
    ) -> std::result::Result<Option<String>, Bar> {
        let not = |why: String| Err(Bar::Not(why));
        let Login { runtime, user, .. } = &self.login;
        if !self.shared.is_empty() {
            return not(format!(
                "the same native login as {}",
                self.shared.join(", ")
            ));
        }
        let row = &state.rules["accounts"][name];
        if binding["runtime"] != runtime.as_str()
            || (row.is_object() && (row["user"] != user.as_str() || row["runtime"] != *runtime))
        {
            return not(format!(
                "registered here for {runtime} under {user}, not as the rules have it"
            ));
        }
        if !self.own {
            return not(format!(
                "under {user}, and a turn is confined under the bridge's own user only"
            ));
        }
        let Some(found) = &self.found else {
            return Err(self.fault.clone().map_or(Bar::Unread, Bar::Not));
        };
        if found["signed_in"] != true {
            return not("not signed in".into());
        }
        if let Some(other) = found["replaced_by"].as_str() {
            return not(format!("its account was replaced by {other}"));
        }
        let at = |key: &str| found[key].as_str().and_then(parse_stamp);
        let (Some(observed), Some(collected)) = (at("observed_at"), at("collected_at")) else {
            return not("its figures have no time".into());
        };
        let old = |at: Time, most: i64| (now - at).num_seconds() > most;
        let stale = || not(format!("its figures of {} are stale", utc_stamp(observed)));
        if observed > collected
            || collected > now
            || old(collected, state.tuning.usage_age_s.into())
        {
            return stale();
        }
        if self.ran_out.is_some_and(|at| collected <= at) {
            return Err(Bar::Spent("its allowance ran out in a turn".into()));
        }
        let guards = state.rules["usage_dispatch"]["guards"].as_object();
        let guards: Vec<_> = guards
            .into_iter()
            .flat_map(|all| all.values())
            .filter(|g| g["profile"] == name && g["runtime"] == runtime.as_str())
            .collect();
        for guard in &guards {
            if guard["account"] != found["account"] {
                return not(format!(
                    "signed in as {}, and the rules have {}",
                    text(&found["account"]),
                    text(&guard["account"])
                ));
            }
        }
        let left = Left { found, now };
        let model = &binding["model"];
        let (own, others): (Vec<&Value>, Vec<&Value>) =
            guards.into_iter().partition(|g| g["model"] == *model);
        let others: Vec<_> = others
            .into_iter()
            .filter(|g| limits_on(g, model).next().is_some())
            .collect();
        // The model's own guard says how old its figures may be. Without one,
        // the guards whose limits of all models it is under do.
        let aged = if own.is_empty() { &others } else { &own };
        let most = aged
            .iter()
            .map(|g| g["max_age_s"].as_i64().unwrap_or(0))
            .min();
        if most.is_some_and(|most| old(observed, most) || old(collected, most)) {
            return stale();
        }
        for guard in &own {
            left.within(guard, model, waives(guard, task))?;
        }
        // A waiver is for its guard's model. There it sets aside also the
        // stops of other guards, whose own waivers do nothing for this model.
        let waived = own.iter().any(|g| waives(g, task));
        for guard in &others {
            left.within(guard, model, waived)?;
        }
        left.any(model)?;
        Ok(fingerprint_of(found))
    }

    fn check(&self, login: &str) -> Check {
        let name = format!("login {login}");
        if !self.shared.is_empty() {
            return Check::fail(
                name,
                format!(
                    "the same native login as {}: its adaptor keeps no login directory, so none is reported",
                    self.shared.join(", ")
                ),
                "keep one of them on this user and runtime",
            );
        }
        let last = self.last.as_ref().map(|(_, text)| text.as_str());
        if self.missing_directory {
            let detail = match &self.fault {
                Some(fault) => format!(
                    "login directory missing; {fault}; last reported: {}",
                    last.unwrap_or("nothing")
                ),
                None => "login directory missing".into(),
            };
            return Check::warn(name, detail, format!("sign it in: install login {login}"));
        }
        match (&self.fault, &self.last) {
            (Some(fault), _) => Check::warn(
                name,
                format!("{fault}; last reported: {}", last.unwrap_or("nothing")),
                format!("run the seat adaptor's `usage --account {login}` as the login's user"),
            ),
            (None, Some((false, text))) => Check::warn(
                name,
                text.clone(),
                format!("sign it in: install login {login}"),
            ),
            (None, Some((true, text))) => Check::ok(name, text.clone()),
            (None, None) => Check::ok(name, "not read yet"),
        }
    }
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or("nothing")
}

/// The limits of a login's guard that `model` is under: each one of the model's
/// own guard, and of another model's those of all models.
fn limits_on<'a>(guard: &'a Value, model: &'a Value) -> impl Iterator<Item = &'a Value> {
    let own = guard["model"] == *model;
    bindings::list(guard, "limits")
        .iter()
        .filter(move |l| own || l["scope"] == "all")
}

/// Whether an owner's waiver of the guard is for the task.
fn waives(guard: &Value, task: &Value) -> bool {
    let repo = |v: &Value| v["repo"].as_str().map(str::to_ascii_lowercase);
    bindings::list(guard, "waivers").iter().any(|w| {
        w["account"] == guard["account"]
            && !task.is_null()
            && w["task"]["issue"] == task["issue"]
            && repo(&w["task"]) == repo(task)
    })
}

/// What a reading says is left. The windows and their stops are the rules'.
struct Left<'a> {
    found: &'a Value,
    now: Time,
}

impl Left<'_> {
    /// A window whose reset has passed since the figures were true is over:
    /// what was used of it blocks nothing.
    fn over(&self, bucket: &Value) -> bool {
        let reset = bucket["resets_at"].as_str().and_then(parse_stamp);
        reset.is_some_and(|at| at <= self.now)
    }

    fn exhausted(&self, scope: &Value) -> Result<(), Bar> {
        let spent = bindings::list(self.found, "exhaustion")
            .iter()
            .find(|e| e["scope"] == *scope && !self.over(e));
        match spent {
            Some(e) => Err(Bar::Spent(format!(
                "{} is spent until {}",
                text(scope),
                text(&e["resets_at"])
            ))),
            None => Ok(()),
        }
    }

    /// Below `stop` percent, for a window that is not over.
    fn below(&self, bucket: &Value, stop: f64) -> Result<(), Bar> {
        let used = bucket["used_pct"].as_f64().unwrap_or(100.0);
        if used < stop || self.over(bucket) {
            return Ok(());
        }
        Err(Bar::Spent(format!(
            "{} {} is {used}% used, and {stop}% is the most",
            text(&bucket["scope"]),
            text(&bucket["window"])
        )))
    }

    /// The windows that a guard names for `model`. An owner's waiver for the
    /// task sets aside the stops, and never a spent window.
    fn within(&self, guard: &Value, model: &Value, waived: bool) -> Result<(), Bar> {
        for limit in limits_on(guard, model) {
            self.exhausted(&limit["scope"])?;
            let mut named = bindings::list(self.found, "buckets")
                .iter()
                .filter(|b| b["scope"] == limit["scope"] && b["window"] == limit["window"])
                .peekable();
            if named.peek().is_none() {
                return Err(Bar::Not(format!(
                    "no figure of {} {}",
                    text(&limit["scope"]),
                    text(&limit["window"])
                )));
            }
            let stop = limit["stop_at_pct"].as_f64().filter(|_| !waived);
            for bucket in named {
                self.below(bucket, stop.unwrap_or(100.0))?;
            }
        }
        Ok(())
    }

    /// Every window that is of all models or of this one, guard or none.
    fn any(&self, model: &Value) -> Result<(), Bar> {
        let buckets = bindings::list(self.found, "buckets");
        if buckets.is_empty() {
            return Err(Bar::Not("its usage has no figures".into()));
        }
        for scope in [&json!("all"), model] {
            self.exhausted(scope)?;
            for bucket in buckets.iter().filter(|b| b["scope"] == *scope) {
                self.below(bucket, 100.0)?;
            }
        }
        // The vendor names the limit and not its end, which is the full
        // window's where that has one.
        let full = |b: &Value| b["used_pct"].as_f64() >= Some(100.0);
        match self.found["limit_reached"].as_str() {
            Some(limit) if !buckets.iter().any(|b| full(b) && self.over(b)) => {
                Err(Bar::Spent(format!("the limit {limit} is reached")))
            }
            _ => Ok(()),
        }
    }
}

struct Following {
    login: Login,
    stamp: Option<logins::Stamp>,
    pace: watch::Sender<Pace>,
    /// Counts the turns that ended under it.
    turns: watch::Sender<u64>,
    /// Counts per-login file renewals (rewrites), which wake an immediate reading.
    renewed: watch::Sender<u64>,
    task: AbortHandle,
}

impl Drop for Following {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Dropping it stops the readings.
#[derive(Default)]
pub(super) struct Accounts {
    logins: BTreeMap<String, Following>,
    /// Logins from `[bridge.logins]` of the host file (or test Options), before
    /// `<data_dir>/logins/*.toml` files are overlaid.
    base_logins: BTreeMap<String, Login>,
    /// Stamps from the last read of `<data_dir>/logins/*.toml`.
    stamps: BTreeMap<String, logins::Stamp>,
    /// Live adaptor list checked by `req.bridge.health`.
    programs: Option<program::Programs>,
    shown: Shown,
    /// The interval of the host file, for [`Pace::of`].
    renewal_pace: Option<u32>,
    /// What a bridge that leaves told last ([`tell`]).
    last: Value,
    /// The end of the last turn under each login that was taken from it.
    told: BTreeMap<String, Time>,
}

/// Where a bridge that leaves, and reads no login any more, tells the next one of its host
/// which logins its last turns ran under: `ended_at`, and `ran_out_at` where one spent the
/// allowance (hgl-ai#4089).
pub(super) fn last_turns(host: &str) -> String {
    format!("doc.bridge.last-turns.{host}")
}

/// `value` as an object that can be written to: what is none gives an empty one.
fn object(value: Value) -> Value {
    if value.is_object() { value } else { json!({}) }
}

pub(super) async fn tell(bus: &Bus, login: &Value, at: Time, spent: bool) -> Result<()> {
    let Some(login) = login.as_str() else {
        return Ok(());
    };
    let name = last_turns(bus.host()?);
    loop {
        let old = bus.hub.doc_get(&name).await?;
        let revision = old.as_ref().map(|doc| doc.revision);
        let mut all = object(old.map_or(Value::Null, |doc| doc.value));
        let mut row = object(all[login].take());
        row["ended_at"] = json!(utc_stamp(at));
        if spent {
            row["ran_out_at"] = json!(utc_stamp(at));
        }
        all[login] = row;
        match bus.put(&name, all, revision).await {
            Err(HubError::Conflict { .. }) => continue,
            written => return Ok(written.map(|_| ())?),
        }
    }
}

fn told_at(all: &Value, login: &str, key: &str) -> Option<Time> {
    all[login][key].as_str().and_then(parse_stamp)
}

/// Whether a bridge that leaves told that `login` ran out, and this one has not heard it
/// yet. An admission asks once its turn is written: what is told later comes after a start
/// that no reading spoke against. The note waits until the loop has heard, and then as
/// the login's reading says.
pub(super) async fn unheard(bus: &Bus, login: &Value) -> Result<bool> {
    let (Some(link), Some(login)) = (&bus.link, login.as_str()) else {
        return Ok(false);
    };
    let told = bus.hub.doc_get(&last_turns(bus.host()?)).await?;
    let ran_out = told.and_then(|doc| told_at(&doc.value, login, "ran_out_at"));
    Ok(link.logins().behind(login, ran_out))
}

impl Accounts {
    /// The readings that `shown` shows.
    pub fn of(shown: Shown) -> Self {
        Self {
            shown,
            ..Self::default()
        }
    }

    pub fn set_base_logins(&mut self, logins: BTreeMap<String, Login>) {
        self.base_logins = logins;
    }

    pub fn set_renewal_pace(&mut self, seconds: u32) {
        self.renewal_pace = Some(seconds);
    }

    pub fn base_logins(&self) -> &BTreeMap<String, Login> {
        &self.base_logins
    }

    pub fn set_stamps(&mut self, stamps: BTreeMap<String, logins::Stamp>) {
        self.stamps = stamps;
    }

    pub fn stamps(&self) -> &BTreeMap<String, logins::Stamp> {
        &self.stamps
    }

    pub fn set_programs(&mut self, programs: program::Programs) {
        self.programs = Some(programs);
    }

    pub fn refresh_programs(&self, opts: &Options) {
        if let Some(programs) = &self.programs {
            programs.update(opts);
        }
    }

    /// Follow the logins registered on the host and flag any missing entries
    /// named by the rules. A local registration can be read before the rules name it.
    pub fn set(&mut self, bus: &Bus, opts: &Options, tuning: &Tuning, rules: &Value) {
        let own = opts.own_user();
        self.follow(
            bus,
            &opts.logins,
            tuning,
            rules,
            own.as_deref(),
            |login| match &opts.played {
                Some(played) => {
                    Arc::new(Scripted(played.clone(), opts.host.clone(), login.clone()))
                }
                None => Arc::new(Program::of(opts, login, own.as_deref())),
            },
        );
        let missing: BTreeSet<_> = rules["accounts"]
            .as_object()
            .into_iter()
            .flatten()
            .filter(|(name, row)| row["host"] == opts.host && !opts.logins.contains_key(*name))
            .map(|(name, _)| name.clone())
            .collect();
        let mut shown_missing = self.shown.2.lock().unwrap();
        for name in missing.difference(&shown_missing) {
            tracing::warn!("login {name}: named in the rules but not registered on this host");
        }
        *shown_missing = missing;
        drop(shown_missing);
        // A login that is new here can have been told of before.
        self.take_told();
    }

    fn follow(
        &mut self,
        bus: &Bus,
        logins: &BTreeMap<String, Login>,
        tuning: &Tuning,
        rules: &Value,
        own: Option<&str>,
        adaptor: impl Fn(&Login) -> Arc<dyn Adaptor>,
    ) {
        self.logins
            .retain(|name, was| logins.get(name) == Some(&was.login));
        let mut seen = self.shown.0.lock().unwrap();
        seen.retain(|name, _| self.logins.contains_key(name));
        for (name, login) in logins {
            let pace = Pace::of(name, logins, tuning, rules, self.renewal_pace);
            let stamp = self.stamps.get(name).cloned();
            if let Some(following) = self.logins.get_mut(name) {
                following.pace.send_if_modified(|was| {
                    let changed = *was != pace;
                    *was = pace;
                    changed
                });
                if following.stamp != stamp {
                    following.stamp = stamp;
                    // Invalidate standing figures for new admissions and fence out
                    // any in-flight reading from before this renewal.
                    let next_gen = if let Some(s) = seen.get_mut(name) {
                        s.generation = s.generation.wrapping_add(1);
                        s.found = None;
                        s.fault = None;
                        s.missing_directory = false;
                        s.generation
                    } else {
                        0
                    };
                    following.renewed.send_replace(next_gen);
                }
                continue;
            }
            let own = own == Some(login.user.as_str());
            seen.insert(name.clone(), Seen::new(login, own));
            let (pace, paced) = watch::channel(pace);
            let (turns, turned) = watch::channel(0);
            let (renewed, on_renew) = watch::channel(0);
            let reader = Reader {
                bus: bus.clone(),
                name: name.clone(),
                login: login.clone(),
                adaptor: adaptor(login),
                shown: self.shown.clone(),
            };
            let task = tokio::spawn(reader.run(paced, turned, on_renew)).abort_handle();
            let following = Following {
                login: login.clone(),
                stamp,
                pace,
                turns,
                renewed,
                task,
            };
            self.logins.insert(name.clone(), following);
        }
    }

    /// Read a login again soon after a turn under it, once for a burst. Where
    /// the turn spent the allowance, `ran_out`, only that reading allows the
    /// next.
    pub fn turn_ended(&self, account: &Value, ran_out: Option<Time>) {
        let Some(name) = account.as_str() else { return };
        if let Some(following) = self.logins.get(name) {
            if ran_out.is_some() {
                self.shown
                    .change(name, |s| s.ran_out = s.ran_out.max(ran_out));
            }
            following.turns.send_modify(|n| *n = n.wrapping_add(1));
        }
    }

    /// Take what a bridge that leaves told of its last turns ([`tell`]).
    pub fn heard(&mut self, all: Value) {
        self.last = all;
        self.take_told();
    }

    fn take_told(&mut self) {
        for login in self.logins.keys().cloned().collect::<Vec<_>>() {
            let ended = told_at(&self.last, &login, "ended_at");
            // Stamps are of whole seconds: a second turn can end in the same one, and
            // only the later of the two run out.
            let ran_out = told_at(&self.last, &login, "ran_out_at");
            if ended > self.told.get(&login).copied() || self.shown.behind(&login, ran_out) {
                self.told.extend(ended.map(|ended| (login.clone(), ended)));
                self.turn_ended(&json!(login), ran_out);
            }
        }
    }

    pub fn shown(&self) -> Shown {
        self.shown.clone()
    }
}

enum Read {
    /// The event's body and what health says of it.
    Report {
        body: Value,
        text: String,
        missing_directory: bool,
    },
    /// Its adaptor cannot tell it from the other logins of its user.
    Shared,
}

struct Reader {
    bus: Bus,
    name: String,
    login: Login,
    adaptor: Arc<dyn Adaptor>,
    shown: Shown,
}

impl Reader {
    async fn run(
        self,
        mut pace: watch::Receiver<Pace>,
        mut turns: watch::Receiver<u64>,
        mut renewed: watch::Receiver<u64>,
    ) {
        let clock = self.bus.hub.clock();
        loop {
            // A turn that ends or a renewal from here on asks for a later reading.
            turns.borrow_and_update();
            let generation = *renewed.borrow_and_update();
            let now = pace.borrow_and_update().clone();
            let outcome = tokio::select! {
                biased;
                changed = renewed.changed() => {
                    if changed.is_err() {
                        return;
                    }
                    continue;
                }
                outcome = self.read(&now, clock.as_ref()) => outcome,
            };
            let current = match outcome {
                Ok(Read::Report {
                    body,
                    text,
                    missing_directory,
                }) => {
                    let applied = self.shown.change_if(&self.name, generation, |s| {
                        s.shared.clear();
                        s.found = Some(body.clone());
                        s.missing_directory = missing_directory;
                        s.fault = None;
                    });
                    if applied {
                        tokio::select! {
                            biased;
                            changed = renewed.changed() => {
                                if changed.is_err() {
                                    return;
                                }
                                continue;
                            }
                            () = self.publish(generation, body, text, &now, clock.as_ref()) => {}
                        }
                    }
                    applied
                }
                Ok(Read::Shared) => self.shown.change_if(&self.name, generation, |s| {
                    if s.shared != now.beside {
                        tracing::warn!(
                            "login {}: shares a native login with {}",
                            self.name,
                            now.beside.join(", ")
                        );
                    }
                    s.shared = now.beside.clone();
                    s.found = None;
                    s.fault = None;
                    s.missing_directory = false;
                }),
                Err(fault) => self.fault_if(generation, fault),
            };
            if !current {
                // Superseded by a newer renewal while this reading was in flight.
                continue;
            }
            let ended = clock.now();
            let waits = self.shown.waits(&self.name);
            loop {
                let next = pace.borrow_and_update().clone();
                let soon = waits || next.beside != now.beside;
                tokio::select! {
                    biased;
                    changed = renewed.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        break;
                    }
                    turned = turns.changed(), if !soon => {
                        if turned.is_err() {
                            return;
                        }
                        tokio::select! {
                            biased;
                            changed = renewed.changed() => if changed.is_err() {
                                return;
                            },
                            () = clock.until(ended + next.least) => {}
                        }
                        break;
                    }
                    () = clock.until(ended + if soon { next.least } else { next.every }) => break,
                    changed = pace.changed() => if changed.is_err() {
                        return;
                    },
                }
            }
        }
    }

    fn fault_if(&self, generation: u64, fault: Fault) -> bool {
        let applied = self.shown.change_if(&self.name, generation, |s| {
            s.shared.clear();
            if fault.wrong {
                s.found = None;
                s.missing_directory = false;
            }
            s.fault = Some(fault.why.clone());
        });
        if applied {
            tracing::warn!("login {}: {}", self.name, fault.why);
        }
        applied
    }

    async fn read(&self, pace: &Pace, clock: &dyn Clock) -> Result<Read, Fault> {
        let login = &self.login;
        let named = |s: &str| {
            s.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
                && s.bytes().all(|b| {
                    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'_' | b'-')
                })
        };
        // They are words of a command that sudo may run.
        if ![&self.name, &login.user, &login.runtime]
            .iter()
            .all(|s| named(s))
        {
            return Err("its name, user or runtime is not valid".into());
        }
        let said = self.ask(&["describe", "--json"], pace, clock).await?;
        if said.exit != 0 {
            return Err(refusal("describe", &said));
        }
        let declared = picked(&said.result, &DECLARED);
        if declared["runtime"] != login.runtime.as_str() {
            return Err(Fault::wrong("describe is of another runtime"));
        }
        if declared["login_dir"]["available"] != true && !pace.beside.is_empty() {
            return Ok(Read::Shared);
        }
        let words = ["usage", "--account", &self.name, "--json"];
        let said = self.ask(&words, pace, clock).await?;
        let host = self.bus.host().map_err(|e| e.to_string())?;
        let mut body = match (said.exit, said.result["code"].as_str()) {
            (0, _) => {
                let told = &said.result;
                if told["host"] != host
                    || told["runtime"] != login.runtime.as_str()
                    || told.get("login").is_some_and(|l| *l != self.name.as_str())
                {
                    return Err(Fault::wrong("usage is of another host, runtime or login"));
                }
                picked(told, &FIGURES)
            }
            (1, Some("no-login" | "not-signed-in")) => json!({}),
            _ => return Err(refusal("usage", &said)),
        };
        let missing_directory = said.exit == 1 && said.result["code"] == "no-login";
        let text = if said.exit == 0 {
            // Both are as the contract has them: a fingerprint and a stamp.
            let of = |key: &str| body[key].as_str().unwrap_or_default().to_owned();
            format!(
                "signed in as {}, figures of {}",
                of("account"),
                of("observed_at")
            )
        } else {
            let status = if missing_directory {
                tracing::warn!(
                    "login {}: usage could not find its login directory",
                    self.name
                );
                "login directory missing"
            } else {
                "not signed in"
            };
            format!("{status}, read {}", utc_stamp(clock.now()))
        };
        body["login"] = json!(self.name);
        body["user"] = json!(login.user);
        body["host"] = json!(host);
        body["runtime"] = json!(login.runtime);
        body["signed_in"] = json!(said.exit == 0);
        body["adaptor"] = declared;
        Ok(Read::Report {
            body,
            text,
            missing_directory,
        })
    }

    async fn ask(&self, words: &[&str], pace: &Pace, clock: &dyn Clock) -> Result<Said, Fault> {
        let command = words[0];
        let said = tokio::select! {
            biased;
            said = self.adaptor.ask(words) => said.map_err(|fault| fault.of(command))?,
            () = clock.until(clock.now() + pace.limit) => {
                return Err(format!(
                    "{command} took more than {} s (usage_limit_s)",
                    pace.limit.num_seconds()
                )
                .into());
            }
        };
        let mut record = json!({"args":words[1..],"exit":said.exit});
        if !said.result.is_null() {
            record["result"] = said.result.clone();
        }
        self.bus
            .check(&format!("cmd.seat.{command}.v1"), &record)
            .map_err(|_| Fault::wrong(format!("{command} gave an invalid answer")))?;
        Ok(said)
    }

    /// One event for one reading. One that the hub did not confirm goes again
    /// under its id, with the times that it had, unless a newer renewal
    /// superseded this generation.
    async fn publish(
        &self,
        generation: u64,
        body: Value,
        text: String,
        pace: &Pace,
        clock: &dyn Clock,
    ) {
        let id = new_id();
        let signed_in = body["signed_in"] == true;
        loop {
            if !self.shown.is_current(&self.name, generation) {
                return;
            }
            let sent = self
                .bus
                .publish_once("evt.bridge.account", 1, &id, &body)
                .await;
            match sent {
                Ok(()) => {
                    self.shown.change_if(&self.name, generation, |s| {
                        s.last = Some((signed_in, text));
                        s.fault = None;
                    });
                    return;
                }
                Err(e)
                    if matches!(
                        e.downcast_ref::<HubError>(),
                        Some(HubError::Unreachable { .. })
                    ) =>
                {
                    let why = "the hub has not confirmed the report".into();
                    if !self.fault_if(generation, why) {
                        return;
                    }
                    clock.until(clock.now() + pace.least).await;
                }
                Err(_) => {
                    let why = "the hub or the contract refused the report".into();
                    self.fault_if(generation, why);
                    return;
                }
            }
        }
    }
}

pub(super) fn picked(value: &Value, keys: &[&str]) -> Value {
    keys.iter()
        .filter_map(|key| Some(((*key).to_owned(), value.get(key)?.clone())))
        .collect()
}

/// A failure by its code, where that is a short word.
pub(super) fn refusal(command: &str, said: &Said) -> Fault {
    let word = |c: &&str| {
        !c.is_empty() && c.len() <= 24 && c.bytes().all(|b| b.is_ascii_lowercase() || b == b'-')
    };
    match said.result["code"].as_str().filter(word) {
        Some(code) => format!("{command} failed: {code}").into(),
        None => format!("{command} failed with exit {}", said.exit).into(),
    }
}

#[cfg(test)]
mod tests;
