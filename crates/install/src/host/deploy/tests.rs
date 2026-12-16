#[cfg(feature = "integration-tests")]
mod ceiling;
mod recovery;
use super::*;
use crate::{Output, sys::fake::Fake};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

const BASE: &str = "1111111111111111111111111111111111111111";
const MAIN: &str = "2222222222222222222222222222222222222222";
const NEXT: &str = "3333333333333333333333333333333333333333";

#[derive(Default)]
struct Memory {
    states: Vec<State>,
    notices: RefCell<Vec<String>>,
    observed: RefCell<Vec<String>>,
    unhealthy: bool,
    failed_restore: bool,
    occupy_on: Option<State>,
    standby_busy: bool,
    lose_alert: bool,
    conflict: Option<State>,
    on_install: Option<Rc<Cell<bool>>>,
    saved: Record,
    lose_clear: bool,
}

impl Journal for Memory {
    fn now(&self) -> i64 {
        123
    }
    async fn save(&mut self, r: &Record) -> Result<()> {
        assert!(serde_json::to_vec(r).unwrap().len() <= hgl_ai_bus::MAX_VALUE_BYTES);
        if self.occupy_on == Some(r.state) {
            self.standby_busy = true;
        }
        if self.conflict == Some(r.state) {
            return Err(other("conflict"));
        }
        if r.state == State::Installing
            && let Some(landed) = &self.on_install
        {
            landed.set(true);
        }
        if self.lose_clear && r.pending.is_none() && self.saved.pending.is_some() {
            return Err(other("lost final save"));
        }
        self.saved = r.clone();
        self.states.push(r.state);
        Ok(())
    }
    async fn delivered(&self, id: &str) -> Result<bool> {
        Ok(self
            .notices
            .borrow()
            .last()
            .is_some_and(|n| n.starts_with(id)))
    }
    async fn alert(&self, id: &str, body: &str) -> Result<()> {
        assert_eq!(self.saved.pending.as_deref(), Some(id));
        self.notices.borrow_mut().push(format!("{id} {body}"));
        if self.lose_alert {
            return Err(other("unconfirmed"));
        }
        Ok(())
    }
    async fn daemons(&self, sha: &str, _: i64, check: DeployCheck<'_>) -> Result<bool> {
        self.observed.borrow_mut().push(sha.into());
        Ok(!self.unhealthy
            && match check {
                DeployCheck::Baseline(free) => !self.standby_busy && free(41, 42),
                DeployCheck::Verify => !self.failed_restore || sha != BASE,
            })
    }
}

#[derive(Default)]
struct Scenario {
    queued: Rc<Cell<Option<Service>>>,
    refusal: Option<&'static str>,
    broken_coord: bool,
    before_switch: bool,
    no_build: bool,
    unrelated: bool,
    advanced: bool,
    landed: Rc<Cell<bool>>,
    redirect: bool,
    rewritten: bool,
    busy: Cell<usize>,
    after_rollback: bool,
    ambiguous_prior: bool,
    ambiguous: bool,
    incomplete: Option<&'static str>,
    owed: bool,
    persistent: bool,
}

fn reply(
    cmd: &crate::Cmd,
    s: &Scenario,
    installed: &Cell<Option<&'static str>>,
    switched: &Cell<bool>,
    fetched: &Cell<bool>,
    incomplete: &Cell<Option<&'static str>>,
    owed: &Cell<bool>,
) -> Output {
    let args = &cmd.args;
    let current = if s.landed.get() { NEXT } else { MAIN };
    match cmd.program.as_str() {
        "/usr/bin/git" => match args[0].as_str() {
            "ls-remote" if args[1] == "--get-url" => {
                Output::success(if s.rewritten { "elsewhere" } else { "fixture" })
            }
            "ls-remote" => {
                assert_eq!(args.last().unwrap(), "refs/heads/main");
                assert!(
                    cmd.env
                        .contains(&("GIT_CONFIG_VALUE_0".into(), "false".into()))
                );
                Output::success(format!("{current}\trefs/heads/main\n"))
            }
            "fetch" => {
                assert!(args.contains(&"fixture".into()));
                if s.redirect
                    && cmd
                        .env
                        .contains(&("GIT_CONFIG_KEY_0".into(), "http.followRedirects".into()))
                    && cmd
                        .env
                        .contains(&("GIT_CONFIG_VALUE_0".into(), "false".into()))
                {
                    return Output::failure(128, "redirect to descendant refused");
                }
                assert_eq!(
                    args.last().unwrap(),
                    "+refs/heads/main:refs/remotes/origin/main"
                );
                Output::success("")
            }
            "rev-parse" if args[1] == "--verify" => {
                Output::success(if s.landed.get() || (fetched.replace(true) && s.advanced) {
                    NEXT
                } else {
                    MAIN
                })
            }
            "rev-parse" if args[1].ends_with(&BASE[..12]) && s.ambiguous_prior => {
                Output::success(format!("{BASE}\n{}{}", &BASE[..12], &NEXT[12..]))
            }
            "rev-parse" if args[1].ends_with(&MAIN[..12]) && s.ambiguous => {
                Output::success(format!("{MAIN}\n{}{}", &MAIN[..12], &NEXT[12..]))
            }
            "rev-parse" if args[1].ends_with(&NEXT[..12]) => Output::success(NEXT),
            "rev-parse" => Output::success(if args[1].ends_with(&BASE[..12]) {
                BASE
            } else {
                MAIN
            }),
            "cat-file" => Output::success("commit"),
            "merge-base" if s.unrelated => Output::failure(1, ""),
            "checkout" => {
                assert_eq!(args.last().unwrap(), current);
                Output::success("")
            }
            "clean" | "init" | "merge-base" => Output::success(""),
            _ => panic!("unexpected git {args:?}"),
        },
        "/usr/bin/chrt" => {
            assert_eq!(
                &args[..],
                [
                    "-i",
                    "0",
                    "/usr/bin/ionice",
                    "-c",
                    "3",
                    "cargo",
                    "build",
                    "--quiet",
                    "--release",
                    "--locked",
                    "-j",
                    "8",
                    "-p",
                    "hgl-ai"
                ]
            );
            assert!(
                cmd.env
                    .contains(&("HGL_AI_BUILD_COMMIT".into(), current.into()))
            );
            if s.no_build {
                Output::failure(1, "private detail")
            } else {
                Output::success("")
            }
        }
        "/usr/bin/stat" if args[1] == "%z" => {
            Output::success("1970-01-01 00:00:00.000123000 +0000")
        }
        "/usr/bin/stat" => Output::success("6"),
        "/usr/bin/busctl" => {
            if args.last().unwrap() == "SubState" {
                return Output::success("s \"running\"");
            }
            if installed.get().is_some() && s.broken_coord && args[2].contains("coord") {
                return Output::success("t 122");
            }
            Output::success("t 124")
        }
        "/usr/bin/sudo" => {
            assert_eq!(&args[..2], ["-n", "/usr/local/sbin/hgl-ai-deploy"]);
            let verb = args.last().unwrap().as_str();
            if verb == "install" {
                assert!(cmd.deadline.is_some());
                assert_eq!(&args[2..], ["--reserved", "install"]);
            } else if cmd.deadline.is_some() {
                assert_eq!(&args[2..], ["--supervised", verb]);
                assert!(matches!(verb, "status" | "check"));
            } else {
                assert_eq!(&args[2..], [verb]);
                assert_ne!(verb, "status");
            }
            match verb {
                "status" => {
                    if s.busy.get() > 0
                        && (!s.after_rollback || (switched.get() && installed.get().is_none()))
                    {
                        s.busy.set(s.busy.get() - 1);
                        return Output::failure(1, "deploy: busy");
                    }
                    if let Some(phase) = incomplete.get() {
                        let mut out = Output::failure(
                            1,
                            format!("deploy: incomplete {phase}, rollback required"),
                        );
                        out.stdout = "install 222222222222 over 111111111111\n".into();
                        return out;
                    }
                    let (active, old) = if installed.get() == Some(NEXT) {
                        (&NEXT[..12], &MAIN[..12])
                    } else if installed.get().is_some() {
                        (&MAIN[..12], &BASE[..12])
                    } else if switched.get() {
                        (&BASE[..12], &MAIN[..12])
                    } else {
                        (&BASE[..12], "none")
                    };
                    let mut out = Output::success(format!(
                        "installed {active}\nprevious {old}\nartifact hgl-ai\nartifact hgl-buildwatch\n"
                    ));
                    if owed.get() {
                        out.code = Some(1);
                        out.stderr = "deploy: grants-owed, retry check".into();
                    }
                    out
                }
                "check" if owed.get() => {
                    owed.set(s.persistent);
                    Output::success("verified installed")
                }
                "check" if s.landed.get() => {
                    Output::success("checked 333333333333 over 222222222222\n")
                }
                "check" => match s.refusal {
                    Some("doctor") => Output::failure(1, "new doctor failure"),
                    Some(other) => Output::success(other),
                    None => Output::success("checks\nchecked 222222222222 over 111111111111\n"),
                },
                "install" if s.before_switch => Output::failure(1, "install failed"),
                "install" => {
                    installed.set(Some(current));
                    switched.set(true);
                    owed.set(s.persistent);
                    Output::success("")
                }
                "rollback" => {
                    installed.set(None);
                    switched.set(true);
                    incomplete.set(None);
                    owed.set(false);
                    Output::success("")
                }
                _ => panic!("unexpected helper verb"),
            }
        }
        _ => panic!("unexpected command {cmd}"),
    }
}

fn standby_events(service: Service) -> PathBuf {
    PathBuf::from("/sys/fs/cgroup/app.slice")
        .join(crate::service::Slot::B.name(service))
        .join("cgroup.events")
}

fn select(sys: &Fake, service: Service, value: &str) {
    let path = crate::service::unit_path(sys, service)
        .with_file_name(format!("hgl-ai-{}.slot", service.short()));
    sys.mkdir(path.parent().unwrap()).unwrap();
    sys.write(&path, value.as_bytes(), 0o600).unwrap();
}

fn fixture(sys: &Fake, s: Scenario) -> Deployer<'_, Memory> {
    sys.write(&sys.env().exe, b"baseline", 0o755).unwrap();
    for (pid, service) in [(41, Service::Builder), (42, Service::Bridge)] {
        select(sys, service, "a");
        let name = service.unit();
        let mut files = sys.system_files.borrow_mut();
        files.insert(
            format!("/proc/{pid}/cgroup").into(),
            format!("0::/app.slice/{name}\n"),
        );
        files.insert(
            format!("/sys/fs/cgroup/app.slice/{name}/cgroup.events").into(),
            "populated 1\n".into(),
        );
        files.insert(standby_events(service), "populated 0\n".into());
    }
    let local = Local {
        sys,
        stage: sys.root.join("stage"),
        src: sys.root.join("src"),
        target: sys.root.join("target"),
        url: "fixture".into(),
    };
    sys.write(&local.target.join("release/hgl-ai"), b"binary", 0o755)
        .unwrap();
    sys.write(
        &local.src.join("packaging/hgl-buildwatch"),
        b"wrapper",
        0o755,
    )
    .unwrap();
    let installed = Cell::new(None);
    let switched = Cell::new(false);
    let fetched = Cell::new(false);
    let incomplete = Cell::new(s.incomplete);
    let owed = Cell::new(s.owed);
    let exe = sys.env().exe.clone();
    sys.on(move |cmd| {
        let manager = cmd.program == "/usr/bin/busctl" && cmd.args[0] == "--user";
        if manager
            || cmd.args.last().is_some_and(|v| v == "install")
            || (cmd.args.first().is_some_and(|v| v == "ls-remote")
                && cmd.args.last().is_some_and(|v| v == "refs/heads/main"))
        {
            let file = std::fs::File::open(&exe).unwrap();
            assert!(matches!(
                file.try_lock_shared(),
                Err(std::fs::TryLockError::WouldBlock)
            ));
        }
        if manager {
            assert_eq!(cmd.args[6], "ListUnitsByNames");
            let queued = s.queued.get().is_some_and(|service| {
                [crate::service::Slot::A, crate::service::Slot::B]
                    .iter()
                    .any(|slot| slot.name(service) == cmd.args[9])
            });
            let (job, kind) = if queued { (17, "start") } else { (0, "") };
            return Output::success(
                serde_json::json!({
                    "type":"a(ssssssouso)",
                    "data":[[
                        [cmd.args[9],"","loaded","active","running","","/a",0,"","/"],
                        [cmd.args[10],"","loaded","inactive","dead","","/b",job,kind,"/job"]
                    ]]
                })
                .to_string(),
            );
        }
        let mut out = reply(cmd, &s, &installed, &switched, &fetched, &incomplete, &owed);
        if cmd.deadline.is_some() {
            out.stderr.insert_str(0, "deploy: supervised\n");
        }
        out
    });
    Deployer {
        local,
        hub: Memory::default(),
        record: Record::default(),
        services: HubDeploy {
            builder_key: String::new(),
            bridge_key: String::new(),
            slack: true,
            lander: true,
        },
    }
}

#[tokio::test(start_paused = true)]
async fn only_fresh_main_and_a_matching_ticket_install() {
    let d = tempfile::tempdir().unwrap();
    let sys = Fake::new(d.path(), Os::Linux);
    let mut f = fixture(
        &sys,
        Scenario {
            owed: true,
            ..Default::default()
        },
    );
    f.round().await.unwrap();
    assert_eq!(f.record.installed.as_deref(), Some(MAIN));
    assert_eq!(
        f.hub.states,
        [
            State::Building,
            State::Checking,
            State::Installing,
            State::Verifying,
            State::Idle
        ]
    );
    assert_eq!(
        sys.runs().iter().filter(|s| s.ends_with(" check")).count(),
        2
    );
    assert_eq!(
        sys.read(&f.local.stage.join("hgl-buildwatch")).unwrap(),
        b"wrapper"
    );
    assert_eq!(sys.read(&f.local.stage.join("hgl-ai")).unwrap(), b"binary");
    assert!(f.hub.notices.borrow().is_empty());
    f.round().await.unwrap();
    assert_eq!(
        sys.runs()
            .iter()
            .filter(|s| s.ends_with(" install"))
            .count(),
        1
    );
    assert!(f.record.seconds.contains_key("verify"));
}

#[tokio::test(start_paused = true)]
async fn failed_cuts_are_never_retried_and_emit_one_safe_note() {
    for scenario in [
        Scenario {
            refusal: Some("doctor"),
            ..Default::default()
        },
        Scenario {
            refusal: Some("verified installed"),
            ..Default::default()
        },
        Scenario {
            refusal: Some("checked 111111111111 over 222222222222"),
            ..Default::default()
        },
        Scenario {
            ambiguous: true,
            ..Default::default()
        },
        Scenario {
            no_build: true,
            ..Default::default()
        },
        Scenario {
            unrelated: true,
            ..Default::default()
        },
        Scenario {
            before_switch: true,
            ..Default::default()
        },
    ] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let allow_install = scenario.before_switch;
        let mut f = fixture(&sys, scenario);
        f.round().await.unwrap();
        f.round().await.unwrap();
        assert!(f.record.failed.contains_key(MAIN));
        assert_eq!(f.hub.notices.borrow().len(), 1);
        assert!(!f.hub.notices.borrow()[0].contains("private detail"));
        assert!(!sys.runs().iter().any(|s| s.ends_with(" rollback")));
        assert_eq!(
            sys.runs()
                .iter()
                .filter(|s| s.ends_with(" install"))
                .count(),
            usize::from(allow_install)
        );
        assert!(
            sys.runs()
                .iter()
                .filter(|s| s.starts_with("/usr/bin/chrt"))
                .count()
                <= 1
        );
    }
}

#[tokio::test(start_paused = true)]
async fn intervening_landing_or_lost_revision_prevents_install() {
    for advanced in [true, false] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let mut f = fixture(
            &sys,
            Scenario {
                advanced,
                ..Default::default()
            },
        );
        f.hub.conflict = Some(State::Installing);
        assert_eq!(f.round().await.is_ok(), advanced);
        assert!(!sys.runs().iter().any(|s| s.ends_with(" install")));
        assert!(f.record.failed.is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn stale_coordinator_or_persistent_grant_failure_restores_and_rechecks_previous() {
    for persistent in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let mut f = fixture(
            &sys,
            Scenario {
                broken_coord: true,
                persistent,
                ..Default::default()
            },
        );
        f.round().await.unwrap();
        assert_eq!(f.record.state, State::Idle);
        assert_eq!(f.record.installed.as_deref(), Some(BASE));
        assert!(f.record.failed[MAIN].contains("rolled back"));
        assert_eq!(f.hub.observed.borrow().last().unwrap(), BASE);
        assert_eq!(f.hub.notices.borrow().len(), 1);
        assert_eq!(
            sys.runs()
                .iter()
                .filter(|s| s.ends_with(" rollback"))
                .count(),
            1
        );
    }
}

#[tokio::test(start_paused = true)]
async fn interrupted_helper_recovers_without_forge_and_failed_restore_stays_broken() {
    for phase in ["install", "rollback"] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let mut f = fixture(
            &sys,
            Scenario {
                incomplete: Some(phase),
                ..Default::default()
            },
        );
        f.record.work = Some(MAIN.into());
        f.record.prior = Some(BASE.into());
        f.record.state = State::Installing;
        f.hub.unhealthy = true;
        f.recover().await.unwrap();
        f.round().await.unwrap();
        assert_eq!(f.record.state, State::Broken);
        assert_eq!(f.hub.notices.borrow().len(), 1);
        assert!(!sys.runs().iter().any(|s| s.contains(" fetch ")));
    }
}

#[tokio::test(start_paused = true)]
async fn restart_after_each_file_switch_only_verifies_the_active_set() {
    for rollback in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let mut f = fixture(&sys, Scenario::default());
        f.record.work = Some(MAIN.into());
        f.record.prior = Some(BASE.into());
        f.record.state = State::Installing;
        let reservation = crate::service::reserve_handover(&sys).unwrap().unwrap();
        f.local.install(reservation);
        if rollback {
            f.record.state = State::RollingBack;
            f.local.rollback();
        }
        f.recover().await.unwrap();
        assert_eq!(
            f.record.installed.as_deref(),
            Some(if rollback { BASE } else { MAIN })
        );
        assert_eq!(f.record.state, State::Idle);
        assert_eq!(f.hub.notices.borrow().len(), usize::from(rollback));
        assert_eq!(
            sys.runs()
                .iter()
                .filter(|s| s.ends_with(" install"))
                .count(),
            1
        );
        assert_eq!(
            sys.runs()
                .iter()
                .filter(|s| s.ends_with(" rollback"))
                .count(),
            usize::from(rollback)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_redirect_or_rewrite_cannot_select_even_a_descendant() {
    for redirect in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let mut f = fixture(
            &sys,
            Scenario {
                redirect,
                rewritten: !redirect,
                ..Default::default()
            },
        );
        assert!(f.round().await.is_err());
        assert!(
            !sys.runs()
                .iter()
                .any(|s| s.starts_with("/usr/bin/chrt") || s.ends_with(" install"))
        );
    }
}

#[tokio::test(start_paused = true)]
async fn landing_during_the_install_intent_invalidates_the_ticket() {
    let d = tempfile::tempdir().unwrap();
    let sys = Fake::new(d.path(), Os::Linux);
    let scenario = Scenario::default();
    let landed = scenario.landed.clone();
    let mut f = fixture(&sys, scenario);
    f.hub.on_install = Some(landed.clone());
    f.round().await.unwrap();
    assert!(landed.get());
    assert_eq!(f.record.state, State::Idle);
    assert!(f.record.failed.is_empty());
    assert!(!sys.runs().iter().any(|s| s.ends_with(" install")));
}

#[tokio::test(start_paused = true)]
async fn restart_over_the_baseline_discards_the_ticket_and_rechecks() {
    for state in [State::Building, State::Checking, State::Installing] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let mut f = fixture(&sys, Scenario::default());
        f.record.state = state;
        f.record.prior = Some(BASE.into());
        f.record.work = Some(MAIN.into());
        f.recover().await.unwrap();
        assert_eq!(f.record.state, State::Idle);
        assert_eq!(f.record.installed.as_deref(), Some(BASE));
        assert!(f.record.failed.is_empty());
        assert!(!sys.runs().iter().any(|s| s.ends_with(" install")));
        f.round().await.unwrap();
        assert_eq!(f.record.installed.as_deref(), Some(MAIN));
        assert!(sys.runs().iter().any(|s| s.starts_with("/usr/bin/chrt")));
        assert!(sys.runs().iter().any(|s| s.ends_with(" check")));
        assert!(f.hub.notices.borrow().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn busy_status_can_clear_before_or_after_rollback_but_has_a_limit() {
    for (attempts, after_rollback) in [
        (2, false),
        (2, true),
        (usize::MAX, false),
        (usize::MAX, true),
    ] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let mut f = fixture(
            &sys,
            Scenario {
                busy: Cell::new(attempts),
                after_rollback,
                incomplete: Some("install"),
                ..Default::default()
            },
        );
        f.record.state = State::Installing;
        f.record.prior = Some(BASE.into());
        f.record.work = Some(MAIN.into());
        f.recover().await.unwrap();
        let stuck = attempts == usize::MAX;
        assert_eq!(
            f.record.state,
            if stuck { State::Broken } else { State::Idle }
        );
        assert_eq!(f.record.installed.as_deref(), (!stuck).then_some(BASE));
        assert_eq!(
            sys.runs()
                .iter()
                .filter(|s| s.ends_with(" rollback"))
                .count(),
            usize::from(!stuck || after_rollback)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn rollout_only_accepts_a_supervised_clean_status_and_never_repairs() {
    let d = tempfile::tempdir().unwrap();
    let sys = Fake::new(d.path(), Os::Linux);
    for (supervised, owed) in [(false, false), (true, true), (true, false)] {
        sys.on(move |cmd| {
            assert_eq!(cmd.program, "/usr/bin/sudo");
            assert_eq!(
                cmd.args,
                [
                    "-n",
                    "/usr/local/sbin/hgl-ai-deploy",
                    "--supervised",
                    "status"
                ]
            );
            assert!(cmd.deadline.is_some());
            let mut out =
                Output::success("installed 111111111111\nprevious none\nartifact hgl-ai\n");
            if supervised {
                out.stderr = "deploy: supervised\n".into();
            }
            if owed {
                out.code = Some(1);
                out.stderr.push_str("deploy: grants-owed, retry check\n");
            }
            out
        });
        assert_eq!(verify_helper(&sys).is_ok(), supervised && !owed);
    }
}

#[tokio::test(start_paused = true)]
async fn unguarded_helper_status_cannot_authorize_recovery() {
    let d = tempfile::tempdir().unwrap();
    let sys = Fake::new(d.path(), Os::Linux);
    let f = fixture(&sys, Scenario::default());
    sys.on(|_| Output::success("installed 111111111111\nprevious none\nartifact hgl-ai\n"));
    let now = tokio::time::Instant::now;
    assert!(
        f.local
            .inspect(now() + Duration::from_secs(150), now)
            .is_err()
    );
}

#[tokio::test(start_paused = true)]
async fn inspection_shares_one_deadline_even_when_a_child_consumes_the_balance() {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(150);
    for exhausted in ["status", "check", "reread"] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let f = fixture(&sys, Scenario::default());
        let remaining = Rc::new(Cell::new(150));
        let balance = remaining.clone();
        sys.on(move |cmd| {
            let (phase, limit, left) = match balance.get() {
                150 => ("status", 15, 139),
                139 => ("check", 139, 3),
                3 => ("reread", 3, 0),
                _ => panic!("helper after deadline"),
            };
            assert_eq!(
                cmd.args[3],
                if phase == "check" { "check" } else { "status" }
            );
            let start = deadline - Duration::from_secs(balance.get());
            assert_eq!(
                cmd.deadline,
                Some((start + Duration::from_secs(limit)).into_std())
            );
            balance.set(if phase == exhausted { 0 } else { left });
            let mut out =
                Output::success("installed 111111111111\nprevious none\nartifact hgl-ai\n");
            if phase == "status" {
                out.code = Some(1);
                out.stderr = "deploy: grants-owed, retry check".into();
            }
            out.stderr.insert_str(0, "deploy: supervised\n");
            out
        });
        assert!(
            f.local
                .inspect(deadline, || deadline - Duration::from_secs(remaining.get()))
                .is_err()
        );
        assert_eq!(remaining.get(), 0);
    }
}

#[tokio::test(start_paused = true)]
async fn unsigned_baseline_prevents_activation_until_verified() {
    let d = tempfile::tempdir().unwrap();
    let sys = Fake::new(d.path(), Os::Linux);
    let mut f = fixture(&sys, Scenario::default());
    f.hub.unhealthy = true;
    f.round().await.unwrap();
    assert_eq!(f.hub.observed.borrow().as_slice(), [BASE]);
    assert_eq!(f.record.state, State::Idle);
    assert!(!sys.runs().iter().any(|s| s.ends_with(" install")));
    f.hub.unhealthy = false;
    f.round().await.unwrap();
    assert_eq!(f.record.installed.as_deref(), Some(MAIN));
}

#[tokio::test(start_paused = true)]
async fn missing_alert_history_survives_restart_and_allows_later_ticks() {
    let d = tempfile::tempdir().unwrap();
    let sys = Fake::new(d.path(), Os::Linux);
    let mut f = fixture(&sys, Scenario::default());
    f.record.failed.insert(NEXT.into(), "check refused".into());
    f.record.pending = Some(NEXT.into());
    let restart = f.record.clone();
    f.recover().await.unwrap();
    assert!(f.hub.saved.unconfirmed.contains(NEXT));
    assert!(f.hub.saved.pending.is_none());
    // A tick may itself encounter a pending intent.
    f.record = restart;
    f.round().await.unwrap();
    assert_eq!(f.record.installed.as_deref(), Some(MAIN));
    f.record = f.hub.saved.clone();
    f.recover().await.unwrap();
    f.round().await.unwrap();
    assert!(f.hub.saved.unconfirmed.contains(NEXT));
    assert_eq!(f.hub.saved.failed[NEXT], "check refused");
    assert!(f.hub.notices.borrow().is_empty());
    assert!(sys.runs().iter().filter(|s| s.contains(" fetch ")).count() >= 2);
}

#[tokio::test(start_paused = true)]
async fn ambiguous_incomplete_slot_never_authorizes_rollback() {
    for ambiguous in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let mut f = fixture(
            &sys,
            Scenario {
                ambiguous,
                ambiguous_prior: !ambiguous,
                incomplete: Some("install"),
                ..Default::default()
            },
        );
        f.record.state = State::Installing;
        f.record.prior = Some(BASE.into());
        f.record.work = Some(MAIN.into());
        f.recover().await.unwrap();
        assert_eq!(f.record.state, State::Broken);
        assert!(!sys.runs().iter().any(|s| s.ends_with(" rollback")));
    }
}

#[tokio::test(start_paused = true)]
async fn retained_alert_survives_restart_past_broker_deduplication() {
    let d = tempfile::tempdir().unwrap();
    let sys = Fake::new(d.path(), Os::Linux);
    let mut f = fixture(
        &sys,
        Scenario {
            no_build: true,
            ..Default::default()
        },
    );
    f.hub.lose_clear = true;
    assert!(f.round().await.is_err());
    assert_eq!(f.hub.notices.borrow().len(), 1);
    f.record = f.hub.saved.clone();
    assert_eq!(f.record.pending.as_deref(), Some(MAIN));
    tokio::time::advance(Duration::from_secs(25 * 3600)).await;
    f.hub.lose_clear = false;
    f.recover().await.unwrap();
    assert_eq!(f.hub.notices.borrow().len(), 1);
    assert!(f.hub.saved.pending.is_none());
    assert!(f.hub.saved.unconfirmed.is_empty());
}

#[cfg(all(feature = "integration-tests", target_os = "linux"))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn git_refuses_a_redirect_to_a_real_descendant_on_fetch_and_handoff() {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let d = tempfile::tempdir().unwrap();
    let git = |args: &[&str]| {
        let out = std::process::Command::new("/usr/bin/git")
            .current_dir(d.path())
            .args([
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=test@example.invalid",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    };
    git(&["init", "-q"]);
    git(&["commit", "--allow-empty", "-qm", "baseline"]);
    git(&["commit", "--allow-empty", "-qm", "descendant"]);
    let main = git(&["rev-parse", "HEAD"]);
    let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", server.local_addr().unwrap());
    let refs = format!("{main}\trefs/heads/main\n");
    let http = tokio::spawn(async move {
        while let Ok((mut socket, _)) = server.accept().await {
            let mut input = BufReader::new(&mut socket);
            let mut request = String::new();
            input.read_line(&mut request).await.unwrap();
            let mut line = String::new();
            while input.read_line(&mut line).await.unwrap() != 0 && line != "\r\n" {
                line.clear();
            }
            let (response, body) = if request.starts_with("GET /configured/") {
                (
                    "302 Found\r\nLocation: /other/info/refs?service=git-upload-pack",
                    "",
                )
            } else if request.starts_with("GET /other/info/refs") {
                ("200 OK", refs.as_str())
            } else {
                ("200 OK", "ref: refs/heads/main\n")
            };
            let reply = format!(
                "HTTP/1.1 {response}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(reply.as_bytes()).await.unwrap();
        }
    });
    let sys = crate::RealSystem::new(crate::sys::fake::env(d.path(), Os::Linux));
    let mut local = Local {
        sys: &sys,
        stage: d.path().join("stage"),
        src: d.path().into(),
        target: d.path().join("target"),
        url: format!("{origin}/other"),
    };
    assert!(
        local
            .descends(&git(&["rev-parse", "HEAD^"]), &main)
            .unwrap()
    );
    assert!(local.still_main(&main).unwrap());
    assert_eq!(local.fetch().unwrap(), main);
    local.url = format!("{origin}/configured");
    assert!(local.fetch().is_err());
    assert!(local.still_main(&main).is_err());
    http.abort();
}
