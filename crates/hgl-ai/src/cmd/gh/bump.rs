use std::{
    fs::File,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::io::AsyncReadExt;

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_gh::{
    Error, Settings, bump,
    exec::{Gh, GhCli, GhLaunch, ReadOnly},
    release,
};

use super::{configured_gh, lift};
use crate::cmd::{Ctx, EXIT_OK, NotReady, build, note::read_bounded};

#[derive(clap::Args)]
pub(super) struct Args {
    /// Default: the repository of this task or checkout.
    #[arg(value_name = "REPO[:NAME]")]
    pub(super) release: Option<String>,
    /// Preview the release without writing to GitHub or the hub.
    #[arg(long)]
    pub(super) dry_run: bool,
    /// Component to bump for semver releases (default: patch).
    #[arg(long, value_name = "major|minor|patch")]
    part: Option<bump::Part>,
    /// Merge this Homebrew target after verifying its formula and exact-head CI.
    #[arg(long, value_name = "TARGET")]
    merge: Option<String>,
    /// Merge the single configured Homebrew target after verification.
    #[arg(long, conflicts_with = "merge")]
    merge_tap: bool,
}

#[derive(clap::Args)]
pub(super) struct ImportArgs {
    pub(super) repo: String,
    pub(super) file: PathBuf,
    /// Validate the file without connecting to the hub.
    #[arg(long)]
    pub(super) dry_run: bool,
}

#[cfg(test)]
impl Args {
    /// The smallest parsed invocation, for the dispatch path's audit tests.
    pub(super) fn for_test(dry_run: bool) -> Self {
        Args {
            release: Some("alpha".into()),
            dry_run,
            part: None,
            merge: None,
            merge_tap: false,
        }
    }
}

pub(super) async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let selector = match args.release {
        Some(r) => r,
        None => build::repo_name(None, &std::env::current_dir()?)
            .map_err(|_| anyhow::anyhow!("name the repository: hgl-ai gh bump REPO --dry-run"))?,
    };
    let (repo, name) = bump::parse_selector(&selector).map_err(lift)?;
    let cfg = ctx.load_config()?;
    let settings = Settings::from_config(&cfg)?;
    let bus = Bus::connect(&cfg).await?;
    let (file, revision) = release::load(&bus, &repo).await.map_err(lift)?;
    let release = file.select(&repo, name.as_deref()).map_err(lift)?;
    let release::Entry::Sources(release) = release else {
        anyhow::ensure!(
            args.dry_run && args.part.is_none() && args.merge.is_none() && !args.merge_tap,
            "execution, --part and --merge require explicit version sources"
        );
        let summary = release.summary(&repo, revision);
        if ctx.json {
            println!("{summary}");
        } else {
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        return Ok(EXIT_OK);
    };
    let merge = if args.merge_tap {
        Some(release.single_tap_name().map_err(lift)?)
    } else {
        args.merge.as_deref()
    };
    let options = bump::PlanOpts {
        repo: &repo,
        release,
        revision,
        today: chrono::Utc::now().date_naive(),
        part: args.part,
        merge,
    };
    if !args.dry_run {
        let gh = owner_client().await?;
        anyhow::ensure!(
            cfg.github.token_file.is_some(),
            "set github.token_file to the fleet author credential"
        );
        let fleet = configured_gh(&cfg, GhLaunch::Release)
            .map_err(|_| anyhow::anyhow!("cannot load the fleet author credential"))?;
        let config = ctx.config_path()?;
        let binary = std::env::current_exe()?;
        let execution = bump::Execution {
            plan: options,
            interval: std::time::Duration::from_secs(30),
        };
        let result = Box::pin(bump::execute(
            &gh,
            &fleet,
            &settings,
            &bus,
            execution,
            async |pr, head| {
                land_bump(&binary, &config, &repo, pr, head)
                    .await
                    .map_err(|e| *e)
            },
        ))
        .await
        .map_err(lift)?;
        if ctx.json {
            println!("{}", serde_json::to_string(&result)?);
        } else {
            println!("{result}");
        }
        return Ok(EXIT_OK);
    }
    let gh = configured_gh(&cfg, GhLaunch::Operator)
        .map_err(|_| anyhow::anyhow!("cannot configure GitHub access"))?;
    let plan = bump::plan(&ReadOnly(gh), &settings, options)
        .await
        .map_err(lift)?;
    if ctx.json {
        println!("{}", serde_json::to_string(&plan)?);
    } else {
        print!("{plan}");
    }
    Ok(EXIT_OK)
}

// Read only the bounded JSON result. gh land writes progress and external diagnostics to stderr.
async fn land_bump(
    binary: &Path,
    config: &Path,
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<bool, Box<Error>> {
    let failure = || {
        Error::Invalid(format!(
            "could not run gh land for {repo}#{pr}; inspect the landing and rerun gh bump"
        ))
    };
    let mut child = tokio::process::Command::new(binary)
        .arg("--config")
        .arg(config)
        .arg("--json")
        .args([
            "gh",
            "land",
            repo,
            &pr.to_string(),
            head,
            "--no-update",
            "--timeout",
            "2m",
            "--interval",
            "15s",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| failure())?;
    const LIMIT: usize = 64 * 1024;
    let mut body = Vec::new();
    child
        .stdout
        .take()
        .expect("piped")
        .take(LIMIT as u64 + 1)
        .read_to_end(&mut body)
        .await
        .map_err(|_| failure())?;
    let code = child.wait().await.map_err(|_| failure())?.code();
    landing_result(
        code,
        if body.len() <= LIMIT { &body } else { &[] },
        repo,
        pr,
        head,
    )
}

fn landing_result(
    code: Option<i32>,
    body: &[u8],
    repo: &str,
    pr: u64,
    head: &str,
) -> Result<bool, Box<Error>> {
    match code {
        Some(0) => Ok(true),
        Some(10) => Err(Error::Bus(BusError::Unreachable {
            url: "configured hub".into(),
            reason: "gh land lost contact with the hub; restore connectivity and rerun gh bump"
                .into(),
        })
        .into()),
        Some(3) => {
            let result: serde_json::Value = serde_json::from_slice(body).unwrap_or_default();
            if result["outcome"] == "WAIT" && result["head"] == head {
                return Ok(false);
            }
            let reason = result["line"]
                .as_str()
                .map(hgl_ai_gh::land::status_line)
                .filter(|line| !line.trim().is_empty())
                .unwrap_or_else(|| "inspect gh land for the gate decision".into());
            Err(Error::LandingStopped(format!(
                "landing stopped for {repo}#{pr} at {head}: {reason}; resolve the gate and rerun gh bump"
            )).into())
        }
        _ => Err(Error::Invalid(format!(
            "gh land failed for {repo}#{pr} at {head}; inspect the landing and rerun gh bump"
        ))
        .into()),
    }
}

pub(super) async fn import(ctx: &Ctx, args: ImportArgs) -> anyhow::Result<i32> {
    let (repo, name) = bump::parse_selector(&args.repo).map_err(lift)?;
    anyhow::ensure!(name.is_none(), "import takes a repository name");
    let input = File::open(args.file).map_err(|_| anyhow::anyhow!("cannot open release.toml"))?;
    let text = read_bounded(input, "release.toml", hgl_ai_bus::MAX_VALUE_BYTES)?;
    let revision = if args.dry_run {
        release::Config::parse(&repo, &text).map_err(lift)?;
        None
    } else {
        let bus = Bus::connect(&ctx.load_config()?).await?;
        release::import_config(&bus, &repo, &text, false)
            .await
            .map_err(|error| match error {
                Error::Bus(BusError::Conflict { .. }) => {
                    NotReady("release configuration changed during import; retry".into()).into()
                }
                other => lift(other),
            })?
    };
    if ctx.json {
        println!(
            "{}",
            serde_json::json!({"key": release::config_key(&repo), "revision": revision})
        );
    } else if let Some(revision) = revision {
        println!("release.{repo} revision {revision}");
    } else {
        println!("Valid release.toml for {repo}");
    }
    Ok(EXIT_OK)
}

/// Pin the operator credential for this invocation. The library checks its login
/// before taking the execution lease and again immediately before publishing a tag.
async fn owner_client() -> anyhow::Result<GhCli> {
    let mut gh = GhCli {
        launch: GhLaunch::Release,
        ..Default::default()
    };
    let result = gh
        .exec(
            ["auth", "token", "--hostname", "github.com"]
                .map(str::to_owned)
                .to_vec(),
            None,
        )
        .await
        .map_err(|_| anyhow::anyhow!("cannot resolve the owner's GitHub credential"))?;
    let token = result.stdout.trim();
    anyhow::ensure!(
        result.ok
            && !token.is_empty()
            && token.len() <= 8192
            && !token.contains(char::is_whitespace),
        "cannot resolve the owner's GitHub credential"
    );
    gh.token = Some(token.into());
    Ok(gh)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn delegated_landing_only_retries_exact_head_wait_and_preserves_hub_exit() {
        let head = "a".repeat(40);
        let run = |outcome: &str, sha: &str| {
            let body = serde_json::json!({"outcome":outcome, "head":sha, "line":"review refused\nghp_abcdefghijklmnopqrstuvwxyz0123456789"});
            landing_result(Some(3), body.to_string().as_bytes(), "test", 7, &head)
        };
        assert!(matches!(run("WAIT", &head), Ok(false)));
        for (kind, sha) in [
            ("BLOCKED", head.as_str()),
            ("HOLD", &head),
            ("PARTIAL", &head),
            ("WAIT", "stale"),
        ] {
            let Error::LandingStopped(reason) = *run(kind, sha).unwrap_err() else {
                panic!("expected terminal gate");
            };
            assert!(reason.contains("review refused"));
            assert!(!reason.contains('\n') && !reason.contains("ghp_"));
        }
        assert!(matches!(
            *landing_result(Some(10), b"", "test", 7, &head).unwrap_err(),
            Error::Bus(BusError::Unreachable { .. })
        ));
        assert!(matches!(
            *landing_result(Some(3), b"untrusted output", "test", 7, &head).unwrap_err(),
            Error::LandingStopped(_)
        ));
    }
}
