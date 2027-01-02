use super::*;
use hgl_ai_kit::testing::hub_process::OwnedDir;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt, symlink};

mod commands;
mod mac;
mod moves;

const OLD: &str = "0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a.20261218-161000-2b3c4d";
const NEW: &str = "0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b.20261219-161000-2b3c4d";
/// The login of a [`Place`], by its word alone: a unit test starts no process.
const USER: &str = "svc";

fn put(path: impl AsRef<Path>, text: &str) {
    let path = path.as_ref();
    fs::write(path, text).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn make(dir: &Path) {
    let mut make = fs::DirBuilder::new();
    make.recursive(true).mode(0o700).create(dir).unwrap();
}

/// A hub's host before its first stage, and root's directory of the unit `name` with the
/// program `one`.
struct Place {
    dir: OwnedDir,
    name: &'static str,
}

impl Place {
    fn new(label: &str, name: &'static str) -> Self {
        let new = Self {
            dir: OwnedDir::new(label).unwrap(),
            name,
        };
        for name in ["bin", "logins", "bridge", "nats", "services"] {
            make(&new.base().join(name));
        }
        let dir = new.root().join(name);
        make(&dir.join("bin"));
        make(&dir.join("stage"));
        let conf = "server_name: hgl-v3-1\nhttp: \"127.0.0.1:8323\"\n";
        put(new.base().join("nats/nats.conf"), conf);
        put(new.protected(), "one");
        let profile = format!(
            "deploy_user {USER}\nbinary {}\nstage {}\n",
            new.protected().display(),
            dir.join("stage").display()
        );
        put(dir.join("profile"), &profile);
        new
    }
    fn top(&self) -> PathBuf {
        self.dir.path().canonicalize().unwrap()
    }
    fn home(&self) -> PathBuf {
        self.top().join("svc")
    }
    fn base(&self) -> PathBuf {
        self.home().join(".local/share/hgl-v3")
    }
    fn root(&self) -> PathBuf {
        self.top().join("units")
    }
    fn protected(&self) -> PathBuf {
        self.root().join(self.name).join("bin").join(self.name)
    }
    /// Each open also proves that every staged file is as it is recorded.
    fn open(&self) -> Host {
        let mut host = Host::open_at(self.home(), false).unwrap();
        host.user = || Ok(USER.into());
        host
    }
}

fn unit(name: &str, apps: &[&'static str], hands_over: bool) -> Unit {
    let dir = Path::new(ROOT).join(name);
    Unit {
        name: name.into(),
        program: dir.join("bin").join(name),
        dir,
        apps: apps.to_vec(),
        copies: vec![],
        hands_over,
        home: "/home/svc".into(),
        served: false,
    }
}

#[test]
fn a_service_of_a_pair_starts_the_protected_program_as_its_launcher_did() {
    let has = |text: &str, line: &str| text.lines().any(|l| l == line);
    let limits = Limits::DEFAULT;
    let lander = unit("lander", &["lander"], false).service("lander", "b", &limits, None);
    for line in [
        "Description=HGL v3 lander, slot b of its pair",
        // So a start of either one waits for the end of the other.
        "Conflicts=hgl-v3-lander.service",
        "After=hgl-v3-nats.service hgl-v3-lander.service",
        "Type=notify",
        "Environment=HGL_AI_HOST_FILE=/home/svc/.local/share/hgl-v3/services/lander.toml",
        "ExecStart=/opt/hgl-v3/units/lander/bin/lander",
        // The helper's own limit, manager_seconds, is the one that counts.
        "TimeoutStartSec=infinity",
        // The stop signal does not reach its running `git push` (hgl-ai#7337).
        "KillMode=mixed",
        // Above the most that `[kit] stop_for` may be, 3600 s, and the lander's 20 s after it.
        "TimeoutStopSec=3660",
    ] {
        assert!(has(&lander, line), "{line} in {lander}");
    }
    // For any other unit systemd's own limit for a stop stays.
    let rules = unit("rules", &["rules"], false).service("rules", "a", &limits, None);
    assert!(!rules.contains("KillMode") && !rules.contains("TimeoutStopSec"));
    // The old state serves until its standby is ready, also where its profile is from before
    // (hgl-ai#8528).
    for hands_over in [false, true] {
        let state = unit("state", &["state"], hands_over).service("state", "a", &limits, None);
        for line in ["KillMode=mixed", "TimeoutStopSec=infinity"] {
            assert!(has(&state, line), "{line} in {state}");
        }
        assert_eq!(state.matches("TimeoutStopSec=").count(), 1);
    }
    // Where root's file says that it hands over, it has the lines of the others, once.
    let over = unit("lander", &["lander"], true).service("lander", "a", &limits, None);
    assert_eq!(over.matches("KillMode=mixed\n").count(), 1);
    assert_eq!(over.matches("TimeoutStopSec=").count(), 1);
    assert!(has(&over, "TimeoutStopSec=infinity"), "{over}");

    let limits = Limits {
        start_seconds: 60,
        stop_seconds: 7200,
        agent_start_seconds: 30,
        agent_back_seconds: 40,
        ..limits
    };
    let builder = unit("builder", &["builder"], true).service("builder", "a", &limits, None);
    for line in [
        "Environment=HGL_AI_CAP=/home/svc/.local/bin/v3/bin/cap",
        "ExecStart=/opt/hgl-v3/units/builder/bin/builder builder serve",
        "KillMode=mixed",
        "TimeoutStopSec=7200",
        "TimeoutStartSec=60",
    ] {
        assert!(has(&builder, line), "{line} in {builder}");
    }
    let bridge = unit("bridge", &["bridge"], true).service("bridge", "a", &limits, None);
    let file = "Environment=HGL_AI_HOST_FILE=/home/svc/.local/share/hgl-v3/bridge/host.toml";
    assert!(has(&bridge, file), "{bridge}");

    // Deploy's two services end by themselves for a new program. Only the agent is put
    // back, for `serve` rolls nothing.
    let deploy = unit("deploy", &["deploy", "deploy-agent"], false);
    for (app, words, lock) in [
        ("deploy", "serve", None),
        ("deploy-agent", "agent", Some("/x/agent.lock")),
    ] {
        let text = deploy.service(app, "a", &limits, lock);
        for line in [
            format!("ExecStart=/opt/hgl-v3/units/deploy/bin/deploy {words}").as_str(),
            "TimeoutStartSec=30",
            "SuccessExitStatus=75",
            "RestartForceExitStatus=75",
        ] {
            assert!(has(&text, line), "{line} in {text}");
        }
        // systemd runs it between the end of the agent and its next start, and nothing here
        // stops the agent, which would end that start (hgl-ai#4069).
        let back = " back /x/agent.lock.rolling /opt/hgl-v3/units/deploy/hgl-ai-deploy \
                    /opt/hgl-v3/units/deploy/bin/deploy";
        let by = |l: &str| l.starts_with("ExecStopPost=/bin/sh -uc '") && l.ends_with(back);
        assert_eq!(text.lines().any(by), lock.is_some());
        assert_eq!(has(&text, "TimeoutStopSec=40"), lock.is_some());
        assert!(!text.contains("systemctl") && !text.contains("OnFailure"));
    }
}

#[test]
fn a_lock_with_a_character_that_a_service_cannot_take_is_refused() {
    let given = |lock: &str| lock_of(&toml::Table::from_iter([("lock".into(), lock.into())]));
    assert_eq!(given("/x/agent.lock").unwrap(), "/x/agent.lock");
    for lock in ["/repo#1/agent.lock", "/a b/agent.lock", "agent.lock"] {
        let why = given(lock).unwrap_err().to_string();
        assert!(why.contains("that a service cannot take"), "{lock}: {why}");
    }
}

#[test]
fn a_service_is_known_by_the_slot_that_is_enabled() {
    let dir = OwnedDir::new("pair").unwrap();
    let home = dir.path();
    let units = unit_dir(home);
    let wants = units.join("default.target.wants");
    fs::create_dir_all(&wants).unwrap();
    let on = |service: &str| symlink("x", wants.join(service)).unwrap();
    let off = |service: &str| fs::remove_file(wants.join(service)).unwrap();
    let state = |state: &'static str| move |_: &[&str]| Ok(state.to_owned());
    let (single, a, b) = (single("state"), slot("state", "a"), slot("state", "b"));

    // Never staged, and then the single service, on or off.
    assert_eq!(label(home, "state"), single);
    on(&single);
    for file in [&single, &a, &b] {
        fs::write(units.join(file), "").unwrap();
    }
    assert_eq!(label(home, "state"), single);
    assert!(!in_use(home, "state"));
    assert!(!busy(home, "state", state("inactive")).unwrap());
    // A move that was cut off left a slot that runs and is not enabled.
    let runs = |which: String| {
        move |args: &[&str]| -> Result<String> {
            let is = args.last().unwrap() == &which;
            Ok(if is { "active" } else { "inactive" }.into())
        }
    };
    assert!(busy(home, "state", runs(b.clone())).unwrap());
    assert_eq!(to_stop(home, "state", runs(b.clone())).unwrap(), b);
    assert_eq!(
        to_stop(home, "state", runs(single.clone())).unwrap(),
        single
    );
    assert_eq!(to_stop(home, "state", state("inactive")).unwrap(), single);

    // In the middle of a move both are enabled. The pair is what a start would take.
    on(&b);
    assert_eq!(label(home, "state"), b);
    off(&single);
    assert_eq!(to_start(home, "state").unwrap(), b);
    assert!(busy(home, "state", state("inactive")).unwrap());
    // A way back that was cut off left the single service, not enabled yet.
    assert_eq!(
        to_stop(home, "state", runs(single.clone())).unwrap(),
        single
    );

    // Down. Which slot is next only the helper knows.
    off(&b);
    assert!(in_use(home, "state"));
    assert!(!busy(home, "state", state("inactive")).unwrap());
    assert!(busy(home, "state", state("deactivating")).unwrap());
    let why = to_start(home, "state").unwrap_err().to_string();
    assert!(why.ends_with("install pair state"), "{why}");
    assert_eq!(shown(&b, "state").unwrap(), "slot b of its pair");
    assert_eq!(shown(&single, "state"), None);
}

#[test]
fn only_a_unit_of_the_hubs_login_can_have_a_directory() {
    for unit in ["bridge", "lander", "deploy", "tree", "cli", "seat-codex"] {
        known(unit).unwrap();
    }
    // The agent is the other half of deploy's unit.
    for unit in [
        "console",
        "deploy-agent",
        "nats",
        "install",
        "seat-kimi",
        "../x",
        "",
    ] {
        assert!(known(unit).is_err(), "{unit}");
    }
    let commit = "0a".repeat(20);
    assert!(is_release(&format!("{commit}.20261218-161000-2b3c4d")));
    for bad in [
        commit.clone(),
        format!("{commit}."),
        format!("{commit}.20261218-161000"),
        format!("{commit}.20261218-161000-2B3C4D"),
        format!("{commit}.20261218-161000-2b3c4d-1"),
        format!("{}.20261218-161000-2b3c4d", &commit[1..]),
        format!("{commit}.20261218-161000-2b3c4d\n"),
    ] {
        assert!(!is_release(&bad), "{bad}");
    }
}

#[test]
fn a_stage_changes_the_figures_that_it_names_and_no_wait_is_nothing() {
    let own = |text: &str| toml::from_str::<Figures>(text).map(|f| f.over(Limits::DEFAULT));
    let limits = own("wait_seconds=30\nstart_seconds=900").unwrap();
    limits.validate().unwrap();
    assert_eq!((limits.wait_seconds, limits.start_seconds), (30, 900));
    assert_eq!(limits.agent_start_seconds, 300);
    assert!(
        limits
            .shown()
            .contains("start 900 s (start_seconds), stop none")
    );
    assert!(own("wait_seconds=0").unwrap().validate().is_err());
    assert!(own("agent_start_seconds=0").unwrap().validate().is_err());
    assert!(own("agent_back_seconds=0").unwrap().validate().is_err());
    assert!(own("unready_seconds=0").unwrap().validate().is_err());
    assert!(own("wait=1").is_err());
}

#[test]
fn a_start_is_read_to_the_microsecond() {
    let of = |said| started(said).map(|t| t.duration_since(std::time::UNIX_EPOCH).unwrap());
    let some = Duration::from_micros(1_797_577_111_036_331);
    assert_eq!(of("Fri 2026-12-18 06:58:31.036331 UTC"), Some(some));
    for bad in [
        "",
        "n/a",
        "Fri 2026-12-18 06:58:31 UTC",
        "Fri 2026-12-18 06:58:31.036331 CET",
    ] {
        assert_eq!(of(bad), None, "{bad}");
    }
}
