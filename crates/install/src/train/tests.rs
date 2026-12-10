use std::os::unix::fs::PermissionsExt as _;

use super::*;
use crate::Output;
use crate::sys::fake::Fake;

const TOKEN: &str = "bot_token_example";

/// A Linux account with two trains, a bot token file, and `gh` signed in as `fleet-bot`.
fn fixture(root: &Path, change: impl FnOnce(&mut Config)) -> Fake {
    let f = Fake::new(root, Os::Linux);
    f.tool("gh");
    f.tool("git");
    let mut cfg = Config::new("hub");
    cfg.github.owner = "someowner".into();
    cfg.github.repos = vec!["alpha".into(), "beta".into(), "plain".into()];
    cfg.github.landing_via_sudo = true;
    for repo in ["alpha", "beta"] {
        cfg.github.gate.entry(repo.into()).or_default().train = true;
    }
    change(&mut cfg);
    crate::save_config(&f, &f.env, &cfg).unwrap();
    secret(&f, "bot.token", &format!("{TOKEN}\n"), 0o600);
    signed_in_as(&f, "fleet-bot", "");
    f
}

fn secret(f: &Fake, name: &str, text: &str, mode: u32) -> PathBuf {
    let p = f.env.home.join(name);
    std::fs::write(&p, text).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
    p
}

fn signed_in_as(f: &Fake, login: &str, timers: &str) {
    let (login, timers) = (format!("{login}\n"), timers.to_string());
    f.on(move |c| match c.program.as_str() {
        "/usr/bin/gh" => Output::success(login.clone()),
        "systemctl" if c.args.iter().any(|a| a == "list-units") => Output::success(timers.clone()),
        _ => Output::success(""),
    });
}

fn with_token() -> Opts {
    Opts {
        token_file: Some("~/bot.token".into()),
        linger: false,
    }
}

fn units(f: &Fake) -> (String, String) {
    let dir = f.env.xdg_config_home().join("systemd/user");
    (
        std::fs::read_to_string(dir.join(SERVICE_TEMPLATE)).unwrap(),
        std::fs::read_to_string(dir.join(TIMER_TEMPLATE)).unwrap(),
    )
}

fn nothing_changed(f: &Fake) {
    assert!(f.runs().is_empty(), "{:?}", f.runs());
    assert!(!installed(f));
    assert!(!env_file(f).exists());
}

#[test]
fn service_and_timer_golden() {
    assert_eq!(
        render_service(
            Path::new("/usr/local/bin/hgl-ai"),
            "/usr/local/bin:/usr/bin:/bin",
            Path::new("/fixture/u/.config/hgl-ai/config.toml"),
            Some(Path::new("/fixture/u/.config/hgl-ai/train-gh.env")),
        )
        .unwrap(),
        r#"# Written by hgl-ai; reinstalling rewrites it. Change it with `systemctl --user edit`.
[Unit]
Description=hgl-ai landing train: advance %i one step
After=network-online.target

[Service]
Type=oneshot
Environment="PATH=/usr/local/bin:/usr/bin:/bin"
Environment="HGL_AI_CONFIG=/fixture/u/.config/hgl-ai/config.toml"
EnvironmentFile=/fixture/u/.config/hgl-ai/train-gh.env
Environment="GIT_CONFIG_COUNT=2"
Environment="GIT_CONFIG_KEY_0=credential.helper"
Environment="GIT_CONFIG_VALUE_0="
Environment="GIT_CONFIG_KEY_1=credential.helper"
Environment="GIT_CONFIG_VALUE_1=!gh auth git-credential"
ExecStart=/usr/local/bin/hgl-ai gh train %i
TimeoutStartSec=25min
Nice=5
# `gh train` exits 1 for a blocked car and 3 while waiting: normal train states.
SuccessExitStatus=1 3
"#
    );
    assert_eq!(
        render_timer(),
        r#"# Written by hgl-ai; reinstalling rewrites it. Change it with `systemctl --user edit`.
[Unit]
Description=hgl-ai landing train for %i, every 3 minutes

[Timer]
OnBootSec=2min
OnUnitInactiveSec=3min
AccuracySec=15s

[Install]
WantedBy=timers.target
"#
    );
}

#[test]
fn quoting_and_line_breaks() {
    let text = render_service(Path::new("/my dir/hgl-ai"), "/a%b", Path::new("/c"), None).unwrap();
    assert!(
        text.contains("ExecStart=\"/my dir/hgl-ai\" gh train %i\n"),
        "{text}"
    );
    assert!(text.contains("Environment=\"PATH=/a%%b\"\n"), "{text}");
    assert!(!text.contains("EnvironmentFile") && !text.contains("GIT_CONFIG"));
    assert!(
        render_service(
            Path::new("/x"),
            "/a\nExecStartPre=/bin/true",
            Path::new("/c"),
            None
        )
        .is_err()
    );
}

#[test]
fn installs_a_timer_per_train_repository() {
    let d = tempfile::tempdir().unwrap();
    let f = fixture(d.path(), |_| {});
    install(&f, &with_token()).unwrap();

    let env = env_file(&f);
    assert_eq!(
        std::fs::read_to_string(&env).unwrap(),
        format!("GH_TOKEN={TOKEN}\n")
    );
    assert_eq!(f.mode(&env).unwrap(), 0o600);
    let (service, timer_text) = units(&f);
    assert!(service.contains(&format!("EnvironmentFile={}\n", env.display())));
    assert!(
        service.contains(&format!("ExecStart={} gh train %i\n", f.env.exe.display())),
        "{service}"
    );
    assert!(service.contains("/usr/bin"), "{service}");
    assert_eq!(timer_text, render_timer());
    assert_eq!(
        f.runs(),
        [
            "systemctl --user daemon-reload",
            "systemctl --user enable hgl-ai-train@alpha.timer",
            "systemctl --user restart hgl-ai-train@alpha.timer",
            "systemctl --user enable hgl-ai-train@beta.timer",
            "systemctl --user restart hgl-ai-train@beta.timer",
        ]
    );
    // The identity was read with the token, which is never shown.
    assert!(f.cmds.borrow().iter().any(|(_, c)| {
        c.program == "/usr/bin/gh" && c.env.iter().any(|(k, v)| k == "GH_TOKEN" && v == TOKEN)
    }));
    assert!(f.output().contains("writes as fleet-bot"), "{}", f.output());
    assert!(!f.output().contains(TOKEN) && !service.contains(TOKEN));
}

#[test]
fn the_unit_keeps_the_install_path_that_holds_gh() {
    let d = tempfile::tempdir().unwrap();
    let mut f = fixture(d.path(), |_| {});
    f.env.path_var = "/opt/gh/bin:/usr/bin".into();
    f.tool_at("gh", Path::new("/opt/gh/bin"));
    f.on(|_| Output::success("fleet-bot\n"));
    install(&f, &with_token()).unwrap();
    let (service, _) = units(&f);
    assert!(service.contains(":/opt/gh/bin:"), "{service}");
}

#[test]
fn the_owners_token_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let f = fixture(d.path(), |_| {});
    signed_in_as(&f, "SomeOwner", "");
    let e = install(&f, &with_token()).unwrap_err().to_string();
    assert!(e.contains("repository owner"), "{e}");
    nothing_changed(&f);
}

#[test]
fn unusable_tokens_change_nothing_and_are_not_echoed() {
    let d = tempfile::tempdir().unwrap();
    let f = fixture(d.path(), |_| {});
    for (text, mode) in [
        (format!("{TOKEN}\nHGL_AI_CONFIG=/x\n"), 0o600),
        (format!("{TOKEN}\n"), 0o640),
        (String::new(), 0o600),
    ] {
        secret(&f, "bot.token", &text, mode);
        let e = install(&f, &with_token()).unwrap_err().to_string();
        assert!(!e.contains(TOKEN), "{e}");
        nothing_changed(&f);
    }
    secret(&f, "bot.token", TOKEN, 0o600);
    f.on(|_| Output::failure(1, format!("bad credentials {TOKEN}")));
    let e = install(&f, &with_token()).unwrap_err().to_string();
    assert!(e.contains("could not read") && !e.contains(TOKEN), "{e}");
    nothing_changed(&f);
    // No token at all.
    let e = install(&f, &Opts::default()).unwrap_err().to_string();
    assert!(e.contains("--token-file"), "{e}");
    nothing_changed(&f);
}

#[test]
fn a_reinstall_keeps_the_hand_made_env_file() {
    let d = tempfile::tempdir().unwrap();
    let f = fixture(d.path(), |_| {});
    let hand = format!("# by hand\nGH_TOKEN=\"{TOKEN}\"\n");
    std::fs::write(env_file(&f), &hand).unwrap();
    std::fs::set_permissions(env_file(&f), std::fs::Permissions::from_mode(0o600)).unwrap();
    install(&f, &Opts::default()).unwrap();
    assert_eq!(std::fs::read_to_string(env_file(&f)).unwrap(), hand);
    assert!(units(&f).0.contains("EnvironmentFile="));
}

#[test]
fn a_configured_token_file_is_the_identity() {
    let d = tempfile::tempdir().unwrap();
    let f = fixture(d.path(), |c| {
        c.github.token_file = Some("~/bot.token".into())
    });
    secret(&f, "other.token", "other_token_example", 0o600);
    let other = Opts {
        token_file: Some("~/other.token".into()),
        linger: false,
    };
    let e = install(&f, &other).unwrap_err().to_string();
    assert!(e.contains("[github] token_file"), "{e}");
    nothing_changed(&f);
    install(&f, &Opts::default()).unwrap();
    assert!(!env_file(&f).exists());
    assert!(!units(&f).0.contains("EnvironmentFile"));
}

#[test]
fn an_interrupted_install_finishes_on_the_next_run() {
    let d = tempfile::tempdir().unwrap();
    let f = fixture(d.path(), |_| {});
    for fails in ["daemon-reload", "enable", "restart"] {
        f.on(move |c| match c.program.as_str() {
            "/usr/bin/gh" => Output::success("fleet-bot\n"),
            "systemctl" if c.args.iter().any(|a| a == fails) => Output::failure(1, "no bus"),
            _ => Output::success(""),
        });
        assert!(install(&f, &with_token()).is_err(), "{fails}");
    }
    signed_in_as(&f, "fleet-bot", "");
    f.cmds.borrow_mut().clear();
    // The token is already in the env file: no flag needed.
    install(&f, &Opts::default()).unwrap();
    assert_eq!(f.runs().len(), 5, "{:?}", f.runs());
    assert_eq!(
        std::fs::read_to_string(env_file(&f)).unwrap(),
        format!("GH_TOKEN={TOKEN}\n")
    );
}

#[test]
fn a_second_install_at_once_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let f = fixture(d.path(), |_| {});
    let held = lock(&f).unwrap();
    assert!(install(&f, &with_token()).is_err());
    assert!(uninstall(&f, true).is_err());
    nothing_changed(&f);
    drop(held);
    install(&f, &with_token()).unwrap();
}

#[test]
fn one_runner_per_repository() {
    let d = tempfile::tempdir().unwrap();
    let f = fixture(d.path(), |c| {
        c.github.gate.get_mut("beta").unwrap().coordinator_lands = true;
    });
    signed_in_as(
        &f,
        "fleet-bot",
        "hgl-ai-train@alpha.timer loaded active waiting x\n\
         hgl-ai-train@beta.timer loaded active waiting x\n\
         hgl-ai-train@gone.timer loaded active waiting x\n",
    );
    install(&f, &with_token()).unwrap();
    assert_eq!(
        f.runs(),
        [
            "systemctl --user daemon-reload",
            "systemctl --user disable --now hgl-ai-train@beta.timer",
            "systemctl --user disable --now hgl-ai-train@gone.timer",
            "systemctl --user enable hgl-ai-train@alpha.timer",
            "systemctl --user restart hgl-ai-train@alpha.timer",
        ]
    );
    assert!(f.output().contains("no timer for beta"), "{}", f.output());
}

#[test]
fn unlistable_timers_fail_the_install() {
    let d = tempfile::tempdir().unwrap();
    let f = fixture(d.path(), |_| {});
    f.on(|c| match c.program.as_str() {
        "/usr/bin/gh" => Output::success("fleet-bot\n"),
        "systemctl" if c.args.iter().any(|a| a == "list-units") => Output::failure(1, "no bus"),
        _ => Output::success(""),
    });
    let e = install(&f, &with_token()).unwrap_err().to_string();
    assert!(e.contains("could not list"), "{e}");
}

#[test]
fn needs_a_train_and_systemd() {
    let d = tempfile::tempdir().unwrap();
    let f = fixture(d.path(), |c| {
        c.github.gate.values_mut().for_each(|g| g.train = false);
    });
    let e = install(&f, &with_token()).unwrap_err().to_string();
    assert!(e.contains("train = true"), "{e}");
    nothing_changed(&f);

    let d = tempfile::tempdir().unwrap();
    let mac = Fake::new(d.path(), Os::MacOs);
    let e = install(&mac, &with_token()).unwrap_err().to_string();
    assert!(e.contains("systemd"), "{e}");
}

#[test]
fn the_gate_tables_choose_the_repositories() {
    let mut cfg = Config::new("hub");
    cfg.github.repos = vec![
        "hgl_spec".into(),
        "alpha".into(),
        "off".into(),
        "gone".into(),
    ];
    cfg.github.spec_repos = vec!["hgl_spec".into()];
    for (repo, train) in [("hgl_spec", true), ("alpha", true), ("off", false)] {
        let gate = cfg.github.gate.entry(repo.into()).or_default();
        gate.train = train;
        gate.owner_bar = repo == "hgl_spec";
    }
    // A listed specification repository with its owner bar gets a timer; an unlisted
    // repository or one with `train` unset does not.
    cfg.github.gate.entry("unlisted".into()).or_default().train = true;
    cfg.validate().unwrap();
    assert_eq!(timer_repos(&cfg).0, ["hgl_spec", "alpha"]);
}

/// The owner enabled these by hand: an install changes none of them, twice over.
#[test]
fn it_is_idempotent_with_hand_enabled_timers() {
    const OWNERS: [&str; 8] = [
        "hgl-ai",
        "hgraph",
        "hgl_spec",
        "hgl_core",
        "hgl_std",
        "hgl-compiler",
        "hgl-runtime",
        "hgl-project",
    ];
    let d = tempfile::tempdir().unwrap();
    let f = fixture(d.path(), |c| {
        c.github.repos = OWNERS.map(String::from).to_vec();
        c.github.spec_repos = vec!["hgl_spec".into(), "hgl_core".into()];
        for repo in OWNERS {
            let gate = c.github.gate.entry(repo.into()).or_default();
            gate.train = true;
            gate.owner_bar = repo.starts_with("hgl_");
        }
    });
    let loaded: String = OWNERS
        .iter()
        .map(|r| format!("hgl-ai-train@{r}.timer loaded active waiting x\n"))
        .collect();
    signed_in_as(&f, "fleet-bot", &loaded);
    let mut want = vec!["systemctl --user daemon-reload".to_string()];
    for repo in OWNERS {
        want.push(format!("systemctl --user enable hgl-ai-train@{repo}.timer"));
        want.push(format!(
            "systemctl --user restart hgl-ai-train@{repo}.timer"
        ));
    }
    for _ in 0..2 {
        f.cmds.borrow_mut().clear();
        install(&f, &with_token()).unwrap();
        assert_eq!(f.runs(), want);
        assert!(
            f.runs().iter().all(|l| !l.contains("disable")),
            "{:?}",
            f.runs()
        );
    }
    // One of them loses its `train = true`: only that timer goes.
    let mut cfg = load_config(&f, &f.env).unwrap().unwrap();
    cfg.github.gate.get_mut("hgraph").unwrap().train = false;
    crate::save_config(&f, &f.env, &cfg).unwrap();
    f.cmds.borrow_mut().clear();
    install(&f, &Opts::default()).unwrap();
    let runs = f.runs();
    assert!(runs.contains(&"systemctl --user disable --now hgl-ai-train@hgraph.timer".into()));
    assert_eq!(runs.iter().filter(|l| l.contains("disable")).count(), 1);
    assert!(
        !runs
            .iter()
            .any(|l| l.contains("enable hgl-ai-train@hgraph"))
    );
}

#[test]
fn a_dry_run_writes_and_runs_nothing() {
    let d = tempfile::tempdir().unwrap();
    let f = fixture(d.path(), |_| {});
    install(&crate::DryRun::new(&f), &with_token()).unwrap();
    nothing_changed(&f);
    assert!(f.output().contains("train-gh.env"), "{}", f.output());
    assert!(!f.output().contains(TOKEN));
}

#[test]
fn uninstall_keeps_the_env_file_unless_purged() {
    let d = tempfile::tempdir().unwrap();
    let f = fixture(d.path(), |_| {});
    install(&f, &with_token()).unwrap();
    signed_in_as(
        &f,
        "fleet-bot",
        "hgl-ai-train@alpha.timer loaded active waiting x\n",
    );
    f.cmds.borrow_mut().clear();
    uninstall(&f, false).unwrap();
    assert_eq!(
        f.runs(),
        [
            "systemctl --user disable --now hgl-ai-train@alpha.timer",
            "systemctl --user daemon-reload",
        ]
    );
    assert!(!installed(&f) && env_file(&f).exists());
    uninstall(&f, true).unwrap();
    assert!(!env_file(&f).exists());

    install(&f, &with_token()).unwrap();
    crate::client::uninstall(&f, false).unwrap();
    assert!(!installed(&f));
}
