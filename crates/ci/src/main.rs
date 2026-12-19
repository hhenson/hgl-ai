use std::{path::PathBuf, process::ExitCode};

use clap::{Args, Parser, Subcommand};

#[macro_use]
mod common;
mod compare_tests;
mod deployment;
#[cfg(all(test, unix))]
mod guards_test;
mod image;
mod rust_source;
mod scripts;
mod select;
mod structure;
mod test_sleeps;
mod test_time;
mod timer_loops;
mod v3;
mod workspace;

#[derive(Parser)]
#[command(about = "Repository CI checkers, workspace test runner and role image tooling")]
struct Cli {
    #[command(subcommand)]
    command: Check,
}

#[derive(Subcommand)]
enum Check {
    DeploymentLiterals {
        #[arg(long)]
        root: Option<PathBuf>,
        #[arg(long)]
        inventory: bool,
    },
    Structure {
        #[command(flatten)]
        scan: ScanArgs,
        #[arg(long, env = "HGL_AI_STRUCTURE_BASE")]
        base: Option<String>,
    },
    TestSleeps {
        #[command(flatten)]
        scan: ScanArgs,
        #[arg(long, env = "HGL_AI_STRUCTURE_BASE")]
        base: Option<String>,
    },
    TestTime(ScanArgs),
    TimerLoops(ScanArgs),
    TestWorkspace(workspace::Options),
    /// Check Rust recipe filters against both workspace test lists.
    TestSchedule,
    /// List and verify full recipe test selections on this platform.
    TestInventory(workspace::inventory::Options),
    /// Compare two `cargo test -- --list` outputs. Exit 1 if any test was lost.
    CompareTests {
        before: PathBuf,
        after: PathBuf,
        /// Omit individual kept names for pull request reports.
        #[arg(long)]
        summary: bool,
    },
    /// ci/v3-gate.sh: every contract parses and has an ok and a bad example.
    V3Contracts {
        #[arg(long)]
        root: Option<PathBuf>,
    },
    /// ci/v3-gate.sh: each v3 lock file takes only the root lock's packages.
    V3Locks {
        #[arg(long)]
        root: Option<PathBuf>,
        /// Lock files, relative to the root.
        #[arg(required = true)]
        locks: Vec<String>,
    },
    /// Role image tooling (containers/).
    Image {
        #[command(subcommand)]
        command: image::ImageCommand,
    },
}

#[derive(Args)]
struct ScanArgs {
    #[arg(long)]
    root: Option<PathBuf>,
    #[arg(long)]
    print: bool,
}

fn root(path: Option<PathBuf>) -> PathBuf {
    path.unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../.."))
}

fn main() -> ExitCode {
    let (name, failure, result) = match Cli::parse().command {
        Check::DeploymentLiterals {
            root: path,
            inventory,
        } => ("", 2, deployment::run(&root(path), inventory)),
        Check::Structure { scan, base } => (
            "structure: ",
            2,
            structure::run(&root(scan.root), base.as_deref(), scan.print),
        ),
        Check::TestSleeps { scan, base } => (
            "test-sleeps: ",
            2,
            test_sleeps::run(&root(scan.root), base.as_deref(), scan.print),
        ),
        Check::TestTime(scan) => (
            "test-time: ",
            2,
            test_time::run(&root(scan.root), scan.print),
        ),
        Check::TimerLoops(scan) => (
            "timer-loops: ",
            2,
            timer_loops::run(&root(scan.root), scan.print),
        ),
        Check::TestWorkspace(options) => ("", 1, workspace::run(&options)),
        Check::TestSchedule => ("test-schedule: ", 1, workspace::inventory::schedule::run()),
        Check::TestInventory(options) => {
            ("test-inventory: ", 1, workspace::inventory::run(options))
        }
        Check::CompareTests {
            before,
            after,
            summary,
        } => (
            "compare-tests: ",
            2,
            compare_tests::run(&before, &after, summary),
        ),
        Check::V3Contracts { root: path } => ("v3-contracts: ", 2, v3::contracts(&root(path))),
        Check::V3Locks { root: path, locks } => ("v3-locks: ", 2, v3::locks(&root(path), &locks)),
        Check::Image { command } => ("image: ", 1, image::run(&root(None), command)),
    };
    match result {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("{name}{error:#}");
            ExitCode::from(failure)
        }
    }
}
