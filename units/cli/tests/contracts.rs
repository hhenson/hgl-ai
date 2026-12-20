//! The run contract describes a routing decision, including the original argv.
//! Capture the handoff directly so the unit tier never starts another program.

mod support;

use std::ffi::OsString;
use std::path::Path;

use hgl_ai_cli::{Unit, dispatch};
use hgl_ai_kit::testing::{contract, player::Contracts};
use serde_json::{Value, json};
use support::{install, roots};

const RUN: &str = "cmd.cli.run.v1";
const HELP: &str = "cmd.cli.help.v1";

#[test]
fn installed_manifests() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR")).join("unit.toml");
    contract::files(&roots(), &manifest, |id, value| {
        assert_eq!(id, "file.unit.v1");
        Unit::parse(&toml::to_string(value).unwrap()).map(|_| ())
    })
    .assert_clean();

    let own: Value = toml::from_str(&std::fs::read_to_string(manifest).unwrap()).unwrap();
    assert_eq!(own["provides"], json!([RUN, HELP]));
    assert_eq!(own["consumes"], json!(["file.unit.v1"]));
    assert!(contract::check(&roots(), "file.unit.v1", &own).is_empty());
}

fn record(root: &Path, id: &str, args: &[&str], child: Option<i32>) -> Value {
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
    let findings = Contracts::open(&roots()).unwrap().check(id, &run);
    assert!(findings.is_empty(), "{run}: {findings:?}");
    run
}

#[test]
fn programs_and_refusals_match_the_run_examples() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    install(root, "owner", &["thread"]);
    install(root, "deploy", &["deploy", "restart"]);
    let mut contracts = Contracts::open(&roots()).unwrap();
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
        let actual = record(root, RUN, &args, child);
        assert!(
            contract::within(&expected, &actual),
            "{expected} vs {actual}"
        );
    }
    for ex in bad {
        assert!(!contracts.check(RUN, &ex.value).is_empty());
    }
    let usage = record(root, RUN, &["--json"], None);
    assert_eq!(usage["exit"], 2);
    assert_eq!(usage["result"]["error"], "no group");
}

#[test]
fn help_and_dispatch_agree_on_owners_and_conflicts() {
    let root = tempfile::tempdir().unwrap();
    let root = root.path();
    install(root, "owner", &["thread"]);
    install(root, "deploy", &["deploy", "restart"]);
    let help = record(root, HELP, &["help", "--json"], None);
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
    let help = record(root, HELP, &["--json", "help"], None);
    assert_eq!(help["exit"], 1);
    assert_eq!(help["result"]["groups"].as_array().unwrap().len(), 1);
    assert_eq!(
        help["result"]["conflicts"],
        json!([{"group":"thread","units":["deploy","owner"]}])
    );
    let conflict = record(root, RUN, &["thread", "--json"], None);
    assert_eq!(conflict["exit"], 1);
    assert_eq!(conflict["result"]["error"], "group of two units");
    assert_eq!(conflict["result"]["units"], json!(["deploy", "owner"]));
    assert_eq!(record(root, RUN, &["deploy"], Some(0))["unit"], "deploy");

    let mut contracts = Contracts::open(&roots()).unwrap();
    for ex in contracts.examples(HELP).unwrap().1 {
        assert!(!contracts.check(HELP, &ex.value).is_empty());
    }
}

#[test]
fn a_manifest_cannot_select_another_directory() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    install(root, "owner", &["thread"]);
    install(root, "console", &["thread"]);
    let file = root.join("units/console/unit.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    for name in ["owner", "../owner"] {
        std::fs::write(&file, text.replace("console", name)).unwrap();
        let refused = record(root, RUN, &["thread", "--json"], None);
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
