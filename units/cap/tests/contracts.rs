//! Validate the declared command and its fixtures independently of the OS.
use hgl_ai_kit::testing::player::{Contracts, UnitToml};

mod inputs;

#[test]
fn cap_contract() {
    let inputs = inputs::Inputs::new();
    let unit = UnitToml::load(&inputs.unit_toml()).unwrap();
    assert_eq!(unit.provides, ["cmd.cap.run.v2", "cmd.cap.run.v3"]);
    assert_eq!(unit.commands, ["cap"]);
    assert!(unit.consumes.is_empty());
    let mut contracts = Contracts::open(&[inputs.contracts()]).unwrap();
    for id in unit.provides {
        let (ok, bad) = contracts.examples(&id).unwrap();
        assert!(!ok.is_empty() && !bad.is_empty());
        for example in ok {
            let errors = contracts.check(&id, &example.value);
            assert!(errors.is_empty(), "{:?}: {errors:?}", example.file);
        }
        for example in bad {
            assert!(
                !contracts.check(&id, &example.value).is_empty(),
                "{:?}",
                example.file
            );
        }
    }
}

/// The steps of a `tests.toml`, each a list of (key, value) with the spacing around `=`
/// dropped. The unit has no TOML parser; anything but a `key = value` line, a comment,
/// a blank line or `[[step]]` is refused, so a selector cannot hide in another form.
fn steps(text: &str) -> Result<Vec<Vec<(String, String)>>, String> {
    let mut steps: Vec<Vec<(String, String)>> = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line == "[[step]]" {
            steps.push(Vec::new());
            continue;
        }
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("not a key = value line: {line}"))?;
        let (key, value) = (key.trim().trim_matches('"'), value.trim());
        match steps.last_mut() {
            Some(step) => step.push((key.to_owned(), value.to_owned())),
            None if matches!(key, "repo" | "unit") => {}
            None => return Err(format!("unexpected top-level key {key}")),
        }
    }
    Ok(steps)
}

/// Each step's name, command and needs, in order, and no other key than the parser and
/// time. A platform, architecture or any other selector would leave a platform out.
fn check(text: &str) -> Result<(), String> {
    // Cargo's target names, which the pack keeps. Stable libtest takes no --format=json.
    let expected = [
        ("unit", "tests/hgl_ai_cap", None),
        ("contracts", "tests/contracts", Some(r#"["step:unit"]"#)),
    ];
    let steps = steps(text)?;
    if steps.len() != expected.len() {
        return Err(format!("{} steps", steps.len()));
    }
    for (step, (name, run, needs)) in steps.iter().zip(expected) {
        let get = |key: &str| {
            let mut values = step.iter().filter(|(k, _)| k == key).map(|(_, v)| v);
            let value = values.next();
            match values.next() {
                Some(_) => Err(format!("{name}: {key} twice")),
                None => Ok(value.map(String::as_str)),
            }
        };
        let quoted = |s: &str| format!("{s:?}");
        if get("name")? != Some(&quoted(name)) || get("run")? != Some(&quoted(run)) {
            return Err(format!("{name}: name or run differs"));
        }
        if get("needs")? != needs || get("parser")? != Some(r#""cargo""#) {
            return Err(format!("{name}: needs or parser differs"));
        }
        if let Some((key, _)) = step
            .iter()
            .find(|(k, _)| !matches!(k.as_str(), "name" | "run" | "needs" | "parser" | "time"))
        {
            return Err(format!("{name}: unexpected key {key}"));
        }
    }
    Ok(())
}

#[test]
fn release_tests_run_each_program_after_its_tier() {
    let text = include_str!("../tests.toml");
    assert_eq!(check(text), Ok(()));
    // Any selector on any step, however it is spaced or quoted, is refused, as are a
    // step that changes its command, a dropped step and a line the check cannot read.
    let last = "needs = [\"step:unit\"]\ntime = \"10m\"\n";
    assert!(text.ends_with(last));
    let base = &text[..text.len() - last.len()];
    for extra in [
        "platforms = [\"linux\"]",
        "platforms=[\"linux\"]",
        "  arch   =   [\"x86_64\"]",
        "\"os\" = [\"macos\"]",
        "platforms = [",
        "[step.env]",
    ] {
        let mutated = format!("{base}{extra}\n{last}");
        assert!(check(&mutated).is_err(), "{extra}");
        let first = text.replacen("time = \"10m\"", &format!("time = \"10m\"\n{extra}"), 1);
        assert!(check(&first).is_err(), "first step: {extra}");
    }
    let format = text.replacen("tests/contracts\"", "tests/contracts --format=json\"", 1);
    assert!(check(&format).is_err());
    let dropped = &text[..text.rfind("[[step]]").unwrap()];
    assert!(check(dropped).is_err());
}

#[test]
fn cap_health_reports_match_health_v1_schema() {
    use hgl_ai_cap::health::{
        MacOsStack, MethodProbe, SandboxProbe, SharesProbe, SyscallProbe, check_settings, evaluate,
        evaluate_for_profile, evaluate_with_shares, report,
    };
    use hgl_ai_cap::sandbox::Profile;

    let inputs = inputs::Inputs::new();
    let mut contracts = Contracts::open(&[inputs.contracts()]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let host_file = dir.path().join("host.toml");

    // Valid [cap] host settings on Linux.
    std::fs::write(
        &host_file,
        "[cap]\n\
         total_gib = 256\n\
         count_percent = 50\n\
         reserve_gib = 12\n\
         start_percent = 20\n\
         block_for = \"180s\"\n\
         recheck = \"3s\"\n\
         report_every = \"2m\"\n\
         slice_wait = \"2s\"\n\
         socket_calls = 96\n\
         census_limit = \"90s\"\n\
         census_retries = 5\n",
    )
    .unwrap();
    let valid_linux = report(&evaluate(
        check_settings(Some(&host_file)),
        MethodProbe::ScopeUnconfirmed,
        SandboxProbe::Linux {
            arch: "x86_64",
            landlock_abi: Ok(6),
            seccomp_arch: true,
            seccomp_status: Some((2, Some(1))),
            seccomp_install: SyscallProbe::ReachedKernel,
            sockets_kernel: Ok(()),
            sockets_listener: SyscallProbe::ReachedKernel,
            sockets_unix: Ok(()),
        },
    ));
    let errors = contracts.check("health.v1", &valid_linux);
    assert!(errors.is_empty(), "{errors:?}: {valid_linux}");
    assert_eq!(valid_linux["unit"], "cap");
    assert_eq!(valid_linux["checks"][0]["name"], "settings");
    assert_eq!(valid_linux["checks"][0]["level"], "ok");

    // Invalid [cap] host settings on Linux (must still match health.v1 with fail level).
    std::fs::write(&host_file, "[cap]\ntotal_gib = 0\nsocket_calls = 0\n").unwrap();
    let invalid_linux = report(&evaluate(
        check_settings(Some(&host_file)),
        MethodProbe::LinuxBusBusy,
        SandboxProbe::Linux {
            arch: "x86_64",
            landlock_abi: Ok(5),
            seccomp_arch: true,
            seccomp_status: Some((2, Some(1))),
            seccomp_install: SyscallProbe::Denied("Invalid argument (os error 22)".into()),
            sockets_kernel: Ok(()),
            sockets_listener: SyscallProbe::Inconclusive("unexpected return 0".into()),
            sockets_unix: Err("Permission denied (os error 13)".into()),
        },
    ));
    let errors = contracts.check("health.v1", &invalid_linux);
    assert!(errors.is_empty(), "{errors:?}: {invalid_linux}");
    assert_eq!(invalid_linux["checks"][0]["level"], "fail");
    assert!(invalid_linux["checks"][0]["fix"].is_string());

    // macOS Seatbelt readiness report matches health.v1.
    std::fs::remove_file(&host_file).unwrap();
    let macos = report(&evaluate(
        check_settings(Some(&host_file)),
        MethodProbe::MacOsRlimit,
        SandboxProbe::MacOs {
            exec_path: hgl_ai_cap::seatbelt::EXEC,
            exec_ready: true,
            confined: Ok(false),
            stack: Ok(MacOsStack::MultiUser),
        },
    ));
    let errors = contracts.check("health.v1", &macos);
    assert!(errors.is_empty(), "{errors:?}: {macos}");
    assert_eq!(macos["checks"][2]["name"], "seatbelt");
    assert_eq!(macos["checks"][2]["level"], "ok");

    // Profile readiness checks (Linux ok, macOS confined fail) match health.v1.
    let linux_profile = report(&evaluate_for_profile(
        check_settings(Some(&host_file)),
        MethodProbe::ScopeUnconfirmed,
        SandboxProbe::Linux {
            arch: "x86_64",
            landlock_abi: Ok(6),
            seccomp_arch: true,
            seccomp_status: Some((2, Some(1))),
            seccomp_install: SyscallProbe::ReachedKernel,
            sockets_kernel: Ok(()),
            sockets_listener: SyscallProbe::ReachedKernel,
            sockets_unix: Ok(()),
        },
        Some(Profile::Source),
    ));
    let errors = contracts.check("health.v1", &linux_profile);
    assert!(errors.is_empty(), "{errors:?}: {linux_profile}");
    let lp = linux_profile["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "profile")
        .unwrap();
    assert_eq!(lp["level"], "ok");

    let macos_confined_profile = report(&evaluate_for_profile(
        check_settings(Some(&host_file)),
        MethodProbe::MacOsRlimit,
        SandboxProbe::MacOs {
            exec_path: hgl_ai_cap::seatbelt::EXEC,
            exec_ready: true,
            confined: Ok(true),
            stack: Err("unused when confined".into()),
        },
        Some(Profile::Build),
    ));
    let errors = contracts.check("health.v1", &macos_confined_profile);
    assert!(errors.is_empty(), "{errors:?}: {macos_confined_profile}");
    let mp = macos_confined_profile["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "profile")
        .unwrap();
    assert_eq!(mp["level"], "fail");
    assert!(mp["fix"].is_string());

    // Health report with side-by-side size and held sums matches health.v1.
    let with_shares = report(&evaluate_with_shares(
        check_settings(Some(&host_file)),
        MethodProbe::ScopeUnconfirmed,
        SandboxProbe::Linux {
            arch: "x86_64",
            landlock_abi: Ok(6),
            seccomp_arch: true,
            seccomp_status: Some((2, Some(1))),
            seccomp_install: SyscallProbe::ReachedKernel,
            sockets_kernel: Ok(()),
            sockets_listener: SyscallProbe::ReachedKernel,
            sockets_unix: Ok(()),
        },
        SharesProbe::Active {
            count: "size",
            running: 1,
            waiting: 0,
            size_counted: 20 << 30,
            size_total: 400 << 30,
            held_counted: 12 << 30,
            held_charged: 6 << 30,
            held_growth: 6 << 30,
            held_total: 80 << 30,
            available: Some(60 << 30),
            reserve: 20 << 30,
            available_holdback: 6 << 30,
        },
        None,
    ));
    let errors = contracts.check("health.v1", &with_shares);
    assert!(errors.is_empty(), "{errors:?}: {with_shares}");
    let sc = with_shares["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "shares")
        .unwrap();
    assert_eq!(sc["level"], "ok");
    let detail = sc["detail"].as_str().unwrap();
    assert!(detail.contains("size=20G/400G"), "{detail}");
    assert!(detail.contains("held=12G/80G"), "{detail}");
}

#[test]
fn v3_lines_match_cmd_cap_run_v3_schema() {
    use hgl_ai_cap::host::{WaitNotice, WaitWhy};
    use hgl_ai_cap::{CapSpec, Method, not_admitted_line, waiting_line};
    use serde_json::json;

    let inputs = inputs::Inputs::new();
    let mut contracts = Contracts::open(&[inputs.contracts()]).unwrap();

    let waiting = waiting_line(&WaitNotice {
        why: WaitWhy::Total,
        ask: 4 << 30,
        counted: 68 << 30,
        total: 70 << 30,
        available: 0,
        ahead: 0,
        waited_ms: 0,
        text: "waiting for memory for 0s: this cap needs 4G".into(),
    });
    let refused = not_admitted_line(8 << 30, 60_000, "a cap of 8G never fits this host");

    let refused_run = json!({
        "args": ["8G", "--expect", "4G", "--rank", "20", "--", "true"],
        "exit": 125,
        "lines": [waiting],
        "result": refused,
    });
    let errors = contracts.check("cmd.cap.run.v3", &refused_run);
    assert!(errors.is_empty(), "{errors:?}: {refused_run}");

    let spec = CapSpec::new(8 << 30);
    let passed_result = json!({
        "cap": "result",
        "status": 0,
        "command_status": 0,
        "admitted": true,
        "waited_ms": 500,
        "method": Method::Scope,
        "memory_limit": false,
        "time_limit": false,
        "stopped": false,
        "peak_bytes": 2u64 << 30,
        "held_peak_bytes": 1u64 << 30,
        "mem_bytes": spec.mem_bytes,
        "started": true,
    });
    let passed_run = json!({
        "args": ["8G", "--expect", "4G", "--", "true"],
        "exit": 0,
        "lines": [waiting],
        "result": passed_result,
    });
    let errors = contracts.check("cmd.cap.run.v3", &passed_run);
    assert!(errors.is_empty(), "{errors:?}: {passed_run}");
}
