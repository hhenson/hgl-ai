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
use hgl_ai_kit::command::{Command, Ctx, Done};

/// The checks command.
pub struct Checks;

const USAGE: &str = concat!(
    "usage: hgl-ai checks change|contracts|units|literals [--root DIR] [--base REV]\n",
    "       hgl-ai checks layers [--root DIR] FILE...",
);

impl Command for Checks {
    fn unit(&self) -> &str {
        "checks"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
        match options::command_args(ctx).first().map(String::as_str) {
            Some("change") => change::run(ctx),
            Some("contracts") => contracts::run(ctx),
            Some("units") => units::run(ctx),
            Some("literals") => literals::run(ctx),
            Some("layers") => layers::run(ctx),
            Some(other) => bail!("unknown command {other}; {USAGE}"),
            None => bail!("{USAGE}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::command::{EXIT_FAIL, EXIT_NOT_READY, WithValue, exit_code_for};
    use serde_json::json;

    fn req_ctx(args: &[&str], request: serde_json::Value) -> Ctx {
        Ctx {
            args: args.iter().map(|s| (*s).to_owned()).collect(),
            request: Some(request),
            ..Ctx::default()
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
            (&["checks", "health"][..], "unknown command health"),
            (&["checks", "change", "checks"][..], "unknown option checks"),
            (&["change", "checks"][..], "unknown option checks"),
        ] {
            let err = Checks
                .run(&Ctx {
                    args: args.iter().map(|s| (*s).to_owned()).collect(),
                    ..Ctx::default()
                })
                .unwrap_err();
            assert_eq!(exit_code_for(&err), EXIT_FAIL, "{args:?}: {err:#}");
            assert!(err.to_string().contains(needle), "{args:?}: {err:#}");
        }
    }
}
