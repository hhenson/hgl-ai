//! `hgl-ai gh release-back REPO [--history full|squash] [--dry-run | --once]` (hgl-ai#835, #836).

use std::sync::Arc;

use chrono::Utc;
use hgl_ai_bus::Bus;
use hgl_ai_gh::Settings;
use hgl_ai_gh::exec::{GhCli, GhLaunch};
use hgl_ai_gh::release_back::promote::{BusAlerts, PassOpts, PassOutcome, release_pass};
use hgl_ai_gh::release_back::{
    self, History, PrepareOpts, port::providers_from_settings, store::BusReleaseStore,
};

use super::lift;
use crate::cmd::{Ctx, EXIT_FAIL, EXIT_NOT_READY, EXIT_OK};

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
    /// Run one release pass and exit (3 while the candidate's checks or a reply are pending).
    #[arg(long, conflicts_with_all = ["dry_run", "write_baseline"])]
    pub(super) once: bool,
}

pub(super) async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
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

    if args.dry_run {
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
        return Ok(EXIT_OK);
    }

    // §12.6: passes until the attempt is released, fails or stops (one with --once).
    let release_cfg = settings.release_config.clone().unwrap_or_default();
    let checks = release_cfg
        .repos
        .get(&hgl_ai_proto::repo_key(&args.repo))
        .map(|r| r.checks.clone())
        .unwrap_or_default();
    let alerts = BusAlerts {
        bus: &bus,
        settings: &settings,
    };
    let holder = format!("release-back:{}", cfg.host);
    loop {
        hgl_ai_gh::guard::Guard::new(Some(&bus), None)
            .check("a release-back pass")
            .await
            .map_err(lift)?;
        let opts = PassOpts {
            prepare: PrepareOpts::from_settings(
                &settings,
                &args.repo,
                args.history,
                Utc::now(),
                &known_owners,
                &repo_pins,
            )
            .map_err(lift)?,
            checks: &checks,
            reply_author: release_cfg.reply_author.as_deref(),
            holder: &holder,
        };
        let outcome = Box::pin(release_pass(
            &providers.fork,
            &providers.public,
            &providers.public,
            &store,
            &alerts,
            &opts,
        ))
        .await
        .map_err(lift)?;
        let (state, detail, code) = describe(&outcome);
        if matches!(outcome, PassOutcome::Waiting(_)) && !args.once {
            eprintln!("{}: {detail}; next pass in {}s", args.repo, POLL.as_secs());
            tokio::time::sleep(POLL).await;
            continue;
        }
        if ctx.json {
            println!(
                "{}",
                serde_json::json!({ "repo": args.repo, "state": state, "detail": detail })
            );
        } else {
            println!("{}: {state}: {detail}", args.repo);
        }
        return Ok(code);
    }
}

/// How often a waiting release looks at its candidate's checks and replies again.
const POLL: std::time::Duration = std::time::Duration::from_secs(30);

fn describe(outcome: &PassOutcome) -> (&'static str, String, i32) {
    match outcome {
        PassOutcome::Released {
            attempt,
            release_commit,
        } => (
            "released",
            format!("attempt {attempt} confirmed at {release_commit}"),
            EXIT_OK,
        ),
        PassOutcome::Nothing(d) => ("nothing", d.clone(), EXIT_OK),
        PassOutcome::Waiting(d) => ("waiting", d.clone(), EXIT_NOT_READY),
        PassOutcome::Held(d) => ("held", d.clone(), EXIT_NOT_READY),
        PassOutcome::Failed { attempt, reason } => {
            ("failed", format!("attempt {attempt}: {reason}"), EXIT_FAIL)
        }
        PassOutcome::Stopped(d) => ("stopped", d.clone(), EXIT_FAIL),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_map_to_exit_codes() {
        let r = "a".repeat(40);
        let cases = [
            (
                PassOutcome::Released {
                    attempt: "a1".into(),
                    release_commit: r,
                },
                "released",
                EXIT_OK,
            ),
            (PassOutcome::Nothing("n".into()), "nothing", EXIT_OK),
            (PassOutcome::Waiting("w".into()), "waiting", EXIT_NOT_READY),
            (PassOutcome::Held("h".into()), "held", EXIT_NOT_READY),
            (
                PassOutcome::Failed {
                    attempt: "a1".into(),
                    reason: "x".into(),
                },
                "failed",
                EXIT_FAIL,
            ),
            (PassOutcome::Stopped("s".into()), "stopped", EXIT_FAIL),
        ];
        for (outcome, state, code) in cases {
            let (s, _, c) = describe(&outcome);
            assert_eq!((s, c), (state, code));
        }
    }
}
