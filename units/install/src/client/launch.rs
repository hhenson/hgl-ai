//! A command tree visible to cap and private service inputs outside it.
//! No argv, PATH or environment fragments come from the operator's TOML.
use super::*;

enum Input {
    Program(PathBuf, String),
    Script(String),
    Text(String),
}

#[derive(Default)]
pub(super) struct Bundle(BTreeMap<PathBuf, Input>, Replace);

/// The files of the programs whose table says `replace`.
#[derive(Default)]
struct Replace {
    on: bool,
    files: BTreeSet<PathBuf>,
}

/// The settings file of the operator's own commands.
const OPERATOR: &str = "operator.toml";

const MANIFESTS: &str = "manifests";
const RELEASE_LIST: &str = "release/release.toml";
pub(super) const READERS: [&str; 2] = ["deploy", "deploy-agent"];

/// Whether this program of deploy is its agent, on the hub's host or on another one.
fn is_agent(role: &str) -> bool {
    role.split('.').next() == Some(crate::hub::AGENT)
}

fn reader_file(host: &Host, app: &str) -> PathBuf {
    host.base.join("services").join(format!("{app}.toml"))
}

fn location(cfg: &toml::Table) -> Option<&toml::Value> {
    cfg.get("deploy")?.get("manifests")
}

pub(super) fn reader_settings(host: &Host, app: &str) -> Result<toml::Table> {
    let text = host
        .managed
        .read(&reader_file(host, app))?
        .context("missing service file")?;
    toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid service file"))
}

pub(super) fn located(host: &Host, app: &str) -> Result<bool> {
    let root = host.base.join(MANIFESTS);
    Ok(location(&reader_settings(host, app)?).and_then(|v| v.as_str()) == root.to_str())
}

fn setting<'a>(table: &'a toml::Table, key: &str) -> Result<&'a str> {
    table
        .get(key)
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .with_context(|| format!("missing deploy setting {key}"))
}

// A pinned profile cannot be completed later. Without these deploy either
// does not load or rejects every order.
fn check_deploy(settings: &toml::Table) -> Result<()> {
    setting(settings, "repo")?;
    // Deploy's own HostKeys: unknown fields refuse to load.
    #[derive(Deserialize)]
    #[serde(default, deny_unknown_fields)]
    #[derive(Default)]
    struct Keys {
        install: Vec<String>,
        restart: Vec<String>,
    }
    let keys: Keys = match settings.get("keys") {
        Some(value) => value
            .clone()
            .try_into()
            .map_err(|_| anyhow::anyhow!("deploy setting keys holds install and restart only"))?,
        None => Keys::default(),
    };
    for key in keys.install.iter().chain(&keys.restart) {
        // Deploy verifies a signer as a user key (units/deploy/src/proto.rs).
        ensure!(
            key.starts_with('U') && nkeys::KeyPair::from_public_key(key).is_ok(),
            "deploy setting keys needs public user keys"
        );
    }
    ensure!(
        !keys.install.is_empty(),
        "missing deploy setting keys.install"
    );
    ensure!(
        !keys.install.iter().any(|key| keys.restart.contains(key)),
        "deploy install and restart keys overlap"
    );
    Ok(())
}

// Deploy's required `[deploy.agent]` fields. Its platform is what the host
// reports and what deploy checks a manifest against.
fn agent_units(settings: &toml::Table) -> Result<Vec<String>> {
    let agent = settings
        .get("agent")
        .and_then(|v| v.as_table())
        .context("missing agent settings")?;
    let absolute = |t: &toml::Table, key: &str| -> Result<()> {
        ensure!(
            Path::new(setting(t, key)?).is_absolute(),
            "agent setting {key} must be absolute"
        );
        Ok(())
    };
    ensure!(
        setting(agent, "platform")? == platform(),
        "agent platform is not {}",
        platform()
    );
    absolute(agent, "lock")?;
    absolute(agent, "reboot")?;
    let units = agent
        .get("units")
        .and_then(|v| v.as_table())
        .context("missing agent units")?;
    for unit in units.values() {
        let unit = unit.as_table().context("invalid agent unit")?;
        for key in ["helper", "stage", "binary"] {
            absolute(unit, key)?;
        }
        setting(unit, "artifact")?;
        ensure!(
            unit.get("service").is_some_and(|v| v.is_bool()),
            "missing deploy setting service"
        );
    }
    Ok(units.keys().cloned().collect())
}

fn reviewed(host: &Host, policy: &Policy, what: &str) -> Result<String> {
    let bytes = image(&policy.path, Some(host.limits().program_mib))?;
    ensure!(
        bytes.len() <= 1 << 20 && digest(&bytes) == policy.sha256,
        "{what} digest mismatch"
    );
    String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("invalid {what}"))
}

/// Where a worker keeps its work, in the base.
pub(super) fn work_root(unit: &str) -> &'static str {
    if unit == "builder" { "build" } else { "test" }
}

fn arg(path: &Path) -> Result<String> {
    Ok(shell_quote(path.to_str().context("bad launch path")?))
}

impl Tree {
    pub(super) fn settings(&self, host: &Host, label: &str) -> Result<toml::Value> {
        // The bridge file is visible inside the role. Credentials belong
        // in the transport, never in a clone URL in this table.
        ensure!(
            self.clone_url.contains("{repo}")
                && !self.clone_url.contains(['?', '#', '\n', '\r'])
                && !self
                    .clone_url
                    .split_once("://")
                    .is_some_and(|(_, a)| a.split('/').next().is_some_and(|v| v.contains('@'))),
            "invalid public repository template"
        );
        let mut t = toml::Table::new();
        t.insert("host".into(), label.into());
        let work = if self.shared_places {
            PathBuf::from(crate::places::ROOT)
        } else {
            host.home.join(if host.home == host.base {
                "work"
            } else {
                "work/hgl-v3"
            })
        };
        t.insert("work_root".into(), work.display().to_string().into());
        t.insert("clone_url".into(), self.clone_url.clone().into());
        if let Some(prefix) = &self.branch_prefix {
            t.insert("branch_prefix".into(), prefix.clone().into());
        }
        Ok(t.into())
    }
}

impl Bundle {
    pub(super) fn role(
        &mut self,
        host: &Host,
        unit: &str,
        role: &str,
        input: &Program,
    ) -> Result<String> {
        let exe = host.base.join("services/bin").join(unit);
        self.program(exe.clone(), input)?;
        let args = if unit == "bridge" {
            "[ \"$#\" -eq 0 ] || exit 2"
        } else {
            ""
        };
        // The Mac bootstrap supplies an audited Git directory followed by
        // the system path. Keep that single prefix through bridge -> roles.
        let path = if host.home == host.base {
            let bin = arg(&host.commands().join("bin"))?;
            let local = arg(&host.home.join(".local/bin"))?;
            let mut cargo = arg(&host.home.join(".cargo/bin"))?;
            // As `mac::single_path` has it. A seat's own home has no toolchain.
            if host.role == Role::Single {
                cargo = format!("{}:{cargo}", arg(&host.home.join("toolchain/bin"))?);
            }
            format!(
                r#"bin={bin}
gitdir=
case "${{PATH-}}" in
    "$bin":*) gitdir=${{PATH#*:}}; gitdir=${{gitdir%%:*}} ;;
    /*:{SYSTEM_PATH}) gitdir=${{PATH%:{SYSTEM_PATH}}} ;;
esac
{git}
export PATH="$bin:${{gitdir:+$gitdir:}}{SYSTEM_PATH}":{local}:{cargo}"#,
                git = mac::GIT_CHECK,
            )
        } else {
            format!("export PATH={}", shell_quote(&service_path(&host.home)))
        };
        // Bridge state stays private even when its roles share checkouts.
        let mask = if unit == "roles" && crate::places::shared(host) {
            "007"
        } else {
            "077"
        };
        let script = format!(
            "#!/bin/sh\nset -eu\n{args}\numask {mask}\nexport HGL_AI_HOST_FILE={}\n{path}\nexec {} \"$@\"\n",
            arg(&host.file)?,
            arg(&exe)?
        );
        self.add(
            host.base.join("bin").join(unit),
            Input::Script(script.clone()),
        )?;
        if role != unit {
            self.add(
                host.base.join("bin").join(role),
                Input::Script(script.clone()),
            )?;
        }
        Ok(digest(script.as_bytes()))
    }

    /// Whether the files added from here on may replace staged ones.
    pub(super) fn replacing(&mut self, on: bool) {
        self.1.on = on;
    }

    // Paths alone: the key stays where only the service login reads it.
    pub(super) fn operator(&mut self, host: &Host, endpoint: &str) -> Result<()> {
        let mut hub = toml::Table::new();
        hub.insert("url".into(), endpoint.into());
        let key = host.credentials().join("operator.cred");
        hub.insert("credential".into(), key.display().to_string().into());
        let mut file = toml::Table::new();
        // The builder's and the tester's commands read the common table.
        file.insert("hub".into(), hub.clone().into());
        for unit in ["rules", "state", "usage", "lander"] {
            let own = toml::Table::from_iter([("hub".to_owned(), hub.clone().into())]);
            file.insert(unit.into(), own.into());
        }
        self.add(
            host.base.join(OPERATOR),
            Input::Text(toml::to_string(&file)?),
        )
    }

    /// Other text for settings that are staged already.
    pub(super) fn settings(files: impl Iterator<Item = (PathBuf, String)>) -> Result<Self> {
        let mut bundle = Self::default();
        bundle.replacing(true);
        for (path, text) in files {
            bundle.add(path, Input::Text(text))?;
        }
        Ok(bundle)
    }

    pub(super) fn holds(&self, path: &Path) -> bool {
        self.0.contains_key(path)
    }

    fn add(&mut self, dest: PathBuf, input: Input) -> Result<()> {
        if self.1.on {
            self.1.files.insert(dest.clone());
        }
        ensure!(
            self.0.insert(dest, input).is_none(),
            "duplicate destination"
        );
        Ok(())
    }

    pub(super) fn program(&mut self, dest: PathBuf, p: &Program) -> Result<()> {
        self.add(dest, Input::Program(p.path.clone(), p.sha256.clone()))
    }

    /// The program that a pair had, from where root keeps it.
    pub(super) fn adopted(&mut self, dest: PathBuf, from: &Path, sha256: &str) -> Result<()> {
        self.add(dest, Input::Program(from.into(), sha256.into()))
    }

    pub(super) fn cli(&mut self, host: &Host, program: &Program) -> Result<String> {
        let cli = host.commands().join("bin/hgl-ai");
        self.program(cli.clone(), program)?;
        let wrapper = format!("#!/bin/sh\nset -eu\nexec {} \"$@\"\n", arg(&cli)?);
        let sha = digest(wrapper.as_bytes());
        self.add(host.base.join("bin/hgl-ai"), Input::Script(wrapper))?;
        Ok(sha)
    }

    pub(super) fn command(
        &mut self,
        host: &Host,
        name: &str,
        manifest: String,
        p: &Program,
    ) -> Result<()> {
        let root = host.commands();
        let unit = root.join("units").join(name);
        let exe = unit.join(format!("bin/hgl-ai-{name}"));
        if name == "tree" && crate::places::shared(host) {
            let program = unit.join("bin/tree");
            self.program(program.clone(), p)?;
            self.add(
                exe.clone(),
                Input::Script(format!(
                    "#!/bin/sh\nset -eu\numask 007\nexec {} \"$@\"\n",
                    arg(&program)?
                )),
            )?;
        } else {
            self.program(exe.clone(), p)?;
        }
        self.add(unit.join("unit.toml"), Input::Text(manifest))?;
        // CLI dispatch already supplies the group. Only direct callers
        // need these prefixes. Checks takes the operation as its first word.
        if matches!(name, "cap" | "tree") {
            self.add(
                root.join("bin").join(name),
                Input::Script(format!(
                    "#!/bin/sh\nset -eu\nexec {} {name} \"$@\"\n",
                    arg(&exe)?
                )),
            )?;
        } else if name == "checks" {
            self.program(root.join("bin").join(name), p)?;
        }
        Ok(())
    }

    pub(super) fn skill(&mut self, host: &Host, name: &str, policy: &Policy) -> Result<()> {
        ensure!(is_host(name), "invalid skill name");
        self.add(
            host.commands().join("skills").join(name).join("SKILL.md"),
            Input::Text(reviewed(host, policy, "skill")?),
        )
    }

    // Deploy resolves an order's version to `<commit>/<unit>/unit.toml` and a
    // package's inputs to `<commit>/release/release.toml` below one root.
    pub(super) fn manifests(
        &mut self,
        host: &Host,
        versions: &BTreeMap<String, BTreeMap<String, Policy>>,
    ) -> Result<()> {
        for (version, files) in versions {
            ensure!(
                is_head(version) && !files.is_empty(),
                "invalid manifest version"
            );
            ensure!(
                files.contains_key("release/unit.toml") == files.contains_key(RELEASE_LIST),
                "stage the release manifest and list together"
            );
            for (name, policy) in files {
                let text = reviewed(host, policy, "manifest")?;
                if name == RELEASE_LIST {
                    let list: toml::Table = toml::from_str(&text)
                        .map_err(|_| anyhow::anyhow!("invalid release list"))?;
                    ensure!(
                        crate::reader::accepts(
                            "file.release.release.v1",
                            &serde_json::to_value(list)?
                        ),
                        "invalid release list"
                    );
                } else {
                    ensure!(
                        *name == format!("{}/unit.toml", unit_manifest(&text)?.name),
                        "manifest does not match its unit"
                    );
                }
                self.add(
                    host.base.join(MANIFESTS).join(version).join(name),
                    Input::Text(text),
                )?;
            }
        }
        Ok(())
    }

    // Refuse a version nobody reviewed. An interrupted stage leaves files
    // without pins, which its retry supplies again, and temporary names.
    pub(super) fn reconcile(&self, host: &Host, settings: &Settings) -> Result<()> {
        let root = host.base.join(MANIFESTS);
        match root.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            found => found?,
        };
        let entries = |dir: &Path| -> Result<Vec<PathBuf>> {
            host.managed
                .dir(dir)
                .context("unsafe manifest archive entry")?;
            fs::read_dir(dir)?.map(|e| Ok(e?.path())).collect()
        };
        for version in entries(&root)? {
            for unit in entries(&version)? {
                for file in entries(&unit)? {
                    let name = file.file_name().and_then(|v| v.to_str());
                    let key = file.strip_prefix(&host.home)?.to_str();
                    ensure!(
                        name.is_some_and(|v| v.starts_with(".hgl-v3-"))
                            || self.0.contains_key(&file)
                            || key.is_some_and(|key| settings.files.contains_key(key)),
                        "unreviewed archived manifest {:?}",
                        file.strip_prefix(&root)?
                    );
                }
                host.managed.release_below(&root);
            }
            host.managed.release_below(&root);
        }
        Ok(())
    }

    // Readers staged before the archive existed have no location, and new
    // versions alone would not reach them. Supply it with everything else
    // unchanged. A location set by hand moves only with its own profile.
    pub(super) fn locate_readers(&mut self, host: &Host, settings: &Settings) -> Result<()> {
        for app in READERS {
            let path = reader_file(host, app);
            if !settings.program.contains_key(app) || self.0.contains_key(&path) {
                continue;
            }
            if located(host, app)? {
                continue;
            }
            let mut cfg = reader_settings(host, app)?;
            ensure!(
                location(&cfg).is_none(),
                "{app} reads manifests elsewhere, stage its program again without that setting"
            );
            let table = cfg
                .get_mut("deploy")
                .and_then(|v| v.as_table_mut())
                .context("invalid service file")?;
            table.insert(
                MANIFESTS.into(),
                host.base.join(MANIFESTS).display().to_string().into(),
            );
            // On a Mac the agent has the name of the bootstrap's job.
            if is_agent(app) || host.role == Role::Seat {
                self.check_agent(host, settings, table)?;
            }
            self.add(path, Input::Text(toml::to_string(&cfg)?))?;
        }
        Ok(())
    }

    fn check_agent(&self, host: &Host, settings: &Settings, table: &toml::Table) -> Result<()> {
        check_deploy(table)?;
        for unit in agent_units(table)? {
            ensure!(
                self.archived(host, settings, &unit)?,
                "no archived {} manifest for {unit}",
                platform()
            );
        }
        Ok(())
    }

    pub(super) fn has_manifests(&self, host: &Host, settings: &Settings) -> bool {
        let root = host.base.join(MANIFESTS);
        let staged = settings.files.keys().map(|key| host.home.join(key));
        self.0
            .keys()
            .cloned()
            .chain(staged)
            .any(|path| path.starts_with(&root))
    }

    // Look at this input and at versions staged before it.
    fn archived(&self, host: &Host, settings: &Settings, unit: &str) -> Result<bool> {
        let root = host.base.join(MANIFESTS);
        let staged = settings.files.keys().map(|key| host.home.join(key));
        for path in self.0.keys().cloned().chain(staged) {
            let dir = path.parent().and_then(Path::file_name);
            if !path.starts_with(&root)
                || !path.ends_with("unit.toml")
                || dir.is_none_or(|name| name != unit)
            {
                continue;
            }
            let text = match self.0.get(&path) {
                Some(Input::Text(text)) => text.clone(),
                _ => host
                    .managed
                    .read(&path)?
                    .context("missing staged manifest")?,
            };
            host.managed.release_below(&root);
            if unit_manifest(&text)?
                .platforms
                .iter()
                .any(|p| p == platform())
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(super) fn service(
        &mut self,
        host: &Host,
        s: &Stage,
        role: &str,
        name: &str,
        p: &Program,
        settings: &mut Settings,
    ) -> Result<()> {
        let root = host.base.join("services");
        let bin = host.commands().join("bin");
        let app = local_service(name, role);
        let config = root.join(format!("{app}.toml"));
        let exe = root.join("bin").join(app);
        let credential = host.credentials().join(format!("{role}.cred"));
        let mut cfg = toml::Table::new();
        let mut table = p.settings.clone();
        let mut hub = toml::Table::new();
        hub.insert("url".into(), s.endpoint.clone().into());
        hub.insert("credential".into(), credential.display().to_string().into());
        let mut set = |key: &str, v: toml::Value| -> Result<()> {
            ensure!(
                table.insert(key.into(), v).is_none(),
                "reserved service setting {key}"
            );
            Ok(())
        };
        let mut env = String::new();
        let agent = is_agent(role);
        let args = crate::pair::arguments(if agent { crate::hub::AGENT } else { app });
        match name {
            "builder" | "tester" => {
                let tree = s.tree.as_ref().context("missing tree settings")?;
                cfg.insert("tree".into(), tree.settings(host, &s.host)?);
                cfg.insert("hub".into(), hub.into());
                let builder = name == "builder";
                let work = host.base.join(work_root(name));
                host.managed.dir(&work)?;
                files::directory(&work, false)?;
                set("host", s.host.clone().into())?;
                set("root", work.display().to_string().into())?;
                let contracts = match settings.contracts.get(name) {
                    Some(sha) => mac::contracts_at(&host.base, sha),
                    None => host.base.join("contracts"),
                };
                set("contracts", contracts.display().to_string().into())?;
                set("tree", bin.join("tree").display().to_string().into())?;
                env = format!("export HGL_AI_CAP={}\n", arg(&bin.join("cap"))?);
                if builder {
                    set("checks", bin.join("checks").display().to_string().into())?;
                    ensure!(
                        p.settings
                            .get("toolchain")
                            .and_then(|v| v.as_str())
                            .is_some_and(|v| !v.trim().is_empty())
                            && !p.settings.contains_key("remote"),
                        "local toolchain required"
                    );
                }
            }
            "deploy" => {
                set("host", s.host.clone().into())?;
                set(
                    "contracts",
                    host.base.join("contracts").display().to_string().into(),
                )?;
                set("hub", s.endpoint.clone().into())?;
                set("credential", credential.display().to_string().into())?;
                set(
                    "manifests",
                    host.base.join(MANIFESTS).display().to_string().into(),
                )?;
                if agent {
                    ensure!(!p.settings.contains_key("signer"), "agent cannot sign");
                    self.check_agent(host, settings, &p.settings)?;
                } else {
                    check_deploy(&p.settings)?;
                    setting(&p.settings, "signer")?;
                }
            }
            _ => {
                set("hub", hub.into())?;
                if crate::doctor::POLICY_READERS.contains(&name) {
                    let policy = settings
                        .landing
                        .as_ref()
                        .context("missing reviewed landing policy")?;
                    let key = crate::doctor::policy_key(name);
                    set(key, policy.path.display().to_string().into())?;
                }
            }
        }
        cfg.insert(name.into(), table.into());
        self.add(config.clone(), Input::Text(toml::to_string(&cfg)?))?;
        self.program(exe.clone(), p)?;
        let path = if host.role.builds() {
            mac::environment(host)?
        } else {
            format!("export PATH={}", shell_quote(&service_path(&host.home)))
        };
        let prepare = if host.role.builds() && name == "tester" {
            mac::scratch_disk(&p.settings)?
        } else {
            String::new()
        };
        let launcher = format!(
            "#!/bin/sh\nset -eu\n[ \"$#\" -eq 0 ] || exit 2\numask 077\nexport HGL_AI_HOST_FILE={}\n{env}{path}\n{prepare}exec {}{args}\n",
            arg(&config)?,
            arg(&exe)?
        );
        let hash = digest(launcher.as_bytes());
        self.add(host.base.join("bin").join(app), Input::Script(launcher))?;
        settings.program.insert(app.to_owned(), hash);
        Ok(())
    }

    #[cfg(all(test, feature = "integration"))]
    fn install(self, host: &Host, s: &mut Settings) -> Result<()> {
        self.check(host, s)?.publish(host)
    }

    // Validate the entire input and existing targets before publication.
    // A retry reuses matching files.
    pub(super) fn check(self, host: &Host, s: &mut Settings) -> Result<Ready> {
        let archive = host.base.join(MANIFESTS);
        let has_manifests = self.has_manifests(host, s);
        let mut pending = vec![];
        let mut moved = BTreeMap::new();
        for (path, input) in self.0 {
            let relative = path.strip_prefix(&host.home)?;
            let mut dir = host.home.clone();
            for part in relative.parent().unwrap() {
                dir.push(part);
                if !dir.try_exists()? {
                    host.managed.mkdir(&dir)?;
                }
                host.managed.destination(&dir)?;
                if dir.starts_with(host.commands()) || dir.starts_with(host.base.join("services")) {
                    files::directory(&dir, false)?;
                }
            }
            let sha = match &input {
                Input::Program(src, sha) => {
                    ensure!(
                        digest(&image(src, Some(s.limits.program_mib))?) == *sha,
                        "reviewed digest mismatch"
                    );
                    sha.clone()
                }
                Input::Text(text) | Input::Script(text) => digest(text.as_bytes()),
            };
            let pin = Pin {
                sha,
                executable: !matches!(input, Input::Text(_)),
                next: None,
            };
            let key = relative.to_str().context("invalid destination")?.to_owned();
            if let Some(old) = s.files.insert(key.clone(), pin.clone())
                && old != pin
            {
                if self.1.files.contains(&path) && old.executable == pin.executable {
                    moved.insert(key, pin.sha);
                    pending.push((path, input));
                    continue;
                }
                ensure!(
                    relocated(host, &path, &input)?,
                    "staged artifact changed: {key}. To replace a program or its settings say replace = true in its table"
                );
                // Nothing to read at the new location yet. A repeated stage
                // leaves the reader as it is.
                if !has_manifests {
                    let app = path.file_stem().and_then(|v| v.to_str());
                    let current = reader_settings(host, app.context("invalid destination")?)?;
                    ensure!(
                        location(&current).is_none(),
                        "supply the reviewed manifests to move a deploy location set by hand"
                    );
                    s.files.insert(key, old);
                    continue;
                }
                moved.insert(key, pin.sha);
                pending.push((path, input));
                continue;
            }
            match path.symlink_metadata() {
                Ok(_) => pin.verify(&host.managed, &path)?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => pending.push((path, input)),
                Err(e) => return Err(e.into()),
            }
            host.managed.release_below(&archive);
        }
        Ok(Ready {
            pending,
            moved,
            program_mib: s.limits.program_mib,
        })
    }
}

// The one permitted change of a pinned file: where a deploy reader finds
// its manifests, with all its other settings equal.
fn relocated(host: &Host, path: &Path, input: &Input) -> Result<bool> {
    let Some(app) = READERS.iter().find(|app| path == reader_file(host, app)) else {
        return Ok(false);
    };
    let Input::Text(text) = input else {
        return Ok(false);
    };
    let mut old = reader_settings(host, app)?;
    let mut new: toml::Table = toml::from_str(text)?;
    for cfg in [&mut old, &mut new] {
        if let Some(table) = cfg.get_mut("deploy").and_then(|v| v.as_table_mut()) {
            table.remove(MANIFESTS);
        }
    }
    Ok(old == new)
}

#[cfg(test)]
thread_local! {
    /// The file before which a stage is cut off.
    pub static INTERRUPT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

/// Checked input still to be written, and the digests of pinned files it
/// replaces.
pub(super) struct Ready {
    pending: Vec<(PathBuf, Input)>,
    moved: BTreeMap<String, String>,
    /// The largest program that the stage takes.
    program_mib: u32,
}

impl Ready {
    pub(super) fn expect(&self, prior: &mut Settings) -> bool {
        for (key, sha) in &self.moved {
            if let Some(pin) = prior.files.get_mut(key) {
                pin.next = Some(sha.clone());
            }
        }
        !self.moved.is_empty()
    }

    /// Whether this puts a program or a launcher of `app` in its place.
    pub(super) fn launches(&self, host: &Host, app: &str) -> bool {
        let of = ["bin", "services/bin"].map(|dir| host.base.join(dir).join(app));
        self.pending.iter().any(|(path, _)| of.contains(path))
    }

    /// Whether this replaces a program or a launcher of the command `name`.
    pub(super) fn replaces_command(&self, host: &Host, name: &str) -> bool {
        let root = host.commands();
        let unit = root.join("units").join(name).join("bin");
        let of = [
            host.base.join("bin").join(name),
            root.join("bin").join(name),
        ];
        let mut moved = self.moved.keys().map(|key| host.home.join(key));
        moved.any(|path| of.contains(&path) || path.starts_with(&unit))
    }

    /// The services of which this replaces the program or its launcher, and
    /// those of which it replaces the settings.
    pub(super) fn replaced(&self, host: &Host) -> [Vec<&'static str>; 2] {
        let moved = |path: PathBuf| {
            let key = path.strip_prefix(&host.home).ok().and_then(|p| p.to_str());
            key.is_some_and(|key| self.moved.contains_key(key))
        };
        let of = |wanted: &dyn Fn(&str) -> bool| {
            let all = crate::hub::APPLICATIONS.iter().copied();
            all.filter(|app| wanted(app)).collect()
        };
        [
            of(&|app| {
                moved(host.base.join("services/bin").join(app))
                    || moved(host.base.join("bin").join(app))
            }),
            of(&|app| moved(reader_file(host, app))),
        ]
    }

    // The archive sorts before the services. No-argument launchers go last.
    pub(super) fn publish(self, host: &Host) -> Result<()> {
        let archive = host.base.join(MANIFESTS);
        let mut pending = self.pending;
        pending.sort_by_key(|(path, _)| path.starts_with(host.base.join("bin")));
        for (path, input) in pending {
            #[cfg(test)]
            if INTERRUPT.get().is_some_and(|name| path.ends_with(name)) {
                anyhow::bail!("interrupted");
            }
            let key = path.strip_prefix(&host.home)?.to_str();
            let replace = key.is_some_and(|key| self.moved.contains_key(key));
            let bytes = match input {
                Input::Text(text) => {
                    let previous = if replace {
                        host.managed.read(&path)?
                    } else {
                        None
                    };
                    host.managed.write(&path, &text, previous.as_deref())?;
                    host.managed.release_below(&archive);
                    continue;
                }
                Input::Program(src, sha) => {
                    let bytes = image(&src, Some(self.program_mib))?;
                    ensure!(digest(&bytes) == sha, "input changed during staging");
                    bytes
                }
                Input::Script(script) => script.into_bytes(),
            };
            put_file(
                &host.managed.destination(path.parent().unwrap())?,
                path.file_name().unwrap().to_str().unwrap(),
                &bytes,
                replace,
            )?;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub(super) struct Pin {
    sha: String,
    executable: bool,
    /// The replacement while its rename and this record can disagree.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next: Option<String>,
}
impl Pin {
    fn verify(&self, managed: &Managed, path: &Path) -> Result<()> {
        let sha = self.current(managed, path)?;
        ensure!(
            self.sha == sha || self.next.as_ref() == Some(&sha),
            "staged artifact drift"
        );
        Ok(())
    }

    fn current(&self, managed: &Managed, path: &Path) -> Result<String> {
        managed.dir(path.parent().context("missing parent")?)?;
        Ok(if self.executable {
            digest(&image(path, None)?)
        } else {
            digest(
                managed
                    .read(path)?
                    .context("missing private file")?
                    .as_bytes(),
            )
        })
    }
}

// After an interruption take the side of the rename that is on disk. Both
// were accepted when this host was opened.
//
// Returns the files of a replacement that did not end. Some may be old and
// some new, so only a stage that names them all again may go on.
pub(super) fn settle(host: &Host, settings: &mut Settings) -> Result<Vec<PathBuf>> {
    let mut open = vec![];
    for (key, pin) in &mut settings.files {
        if pin.next.is_some() {
            let path = host.home.join(key);
            // A deploy reader's new location is found again by itself.
            if !READERS.iter().any(|app| path == reader_file(host, app)) {
                open.push(path);
            }
            pin.sha = pin.current(&host.managed, &host.home.join(key))?;
            pin.next = None;
        }
    }
    Ok(open)
}

/// Whether one of the `known` changes, a file with its digest before and after, was cut
/// off. Refuse any other: only its own stage may go on with it.
pub(super) fn interrupted(
    host: &Host,
    settings: &Settings,
    known: &[(&Path, [String; 2])],
) -> Result<bool> {
    let mut open = false;
    for (key, pin) in &settings.files {
        let Some(next) = &pin.next else { continue };
        let path = host.home.join(key);
        let sides = [&pin.sha, next];
        ensure!(
            known
                .iter()
                .any(|(file, both)| *file == path && both.iter().all(|sha| sides.contains(&sha))),
            "a replacement was interrupted. Repeat its stage first"
        );
        open = true;
    }
    Ok(open)
}

pub(super) fn verify(
    managed: &Managed,
    base: &Path,
    home: &Path,
    settings: &Settings,
) -> Result<()> {
    let archive = base.join(MANIFESTS);
    for (path, pin) in &settings.files {
        let p = Path::new(path);
        ensure!(
            p.components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
            "unsafe staged path"
        );
        pin.verify(managed, &home.join(p))?;
        managed.release_below(&archive);
    }
    Ok(())
}

#[cfg(all(test, feature = "integration"))]
pub(crate) mod fixtures {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::process::{Command, ExitStatus};

    /// Runs a fixture program to its exit status. A program exec'd while any process
    /// holds it open for writing fails with ETXTBSY before it runs: a sibling test's
    /// fork can inherit the descriptor these fixtures or `Bundle::install` used to
    /// write it, until that child execs (hgl-ai#1083, #1961). Nothing ran, so a retry
    /// is side-effect-free; the failed exec and a yield are the pacing, not a clock.
    pub(in crate::client) trait Run {
        fn run(&mut self) -> std::io::Result<ExitStatus>;
    }

    impl Run for Command {
        fn run(&mut self) -> std::io::Result<ExitStatus> {
            let mut busy = None;
            for _ in 0..200 {
                match self.status() {
                    Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                        busy = Some(e);
                        std::thread::yield_now();
                    }
                    other => return other,
                }
            }
            Err(busy.unwrap_or_else(|| std::io::Error::other("busy")))
        }
    }

    fn shared_host(dir: &OwnedDir) -> Result<Host> {
        let home = dir.path().canonicalize()?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        for sub in ["bin", "logins", "queue-bridge"] {
            files::directory(&home.join(sub), true)?;
        }
        let mut host = Host::open_at(home.clone(), true)?;
        host.tables = toml::from_str(&format!("[tree]\nwork_root='{}'", crate::places::ROOT))?;
        Ok(host)
    }

    #[test]
    fn shared_turns_exchange_nested_sources_and_keep_private_commands_private() -> Result<()> {
        let dir = OwnedDir::new("handoff")?;
        let host = shared_host(&dir)?;
        let mut bundle = Bundle::default();
        for (name, script) in [
            (
                "roles",
                "#!/bin/sh\nset -eu\nmkdir \"$1\"\nprintf bridge > \"$1/source\"\n",
            ),
            (
                "bridge",
                "#!/bin/sh\nset -eu\n[ \"$(cat nested/source)\" = turn ]\nprintf resumed >> nested/source\n: > \"$PRIVATE\"\n",
            ),
        ] {
            let path = host.home.join(name);
            fs::write(&path, script)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            bundle.role(
                &host,
                name,
                name,
                &Program {
                    includes: vec![],
                    replace: false,
                    path,
                    manifest: "unit.toml".into(),
                    sha256: digest(script.as_bytes()),
                    settings: toml::Table::new(),
                },
            )?;
        }
        bundle.install(&host, &mut Settings::default())?;
        // Keep the checkout outside both homes. With one test UID, check
        // inherited group and modes independently of owner access.
        let places = OwnedDir::new("places")?;
        let root = places.path().canonicalize()?;
        let gid = unsafe { libc::getegid() };
        std::os::unix::fs::chown(&root, None, Some(gid))?;
        fs::set_permissions(
            &root,
            fs::Permissions::from_mode(crate::places::REGISTRY_MODE),
        )?;
        let checkout = root.join("checkout");
        assert!(
            Command::new(host.base.join("bin/roles"))
                .arg(&checkout)
                .run()?
                .success()
        );
        let further = OwnedDir::new("further")?;
        let peer = further.path().canonicalize()?;
        fs::set_permissions(&peer, fs::Permissions::from_mode(0o700))?;
        files::directory(&peer.join("bin"), true)?;
        for (name, data, mode) in [
            ("host.toml", "fixture", 0o600),
            ("bin/seat-claude", "#!/bin/sh\n: > private\n", 0o700),
            (
                "bin/confined-turn",
                "#!/bin/sh\nset -eu\ncd \"$3\"\n[ \"$(cat source)\" = bridge ]\nprintf changed >> source\nmkdir nested\nprintf turn > nested/source\n",
                0o700,
            ),
        ] {
            fs::write(peer.join(name), data)?;
            fs::set_permissions(peer.join(name), fs::Permissions::from_mode(mode))?;
        }
        assert!(
            crate::further::target(&peer, "claude", true)?
                .arg("run")
                .arg(&checkout)
                .run()?
                .success()
        );
        assert!(
            crate::further::target(&peer, "claude", false)?
                .arg("usage")
                .run()?
                .success()
        );
        assert!(
            Command::new(host.base.join("bin/bridge"))
                .current_dir(&checkout)
                .env("PRIVATE", host.home.join("private"))
                .run()?
                .success()
        );
        for home in [&host.home, &peer] {
            assert_eq!(home.join("private").metadata()?.mode() & 0o777, 0o600);
        }
        let nested = File::open(checkout.join("nested"))?;
        crate::places::check_source(&File::open(&checkout)?, gid, b"bridgechanged")?;
        crate::places::check_source(&nested, gid, b"turnresumed")?;
        fs::set_permissions(
            checkout.join("nested/source"),
            fs::Permissions::from_mode(0o600),
        )?;
        assert!(crate::places::check_source(&nested, gid, b"turnresumed").is_err());
        Ok(())
    }

    #[test]
    fn shared_tree_launchers_create_group_writable_places() -> Result<()> {
        let dir = OwnedDir::new("shared-tree")?;
        let host = shared_host(&dir)?;
        let home = &host.home;
        let code = "#!/bin/sh\nset -eu\n[ \"$1\" = tree ]\nmkdir \"$2\"\n: > \"$2/file\"\n";
        let path = home.join("played-tree");
        fs::write(&path, code)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let p = Program {
            includes: vec![],
            replace: false,
            path,
            manifest: "unit.toml".into(),
            sha256: digest(code.as_bytes()),
            settings: toml::Table::new(),
        };
        let mut bundle = Bundle::default();
        bundle.command(&host, "tree", "name='tree'".into(), &p)?;
        bundle.install(&host, &mut Settings::default())?;
        for (name, path) in [
            ("direct", "bin/tree"),
            ("cli", "units/tree/bin/hgl-ai-tree"),
        ] {
            let mut cmd = Command::new(host.commands().join(path));
            if name == "cli" {
                cmd.arg("tree");
            }
            let place = home.join(name);
            assert!(cmd.arg(&place).run()?.success());
            assert_eq!(place.metadata()?.mode() & 0o777, 0o770);
            assert_eq!(place.join("file").metadata()?.mode() & 0o777, 0o660);
        }
        Ok(())
    }

    #[test]
    fn zero_arg_workers_get_distinct_hub_settings_and_direct_tools() -> Result<()> {
        stage_workers(&crate::hub::contracts()?)?;
        Ok(())
    }

    fn fixture_key() -> String {
        Credential::generate("deploy").unwrap().public_key()
    }

    // Every field deploy requires of an agent (units/deploy/src/local.rs).
    fn agent_profile(platform: &str) -> String {
        format!(
            "repo='example'\n[keys]\ninstall=['{key}']\nrestart=[]\n[agent]\nplatform='{platform}'\nlock='/fixture/lock'\nreboot='/fixture/reboot'\n[agent.units.tree]\nhelper='/fixture/helper'\nstage='/fixture/stage'\nbinary='/fixture/tree'\nartifact='compile/hgl-ai-tree'\nservice=false\n",
            key = fixture_key(),
        )
    }

    // An archive batch that would make the host file unreadable is refused
    // before any of it is published. The last good generation still opens.
    #[test]
    fn a_host_record_over_its_read_limit_is_refused_before_publication() -> Result<()> {
        let dir = OwnedDir::new("record-limit")?;
        let host = shared_host(&dir)?;
        let home = host.home.clone();
        drop(host);
        let text = format!("name='tree'\njob='x'\nplatforms=['{}']\n", platform());
        let path = home.join("reviewed");
        fs::write(&path, &text)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let versions = |range: std::ops::Range<u32>| {
            range
                .map(|n| {
                    let files = BTreeMap::from([(
                        "tree/unit.toml".to_owned(),
                        Policy {
                            path: path.clone(),
                            sha256: digest(text.as_bytes()),
                        },
                    )]);
                    (format!("{n:040x}"), files)
                })
                .collect::<BTreeMap<_, _>>()
        };
        let stage = |range, limit: Option<usize>| -> Result<()> {
            let mut host = Host::open_at(home.clone(), true)?;
            if let Some(limit) = limit {
                host.record_limit = limit;
            }
            let mut settings: Settings = match host.tables.get("install") {
                Some(v) => v.clone().try_into()?,
                None => Settings::default(),
            };
            let mut bundle = Bundle::default();
            bundle.manifests(&host, &versions(range))?;
            bundle.reconcile(&host, &settings)?;
            let ready = bundle.check(&host, &mut settings)?;
            host.preflight(&settings)?;
            ready.publish(&host)?;
            host.save(&settings)
        };
        stage(0..2, None)?;
        let file = home.join("host.toml");
        let good = fs::read_to_string(&file)?;
        let e = stage(2..40, Some(good.len() + 1024)).unwrap_err();
        assert!(e.to_string().contains("host file would exceed"), "{e}");
        assert_eq!(fs::read_to_string(&file)?, good);
        let archive = home.join(MANIFESTS);
        let published = fs::read_dir(&archive)?
            .filter(|v| v.as_ref().unwrap().path().join("tree/unit.toml").exists())
            .count();
        assert_eq!(published, 2);
        let host = Host::open_at(home.clone(), true)?;
        let settings: Settings = host.tables["install"].clone().try_into()?;
        host.check_manifests(&settings)?;
        drop(host);
        // The same versions in smaller batches.
        stage(2..20, None)?;
        stage(20..40, None)?;
        assert_eq!(fs::read_dir(&archive)?.count(), 40);
        Ok(())
    }

    // Stop a reader's move after each durable step and open the host again.
    #[test]
    fn readers_without_a_location_move_across_restarts() -> Result<()> {
        let s: Stage = toml::from_str(
            "host='two'\nmachine='test'\nuser='worker'\nendpoint='nats://127.0.0.1:4222'\n",
        )?;
        for app in READERS {
            let dir = OwnedDir::new("reader-move")?;
            let mut host = shared_host(&dir)?;
            let home = host.home.clone();
            let write = |name: &str, text: &str| -> Result<PathBuf> {
                let path = home.join(name);
                fs::write(&path, text)?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
                Ok(path)
            };
            let code = "#!/bin/sh\nexit 0\n";
            let text = format!("name='tree'\njob='x'\nplatforms=['{}']\n", platform());
            let versions = BTreeMap::from([(
                "a".repeat(40),
                BTreeMap::from([(
                    "tree/unit.toml".to_owned(),
                    Policy {
                        path: write("reviewed", &text)?,
                        sha256: digest(text.as_bytes()),
                    },
                )]),
            )]);
            let program = Program {
                includes: vec![],
                replace: false,
                path: write("entry", code)?,
                manifest: "unit.toml".into(),
                sha256: digest(code.as_bytes()),
                settings: {
                    let signer = if app == "deploy" {
                        "signer='/fixture/signer'\n"
                    } else {
                        ""
                    };
                    toml::from_str(&format!("{signer}{}", agent_profile(platform())))?
                },
            };
            // The file as staged before the archive existed.
            let file = reader_file(&host, app);
            let mut settings = Settings::default();
            let mut bundle = Bundle::default();
            bundle.manifests(&host, &versions)?;
            bundle.service(&host, &s, app, "deploy", &program, &mut settings)?;
            bundle
                .0
                .retain(|path, _| !path.starts_with(home.join(MANIFESTS)));
            let Some(Input::Text(old)) = bundle.0.get_mut(&file) else {
                anyhow::bail!("missing service text")
            };
            let mut cfg: toml::Table = toml::from_str(old)?;
            let wanted = old.clone();
            cfg["deploy"].as_table_mut().unwrap().remove(MANIFESTS);
            *old = toml::to_string(&cfg)?;
            let old = old.clone();
            bundle.install(&host, &mut settings)?;
            host.save(&settings)?;
            drop(host);

            let open = || Host::open_at(home.clone(), true);
            for step in ["announced", "published", "saved", "repeated"] {
                let mut host = open()?;
                let mut settings: Settings = host.tables["install"].clone().try_into()?;
                settle(&host, &mut settings)?;
                let prior = (host.tables.clone(), settings.clone());
                let mut bundle = Bundle::default();
                bundle.manifests(&host, &versions)?;
                bundle.reconcile(&host, &settings)?;
                bundle.locate_readers(&host, &settings)?;
                let ready = bundle.check(&host, &mut settings)?;
                host.announce(prior, &ready)?;
                if step == "announced" {
                    assert_eq!(fs::read_to_string(&file)?, old);
                    drop(host);
                    // Only the announced replacement is accepted.
                    write(file.strip_prefix(&home)?.to_str().unwrap(), "changed")?;
                    assert!(open().is_err());
                    write(file.strip_prefix(&home)?.to_str().unwrap(), &old)?;
                    continue;
                }
                ready.publish(&host)?;
                assert_eq!(fs::read_to_string(&file)?, wanted);
                if step != "published" {
                    host.save(&settings)?;
                    host.check_manifests(&settings)?;
                }
            }
            let host = open()?;
            let settings: Settings = host.tables["install"].clone().try_into()?;
            assert!(settings.files.values().all(|pin| pin.next.is_none()));
            drop(host);
            write(file.strip_prefix(&home)?.to_str().unwrap(), &old)?;
            assert!(open().is_err());
        }
        Ok(())
    }

    // A seat home without a hub, as on a remote host. Resolve the version as
    // deploy does. tests/integration.rs starts a played agent from its launcher.
    #[test]
    fn remote_agent_settings_resolve_the_manifest_of_an_exact_version() -> Result<()> {
        let dir = OwnedDir::new("remote-agent")?;
        let host = shared_host(&dir)?;
        let home = &host.home;
        let input = |name: &str, text: &str| -> Result<Policy> {
            let path = home.join(name);
            fs::write(&path, text)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            Ok(Policy {
                path,
                sha256: digest(text.as_bytes()),
            })
        };
        let manifest = |platform: &str| format!("name='tree'\njob='x'\nplatforms=['{platform}']\n");
        let code = "#!/bin/sh\nexit 0\n";
        let entry = input("played-agent", code)?;
        let agent = |settings: &str| -> Result<Program> {
            Ok(Program {
                includes: vec![],
                replace: false,
                path: entry.path.clone(),
                manifest: "unit.toml".into(),
                sha256: entry.sha256.clone(),
                settings: toml::from_str(settings)?,
            })
        };
        let s: Stage = toml::from_str(
            "host='two'\nmachine='test'\nuser='worker'\nendpoint='nats://127.0.0.1:4222'\n",
        )?;
        let good = input("good", &manifest(platform()))?;
        let foreign = input("foreign", &manifest("windows-x86_64"))?;
        let version = "a".repeat(40);
        let archive = |policy: &Policy| {
            BTreeMap::from([(
                version.clone(),
                BTreeMap::from([("tree/unit.toml".to_owned(), policy.clone())]),
            )])
        };
        let profile = agent_profile(platform());
        let profile = profile.as_str();
        let mut settings = Settings::default();
        let mut stage = |bundle: &mut Bundle, text: &str| -> Result<()> {
            bundle.service(
                &host,
                &s,
                "deploy-agent",
                "deploy",
                &agent(text)?,
                &mut settings,
            )
        };
        // Neither a missing manifest nor one for another platform will do.
        let mut refused = |bundle: &mut Bundle, text: &str, reason: &str| {
            let e = stage(bundle, text).expect_err(text).to_string();
            assert!(e.contains(reason), "{reason}: {e}");
        };
        refused(&mut Bundle::default(), profile, "manifest for tree");
        let mut bundle = Bundle::default();
        bundle.manifests(&host, &archive(&foreign))?;
        refused(&mut bundle, profile, "manifest for tree");
        // The archive holds this platform, which is not what deploy would report.
        let key = profile.split("install=['").nth(1).unwrap()[..56].to_owned();
        let other = agent_profile("linux-riscv");
        for (text, reason) in [
            (other.as_str(), "agent platform is not"),
            (
                profile.split("[agent]").next().unwrap(),
                "missing agent settings",
            ),
            (
                &profile.replace("repo='example'\n", ""),
                "missing deploy setting repo",
            ),
            (
                &profile.replace("install=", "# "),
                "missing deploy setting keys.install",
            ),
            (
                &profile.replace("install=['U", "install=['S"),
                "needs public user keys",
            ),
            (
                // One character changed, so only the checksum differs.
                &{
                    let last = if key.ends_with('A') { "B" } else { "A" };
                    profile.replace(&key, &format!("{}{last}", &key[..55]))
                },
                "needs public user keys",
            ),
            (
                &profile.replace("restart=[]", "restart=[]\nrestarts=[]"),
                "install and restart only",
            ),
            (
                &profile.replace("restart=[]", &format!("restart=['{key}']")),
                "keys overlap",
            ),
            (
                profile.split("[agent.units").next().unwrap(),
                "missing agent units",
            ),
            (
                &profile.replace("/fixture/helper", "helper"),
                "helper must be absolute",
            ),
            (
                &profile.replace("service=false\n", ""),
                "deploy setting service",
            ),
        ] {
            let mut bundle = Bundle::default();
            bundle.manifests(&host, &archive(&good))?;
            refused(&mut bundle, text, reason);
        }
        for (setting, reason) in [
            ("signer='/key'\n", "agent cannot sign"),
            ("manifests='/elsewhere'\n", "reserved service setting"),
        ] {
            let mut bundle = Bundle::default();
            bundle.manifests(&host, &archive(&good))?;
            refused(&mut bundle, &format!("{setting}{profile}"), reason);
        }
        let mut bundle = Bundle::default();
        bundle.manifests(&host, &archive(&good))?;
        stage(&mut bundle, profile)?;
        bundle.install(&host, &mut settings)?;

        let cfg: toml::Table = toml::from_str(&fs::read_to_string(
            home.join("services/deploy-agent.toml"),
        )?)?;
        assert_eq!(cfg["deploy"]["host"].as_str(), Some("two"));
        assert_eq!(
            cfg["deploy"]["credential"].as_str(),
            home.join("credentials/deploy-agent.cred").to_str()
        );
        assert!(fs::read_to_string(home.join("bin/deploy-agent"))?.ends_with(" agent\n"));
        let read = |version: &str| {
            let root = Path::new(cfg["deploy"]["manifests"].as_str().unwrap());
            fs::read_to_string(root.join(version).join("tree/unit.toml"))
        };
        assert_eq!(read(&version)?, manifest(platform()));
        assert!(read(&"b".repeat(40)).is_err());
        // A later stage finds versions already in place.
        assert!(Bundle::default().archived(&host, &settings, "tree")?);
        assert!(!Bundle::default().archived(&host, &settings, "cap")?);
        Ok(())
    }

    pub(crate) fn stage_workers(layout: &hgl_ai_kit::testing::layout::Layout) -> Result<Settings> {
        let dir = OwnedDir::new("worker-entry")?;
        let home = dir.path().canonicalize()?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        let base = home.join("service");
        for p in ["", "build", "test", "bin", "nats"] {
            files::directory(&base.join(p), true)?;
        }
        let conf = base.join("nats/nats.conf");
        fs::write(&conf, "http: \"127.0.0.1:8323\"\n")?;
        fs::set_permissions(&conf, fs::Permissions::from_mode(0o600))?;
        let host = Host {
            file: base.join("host.toml"),
            base: base.clone(),
            role: Role::Hub,
            home: home.clone(),
            managed: Managed::new(&home, home.metadata()?.uid()),
            _lock: files::DirectoryLock::acquire(File::open(&base)?)?,
            previous: None,
            tables: toml::Table::new(),
            record_limit: crate::managed::READ_LIMIT,
            expired: Default::default(),
        };
        let settings = install_workers(host, layout)?;
        let file = base.join("host.toml");
        let seat = fs::read_to_string(file)?;
        let managed = Managed::new(&home, home.metadata()?.uid());
        fs::write(base.join("services/tester.toml"), "unexpected")?;
        assert!(verify_host(&managed, &base, &home, Some(&seat)).is_err());
        Ok(settings)
    }

    pub(crate) fn install_workers(
        mut host: Host,
        layout: &hgl_ai_kit::testing::layout::Layout,
    ) -> Result<Settings> {
        let home = host.home.clone();
        let base = host.base.clone();
        let principal = |unit: &str| {
            if layout
                .units
                .iter()
                .find(|u| u.unit == unit)
                .unwrap()
                .per_host
            {
                format!("{unit}.one")
            } else {
                unit.to_string()
            }
        };
        let s: Stage = toml::from_str(
            "host='one'\nmachine='test'\nuser='worker'\nendpoint='nats://127.0.0.1:4222'\n[program]\n[tree]\nclone_url='https://example.invalid/{repo}'\n",
        )?;
        let mut settings = Settings {
            host: s.host.clone(),
            ..Settings::default()
        };
        let mut bundle = Bundle::default();
        let input = |unit: &str, code: &str| -> Result<Program> {
            let path = home.join(unit);
            fs::write(&path, code)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            Ok(Program {
                includes: vec![],
                replace: false,
                path,
                manifest: "unit.toml".into(),
                sha256: digest(code.as_bytes()),
                settings: toml::Table::new(),
            })
        };
        for (tool, words) in [
            ("cap", "cap 2G -- true"),
            ("tree", "tree list --json"),
            ("checks", "change"),
        ] {
            let p = input(tool, &format!("#!/bin/sh\n[ \"$*\" = '{words}' ]\n"))?;
            bundle.command(&host, tool, format!("name='{tool}'"), &p)?;
        }
        for (unit, group) in [("builder", "builder"), ("tester", "test")] {
            let code = format!(
                r#"#!/bin/sh
set -eu
[ "$#" = 2 ] && [ "$1" = {group} ] && [ "$2" = serve ] || exit 1
[ "$HGL_AI_HOST_FILE" = "$EXPECTED_FILE" ]
"$HGL_AI_CAP" 2G -- true
tree list --json
if [ "$1" = builder ]; then checks change; fi
"#
            );
            let mut p = input(unit, &code)?;
            if unit == "builder" {
                p.settings.insert("toolchain".into(), "fixture".into());
            }
            let principal = principal(unit);
            bundle.service(&host, &s, &principal, unit, &p, &mut settings)?;
        }
        bundle.install(&host, &mut settings)?;
        host.save(&settings)?;
        let seat = fs::read_to_string(&host.file)?;
        assert!(!seat.contains(".cred") && !seat.contains("clone_url"));
        verify_host(&host.managed, &base, &home, Some(&seat))?;
        for unit in ["builder", "tester"] {
            let principal = principal(unit);
            let file = base.join(format!("services/{unit}.toml"));
            assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
            let cfg: toml::Table = toml::from_str(&fs::read_to_string(&file)?)?;
            assert_eq!(
                cfg["hub"]["credential"].as_str().unwrap(),
                host.credentials()
                    .join(format!("{principal}.cred"))
                    .to_str()
                    .unwrap()
            );
            assert_eq!(cfg["hub"]["url"].as_str(), Some(s.endpoint.as_str()));
            assert_eq!(cfg[unit]["host"].as_str(), Some("one"));
            assert_eq!(cfg["tree"]["host"], cfg[unit]["host"]);
            assert_eq!(
                cfg[unit]["tree"].as_str(),
                host.commands().join("bin/tree").to_str()
            );
            if unit == "builder" {
                assert_eq!(
                    cfg[unit]["checks"].as_str(),
                    host.commands().join("bin/checks").to_str()
                );
            }
            let launch = host.command(&settings, unit)?;
            assert_eq!(Path::new(&launch.program), base.join("bin").join(unit));
            let mut cmd = Command::new(launch.program);
            cmd.env_clear()
                .env("HOME", &home)
                .env("EXPECTED_FILE", &file);
            assert!(cmd.run()?.success());
            assert!(!cmd.arg("other").run()?.success());
        }
        Ok(settings)
    }

    #[test]
    fn linux_tester_launcher_omits_macos_ramdisk_commands() -> Result<()> {
        let dir = OwnedDir::new("linux-scratch")?;
        let home = dir.path().canonicalize()?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        let base = home.join("service");
        for p in ["", "test", "bin", "nats"] {
            files::directory(&base.join(p), true)?;
        }
        let host = Host {
            file: base.join("host.toml"),
            base: base.clone(),
            role: Role::Hub,
            home: home.clone(),
            managed: Managed::new(&home, home.metadata()?.uid()),
            _lock: files::DirectoryLock::acquire(File::open(&base)?)?,
            previous: None,
            tables: toml::Table::new(),
            record_limit: crate::managed::READ_LIMIT,
            expired: Default::default(),
        };
        let s: Stage = toml::from_str(
            "host='one'\nmachine='test'\nuser='worker'\nendpoint='nats://127.0.0.1:4222'\n[program]\n[tree]\nclone_url='https://example.invalid/{repo}'\n",
        )?;
        let code = "#!/bin/sh\nexit 0\n";
        let path = home.join("tester");
        fs::write(&path, code)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let mut settings_table = toml::Table::new();
        settings_table.insert("scratch".into(), "/srv/scratch".into());
        settings_table.insert("scratch_memory_gib".into(), toml::Value::Integer(16));
        let program = Program {
            includes: vec![],
            replace: false,
            path,
            manifest: "unit.toml".into(),
            sha256: digest(code.as_bytes()),
            settings: settings_table,
        };
        let mut bundle = Bundle::default();
        let mut settings = Settings::default();
        bundle.service(&host, &s, "tester", "tester", &program, &mut settings)?;
        bundle.install(&host, &mut settings)?;
        let cfg_text = fs::read_to_string(base.join("services/tester.toml"))?;
        let cfg: toml::Table = toml::from_str(&cfg_text)?;
        assert_eq!(cfg["tester"]["scratch"].as_str(), Some("/srv/scratch"));
        assert_eq!(cfg["tester"]["scratch_memory_gib"].as_integer(), Some(16));
        let launcher = fs::read_to_string(base.join("bin/tester"))?;
        assert!(!launcher.contains("hdiutil"), "{launcher}");
        assert!(!launcher.contains("diskutil"), "{launcher}");
        Ok(())
    }
}
