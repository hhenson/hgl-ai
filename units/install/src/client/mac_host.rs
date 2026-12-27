//! Print a fresh, dedicated Mac installation for offline review. Never run
//! shell supplied by a role. Only validated words and reviewed digests cross
//! from the two stage files into the root script.
use super::*;
use crate::{
    hub,
    mac_pairs::{self, OWN, plain},
    pair,
};
use std::fmt::Write as _;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Plan {
    parent: String,
    build_uid: u32,
    deploy_uid: u32,
    bridge: bool,
    headroom_gib: u32,
    v2_gib: u32,
    v3_jobs: u32,
    v2_label: String,
    v2_config: Option<String>,
    min_free_kib: u64,
    min_files: u32,
    min_processes: u32,
    exit_seconds: u32,
    release: BTreeMap<String, String>,
    sha256: BTreeMap<String, String>,
}

pub(crate) fn build_check() -> Result<()> {
    let host = Host::open()?;
    ensure!(host.role == Role::Build, "expected a Mac build home");
    let settings = host.settings()?;
    host.whole(&settings)?;
    for row in build_home::rows(&host.system(), &host, &settings) {
        ensure!(
            row.level == hgl_ai_kit::Level::Ok,
            "check failed: {}",
            row.name
        );
    }
    Ok(())
}

fn word(s: &str) -> bool {
    !s.is_empty()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

fn sha(s: &str) -> Result<&str> {
    ensure!(
        s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
        "expected SHA-256"
    );
    Ok(s)
}

pub(crate) fn script(p: Plan) -> Result<String> {
    let (build, b) = mac_budget::read_stage(Path::new("build.toml"))?;
    let (deploy, d) = mac_budget::read_stage(Path::new("deploy.toml"))?;
    p.render(&build, &deploy, b, d)
}

impl Plan {
    fn render(&self, build: &Stage, deploy: &Stage, b: String, d: String) -> Result<String> {
        let parent = plain(&self.parent)?;
        ensure!(
            Path::new(parent).parent() == Some(Path::new("/Library")) && parent.contains("v3"),
            "use a dedicated v3 parent in Library"
        );
        let units = format!("{parent}/units");
        let home = format!("{parent}/deploy");
        let worker = format!("{parent}/build");
        ensure!(
            build.user != deploy.user && self.build_uid != self.deploy_uid,
            "distinct roles required"
        );
        for (user, uid) in [
            (&build.user, self.build_uid),
            (&deploy.user, self.deploy_uid),
        ] {
            ensure!(
                user.starts_with('_')
                    && user.contains("v3")
                    && user.bytes().all(|b| b.is_ascii_lowercase()
                        || b.is_ascii_digit()
                        || b"_-".contains(&b))
                    && (450..=499).contains(&uid),
                "bad dedicated account"
            );
        }
        ensure!(
            is_host(&build.host)
                && build.host == deploy.host
                && word(&build.machine)
                && build.machine == deploy.machine
                && build.endpoint == deploy.endpoint,
            "stages disagree on host, machine or endpoint"
        );
        ensure!(
            word(&self.v2_label)
                && self.v2_label.ends_with(".builder")
                && !self.v2_label.starts_with(OWN),
            "v2 builder label required"
        );
        let config = match (self.v2_gib, &self.v2_config) {
            (0, None) => "/dev/null",
            (1.., Some(path)) if self.bridge && path != "/dev/null" => plain(path)?,
            _ => anyhow::bail!("only an overlapping seat host takes a v2 configuration"),
        };
        ensure!(
            self.headroom_gib > 0
                && self.v3_jobs > 0
                && self.exit_seconds > 0
                && self.min_files > 0
                && self.min_processes > 0
                && (1..=i64::MAX as u64).contains(&self.min_free_kib),
            "expected positive resource settings"
        );
        Role::Build.inputs(build)?;
        Role::Seat.inputs(deploy)?;
        let contracts = build
            .contracts
            .as_ref()
            .context("missing build contracts")?;
        ensure!(
            contracts.path.is_absolute(),
            "absolute build contracts path required"
        );
        sha(&contracts.sha256)?;
        ensure!(
            build.tree.is_some()
                && ["cap", "tree", "checks"]
                    .iter()
                    .all(|&n| build.program.contains_key(n)),
            "missing build inputs"
        );
        let mut services = vec!["builder", "tester"];
        if self.bridge {
            services.push("bridge");
        } else {
            ensure!(
                deploy.program.len() == 1
                    && deploy.skills.is_empty()
                    && deploy.worker.is_none()
                    && deploy.landing.is_none()
                    && deploy.tree.is_none(),
                "deploy-only stage required"
            );
        }
        let mut names = services.clone();
        names.push(hub::DEPLOY);
        ensure!(
            self.release.len() == names.len(),
            "wrong number of releases"
        );
        let program = |name: &str| {
            let (stage, role) = match name {
                "deploy" => (deploy, hub::agent_on(&deploy.host)),
                "bridge" => (deploy, format!("bridge.{}", deploy.host)),
                _ => (build, format!("{name}.{}", build.host)),
            };
            stage
                .program
                .get(&role)
                .with_context(|| format!("missing {name} of this host"))
        };
        let agent = program("deploy")?;
        for name in launch::agent_units(&agent.settings, "macos-arm64")? {
            ensure!(
                deploy
                    .manifests
                    .values()
                    .any(|files| files.contains_key(&format!("{name}/unit.toml"))),
                "missing archived unit manifest"
            );
        }
        ensure!(
            !agent.settings.contains_key("signer"),
            "deploy agent cannot sign"
        );
        let table = toml::Table::from_iter([("deploy".into(), agent.settings.clone().into())]);
        let lock = mac_pairs::layout(&table, &home, &units, &names)?;
        mac_pairs::calls_reboot(&table, &units)?;
        let (_, scratch) = mac::scratch_settings(&program("tester")?.settings)?;
        ensure!(scratch == 0, "worker pairs require disk scratch");
        let mut sums = self.sha256.clone();
        ensure!(sums.len() == 5, "expected five kit digests");
        let mut checks = String::new();
        for file in ["install", "helper", "reboot", "deploy.tar", "build.tar"] {
            let value = sums
                .remove(file)
                .with_context(|| format!("missing digest of {file}"))?;
            writeln!(checks, "input {file} {}", sha(&value)?)?;
        }
        writeln!(checks, "input build.toml {b}\ninput deploy.toml {d}")?;
        let mut files = String::new();
        let mut keep = |name: &str, text: &str| -> Result<()> {
            ensure!(!text.contains('\''), "invalid text");
            writeln!(files, "    {name}) printf %s '{text}' ;;")?;
            Ok(())
        };
        keep("rules", &mac_pairs::rules(self.deploy_uid, &units, &names))?;
        let mut programs = String::new();
        for &name in &names {
            let release = self
                .release
                .get(name)
                .filter(|s| pair::is_release(s))
                .with_context(|| format!("invalid release for {name}"))?;
            let service = name != hub::DEPLOY;
            let dir = format!("{units}/{name}");
            let binary = format!("{dir}/bin/{name}");
            let hash = sha(&program(name)?.sha256)?;
            writeln!(programs, "    {name}) release={release} hash={hash} ;;")?;
            let mut profile = format!(
                "deploy_user {}\nbinary {binary}\nstage {dir}/stage\n",
                deploy.user
            );
            if service {
                profile.push_str("manager launchd-pair\nhands_over yes\n");
            }
            keep(&format!("{name}/profile"), &profile)?;
            keep(
                &format!("{name}/digests"),
                &format!(
                    "{}  {dir}/profile\n{hash}  {binary}\n",
                    digest(profile.as_bytes())
                ),
            )?;
            if !service {
                let exe = format!("{dir}/hgl-ai-deploy");
                let marker = format!("{lock}.rolling");
                let file = format!("{home}/services/deploy.toml");
                let path = service_path(Path::new(&home));
                let env = [("HGL_AI_HOST_FILE", file.as_str()), ("PATH", &path)];
                keep(
                    "guard",
                    &mac_pairs::plist(
                        &deploy.user,
                        &home,
                        &format!("{OWN}.deploy-agent"),
                        &[&exe, "guard", &marker],
                        &env,
                        300,
                    ),
                )?;
                continue;
            }
            let bridge = name == "bridge";
            let (user, uid, base) = if bridge {
                (&deploy.user, self.deploy_uid, &home)
            } else {
                (&build.user, self.build_uid, &worker)
            };
            keep(&format!("{name}/service-user"), &format!("{user} {uid}\n"))?;
            keep(
                &format!("{name}/labels"),
                &format!("{OWN}.{name}-a {OWN}.{name}-b\n"),
            )?;
            let mut args = vec![binary.as_str()];
            args.extend(pair::arguments(name).split_ascii_whitespace());
            let (config, path) = if bridge {
                (format!("{home}/host.toml"), service_path(Path::new(base)))
            } else {
                (
                    format!("{worker}/services/{name}.toml"),
                    mac::service_path(Path::new(base)),
                )
            };
            let cap = format!("{worker}/.local/bin/v3/bin/cap");
            let cargo = format!("{worker}/cargo");
            let mut env = vec![("HGL_AI_HOST_FILE", config.as_str()), ("PATH", &path)];
            if !bridge {
                env.extend([("HGL_AI_CAP", cap.as_str()), ("CARGO_HOME", cargo.as_str())]);
            }
            for slot in ["a", "b"] {
                let label = format!("{OWN}.{name}-{slot}");
                keep(
                    &format!("{name}/{slot}.plist"),
                    &mac_pairs::plist(user, base, &label, &args, &env, self.exit_seconds),
                )?;
            }
        }
        Ok(include_str!("mac-fresh.sh")
            .replace("@PARENT@", parent)
            .replace("@MACHINE@", &build.machine)
            .replace("@BUILD@", &build.user)
            .replace("@DEPLOY@", &deploy.user)
            .replace("@BUILD_UID@", &self.build_uid.to_string())
            .replace("@DEPLOY_UID@", &self.deploy_uid.to_string())
            .replace("@MINIMUM@", &self.min_free_kib.to_string())
            .replace("@MIN_FILES@", &self.min_files.to_string())
            .replace("@MIN_PROCESSES@", &self.min_processes.to_string())
            .replace("@V2@", &self.v2_label)
            .replace("@CONFIG@", config)
            .replace(
                "@BUDGET@",
                &format!("{} {} {}", self.headroom_gib, self.v2_gib, self.v3_jobs),
            )
            .replace("@SERVICES@", &services.join(" "))
            .replace("@CHECKS@", &checks)
            .replace("@PROGRAMS@", &programs)
            .replace("@FILES@", &files))
    }
}
