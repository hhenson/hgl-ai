use super::*;
use crate::{Output, sys::fake::Fake};
use std::cell::{Cell, RefCell};

const BASE: &str = "1111111111111111111111111111111111111111";
const MAIN: &str = "2222222222222222222222222222222222222222";
const NEXT: &str = "3333333333333333333333333333333333333333";

#[derive(Default)]
struct Memory {
    states: Vec<State>,
    notices: RefCell<Vec<String>>,
    observed: RefCell<Vec<String>>,
    unhealthy: bool,
    conflict: Option<State>,
}

impl Journal for Memory {
    fn now(&self) -> i64 {
        123
    }
    async fn save(&mut self, r: &Record) -> Result<()> {
        if self.conflict == Some(r.state) {
            return Err(other("conflict"));
        }
        self.states.push(r.state);
        Ok(())
    }
    async fn alert(&self, sha: &str, why: &str) -> Result<()> {
        self.notices.borrow_mut().push(format!("{sha} {why}"));
        Ok(())
    }
    async fn daemons(&self, sha: &str, _: i64) -> Result<bool> {
        self.observed.borrow_mut().push(sha.into());
        Ok(!self.unhealthy)
    }
}

#[derive(Default)]
struct Scenario {
    refusal: Option<&'static str>,
    broken_coord: bool,
    before_switch: bool,
    no_build: bool,
    unrelated: bool,
    advanced: bool,
    ambiguous: bool,
    incomplete: Option<&'static str>,
    owed: bool,
    persistent: bool,
}

fn reply(
    cmd: &crate::Cmd,
    s: &Scenario,
    installed: &Cell<bool>,
    switched: &Cell<bool>,
    fetched: &Cell<bool>,
    incomplete: &Cell<Option<&'static str>>,
    owed: &Cell<bool>,
) -> Output {
    let args = &cmd.args;
    match cmd.program.as_str() {
        "/usr/bin/git" => match args[0].as_str() {
            "fetch" => {
                assert_eq!(
                    args.last().unwrap(),
                    "+refs/heads/main:refs/remotes/origin/main"
                );
                Output::success("")
            }
            "rev-parse" if args[1] == "--verify" => {
                Output::success(if fetched.replace(true) && s.advanced {
                    NEXT
                } else {
                    MAIN
                })
            }
            "rev-parse" if args[1].ends_with(&MAIN[..12]) && s.ambiguous => {
                Output::success(format!("{MAIN}\n{NEXT}"))
            }
            "rev-parse" => Output::success(if args[1].ends_with(&BASE[..12]) {
                BASE
            } else {
                MAIN
            }),
            "cat-file" => Output::success("commit"),
            "merge-base" if s.unrelated => Output::failure(1, ""),
            "checkout" => {
                assert_eq!(args.last().unwrap(), MAIN);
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
                    .contains(&("HGL_AI_BUILD_COMMIT".into(), MAIN.into()))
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
            if installed.get() && s.broken_coord && args[2].contains("coord") {
                return Output::success("t 122");
            }
            Output::success("t 124")
        }
        "/usr/bin/sudo" => {
            assert_eq!(&args[..2], ["-n", "/usr/local/sbin/hgl-ai-deploy"]);
            assert_eq!(args.len(), 3);
            match args[2].as_str() {
                "status" => {
                    if let Some(phase) = incomplete.get() {
                        let mut out = Output::failure(
                            1,
                            format!("deploy: incomplete {phase}, rollback required"),
                        );
                        out.stdout = "install 222222222222 over 111111111111\n".into();
                        return out;
                    }
                    let (active, old) = if installed.get() {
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
                "check" => match s.refusal {
                    Some("doctor") => Output::failure(1, "new doctor failure"),
                    Some(other) => Output::success(other),
                    None => Output::success("checks\nchecked 222222222222 over 111111111111\n"),
                },
                "install" if s.before_switch => Output::failure(1, "install failed"),
                "install" => {
                    installed.set(true);
                    switched.set(true);
                    owed.set(s.persistent);
                    Output::success("")
                }
                "rollback" => {
                    installed.set(false);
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

fn fixture(sys: &Fake, s: Scenario) -> Deployer<'_, Memory> {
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
    let installed = Cell::new(false);
    let switched = Cell::new(false);
    let fetched = Cell::new(false);
    let incomplete = Cell::new(s.incomplete);
    let owed = Cell::new(s.owed);
    sys.on(move |cmd| reply(cmd, &s, &installed, &switched, &fetched, &incomplete, &owed));
    Deployer {
        local,
        hub: Memory::default(),
        record: Record::default(),
        services: HubDeploy {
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
        f.local.apply(Verb::Install);
        if rollback {
            f.record.state = State::RollingBack;
            f.local.apply(Verb::Rollback);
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
