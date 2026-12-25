//! The forge's half of `install landing`: the receiver's key, settings and
//! Git hooks (#3248, #3255). It runs as the forge's own user, in the forge
//! service's view of the files. The receiver itself is part of units/forge.
use crate::{
    client::digest,
    files,
    limits::Limits,
    managed::Managed,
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
            let m = dir
                .symlink_metadata()
                .with_context(|| format!("{name} is not at {}", dir.display()))?;
            ensure!(
                m.is_dir() && m.uid() == unsafe { libc::geteuid() },
                "{} is not the forge's own directory",
                dir.display()
            );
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
            let allowed = one(ask(&format!(
                "select whitelist_user_i_ds from protected_branch where repo_id = {id} \
                     and branch_name = '{}' and can_push = 1 and enable_whitelist = 1",
                self.main()
            ))?)
            .and_then(|r| serde_json::from_str::<Vec<u64>>(r.first()?).ok())
            .with_context(|| {
                format!(
                    "the forge names no users who may push {} of {name}",
                    self.main()
                )
            })?;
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

#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use hgl_ai_kit::testing::{hub_process::OwnedDir, layout::LaidOut};

    /// The receiver's command line, played: it notes each call, and like the
    /// real one it takes no settings with an unknown name.
    const PLAYED: &str = r#"#!/bin/sh
[ "$1 $2 $4 $6 $7" = "receive --config --state --push 1" ] || exit 2
grep -q unknown "$3" && exit 1
case $8 in
  show) echo '{"schema":[305]}' ;;
  init|renew) echo "$8 $9" >>"$5/ids"
    (umask 077; echo "0123456789abcdef$8" >"$5/$9.id") ;;
  state)
    [ -s "$5/$9.id" ] || exit 1
    echo "refs/heads/main: now c1, last c1"
    [ -f "$5/stalls" ] && echo "Push 7 has passed its check and has not ended." && exit 0
    echo "Nothing is stalled: the next push goes on." ;;
  pre-receive|prepared|aborted)
    read -r old new ref
    [ -d "$GIT_DIR/objects" ] && [ "$new" != "$old" -o "$ref" = refs/heads/main ] || exit 2
    grep -q "stops = $GITEA_PUSHER_ID" "$3" && exit 1
    case $ref in refs/lander/probe/?*)
      grep -q "^lander = $GITEA_PUSHER_ID$" "$3" && [ -s "$5/$GITEA_REPO_ID.id" ] &&
        echo 'hgl-receiver {"receiver":"0123456789abcdef0123456789abcdef"}' >&2
      exit 1 ;;
    esac
    [ "$ref" = refs/heads/main ] && grep -q "^lander = $GITEA_PUSHER_ID$" "$3" && exit 1
    exit 0 ;;
  *) exit 2 ;;
esac
"#;

    /// As the forge writes it: each hook of the directory gets the push, and one that refuses
    /// it ends it.
    const DISPATCHER: &str = r#"#!/bin/sh
data=$(cat)
hookname=$(basename $0)
GIT_DIR=${GIT_DIR:-$(dirname $0)/..}
for hook in ${GIT_DIR}/hooks/${hookname}.d/*; do
  test -x "${hook}" && test -f "${hook}" || continue
  echo "${data}" | "${hook}" || exit 1
done
"#;

    struct Forge {
        dir: OwnedDir,
        request: Request,
    }

    fn database(file: &Path, query: &str) {
        let made = std::process::Command::new("sqlite3")
            .args([file.to_str().unwrap(), query])
            .status();
        assert!(made.unwrap().success());
    }

    impl Forge {
        fn new(url: &str) -> Self {
            let dir = OwnedDir::new("receiver").unwrap();
            let at = |p: &str| dir.path().join(p);
            database(
                &at("f.db"),
                "create table version (id integer, version integer);
                 insert into version values (1, 305);
                 create table user (id integer, lower_name text, is_active integer,
                   prohibit_login integer);
                 insert into user values (1, 'o', 1, 0), (2, 'v2', 1, 0), (3, 'v3', 1, 0),
                   (4, 'gone', 0, 0);
                 create table repository (id integer, owner_id integer, lower_name text);
                 insert into repository values (11, 1, 'one'), (12, 1, 'two');
                 create table protected_branch (repo_id integer, branch_name text,
                   can_push integer, enable_whitelist integer, whitelist_user_i_ds text);
                 insert into protected_branch values (11, 'main', 1, 1, '[2,3]'),
                   (12, 'main', 1, 1, '[2]');
                 create table action (act_user_id integer, repo_id integer, op_type integer,
                   ref_name text);
                 insert into action values (2, 11, 5, 'refs/heads/main');",
            );
            for name in ["one", "two"] {
                let repo = at(&format!("repos/o/{name}.git"));
                let git = |args: &[&str]| {
                    let out = std::process::Command::new("git")
                        .env("GIT_DIR", &repo)
                        .envs(["AUTHOR", "COMMITTER"].iter().flat_map(|who| {
                            [
                                ("NAME", "a"),
                                ("EMAIL", "a@x"),
                                ("DATE", "1700000000 +0000"),
                            ]
                            .map(|(k, v)| (format!("GIT_{who}_{k}"), v))
                        }))
                        .args(args)
                        .output()
                        .unwrap();
                    assert!(out.status.success(), "{args:?}");
                    String::from_utf8(out.stdout).unwrap().trim().to_owned()
                };
                fs::create_dir_all(&repo).unwrap();
                git(&["init", "--quiet", "--bare", "--template="]);
                let tree = git(&["hash-object", "-w", "-t", "tree", "/dev/null"]);
                let first = git(&["commit-tree", "-m", "first", &tree]);
                git(&["update-ref", "refs/heads/main", &first]);
                let hooks = repo.join("hooks");
                fs::create_dir_all(hooks.join("pre-receive.d")).unwrap();
                fs::write(hooks.join("pre-receive"), DISPATCHER).unwrap();
                fs::write(hooks.join("pre-receive.d/gitea"), "forge").unwrap();
            }
            let program = at("receiver");
            fs::write(&program, PLAYED).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
            let request = Request {
                program,
                sha256: digest(PLAYED.as_bytes()),
                root: at("repos"),
                database: at("f.db"),
                state: at("state"),
                repositories: vec!["o/One".into(), "o/two".into()],
                lander: "V3".into(),
                worker: "Work".into(),
                url: url.into(),
                landing: "/etc/hgl-v3/landing.toml".into(),
                settings: toml::from_str("hub_wait = \"5s\"").unwrap(),
                credential: None,
                undo: false,
                limits: Limits::default(),
                git_home: Some(at("home")),
            };
            Self { dir, request }
        }

        fn hook(&self, name: &str) -> PathBuf {
            self.dir.path().join("repos/o/one.git/hooks").join(name)
        }

        /// Every file here, except the database, with its text and mode.
        fn files(&self) -> Vec<(PathBuf, String, u32)> {
            let mut dirs = vec![self.dir.path().to_owned()];
            let mut out = vec![];
            while let Some(dir) = dirs.pop() {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        // Git's own objects never change here.
                        if !path.ends_with("objects") {
                            dirs.push(path);
                        }
                    } else if !path.ends_with("f.db") {
                        let mode = path.metadata().unwrap().mode() & 0o777;
                        out.push((path.clone(), fs::read_to_string(&path).unwrap(), mode));
                    }
                }
            }
            out.sort();
            out
        }

        async fn refused(&self, change: impl Fn(&mut Request)) -> String {
            let mut request = self.request.clone();
            change(&mut request);
            let before = self.files();
            let why = format!("{:#}", run(&request).await.unwrap_err());
            assert_eq!(self.files(), before, "{why}");
            why
        }
    }

    #[tokio::test]
    async fn the_forge_gets_the_key_the_settings_and_the_hooks_once() {
        let layout = crate::hub::contracts().unwrap();
        let hub = LaidOut::start(&layout, &[NAME, "forge"]).await;
        let mut forge = Forge::new(hub.url());

        // Without the key it only looks.
        let before = forge.files();
        run(&forge.request).await.unwrap();
        assert_eq!(forge.files(), before);

        let key = hub.credential(NAME).render();
        forge.request.credential = Some(key.clone());
        run(&forge.request).await.unwrap();
        let installed = forge.files();
        assert_eq!(installed.len(), before.len() + 2 * 2 + 5);
        let file = |name: &str| {
            let found = installed.iter().find(|(p, ..)| p.ends_with(name));
            found.unwrap_or_else(|| panic!("{name}")).clone()
        };
        assert_eq!(file("receiver.key").1, key);
        assert_eq!(file("receiver.key").2, 0o600);
        assert_eq!(file("ids").1, "init 11\ninit 12\n");
        let config: toml::Table = toml::from_str(&file("receiver.toml").1).unwrap();
        let config = &config["receiver"];
        assert_eq!(config["lander"].as_integer(), Some(3));
        assert_eq!(config["hub_wait"].as_str(), Some("5s"));
        assert_eq!(config["hub"]["url"].as_str(), Some(hub.url()));
        let (_, text, mode) = file("one.git/hooks/reference-transaction");
        assert!(text.starts_with(MARK) && !text.contains(&key));
        assert!(text.trim_end().ends_with("--push \"$PPID\" \"$1\""));
        assert_eq!(mode, 0o755);
        let (_, text, _) = file("one.git/hooks/pre-receive.d/receiver");
        assert!(text.trim_end().ends_with("--push \"$PPID\" pre-receive"));

        // A second run changes nothing, also once v3 has landed.
        database(
            &forge.request.database,
            "insert into action values (3, 11, 5, 'refs/heads/main')",
        );
        run(&forge.request).await.unwrap();
        assert_eq!(forge.files(), installed);

        // hgl-ai#2674: only what this set-up has put there guards the mark.
        let own = forge.hook("pre-receive");
        let before = own.metadata().unwrap().permissions();
        let mode = |mode| fs::set_permissions(&own, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o644);
        let why = guards(&forge.request).unwrap_err().to_string();
        assert!(why.contains("does not run the others"), "{why}");
        // The second repository of the request.
        let two = forge.dir.path().join("repos/o/two.git/hooks/pre-receive");
        let two_before = two.metadata().unwrap().permissions();
        fs::set_permissions(&two, fs::Permissions::from_mode(0o755)).unwrap();
        mode(0o755);
        crate::MESSAGES.set(Some(vec![]));
        guards(&forge.request).unwrap();
        let said = crate::MESSAGES.take().unwrap();
        assert_eq!(said, ["0123456789abcdef0123456789abcdef"; 2]);
        let text = fs::read_to_string(&own).unwrap();
        for other in [
            // It names the directory, and runs nothing of it.
            "#!/bin/sh\n: ${GIT_DIR}/hooks/${hookname}.d/*\n".to_owned(),
            // It lets a push through that a hook refuses, or gives the hook no push.
            text.replace("|| exit 1", "|| true"),
            text.replace("echo \"${data}\"", "true"),
        ] {
            assert!(other != text && other.contains("/hooks/${hookname}.d/"));
            fs::write(&own, other).unwrap();
            guards(&forge.request).unwrap_err();
        }
        fs::write(&own, text).unwrap();
        // The home of the forge's Git can send every hook elsewhere.
        let home = forge.dir.path().join("home");
        fs::create_dir(&home).unwrap();
        fs::write(home.join(".gitconfig"), "[core]\n\thooksPath = /none\n").unwrap();
        let why = guards(&forge.request).unwrap_err().to_string();
        assert!(why.contains("from another place"), "{why}");
        fs::remove_dir_all(&home).unwrap();
        // A push that is not over, or a ref that is not where it was left.
        let stalls = forge.request.state.join("stalls");
        fs::write(&stalls, "").unwrap();
        let why = guards(&forge.request).unwrap_err().to_string();
        assert!(why.contains("Push 7 has passed its check"), "{why}");
        fs::remove_file(&stalls).unwrap();
        let mut other = forge.request.clone();
        other.url = "nats://192.0.2.1:4222".into();
        let why = guards(&other).unwrap_err().to_string();
        assert!(why.contains("not those of this installation"), "{why}");
        let mut other = forge.request.clone();
        other.lander = "v2".into();
        guards(&other).unwrap_err();
        for name in ["pre-receive.d/receiver", "reference-transaction"] {
            let hook = forge.hook(name);
            let text = fs::read_to_string(&hook).unwrap();
            let mode = |mode| fs::set_permissions(&hook, fs::Permissions::from_mode(mode));
            mode(0o644).unwrap();
            let why = guards(&forge.request).unwrap_err().to_string();
            assert!(why.contains(name), "{why}");
            mode(0o755).unwrap();
            for changed in [String::new(), format!("{text}exit 0\n")] {
                fs::write(&hook, changed).unwrap();
                guards(&forge.request).unwrap_err();
            }
            fs::write(&hook, text).unwrap();
        }
        // An identity that is empty is none.
        let id = forge.request.state.join("11.id");
        let seed = fs::read_to_string(&id).unwrap();
        fs::write(&id, "").unwrap();
        let why = guards(&forge.request).unwrap_err().to_string();
        assert!(why.contains("does not say what it is"), "{why}");
        fs::write(&id, seed).unwrap();
        fs::set_permissions(&own, before).unwrap();
        fs::set_permissions(&two, two_before).unwrap();
        assert_eq!(forge.files(), installed);

        // A newer reviewed program replaces only this command's own hooks.
        let newer = forge.dir.path().join("receiver-2");
        fs::copy(&forge.request.program, &newer).unwrap();
        forge.request.program = newer;
        run(&forge.request).await.unwrap();
        let text = fs::read_to_string(forge.hook("reference-transaction")).unwrap();
        assert!(text.contains("receiver-2"));
        let kept = fs::read_to_string(forge.hook("pre-receive.d/gitea")).unwrap();
        assert_eq!(kept, "forge");

        // Off again, twice. The record of where main went starts anew, or the
        // receiver would refuse every push to main once it is back.
        forge.request.credential = None;
        forge.request.undo = true;
        for _ in 0..2 {
            run(&forge.request).await.unwrap();
            for (hook, _) in HOOKS {
                assert!(!forge.hook(hook).exists());
            }
        }
        assert!(forge.hook("pre-receive.d/gitea").exists());
        let ids = fs::read_to_string(forge.request.state.join("ids")).unwrap();
        assert!(ids.ends_with("renew 11\nrenew 12\n"), "{ids}");
        forge.request.credential = Some(key);
        forge.request.undo = false;
        run(&forge.request).await.unwrap();
        assert!(forge.hook("reference-transaction").exists());
    }

    #[tokio::test]
    async fn what_does_not_fit_leaves_the_forge_as_it_was() {
        let layout = crate::hub::contracts().unwrap();
        let hub = LaidOut::start(&layout, &[NAME, "forge"]).await;
        let mut forge = Forge::new(hub.url());
        forge.request.credential = Some(hub.credential(NAME).render());
        let other = hub.credential("forge").render();

        let why = forge.refused(|r| r.lander = "v2".into()).await;
        assert!(why.contains("already pushes to main"), "{why}");
        let why = forge.refused(|r| r.lander = "nobody".into()).await;
        assert!(why.contains("has no user nobody"), "{why}");
        // Before the user is made, only the check may pass.
        let mut early = forge.request.clone();
        (early.lander, early.credential) = ("nobody".into(), None);
        run(&early).await.unwrap();
        // The workers' user, once it is made: its branches pass, and it may
        // never be one of those who push main.
        database(
            &forge.request.database,
            "insert into user values (7, 'work', 1, 0)",
        );
        let stops =
            |id: i64| move |r: &mut Request| drop(r.settings.insert("stops".into(), id.into()));
        let why = forge.refused(stops(7)).await;
        assert!(why.contains("would stop the v3 workers' push"), "{why}");
        let why = forge.refused(|r| r.worker = "v2".into()).await;
        assert!(why.contains("lets the v3 workers' user push main"), "{why}");
        early.worker = "work".into();
        run(&early).await.unwrap();
        // A receiver that would stop v2's own pushes, tried before it is on.
        let why = forge
            .refused(|r| drop(r.settings.insert("stops".into(), 2.into())))
            .await;
        assert!(why.contains("would stop an ordinary push"), "{why}");
        let why = forge
            .refused(|r| drop(r.settings.insert("main".into(), "other".into())))
            .await;
        assert!(why.contains("names no users who may push other"), "{why}");
        // Its main branch may have another name, which the forge's database is asked for.
        let trunk = |name: &'static str| {
            move |r: &mut Request| {
                r.lander = "v2".into();
                r.settings.insert("main".into(), name.into());
            }
        };
        let why = forge.refused(trunk("main' or 1=1 --")).await;
        assert!(why.contains("invalid main branch"), "{why}");
        database(
            &forge.request.database,
            "insert into action values (2, 11, 5, 'refs/heads/trunk')",
        );
        let why = forge.refused(trunk("trunk")).await;
        assert!(why.contains("already pushes to trunk"), "{why}");
        let why = forge.refused(|r| r.lander = "gone".into()).await;
        assert!(why.contains("cannot sign in"), "{why}");
        let why = forge.refused(|r| r.lander = "x' or 1=1 --".into()).await;
        assert!(why.contains("invalid lander"), "{why}");
        let why = forge
            .refused(|r| r.repositories.push("o/three".into()))
            .await;
        assert!(why.contains("no repository o/three"), "{why}");
        let why = forge.refused(|r| r.sha256 = "0".into()).await;
        assert!(why.contains("not the reviewed one"), "{why}");
        let bad = |key: &'static str| {
            move |r: &mut Request| {
                r.settings.insert(key.into(), 1.into());
            }
        };
        let why = forge.refused(bad("unknown")).await;
        assert!(why.contains("does not take the settings"), "{why}");
        let why = forge.refused(bad("lander")).await;
        assert!(why.contains("may not set lander"), "{why}");
        let why = forge.refused(|r| r.credential = Some(other.clone())).await;
        assert!(why.contains("not the receiver's key"), "{why}");
        // A key that the hub does not know, before any hook depends on it.
        let foreign = Credential::generate(NAME).unwrap().render();
        let why = forge
            .refused(|r| r.credential = Some(foreign.clone()))
            .await;
        assert!(why.contains("cannot reach the v3 hub"), "{why}");

        database(&forge.request.database, "update version set version = 306");
        let why = forge.refused(|_| {}).await;
        assert!(why.contains("tables are version 306"), "{why}");
        database(&forge.request.database, "update version set version = 305");
        fs::write(forge.hook("reference-transaction"), "#!/bin/sh\nother\n").unwrap();
        let why = forge.refused(|_| {}).await;
        assert!(why.contains("another program's hook"), "{why}");
        fs::remove_file(forge.hook("reference-transaction")).unwrap();
        fs::write(forge.hook("pre-receive"), "").unwrap();
        let why = forge.refused(|_| {}).await;
        assert!(why.contains("no Forgejo hooks"), "{why}");
    }
}
