//! `hgl-ai config check FILE`: parse one configuration file with this binary's
//! schema and report what a deploy of this binary would refuse (hgl-ai#942).
//! `hgl-ai-deploy` runs it from the staged binary against every configuration
//! on the host before installing anything, so the configuration edit and the
//! binary swap never have to land at the same moment by hand.

use super::{Ctx, EXIT_FAIL, EXIT_OK};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(clap::Subcommand)]
enum Cmd {
    /// Check one configuration file: parse and validate it with this binary's
    /// schema, and report the deployment values its checks need but it lacks.
    /// Exits non-zero on any problem.
    Check {
        /// The configuration file to check.
        file: std::path::PathBuf,
    },
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    match args.cmd {
        Cmd::Check { file } => check(ctx, &file),
    }
}

fn check(ctx: &Ctx, file: &std::path::Path) -> anyhow::Result<i32> {
    let mut problems: Vec<String> = Vec::new();
    match hgl_ai_config::Config::load(file) {
        Ok(cfg) => {
            for m in cfg.missing_deployment_values() {
                problems.push(format!("missing {}: {}; fix: {}", m.name, m.detail, m.fix));
            }
        }
        Err(e) => problems.push(e.to_string()),
    }
    if ctx.json {
        println!("{}", serde_json::to_string_pretty(&problems)?);
    } else if problems.is_empty() {
        println!("ok: {}", file.display());
    } else {
        for p in &problems {
            println!("FAIL {p}");
        }
    }
    Ok(if problems.is_empty() {
        EXIT_OK
    } else {
        EXIT_FAIL
    })
}
