use super::*;
use crate::hub::fake::FakeHub;
use crate::sys::fake::Fake;
use crate::{Output, System};
use hgl_ai_config::{Binding, SeatConfig, SingleUser};
use hgl_ai_proto::{Family, Role, Runtime, Seat, Tier};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::rc::Rc;

#[derive(Default)]
struct Jobs {
    running: RefCell<BTreeSet<String>>,
    interrupt_builder: Cell<bool>,
    supported: Cell<bool>,
    revision: RefCell<String>,
    login: RefCell<String>,
    started: RefCell<Vec<String>>,
}

struct Fixture {
    _dir: tempfile::TempDir,
    sys: Fake,
    opts: ClientOpts,
    jobs: Rc<Jobs>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let sys = Fake::new(dir.path(), Os::MacOs);
        let jobs = Rc::new(Jobs::default());
        jobs.supported.set(true);
        jobs.revision.replace(PROFILE_REVISION.into());
        jobs.login.replace("fleet".into());
        let responder = jobs.clone();
        let login_home = sys.env.home.clone();
        sys.on(move |c| {
            let ok = || Output::success("");
            match c.program.as_str() {
                "id" => Output::success("fixture-user"),
                "dscl" => Output::success(format!("NFSHomeDirectory: {}", login_home.display())),
                "/usr/bin/id" | "/usr/bin/stat" => Output::success("501"),
                "/usr/bin/env" if c.args.iter().any(|a| a == "--check-profile") => {
                    if responder.supported.get() {
                        Output::success(responder.revision.borrow().clone())
                    } else {
                        Output::failure(2, "fixture secret")
                    }
                }
                "/usr/bin/env" => Output::success(responder.login.borrow().clone()),
                "/bin/launchctl" => {
                    let arg = c
                        .args
                        .last()
                        .unwrap()
                        .rsplit('/')
                        .next()
                        .unwrap()
                        .trim_end_matches(".plist");
                    match c.args[0].as_str() {
                        "print" if !responder.running.borrow().contains(arg) => {
                            Output::failure(113, "")
                        }
                        "print" | "enable" => ok(),
                        "bootout" => {
                            assert!(responder.running.borrow_mut().remove(arg));
                            ok()
                        }
                        "bootstrap"
                            if arg.ends_with("builder")
                                && responder.interrupt_builder.replace(false) =>
                        {
                            Output::failure(5, "fixture secret")
                        }
                        "bootstrap" => {
                            assert!(responder.running.borrow_mut().insert(arg.to_owned()));
                            responder.started.borrow_mut().push(arg.to_owned());
                            ok()
                        }
                        _ => panic!("unexpected launchctl operation"),
                    }
                }
                _ => panic!("unexpected program"),
            }
        });
        let opts = super::super::tests::opts();
        for (file, role) in [("hub.token", "seat"), ("builder.nk", "builder")] {
            let seed = nkeys::KeyPair::new_user().seed().unwrap();
            sys.write(
                &sys.env.home.join(file),
                hgl_ai_bus::Credential::render_nkey("test", role, &seed).as_bytes(),
                0o600,
            )
            .unwrap();
        }
        let mut cfg = Config::new("client");
        cfg.github.note_authors.push("fleet".into());
        cfg.single_user = Some(SingleUser {
            fleet_bot: "fleet".into(),
            ..Default::default()
        });
        crate::save_config(&sys, sys.env(), &cfg).unwrap();
        let root = state(&sys);
        directory(&root, true).unwrap();
        sys.write(&root.join("github.token"), b"fixture-private", 0o600)
            .unwrap();
        Self {
            _dir: dir,
            sys,
            opts,
            jobs,
        }
    }

    async fn install(&self, builder: bool) -> Result<()> {
        install(
            &self.sys,
            &FakeHub::up(),
            &self.opts,
            builder.then_some("~/builder.nk"),
        )
        .await
    }
}

#[tokio::test]
async fn single_user_restart_and_reinstall_bootstrap_each_login_item_once() {
    let f = Fixture::new();
    f.jobs.interrupt_builder.set(true);
    assert!(f.install(true).await.is_err());
    assert_eq!(f.jobs.running.borrow().len(), 1);
    f.install(true).await.unwrap();
    f.install(true).await.unwrap();
    assert_eq!(f.jobs.started.borrow().len(), 2);
    let root = state(&f.sys);
    for r in ROLES {
        let plist = f
            .sys
            .read_to_string(&service::unit_path(f.sys.env(), r))
            .unwrap();
        assert!(plist.contains("/usr/bin/env") && plist.contains("<string>-i</string>"));
        assert!(plist.contains("--single-user") && !plist.contains("fixture-private"));
        assert!(plist.contains(paths(&root, r).0.to_str().unwrap()));
    }
    let personal = f.sys.env.home.join(".codex/auth.json");
    f.sys.write(&personal, b"personal", 0o600).unwrap();
    f.install(false).await.unwrap();
    assert_eq!(f.jobs.running.borrow().len(), 1);
    uninstall(&f.sys, false).unwrap();
    uninstall(&f.sys, true).unwrap();
    assert!(f.jobs.running.borrow().is_empty());
    assert!(root.join("github.token").exists());
    assert!(!root.join("config.toml").exists());
    assert_eq!(fs::read(personal).unwrap(), b"personal");
}

#[tokio::test]
async fn single_user_refuses_competing_install_unavailable_profile_and_personal_login() {
    let f = Fixture::new();
    let held = f.sys.macos_client_install_lock().unwrap();
    assert!(f.install(false).await.is_err());
    assert!(uninstall(&f.sys, true).is_err());
    drop(held);
    f.jobs.login.replace("personal".into());
    assert!(
        f.install(false)
            .await
            .unwrap_err()
            .to_string()
            .contains("fleet bot")
    );
    f.jobs.login.replace("fleet".into());
    f.jobs.supported.set(false);
    let err = f.install(false).await.unwrap_err().to_string();
    assert!(err.contains("requires the single-user Seatbelt launcher"));
    assert!(!err.contains("fixture secret"));
    f.jobs.supported.set(true);
    f.jobs.revision.replace("different profile".into());
    assert!(f.install(false).await.is_err());
    assert!(f.jobs.started.borrow().is_empty());
    assert!(!service::unit_path(f.sys.env(), Service::Bridge).exists());
    let root = state(&f.sys);
    assert_eq!(f.sys.mode(&root).unwrap(), 0o700);
    assert_eq!(f.sys.mode(&root.join("seat.nk")).unwrap(), 0o600);
}

#[tokio::test]
async fn single_user_checks_all_file_logins_including_fallbacks() {
    let f = Fixture::new();
    let root = state(&f.sys);
    let mut cfg = crate::load_config(&f.sys, f.sys.env()).unwrap().unwrap();
    let binding = |runtime| Binding {
        runtime,
        family: None,
        tier: Some(Tier::Fast),
        effort: None,
        model: None,
    };
    cfg.seats = vec![SeatConfig {
        name: Seat::new("worker").unwrap(),
        role: Role::Implementor,
        binding: binding(Runtime::Claude),
        fallback: vec![binding(Runtime::Codex), binding(Runtime::Agy)],
        memcap_gb: None,
        headless: false,
    }];
    crate::save_config(&f.sys, f.sys.env(), &cfg).unwrap();
    assert!(f.install(false).await.is_err());
    let auth = root.join("cli-home/.codex/auth.json");
    let personal = f.sys.env.home.join(".codex/auth.json");
    f.sys
        .write(
            &personal,
            br#"{"tokens":{"access_token":"personal"}}"#,
            0o600,
        )
        .unwrap();
    f.sys
        .write(&root.join("claude.oauth"), b"fixture-oauth", 0o600)
        .unwrap();
    f.sys
        .write(&root.join("gemini.key"), b"fixture-key", 0o600)
        .unwrap();
    std::os::unix::fs::symlink(&personal, &auth).unwrap();
    assert!(f.install(false).await.is_err());
    fs::remove_file(&auth).unwrap();
    f.sys
        .write(&auth, br#"{"tokens":{"access_token":"stack"}}"#, 0o600)
        .unwrap();
    f.sys.chmod(&root.join("gemini.key"), 0o644).unwrap();
    assert!(f.install(false).await.is_err());
    f.sys.chmod(&root.join("gemini.key"), 0o600).unwrap();
    let config = root.join("cli-home/.codex/config.toml");
    f.sys
        .write(&config, b"cli_auth_credentials_store = 'keyring'", 0o600)
        .unwrap();
    assert!(f.install(false).await.is_err());
    fs::remove_file(config).unwrap();
    f.install(false).await.unwrap();
    cfg.seats[0].fallback[1].family = Some(Family::Claude);
    assert!(cfg.validate().is_err());
    cfg.seats[0].fallback.pop();
    cfg.seats[0].role = Role::Controller;
    cfg.single_user.as_mut().unwrap().sleep_capable = true;
    assert!(cfg.validate().is_err());
    cfg.single_user.as_mut().unwrap().sleep_capable = false;
    assert!(cfg.validate().is_ok());
}

#[tokio::test]
async fn doctor_reports_the_stack_identity_and_profile_without_personal_cli_probes() {
    use crate::doctor::{self, Level};
    let f = Fixture::new();
    f.install(false).await.unwrap();
    f.jobs.login.replace("personal".into());
    let checks = doctor::run(&f.sys, &FakeHub::up()).await;
    for (name, level) in [
        ("stack credentials", Level::Fail),
        ("single-user Seatbelt", Level::Fail),
        ("single-user Mac", Level::Warn),
    ] {
        assert!(checks.iter().any(|c| c.name == name && c.level == level));
    }
    assert!(!f.sys.cmds.borrow().iter().any(|(_, c)| matches!(
        c.program.as_str(),
        "claude" | "codex" | "agy" | "security" | "open"
    )));
}
