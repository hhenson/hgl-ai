//! `hgl-ai gh release-back REPO [--history full|squash] --dry-run` (hgl-ai#835).

use std::sync::Arc;

use chrono::Utc;
use hgl_ai_bus::Bus;
use hgl_ai_gh::Settings;
use hgl_ai_gh::exec::{GhCli, GhLaunch};
use hgl_ai_gh::release_back::{
    self, History, PrepareOpts, port::providers_from_settings, store::BusReleaseStore,
};

use super::lift;
use crate::cmd::{Ctx, EXIT_OK};

#[derive(clap::Args)]
pub(super) struct Args {
    /// Fleet repository to release back.
    #[arg(value_parser = crate::cmd::repo_arg)]
    pub(super) repo: String,
    /// Release history construction mode (default: full).
    #[arg(long, default_value = "full", value_name = "full|squash")]
    pub(super) history: History,
    /// Build and print the release commit, manifest and record preview without pushing or writing.
    #[arg(long, conflicts_with = "write_baseline")]
    pub(super) dry_run: bool,
    /// Cut-over step 3 (§12.8): record the initial baseline commit B and set fork `public` to B.
    #[arg(long, value_name = "SHA", conflicts_with = "dry_run")]
    pub(super) write_baseline: Option<String>,
}

pub(super) async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    if !args.dry_run && args.write_baseline.is_none() {
        anyhow::bail!(
            "release-back execution without --dry-run (or --write-baseline) is not yet implemented (hgl-ai#836); pass --dry-run"
        );
    }
    let cfg = ctx.load_config()?;
    let settings = Settings::from_config(&cfg)?;
    let bus = Bus::connect(&cfg).await?;
    let store = BusReleaseStore::new(&bus);

    let merge_token_file = cfg.github.merge_token_file.clone();
    let gh_factory = Arc::new(move |token_file: Option<&str>| {
        let mut gh = GhCli {
            launch: GhLaunch::Operator,
            merge_token_file: merge_token_file.clone(),
            ..GhCli::default()
        };
        if let Some(p) = token_file {
            let expanded = hgl_ai_config::expand(p).map_err(|e| Box::new(e.into()))?;
            gh = gh.with_token_file(&expanded).map_err(Box::new)?;
        }
        Ok(gh)
    });

    let providers =
        providers_from_settings(&settings, cfg.github.token_file.clone(), Some(gh_factory));

    if let Some(commit) = args.write_baseline.as_deref() {
        let holder = format!("release-back-baseline:{}", cfg.host);
        let record = Box::pin(release_back::write_baseline(
            &providers.fork,
            &providers.public,
            &store,
            &args.repo,
            "main",
            commit,
            &holder,
        ))
        .await
        .map_err(lift)?;
        if ctx.json {
            println!("{}", serde_json::to_string(&record)?);
        } else {
            println!("Recorded release baseline for {} at {}", args.repo, commit);
        }
        return Ok(EXIT_OK);
    }

    let known_owners: Vec<&str> = providers.known_owners.iter().map(String::as_str).collect();
    let repo_pins = release_back::repo_pins_from_settings(&settings);
    let opts = PrepareOpts::from_settings(
        &settings,
        &args.repo,
        args.history,
        Utc::now(),
        &known_owners,
        &repo_pins,
    )
    .map_err(lift)?;

    let plan = Box::pin(release_back::plan_dry_run(
        &providers.fork,
        &providers.public,
        &store,
        &opts,
    ))
    .await
    .map_err(lift)?;

    if ctx.json {
        println!("{}", serde_json::to_string(&plan)?);
    } else {
        print!("{plan}");
    }
    Ok(EXIT_OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn non_dry_run_refuses_in_slice_4a() {
        let ctx = Ctx {
            config_path: None,
            json: false,
        };
        let args = Args {
            repo: "alpha".into(),
            history: History::Full,
            dry_run: false,
            write_baseline: None,
        };
        let err = run(&ctx, args).await.unwrap_err().to_string();
        assert!(err.contains("--dry-run"), "{err}");
    }
}
