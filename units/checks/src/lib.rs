//! The checks unit (design/v3/3-contracts.md, checks): the repository's own rules, by
//! tool. A command, on the kit's command part. Each of the four commands reads a tree
//! (the checkout, or the one that a request gives) and, for `change` and `contracts`,
//! the base, and prints findings that name the rule and the file
//! (`contracts/checks/cmd.checks.<name>.v1`). It never builds a unit.
//!
//! The code is v2's `crates/ci`, moved (see README.md for the commit and the table of
//! what came from where).

pub mod change;
pub mod contracts;
pub mod diff;
pub mod finding;
pub mod literals;
pub mod locks;
pub mod options;
pub mod recipe;
pub mod rust_source;
pub mod schema;
pub mod source;
pub mod units;

use anyhow::bail;
use hgl_ai_kit::command::{Command, Ctx, Done};

/// The checks command.
pub struct Checks;

const USAGE: &str =
    "usage: hgl-ai checks change|contracts|units|literals [--root DIR] [--base REV]";

impl Command for Checks {
    fn unit(&self) -> &str {
        "checks"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
        match ctx.args.first().map(String::as_str) {
            Some("change") => change::run(ctx),
            Some("contracts") => contracts::run(ctx),
            Some("units") => units::run(ctx),
            Some("literals") => literals::run(ctx),
            Some(other) => bail!("unknown command {other}; {USAGE}"),
            None => bail!("{USAGE}"),
        }
    }
}
