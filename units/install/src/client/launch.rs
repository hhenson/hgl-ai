//! A command tree visible to cap and private service inputs outside it.
//! No argv, PATH or environment fragments come from the operator's TOML.
use super::*;
use std::rc::Rc;

enum Input {
    Program(PathBuf, String),
    /// A program that was read already, so that each of its files gets the same one.
    Held(Rc<[u8]>),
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
/// What stage itself puts into `[deploy]`.
pub(super) const RESERVED: [&str; 5] = ["host", "contracts", "hub", "credential", MANIFESTS];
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

/// `[deploy]` for the operator's `deploy status`, `override` and `recover`: what the client
/// reads of `file`, the settings of the staged `app`, with the operator's key.
fn operator_deploy(host: &Host, app: &str, mut file: toml::Table) -> Result<toml::Table> {
    let Some(toml::Value::Table(staged)) = file.remove("deploy") else {
        anyhow::bail!("the staged {app} has no settings");
    };
    let key = host.credentials().join("operator.cred");
    let mut table = toml::Table::from_iter([
        ("repo".to_owned(), setting(&staged, "repo")?.into()),
        ("host".to_owned(), setting(&staged, "host")?.into()),
        ("hub".to_owned(), setting(&staged, "hub")?.into()),
        ("credential".to_owned(), key.display().to_string().into()),
    ]);
    // `recover` reads the service's own files, so also where they are by default: the copies
    // are beside the manifests, and without those beside the settings (deploy's `Options`).
    let manifests = setting(&staged, MANIFESTS).ok();
    if let Some(manifests) = manifests {
        table.insert(MANIFESTS.into(), manifests.into());
    }
    if let Some(taken) = staged.get("taken") {
        table.insert("taken".into(), taken.clone());
    } else if manifests.is_none() {
        let beside = reader_file(host, app).with_file_name("manifests-taken");
        table.insert("taken".into(), beside.display().to_string().into());
    }
    Ok(table)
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
pub(super) fn check_deploy(settings: &toml::Table) -> Result<()> {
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
    for name in observed(agent)?.keys() {
        ensure!(
            !units.contains_key(name),
            "agent.observed.{name} is in agent.units too"
        );
    }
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

/// The program of each unit that the agent only observes.
fn observed(agent: &toml::Table) -> Result<BTreeMap<String, PathBuf>> {
    let Some(units) = agent.get("observed") else {
        return Ok(BTreeMap::new());
    };
    let units = units.as_table().context("invalid agent setting observed")?;
    let program = |(name, unit): (&String, &toml::Value)| {
        let binary = unit.get("binary").and_then(|v| v.as_str());
        let binary = Path::new(binary.unwrap_or_default());
        ensure!(
            binary.is_absolute(),
            "agent.observed.{name}.binary must be an absolute path"
        );
        Ok((name.clone(), binary.to_owned()))
    };
    units.iter().map(program).collect()
}

/// A deploy from before hgl-ai#7281 takes `observed` and says nothing of it, so its own offline
/// health is asked about a unit that is not there: one that knows the setting names it.
fn knows_observed(sys: &dyn System, deploy: &Path) -> Result<bool> {
    const ABSENT: &str = "install-asks-for-this";
    let ask = format!(
        "[deploy]\nrepo = \"ask\"\nhost = \"ask\"\nhub = \"ask\"\ncredential = \"/dev/null\"\n\
         [deploy.agent]\nplatform = \"{}\"\nlock = \"/dev/null\"\nreboot = \"/bin/sh\"\n\
         [deploy.agent.units]\n[deploy.agent.observed.{ABSENT}]\nbinary = \"/dev/null/ask\"\n",
        platform()
    );
    let cmd = Cmd::new(deploy.to_str().context("bad program path")?)
        .args(["--json", "--host-file", "/dev/stdin", "deploy", "health"])
        .secret(ask)
        .bounded_output(1 << 20);
    let out = sys
        .run(&cmd)
        .map_err(|e| anyhow::anyhow!("cannot ask {} for its health: {e}", deploy.display()))?;
    Ok(out.stdout.contains(ABSENT))
}

/// The program that the service of `app`, which runs as a pair, starts.
pub(super) fn pair_program(host: &Host, app: &str) -> Result<PathBuf> {
    let service = crate::pair::label(&host.home, app);
    let path = host.home.join(".config/systemd/user").join(&service);
    let text = host.managed.read(&path)?.unwrap_or_default();
    let line = text.lines().find_map(|l| l.strip_prefix("ExecStart="));
    let program = line.and_then(|l| l.split(' ').next());
    Ok(program
        .with_context(|| format!("{service} names no program"))?
        .into())
}

/// The program from which deploy's agent runs once this stage is over. Of a pair the staged
/// one is only what it had before its move.
fn agent_program(host: &Host, app: &str, p: &Program) -> Result<PathBuf> {
    if host.role == Role::Hub && crate::pair::in_use(&host.home, app) {
        return pair_program(host, app);
    }
    if host.role != Role::Hub && mac::handed_over(host, crate::hub::DEPLOY)? {
        let own = served(&p.settings).remove(crate::hub::DEPLOY);
        return own.context("agent.units has no deploy");
    }
    ensure!(
        digest(&image(&p.path, Some(host.limits().program_mib))?) == p.sha256,
        "reviewed digest mismatch"
    );
    Ok(p.path.clone())
}

fn check_observed(host: &Host, app: &str, p: &Program) -> Result<()> {
    let agent = p.settings.get("agent").and_then(|v| v.as_table());
    let observed = observed(agent.context("missing agent settings")?)?;
    if observed.is_empty() {
        return Ok(());
    }
    for (name, binary) in &observed {
        // The agent has this login, and runs it itself.
        let runs = rustix::fs::access(binary, rustix::fs::Access::EXEC_OK).is_ok();
        ensure!(
            runs && fs::metadata(binary).is_ok_and(|m| m.is_file()),
            "agent.observed.{name}: no program that this login can run at {}",
            binary.display()
        );
    }
    let program = agent_program(host, app, p)?;
    ensure!(
        knows_observed(&host.system(), &program)?,
        "{} does not know agent.observed, and would say nothing of it. Bring deploy to a version \
         that does first",
        program.display()
    );
    Ok(())
}

/// Each unit that these settings of the agent let it roll, with its program.
fn served(settings: &toml::Table) -> BTreeMap<String, PathBuf> {
    let units = settings.get("agent").and_then(|a| a.get("units"));
    let units = units.and_then(|u| u.as_table()).into_iter().flatten();
    let binary = |unit: &toml::Value| Some(unit.get("binary")?.as_str()?.into());
    units
        .map(|(name, unit)| (name.clone(), binary(unit).unwrap_or_default()))
        .collect()
}

/// The units that the staged agent of this host rolls. It read them at its start.
pub(super) fn rolled_here(host: &Host, settings: &Settings) -> Result<BTreeMap<String, PathBuf>> {
    let app = match host.role {
        Role::Hub => crate::hub::AGENT,
        _ => crate::hub::DEPLOY,
    };
    if !settings.program.contains_key(app) {
        return Ok(BTreeMap::new());
    }
    let file = reader_settings(host, app)?;
    let deploy = file.get("deploy").and_then(|v| v.as_table());
    Ok(deploy.map(served).unwrap_or_default())
}

/// How a unit that deploy rolls gets another program.
pub(super) fn way_to_roll(unit: &str) -> String {
    format!(
        "For another program: hgl-ai deploy override roll {unit}@COMMIT --reason TEXT, or first \
         take {unit} out of the units of deploy's agent and restart the agent"
    )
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
            ensure!(
                policy.path.is_absolute(),
                "absolute path required: {}",
                policy.path.display()
            );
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
            let toolchain = arg(&host.home.join("toolchain/bin"))?;
            let cargo = arg(&host.home.join(".cargo/bin"))?;
            format!(
                r#"bin={bin}
gitdir=
case "${{PATH-}}" in
    "$bin":*) gitdir=${{PATH#*:}}; gitdir=${{gitdir%%:*}} ;;
    /*:{SYSTEM_PATH}) gitdir=${{PATH%:{SYSTEM_PATH}}} ;;
esac
{git}
export PATH="$bin:${{gitdir:+$gitdir:}}{SYSTEM_PATH}":{local}:{toolchain}:{cargo}"#,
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
    // It takes deploy's settings as this stage leaves them, so it comes after the programs.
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
        // Only the offline tick also takes the scheduler lease.
        let scheduler = crate::hub::SCHEDULER;
        let own = hub_table(&settings.endpoint, &keys.join(format!("{scheduler}.cred")));
        let before = file.clone();
        file.insert(scheduler.into(), section(own).into());
        // Upgrade only the files of earlier stages, through the usual pin journal: without the
        // scheduler, or with deploy as it was then.
        let path = host.base.join(OPERATOR);
        let key = path
            .strip_prefix(&host.home)?
            .to_str()
            .context("bad operator path")?;
        if settings.files.contains_key(key)
            && let Some(text) = host.managed.read(&path)?
        {
            let mut old: toml::Table =
                toml::from_str(&text).map_err(|_| anyhow::anyhow!("invalid {OPERATOR}"))?;
            old.remove(crate::hub::DEPLOY);
            if old == before || old == file {
                self.1.files.insert(path.clone());
            }
        }
        let mut readers = READERS.iter();
        if let Some(app) = readers.find(|app| settings.program.contains_key(**app)) {
            let deploy = operator_deploy(host, app, self.reader(host, settings, app)?)?;
            file.insert(crate::hub::DEPLOY.into(), deploy.into());
        }
        self.add(path, Input::Text(toml::to_string(&file)?))
    }

    /// The settings of a deploy reader once this stage is over.
    fn reader(&self, host: &Host, settings: &Settings, app: &str) -> Result<toml::Table> {
        let path = reader_file(host, app);
        let Some(input @ Input::Text(text)) = self.0.get(&path) else {
            return reader_settings(host, app);
        };
        // `check` leaves one alone that would only move to an archive with no versions.
        let staged = path.strip_prefix(&host.home)?.to_str();
        if staged.is_some_and(|key| settings.files.contains_key(key))
            && !self.1.files.contains(&path)
            && !self.has_manifests(host, settings)
            && relocated(host, &path, input)?
        {
            return reader_settings(host, app);
        }
        toml::from_str(text).map_err(|_| anyhow::anyhow!("invalid service file"))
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
    pub(super) fn adopted(&mut self, dest: PathBuf, program: Rc<[u8]>) -> Result<()> {
        self.add(dest, Input::Held(program))
    }

    /// The launcher of a unit whose program is in its place.
    pub(super) fn launcher(&mut self, dest: PathBuf, text: &str) -> Result<()> {
        self.add(dest, Input::Script(text.into()))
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
        if host.role == Role::Seat && crate::requests::WORKERS.contains(&name) {
            let program = unit.join("bin").join(name);
            self.program(program.clone(), p)?;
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
    status|log) exec {} "$@" ;;
    help|-h|--help) echo 'Available on this seat: status ID, log ID [--step STEP]' ;;
    *) echo 'Only status and log are available on this seat' >&2; exit 2 ;;
esac
"#,
                    arg(&program)?
                )),
            )?;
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
                .with_context(|| format!("unsafe manifest archive entry {}", dir.display()))?;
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
            self.add(path, Input::Text(toml::to_string(&cfg)?))?;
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
                // Deploy takes a version's files from its build record. It looks here too,
                // and its health wants the directory.
                let archive = host.base.join(MANIFESTS);
                if host.managed.optional_dir(&archive)?.is_none() {
                    host.managed.mkdir(&archive)?;
                }
                if agent {
                    ensure!(!p.settings.contains_key("signer"), "agent cannot sign");
                    agent_units(&p.settings, platform())?;
                    check_observed(host, app, p)?;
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
        // The agent asks a unit without a service for its health with this file, and tree's
        // wants its table. No other of them does.
        // On a Mac root's step is for the file as the plan has it, so only where tree is rolled.
        if agent
            && (host.role == Role::Hub || served(&p.settings).contains_key("tree"))
            && let Some(tree) = host.tables.get("tree")
        {
            cfg.insert("tree".into(), tree.clone());
        }
        if crate::requests::WORKERS.contains(&name)
            && let Some(cap) = worker_cap_for(host.role, &host.tables)
        {
            cfg.insert("cap".into(), cap.into());
        }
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
                Input::Held(program) => {
                    ensure!(
                        !program.is_empty()
                            && program.len() as u64 <= u64::from(s.limits.program_mib) << 20,
                        "the program is empty or larger than {} MiB (limits.program_mib)",
                        s.limits.program_mib
                    );
                    digest(program)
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
    /// The file before which a stage is cut off, or the job whose queue it cannot hold.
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

    /// Whether this replaces any program or launcher.
    pub(super) fn exchanges(&self, host: &Host) -> bool {
        self.pending
            .iter()
            .any(|(path, input)| !matches!(input, Input::Text(_)) && self.replaces(host, path))
    }

    /// Whether this replaces the file at `path`.
    pub(super) fn replaces(&self, host: &Host, path: &Path) -> bool {
        self.moved.keys().any(|key| host.home.join(key) == path)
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
                Input::Held(program) => program.to_vec(),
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
            "staged artifact drift: {}",
            path.display()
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

/// Take the side on disk of each of the `known` replacements, a file with its digest before and
/// after, that was cut off. Says whether there was one. Any other stays open.
pub(super) fn settle_known(
    host: &Host,
    settings: &mut Settings,
    known: &[(PathBuf, [String; 2])],
) -> Result<bool> {
    let mut any = false;
    for (key, pin) in &mut settings.files {
        let Some(next) = &pin.next else { continue };
        let path = host.home.join(key);
        let of = |(file, both): &(PathBuf, [String; 2])| {
            *file == path && both.contains(&pin.sha) && both.contains(next)
        };
        if known.iter().any(of) {
            pin.sha = pin.current(&host.managed, &path)?;
            pin.next = None;
            any = true;
        }
    }
    Ok(any)
}

/// `[cap]` of a worker's settings file, which is the host file of the cap that runs its steps:
/// where the units' protected places are, once `install pair` has set that.
pub(crate) fn worker_cap(tables: &toml::Table) -> Option<toml::Table> {
    let places = tables.get("cap")?.get("unit_places")?;
    Some(toml::Table::from_iter([(
        "unit_places".to_owned(),
        places.clone(),
    )]))
}

/// `[cap]` carried into a worker's settings file on `role`: on Linux (`Role::Hub`), only
/// `unit_places` via [`worker_cap`]; on macOS (`Role::Build` / `Role::Single`), the host
/// file's `[cap]` table (such as `shares_dir` and limits) when non-empty.
pub(crate) fn worker_cap_for(role: Role, tables: &toml::Table) -> Option<toml::Table> {
    match role {
        Role::Hub => worker_cap(tables),
        Role::Build | Role::Single => tables
            .get("cap")
            .and_then(|v| v.as_table())
            .filter(|t| !t.is_empty())
            .cloned(),
        Role::Seat => None,
    }
}

/// Whether a replacement of the file at `path` is open that began or ends with `sha`.
pub(super) fn replaces(host: &Host, settings: &Settings, path: &Path, sha: &str) -> bool {
    let of = |(key, pin): (&String, &Pin)| {
        let next = pin.next.as_deref();
        host.home.join(key) == path && next.is_some_and(|next| next == sha || pin.sha == sha)
    };
    settings.files.iter().any(of)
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
            "unsafe staged path {path:?}: it must be plain names below the home"
        );
        pin.verify(managed, &home.join(p))?;
        managed.release_below(&archive);
    }
    Ok(())
}

crate::integration_items!("src_client_launch.rs");

#[cfg(test)]
mod tests;
