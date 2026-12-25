//! The checks unit (design/v3/3-contracts.md, checks): the repository's own rules, by
//! tool. A command, on the kit's command part. Each of the five commands reads a tree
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
pub mod diff;
#[cfg(test)]
mod embed;
pub mod finding;
pub mod health;
pub mod layers;
pub mod literals;
pub mod locks;
pub mod options;
pub mod recipe;
pub mod rust_source;
pub mod schema;
pub mod source;
mod test_code;
pub mod test_sleeps;
pub mod test_time;
pub mod units;

use anyhow::bail;
use hgl_ai_kit::{
    command::{Command, Ctx, Done},
    way::Check,
};

/// The checks command.
pub struct Checks;

const USAGE: &str = concat!(
    "usage: hgl-ai checks change|contracts|units|literals [--root DIR] [--base REV]\n",
    "       hgl-ai checks layers [--root DIR] FILE...\n",
    "       hgl-ai checks health [--json]",
);

impl Command for Checks {
    fn unit(&self) -> &str {
        "checks"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        health::checks(ctx)
    }

    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
        match options::command_args(ctx).first().map(String::as_str) {
            Some("change") => change::run(ctx),
            Some("contracts") => contracts::run(ctx),
            Some("units") => units::run(ctx),
            Some("literals") => literals::run(ctx),
            Some("layers") => layers::run(ctx),
            Some("health") => health::run(self, ctx),
            Some(other) => bail!("unknown command {other}; {USAGE}"),
            None => bail!("{USAGE}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::io;

    use super::*;
    use hgl_ai_kit::command::{
        EXIT_FAIL, EXIT_NOT_READY, EXIT_OK, EXIT_USAGE, WithValue, exit_code_for, parse,
        run as exec,
    };
    use hgl_ai_kit::testing::player::Contracts;
    use serde_json::{Value, json};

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

    fn call(args: &[&str], stdin: &str) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
        let mut input = stdin.as_bytes();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = exec(&Checks, &args, &mut input, &mut out, &mut err);
        let stdout = String::from_utf8(out).unwrap();
        let stderr = String::from_utf8(err).unwrap();
        (code, stdout, stderr)
    }

    fn assert_health_v1(value: &Value) {
        let mut contracts = Contracts::built().unwrap();
        let errors = contracts.check("health.v1", value);
        assert!(errors.is_empty(), "{errors:?}: {value}");
        assert_eq!(value["unit"], "checks");
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        let checks = value["checks"].as_array().unwrap();
        fn name(c: &Value) -> &str {
            c["name"].as_str().unwrap()
        }
        let names: Vec<&str> = checks.iter().map(name).collect();
        assert_eq!(names, ["git", "one-area", "schemas"]);
    }

    fn health_outcome(result: anyhow::Result<Done>) -> (i32, Value, String) {
        match result {
            Ok(done) => (EXIT_OK, done.value, done.text),
            Err(err) => {
                let code = exit_code_for(&err);
                let with = err.downcast_ref::<WithValue>().unwrap();
                (code, with.value.clone(), with.text.clone())
            }
        }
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
        let direct_run = health_outcome(Checks.run(&ctx(&["health"])));
        let grouped_run = health_outcome(Checks.run(&ctx(&["checks", "health"])));
        assert_eq!(grouped_run, direct_run);

        let (code, value, text) = direct_run;
        assert_health_v1(&value);
        let checks = value["checks"].as_array().unwrap();
        assert_eq!(checks[1]["level"], "ok");
        assert_eq!(checks[2]["level"], "ok");
        if code == EXIT_OK {
            assert_eq!(checks[0]["level"], "ok");
        } else {
            assert_eq!(code, EXIT_FAIL);
            assert_eq!(checks[0]["level"], "fail");
            assert!(checks[0]["fix"].is_string());
        }
        let header = format!("checks {}\n", env!("CARGO_PKG_VERSION"));
        assert!(text.starts_with(&header), "{text}");
        assert!(text.contains("ok   one-area:"), "{text}");
        assert!(text.contains("ok   schemas:"), "{text}");

        // Kit dispatch for `health` and `Checks::run` for `checks health` agree byte-for-byte.
        let direct_json = call(&["health", "--json"], "");
        let grouped_json = call(&["checks", "health", "--json"], "");
        assert_eq!(grouped_json, direct_json);
        let parsed: Value = serde_json::from_str(&direct_json.1).unwrap();
        assert_health_v1(&parsed);

        let direct_text = call(&["health"], "");
        let grouped_text = call(&["checks", "health"], "");
        assert_eq!(grouped_text, direct_text);
        assert_eq!(direct_text.1, format!("{text}\n"));
    }

    #[test]
    fn health_reports_git_failure_when_git_is_missing_from_path() {
        let empty_dir = tempfile::tempdir().unwrap();
        let path_val = empty_dir.path().as_os_str().to_owned();
        let env = BTreeMap::from([(OsString::from("PATH"), path_val)]);
        let mut missing = ctx(&["checks", "health"]);
        missing.env = env.clone();
        let err = Checks.run(&missing).unwrap_err();
        assert_eq!(exit_code_for(&err), EXIT_FAIL);
        let with = err.downcast_ref::<WithValue>().unwrap();
        assert_health_v1(&with.value);
        assert_eq!(with.value["checks"][0]["level"], "fail");
        assert!(with.value["checks"][0]["fix"].is_string());
        assert_eq!(with.value["checks"][1]["level"], "ok");
        assert_eq!(with.value["checks"][2]["level"], "ok");
        assert!(with.text.contains("FAIL git:"), "{}", with.text);
        assert!(with.text.contains("; fix: "), "{}", with.text);

        // `Command::checks` receives the same `Ctx` and reports the same checks.
        let direct = Ctx {
            args: vec!["health".into()],
            env,
            ..Ctx::default()
        };
        let rendered = health::render(&Checks, &Checks.checks(&direct)).unwrap_err();
        let direct_with = rendered.downcast_ref::<WithValue>().unwrap();
        assert_eq!(direct_with.value, with.value);
        assert_eq!(direct_with.text, with.text);
    }

    #[test]
    fn health_evaluate_validates_ok_and_failure_shapes_against_schema() {
        let ok_checks = health::evaluate(
            Ok("git version 2.47.0".into()),
            Ok(1),
            Ok("6 schemas, 27 protocol literals".into()),
        );
        let ok_done = health::render(&Checks, &ok_checks).unwrap();
        assert_health_v1(&ok_done.value);
        let expected_text = format!(
            "checks {}\n\
             ok   git: git version 2.47.0\n\
             ok   one-area: 1 exception row(s)\n\
             ok   schemas: 6 schemas, 27 protocol literals",
            env!("CARGO_PKG_VERSION")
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
        let valid = "# comment\n\nrecipes/\tcrates/build/tests/recipes.rs\n";
        assert_eq!(health::parse_one_area(valid), Ok(1));
        for bad in [
            "only-one-column\n",
            "recipes/\t\n",
            "recipes/\t padded.rs\n",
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
            &["checks", "health", "--root", "dir"][..],
            &["checks", "health", "--base", "main"][..],
            &["health", "--unknown"][..],
        ] {
            let err = Checks.run(&ctx(args)).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_USAGE, "{args:?}: {err:#}");
            let msg = err.to_string();
            assert!(msg.contains("usage: hgl-ai checks health"), "{msg}");
        }

        for args in [&["health"][..], &["checks", "health"][..]] {
            let err = Checks.run(&req_ctx(args, json!({}))).unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_USAGE, "{args:?}: {err:#}");
            let msg = err.to_string();
            assert!(msg.contains("takes no --request"), "{msg}");
        }

        let (code, out, err) = call(&["checks", "health", "extra"], "");
        assert_eq!(code, EXIT_USAGE);
        assert!(out.is_empty(), "{out}");
        assert!(err.contains("usage: hgl-ai checks health"), "{err}");

        let (code, out, err) = call(&["checks", "health", "--request", "-"], "{}");
        assert_eq!(code, EXIT_USAGE);
        assert!(out.is_empty(), "{out}");
        assert!(err.contains("takes no --request"), "{err}");

        let raw = ["checks".into(), "health".into()];
        let parsed = parse(&raw, &mut io::empty()).unwrap();
        assert_eq!(parsed.args, ["checks", "health"]);
    }
}
