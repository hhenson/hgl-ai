//! `install window FILE`: whose landing window a `main` has that v2 and v3 share, and the
//! change of it (hgl-ai#2674). It reads both stacks and the forge, and `crate::window`
//! judges. It stops and starts nothing: what an operator has to do is named, each time all
//! of it. Its one write is the protection of `main`, under the lock that every command of
//! root's here takes. `install landing` leaves the rule of a shared repository alone.
use super::{Plan as Landing, *};
use crate::{
    access::window::{Change, Request, Step, heard},
    window::{
        Ask, AskLanded, Halt, Holder, Landed, Lander, Look, Next, Record, Rules, Sender, Side,
        Words,
    },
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
    /// What the row `lander hub` of that check says for this installation: its key, its broker
    /// and its stores. Another hub can be empty and clean.
    hub: String,
    /// The forge's address in its settings, where that is another than v3's.
    api_base: Option<String>,
    /// Every copy of its settings from which something lands.
    settings: Vec<PathBuf>,
    /// What reads those, and may run on for other repositories.
    runners: Vec<Unit>,
    /// What lands in this repository alone or repairs its protection by a schedule.
    stopped: Vec<Unit>,
    /// Programs that land without a lease. Each stays where it is, with no right to it.
    scripts: Vec<PathBuf>,
    #[serde(default)]
    statuses: Vec<String>,
    #[serde(default)]
    status_writer: String,
    /// A commit that it has judged, on which that writer is seen.
    status_head: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct V3 {
    #[serde(default)]
    statuses: Vec<String>,
    #[serde(default)]
    status_writer: String,
    /// A commit that it has judged, on which that writer is seen.
    status_head: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Unit {
    unit: String,
    /// The login whose own manager has it. Absent: the system's.
    user: Option<String>,
    /// What a timer starts, where its manager does not say it, as for a masked one.
    starts: Option<String>,
}

/// What a manager says of a unit.
struct State {
    active: bool,
    file: String,
    /// Seconds since 1970.
    since: Option<i64>,
    /// What a timer starts.
    triggers: Vec<String>,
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
        // The check has to read one of the copies that this command reads.
        let mut words = file
            .v2
            .check
            .iter()
            .skip_while(|w| *w != "--config")
            .skip(1);
        ensure!(
            words
                .next()
                .is_some_and(|path| file.v2.settings.iter().any(|s| s == Path::new(path))),
            "v2.check needs --config with a file of v2.settings"
        );
        let units = file.v2.runners.iter().chain(&file.v2.stopped);
        for unit in units {
            ensure!(
                !unit.unit.is_empty() && unit.user.as_deref().is_none_or(account_ok),
                "invalid unit {:?}",
                unit.unit
            );
        }
        for (statuses, writer, head) in [
            (
                &file.v2.statuses,
                &file.v2.status_writer,
                &file.v2.status_head,
            ),
            (
                &file.v3.statuses,
                &file.v3.status_writer,
                &file.v3.status_head,
            ),
        ] {
            ensure!(
                statuses.is_empty() || !writer.is_empty() && head.is_some(),
                "statuses need their status_writer and status_head"
            );
            ensure!(
                head.as_deref().is_none_or(is_commit),
                "status_head is no full commit"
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
        let side =
            |principal: &str, statuses: &[String], writer: &str, head: &Option<String>| Side {
                principal: principal.into(),
                statuses: statuses.to_vec(),
                status_writer: writer.into(),
                status_head: head.clone(),
            };
        Ok(Rules {
            v2: side(
                both[0],
                &self.v2.statuses,
                &self.v2.status_writer,
                &self.v2.status_head,
            ),
            v3: side(
                both[1],
                &self.v3.statuses,
                &self.v3.status_writer,
                &self.v3.status_head,
            ),
            keep: self.keep.clone(),
        })
    }
}

fn is_commit(text: &str) -> bool {
    text.len() == 40
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Whether a Git address is that of `repo` on the forge that has one of these addresses.
fn on_forge(url: &str, bases: &[String], repo: &str) -> bool {
    let plain = |s: &str| s.trim_end_matches('/').to_lowercase();
    let url = plain(url);
    let url = url.strip_suffix(".git").unwrap_or(&url);
    bases
        .iter()
        .any(|base| *url == format!("{}/{}", plain(base), repo.to_lowercase()))
}

/// Whether v2's settings have `repo`, `owner/name`, on the forge at `api`: by the profile and
/// the owner that they give this repository, as v2 resolves them, and by where it pushes.
fn same_forge(settings: &toml::Table, repo: &str, api: &str, bases: &[String]) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    let forge = settings.get("forge");
    let own = forge.and_then(|f| f.get("repos")?.get(name));
    let id = own.and_then(|o| o.get("profile"));
    let id = id.or_else(|| forge.and_then(|f| f.get("default_profile")));
    let profile = id.and_then(|id| forge?.get("profiles")?.get(id.as_str()?));
    let word = |key: &str| profile.and_then(|p| p.get(key)?.as_str());
    let is = own.and_then(|o| o.get("owner")?.as_str());
    let Some(is) = is.or_else(|| word("owner")) else {
        return false;
    };
    let url = word("clone_url").unwrap_or_default();
    let url = url.replace("{owner}", is).replace("{repo}", name);
    access::same(is, owner)
        && word("api_base").is_some_and(|a| a.trim_end_matches('/') == api.trim_end_matches('/'))
        && on_forge(&url, bases, repo)
}

/// The record's file in [STATE]. No name on the forge has a `~`.
pub(super) fn record_name(repository: &str) -> String {
    format!(
        "window-{}.json",
        repository.to_lowercase().replace('/', "~")
    )
}

impl Owner<'_> {
    pub fn window(&self, file: &Path, words: Words) -> Result<()> {
        self.as_root()?;
        let file = File::read(file, self.uid)?;
        let plan = Landing::read(&file.landing, self.uid)?;
        ensure!(
            plan.receiver.shared.contains(&file.repository),
            "receiver.shared of {} does not name {}. Without that, install landing would let \
             v3's lander push there",
            file.landing.display(),
            file.repository
        );
        ensure!(
            words.reconciled.is_none_or(is_commit),
            "--reconciled needs a full commit"
        );
        let left = RefCell::new(None);
        let system = plan.limits.within(self.sys);
        let result = self.with(&system).turn(&file, &plan, words, &left);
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

    /// For `install landing`, which adds v3's lander to the rule of `main` beside whoever is
    /// there: the repositories where it may not. That is each that v2 can land in too, as the
    /// owner's file or a record of this command says.
    pub(super) fn withheld(&self, receiver: &super::Receiver) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for repo in &receiver.repositories {
            if receiver.shared.contains(repo) || self.record(repo)?.is_some() {
                out.push(repo.clone());
            }
        }
        Ok(out)
    }

    fn turn(
        &self,
        file: &File,
        plan: &Landing,
        words: Words,
        left: &RefCell<Option<String>>,
    ) -> Result<()> {
        let Words {
            to,
            reconciled,
            despite,
        } = words;
        // Root runs this. Who that is, sudo says.
        let who = std::env::var("SUDO_USER").unwrap_or_else(|_| "root".into());
        let limit = wait(&plan.step_wait)?;
        let rules = file.rules(&plan.receiver.lander)?;
        let repo = file.repository.as_str();
        let name = repo.rsplit('/').next().unwrap_or_default();
        let mut made = Made::default();
        let (_lock, _work, this) = self.begin(&mut made)?;
        let this = text(&this)?;
        let home = self.home(&plan.account)?;
        let v3 = || self.as_user(&plan.account, None, &home).arg(this);
        let profile = self.run(
            v3().args(["install", "profile"]),
            "reading the running v3 hub's settings",
        )?;
        let hub: Profile =
            toml::from_str(&profile).map_err(|_| anyhow::anyhow!("invalid hub profile"))?;
        ensure!(
            hub.account == plan.account,
            "the v3 hub belongs to another user"
        );
        let api = plan.word("forge", &["api_base"])?;
        let lander_url = plan.word("lander", &["forge", "url"])?;
        let installed =
            Path::new(LIBEXEC).join(format!("receiver-{}", &plan.receiver.sha256[..12]));
        let forge = self.forge(plan, hub.url(), installed, [false; 3], true)?;
        ensure!(
            forge.access.main == "main",
            "receiver.settings.main is {}, and both landers move main alone",
            forge.access.main
        );
        let mut bases = vec![access::site(api)?.to_owned()];
        bases.extend(crate::forge::root_url(&self.settings(&forge)?.0)?);
        ensure!(
            on_forge(&lander_url.replace("{repo}", name), &bases, repo),
            "v3's lander does not land in {repo} of this forge: its address is {lander_url}"
        );
        let guard = receiver::Request {
            repositories: vec![repo.into()],
            ..forge.request.clone()
        };
        let request = Request {
            step: Step::Look,
            door: forge.access.door.clone(),
            repo: repo.into(),
            main: forge.access.main.clone(),
            landers: vec![file.v2.principal.clone(), plan.receiver.lander.clone()],
            // A look does not know yet whose window it is.
            status_heads: match to {
                Some(Holder::V2) => vec![&file.v2.status_head],
                Some(Holder::V3) => vec![&file.v3.status_head],
                Some(Holder::None) => vec![],
                None => vec![&file.v2.status_head, &file.v3.status_head],
            }
            .into_iter()
            .flatten()
            .cloned()
            .collect(),
            change: None,
            earlier: None,
        };
        let send = |request: Request| -> Result<Vec<String>> {
            let pid = forge.pid.borrow();
            let git = self.as_user(&forge.user, Some(&pid), "/").arg(this);
            self.ask(
                git,
                &["window-forge"],
                serde_json::to_string(&request)?,
                limit,
            )
        };
        let ask_forge = |step: Step, change: Option<Change>| {
            send(Request {
                step,
                change,
                ..request.clone()
            })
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
        let sender = Sender {
            administrator: request.door.administrator.clone(),
            forge: format!("{} {}", request.door.config.display(), request.door.api),
        };
        if let Some(late) = &record.late {
            // Up to its end, also after its administrator is gone.
            ensure!(
                late.forge == sender.forge,
                "an earlier change of the rule was sent to another forge ({}), and nobody has \
                 its answer. Run this with the settings of that one",
                late.forge
            );
        }
        // Where an earlier run kept its token can have changed since. Its name has not.
        if let (Some(late), None) = (&record.late, record.fenced) {
            send(Request {
                step: Step::Retire,
                earlier: Some(late.administrator.clone()),
                ..request.clone()
            })?;
            record.fence(UtcClock.now().timestamp());
            self.note(&record_name(repo), &serde_json::to_string_pretty(&record)?)?;
        }
        for _ in 0..ROUNDS {
            self.go_on()?;
            // The stacks first: what they do after this shows in the forge's answer, and the
            // write is refused if that has changed by then.
            let v2 = self.v2(&file.v2, repo, (api, &bases), limit)?;
            let mut lander = self.v3(&plan.policy, |policy| {
                let ask = Ask {
                    repository: repo.into(),
                    api_base: api.into(),
                    lander_url: lander_url.into(),
                    hub: hub.url(),
                    policy,
                };
                self.ask(
                    v3(),
                    &["window-lander"],
                    serde_json::to_string(&ask)?,
                    limit,
                )
            });
            if let Some(after) = record.after() {
                let ask = AskLanded {
                    name: name.into(),
                    hub: hub.url(),
                    after,
                    within_ms: limit.as_millis().try_into()?,
                };
                let ask = serde_json::to_string(&ask)?;
                let said = self.ask(v3(), &["window-landed"], ask, limit);
                let said = said.and_then(|all| -> Result<Landed> {
                    let last = all.last().context("it says nothing")?;
                    Ok(serde_json::from_str(last)?)
                });
                match said {
                    Ok(landed) => {
                        (lander.read, lander.tail) = (Some(landed.read), Some(landed.tail));
                    }
                    // Only v3's return goes by it, and that waits without it.
                    Err(e) => report!("what v3's lander has stated is not read: {e:#}"),
                }
            }
            // As the forge's user, in the view of the files that its hooks have.
            let guarded = {
                let pid = forge.pid.borrow();
                let git = self.as_user(&forge.user, Some(&pid), "/").arg(this);
                let ask = serde_json::to_string(&guard)?;
                let said = self.ask(git, &["window-guard"], ask, limit);
                let said = said.and_then(|all| all.last().cloned().context("it says nothing"));
                said.map_err(|e| format!("{e:#}"))
            };
            let forge_since = self.started(&plan.receiver.service)?;
            let (rule, forge) = heard(&ask_forge(Step::Look, None)?);
            // The first read after a write whose run did not come to it. It is kept here,
            // also by a run without --to and whatever comes of the rest.
            if rule.is_some_and(|rule| record.read_back(&rule)) {
                self.note(&record_name(repo), &serde_json::to_string_pretty(&record)?)?;
            }
            let forge = forge?;
            let look = Look {
                forge: &forge,
                guard: guarded.as_deref().map_err(String::as_str),
                sender: &sender,
                forge_since,
                v2: &v2,
                v3: &lander,
                reconciled,
                despite: despite.map(|why| (who.as_str(), why)),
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
                let shown = |all: &[Holder]| match all {
                    [] => "neither stack".to_owned(),
                    all => all
                        .iter()
                        .map(Holder::to_string)
                        .collect::<Vec<_>>()
                        .join(" and "),
                };
                report!(
                    "{repo}: main is at {}. The right to move it: {}. Can land now: {}",
                    forge.main,
                    shown(&verdict.rights),
                    shown(&verdict.enabled)
                );
                // But what it saw of v3 can be gone by the next run.
                let kept = before.seen(&record);
                if kept != before {
                    self.note(&record_name(repo), &serde_json::to_string_pretty(&kept)?)?;
                }
                if verdict.rights.is_empty() {
                    report!("DO: give the window to a stack with --to v2 or --to v3");
                }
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
                    "the landing window of {repo} is not where it was asked to be. Do what is \
                     named above, then run the same command again"
                ),
                Next::Write(who) => {
                    self.go_on()?;
                    let fields = rules.fields(who);
                    let change = Change {
                        seen: forge,
                        fields: fields.clone(),
                    };
                    let said = ask_forge(Step::Write, Some(change));
                    let first = said.as_ref().ok().and_then(|s| s.first().cloned());
                    let first = first.unwrap_or_default();
                    let unsent = first.strip_prefix("unsent: ");
                    // Nothing of it can come later if it had an answer or was never sent. Else
                    // the next run says when it can no longer be sent.
                    if unsent.is_some() {
                        record.unsent();
                    } else if first == "answered" {
                        record.late = None;
                    }
                    let (rule, written) = match &said {
                        Ok(said) => heard(said),
                        Err(e) => (None, Err(anyhow::anyhow!("{e:#}"))),
                    };
                    if let Some(rule) = &rule {
                        record.read_back(rule);
                    }
                    self.note(&record_name(repo), &serde_json::to_string_pretty(&record)?)?;
                    if let Some(why) = unsent {
                        bail!("{why}. Run the same command again");
                    }
                    let written = written.with_context(|| {
                        format!(
                            "the change of the rule of main in {repo} did not end well. Both \
                             stacks are stopped there and have to stay so. Run the same command \
                             again: it says what to do first"
                        )
                    })?;
                    ensure!(
                        record.late.is_none(),
                        "the change of the rule of main in {repo} had no answer. Both stacks are \
                         stopped there and have to stay so. Run the same command again: it says \
                         what to do first"
                    );
                    ensure!(
                        crate::window::holds(&written.rule, &fields),
                        "the forge did not take the change of the rule of main in {repo}. It is \
                         as it was"
                    );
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

    /// When the process of a service started, in seconds since 1970.
    fn started(&self, service: &str) -> Result<i64> {
        let show = Cmd::new("systemctl").args(["show", "--timestamp=unix", "-p"]);
        let show = show.args(["ExecMainStartTimestamp", "--", service]);
        let shown = self.finish(show, "reading the forge's service")?;
        let at = shown_field(&shown, "ExecMainStartTimestamp");
        let at = at.strip_prefix('@').and_then(|s| s.parse().ok());
        at.with_context(|| format!("{service} does not say since when it runs"))
    }

    /// What of v2 can still land in `repo`. Another repository that it serves is no matter.
    fn v2(
        &self,
        v2: &V2,
        repo: &str,
        (api, bases): (&str, &[String]),
        limit: Duration,
    ) -> Result<Halt> {
        let name = repo.rsplit('/').next().unwrap_or_default();
        let api = v2.api_base.as_deref().unwrap_or(api);
        let plain = |s: &str| s.trim_end_matches('/').to_lowercase();
        let site = plain(access::site(api)?);
        ensure!(
            bases.iter().any(|base| plain(base) == site),
            "v2.api_base is {api}, which is no address of this forge"
        );
        let mut halt = Halt::default();
        let mut on = false;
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
            if !same_forge(&settings, repo, api, bases) {
                halt.unknown.push(format!(
                    "v2: whether {shown} means {repo} at {api}. Its forge profile says otherwise"
                ));
            }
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
                        on = true;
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
                Ok(state) => {
                    // With a mode on it lands, and with older settings nobody knows.
                    let old = state.since.is_none_or(|since| since <= newest);
                    halt.lands |= on || old;
                    if old {
                        halt.act.push(format!(
                            "v2: restart {}. It is not known to run with the settings as they \
                             are now",
                            unit.unit
                        ));
                    }
                }
            }
        }
        for unit in &v2.stopped {
            self.is_down(unit, &mut halt);
        }
        self.drained(&v2.scripts, &mut halt)?;
        // It refuses while a mode is on, and its list of asks alone proves nothing.
        if !on {
            let home = self.home(&v2.user)?;
            let cmd = self
                .as_user(&v2.user, None, &home)
                .args(v2.check.iter().cloned())
                .args(["--json", "doctor", "--landing-released", name])
                .time_limit(Some(limit));
            let out = self.sys.run(&cmd)?;
            released(&out.stdout, out.ok(), &v2.hub, &mut halt);
        }
        Ok(halt)
    }

    /// Down and kept so, by what its manager says and not by what it leaves out. What a timer
    /// has started has to be over too.
    fn is_down(&self, unit: &Unit, halt: &mut Halt) {
        let name = &unit.unit;
        let state = match self.unit(unit) {
            Ok(state) => state,
            Err(e) => return halt.unknown.push(format!("v2: {name}: {e:#}")),
        };
        let kept = ["disabled", "masked", "masked-runtime", "static"];
        if state.active || !kept.contains(&state.file.as_str()) {
            halt.lands |= state.active;
            halt.act.push(format!(
                "v2: stop and disable {name} (it is {}, {:?})",
                if state.active { "active" } else { "inactive" },
                state.file
            ));
        }
        let mut starts = state.triggers;
        starts.extend(unit.starts.clone());
        if name.ends_with(".timer") && starts.is_empty() {
            halt.unknown.push(format!(
                "v2: what {name} starts, so whether a run of it goes on. Name it with starts"
            ));
        }
        for started in starts {
            let started = Unit {
                unit: started,
                user: unit.user.clone(),
                starts: None,
            };
            match self.unit(&started) {
                Err(e) => halt
                    .unknown
                    .push(format!("v2: {}, which {name} starts: {e:#}", started.unit)),
                Ok(state) if state.active => {
                    halt.lands = true;
                    halt.act.push(format!(
                        "v2: {}, which {name} started, still runs. Let it end",
                        started.unit
                    ));
                }
                Ok(_) => (),
            }
        }
    }

    /// The programs that take no lease. Nobody but root can read or start one, and no process
    /// has one open or names it. A shell keeps its script open while it runs it, by whatever
    /// name it was started. So each has to be there, to be compared with what is open.
    fn drained(&self, scripts: &[PathBuf], halt: &mut Halt) -> Result<()> {
        let mut known = Vec::new();
        for script in scripts {
            let shown = script.display();
            match self.at(script).metadata() {
                Err(e) => halt.unknown.push(format!(
                    "v2: whether a run of {shown} goes on ({e}). Leave it where it is, with no \
                     right to it (chmod 0)"
                )),
                Ok(m) => {
                    if m.mode() & 0o777 != 0 {
                        halt.act.push(format!(
                            "v2: {shown} takes no lease, and a shell needs only to read it. \
                             Take every right to it away (chmod 0)"
                        ));
                    }
                    let name = script.file_name().context("a script has no name")?;
                    known.push((script, name.as_encoded_bytes(), (m.dev(), m.ino())));
                }
            }
        }
        if known.is_empty() {
            return Ok(());
        }
        // One that has ended meanwhile is gone.
        let gone = |e: &std::io::Error| {
            e.kind() == std::io::ErrorKind::NotFound || e.raw_os_error() == Some(libc::ESRCH)
        };
        let mut runs = BTreeSet::new();
        for entry in fs::read_dir(self.at(Path::new("/proc")))? {
            let entry = entry?;
            let pid = entry.file_name();
            if !pid.as_encoded_bytes().iter().all(u8::is_ascii_digit) {
                continue;
            }
            let line = match fs::read(entry.path().join("cmdline")) {
                Err(e) if gone(&e) => continue,
                line => line.context("cannot see what runs on this host")?,
            };
            let fds = match fs::read_dir(entry.path().join("fd")) {
                Err(e) if gone(&e) => continue,
                fds => fds.context("cannot see what the processes have open")?,
            };
            let mut open = Vec::new();
            let mut unseen = None;
            for fd in fds {
                // One that was closed meanwhile is gone. Any other could be the script.
                match fd.and_then(|fd| fs::metadata(fd.path())) {
                    Ok(m) => open.push((m.dev(), m.ino())),
                    Err(e) if gone(&e) => (),
                    Err(e) => unseen = Some(e),
                }
            }
            if let Some(e) = unseen {
                halt.unknown.push(format!(
                    "v2: what process {} has open: {e}",
                    pid.to_string_lossy()
                ));
            }
            for (script, name, is) in &known {
                let named = line.windows(name.len()).any(|w| w == *name);
                if named || open.contains(is) {
                    runs.insert(script.display().to_string());
                }
            }
        }
        for script in runs {
            halt.lands = true;
            halt.act.push(format!(
                "v2: a process names {script} or has it open. Let it end"
            ));
        }
        Ok(())
    }

    fn unit(&self, unit: &Unit) -> Result<State> {
        let mut cmd = Cmd::new("systemctl");
        if let Some(user) = &unit.user {
            cmd = cmd.args(["--user", "--machine", &format!("{user}@.host")]);
        }
        let fields = "LoadState,ActiveState,UnitFileState,ActiveEnterTimestamp,Triggers";
        let cmd = cmd
            .args(["show", "--timestamp=unix", "-p", fields, "--"])
            .arg(&unit.unit);
        let shown = self.finish(cmd, "reading the service")?;
        let field = |name: &str| shown_field(&shown, name);
        let (load, active) = (field("LoadState"), field("ActiveState"));
        // A name that is wrong would else pass for one that is stopped.
        ensure!(
            ["loaded", "masked"].contains(&load.as_str()) && !active.is_empty(),
            "its manager does not know it (LoadState {load:?})"
        );
        Ok(State {
            active: !matches!(active.as_str(), "inactive" | "failed"),
            file: field("UnitFileState"),
            since: field("ActiveEnterTimestamp")
                .strip_prefix('@')
                .and_then(|s| s.parse().ok()),
            triggers: field("Triggers")
                .split_whitespace()
                .map(str::to_owned)
                .collect(),
        })
    }

    /// What v3's lander shows. Root gives it the landing rules in force by their digest, so
    /// that a file which v3 has not pinned says nothing.
    fn v3(&self, policy: &Path, ask: impl Fn(Policy) -> Result<Vec<String>>) -> Lander {
        let shown = || -> Result<Lander> {
            ensure!(
                self.unfinished()?.is_none(),
                "a replacement of the landing rules has not ended"
            );
            let rules = self.there(policy)?.context("there are no landing rules")?;
            let said = ask(Policy {
                path: policy.into(),
                sha256: digest(&rules),
            })?;
            let last = said.last().context("it says nothing")?;
            Ok(serde_json::from_str(last)?)
        };
        shown().unwrap_or_else(|e| Lander {
            unknown: vec![format!("v3's lander: {e:#}")],
            ..Lander::default()
        })
    }
}

/// The answer of v2's `doctor --landing-released`: no lease, nothing to recover, and the hub
/// that is meant. Each of the three has to be there and good.
fn released(answer: &str, ok: bool, hub: &str, halt: &mut Halt) {
    let rows: Vec<Value> = serde_json::from_str(answer).unwrap_or_default();
    let mut bad = false;
    for row in rows.iter().filter(|r| r["level"] != "ok") {
        bad = true;
        halt.act.push(format!(
            "v2: {}: {}",
            row["name"].as_str().unwrap_or("its check"),
            row["detail"].as_str().unwrap_or("failed")
        ));
    }
    let detail = |name: &str| {
        let mut own = rows.iter().filter(|r| r["name"] == name);
        own.next().and_then(|r| r["detail"].as_str())
    };
    if bad {
        return;
    }
    let whole = ok && detail("lander lease").is_some() && detail("lander recovery").is_some();
    match detail("lander hub") {
        Some(is) if whole && is == hub => (),
        Some(is) if whole => halt.unknown.push(format!(
            "v2: its check read another hub than v2.hub names. It says: {is}"
        )),
        _ => halt
            .unknown
            .push("v2: its check --landing-released gave no whole answer".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::Host as Shared;
    use super::*;
    use crate::access::window::Seen;
    use crate::sys::{Input, Output};
    use hgl_ai_kit::testing::hub_process::OwnedDir;

    const GOOD: &str = r#"[{"name":"lander lease","level":"ok","detail":"absent"},
        {"name":"lander recovery","level":"ok","detail":"nothing"},
        {"name":"lander hub","level":"ok","detail":"HUB-1"}]"#;
    const API: &str = "http://127.0.0.1:3/api/v1";

    /// v2's host: what its units show, and what its check answers.
    struct Host {
        dir: OwnedDir,
        units: RefCell<BTreeMap<&'static str, &'static str>>,
        answer: Cell<&'static str>,
        checked: Cell<u32>,
    }

    impl System for Host {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let line = cmd.line();
            Ok(match cmd.program.as_str() {
                "getent" => Output::success("v2:x:8:8::/srv/v2:/bin/sh\n"),
                "systemctl" => {
                    let unit = cmd.args.last().unwrap().as_str();
                    assert_eq!(
                        line.contains("--machine ctl@.host"),
                        unit.starts_with("train.")
                    );
                    Output::success(self.units.borrow()[unit])
                }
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

    /// As v2's settings have a forge, for the owner `o`.
    const FORGE: &str = "[forge]\ndefault_profile = 'f'\n[forge.profiles.f]\nowner = 'O'\n\
                         api_base = 'http://127.0.0.1:3/api/v1/'\n\
                         clone_url = 'http://127.0.0.1:3/{owner}/{repo}.git'\n";
    const OFF: &str = "[github]\nrepos = ['one', 'two']\n[github.gate.one]\ntrain = false\n\
                       [github.gate.two]\nlander_serves = true\n";

    const DOWN: &str = "LoadState=loaded\nActiveState=inactive\nUnitFileState=static\n";

    fn host() -> Host {
        let host = Host {
            dir: OwnedDir::new("window").unwrap(),
            units: RefCell::new(
                [
                    // It started long after the settings were written.
                    ("lander.service", "LoadState=loaded\nActiveState=active\nUnitFileState=enabled\nActiveEnterTimestamp=@99999999999\n"),
                    ("train.timer", "LoadState=loaded\nActiveState=inactive\nUnitFileState=disabled\nTriggers=train.service\n"),
                    ("train.service", DOWN),
                    ("repair.timer", "LoadState=loaded\nActiveState=inactive\nUnitFileState=disabled\nTriggers=repair.service\n"),
                    ("repair.service", DOWN),
                ]
                .into(),
            ),
            answer: Cell::new(GOOD),
            checked: Cell::new(0),
        };
        // Whatever the umask is, only root can change its files.
        fs::set_permissions(host.dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(host.dir.path().join("v2.toml"), OFF.to_owned() + FORGE).unwrap();
        // Its script is there, with no right to it, and one process runs.
        let script = host.dir.path().join("land.sh");
        fs::write(&script, "").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o000)).unwrap();
        fs::create_dir_all(host.dir.path().join("proc/7/fd")).unwrap();
        fs::create_dir_all(host.dir.path().join("proc/sys")).unwrap();
        fs::write(host.dir.path().join("proc/7/cmdline"), "sh\0other.sh\0").unwrap();
        host
    }

    fn v2() -> V2 {
        toml::from_str(
            "principal = 'v2-bot'\nuser = 'v2'\ncheck = ['v2', '--config', '/v2.toml']\n\
             hub = 'HUB-1'\nsettings = ['/v2.toml']\nrunners = [{ unit = 'lander.service' }]\n\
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
        let bases = ["http://127.0.0.1:3".to_owned()];
        owner(host)
            .v2(&v2(), "o/one", (API, &bases), limit)
            .unwrap()
    }

    #[test]
    fn v2_is_stopped_for_one_repository_while_it_serves_another() {
        let host = host();
        let found = halt(&host);
        assert!(
            !found.lands && found.act.is_empty() && found.unknown.is_empty(),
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
            move |host: &Host| {
                fs::write(host.dir.path().join("v2.toml"), text.clone() + FORGE).unwrap()
            }
        };
        let unit = |name: &'static str, shown: &'static str| {
            move |host: &Host| _ = host.units.borrow_mut().insert(name, shown)
        };
        let on = settings(OFF.replace("train = false", "train = true"));
        assert!(named(&on, "switch train of one off").lands);
        // Its own check refuses what is not listed, so the list may not lose it.
        let gone = settings(OFF.replace("'one', ", ""));
        named(&gone, "does not list one");
        named(&settings("[".into()), "cannot read");
        // The same name at another owner or forge.
        for (from, to) in [
            ("owner = 'O'", "owner = 'x'"),
            ("/api/v1/", "/other/api/v1/"),
            (":3/{owner}", ":4/{owner}"),
            // What v2 has for this repository alone goes before its profile.
            (
                "[forge.profiles.f]",
                "[forge.repos.one]\nowner = 'x'\n[forge.profiles.f]",
            ),
        ] {
            let other = |host: &Host| {
                let text = OFF.to_owned() + &FORGE.replace(from, to);
                fs::write(host.dir.path().join("v2.toml"), text).unwrap();
            };
            named(&other, "means o/one at");
        }
        let lander = |rest: &str| -> &'static str {
            format!("LoadState=loaded\nActiveState=active\nUnitFileState=enabled\n{rest}").leak()
        };
        let old = lander("ActiveEnterTimestamp=@5\n");
        assert!(named(&unit("lander.service", old), "restart lander.service").lands);
        named(
            &unit("lander.service", lander("")),
            "restart lander.service",
        );
        named(&unit("lander.service", ""), "does not know it");
        // The repair by a schedule would put v2's lander back into the rule.
        for (name, shown, why) in [
            (
                "repair.timer",
                "LoadState=loaded\nActiveState=inactive\nUnitFileState=enabled\n",
                "stop and disable repair.timer",
            ),
            (
                "repair.timer",
                "LoadState=loaded\nActiveState=inactive\nUnitFileState=\n",
                "stop and disable repair.timer",
            ),
            (
                "repair.timer",
                "LoadState=not-found\nActiveState=inactive\nUnitFileState=\n",
                "does not know it",
            ),
            (
                "train.timer",
                "LoadState=loaded\nActiveState=active\nUnitFileState=disabled\n",
                "stop and disable train.timer",
            ),
            (
                "repair.timer",
                "LoadState=masked\nActiveState=inactive\nUnitFileState=masked\n",
                "what repair.timer starts",
            ),
            // The timer is off, and what it has started goes on.
            (
                "repair.service",
                "LoadState=loaded\nActiveState=activating\nUnitFileState=static\n",
                "which repair.timer started, still runs",
            ),
            ("train.service", "", "which train.timer starts"),
        ] {
            named(&unit(name, shown), why);
        }
        let at = |host: &Host, name: &str| host.dir.path().join(name);
        // A shell needs no right to execute it.
        for mode in [0o644, 0o755, 0o400] {
            let open = |host: &Host| {
                let mode = fs::Permissions::from_mode(mode);
                fs::set_permissions(at(host, "land.sh"), mode).unwrap();
            };
            named(&open, "a shell needs only to read it");
        }
        named(
            &|host| fs::remove_file(at(host, "land.sh")).unwrap(),
            "whether a run of /land.sh goes on",
        );
        named(
            &|host| fs::write(at(host, "proc/7/cmdline"), "sh\0./land.sh\0").unwrap(),
            "a process names /land.sh",
        );
        // Started by another name, it is still the file that the shell has open.
        let alias = |host: &Host| {
            std::os::unix::fs::symlink(at(host, "land.sh"), at(host, "proc/7/fd/255")).unwrap();
        };
        assert!(named(&alias, "or has it open").lands);
        // A descriptor that cannot be looked at is not known to be another file.
        let hidden = |host: &Host| {
            let fd = at(host, "proc/7/fd/3");
            std::os::unix::fs::symlink(&fd, &fd).unwrap();
        };
        named(&hidden, "what process 7 has open");
        // One that was closed meanwhile is.
        let closed = host();
        std::os::unix::fs::symlink("/none/such", at(&closed, "proc/7/fd/4")).unwrap();
        assert!(halt(&closed).unknown.is_empty());
        // Another forge's API is none of this one, also where FILE says it.
        let mut other = v2();
        other.api_base = Some("http://127.0.0.1:4/api/v1".into());
        let bases = ["http://127.0.0.1:3".to_owned()];
        let limit = Duration::from_secs(9);
        let found = owner(&closed).v2(&other, "o/one", (API, &bases), limit);
        assert!(
            found
                .unwrap_err()
                .to_string()
                .contains("no address of this forge")
        );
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
            // A clean answer of another installation's hub.
            (
                r#"[{"name":"lander lease","level":"ok","detail":""},
                    {"name":"lander recovery","level":"ok","detail":""},
                    {"name":"lander hub","level":"ok","detail":"HUB-2"}]"#,
                "It says: HUB-2",
            ),
        ] {
            named(&|host| host.answer.set(answer), why);
        }
    }

    #[test]
    fn install_landing_leaves_every_shared_rule_alone() {
        let host = host();
        let owner = owner(&host);
        let receiver = |shared: &str| -> crate::owner::Receiver {
            toml::from_str(&format!(
                "path = '/r'\nsha256 = 's'\nlander = 'v3-lander'\n\
                 repositories = ['O/one', 'o/two']\nshared = [{shared}]\n"
            ))
            .unwrap()
        };
        assert!(owner.withheld(&receiver("")).unwrap().is_empty());
        assert_eq!(owner.withheld(&receiver("'o/two'")).unwrap(), ["o/two"]);
        // A record says it too, whoever has the window.
        let text = serde_json::to_string(&Record::new("o/one")).unwrap();
        owner.note(&record_name("o/one"), &text).unwrap();
        assert_eq!(owner.withheld(&receiver("")).unwrap(), ["O/one"]);
        owner.note(&record_name("o/one"), "{}").unwrap();
        let why = owner.withheld(&receiver("")).unwrap_err().to_string();
        assert!(why.contains("cannot be read"), "{why}");
    }

    fn landed(place: u64, tail: u64, stated: Option<&str>) -> Landed {
        let read = crate::window::Checkpoint {
            made: "s".into(),
            place,
            stated: stated.map(str::to_owned),
        };
        Landed { read, tail }
    }

    #[derive(Clone, Copy, Default, PartialEq)]
    enum Lost {
        #[default]
        Nothing,
        /// The write is done, and its answer is lost.
        Answer,
        /// Nothing shows that the forge has the write.
        Request,
        /// The write is done and answered, and the read after it ends badly past the rule.
        Rest,
        /// The next look does so.
        Look,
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
        lose: Cell<Lost>,
        lander: RefCell<Lander>,
        retired: Cell<u32>,
        /// What v3's lander has stated, or no answer in time, and from where it was asked.
        landed: RefCell<Option<Landed>>,
        asked: RefCell<Vec<u64>>,
        /// The start of the forge's service.
        started: Cell<i64>,
        /// What the check of the receiver finds, as the forge's user.
        unguarded: Cell<Option<&'static str>>,
        despite: Cell<Option<&'static str>>,
    }

    const C1: &str = "c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1";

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
                    Step::Retire => {
                        assert!(request.earlier.unwrap().starts_with(access::TEMPORARY));
                        self.retired.set(self.retired.get() + 1);
                    }
                    Step::Write => {
                        let change = request.change.unwrap();
                        assert_eq!(change.seen, *seen);
                        if self.lose.get() == Lost::Request {
                            return Ok(Output::success(""));
                        }
                        for (key, value) in change.fields.as_object().unwrap() {
                            seen.rule[key] = value.clone();
                        }
                        let push = access::listed(&seen.rule, "push_whitelist_usernames");
                        self.writes.borrow_mut().push(push);
                        if self.lose.get() == Lost::Answer {
                            self.lose.take();
                            return Ok(Output::success(""));
                        }
                    }
                }
                let writes = request.step == Step::Write;
                let bad = match request.step {
                    Step::Look => self.lose.get() == Lost::Look,
                    _ => writes && self.lose.get() == Lost::Rest,
                };
                let mut said = vec![format!("rule: {}", seen.rule)];
                if bad {
                    self.lose.take();
                    said.push("failed: v3's mark moves right now".into());
                } else {
                    said.push(serde_json::to_string(&*seen).unwrap());
                }
                if writes {
                    said.insert(0, "answered".into());
                }
                let said = serde_json::json!({"ok": true, "messages": said});
                return Ok(Output::success(said.to_string()));
            } else if line.ends_with(" install window-guard") {
                assert!(line.starts_with("nsenter --target "), "{line}");
                let Input::Secret(input) = &cmd.input else {
                    panic!("no request")
                };
                let request: receiver::Request = serde_json::from_slice(input).unwrap();
                assert_eq!(request.repositories, std::slice::from_ref(&self.repo));
                assert!(request.program.starts_with(LIBEXEC) && !request.url.is_empty());
                if let Some(why) = self.unguarded.get() {
                    let said = serde_json::json!({"ok": false, "error": why});
                    return Ok(Output::success(said.to_string()));
                }
                "r1".into()
            } else if line.contains(" -p ExecMainStartTimestamp ") {
                let at = format!("ExecMainStartTimestamp=@{}\n", self.started.get());
                return Ok(Output::success(at));
            } else if line.ends_with(" install window-lander") {
                let Input::Secret(input) = &cmd.input else {
                    panic!("no request")
                };
                let ask: Ask = serde_json::from_slice(input).unwrap();
                let rules = fs::read(self.host.file("base/etc/hgl-v3/landing.toml")).unwrap();
                assert_eq!(ask.policy.sha256, digest(&rules));
                assert_eq!((&ask.repository, ask.api_base.as_str()), (&self.repo, API));
                serde_json::to_string(&*self.lander.borrow()).unwrap()
            } else if line.ends_with(" install window-landed") {
                let Input::Secret(input) = &cmd.input else {
                    panic!("no request")
                };
                let ask: AskLanded = serde_json::from_slice(input).unwrap();
                let (own, _) = cmd.limits();
                assert_eq!(own, Some(Duration::from_millis(ask.within_ms)));
                self.asked.borrow_mut().push(ask.after.place);
                let Some(landed) = self.landed.borrow().clone() else {
                    return Ok(Output::expired());
                };
                serde_json::to_string(&landed).unwrap()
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
            let v2 = format!("[github]\nrepos = [{name:?}]\n{FORGE}");
            fs::write(host.file("base/v2.toml"), v2).unwrap();
            host.plan(|plan| {
                let receiver = plan["receiver"].as_table_mut().unwrap();
                let shared = receiver["repositories"].clone();
                receiver.insert("shared".into(), shared);
                let forge = plan["program"]["lander"]["settings"]["forge"].as_table_mut();
                let url = "http://127.0.0.1:3/o/{repo}.git".to_owned();
                forge.unwrap().insert("url".into(), url.into());
            });
            let landing = host.file("plan.toml");
            let file = format!(
                "landing = {landing:?}\nrepository = {repo:?}\n[v2]\nprincipal = 'v2-bot'\n\
                 user = 'v2'\ncheck = ['v2', '--config', '/v2.toml']\nhub = 'HUB-1'\n\
                 settings = ['/v2.toml']\nrunners = []\n\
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
                main: C1.into(),
                mark: Some(crate::access::window::Mark {
                    at: "m1".into(),
                    receiver: "r1".into(),
                    lands: false,
                }),
                may_write: vec!["v2-bot".into(), "v3-lander".into()],
                statuses: BTreeMap::new(),
            };
            let whole = Self {
                repo: repo.into(),
                host,
                seen: RefCell::new(seen),
                writes: Default::default(),
                administrators: Default::default(),
                lose: Default::default(),
                unguarded: Default::default(),
                despite: Default::default(),
                retired: Default::default(),
                landed: RefCell::new(Some(landed(4, 4, None))),
                asked: Default::default(),
                started: Default::default(),
                lander: RefCell::new(Lander {
                    running: true,
                    asks: Some(0),
                    tail: Some(4),
                    ..Lander::default()
                }),
            };
            whole.follow(false);
            whole
        }

        /// The landing rules in force, as `install landing FILE --policy` leaves them.
        fn follow(&self, on: bool) {
            self.lander.borrow_mut().followed = on;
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
        fn go(
            &self,
            to: Option<Holder>,
            main: Option<&str>,
        ) -> std::result::Result<String, String> {
            let owner = Owner {
                sys: self,
                uid: unsafe { libc::geteuid() },
                base: self.host.file("base"),
                installer: self.host.file("installer"),
            };
            crate::MESSAGES.set(Some(vec![]));
            let done = {
                let words = Words {
                    to,
                    reconciled: main,
                    despite: self.despite.get(),
                };
                owner.window(&self.host.file("window.toml"), words)
            };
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
        let (v2, v3) = (Some(Holder::V2), Some(Holder::V3));
        let said = w.go(None, None).unwrap();
        assert!(
            said.contains("The right to move it: v3. Can land now: v3"),
            "{said}"
        );
        let said = w.go(v2, Some(C1)).unwrap_err();
        assert!(said.contains("DO: set `followed = true`"), "{said}");
        w.follow(true);
        // Followed and quiet is no recovery result. None is stated yet, so v3 keeps its right.
        let said = w.go(v2, Some(C1)).unwrap_err();
        assert!(said.contains("NOT KNOWN: whether a push of v3's"), "{said}");
        w.lander.borrow_mut().recovery = Some(crate::window::Recovery {
            receiver: "r1".into(),
            mark: "m1".into(),
        });
        w.unguarded.set(Some("the hook is another"));
        let said = w.go(v2, Some(C1)).unwrap_err();
        assert!(said.contains("the hook is another"), "{said}");
        w.unguarded.set(None);
        assert!(w.writes.borrow().is_empty());

        // One that may still come holds every further write back, until the forge is new.
        w.lose.set(Lost::Request);
        w.go(v2, Some(C1)).unwrap_err();
        w.lose.set(Lost::Nothing);
        let said = w.go(v2, Some(C1)).unwrap_err();
        assert!(said.contains("Restart the forge's service"), "{said}");
        assert_eq!(w.retired.get(), 1);
        assert!(w.writes.borrow().is_empty());
        w.started.set(i64::from(u32::MAX) * 9);

        w.lose.set(Lost::Answer);
        let said = w.go(v2, Some(C1)).unwrap_err();
        assert!(said.contains("did not end well"), "{said}");
        assert_eq!(*w.writes.borrow(), [Vec::<String>::new()]);
        // Nobody read the rule after that write, so the record has only what was before it.
        let writes = || {
            let path = w
                .host
                .file(&format!("base{STATE}/{}", record_name(&w.repo)));
            let kept: Record = serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap();
            let push = |l: &crate::window::Lists| l.push.join(" ");
            let all = kept.writes.iter();
            all.map(|w| (push(&w.before), w.after.as_ref().map(push)))
                .collect::<Vec<_>>()
        };
        let one = ("v3-lander".to_owned(), None);
        assert_eq!(writes().last(), Some(&one));
        // The next run finds the first write done. It needs v2 to know this main.
        let said = w.go(v2, None).unwrap_err();
        assert!(said.contains("--reconciled c1c1"), "{said}");
        let said = w.go(v2, Some(C1)).unwrap();
        assert!(said.contains("v2 has the landing window"), "{said}");
        assert!(said.contains("v2 is still stopped there"), "{said}");
        assert_eq!(w.writes.take(), [vec![], vec!["v2-bot".to_owned()]]);
        let all = writes();
        let two = [
            ("v3-lander".to_owned(), Some(String::new())),
            (String::new(), Some("v2-bot".to_owned())),
        ];
        assert_eq!(all[all.len() - 2..], two);
        assert_eq!(w.seen.borrow().rule["required_approvals"], 1);
        // A second run, and a look, write nothing.
        w.go(v2, None).unwrap();
        let said = w.go(None, None).unwrap();
        assert!(
            said.contains("The right to move it: v2. Can land now: neither stack"),
            "{said}"
        );
        assert!(w.writes.borrow().is_empty());

        // v3 left this main itself. Its checks have to be known to be fresh all the same.
        let said = w.go(v3, None).unwrap_err();
        assert!(said.contains("--reconciled c1c1"), "{said}");
        w.go(v3, Some(C1)).unwrap();
        w.follow(false);
        let said = w.go(None, None).unwrap();
        assert!(said.contains("Can land now: v3"), "{said}");
        w.seen.borrow_mut().rule["push_whitelist_usernames"] =
            serde_json::json!(["v2-bot", "v3-lander"]);
        let said = w.go(None, None).unwrap_err();
        assert!(said.contains("BOTH v2 AND v3 HAVE THE RIGHT"), "{said}");
        assert!(said.contains("The right to move it: v2 and v3."), "{said}");
    }

    #[test]
    fn a_whole_run_by_the_operators_word_is_recorded_and_says_what_it_does_not_prove() {
        let w = Whole::new();
        let v2 = Some(Holder::V2);
        w.follow(true);
        let said = w.go(v2, Some(C1)).unwrap_err();
        assert!(said.contains("--despite REASON"), "{said}");
        let record = w
            .host
            .file(&format!("base{STATE}/{}", record_name(&w.repo)));
        assert!(!fs::read_to_string(&record).is_ok_and(|t| t.contains("urgent")));
        w.despite.set(Some("an urgent fix of v2"));
        w.lander.borrow_mut().trouble = Some("no new mark".into());
        let said = w.go(v2, Some(C1)).unwrap_err();
        assert!(said.contains("v3's lander reports: no new mark"), "{said}");
        assert!(w.writes.borrow().is_empty());
        w.lander.borrow_mut().trouble = None;
        let said = w.go(v2, Some(C1)).unwrap();
        assert!(said.contains("NOT PROVEN: that no push"), "{said}");
        assert!(said.contains("v2 has the landing window"), "{said}");
        let kept: Record = serde_json::from_str(&fs::read_to_string(&record).unwrap()).unwrap();
        let [word] = &kept.despite[..] else {
            panic!("{:?}", kept.despite)
        };
        assert_eq!(word.why, "an urgent fix of v2");
        assert!(!word.who.is_empty() && word.at > 0);
        assert_eq!((word.to, word.mark.as_str()), (Holder::V2, "m1"));
    }

    /// Whatever comes of the run that reads it, and also where that run is a look.
    #[test]
    fn the_first_read_after_a_write_is_the_one_that_is_kept() {
        for (lost, look) in [
            (Lost::Answer, Lost::Nothing),
            (Lost::Answer, Lost::Look),
            (Lost::Rest, Lost::Nothing),
        ] {
            let w = Whole::new();
            w.follow(true);
            w.lander.borrow_mut().recovery = Some(crate::window::Recovery {
                receiver: "r1".into(),
                mark: "m1".into(),
            });
            let last = || {
                let path = w
                    .host
                    .file(&format!("base{STATE}/{}", record_name(&w.repo)));
                let text = fs::read_to_string(path).unwrap();
                let mut kept: Record = serde_json::from_str(&text).unwrap();
                let write = kept.writes.pop().unwrap();
                (write.after.map(|l| l.push), kept.late.is_some())
            };
            w.lose.set(lost);
            let said = w.go(Some(Holder::V2), Some(C1)).unwrap_err();
            assert!(said.contains("did not end well"), "{said}");
            assert_eq!(w.writes.borrow().len(), 1);
            let answered = lost == Lost::Rest;
            assert_eq!(last(), (answered.then(Vec::new), !answered));
            w.lose.set(look);
            let said = w.go(None, None);
            if look == Lost::Look {
                assert!(said.unwrap_err().contains("mark moves right now"));
            }
            assert_eq!(last().0, Some(vec![]));
            // Then a person changes the lists, and the next run finds that.
            w.seen.borrow_mut().rule["push_whitelist_usernames"] = serde_json::json!(["owner"]);
            w.go(Some(Holder::V2), None).unwrap_err();
            assert_eq!(w.writes.borrow().len(), 1);
            assert_eq!(last().0, Some(vec![]));
        }
    }

    #[test]
    fn a_look_keeps_what_it_saw_of_v3() {
        let w = Whole::new();
        w.go(None, None).unwrap();
        let lists = |push: &[&str]| {
            w.seen.borrow_mut().rule["push_whitelist_usernames"] = serde_json::json!(push);
        };
        let kept = || {
            w.host
                .file(&format!("base{STATE}/{}", record_name(&w.repo)))
        };
        // Both have the right for a moment, and only a look is there to see it.
        lists(&["v2-bot", "v3-lander"]);
        w.go(None, None).unwrap_err();
        lists(&["v3-lander"]);
        let text = fs::read_to_string(kept()).unwrap();
        let kept: Record = serde_json::from_str(&text).unwrap();
        assert!(kept.doubt && kept.owes && kept.windows.is_empty() && kept.late.is_none());
    }

    /// Also where a run in between gets no answer in its time.
    #[test]
    fn what_a_run_has_read_is_where_the_next_one_goes_on() {
        let w = Whole::new();
        let path = w
            .host
            .file(&format!("base{STATE}/{}", record_name(&w.repo)));
        let mut record = Record::new(&w.repo);
        record.doubt = true;
        record.windows.push(crate::window::Window {
            holder: Holder::V3,
            at: 1,
            main: C1.into(),
        });
        fs::write(&path, serde_json::to_string(&record).unwrap()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let place = || {
            let text = fs::read_to_string(&path).unwrap();
            serde_json::from_str::<Record>(&text).unwrap().read.place
        };
        w.follow(true);
        let v3 = Some(Holder::V3);
        w.landed.replace(Some(landed(3, 9, None)));
        let said = w.go(v3, Some(C1)).unwrap_err();
        assert!(said.contains("read up to 3 of 9"), "{said}");
        assert_eq!(place(), 3);
        w.landed.replace(None);
        let said = w.go(v3, Some(C1)).unwrap_err();
        assert!(said.contains("took more than"), "{said}");
        assert!(said.contains("it is not read. Run this again"), "{said}");
        assert_eq!(place(), 3);
        w.landed.replace(Some(landed(9, 9, Some(C1))));
        w.go(v3, Some(C1)).unwrap();
        assert_eq!((place(), &*w.asked.borrow()), (9, &vec![0, 3, 3]));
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
