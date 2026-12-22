//! The forge's half of `install landing`: the receiver's key, settings and
//! Git hooks (#3248, #3255). It runs as the forge's own user, in the forge
//! service's view of the files. The receiver itself is part of units/forge.
use crate::{
    client::digest,
    files,
    managed::Managed,
    sys::{Cmd, RealSystem, System},
};
use anyhow::{Context, Result, ensure};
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
    pub url: String,
    pub landing: PathBuf,
    /// Further `[receiver]` settings, such as its waits.
    pub settings: toml::Table,
    /// The receiver's key. Without it nothing is changed.
    pub credential: Option<String>,
}

struct Repository {
    name: String,
    id: u64,
    dir: PathBuf,
}

struct Facts {
    lander: u64,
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

fn sql(database: &Path, query: &str) -> Result<Vec<Vec<String>>> {
    ensure!(
        database.is_file(),
        "the forge's database is not at {}",
        database.display()
    );
    let out = RealSystem.run(
        &Cmd::new("sqlite3")
            .args(["-batch", "-readonly", "-init", "/dev/null", "-separator"])
            .arg("\t")
            .arg(database.to_str().context("bad database path")?)
            .arg(query)
            .bounded_output(1 << 16),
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

    fn receive(&self, file: &Path, state: &Path, words: &[&str]) -> Result<String> {
        let path = |p: &Path| -> Result<String> { Ok(p.to_str().context("bad path")?.to_owned()) };
        let out = RealSystem.run(
            &Cmd::new(path(&self.program)?)
                .args(["receive", "--config"])
                .arg(path(file)?)
                .arg("--state")
                .arg(path(state)?)
                .args(["--push", "1"])
                .args(words.iter().copied())
                .bounded_output(1 << 20),
        )?;
        ensure!(out.ok(), "the receiver refused `{}`", words.join(" "));
        Ok(out.stdout)
    }

    /// The receiver reads the settings itself, in an empty state directory:
    /// with bad ones and no earlier good ones it refuses every push to main.
    fn try_settings(&self, text: &str, tables: i64) -> Result<()> {
        let dir = std::env::temp_dir().join(format!("hgl-receiver-{}", new_id()));
        drop(files::directory(&dir, true)?);
        let shown = (|| {
            let file = dir.join("receiver.toml");
            private(&file)?.write_all(text.as_bytes())?;
            self.receive(&file, &dir, &["show"])
        })();
        fs::remove_dir_all(&dir)?;
        let shown: serde_json::Value = serde_json::from_str(
            &shown.context("the receiver does not take the settings that it would get")?,
        )
        .map_err(|_| anyhow::anyhow!("the receiver showed no settings"))?;
        ensure!(
            shown["schema"]
                .as_array()
                .is_some_and(|all| all.iter().any(|v| v.as_i64() == Some(tables))),
            "the forge's tables are version {tables}, which this receiver cannot read"
        );
        Ok(())
    }

    fn facts(&self) -> Result<Facts> {
        let bytes = fs::read(&self.program)
            .with_context(|| format!("cannot read {}", self.program.display()))?;
        ensure!(
            digest(&bytes) == self.sha256,
            "the receiver program is not the reviewed one"
        );
        ensure!(
            !self.lander.is_empty()
                && self
                    .lander
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
            "invalid lander user name"
        );
        let one = |rows: Vec<Vec<String>>| rows.into_iter().next();
        let tables = one(sql(&self.database, "select version from version")?)
            .and_then(|r| r.first()?.parse().ok())
            .context("the forge's tables have no version")?;
        let user = one(sql(
            &self.database,
            &format!(
                "select id, is_active, prohibit_login from user where lower_name = '{}'",
                self.lander.to_lowercase()
            ),
        )?)
        .with_context(|| {
            format!(
                "the forge has no user {}. The v3 lander needs one of its own",
                self.lander
            )
        })?;
        ensure!(
            user.get(1..) == Some(&["1".to_owned(), "0".to_owned()]),
            "the forge user {} cannot sign in",
            self.lander
        );
        let lander: u64 = user[0].parse()?;
        let mut repositories = Vec::new();
        for name in &self.repositories {
            ensure!(valid_repository(name), "invalid repository name {name:?}");
            let lower = name.to_lowercase();
            let (owner, repo) = lower.split_once('/').unwrap();
            let id: u64 = one(sql(
                &self.database,
                &format!(
                    "select r.id from repository r join user u on u.id = r.owner_id \
                     where u.lower_name = '{owner}' and r.lower_name = '{repo}'"
                ),
            )?)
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
                main.is_ok_and(|t| t.contains("pre-receive.d")),
                "{name} has no Forgejo hooks, so the receiver would not run"
            );
            for (hook, _) in HOOKS {
                self.old_hook(&dir.join("hooks").join(hook))?;
            }
            // v2's lander pushes main with no mark, which the receiver
            // refuses from the user that it takes for the v3 lander.
            if !self.state.join(format!("{id}.id")).exists() {
                let pushed = sql(
                    &self.database,
                    &format!(
                        "select 1 from action where act_user_id = {lander} and repo_id = {id} \
                         and op_type = 5 and ref_name in ('main', 'refs/heads/main') limit 1"
                    ),
                )?;
                ensure!(
                    pushed.is_empty(),
                    "the forge user {} already pushes to main of {name}. If that is v2's \
                     lander, the hook would stop its landings. Give the v3 lander its own user",
                    self.lander
                );
            }
            repositories.push(Repository {
                name: name.clone(),
                id,
                dir,
            });
        }
        Ok(Facts {
            lander,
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

pub async fn run(r: &Request) -> Result<()> {
    let facts = r.facts()?;
    let config = r.config(facts.lander)?;
    r.try_settings(&config, facts.tables)?;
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
  init) echo "$9" >>"$5/inits"; : >"$5/$9.id" ;;
  *) exit 2 ;;
esac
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
                 create table action (act_user_id integer, repo_id integer, op_type integer,
                   ref_name text);
                 insert into action values (2, 11, 5, 'refs/heads/main');",
            );
            for name in ["one", "two"] {
                let hooks = at(&format!("repos/o/{name}.git/hooks"));
                fs::create_dir_all(hooks.join("pre-receive.d")).unwrap();
                fs::write(hooks.join("pre-receive"), "run hooks/pre-receive.d").unwrap();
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
                url: url.into(),
                landing: "/etc/hgl-v3/landing.toml".into(),
                settings: toml::from_str("hub_wait = \"5s\"").unwrap(),
                credential: None,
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
                        dirs.push(path);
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
        assert_eq!(file("inits").1, "11\n12\n");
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

        // A newer reviewed program replaces only this command's own hooks.
        let newer = forge.dir.path().join("receiver-2");
        fs::copy(&forge.request.program, &newer).unwrap();
        forge.request.program = newer;
        run(&forge.request).await.unwrap();
        let text = fs::read_to_string(forge.hook("reference-transaction")).unwrap();
        assert!(text.contains("receiver-2"));
        let kept = fs::read_to_string(forge.hook("pre-receive.d/gitea")).unwrap();
        assert_eq!(kept, "forge");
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
