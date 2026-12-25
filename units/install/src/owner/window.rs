//! `install window FILE`: whose landing window a `main` has that v2 and v3 share, and the
//! change of it (hgl-ai#2674). It reads both stacks and the forge, and `crate::window`
//! judges. It stops and starts nothing: what an operator has to do is named, each time all
//! of it. Its one write is the protection of `main`, under the lock that every command of
//! root's here takes, so that `install landing` cannot repair the rule meanwhile.
use super::{Plan as Landing, *};
use crate::{
    access::window::{Change, Request, Seen, Step},
    window::{Halt, Holder, Lander, Look, Next, Record, Rules, Side},
};
use hgl_ai_kit::{Clock, UtcClock};
use serde_json::Value;

/// Enough for a window that is closed and given, and a last look.
const ROUNDS: usize = 4;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    /// The file of `install landing`, which names v3, the forge and the landing rules.
    landing: PathBuf,
    /// `owner/name`.
    repository: String,
    /// Who else may stay on the lists of `main`.
    #[serde(default)]
    keep: Vec<String>,
    v2: V2,
    #[serde(default)]
    v3: V3,
}

/// v2 on this host. The lists have no default: one that is empty is a statement.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct V2 {
    /// Its lander's user on the forge.
    principal: String,
    /// The login that its check of a release runs as, and the command without `doctor`.
    user: String,
    check: Vec<String>,
    /// Every copy of its settings from which something lands.
    settings: Vec<PathBuf>,
    /// What reads those, and may run on for other repositories.
    runners: Vec<Unit>,
    /// What lands in this repository alone or repairs its protection by a schedule.
    stopped: Vec<Unit>,
    /// Programs that land without a lease.
    scripts: Vec<PathBuf>,
    #[serde(default)]
    statuses: Vec<String>,
    #[serde(default)]
    status_writer: String,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct V3 {
    #[serde(default)]
    statuses: Vec<String>,
    #[serde(default)]
    status_writer: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Unit {
    unit: String,
    /// The login whose own manager has it. Absent: the system's.
    user: Option<String>,
}

/// What a manager says of a unit.
struct State {
    active: bool,
    enabled: bool,
    /// Seconds since 1970.
    since: Option<i64>,
}

impl File {
    fn read(path: &Path, uid: u32) -> Result<Self> {
        let file: Self = owners_file(path, uid)?;
        ensure!(
            receiver::valid_repository(&file.repository),
            "repository is no owner/name"
        );
        ensure!(
            account_ok(&file.v2.user) && !file.v2.check.is_empty() && !file.v2.settings.is_empty(),
            "v2 needs its user, check and settings"
        );
        let units = file.v2.runners.iter().chain(&file.v2.stopped);
        for unit in units {
            ensure!(
                !unit.unit.is_empty() && unit.user.as_deref().is_none_or(account_ok),
                "invalid unit {:?}",
                unit.unit
            );
        }
        for (statuses, writer) in [
            (&file.v2.statuses, &file.v2.status_writer),
            (&file.v3.statuses, &file.v3.status_writer),
        ] {
            ensure!(
                statuses.is_empty() || !writer.is_empty(),
                "statuses need their status_writer"
            );
        }
        Ok(file)
    }

    fn rules(&self, lander: &str) -> Result<Rules> {
        let both = [self.v2.principal.as_str(), lander];
        ensure!(
            both.iter().all(|n| !n.is_empty()) && !access::same(both[0], both[1]),
            "v2 and v3 need two users on the forge. With one, nothing tells who pushes"
        );
        ensure!(
            !self
                .keep
                .iter()
                .any(|k| both.iter().any(|n| access::same(k, n))),
            "keep names a lander"
        );
        let side = |principal: &str, statuses: &[String], writer: &str| Side {
            principal: principal.into(),
            statuses: statuses.to_vec(),
            status_writer: writer.into(),
        };
        Ok(Rules {
            v2: side(both[0], &self.v2.statuses, &self.v2.status_writer),
            v3: side(both[1], &self.v3.statuses, &self.v3.status_writer),
            keep: self.keep.clone(),
        })
    }
}

/// The record's file in [STATE]. No name on the forge has a `~`.
pub(super) fn record_name(repository: &str) -> String {
    format!(
        "window-{}.json",
        repository.to_lowercase().replace('/', "~")
    )
}

impl Owner<'_> {
    pub fn window(&self, file: &Path, to: Option<Holder>) -> Result<()> {
        self.as_root()?;
        let file = File::read(file, self.uid)?;
        let plan = Landing::read(&file.landing, self.uid)?;
        ensure!(
            plan.receiver.repositories.contains(&file.repository),
            "receiver.repositories of {} does not name {}",
            file.landing.display(),
            file.repository
        );
        let left = RefCell::new(None);
        let system = plan.limits.within(self.sys);
        let result = self.with(&system).turn(&file, &plan, to, &left);
        ended(result, left.take())
    }

    fn record(&self, repository: &str) -> Result<Option<Record>> {
        let path = Path::new(STATE).join(record_name(repository));
        let Some(bytes) = self.there(&path)? else {
            return Ok(None);
        };
        let record: Option<Record> = serde_json::from_slice(&bytes).ok();
        let record = record.filter(|r| r.v == 1 && access::same(&r.repository, repository));
        let record = record.with_context(|| {
            format!(
                "{} cannot be read, so whose window it is is not known. Keep both stacks \
                 stopped there, and look at it",
                path.display()
            )
        })?;
        Ok(Some(record))
    }

    /// For `install landing`, which adds v3's lander to the rule of `main` where it is not
    /// there: the repositories where it may not. While v2 has the window, or it is being
    /// changed, that would let both land.
    pub(super) fn withheld(&self, repositories: &[String]) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for repo in repositories {
            if self.record(repo)?.is_some_and(|r| !r.leaves_v3()) {
                out.push(repo.clone());
            }
        }
        Ok(out)
    }

    fn turn(
        &self,
        file: &File,
        plan: &Landing,
        to: Option<Holder>,
        left: &RefCell<Option<String>>,
    ) -> Result<()> {
        let limit = wait(&plan.step_wait)?;
        let rules = file.rules(&plan.receiver.lander)?;
        let repo = file.repository.as_str();
        let name = repo.rsplit('/').next().unwrap_or_default();
        let mut made = Made::default();
        let (_lock, _work, this) = self.begin(&mut made)?;
        let this = text(&this)?;
        let home = self.home(&plan.account)?;
        let forge = self.forge(plan, String::new(), PathBuf::new(), [false; 3], true)?;
        let hooks = forge.request.root.join(repo.to_lowercase() + ".git/hooks");
        let guarded = ["reference-transaction", "pre-receive.d/receiver"]
            .iter()
            .all(|hook| self.at(&hooks.join(hook)).exists());
        let request = Request {
            step: Step::Look,
            door: forge.access.door.clone(),
            repo: repo.into(),
            main: forge.access.main.clone(),
            lander: plan.receiver.lander.clone(),
            change: None,
        };
        let ask_forge = |step: Step, change: Option<Change>| -> Result<Vec<String>> {
            let request = Request {
                step,
                change,
                ..request.clone()
            };
            let pid = forge.pid.borrow();
            let git = self.as_user(&forge.user, Some(&pid), "/").arg(this);
            self.ask(
                git,
                &["window-forge"],
                serde_json::to_string(&request)?,
                limit,
            )
        };
        let seen = |said: Vec<String>| -> Result<Seen> {
            let last = said.last().context("the forge's part said nothing")?;
            serde_json::from_str(last).context("the forge's part gave no answer")
        };
        let close = || ask_forge(Step::Close, None);
        let _temporary = Temporary {
            close: &close,
            name: &forge.access.door.administrator,
            left,
        };
        self.go_on()?;
        ask_forge(Step::Open, None)?;

        let saved = self.record(repo)?;
        let mut record = saved.unwrap_or_else(|| Record::new(repo));
        for _ in 0..ROUNDS {
            self.go_on()?;
            // The stacks first: what they do after this shows in the forge's answer, and the
            // write is refused if that has changed by then.
            let v2 = self.v2(&file.v2, name, limit)?;
            let v3 = self.v3(plan, name, || {
                let cmd = self.as_user(&plan.account, None, &home).arg(this);
                self.ask(cmd, &["window-lander", name], String::new(), limit)
            });
            let forge = seen(ask_forge(Step::Look, None)?)?;
            let look = Look {
                forge: &forge,
                guarded,
                v2: &v2,
                v3: &v3,
            };
            let holder = to.unwrap_or_else(|| {
                let may = |stack| rules.may(stack, &forge.rule);
                match (may(Holder::V2), may(Holder::V3)) {
                    (true, false) => Holder::V2,
                    (false, true) => Holder::V3,
                    _ => Holder::None,
                }
            });
            let before = record.clone();
            let verdict = record.judge(&rules, &look, holder, UtcClock.now().timestamp());
            for line in &verdict.notes {
                report!("{line}");
            }
            for line in &verdict.act {
                report!("DO: {line}");
            }
            for line in &verdict.unknown {
                report!("NOT KNOWN: {line}");
            }
            if to.is_none() {
                // A look keeps nothing: it may have judged for nobody's wish.
                let enabled: Vec<_> = verdict.enabled.iter().map(Holder::to_string).collect();
                report!(
                    "{repo}: main is at {}, the right to move it has {holder}, and now can \
                     land: {}",
                    forge.main,
                    match enabled.is_empty() {
                        true => "neither".into(),
                        false => enabled.join(" and "),
                    }
                );
                ensure!(
                    verdict.next == Next::Done,
                    "the window of {repo} is not in order"
                );
                return Ok(());
            }
            // Before the write, so that a run that ends here leaves what it asked for.
            if record != before {
                self.note(&record_name(repo), &serde_json::to_string_pretty(&record)?)?;
            }
            match verdict.next {
                Next::Done => {
                    match holder {
                        Holder::None => report!("Done. Neither stack may land in {repo}."),
                        _ => report!("Done. {holder} has the landing window of {repo}."),
                    }
                    if holder != Holder::None && !verdict.enabled.contains(&holder) {
                        report!(
                            "{holder} is still stopped there. Switch it on: {}",
                            match holder {
                                Holder::V2 => "in each copy of v2's settings, by its own checks",
                                _ => {
                                    "take `followed` out of the landing rules, by install \
                                     landing FILE --policy"
                                }
                            }
                        );
                    }
                    return Ok(());
                }
                Next::Wait => bail!(
                    "the landing window of {repo} was not changed. Do what is named above, then \
                     run the same command again"
                ),
                Next::Write(who) => {
                    self.go_on()?;
                    let fields = rules.fields(who, &forge.rule);
                    let change = Change {
                        seen: forge,
                        fields,
                    };
                    let written = ask_forge(Step::Write, Some(change)).and_then(seen);
                    written.with_context(|| {
                        format!(
                            "the change of the rule of main in {repo} did not end well. Both \
                             stacks are stopped there and have to stay so. Run the same command \
                             again: it reads the rule first"
                        )
                    })?;
                    match who {
                        Holder::None => report!("main of {repo}: neither stack may move it now"),
                        _ => report!("main of {repo}: {who} may move it now, and no other stack"),
                    }
                }
            }
        }
        bail!(
            "the rule of main in {repo} does not stay as it was written. Something else changes \
             it. Keep both stacks stopped there"
        )
    }

    /// What of v2 can still land in `name`. Another repository that it serves is no matter.
    fn v2(&self, v2: &V2, name: &str, limit: Duration) -> Result<Halt> {
        let mut halt = Halt::default();
        let mut newest = 0;
        for path in &v2.settings {
            let shown = path.display();
            let at = self.at(path);
            let read = || -> Option<(toml::Table, i64)> {
                let text = fs::read_to_string(&at).ok()?;
                Some((toml::from_str(&text).ok()?, at.metadata().ok()?.mtime()))
            };
            let Some((settings, changed)) = read() else {
                halt.unknown.push(format!("v2: cannot read {shown}"));
                continue;
            };
            newest = newest.max(changed);
            let github = settings.get("github");
            let repos = github.and_then(|g| g.get("repos")?.as_array());
            // Its check refuses one that is not listed, and then nothing says what is left.
            if !repos.is_some_and(|all| all.iter().any(|r| r.as_str() == Some(name))) {
                halt.act
                    .push(format!("v2: {shown} does not list {name}. Keep it listed"));
            }
            let gate = github.and_then(|g| g.get("gate")?.get(name));
            for mode in ["lander_serves", "train", "coordinator_lands"] {
                match gate.and_then(|g| g.get(mode)) {
                    None | Some(toml::Value::Boolean(false)) => (),
                    Some(_) => {
                        halt.on = true;
                        halt.act
                            .push(format!("v2: switch {mode} of {name} off in {shown}"));
                    }
                }
            }
        }
        for unit in &v2.runners {
            match self.unit(unit) {
                Err(e) => halt.unknown.push(format!("v2: {}: {e:#}", unit.unit)),
                Ok(state) if !state.active => (),
                Ok(state) => match state.since {
                    Some(since) if since > newest => (),
                    Some(_) => halt.act.push(format!(
                        "v2: restart {}. It started before its settings last changed",
                        unit.unit
                    )),
                    None => halt
                        .unknown
                        .push(format!("v2: since when {} runs", unit.unit)),
                },
            }
        }
        for unit in &v2.stopped {
            match self.unit(unit) {
                Err(e) => halt.unknown.push(format!("v2: {}: {e:#}", unit.unit)),
                Ok(state) if state.active || state.enabled => {
                    halt.act.push(format!("v2: stop and disable {}", unit.unit))
                }
                Ok(_) => (),
            }
        }
        for script in &v2.scripts {
            let shown = script.display();
            let runs = self.at(script).metadata();
            if runs.is_ok_and(|m| m.mode() & 0o111 != 0) {
                halt.act.push(format!(
                    "v2: {shown} takes no lease. Make it not executable"
                ));
            }
            let pattern = regex::escape(text(script)?);
            let found = self
                .sys
                .run(&Cmd::new("pgrep").args(["-f", "--", &pattern]))?;
            match found.code {
                Some(1) => (),
                Some(0) => halt.act.push(format!("v2: {shown} still runs. Let it end")),
                _ => halt.unknown.push(format!("v2: whether {shown} runs")),
            }
        }
        // It refuses while a mode is on, and its list of asks alone proves nothing.
        if !halt.on {
            let home = self.home(&v2.user)?;
            let cmd = self
                .as_user(&v2.user, None, &home)
                .args(v2.check.iter().cloned())
                .args(["--json", "doctor", "--landing-released", name])
                .time_limit(Some(limit));
            let out = self.sys.run(&cmd)?;
            released(&out.stdout, out.ok(), &mut halt);
        }
        Ok(halt)
    }

    fn unit(&self, unit: &Unit) -> Result<State> {
        let mut cmd = Cmd::new("systemctl");
        if let Some(user) = &unit.user {
            cmd = cmd.args(["--user", "--machine", &format!("{user}@.host")]);
        }
        let fields = "ActiveState,UnitFileState,ActiveEnterTimestamp";
        let cmd = cmd
            .args(["show", "--timestamp=unix", "-p", fields, "--"])
            .arg(&unit.unit);
        let shown = self.finish(cmd, "reading the service")?;
        let field = |name: &str| shown_field(&shown, name);
        let active = field("ActiveState");
        ensure!(!active.is_empty(), "its state is not shown");
        Ok(State {
            active: !matches!(active.as_str(), "inactive" | "failed"),
            enabled: field("UnitFileState").starts_with("enabled"),
            since: field("ActiveEnterTimestamp")
                .strip_prefix('@')
                .and_then(|s| s.parse().ok()),
        })
    }

    /// What v3's lander shows, with the line of the landing rules that stops it here.
    fn v3(&self, plan: &Landing, name: &str, ask: impl Fn() -> Result<Vec<String>>) -> Lander {
        let shown = || -> Result<Lander> {
            let said = ask()?;
            let last = said.last().context("it says nothing")?;
            Ok(serde_json::from_str(last)?)
        };
        let mut lander = shown().unwrap_or_else(|e| Lander {
            unknown: Some(format!("{e:#}")),
            ..Lander::default()
        });
        let followed = || -> Result<bool> {
            ensure!(
                self.unfinished()?.is_none(),
                "a replacement of the landing rules has not ended"
            );
            let rules = self.there(&plan.policy)?.context("no landing rules")?;
            let rules: toml::Table = toml::from_str(std::str::from_utf8(&rules)?)
                .map_err(|_| anyhow::anyhow!("the landing rules are not valid TOML"))?;
            let gate = rules
                .get("github")
                .and_then(|g| g.get("gate")?.get(name))
                .with_context(|| format!("the landing rules have no {name}"))?;
            Ok(gate.get("followed").and_then(|v| v.as_bool()) == Some(true))
        };
        match followed() {
            Ok(followed) => lander.followed = followed,
            Err(e) => lander.unknown = Some(format!("{e:#}")),
        }
        lander
    }
}

/// The answer of v2's `doctor --landing-released`: no lease, and nothing to recover. Each of
/// the two has to be there and good.
fn released(answer: &str, ok: bool, halt: &mut Halt) {
    let rows: Vec<Value> = serde_json::from_str(answer).unwrap_or_default();
    let mut good = ok;
    for row in &rows {
        if row["level"] != "ok" {
            good = false;
            halt.act.push(format!(
                "v2: {}: {}",
                row["name"].as_str().unwrap_or("its check"),
                row["detail"].as_str().unwrap_or("failed")
            ));
        }
    }
    let has = |name: &str| rows.iter().any(|r| r["name"] == name && r["level"] == "ok");
    if good && has("lander lease") && has("lander recovery") {
        return;
    }
    if rows.iter().all(|r| r["level"] == "ok") {
        halt.unknown
            .push("v2: its check --landing-released gave no whole answer".into());
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::Host as Shared;
    use super::*;
    use crate::sys::{Input, Output};
    use hgl_ai_kit::testing::hub_process::OwnedDir;

    const GOOD: &str = r#"[{"name":"lander lease","level":"ok","detail":"absent"},
        {"name":"lander recovery","level":"ok","detail":"nothing"}]"#;

    /// v2's host: what its units show, and what its check answers.
    struct Host {
        dir: OwnedDir,
        units: RefCell<BTreeMap<&'static str, &'static str>>,
        answer: Cell<&'static str>,
        script: Cell<i32>,
        checked: Cell<u32>,
    }

    impl System for Host {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let line = cmd.line();
            Ok(match cmd.program.as_str() {
                "getent" => Output::success("v2:x:8:8::/srv/v2:/bin/sh\n"),
                "systemctl" => {
                    let unit = cmd.args.last().unwrap().as_str();
                    assert_eq!(line.contains("--machine ctl@.host"), unit == "train.timer");
                    Output::success(self.units.borrow()[unit])
                }
                "pgrep" => Output {
                    code: Some(self.script.get()),
                    ..Output::default()
                },
                _ => {
                    assert!(line.starts_with("runuser -u v2 -- "), "{line}");
                    let ask = " v2 --config /v2.toml --json doctor --landing-released one";
                    assert!(line.ends_with(ask), "{line}");
                    self.checked.set(self.checked.get() + 1);
                    Output::success(self.answer.get())
                }
            })
        }
    }

    const OFF: &str = "[github]\nrepos = ['one', 'two']\n[github.gate.one]\ntrain = false\n\
                       [github.gate.two]\nlander_serves = true\n";

    fn host() -> Host {
        let host = Host {
            dir: OwnedDir::new("window").unwrap(),
            units: RefCell::new(
                [
                    // It started long after the settings were written.
                    ("lander.service", "ActiveState=active\nUnitFileState=enabled\nActiveEnterTimestamp=@99999999999\n"),
                    ("train.timer", "ActiveState=inactive\nUnitFileState=disabled\nActiveEnterTimestamp=\n"),
                    ("repair.timer", "ActiveState=inactive\nUnitFileState=\nActiveEnterTimestamp=\n"),
                ]
                .into(),
            ),
            answer: Cell::new(GOOD),
            script: Cell::new(1),
            checked: Cell::new(0),
        };
        fs::write(host.dir.path().join("v2.toml"), OFF).unwrap();
        host
    }

    fn v2() -> V2 {
        toml::from_str(
            "principal = 'v2-bot'\nuser = 'v2'\ncheck = ['v2', '--config', '/v2.toml']\n\
             settings = ['/v2.toml']\nrunners = [{ unit = 'lander.service' }]\n\
             stopped = [{ unit = 'train.timer', user = 'ctl' }, { unit = 'repair.timer' }]\n\
             scripts = ['/land.sh']\n",
        )
        .unwrap()
    }

    fn owner(host: &Host) -> Owner<'_> {
        Owner {
            sys: host,
            uid: unsafe { libc::geteuid() },
            base: host.dir.path().into(),
            installer: "/none".into(),
        }
    }

    fn halt(host: &Host) -> Halt {
        let limit = Duration::from_secs(9);
        owner(host).v2(&v2(), "one", limit).unwrap()
    }

    #[test]
    fn v2_is_stopped_for_one_repository_while_it_serves_another() {
        let host = host();
        let found = halt(&host);
        assert!(
            !found.on && found.act.is_empty() && found.unknown.is_empty(),
            "{found:?}"
        );
        assert_eq!(host.checked.get(), 1);
    }

    #[test]
    fn whatever_of_v2_can_still_land_is_named() {
        let named = |change: &dyn Fn(&Host), why: &str| {
            let host = host();
            change(&host);
            let found = halt(&host);
            let all: Vec<_> = found.act.iter().chain(&found.unknown).collect();
            assert!(all.iter().any(|l| l.contains(why)), "{why}: {found:?}");
            found
        };
        let settings = |text: String| {
            move |host: &Host| fs::write(host.dir.path().join("v2.toml"), &text).unwrap()
        };
        let unit = |name: &'static str, shown: &'static str| {
            move |host: &Host| _ = host.units.borrow_mut().insert(name, shown)
        };
        let on = settings(OFF.replace("train = false", "train = true"));
        assert!(named(&on, "switch train of one off").on);
        // Its own check refuses what is not listed, so the list may not lose it.
        let gone = settings(OFF.replace("'one', ", ""));
        named(&gone, "does not list one");
        named(&settings("[".into()), "cannot read");
        let old = "ActiveState=active\nUnitFileState=enabled\nActiveEnterTimestamp=@5\n";
        named(&unit("lander.service", old), "restart lander.service");
        named(
            &unit("lander.service", "ActiveState=active\n"),
            "since when",
        );
        named(&unit("lander.service", ""), "is not shown");
        // The repair by a schedule would put v2's lander back into the rule.
        let repair = "ActiveState=inactive\nUnitFileState=enabled\n";
        named(
            &unit("repair.timer", repair),
            "stop and disable repair.timer",
        );
        let active = "ActiveState=active\nUnitFileState=disabled\n";
        named(&unit("train.timer", active), "stop and disable train.timer");
        let script = |host: &Host| {
            let path = host.dir.path().join("land.sh");
            fs::write(&path, "").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        };
        named(&script, "takes no lease");
        named(&|host| host.script.set(0), "still runs");
        named(&|host| host.script.set(3), "whether /land.sh runs");
        for (answer, why) in [
            ("", "no whole answer"),
            ("[]", "no whole answer"),
            (
                r#"[{"name":"lander lease","level":"ok","detail":""}]"#,
                "no whole answer",
            ),
            (
                r#"[{"name":"lander lease","level":"ok","detail":""},
                    {"name":"lander recovery","level":"fail","detail":"unfinished work"}]"#,
                "lander recovery: unfinished work",
            ),
        ] {
            named(&|host| host.answer.set(answer), why);
        }
    }

    #[test]
    fn a_repair_by_install_landing_waits_for_v3s_window() {
        let host = host();
        let owner = owner(&host);
        let repos = ["O/one".to_owned(), "o/two".to_owned()];
        assert!(owner.withheld(&repos).unwrap().is_empty());
        let mut record = Record::new("o/one");
        let mut save = |change: &dyn Fn(&mut Record)| {
            change(&mut record);
            let text = serde_json::to_string(&record).unwrap();
            owner.note(&record_name("o/one"), &text).unwrap();
            owner.withheld(&repos).unwrap()
        };
        // A look that found something to do has changed nothing yet.
        assert!(save(&|r| r.uncertain = Some("m1".into())).is_empty());
        assert_eq!(save(&|r| r.intent = Some(Holder::None)), ["O/one"]);
        let window = |holder| crate::window::Window {
            holder,
            at: 1,
            main: "c1".into(),
        };
        let v2 = save(&|r| {
            r.intent = None;
            r.windows.push(window(Holder::V2));
        });
        assert_eq!(v2, ["O/one"]);
        assert!(save(&|r| r.windows.push(window(Holder::V3))).is_empty());
        // One that cannot be read says nothing of v3's window.
        owner.note(&record_name("o/one"), "{}").unwrap();
        let why = owner.withheld(&repos).unwrap_err().to_string();
        assert!(why.contains("cannot be read"), "{why}");
    }

    /// The host of `install landing` with a forge and both stacks, for whole runs.
    struct Whole {
        host: Shared,
        repo: String,
        seen: RefCell<Seen>,
        /// Who may push after each write, and how many administrators are left.
        writes: RefCell<Vec<Vec<String>>>,
        administrators: Cell<i32>,
        /// The answer to the next write is lost.
        lose: Cell<bool>,
    }

    impl System for Whole {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let line = cmd.line();
            let said = if line.ends_with(" install window-forge") {
                let Input::Secret(input) = &cmd.input else {
                    panic!("no request")
                };
                let request: Request = serde_json::from_slice(input).unwrap();
                assert_eq!(request.repo, self.repo);
                let mut seen = self.seen.borrow_mut();
                match request.step {
                    Step::Open => self.administrators.set(self.administrators.get() + 1),
                    Step::Close => self.administrators.set(self.administrators.get() - 1),
                    Step::Look => (),
                    Step::Write => {
                        let change = request.change.unwrap();
                        assert_eq!(change.seen, *seen);
                        for (key, value) in change.fields.as_object().unwrap() {
                            seen.rule[key] = value.clone();
                        }
                        let push = access::listed(&seen.rule, "push_whitelist_usernames");
                        self.writes.borrow_mut().push(push);
                        if self.lose.take() {
                            return Ok(Output::success(""));
                        }
                    }
                }
                serde_json::to_string(&*seen).unwrap()
            } else if line.contains(" install window-lander ") {
                let lander = Lander {
                    running: true,
                    ..Lander::default()
                };
                serde_json::to_string(&lander).unwrap()
            } else if line.contains(" doctor --landing-released ") {
                return Ok(Output::success(GOOD));
            } else {
                return self.host.run(cmd);
            };
            let said = serde_json::json!({"ok": true, "messages": [said]});
            Ok(Output::success(said.to_string()))
        }
    }

    impl Whole {
        /// v3 has the window, and v2 is off but listed.
        fn new() -> Self {
            let host = Shared::new();
            let plan = fs::read_to_string(host.file("plan.toml")).unwrap();
            let plan: toml::Table = toml::from_str(&plan).unwrap();
            let repo = plan["receiver"]["repositories"][0].as_str().unwrap();
            let name = repo.rsplit('/').next().unwrap();
            let v2 = format!("[github]\nrepos = [{name:?}]\n");
            fs::write(host.file("base/v2.toml"), v2).unwrap();
            let hooks = host.file(&format!("base/f/repos/{}.git/hooks", repo.to_lowercase()));
            fs::create_dir_all(hooks.join("pre-receive.d")).unwrap();
            for hook in ["reference-transaction", "pre-receive.d/receiver"] {
                fs::write(hooks.join(hook), "").unwrap();
            }
            let landing = host.file("plan.toml");
            let file = format!(
                "landing = {landing:?}\nrepository = {repo:?}\n[v2]\nprincipal = 'v2-bot'\n\
                 user = 'v2'\ncheck = ['v2']\nsettings = ['/v2.toml']\nrunners = []\n\
                 stopped = []\nscripts = []\n"
            );
            let path = host.file("window.toml");
            fs::write(&path, file).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            let seen = Seen {
                rule: serde_json::json!({
                    "enable_push": true, "enable_push_whitelist": true,
                    "push_whitelist_usernames": ["v3-lander"],
                    "enable_merge_whitelist": true, "merge_whitelist_usernames": [],
                    "apply_to_admins": true, "required_approvals": 1,
                }),
                main: "c1".into(),
                mark: None,
                may_write: true,
                statuses: BTreeMap::new(),
            };
            let whole = Self {
                repo: repo.into(),
                host,
                seen: RefCell::new(seen),
                writes: Default::default(),
                administrators: Default::default(),
                lose: Default::default(),
            };
            whole.follow(false);
            whole
        }

        /// The landing rules in force, as `install landing FILE --policy` leaves them.
        fn follow(&self, on: bool) {
            let rules = fs::read_to_string(self.host.file("landing.toml")).unwrap();
            let mut rules: toml::Table = toml::from_str(&rules).unwrap();
            let name = self.repo.rsplit('/').next().unwrap();
            let gate = rules["github"]["gate"][name].as_table_mut().unwrap();
            gate.insert("followed".into(), on.into());
            let dir = self.host.file("base/etc/hgl-v3");
            fs::create_dir_all(&dir).unwrap();
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
            let path = dir.join("landing.toml");
            fs::write(&path, toml::to_string(&rules).unwrap()).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        }

        /// One run: what it said, or its error after that.
        fn go(&self, to: Option<Holder>) -> std::result::Result<String, String> {
            let owner = Owner {
                sys: self,
                uid: unsafe { libc::geteuid() },
                base: self.host.file("base"),
                installer: self.host.file("installer"),
            };
            crate::MESSAGES.set(Some(vec![]));
            let done = owner.window(&self.host.file("window.toml"), to);
            let said = crate::MESSAGES.take().unwrap().join("\n");
            assert_eq!(self.administrators.get(), 0, "{said}");
            match done {
                Ok(()) => Ok(said),
                Err(e) => Err(format!("{said}\n{e:#}")),
            }
        }
    }

    #[test]
    fn whole_runs_hand_the_window_over_past_a_lost_answer() {
        let w = Whole::new();
        let said = w.go(Some(Holder::V2)).unwrap_err();
        assert!(said.contains("DO: v3's lander has nothing left"), "{said}");
        assert!(w.writes.borrow().is_empty());
        w.follow(true);
        w.lose.set(true);
        let said = w.go(Some(Holder::V2)).unwrap_err();
        assert!(said.contains("did not end well"), "{said}");
        assert_eq!(*w.writes.borrow(), [Vec::<String>::new()]);
        // The next run finds the first write done and goes on from there.
        let said = w.go(Some(Holder::V2)).unwrap();
        assert!(said.contains("v2 has the landing window"), "{said}");
        assert!(said.contains("v2 is still stopped there"), "{said}");
        assert_eq!(w.writes.take(), [vec![], vec!["v2-bot".to_owned()]]);
        assert_eq!(w.seen.borrow().rule["required_approvals"], 1);
        // A second run, and a look, write nothing.
        w.go(Some(Holder::V2)).unwrap();
        let said = w.go(None).unwrap();
        assert!(said.contains("now can land: neither"), "{said}");
        assert!(w.writes.borrow().is_empty());

        w.go(Some(Holder::V3)).unwrap();
        w.follow(false);
        let said = w.go(None).unwrap();
        assert!(said.contains("now can land: v3"), "{said}");
    }

    #[test]
    fn the_two_landers_are_two_users_and_nobody_is_kept_as_one() {
        let file = |keep: &str| File {
            landing: "/l".into(),
            repository: "o/one".into(),
            keep: vec![keep.into()],
            v2: v2(),
            v3: V3::default(),
        };
        file("owner").rules("v3-lander").unwrap();
        assert!(file("owner").rules("V2-bot").is_err());
        assert!(file("V3-Lander").rules("v3-lander").is_err());
    }
}
