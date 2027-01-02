//! The forge's half of `install landing`: the receiver's key, settings and
//! Git hooks (#3248, #3255). It runs as the forge's own user, in the forge
//! service's view of the files. The receiver itself is part of units/forge.
use crate::{
    client::digest,
    files,
    limits::Limits,
    managed::Managed,
    refusal::Found,
    sys::{Cmd, System},
};
use anyhow::{Context, Result, bail, ensure};
use hgl_ai_kit::{
    Hub, UtcClock,
    hub::{cred::Credential, nats::NatsHub, new_id},
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
};

pub const NAME: &str = "receiver";
/// The first lines of a hook that this command wrote. It replaces no other.
const MARK: &str = "#!/bin/sh\n# Written by hgl-ai install landing.";
const HOOKS: [(&str, &str); 2] = [
    // The question and an early answer first, the transaction last.
    ("pre-receive.d/receiver", "pre-receive"),
    ("reference-transaction", "\"$1\""),
];

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub program: PathBuf,
    pub sha256: String,
    /// The forge's repository root and its SQLite database.
    pub root: PathBuf,
    pub database: PathBuf,
    pub state: PathBuf,
    /// `owner/name` of each repository to protect.
    pub repositories: Vec<String>,
    pub lander: String,
    /// The v3 workers' own, whose pushes to main nothing may allow.
    pub worker: String,
    pub url: String,
    pub landing: PathBuf,
    /// Further `[receiver]` settings, such as its waits.
    pub settings: toml::Table,
    /// The receiver's key. Without it nothing is changed.
    pub credential: Option<String>,
    /// Take the hooks off instead.
    pub undo: bool,
    #[serde(default)]
    pub limits: Limits,
    /// The home of the forge's Git, whose settings its pushes have too.
    #[serde(default)]
    pub git_home: Option<PathBuf>,
}

struct Repository {
    name: String,
    id: u64,
    dir: PathBuf,
    /// The users that the forge lets push main today, without v3's lander.
    allowed: Vec<u64>,
}

struct Facts {
    lander: u64,
    /// Once it is made.
    worker: Option<u64>,
    tables: i64,
    repositories: Vec<Repository>,
}

pub fn valid_repository(name: &str) -> bool {
    let part = |s: &str| {
        !s.is_empty()
            && !s.starts_with(['.', '-'])
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    name.split_once('/')
        .is_some_and(|(owner, repo)| part(owner) && part(repo))
}

/// The rows of a query to the forge's database, `limit` bytes of them at most.
pub fn sql(sys: &dyn System, database: &Path, query: &str, limit: u64) -> Result<Vec<Vec<String>>> {
    ensure!(
        database.is_file(),
        "the forge's database is not at {}",
        database.display()
    );
    let out = sys.run(
        &Cmd::new("sqlite3")
            .args(["-batch", "-readonly", "-init", "/dev/null", "-separator"])
            .arg("\t")
            .arg(database.to_str().context("bad database path")?)
            .arg(query)
            .bounded_output(limit),
    )?;
    ensure!(
        out.ok() && !out.stdout_invalid,
        "cannot read the forge's database {}",
        database.display()
    );
    Ok(out
        .stdout
        .lines()
        .map(|l| l.split('\t').map(str::to_owned).collect())
        .collect())
}

impl Request {
    fn config(&self, lander: u64) -> Result<String> {
        let mut table = self.settings.clone();
        let text = |p: &Path| -> Result<toml::Value> {
            Ok(p.to_str().context("a path is not UTF-8")?.into())
        };
        let mut hub = toml::Table::new();
        hub.insert("url".into(), self.url.clone().into());
        hub.insert("credential".into(), text(&self.key())?);
        for (key, value) in [
            ("lander", toml::Value::Integer(i64::try_from(lander)?)),
            ("repositories", text(&self.root)?),
            ("database", text(&self.database)?),
            ("landing_settings", text(&self.landing)?),
            ("hub", hub.into()),
        ] {
            ensure!(
                table.insert(key.into(), value).is_none(),
                "receiver.settings may not set {key}: this command works it out"
            );
        }
        let mut file = toml::Table::new();
        file.insert(NAME.into(), table.into());
        Ok(toml::to_string(&file)?)
    }

    fn key(&self) -> PathBuf {
        self.state.join("receiver.key")
    }

    fn file(&self) -> PathBuf {
        self.state.join("receiver.toml")
    }

    fn receiver(&self, file: &Path, state: &Path, words: &[&str]) -> Result<Cmd> {
        let path = |p: &Path| -> Result<String> { Ok(p.to_str().context("bad path")?.to_owned()) };
        Ok(Cmd::new(path(&self.program)?)
            .args(["receive", "--config"])
            .arg(path(file)?)
            .arg("--state")
            .arg(path(state)?)
            .args(["--push", "1"])
            .args(words.iter().copied())
            .bounded_output(1 << 20))
    }

    fn receive(&self, file: &Path, state: &Path, words: &[&str]) -> Result<String> {
        let out = self
            .limits
            .system()
            .run(&self.receiver(file, state, words)?)?;
        ensure!(out.ok(), "the receiver refused `{}`", words.join(" "));
        Ok(out.stdout)
    }

    /// Ask the receiver about pushes that nobody makes, as Git would. Its
    /// answers use the state directory of the trial, and no ref moves.
    fn try_pushes(&self, file: &Path, state: &Path, facts: &Facts) -> Result<()> {
        for repo in &facts.repositories {
            let dir = repo.dir.to_str().context("bad path")?;
            let main = format!("refs/heads/{}", self.main());
            let git = Cmd::new("git").args(["--git-dir", dir, "rev-parse", "--verify", &main]);
            let out = self.limits.system().run(&git)?;
            ensure!(out.ok(), "{} has no {}", repo.name, self.main());
            let head = out.stdout.trim();
            self.receive(file, state, &["init", &repo.id.to_string()])?;
            let ask = |user: u64, push: &str, phase: &str| -> Result<bool> {
                let cmd = self
                    .receiver(file, state, &[phase])?
                    .env("GIT_DIR", dir)
                    .env("GITEA_REPO_ID", repo.id.to_string())
                    .env("GITEA_PUSHER_ID", user.to_string())
                    .secret(format!("{push}\n"));
                Ok(self.limits.system().run(&cmd)?.ok())
            };
            let branch = format!(
                "{} {head} refs/heads/hgl-v3-{}",
                "0".repeat(head.len()),
                new_id()
            );
            let to_main = format!("{head} {head} {main}");
            if let Some(worker) = facts.worker {
                ensure!(
                    !repo.allowed.contains(&worker),
                    "the forge lets the v3 workers' user push {} of {}",
                    self.main(),
                    repo.name
                );
                for phase in ["pre-receive", "prepared", "aborted"] {
                    ensure!(
                        ask(worker, &branch, phase)?,
                        "the receiver would stop the v3 workers' push to a branch of {}",
                        repo.name
                    );
                }
            }
            for user in &repo.allowed {
                for (push, what) in [(&branch, "a branch"), (&to_main, "main")] {
                    for phase in ["pre-receive", "prepared", "aborted"] {
                        ensure!(
                            ask(*user, push, phase)?,
                            "the receiver would stop an ordinary push to {what} of {} by \
                             forge user number {user}",
                            repo.name
                        );
                    }
                }
            }
            ensure!(
                !ask(facts.lander, &to_main, "pre-receive")?,
                "the receiver would let the v3 lander push {} without a mark",
                repo.name
            );
            report!(
                "{}: the receiver lets today's {} user(s) of {} push as before",
                repo.name,
                repo.allowed.len(),
                self.main()
            );
        }
        Ok(())
    }

    /// The live receiver's own identity. It is asked as the lander asks it, by a push that Git
    /// does not make and that is always refused. No ref moves.
    fn identity(&self, facts: &Facts, repo: &Repository) -> Result<String> {
        let dir = repo.dir.to_str().context("bad path")?;
        let git = Cmd::new("git").args(["--git-dir", dir, "rev-parse", "--verify"]);
        let head = self.limits.system().run(&git.arg("refs/heads/main"))?;
        ensure!(head.ok(), "{} has no main", repo.name);
        let head = head.stdout.trim();
        let hook = self.receiver(&self.file(), &self.state, &["pre-receive"])?;
        // The answer is on its error output, which Git would pass on.
        let ask = Cmd::new("sh")
            .args(["-c", "exec \"$0\" \"$@\" 2>&1"])
            .args(hook.argv())
            .env("GIT_DIR", dir)
            .env("GITEA_REPO_ID", repo.id.to_string())
            .env("GITEA_PUSHER_ID", facts.lander.to_string())
            .bounded_output(1 << 20)
            .secret(format!(
                "{} {head} refs/lander/probe/{}\n",
                "0".repeat(head.len()),
                new_id()
            ));
        let said = self.limits.system().run(&ask)?;
        let answer = said
            .stdout
            .lines()
            .find_map(|l| l.strip_prefix("hgl-receiver "));
        let answer = answer.and_then(|a| serde_json::from_str::<serde_json::Value>(a).ok());
        let answer = answer.filter(|a| crate::reader::accepts("receiver-answer.v1", a));
        // One that lets the push through asks nobody.
        let is = answer
            .filter(|_| !said.ok())
            .and_then(|a| a["receiver"].as_str().map(str::to_owned));
        is.with_context(|| format!("the receiver of {} does not say what it is", repo.name))
    }

    fn main(&self) -> &str {
        let main = self.settings.get("main").and_then(|v| v.as_str());
        main.unwrap_or("main")
    }

    /// The receiver reads the settings itself, in an empty state directory:
    /// with bad ones and no earlier good ones it refuses every push to main.
    fn try_settings(&self, text: &str, facts: &Facts) -> Result<()> {
        let tables = facts.tables;
        let dir = std::env::temp_dir().join(format!("hgl-receiver-{}", new_id()));
        drop(files::directory(&dir, true)?);
        let shown = (|| {
            let file = dir.join("receiver.toml");
            private(&file)?.write_all(text.as_bytes())?;
            let shown = self
                .receive(&file, &dir, &["show"])
                .context("the receiver does not take the settings that it would get")?;
            let shown: serde_json::Value = serde_json::from_str(&shown)
                .map_err(|_| anyhow::anyhow!("the receiver showed no settings"))?;
            ensure!(
                shown["schema"]
                    .as_array()
                    .is_some_and(|all| all.iter().any(|v| v.as_i64() == Some(tables))),
                "the forge's tables are version {tables}, which this receiver cannot read"
            );
            self.try_pushes(&file, &dir, facts)
        })();
        fs::remove_dir_all(&dir)?;
        shown
    }

    fn facts(&self) -> Result<Facts> {
        let (sys, answer) = (self.limits.system(), self.limits.answer());
        let ask = |query: &str| sql(&sys, &self.database, query, answer);
        let bytes = fs::read(&self.program)
            .with_context(|| format!("cannot read {}", self.program.display()))?;
        ensure!(
            digest(&bytes) == self.sha256,
            "the receiver program is not the reviewed one"
        );
        for name in [&self.lander, &self.worker] {
            ensure!(
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
                "invalid lander or worker user name"
            );
        }
        let one = |rows: Vec<Vec<String>>| rows.into_iter().next();
        let tables = one(ask("select version from version")?)
            .and_then(|r| r.first()?.parse().ok())
            .context("the forge's tables have no version")?;
        let user = one(ask(&format!(
            "select id, is_active, prohibit_login from user where lower_name = '{}'",
            self.lander.to_lowercase()
        ))?);
        let lander = match user {
            Some(user) => {
                ensure!(
                    user.get(1..) == Some(&["1".to_owned(), "0".to_owned()]),
                    "the forge user {} cannot sign in",
                    self.lander
                );
                user[0].parse()?
            }
            // It is made after the checks. No user has this number.
            None if self.credential.is_none() => u64::from(u32::MAX),
            None => bail!("the forge has no user {}", self.lander),
        };
        let query = format!(
            "select id from user where lower_name = '{}'",
            self.worker.to_lowercase()
        );
        let worker = one(ask(&query)?);
        let worker = worker.map(|row| row[0].parse()).transpose()?;
        ensure!(
            self.main()
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-/".contains(&b)),
            "invalid main branch"
        );
        let mut repositories = Vec::new();
        for name in &self.repositories {
            ensure!(valid_repository(name), "invalid repository name {name:?}");
            let lower = name.to_lowercase();
            let (owner, repo) = lower.split_once('/').unwrap();
            let id: u64 = one(ask(&format!(
                "select r.id from repository r join user u on u.id = r.owner_id \
                     where u.lower_name = '{owner}' and r.lower_name = '{repo}'"
            ))?)
            .and_then(|r| r.first()?.parse().ok())
            .with_context(|| format!("the forge has no repository {name}"))?;
            let dir = self.root.join(owner).join(format!("{repo}.git"));
            own_dir(&dir, name, unsafe { libc::geteuid() })?;
            let main = fs::read_to_string(dir.join("hooks/pre-receive"));
            ensure!(
                main.is_ok_and(|t| t.contains("/hooks/${hookname}.d/")),
                "{name} has no Forgejo hooks, so the receiver would not run"
            );
            for (hook, _) in HOOKS {
                self.old_hook(&dir.join("hooks").join(hook))?;
            }
            // v2's lander pushes main with no mark, which the receiver
            // refuses from the user that it takes for the v3 lander.
            if !self.state.join(format!("{id}.id")).exists() {
                let pushed = ask(&format!(
                    "select 1 from action where act_user_id = {lander} and repo_id = {id} \
                         and op_type = 5 and ref_name in ('{main}', 'refs/heads/{main}') limit 1",
                    main = self.main()
                ))?;
                ensure!(
                    pushed.is_empty(),
                    "the forge user {} already pushes to {} of {name}. If that is v2's \
                     lander, the hook would stop its landings. Give the v3 lander its own user",
                    self.lander,
                    self.main()
                );
            }
            // The forge writes an empty list as `null`, or not at all.
            let allowed = one(ask(&format!(
                "select coalesce(whitelist_user_i_ds, 'null') from protected_branch where repo_id = {id} \
                     and branch_name = '{}' and can_push = 1 and enable_whitelist = 1",
                self.main()
            ))?)
            .and_then(|r| serde_json::from_str::<Option<Vec<u64>>>(r.first()?).ok())
            .with_context(|| {
                format!(
                    "the forge names no users who may push {} of {name}",
                    self.main()
                )
            })?;
            let allowed = allowed.unwrap_or_default();
            repositories.push(Repository {
                name: name.clone(),
                id,
                dir,
                allowed: allowed.into_iter().filter(|n| *n != lander).collect(),
            });
        }
        Ok(Facts {
            lander,
            worker,
            tables,
            repositories,
        })
    }

    fn old_hook(&self, path: &Path) -> Result<Option<String>> {
        match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
            Ok(m) => {
                let text = fs::read_to_string(path).ok();
                let text = text.filter(|t| m.is_file() && t.starts_with(MARK));
                Ok(Some(text.with_context(|| {
                    format!("{} is another program's hook", path.display())
                })?))
            }
        }
    }

    fn hook(&self, phase: &str) -> Result<String> {
        let quote = |p: &Path| -> Result<String> {
            Ok(crate::sys::shell_quote(p.to_str().context("bad path")?))
        };
        Ok(format!(
            "{MARK} To switch the receiver off, remove\n\
             # reference-transaction first, then pre-receive.d/receiver.\n\
             exec {} receive --config {} --state {} --push \"$PPID\" {phase}\n",
            quote(&self.program)?,
            quote(&self.file())?,
            quote(&self.state)?
        ))
    }
}

fn private(path: &Path) -> Result<fs::File> {
    Ok(fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?)
}

/// What `state N` says last where each push has ended and each ref is where it was left.
const SETTLED: &str = "Nothing is stalled: the next push goes on.";

/// Whether the forge's own hook runs what is in `pre-receive.d`, gives it the push and ends as
/// it does. Its copy is tried on a hook that only notes what it gets. No repository has a part.
fn dispatches(r: &Request, own: &Path) -> Result<bool> {
    let dir = std::env::temp_dir().join(format!("hgl-hook-{}", new_id()));
    drop(files::directory(&dir, true)?);
    let done = (|| {
        let hooks = dir.join("hooks");
        fs::create_dir_all(hooks.join("pre-receive.d"))?;
        let copy = hooks.join("pre-receive");
        fs::copy(own, &copy)?;
        let note = "#!/bin/sh\ncat >\"$GIT_DIR/said\"\nexit \"$(cat \"$GIT_DIR/ends\")\"\n";
        let probe = hooks.join("pre-receive.d/receiver");
        fs::write(&probe, note)?;
        fs::set_permissions(&probe, fs::Permissions::from_mode(0o700))?;
        for ends in ["0", "1"] {
            fs::write(dir.join("ends"), ends)?;
            fs::write(dir.join("said"), "")?;
            let push = Cmd::new(copy.to_str().context("bad path")?)
                .env("GIT_DIR", dir.to_str().context("bad path")?)
                .secret("old new ref\n");
            let ran = r.limits.system().run(&push)?;
            let said = fs::read_to_string(dir.join("said"))?;
            if ran.code.is_none() || ran.ok() != (ends == "0") || said.trim() != "old new ref" {
                return Ok(false);
            }
        }
        Ok(true)
    })();
    fs::remove_dir_all(&dir)?;
    done
}

/// Refuse unless the receiver guards each repository of the request as `install landing` set
/// it up: the reviewed program, its settings with the lander's number, `main` and this hub, the
/// two hooks as they were written, the forge's own hook that runs the first, and a record of
/// the repository. It changes nothing. It says what identifies the receiver of the one
/// repository, by its own answer to a question for that alone (`receiver-question.v1`).
pub fn guards(r: &Request) -> Result<()> {
    let facts = r.facts()?;
    let state = Managed::new(&r.state, unsafe { libc::geteuid() });
    ensure!(
        state.read(&r.file())?.as_deref() == Some(r.config(facts.lander)?.as_str()),
        "the receiver's settings are not those of this installation"
    );
    ensure!(state.read(&r.key())?.is_some(), "the receiver has no key");
    r.receive(&r.file(), &r.state, &["show"])?;
    for repo in &facts.repositories {
        let is = r.identity(&facts, repo)?;
        let said = r.receive(&r.file(), &r.state, &["state", &repo.id.to_string()])?;
        let said = said.lines().last().unwrap_or("nothing");
        ensure!(
            said == SETTLED,
            "the receiver has not settled {}: {said}",
            repo.name
        );
        // As Git finds them itself, by the settings of every scope that the forge's pushes have.
        let mut git = Cmd::new("git")
            .args(["rev-parse", "--git-path", "hooks"])
            .env("GIT_DIR", repo.dir.to_str().context("bad path")?);
        if let Some(home) = &r.git_home {
            git = git.env("HOME", home.to_str().context("bad path")?);
        }
        let hooks = r.limits.system().run(&git)?;
        let hooks_dir = repo.dir.join("hooks").canonicalize()?;
        ensure!(
            hooks.ok()
                && repo
                    .dir
                    .join(hooks.stdout.trim())
                    .canonicalize()
                    .is_ok_and(|at| at == hooks_dir),
            "{} takes its hooks from another place, or its settings cannot be read",
            repo.name
        );
        let own = repo.dir.join("hooks/pre-receive");
        let m = own.symlink_metadata()?;
        ensure!(
            m.is_file() && m.mode() & 0o100 != 0 && dispatches(r, &own)?,
            "the forge's own hook pre-receive of {} does not run the others",
            repo.name
        );
        report!("{is}");
        for (hook, phase) in HOOKS {
            let path = repo.dir.join("hooks").join(hook);
            let text = r.old_hook(&path)?;
            let runs = path.metadata().is_ok_and(|m| m.mode() & 0o100 != 0);
            ensure!(
                runs && text.as_ref() == Some(&r.hook(phase)?),
                "the hook {hook} of {} is not the one that install landing puts there",
                repo.name
            );
        }
    }
    Ok(())
}

/// True if the file changed. A reader sees the old or the new one whole.
fn put(state: &Managed, path: &Path, text: &str) -> Result<bool> {
    let old = state.read(path)?;
    if old.as_deref() == Some(text) {
        return Ok(false);
    }
    state.write(path, text, old.as_deref())?;
    Ok(true)
}

fn put_hook(path: &Path, text: &str) -> Result<()> {
    let dir = path.parent().context("no hook directory")?;
    // Forgejo runs every file of pre-receive.d. Stage beside that directory.
    let stage = if dir.ends_with("pre-receive.d") {
        dir.parent().context("no hook directory")?
    } else {
        dir
    }
    .join(format!(".hgl-v3-{}", new_id()));
    let done = (|| -> Result<()> {
        let mut file = private(&stage)?;
        file.write_all(text.as_bytes())?;
        file.set_permissions(fs::Permissions::from_mode(0o755))?;
        file.sync_all()?;
        fs::rename(&stage, path)?;
        Ok(fs::File::open(dir)?.sync_all()?)
    })();
    if done.is_err() {
        let _ = fs::remove_file(&stage);
    }
    done
}

/// The transaction's hook goes first: then no push meets half of the pair.
fn undo(r: &Request, facts: &Facts) -> Result<()> {
    for repo in &facts.repositories {
        let mut removed = false;
        for (hook, _) in HOOKS.iter().rev() {
            let path = repo.dir.join("hooks").join(hook);
            if r.old_hook(&path)?.is_some() {
                fs::remove_file(&path)?;
                fs::File::open(path.parent().unwrap())?.sync_all()?;
                removed = true;
            }
        }
        // Main moves without the receiver from here on. With the old record it
        // would refuse every later push, once the hooks are back.
        if r.state.join(format!("{}.id", repo.id)).exists() {
            r.receive(&r.file(), &r.state, &["renew", &repo.id.to_string()])?;
        }
        report!(
            "{}: the receiver hook is {}",
            repo.name,
            if removed { "off" } else { "not there" }
        );
    }
    Ok(())
}

pub async fn run(r: &Request) -> Result<()> {
    let facts = r.facts()?;
    if r.undo {
        return undo(r, &facts);
    }
    let config = r.config(facts.lander)?;
    r.try_settings(&config, &facts)?;
    let Some(key) = &r.credential else {
        for repo in &facts.repositories {
            report!("{} is ready for the receiver", repo.name);
        }
        return Ok(());
    };
    // Reach the hub with this key from here before any hook depends on it.
    let key = Credential::parse(key).map_err(|_| anyhow::anyhow!("invalid receiver key"))?;
    ensure!(key.identity == NAME, "this is not the receiver's key");
    let hub = NatsHub::connect_with(&r.url, &key, Arc::new(UtcClock))
        .await
        .context("the forge's user cannot reach the v3 hub with the receiver's key")?;
    hub.events_tail()
        .await
        .context("the receiver's key cannot read the v3 hub's events")?;
    drop(files::directory(&r.state, true)?);
    let state = Managed::new(&r.state, unsafe { libc::geteuid() });
    if put(&state, &r.key(), &key.render())? {
        report!("gave the receiver its own key");
    }
    if put(&state, &r.file(), &config)? {
        report!("wrote the receiver's settings, {}", r.file().display());
    }
    for repo in &facts.repositories {
        if !r.state.join(format!("{}.id", repo.id)).exists() {
            r.receive(&r.file(), &r.state, &["init", &repo.id.to_string()])?;
        }
        r.receive(&r.file(), &r.state, &["show"])?;
        let mut changed = false;
        for (hook, phase) in HOOKS {
            let path = repo.dir.join("hooks").join(hook);
            let text = r.hook(phase)?;
            if r.old_hook(&path)?.as_ref() != Some(&text) {
                let dir = path.parent().unwrap();
                if !dir.is_dir() {
                    fs::create_dir(dir)?;
                }
                put_hook(&path, &text)?;
                changed = true;
            }
        }
        report!(
            "{}: the receiver hook is {}",
            repo.name,
            if changed {
                "installed"
            } else {
                "already there"
            }
        );
    }
    Ok(())
}

/// The repository `name` is at `dir`, a folder of the forge's user `uid`.
fn own_dir(dir: &Path, name: &str, uid: u32) -> Result<()> {
    let m = dir.symlink_metadata();
    let m = m.with_context(|| format!("{name} is not at {}", dir.display()))?;
    if let Some(wrong) = Found::new(&m).folder().owner(uid).wrong() {
        bail!(
            "{} is not the forge's own directory: {wrong}",
            dir.display()
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refusal::tests::{place, why};

    #[test]
    fn a_repository_that_is_not_the_forges_own_is_named_with_what_is_wrong() {
        let (_dir, root, uid) = place();
        own_dir(&root, "o/one", uid).unwrap();
        assert_eq!(
            why(own_dir(&root, "o/one", uid + 1)),
            format!(
                "{} is not the forge's own directory: UID {uid} owns it, not {}",
                root.display(),
                uid + 1
            )
        );
    }
}

crate::integration_items!("src_receiver.rs");
