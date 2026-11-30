use std::{fs::File, path::PathBuf};

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_gh::{
    Error, Settings, bump,
    exec::{GhLaunch, ReadOnly},
    release,
};

use super::{configured_gh, lift};
use crate::cmd::{Ctx, EXIT_OK, NotReady, build, note::read_bounded};

#[derive(clap::Args)]
pub(super) struct Args {
    /// Default: the repository of this task or checkout.
    #[arg(value_name = "REPO[:NAME]")]
    release: Option<String>,
    /// Preview the release without writing to GitHub or the hub.
    #[arg(long = "dry-run", required = true)]
    _dry_run: bool,
    /// Component to bump for semver releases (default: patch).
    #[arg(long, value_name = "major|minor|patch")]
    part: Option<bump::Part>,
    /// Preview merging this Homebrew target after its checks pass.
    #[arg(long, value_name = "TARGET")]
    merge: Option<String>,
}

#[derive(clap::Args)]
pub(super) struct ImportArgs {
    repo: String,
    file: PathBuf,
    /// Validate the file without connecting to the hub.
    #[arg(long)]
    dry_run: bool,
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
            args.part.is_none() && args.merge.is_none(),
            "--part and --merge require explicit version sources"
        );
        let summary = release.summary(&repo, revision);
        if ctx.json {
            println!("{summary}");
        } else {
            println!("{}", serde_json::to_string_pretty(&summary)?);
        }
        return Ok(EXIT_OK);
    };
    let gh = configured_gh(&cfg, GhLaunch::Operator)
        .map_err(|_| anyhow::anyhow!("cannot configure GitHub access"))?;
    let plan = bump::plan(
        &ReadOnly(gh),
        &settings,
        bump::PlanOpts {
            repo: &repo,
            release,
            revision,
            today: chrono::Utc::now().date_naive(),
            part: args.part,
            merge: args.merge.as_deref(),
        },
    )
    .await
    .map_err(lift)?;
    if ctx.json {
        println!("{}", serde_json::to_string(&plan)?);
    } else {
        print!("{plan}");
    }
    Ok(EXIT_OK)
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
