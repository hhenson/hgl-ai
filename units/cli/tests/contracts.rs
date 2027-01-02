//! The run contract describes a routing decision, including the original argv.
//! Capture the handoff directly so the unit tier never starts another program.

mod support;

use std::ffi::OsString;
use std::path::Path;

use hgl_ai_cli::{Unit, dispatch};
use hgl_ai_kit::testing::{contract, player::Contracts};
use serde_json::{Value, json};
use support::{examples, install};

const RUN: &str = "cmd.cli.run.v1";
const HELP: &str = "cmd.cli.help.v1";

#[test]
fn installed_manifests() {
    let dir = tempfile::tempdir().unwrap();
    let roots = examples(dir.path());
    let manifest = dir.path().join("unit.toml");
    std::fs::write(&manifest, include_str!("../unit.toml")).unwrap();
    contract::files(&roots, &manifest, |id, value| {
        assert_eq!(id, "file.unit.v1");
        Unit::parse(&toml::to_string(value).unwrap()).map(|_| ())
    })
    .assert_clean();

    let own: Value = toml::from_str(&std::fs::read_to_string(manifest).unwrap()).unwrap();
    assert_eq!(own["provides"], json!([RUN, HELP]));
    assert_eq!(own["consumes"], json!(["file.unit.v1"]));
    assert!(contract::check(&roots, "file.unit.v1", &own).is_empty());
}

fn record(
    contracts: &mut Contracts,
    root: &Path,
    id: &str,
    args: &[&str],
    child: Option<i32>,
) -> Value {
    let mut run = json!({"args":args});
    let words: Vec<OsString> = args.iter().map(OsString::from).collect();
    let reply = dispatch(root, &words, |invocation| {
        assert_eq!(invocation.argv, words);
        run["argv"] = json!(
            invocation
                .argv
                .iter()
                .map(|s| s.to_str().unwrap())
                .collect::<Vec<_>>()
        );
        run["group"] = json!(invocation.group);
        run["unit"] = json!(invocation.unit);
        run["program"] = json!(invocation.program);
        Ok(child.expect("no program should run"))
    })
    .unwrap();
    assert_eq!(run.get("argv").is_some(), child.is_some());
    run["exit"] = json!(reply.code);
    if !reply.stdout.is_empty() {
        let result: Value = serde_json::from_str(&reply.stdout).unwrap();
        if let Some(group) = result.get("group") {
            run["group"] = group.clone();
        }
        run["result"] = result;
    }
    let findings = contracts.check(id, &run);
    assert!(findings.is_empty(), "{run}: {findings:?}");
    run
}

#[test]
fn programs_and_refusals_match_the_run_examples() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    install(root, "owner", &["thread"]);
    install(root, "deploy", &["deploy", "restart"]);
    let mut contracts = Contracts::open(&examples(root)).unwrap();
    let (ok, bad) = contracts.examples(RUN).unwrap();
    for ex in ok {
        let mut expected = ex.value;
        // The same lookup has no .exe suffix on the unit's Unix platforms.
        if let Some(path) = expected["program"]
            .as_str()
            .and_then(|p| p.strip_suffix(".exe"))
        {
            expected["program"] = json!(path);
        }
        let args: Vec<&str> = expected["args"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s.as_str().unwrap())
            .collect();
        let child = expected
            .get("unit")
            .map(|_| expected["exit"].as_i64().unwrap() as i32);
        let actual = record(&mut contracts, root, RUN, &args, child);
        assert!(
            contract::within(&expected, &actual),
            "{expected} vs {actual}"
        );
    }
    for ex in bad {
        assert!(!contracts.check(RUN, &ex.value).is_empty());
    }
    let usage = record(&mut contracts, root, RUN, &["--json"], None);
    assert_eq!(usage["exit"], 2);
    assert_eq!(usage["result"]["error"], "no group");
}

#[test]
fn help_and_dispatch_agree_on_owners_and_conflicts() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    let mut contracts = Contracts::open(&examples(root)).unwrap();
    install(root, "owner", &["thread"]);
    install(root, "deploy", &["deploy", "restart"]);
    let help = record(&mut contracts, root, HELP, &["help", "--json"], None);
    assert_eq!(help["exit"], 0);
    assert_eq!(
        help["result"]["groups"],
        json!([
            {"group":"deploy","unit":"deploy","job":"Job of deploy","version":"2026.12.2"},
            {"group":"restart","unit":"deploy","job":"Job of deploy","version":"2026.12.2"},
            {"group":"thread","unit":"owner","job":"Job of owner","version":"2026.12.2"}
        ])
    );

    install(root, "deploy", &["deploy", "thread"]);
    let help = record(&mut contracts, root, HELP, &["--json", "help"], None);
    assert_eq!(help["exit"], 1);
    assert_eq!(help["result"]["groups"].as_array().unwrap().len(), 1);
    assert_eq!(
        help["result"]["conflicts"],
        json!([{"group":"thread","units":["deploy","owner"]}])
    );
    let conflict = record(&mut contracts, root, RUN, &["thread", "--json"], None);
    assert_eq!(conflict["exit"], 1);
    assert_eq!(conflict["result"]["error"], "group of two units");
    assert_eq!(conflict["result"]["units"], json!(["deploy", "owner"]));
    assert_eq!(
        record(&mut contracts, root, RUN, &["deploy"], Some(0))["unit"],
        "deploy"
    );

    for ex in contracts.examples(HELP).unwrap().1 {
        assert!(!contracts.check(HELP, &ex.value).is_empty());
    }
}

#[test]
fn a_manifest_cannot_select_another_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut contracts = Contracts::open(&examples(root)).unwrap();
    install(root, "owner", &["thread"]);
    install(root, "console", &["thread"]);
    let file = root.join("units/console/unit.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    for name in ["owner", "../owner"] {
        std::fs::write(&file, text.replace("console", name)).unwrap();
        let refused = record(&mut contracts, root, RUN, &["thread", "--json"], None);
        assert_eq!(refused["exit"], 1);
        assert_eq!(refused["result"]["error"], "no program");
    }
}

#[test]
fn a_child_json_flag_does_not_change_front_diagnostics() {
    let root = tempfile::tempdir().unwrap();
    let args = ["missing", "--", "--json"].map(OsString::from);
    let reply = dispatch(root.path(), &args, |_| panic!("unknown group ran")).unwrap();
    assert_eq!(reply.code, 1);
    assert!(reply.stdout.is_empty());
    assert!(reply.stderr.contains("missing"));
}

#[test]
fn a_literal_json_reason_does_not_change_front_diagnostics() {
    let root = tempfile::tempdir().unwrap();
    let args = [
        "missing",
        "override",
        "skip",
        "m-1",
        "--reason",
        "--json",
        "--request",
        "-",
    ]
    .map(OsString::from);
    let reply = dispatch(root.path(), &args, |_| panic!("unknown group ran")).unwrap();
    assert_eq!(reply.code, 1);
    assert!(reply.stdout.is_empty());
    assert!(reply.stderr.contains("missing"));

    let mut args = args.to_vec();
    args.push("--json".into());
    let reply = dispatch(root.path(), &args, |_| panic!("unknown group ran")).unwrap();
    assert_eq!(reply.code, 1);
    let result: Value = serde_json::from_str(&reply.stdout).unwrap();
    assert_eq!(result["error"], "unknown group");

    let args = [
        "missing", "override", "skip", "m-1", "--reason", "--", "--json",
    ]
    .map(OsString::from);
    let reply = dispatch(root.path(), &args, |_| panic!("unknown group ran")).unwrap();
    assert_eq!(reply.code, 1);
    let result: Value = serde_json::from_str(&reply.stdout).unwrap();
    assert_eq!(result["error"], "unknown group");
}

#[test]
fn an_inline_host_file_does_not_expose_a_literal_json_reason() {
    let root = tempfile::tempdir().unwrap();
    let assert_text = |args: &[OsString]| {
        let reply = dispatch(root.path(), args, |_| panic!("unknown group ran")).unwrap();
        assert_eq!(reply.code, 1);
        assert!(reply.stdout.is_empty());
        assert!(reply.stderr.contains("missing"));
    };
    for args in [
        [
            "missing",
            "--host-file=FILE",
            "override",
            "skip",
            "m-1",
            "--reason",
            "--json",
        ],
        [
            "missing",
            "override",
            "skip",
            "m-1",
            "--host-file=FILE",
            "--reason",
            "--json",
        ],
    ] {
        assert_text(&args.map(OsString::from));
    }

    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt as _;
        let args = [
            OsString::from("missing"),
            OsString::from_vec(b"--host-file=a\xffb".to_vec()),
            OsString::from("override"),
            OsString::from("skip"),
            OsString::from("m-1"),
            OsString::from("--reason"),
            OsString::from("--json"),
        ];
        assert_text(&args);
    }
}

#[test]
fn malformed_manifest_returns_a_help_diagnostic_without_partial_groups() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut contracts = Contracts::open(&examples(root)).unwrap();
    install(root, "owner", &["thread"]);
    install(root, "broken", &["deploy"]);
    std::fs::write(root.join("units/broken/unit.toml"), "name = [").unwrap();
    let help = record(&mut contracts, root, HELP, &["help", "--json"], None);
    assert_eq!(help["exit"], 1);
    assert_eq!(help["result"]["groups"], json!([]));
    assert!(
        help["result"]["message"]
            .as_str()
            .unwrap()
            .contains("broken/unit.toml")
    );
}

#[test]
fn help_is_owned_by_the_front() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut contracts = Contracts::open(&examples(root)).unwrap();
    install(root, "owner", &["help", "thread"]);
    let help = record(&mut contracts, root, HELP, &["help", "--json"], None);
    assert_eq!(help["exit"], 1);
    assert_eq!(help["result"]["groups"].as_array().unwrap().len(), 1);
    assert_eq!(help["result"]["groups"][0]["group"], "thread");
    assert_eq!(
        help["result"]["conflicts"],
        json!([{"group":"help","units":["cli","owner"]}])
    );
}

#[test]
fn nested_help_goes_to_the_group_owner() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let mut contracts = Contracts::open(&examples(root)).unwrap();
    install(root, "tree", &["tree"]);
    install(root, "owner", &["thread"]);
    for args in [
        &["help", "tree", "list"][..],
        &["--config", "thread", "help", "tree", "--json"],
        &["help", "--config", "thread", "tree", "list"],
    ] {
        let run = record(&mut contracts, root, RUN, args, Some(0));
        assert_eq!(run["unit"], "tree");
        assert_eq!(run["group"], "tree");
        assert_eq!(run["argv"], json!(args));
    }
}

fn health(root: &Path, args: &[&str]) -> (i32, Value) {
    let words: Vec<OsString> = args.iter().map(OsString::from).collect();
    let reply = dispatch(root, &words, |_| panic!("health ran a unit")).unwrap();
    let value: Value = serde_json::from_str(&reply.stdout).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let findings = contract::check(&examples(dir.path()), "health.v1", &value);
    assert!(findings.is_empty(), "{value}: {findings:?}");
    assert_eq!(value["unit"], "cli");
    assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
    (reply.code, value["checks"][0].clone())
}

#[test]
fn health_answers_with_and_without_a_command_tree() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Where deploy starts it, nothing is beside the program.
    let (code, check) = health(root, &["--json", "health"]);
    assert_eq!((code, &check["level"]), (0, &json!("ok")));

    install(root, "owner", &["thread"]);
    install(root, "deploy", &["deploy", "restart"]);
    for args in [["--json", "health"], ["health", "--json"]] {
        let (code, check) = health(root, &args);
        assert_eq!((code, &check["level"]), (0, &json!("ok")));
        assert_eq!(check["detail"], "3 installed");
    }
    let plain = dispatch(root, &["health".into()], |_| panic!("health ran a unit")).unwrap();
    assert_eq!(plain.code, 0);
    assert!(plain.stdout.starts_with("cli "), "{}", plain.stdout);
    assert!(plain.stdout.contains("groups: 3 installed"));
}

#[test]
fn health_names_a_contested_group_and_fails_on_an_unreadable_tree() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // No unit can take the front's own health.
    install(root, "owner", &["health", "thread"]);
    let (code, check) = health(root, &["--json", "health"]);
    assert_eq!((code, &check["level"]), (0, &json!("warn")));
    assert_eq!(
        check["detail"],
        "installed units name the front's own health"
    );
    let fix = check["fix"].as_str().unwrap();
    assert!(fix.starts_with("rename or remove health in each installed unit;"));
    let mut contracts = Contracts::open(&examples(root)).unwrap();
    let help = record(&mut contracts, root, HELP, &["help", "--json"], None);
    assert_eq!(
        help["result"]["conflicts"],
        json!([{"group":"health","units":["cli","owner"]}])
    );

    install(root, "console", &["thread"]);
    let (code, check) = health(root, &["--json", "health"]);
    assert_eq!((code, &check["level"]), (0, &json!("warn")));
    assert_eq!(
        check["detail"],
        "installed units name the front's own health; more than one unit names thread"
    );
    let fix = check["fix"].as_str().unwrap();
    assert!(fix.contains("leave thread to one unit each"));

    std::fs::write(root.join("units/owner/unit.toml"), "name = [").unwrap();
    let (code, check) = health(root, &["--json", "health"]);
    assert_eq!((code, &check["level"]), (1, &json!("fail")));
    assert!(check["detail"].as_str().unwrap().contains("unit.toml"));
}
