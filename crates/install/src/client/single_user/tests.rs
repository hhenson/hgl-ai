use super::*;
use crate::hub::fake::FakeHub;
use crate::sys::fake::Fake;
use crate::{Output, System};
use hgl_ai_config::{Binding, SeatConfig, SingleUser};
use hgl_ai_proto::{Family, Role, Runtime, Seat, Tier};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::rc::Rc;

/// Synthetic tier models for fixtures; never live deployment names (hgl-ai#850).
fn models() -> BTreeMap<Family, hgl_ai_config::TierModels> {
    let m = |f: &str, b: &str, s: &str| hgl_ai_config::TierModels {
        frontier: f.into(),
        balanced: b.into(),
        fast: s.into(),
    };
    BTreeMap::from([
        (
            Family::Claude,
            m(
                "claude-test-frontier",
                "claude-test-balanced",
                "claude-test-fast",
            ),
        ),
        (
            Family::Gpt,
            m("gpt-test-frontier", "gpt-test-balanced", "gpt-test-fast"),
        ),
        (
            Family::Gemini,
            m(
                "gemini-test-frontier",
                "gemini-test-balanced",
                "gemini-test-fast",
            ),
        ),
        (
            Family::Kimi,
            m("kimi-test/frontier", "kimi-test/balanced", "kimi-test/fast"),
        ),
    ])
}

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
        cfg.models = models();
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
            .read_to_string(&service::unit_path(&f.sys, r))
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
async fn install_and_reinstall_keep_the_host_power_policy() {
    use hgl_ai_config::Power;
    let portable = Power {
        can_sleep: true,
        portable: true,
        main_node: false,
        sleep_grace: "12m".into(),
    };
    let main_node = Power {
        main_node: true,
        ..Power::default()
    };
    for power in [portable, main_node] {
        let f = Fixture::new();
        let mut source = crate::load_config(&f.sys, f.sys.env()).unwrap().unwrap();
        source.power = power.clone();
        crate::save_config(&f.sys, f.sys.env(), &source).unwrap();
        for _ in 0..2 {
            f.install(false).await.unwrap();
            let staged = Config::load(&state(&f.sys).join("config.toml")).unwrap();
            assert_eq!(staged.power, power);
            assert_eq!(staged.node_policy(), source.node_policy());
        }
    }
}

#[tokio::test]
async fn install_stages_named_forge_profiles_through_both_config_writers() {
    for explicit_legacy in [false, true] {
        let f = Fixture::new();
        let mut source = crate::load_config(&f.sys, f.sys.env()).unwrap().unwrap();
        source.github.repos = vec!["hgl-compiler".into()];
        let clone_url = "https://forge.example.test/root/{owner}/{repo}.git";
        source.forge = Some(hgl_ai_config::Forge {
            default_profile: Some("internal".into()),
            profiles: std::collections::BTreeMap::from([(
                "internal".into(),
                hgl_ai_config::ForgeProfile {
                    provider: hgl_ai_config::ForgeProvider::Forgejo,
                    owner: "acme".into(),
                    web_base: "https://forge.example.test/root".into(),
                    api_base: "https://forge.example.test/root/api/v1".into(),
                    clone_url: clone_url.into(),
                },
            )]),
            repos: std::collections::BTreeMap::new(),
            ..Default::default()
        });
        let forge = source.forge.as_mut().unwrap();
        forge.webhooks.insert(
            "events".into(),
            hgl_ai_config::ForgeWebhook {
                url: "https://events.example/changes".into(),
                events: vec!["push".into()],
                secret_file: "/private-fixture/signing.key".into(),
            },
        );
        forge.repositories.insert(
            "hgl-compiler".into(),
            hgl_ai_config::ForgeRepository {
                adopt: true,
                webhooks: vec!["events".into()],
                ..Default::default()
            },
        );
        source.github.merge_token_file = Some("/private-fixture/lander.token".into());
        if explicit_legacy {
            source.github.owner = "acme".into();
            source.github.clone_url = clone_url.into();
            source.github.web_url = "https://forge.example.test/root".into();
        } else {
            source.github.owner = hgl_ai_config::default_legacy_owner();
            source.github.clone_url = hgl_ai_config::default_clone_url();
            source.github.web_url.clear();
            source.github.legacy_presence = Default::default();
        }
        crate::save_config(&f.sys, f.sys.env(), &source).unwrap();
        crate::load_config(&f.sys, f.sys.env()).unwrap().unwrap();

        f.install(false).await.unwrap();
        let path = state(&f.sys).join("config.toml");
        let staged = Config::load(&path).unwrap();
        let resolved = staged.resolve_forge_repo("hgl-compiler").unwrap();
        assert_eq!(resolved.owner, "acme");
        assert_eq!(
            resolved.clone_url,
            "https://forge.example.test/root/acme/hgl-compiler.git"
        );
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("/private-fixture/"));
        assert_eq!(
            staged.github.token_file,
            Some(state(&f.sys).join("github.token").display().to_string())
        );
        assert!(staged.forge.as_ref().unwrap().webhooks.is_empty());
        if explicit_legacy {
            assert!(text.contains("owner = \"acme\""));
            assert!(
                text.contains("clone_url = \"https://forge.example.test/root/{owner}/{repo}.git\"")
            );
            assert_eq!(staged.github.web_url, "https://forge.example.test/root");
        } else {
            assert!(!text.contains("owner = \"hhenson\""));
            assert!(!text.contains("clone_url = \"https://github.com/{owner}/{repo}.git\""));
        }
    }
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
    assert!(!service::unit_path(&f.sys, Service::Bridge).exists());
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
        profile: None,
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
        cost: None,
        qualities: Vec::new(),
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
    cfg.seats[0].fallback.push(binding(Runtime::Kimi));
    cfg.usage.kimi = Some(hgl_ai_config::usage::KimiUsage {
        managed: "managed:kimi-code".into(),
        default_region: "mainland".into(),
        regions: vec![hgl_ai_config::usage::KimiRegion {
            name: "mainland".into(),
            base: "https://api.kimi.example.test/coding/v1".into(),
            oauth_host: None,
        }],
    });
    crate::save_config(&f.sys, f.sys.env(), &cfg).unwrap();
    assert!(f.install(false).await.is_err());
    let kimi = root.join("cli-home/.kimi-code");
    f.sys
        .write(
            &kimi.join("config.toml"),
            br#"[providers."managed:kimi-code".oauth]
storage = "file"
key = "oauth/kimi-code"
"#,
            0o600,
        )
        .unwrap();
    let credentials = kimi.join("credentials");
    f.sys.mkdir(&credentials).unwrap();
    f.sys.chmod(&credentials, 0o700).unwrap();
    let login = credentials.join("kimi-code.json");
    std::os::unix::fs::symlink(&personal, &login).unwrap();
    assert!(f.install(false).await.is_err());
    fs::remove_file(&login).unwrap();
    f.sys
        .write(&login, br#"{"refresh_token":"stack"}"#, 0o600)
        .unwrap();
    f.install(false).await.unwrap();
    cfg.seats[0].fallback.pop();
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
    // This is the default path the next plain doctor would see, even when
    // install took its fleet configuration from an explicit --config path.
    crate::save_config(&f.sys, f.sys.env(), &Config::new("old-client")).unwrap();
    f.jobs.login.replace("personal".into());
    let checks = doctor::run(&f.sys, &FakeHub::up()).await;
    for (name, level) in [
        ("hub boundary", Level::Warn),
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

#[tokio::test]
async fn doctor_fails_closed_for_incomplete_stack_and_unverified_boundary() {
    use crate::doctor::{self, Level};
    let f = Fixture::new();
    f.install(false).await.unwrap();
    crate::save_config(&f.sys, f.sys.env(), &Config::new("older-client")).unwrap();
    for failure in [
        Ok(Some(crate::hub::Boundary {
            accounts: false,
            wrote: Vec::new(),
        })),
        Ok(Some(crate::hub::Boundary {
            accounts: true,
            wrote: vec!["directly"],
        })),
        Ok(None),
        Err("sensitive fixture diagnostic".to_string()),
    ] {
        let mut hub = FakeHub::up();
        hub.boundary = failure;
        let checks = doctor::run(&f.sys, &hub).await;
        assert!(
            checks
                .iter()
                .any(|c| c.name == "hub boundary" && c.level == Level::Fail)
        );
        assert!(!format!("{checks:?}").contains("sensitive fixture"));
    }
    fs::remove_file(state(&f.sys).join("config.toml")).unwrap();
    f.sys.cmds.borrow_mut().clear();
    let checks = doctor::run(&f.sys, &FakeHub::up()).await;
    assert!(
        checks
            .iter()
            .any(|c| c.name == "config" && c.level == Level::Fail)
    );
    assert!(f.sys.cmds.borrow().is_empty());
}

#[tokio::test]
async fn install_stages_screen_key_bindings_and_login_checks() {
    let f = Fixture::new();
    let root = state(&f.sys);
    let mut cfg = crate::load_config(&f.sys, f.sys.env()).unwrap().unwrap();
    let key = hgl_ai_bus::Credential::render_nkey(
        "test",
        "screen",
        &nkeys::KeyPair::new_user().seed().unwrap(),
    );
    f.sys
        .write(&f.sys.env.home.join("source-screen"), key.as_bytes(), 0o600)
        .unwrap();
    cfg.github.screen_intake = Some(Seat::screen());
    cfg.screen = Some(hgl_ai_config::Screen {
        credential_file: "~/source-screen".into(),
        bindings: vec![Binding {
            profile: None,
            runtime: Runtime::Claude,
            family: None,
            tier: Some(Tier::Fast),
            model: None,
            effort: None,
        }],
    });
    crate::save_config(&f.sys, f.sys.env(), &cfg).unwrap();
    assert!(f.install(false).await.is_err());
    f.sys
        .write(&root.join("claude.oauth"), b"fixture", 0o600)
        .unwrap();
    f.install(false).await.unwrap();
    let installed = installed_config(&f.sys).unwrap();
    assert_eq!(cfg.github.screen_intake, installed.github.screen_intake);
    let settings = installed.screen.unwrap();
    assert_eq!(settings.bindings, cfg.screen.unwrap().bindings);
    assert_eq!(Path::new(&settings.credential_file), root.join("screen.nk"));
    assert_eq!(
        private_file(&root.join("screen.nk"), 16384).unwrap(),
        key.as_bytes()
    );
    uninstall(&f.sys, true).unwrap();
    assert!(!root.join("screen.nk").exists());
}
