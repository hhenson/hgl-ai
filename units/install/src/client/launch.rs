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

fn hub_table(endpoint: &str, key: &Path) -> toml::Table {
    toml::Table::from_iter([
        ("url".to_owned(), endpoint.into()),
        ("credential".to_owned(), key.display().to_string().into()),
    ])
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

// The generated Mac plan and stage must pin the same deploy settings.
pub(super) fn deploy_settings(
    table: &mut toml::Table,
    base: &Path,
    s: &Stage,
    credential: &Path,
) -> Result<()> {
    for (key, value) in [
        ("host", s.host.clone()),
        ("contracts", base.join("contracts").display().to_string()),
        ("hub", s.endpoint.clone()),
        ("credential", credential.display().to_string()),
        ("manifests", base.join(MANIFESTS).display().to_string()),
    ] {
        ensure!(
            table.insert(key.into(), value.into()).is_none(),
            "reserved service setting {key}"
        );
    }
    Ok(())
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
pub(super) fn agent_units(settings: &toml::Table, target: &str) -> Result<Vec<String>> {
    check_deploy(settings)?;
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
        setting(agent, "platform")? == target,
        "agent platform is not {target}"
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

// Input-only archive checks are also available before the role can read its files.
pub(super) fn manifest_inputs(versions: &BTreeMap<String, BTreeMap<String, Policy>>) -> Result<()> {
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
            ensure!(
                name == RELEASE_LIST
                    || name.strip_suffix("/unit.toml").is_some_and(
                        |unit| is_host(unit) && !unit.starts_with(|c: char| c.is_ascii_digit())
                    ),
                "manifest does not match its unit"
            );
            ensure!(policy.path.is_absolute(), "absolute path required");
            ensure!(
                policy.sha256.len() == 64
                    && policy
                        .sha256
                        .bytes()
                        .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f')),
                "manifest digest mismatch"
            );
        }
    }
    Ok(())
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

pub(super) fn local_builder(settings: &toml::Table) -> Result<()> {
    ensure!(
        settings
            .get("toolchain")
            .and_then(|v| v.as_str())
            .is_some_and(|v| !v.trim().is_empty())
            && !settings.contains_key("remote"),
        "local toolchain required"
    );
    Ok(())
}

// Stage and the root plan must derive identical worker service files.
pub(super) fn worker_settings(
    s: &Stage,
    name: &str,
    home: &Path,
    base: &Path,
    credential: &Path,
    contracts: Option<&str>,
    settings: &toml::Table,
) -> Result<(toml::Table, toml::Table)> {
    let tree = s.tree.as_ref().context("missing tree settings")?;
    let mut cfg = toml::Table::new();
    cfg.insert("tree".into(), tree.at(home, base, &s.host)?);
    cfg.insert("hub".into(), hub_table(&s.endpoint, credential).into());
    let mut table = settings.clone();
    let mut set = |key: &str, value: String| -> Result<()> {
        ensure!(
            table.insert(key.into(), value.into()).is_none(),
            "reserved service setting {key}"
        );
        Ok(())
    };
    let bin = home.join(".local/bin/v3/bin");
    let contracts = match contracts {
        Some(sha) => mac::contracts_at(base, sha),
        None => base.join("contracts"),
    };
    set("host", s.host.clone())?;
    set("root", base.join(work_root(name)).display().to_string())?;
    set("contracts", contracts.display().to_string())?;
    set("tree", bin.join("tree").display().to_string())?;
    if name == "builder" {
        set("checks", bin.join("checks").display().to_string())?;
        local_builder(settings)?;
    }
    Ok((cfg, table))
}

impl Tree {
    pub(super) fn check_template(&self) -> Result<()> {
        // The bridge file is visible inside the role. Credentials belong
        // in the transport, never in a clone URL in this table.
        ensure!(
            self.clone_url.contains("{repo}")
                && !self.clone_url.contains(['?', '#', '\n', '\r'])
                && !self
                    .clone_url
                    .split_once("://")
                    .is_some_and(|(scheme, address)| {
                        let authority = address.split('/').next().unwrap_or_default();
                        authority.split_once('@').is_some_and(|(user, host)| {
                            scheme != "ssh"
                                || user.is_empty()
                                || !user
                                    .bytes()
                                    .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
                                || host.contains('@')
                        })
                    }),
            "invalid public repository template"
        );
        Ok(())
    }

    pub(super) fn settings(&self, host: &Host, label: &str) -> Result<toml::Value> {
        self.at(&host.home, &host.base, label)
    }

    fn at(&self, home: &Path, base: &Path, label: &str) -> Result<toml::Value> {
        self.check_template()?;
        let mut t = toml::Table::new();
        t.insert("host".into(), label.into());
        let work = if self.shared_places {
            PathBuf::from(crate::places::ROOT)
        } else {
            home.join(if home == base { "work" } else { "work/hgl-v3" })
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
    pub(super) fn operator(&mut self, host: &Host, settings: &Settings) -> Result<()> {
        let keys = host.credentials();
        let hub = hub_table(&settings.endpoint, &keys.join("operator.cred"));
        let mut file = toml::Table::new();
        // The builder's and the tester's commands read the common table.
        file.insert("hub".into(), hub.clone().into());
        let section = |hub: toml::Table| toml::Table::from_iter([("hub".to_owned(), hub.into())]);
        for unit in ["rules", "state", "usage", "lander"] {
            file.insert(unit.into(), section(hub.clone()).into());
        }
        // Upgrade only the exact pre-scheduler file through the usual pin journal.
        let path = host.base.join(OPERATOR);
        let key = path
            .strip_prefix(&host.home)?
            .to_str()
            .context("bad operator path")?;
        if let Some(pin) = settings.files.get(key)
            && pin.sha == digest(toml::to_string(&file)?.as_bytes())
        {
            self.1.files.insert(path.clone());
        }
        // Only the offline tick also takes the scheduler lease.
        let scheduler = crate::hub::SCHEDULER;
        let own = hub_table(&settings.endpoint, &keys.join(format!("{scheduler}.cred")));
        file.insert(scheduler.into(), section(own).into());
        self.add(path, Input::Text(toml::to_string(&file)?))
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
        if crate::requests::WORKERS.contains(&name) && host.role != Role::Single {
            let program = unit.join("bin").join(name);
            self.program(program.clone(), p)?;
            let select = worker_client(host, name, &program)?;
            if host.role != Role::Seat {
                self.add(
                    exe.clone(),
                    Input::Script(format!(
                        "#!/bin/sh\nset -eu\n{select}exec \"$program\" \"$@\"\n"
                    )),
                )?;
            } else {
                let groups = if name == "builder" {
                    "build|builder"
                } else {
                    "test"
                };
                self.add(
                    exe.clone(),
                    Input::Script(format!(
                        r#"#!/bin/sh
set -eu
# Find the operation as the kit parser does, then pass through the original arguments.
group_seen=
file_value=
operation=--help
for word do
    if [ -n "$file_value" ]; then
        file_value=
        continue
    fi
    case $word in
        --json|--host-file=*|--request=*) continue ;;
        --host-file|--request) file_value=$word; continue ;;
    esac
    if [ -z "$group_seen" ]; then
        case $word in
            {groups}) group_seen=yes; continue ;;
        esac
    fi
    operation=$word
    break
done
if [ -n "$file_value" ]; then
    echo "$file_value needs a file" >&2
    exit 2
fi
case $operation in
    status|log)
{select}        exec "$program" "$@" ;;
    help|-h|--help) echo 'Available on this seat: status ID, log ID [--step STEP]' ;;
    *) echo 'Only status and log are available on this seat' >&2; exit 2 ;;
esac
"#
                    )),
                )?;
            }
        } else if name == "tree" && crate::places::shared(host) {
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
        manifest_inputs(versions)?;
        for (version, files) in versions {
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
        for unit in agent_units(table, platform())? {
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
        let hub = hub_table(&s.endpoint, &credential);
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
                let work = host.base.join(work_root(name));
                host.managed.dir(&work)?;
                files::directory(&work, false)?;
                (cfg, table) = worker_settings(
                    s,
                    name,
                    &host.home,
                    &host.base,
                    &credential,
                    settings.contracts.get(name).map(String::as_str),
                    &p.settings,
                )?;
                env = format!("export HGL_AI_CAP={}\n", arg(&bin.join("cap"))?);
            }
            "deploy" => {
                deploy_settings(&mut table, &host.base, s, &credential)?;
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
        let path = if host.role.builds() && crate::requests::WORKERS.contains(&name) {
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

const MAC_WORKER_CLIENT: &str = include_str!("worker-client-mac.sh");

fn worker_client(host: &Host, name: &str, installed: &Path) -> Result<String> {
    let program = arg(installed)?;
    let mut script = format!("program={program}\n");
    if host.role == Role::Build {
        let parent = host.home.parent().context("no parent of this home")?;
        let bootstrap = arg(&parent.join(format!("launch-{name}")))?;
        script.push_str(&format!("bootstrap={bootstrap}\n"));
    } else {
        script.push_str("bootstrap=\n");
    }
    let (pair, select) = match host.role {
        Role::Build | Role::Seat => {
            let boot_plist = arg(&mac::at_boot(&format!("{name}-a.pair")))?;
            script.push_str(&format!("boot_plist={boot_plist}\n"));
            (
                mac::units(&host.home)?.join(name).join("bin"),
                MAC_WORKER_CLIENT,
            )
        }
        Role::Hub => (
            Path::new(crate::pair::ROOT).join(name).join("bin"),
            include_str!("worker-client-linux.sh"),
        ),
        Role::Single => return Ok(script),
    };
    let pair = arg(&pair)?;
    script.push_str(&format!("pair={pair}\nunit={name}\n{select}"));
    Ok(script)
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

crate::integration_items!("src_client_launch.rs");
