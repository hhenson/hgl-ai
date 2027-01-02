//! The checks unit (design/v3/3-contracts.md, checks): the repository's own rules, by
//! tool. A command, on the kit's command part. Each file check reads a tree
//! (the checkout, or the one that a request gives) and, for `change` and `contracts`,
//! the base, and prints findings that name the rule and the file
//! (`contracts/checks/cmd.checks.<name>.v1`). It never builds a unit.
//!
//! The code is v2's `crates/ci`, moved (see README.md for the commit and the table of
//! what came from where).

pub mod batch;
mod callers;
pub mod change;
pub mod contracts;
pub mod copies;
pub mod diff;
#[cfg(test)]
mod embed;
pub mod finding;
pub mod health;
pub mod layers;
pub mod libs;
mod link;
pub mod literals;
pub mod locks;
pub mod options;
mod reads;
pub mod recipe;
mod release_workflow;
pub mod rust_source;
pub mod schema;
mod scripts;
mod settings;
pub mod skills;
pub mod source;
mod test_code;
pub mod test_sleeps;
pub mod test_time;
mod tiers;
pub mod units;
mod versions;

use std::sync::LazyLock;

use anyhow::bail;
use hgl_ai_kit::{
    command::{Command, Ctx, Done, run_parsed},
    service::BUILD_COMMIT,
    way::Check,
};

/// The checks command.
pub struct Checks;

/// The package's version, with the commit that this program was built from where the build
/// was stamped: the builder reads from it which rules an installed program knows.
static VERSION: LazyLock<String> = LazyLock::new(|| version(BUILD_COMMIT));

fn version(commit: Option<&str>) -> String {
    hgl_ai_kit::service::version(env!("CARGO_PKG_VERSION"), commit)
}

const USAGE: &str = concat!(
    "usage: hgl-ai checks change|contracts|units|literals [--root DIR] [--base REV] [--rule RULE]...\n",
    "       hgl-ai checks layers [--root DIR] [--rule RULE]... FILE...\n",
    "       hgl-ai checks settings [--root DIR]\n",
    "       hgl-ai checks skills [--root DIR] [--rule RULE]...\n",
    "       hgl-ai checks health [--json]",
);

/// Run `cmd` through `health` argument pre-validation and the kit's dispatcher.
pub fn dispatch(
    cmd: &dyn Command,
    args: &[String],
    parse: impl FnOnce(&[String], &mut dyn std::io::Read) -> anyhow::Result<Ctx>,
    stdin: &mut dyn std::io::Read,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    let parsed = health::precheck(args).and_then(|()| parse(args, stdin));
    run_parsed(cmd, args, parsed, stdin, out, err)
}

impl Checks {
    fn run_with(cmd: &dyn Command, ctx: &Ctx) -> anyhow::Result<Done> {
        match options::command_args(ctx).first().map(String::as_str) {
            Some("change") => change::run(ctx),
            Some("contracts") => contracts::run(ctx),
            Some("units") => units::run(ctx),
            Some("settings") => settings::run(ctx),
            Some("literals") => literals::run(ctx),
            Some("layers") => layers::run(ctx),
            Some("skills") => skills::run(ctx),
            Some("health") => health::run(cmd, ctx),
            Some(other) => bail!("unknown command {other}; {USAGE}"),
            None => bail!("{USAGE}"),
        }
    }
}

impl Command for Checks {
    fn unit(&self) -> &str {
        "checks"
    }

    fn version(&self) -> &str {
        &VERSION
    }

    fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        health::checks(ctx)
    }

    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
        Self::run_with(self, ctx)
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;
    use hgl_ai_kit::command::{
        EXIT_FAIL, EXIT_NOT_READY, EXIT_OK, EXIT_USAGE, WithValue, exit_code_for, parse,
    };
    use hgl_ai_kit::testing::player::Contracts;
    use serde_json::{Value, json};

    /// `Checks` with an injected `git` probe outcome, so unit tests spawn no processes, and
    /// the version of a build with any stamp.
    struct StubChecks(fn() -> Result<String, String>, String);

    impl Command for StubChecks {
        fn unit(&self) -> &str {
            "checks"
        }

        fn version(&self) -> &str {
            &self.1
        }

        fn checks(&self, _ctx: &Ctx) -> Vec<Check> {
            health::checks_with_git((self.0)())
        }

        fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
            Checks::run_with(self, ctx)
        }
    }

    fn ctx(args: &[&str]) -> Ctx {
        Ctx {
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            ..Ctx::default()
        }
    }

    fn req_ctx(args: &[&str], request: serde_json::Value) -> Ctx {
        Ctx {
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            request: Some(request),
            ..Ctx::default()
        }
    }

    fn call(cmd: &dyn Command, args: &[&str], stdin: &str) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let mut r = stdin.as_bytes();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = dispatch(cmd, &args, parse, &mut r, &mut out, &mut err);
        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        (code, stdout, stderr)
    }

    fn assert_health_v1(value: &Value) {
        let mut contracts = Contracts::built().unwrap();
        let errors = contracts.check("health.v1", value);
        assert!(errors.is_empty(), "{errors:?}: {value}");
        assert_eq!(value["unit"], "checks");
        assert_eq!(value["version"], *VERSION);
        let checks = value["checks"].as_array().unwrap();
        fn name(c: &Value) -> &str {
            c["name"].as_str().unwrap()
        }
        let names: Vec<&str> = checks.iter().map(name).collect();
        assert_eq!(names, ["git", "one-area", "schemas"]);
    }

    #[test]
    fn settings_prints_each_current_path_once_with_local_metadata() {
        let request = json!({"tree": {
            "units/demo/service-readers.tsv": "demo/main:Settings\t-",
            "units/checks/settings.tsv": "demo\tlimit\t1\tservice\tno\tmove: legacy\tdemo/main:Settings",
            "units/demo/src/main.rs": "struct Settings {\n/// setting: 4 | file | move: quota\nlimit: Option<u64> }"
        }});
        let done = Checks
            .run(&req_ctx(&["checks", "settings"], request))
            .unwrap();
        let row = "demo\tlimit\t4\tservice\tfile\tmove: quota\tdemo/main:Settings";
        assert_eq!(done.value["rows"], json!([row]));
        assert_eq!(
            done.text,
            format!("# unit\tname\tdefault\tsource\tlive\treason\treader\n{row}")
        );
    }

    #[test]
    fn request_runs_match_with_or_without_leading_checks_group() {
        let pass = json!({
            "tree": { "units/a/src/lib.rs": "b" },
            "base": { "units/a/src/lib.rs": "a" }
        });
        assert_eq!(
            Checks
                .run(&req_ctx(&["checks", "change"], pass.clone()))
                .unwrap(),
            Checks.run(&req_ctx(&["change"], pass)).unwrap()
        );

        let fail = json!({
            "tree": { "units/a/src/lib.rs": "b", "units/b/src/lib.rs": "b" },
            "base": { "units/a/src/lib.rs": "a", "units/b/src/lib.rs": "a" }
        });
        let direct = Checks.run(&req_ctx(&["change"], fail.clone())).unwrap_err();
        let grouped = Checks
            .run(&req_ctx(&["checks", "change"], fail))
            .unwrap_err();
        assert_eq!(exit_code_for(&direct), EXIT_NOT_READY);
        assert_eq!(exit_code_for(&grouped), EXIT_NOT_READY);
        assert_eq!(
            grouped.downcast_ref::<WithValue>().unwrap().value,
            direct.downcast_ref::<WithValue>().unwrap().value
        );
        assert_eq!(
            grouped.downcast_ref::<WithValue>().unwrap().text,
            direct.downcast_ref::<WithValue>().unwrap().text
        );
    }

    #[test]
    fn rejects_missing_malformed_and_repeated_groups() {
        for (args, needle) in [
            (&[][..], USAGE),
            (&["checks"][..], USAGE),
            (&["checks", "checks"][..], "unknown command checks"),
            (
                &["checks", "checks", "change"][..],
                "unknown command checks",
            ),
            (
                &["checks", "checks", "checks", "change"][..],
                "unknown command checks",
            ),
            (&["checks", "unknown"][..], "unknown command unknown"),
            (&["checks", "--root", "dir"][..], "unknown command --root"),
            (&["checks", ""][..], "unknown command "),
            (&["CHECKS", "change"][..], "unknown command CHECKS"),
            (&["checks ", "change"][..], "unknown command checks "),
            (&["checks=change"][..], "unknown command checks=change"),
            (
                &["checks", "checks", "health"][..],
                "unknown command checks",
            ),
            (&["checks", "change", "checks"][..], "unknown option checks"),
            (&["change", "checks"][..], "unknown option checks"),
        ] {
            let err = Checks.run(&ctx(args)).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_FAIL, "{args:?}: {err:#}");
            assert!(err.to_string().contains(needle), "{args:?}: {err:#}");
        }
    }

    #[test]
    fn health_matches_with_or_without_leading_checks_group_and_validates_schema() {
        let stub = StubChecks(|| Ok("git version 2.47.0".into()), VERSION.clone());
        let direct_run = stub.run(&ctx(&["health"])).unwrap();
        let grouped_run = stub.run(&ctx(&["checks", "health"])).unwrap();
        assert_eq!(grouped_run, direct_run);

        assert_health_v1(&direct_run.value);
        let checks = direct_run.value["checks"].as_array().unwrap();
        assert_eq!(checks[0]["level"], "ok");
        assert_eq!(checks[1]["level"], "ok");
        assert_eq!(checks[2]["level"], "ok");
        let header = format!("checks {}\n", *VERSION);
        assert!(direct_run.text.starts_with(&header), "{}", direct_run.text);
        assert!(direct_run.text.contains("ok   git: git version 2.47.0"));
        assert!(direct_run.text.contains("ok   one-area:"));
        assert!(direct_run.text.contains("ok   schemas:"));

        // Kit dispatch for `health` and `Checks::run` for `checks health` agree byte-for-byte.
        let direct_json = call(&stub, &["health", "--json"], "");
        let grouped_json = call(&stub, &["checks", "health", "--json"], "");
        assert_eq!(grouped_json, direct_json);
        assert_eq!(direct_json.0, EXIT_OK);
        assert!(direct_json.2.is_empty(), "{}", direct_json.2);
        let parsed: Value = serde_json::from_str(&direct_json.1).unwrap();
        assert_health_v1(&parsed);

        let direct_text = call(&stub, &["health"], "");
        let grouped_text = call(&stub, &["checks", "health"], "");
        assert_eq!(grouped_text, direct_text);
        assert_eq!(direct_text.0, EXIT_OK);
        assert_eq!(direct_text.1, format!("{}\n", direct_run.text));
        assert!(direct_text.2.is_empty(), "{}", direct_text.2);
    }

    #[test]
    fn health_names_the_commit_of_a_stamped_build_alone() {
        let package = env!("CARGO_PKG_VERSION");
        let stamp = "0123456789abcdef0123456789abcdef01234567";
        for (commit, expected) in [
            (Some(stamp), format!("{package} (0123456789ab)")),
            (None, package.to_owned()),
        ] {
            let stub = StubChecks(|| Ok("git version 2.47.0".into()), version(commit));
            for args in [&["health"][..], &["checks", "health"]] {
                let (code, text, _) = call(&stub, args, "");
                assert_eq!(code, EXIT_OK);
                assert_eq!(text.lines().next(), Some(&*format!("checks {expected}")));

                let (code, out, _) = call(&stub, &[args, &["--json"]].concat(), "");
                assert_eq!(code, EXIT_OK);
                let value: Value = serde_json::from_str(&out).unwrap();
                assert_eq!(value["version"], expected);
            }
        }
        // The program itself names the stamp of its own build.
        assert_eq!(Checks.version(), version(BUILD_COMMIT));
    }

    #[test]
    fn health_reports_git_failure_identically_in_both_forms() {
        let stub = StubChecks(|| Err("cannot run git: not found".into()), VERSION.clone());
        let direct_json = call(&stub, &["health", "--json"], "");
        let grouped_json = call(&stub, &["checks", "health", "--json"], "");
        assert_eq!(grouped_json, direct_json);
        assert_eq!(direct_json.0, EXIT_FAIL);
        assert!(
            direct_json.2.contains("a check failed"),
            "{}",
            direct_json.2
        );
        let parsed: Value = serde_json::from_str(&direct_json.1).unwrap();
        assert_health_v1(&parsed);
        assert_eq!(parsed["checks"][0]["level"], "fail");
        assert!(parsed["checks"][0]["fix"].is_string());
        assert_eq!(parsed["checks"][1]["level"], "ok");
        assert_eq!(parsed["checks"][2]["level"], "ok");

        let direct_text = call(&stub, &["health"], "");
        let grouped_text = call(&stub, &["checks", "health"], "");
        assert_eq!(grouped_text, direct_text);
        assert_eq!(direct_text.0, EXIT_FAIL);
        assert!(direct_text.1.contains("FAIL git:"), "{}", direct_text.1);
        assert!(direct_text.1.contains("; fix: "), "{}", direct_text.1);
        assert!(
            direct_text.1.contains("ok   one-area:"),
            "{}",
            direct_text.1
        );
        assert!(direct_text.1.contains("ok   schemas:"), "{}", direct_text.1);
    }

    #[test]
    fn health_evaluate_validates_ok_and_failure_shapes_against_schema() {
        let ok_checks = health::evaluate(
            Ok("git version 2.47.0".into()),
            health::parse_one_area(""),
            Ok("6 schemas, 27 protocol literals".into()),
        );
        let ok_done = health::render(&Checks, &ok_checks).unwrap();
        assert_health_v1(&ok_done.value);
        let expected_text = format!(
            "checks {}\n\
             ok   git: git version 2.47.0\n\
             ok   one-area: 0 exception row(s)\n\
             ok   schemas: 6 schemas, 27 protocol literals",
            *VERSION
        );
        assert_eq!(ok_done.text, expected_text);

        let bad_checks = health::evaluate(
            Err("broken\nFAIL forged: line\x1b[31m".into()),
            Err("one-area.tsv:1: bad entry".into()),
            Err("protocol.tsv:2: missing reason".into()),
        );
        let bad_err = health::render(&Checks, &bad_checks).unwrap_err();
        assert_eq!(exit_code_for(&bad_err), EXIT_FAIL);
        let with = bad_err.downcast_ref::<WithValue>().unwrap();
        assert_health_v1(&with.value);
        assert_eq!(with.text.lines().count(), 4, "{}", with.text);
        assert!(!with.text.contains('\x1b'), "{}", with.text);
        for check in with.value["checks"].as_array().unwrap() {
            assert_eq!(check["level"], "fail");
            assert!(check["fix"].is_string());
        }
    }

    #[test]
    fn health_parsers_reject_invalid_embedded_tables() {
        let valid = "# comment\n\nassets/\tunits/demo/tests/assets.rs\n";
        assert_eq!(health::parse_one_area(valid), Ok(1));
        for bad in [
            "only-one-column\n",
            "assets/\t\n",
            "assets/\t padded.rs\n",
            "../escape\ta.rs\n",
            "/abs/path\ta.rs\n",
            "/\ta.rs\n",
        ] {
            assert!(health::parse_one_area(bad).is_err(), "{bad:?}");
        }

        assert!(health::probe_schemas("localhost\tloopback\n").is_ok());
        assert!(health::probe_schemas("no-tab-here\n").is_err());
        assert!(health::probe_schemas("dup\tone\ndup\ttwo\n").is_err());
    }

    #[test]
    fn health_rejects_extra_args_and_request_with_usage() {
        for args in [
            &["health", "extra"][..],
            &["checks", "health", "extra"][..],
            &["health", "--root", "dir"][..],
            &["checks", "health", "--root", "dir"][..],
            &["checks", "health", "--base", "main"][..],
            &["health", "--unknown"][..],
            &["health", "--json=true"][..],
            &["checks", "health", "--json=true"][..],
        ] {
            let err = Checks.run(&ctx(args)).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_USAGE, "{args:?}: {err:#}");
            let msg = err.to_string();
            assert!(msg.contains("usage: hgl-ai checks health"), "{msg}");

            let (code, out, err) = call(&Checks, args, "");
            assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{args:?}");
            assert!(err.contains("usage: hgl-ai checks health"), "{err}");
        }

        for args in [&["health"][..], &["checks", "health"][..]] {
            let err = Checks.run(&req_ctx(args, json!({}))).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_USAGE, "{args:?}: {err:#}");
            let msg = err.to_string();
            assert!(msg.contains("takes no --request"), "{msg}");
        }

        for (args, stdin) in [
            (&["health", "--request", "-"][..], "{}"),
            (&["health", "--request", "-"], "{"),
            (&["checks", "health", "--request", "-"], "{}"),
            (&["checks", "health", "--request", "-"], "{"),
            (&["health", "--request=-", "--json"], "{"),
            (&["checks", "health", "--request", "missing.json"], ""),
            (&["--request", "missing.json", "health"], ""),
            (&["health", "--request"], ""),
        ] {
            let (code, out, err) = call(&Checks, args, stdin);
            assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{args:?}");
            assert!(err.contains("takes no --request"), "{err}");
        }

        for args in [
            &["checks", "health", "--host-file"][..],
            &["health", "--host-file", "--json"],
            &["checks", "health", "--host-file", "--json"],
        ] {
            let (code, out, err) = call(&Checks, args, "");
            assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{args:?}");
            assert!(err.contains("--host-file needs a file"), "{err}");
        }

        for args in [
            &["health", "--host-file=--json", "--json"][..],
            &["checks", "health", "--host-file=--json", "--json"],
        ] {
            let args = args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>();
            health::precheck(&args).unwrap();
            let parsed = parse(&args, &mut io::empty()).unwrap();
            assert_eq!(
                parsed.host_file.as_deref(),
                Some(std::path::Path::new("--json"))
            );
            assert!(parsed.json);
        }

        let raw = ["checks".into(), "health".into()];
        let parsed = parse(&raw, &mut io::empty()).unwrap();
        assert_eq!(parsed.args, ["checks", "health"]);
    }
}
