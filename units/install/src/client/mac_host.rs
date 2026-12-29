//! Print a fresh, dedicated Mac installation for offline review. Never run
//! shell supplied by a role. Only validated words and reviewed digests cross
//! from the two stage files into the root script.
use super::*;
use crate::{
    hub,
    mac_pairs::{self, OWN, plain},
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
    retire: Option<Retire>,
    min_free_kib: u64,
    min_files: u32,
    min_processes: u32,
    exit_seconds: u32,
    #[serde(default = "mac_pairs::verify_seconds")]
    verify_seconds: u32,
    release: BTreeMap<String, String>,
    sha256: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Retire {
    lane: String,
    user: String,
    uid: u32,
    plist_sha256: String,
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

pub(crate) fn seat_check() -> Result<()> {
    let host = Host::open()?;
    ensure!(host.role == Role::Seat, "expected a Mac seat home");
    build_home::seat_formatter(&host.system(), &host)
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

pub(super) fn worker_digest(build: &Stage, home: &Path, name: &str) -> Result<String> {
    let role = format!("{name}.{}", build.host);
    let credential = home.join("credentials").join(format!("{role}.cred"));
    let program = build.program.get(&role).context("missing worker")?;
    let contracts = build
        .contracts
        .as_ref()
        .context("missing build contracts")?;
    let (mut cfg, table) = launch::worker_settings(
        build,
        name,
        home,
        home,
        &credential,
        Some(&contracts.sha256),
        &program.settings,
    )?;
    cfg.insert(name.into(), table.into());
    Ok(digest(toml::to_string(&cfg)?.as_bytes()))
}

impl Plan {
    fn render(&self, build: &Stage, deploy: &Stage, b: String, d: String) -> Result<String> {
        let parent = plain(&self.parent)?;
        ensure!(
            Path::new(parent).parent() == Some(Path::new("/Library")) && parent.contains("v3"),
            "use a dedicated v3 parent in Library"
        );
        let home = format!("{parent}/deploy");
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
        let retirement = match (&self.retire, self.bridge) {
            (Some(old), false) => {
                ensure!(self.v2_gib == 0, "worker-only plan needs zero v2 share");
                ensure!(
                    word(&old.lane)
                        && word(&old.user)
                        && old.uid > 0
                        && ![self.build_uid, self.deploy_uid].contains(&old.uid)
                        && old.user != deploy.user
                        && old.user != build.user,
                    "invalid previous builder identity"
                );
                format!(
                    "lane={} olduser={} olduid={} oldsha={}",
                    old.lane,
                    old.user,
                    old.uid,
                    sha(&old.plist_sha256)?
                )
            }
            (None, true) if self.v2_gib > 0 => "lane=".to_string(),
            _ => anyhow::bail!("worker-only hosts require a retirement record, seat hosts keep v2"),
        };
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
        build.fresh_inputs(Role::Build)?;
        deploy.fresh_inputs(Role::Seat)?;
        for (home, stage) in [(Role::Build, build), (Role::Seat, deploy)] {
            for (role, p) in &stage.program {
                let (unit, host) = role.split_once('.').unwrap_or((role, ""));
                if !p.seat_command(home, role, unit)? {
                    let worker = crate::requests::WORKERS.contains(&unit);
                    if home == Role::Build || worker {
                        home.takes(unit, worker, worker && host == stage.host)?;
                        ensure!(worker || unit == role, "unexpected build tool role");
                    }
                    crate::components::sufficient(unit, &p.includes)?;
                }
                ensure!(p.path.is_absolute(), "absolute program path required");
                sha(&p.sha256)?;
            }
        }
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
            ["cap", "tree", "checks"]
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
        let build_home = Path::new(parent).join("build");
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
        let mut settings = agent.settings.clone();
        let credential = Path::new(&home)
            .join("credentials")
            .join(format!("{}.cred", hub::agent_on(&deploy.host)));
        launch::deploy_settings(&mut settings, Path::new(&home), deploy, &credential)?;
        let table = toml::Table::from_iter([("deploy".into(), settings.into())]);
        let resources = mac_budget::plan(build, self.v3_jobs)?;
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
        let mut programs = BTreeMap::new();
        for name in &names {
            ensure!(self.release.contains_key(*name), "missing {name} release");
            programs.insert(name.to_string(), sha(&program(name)?.sha256)?.to_owned());
        }
        let pairs = mac_pairs::fresh(
            parent,
            [
                (&deploy.user, self.deploy_uid),
                (&build.user, self.build_uid),
            ],
            &table,
            &self.release,
            programs,
            (&self.sha256["helper"], &self.sha256["reboot"]),
            (self.exit_seconds, self.verify_seconds),
        )?;
        let plan = if self.bridge {
            "Keep the v2 builder and bridge serving. Check the private v2 builder share."
        } else {
            "Require v2 routing retired and settled. Preserve the pinned v2 builder’s account and files. No AI login or bridge."
        };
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
            .replace("@RUST_SERIES@", env!("HGL_AI_RUST_SERIES"))
            .replace("@CHECKS@", &checks)
            .replace("@RETIRE@", &retirement)
            .replace("@PLAN@", plan)
            .replace(
                "@SHARES@",
                &format!(
                    "{resources}. Headroom {} GiB, v2 {} GiB, v3 job share {}.",
                    self.headroom_gib, self.v2_gib, self.v3_jobs
                ),
            )
            .replace(
                "@BUILDER_CONFIG@",
                &worker_digest(build, &build_home, "builder")?,
            )
            .replace(
                "@TESTER_CONFIG@",
                &worker_digest(build, &build_home, "tester")?,
            )
            .replace("@PAIRS@", &pairs))
    }
}

pub(crate) fn retired(
    lane: &str,
    pid: &str,
    text: &str,
    now: hgl_ai_kit::clock::Time,
) -> Result<()> {
    use hgl_ai_kit::clock::parse_stamp;
    let record: serde_json::Value =
        serde_json::from_str(text).map_err(|_| anyhow::anyhow!("invalid retirement report"))?;
    let rows = record["builders"]
        .as_array()
        .context("missing daemon lanes")?;
    let pid: u32 = pid.parse().context("expected launchd PID")?;
    let at = record["retired_at"]
        .as_str()
        .and_then(parse_stamp)
        .context("missing retirement time")?;
    let mut labels = std::collections::BTreeSet::new();
    for b in rows {
        let label = b["label"].as_str().context("missing lane label")?;
        let related = if label == lane {
            b["proxy"].is_null()
        } else {
            b["proxy"] == lane
        };
        ensure!(
            related
                && !label.is_empty()
                && labels.insert(label)
                && pid != 0
                && b["pid"] == pid
                && b["state"] == "retired"
                && b["busy"] == 0
                && b["waiting"].is_null()
                && b["outgoing"].is_null()
                && b["reachable"] == true
                && b["restart_window"].is_null()
                && (b.get("takeover_pending").is_none() || b["takeover_pending"] == false),
            "need settled retirement of every lane of this builder PID"
        );
        let seen = b["updated_at"]
            .as_str()
            .and_then(parse_stamp)
            .context("missing heartbeat time")?;
        ensure!(
            at < seen && seen <= now && (now - seen).num_seconds() < 120,
            "need a fresh heartbeat after retirement for every lane"
        );
    }
    ensure!(labels.contains(lane), "missing local builder");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::{Clock, ScriptedClock};
    #[test]
    fn retirement_needs_the_same_idle_pid_after_the_routing_change() {
        let value = serde_json::json!({"retired_at":"20261217T235950Z","builders":[{
            "label":"old","pid":85,"busy":0,"reachable":true,"state":"retired",
            "updated_at":"20261217T235958Z"
        }]});
        let now = ScriptedClock::at_epoch().now();
        let check = |v: &serde_json::Value| retired("old", "85", &v.to_string(), now);
        check(&value).unwrap();
        for (field, bad) in [
            ("pid", serde_json::json!(86)),
            ("label", "elsewhere".into()),
            ("state", "active".into()),
            ("busy", 1.into()),
            ("waiting", serde_json::json!({"jobs":1})),
            ("outgoing", serde_json::json!({"jobs":0})),
            ("updated_at", "20261217T235950Z".into()),
            ("updated_at", "20261218T000100Z".into()),
        ] {
            let mut row = value.clone();
            row["builders"][0][field] = bad;
            assert!(check(&row).is_err(), "{field}");
        }
        let mut shared = value.clone();
        let mut proxy = value["builders"][0].clone();
        proxy["label"] = "remote".into();
        proxy["proxy"] = "old".into();
        shared["builders"].as_array_mut().unwrap().push(proxy);
        check(&shared).unwrap();
        for (key, bad) in [
            ("busy", 1.into()),
            ("pid", 86.into()),
            ("state", "active".into()),
            ("proxy", "elsewhere".into()),
            ("updated_at", "20261217T235949Z".into()),
        ] {
            let mut changed = shared.clone();
            changed["builders"][1][key] = bad;
            assert!(check(&changed).is_err(), "{key}");
        }
        let mut stale = value;
        stale["retired_at"] = "20261217T220000Z".into();
        stale["builders"][0]["updated_at"] = "20261217T235800Z".into();
        assert!(check(&stale).is_err());
    }
}
