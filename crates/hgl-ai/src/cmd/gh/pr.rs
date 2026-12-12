//! `hgl-ai gh pr timeline`: stage times from existing records (hgl-ai#1740). Read-only.

use chrono::NaiveDate;
use hgl_ai_bus::Bus;
use hgl_ai_gh::Settings;
use hgl_ai_gh::exec::GhLaunch;
use hgl_ai_gh::review_record::timeline;

use super::super::{Ctx, EXIT_OK};

#[derive(clap::Subcommand)]
pub(super) enum PrCmd {
    /// A pull request's stage times, each with its record and the gap from the line before;
    /// or, with `--day`, the table of the pull requests merged that day.
    Timeline(TimelineArgs),
}

#[derive(clap::Args)]
pub(super) struct TimelineArgs {
    #[arg(value_parser = crate::cmd::repo_arg, required_unless_present = "day", requires = "pr")]
    repo: Option<String>,
    pr: Option<u64>,
    /// A date, YYYY-MM-DD, in `[owner] timezone`.
    #[arg(long, conflicts_with_all = ["repo", "pr"])]
    day: Option<NaiveDate>,
    /// The timeline is always read-only.
    #[arg(long = "dry-run")]
    _dry_run: bool,
}

pub(super) async fn run(ctx: &Ctx, cmd: PrCmd) -> anyhow::Result<i32> {
    let PrCmd::Timeline(args) = cmd;
    let cfg = ctx.load_config()?;
    let settings = Settings::from_config(&cfg)?;
    let bus = Bus::connect(&cfg).await?;
    let gh = super::configured_gh(&cfg, GhLaunch::Operator)?;
    let forge_for = |repo: &str| hgl_ai_gh::forge::for_repo(&gh, &settings, repo).map_err(Box::new);
    let (json, text) = match (args.day, args.repo, args.pr) {
        (Some(day), ..) => {
            let report = timeline::day(&bus, forge_for, &settings, cfg.owner.timezone, day)
                .await
                .map_err(super::lift)?;
            (serde_json::to_string(&report)?, report.render())
        }
        (None, Some(repo), Some(pr)) => {
            let forge = forge_for(&repo).map_err(|e| super::lift(*e))?;
            let found = timeline::pull(&bus, &forge, &settings, &repo, pr)
                .await
                .map_err(super::lift)?;
            (serde_json::to_string(&found)?, found.render())
        }
        _ => anyhow::bail!("give REPO and PR, or --day DATE"),
    };
    if ctx.json {
        println!("{json}");
    } else {
        print!("{text}");
    }
    Ok(EXIT_OK)
}
