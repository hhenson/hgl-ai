use std::{
    fs::File,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::io::AsyncReadExt;

use hgl_ai_bus::{Bus, BusError};
use hgl_ai_gh::{
    Error, Settings, bot_request, bump,
    exec::{Gh, GhCli, GhLaunch, ReadOnly},
    guard::Checked,
    lock::HubLocks,
    progress::HubProgress,
    release,
};

use super::{lift, repo_gh};
use crate::cmd::{Ctx, EXIT_OK, NotReady, build, note::read_bounded};

#[derive(clap::Args)]
pub(super) struct Args {
    /// Default: the repository of this task or checkout.
    #[arg(value_name = "REPO[:NAME]")]
    pub(super) release: Option<String>,
    /// Preview the release without writing to the forge or the hub.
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
    settings.ensure_not_tap(&repo).map_err(lift)?;
    let bus = Bus::connect(&cfg).await?;
    let (mut file, mut revision) = release::load(&bus, &repo).await.map_err(lift)?;
    if !args.dry_run && bump::released_back(&settings, &repo) {
        use hgl_ai_gh::release_back::store::{BusReleaseStore, ReleaseStore};
        if let Some((record, _)) = BusReleaseStore::new(&bus)
            .load_version(&repo)
            .await
            .map_err(lift)?
        {
            let working = repo_gh(&cfg, &settings, &repo, GhLaunch::Operator)?;
            revision = bump::recover_config(
                &working,
                &settings,
                &repo,
                name.as_deref(),
                &record,
                &mut file,
                revision,
            )
            .await
            .map_err(lift)?;
        }
    }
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
    let app = bump::released_back(&settings, &repo)
        .then(|| super::release_back::publication_client(&settings, &repo))
        .transpose()?;
    if !args.dry_run {
        let gh = owner_client(&settings, &repo).await?;
        let fleet = if bump::released_back(&settings, &repo) {
            repo_gh(&cfg, &settings, &repo, GhLaunch::Release)?
        } else {
            fleet_client(&cfg, &settings, &repo)?
        };
        let config = ctx.config_path()?;
        let binary = std::env::current_exe()?;
        let execution = bump::Execution {
            plan: options,
            interval: std::time::Duration::from_secs(30),
        };
        let hooks = bump::Hooks::new(
            &HubLocks,
            &HubProgress,
            async |guard, pr, head| {
                let checked = Checked::new(&gh, guard);
                bot_request::request(&checked, &settings, &bus, &repo, pr, head)
                    .await
                    .map(|_| ())
            },
            async |pr, head| {
                land_bump(&binary, &config, &repo, pr, head)
                    .await
                    .map_err(|e| *e)
            },
        );
        let result = Box::pin(bump::execute(
            &gh,
            &fleet,
            app.as_ref().unwrap_or(&fleet),
            &settings,
            &bus,
            execution,
            hooks,
        ))
        .await
        .map_err(lift)?;
        let result = match result {
            bump::Outcome::Released(report) => report,
            bump::Outcome::Landed { commit, tag } => {
                return Box::pin(super::release_back::publish_bump(ctx, repo, commit, tag)).await;
            }
        };
        if ctx.json {
            println!("{}", serde_json::to_string(&result)?);
        } else {
            println!("{result}");
        }
        return Ok(EXIT_OK);
    }
    let gh = repo_gh(&cfg, &settings, &repo, GhLaunch::Operator)?;
    let app = app.map(ReadOnly);
    let plan = bump::plan(&ReadOnly(gh), app.as_ref(), &settings, options)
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
        let cfg = ctx.load_config()?;
        Settings::from_config(&cfg)?
            .ensure_not_tap(&repo)
            .map_err(lift)?;
        let bus = Bus::connect(&cfg).await?;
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

/// Pin the operator credential for `repo`'s resolved GitHub host for this invocation. The
/// library checks its login before taking the execution lease and again immediately before
/// publishing a tag.
async fn owner_client(settings: &Settings, repo: &str) -> anyhow::Result<GhCli> {
    owner_client_with(
        GhCli {
            launch: GhLaunch::Release,
            ..Default::default()
        },
        settings,
        repo,
    )
    .await
}

async fn owner_client_with(gh: GhCli, settings: &Settings, repo: &str) -> anyhow::Result<GhCli> {
    owner_client_for(gh, &bump::publication_target(settings, repo).map_err(lift)?).await
}

/// The owner's credential for an already resolved GitHub target, such as the public side of a
/// released-back repository (FORGE-17's tag push and supersession).
pub(super) async fn owner_client_for(
    gh: GhCli,
    resolved: &hgl_ai_gh::forge::ResolvedRepo,
) -> anyhow::Result<GhCli> {
    let host = hgl_ai_gh::forge::github::release_host(resolved).map_err(lift)?;
    let result = gh
        .exec(
            ["auth", "token", "--hostname", host]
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
    Ok(gh.with_host_token(host, token))
}

/// Resolve and host-bind the fleet author credential for `repo` (honoring per-repo credential
/// overrides before falling back to `[github] token_file`).
fn fleet_client(
    cfg: &hgl_ai_config::Config,
    settings: &Settings,
    repo: &str,
) -> anyhow::Result<GhCli> {
    let base = GhCli {
        launch: GhLaunch::Release,
        merge_token_file: cfg.github.merge_token_file.clone(),
        ..Default::default()
    };
    fleet_client_with(base, settings, repo)
}

fn fleet_client_with(base: GhCli, settings: &Settings, repo: &str) -> anyhow::Result<GhCli> {
    let resolved = settings.resolved_repo(repo);
    let host = hgl_ai_gh::forge::github::release_host(&resolved).map_err(lift)?;
    let cred = settings.role_credential_for(repo);
    let token_path = cred
        .token_file
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("set github.token_file to the fleet author credential"))?;
    let path_str = token_path
        .to_str()
        .ok_or_else(|| anyhow::anyhow!("cannot load the fleet author credential"))?;
    let expanded = hgl_ai_config::expand(path_str)
        .map_err(|_| anyhow::anyhow!("cannot load the fleet author credential"))?;
    let mut loaded = base
        .with_token_file(&expanded)
        .map_err(|_| anyhow::anyhow!("cannot load the fleet author credential"))?;
    loaded.token_host = Some(host.to_owned());
    Ok(loaded)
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

    #[tokio::test]
    async fn owner_client_binds_distinct_host_credentials_and_refuses_cross_host_bot_requests() {
        use hgl_ai_gh::{
            bot_request::{self, Request},
            forge::{ForgeProvider, ResolvedRepo},
        };
        use std::os::unix::fs::PermissionsExt as _;

        const HEAD: &str = "1f461fa77bba922fe81383df4c475feb58b7c233";
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let log_path = dir.path().join("release-owner.log");
        let pull_path = dir.path().join("pull.json");
        std::fs::write(
            &pull_path,
            include_str!("../../../../gh/tests/fixtures/pr-open.json"),
        )
        .unwrap();
        let draft = dir.path().join("gh.draft");
        let program = dir.path().join("gh");
        let script = format!(
            r#"#!/bin/sh
set -eu
classify_slot() {{
  case "${{1:-}}" in
    "") printf 'empty' ;;
    "release-pub-owner-tok") printf 'release-pub' ;;
    "release-ent-owner-tok") printf 'release-ent' ;;
    *) printf 'nonempty-other' ;;
  esac
}}
printf 'GH_TOKEN=%s|GH_ENTERPRISE_TOKEN=%s|GITHUB_TOKEN=%s|GITHUB_ENTERPRISE_TOKEN=%s|ARGV=%s\n' \
  "$(classify_slot "${{GH_TOKEN:-}}")" \
  "$(classify_slot "${{GH_ENTERPRISE_TOKEN:-}}")" \
  "$(classify_slot "${{GITHUB_TOKEN:-}}")" \
  "$(classify_slot "${{GITHUB_ENTERPRISE_TOKEN:-}}")" \
  "$(printf '%s' "$*" | tr '\n' ' ')" >> "{log}"
case "$*" in
  "auth token --hostname github.com")
    printf 'release-pub-owner-tok\n'
    ;;
  "auth token --hostname forge-ent.example.test")
    printf 'release-ent-owner-tok\n'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/user")
    printf '{{"login":"ent-owner"}}'
    ;;
  *"--hostname github.com"*" user")
    printf '{{"login":"pub-owner"}}'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/issues/7/comments?per_page=100"*)
    printf 'HTTP/2.0 200 OK\r\n\r\n[]'
    ;;
  *"--hostname github.com"*"repos/pub-owner/alpha/issues/7/comments?per_page=100"*)
    printf 'HTTP/2.0 200 OK\r\n\r\n[]'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/pulls/7/reviews?per_page=100"*)
    printf 'HTTP/2.0 200 OK\r\n\r\n[]'
    ;;
  *"--hostname github.com"*"repos/pub-owner/alpha/pulls/7/reviews?per_page=100"*)
    printf 'HTTP/2.0 200 OK\r\n\r\n[]'
    ;;
  *"--hostname forge-ent.example.test"*"https://forge-ent.example.test/service/v3/repos/ent-owner/beta/pulls/7")
    cat "{pull}"
    ;;
  *"--hostname github.com"*"repos/pub-owner/alpha/pulls/7")
    cat "{pull}"
    ;;
  *)
    echo "unexpected gh invocation: $*" >&2
    exit 1
    ;;
esac
"#,
            log = log_path.display(),
            pull = pull_path.display(),
        );
        std::fs::write(&draft, script).unwrap();
        assert!(
            std::process::Command::new("cp")
                .args([&draft, &program])
                .status()
                .unwrap()
                .success()
        );
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();

        let mut cfg = hgl_ai_config::Config::new("fixture-host");
        cfg.github.owner = "pub-owner".into();
        cfg.github.repos = vec!["alpha".into(), "beta".into(), "gamma".into()];
        cfg.github.review_bot = "chatgpt-codex-connector".into();
        let mut settings = Settings::from_config(&cfg).unwrap();
        settings.resolved_repos.insert(
            "alpha".into(),
            ResolvedRepo::from_legacy_github(
                "pub-owner",
                "alpha",
                "https://github.com/pub-owner/alpha.git",
            ),
        );
        settings.resolved_repos.insert(
            "beta".into(),
            ResolvedRepo::new(
                "beta",
                ForgeProvider::Github,
                "ent-owner",
                "https://forge-ent.example.test/service",
                "https://forge-ent.example.test/service/v3",
                "https://forge-ent.example.test/service/ent-owner/beta.git",
            ),
        );
        settings.resolved_repos.insert(
            "gamma".into(),
            ResolvedRepo::new(
                "gamma",
                ForgeProvider::Forgejo,
                "fj-owner",
                "https://forgejo.example.test/forge",
                "https://forgejo.example.test/forge/api/v1",
                "https://forgejo.example.test/forge/fj-owner/gamma.git",
            ),
        );

        let base = GhCli {
            launch: GhLaunch::Release,
            program: program.display().to_string(),
            timeout: std::time::Duration::from_secs(10),
            scrub_env: vec![
                "GH_TOKEN".into(),
                "GH_ENTERPRISE_TOKEN".into(),
                "GITHUB_TOKEN".into(),
                "GITHUB_ENTERPRISE_TOKEN".into(),
                "GH_HOST".into(),
            ],
            ..Default::default()
        };

        // 1. Public release caller acquires and pins the github.com owner credential.
        let pub_gh = owner_client_with(base.clone(), &settings, "alpha")
            .await
            .unwrap();
        assert_eq!(pub_gh.token_host.as_deref(), Some("github.com"));
        bot_request::verify_owner(&pub_gh, &settings, "alpha")
            .await
            .unwrap();
        assert_eq!(
            bot_request::check(&pub_gh, &settings, "alpha", 7, HEAD)
                .await
                .unwrap(),
            Request::Needed
        );
        let pub_log = std::fs::read_to_string(&log_path).unwrap();
        let pub_lines: Vec<&str> = pub_log.lines().collect();
        assert_eq!(
            pub_lines[0],
            "GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=empty|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|ARGV=auth token --hostname github.com"
        );
        assert!(pub_lines[1..].iter().all(|l| {
            l.starts_with(
                "GH_TOKEN=release-pub|GH_ENTERPRISE_TOKEN=empty|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|",
            ) && l.contains("--hostname github.com")
        }));

        // 2. Enterprise release caller acquires and pins the enterprise host owner credential.
        std::fs::write(&log_path, "").unwrap();
        let ent_gh = owner_client_with(base.clone(), &settings, "beta")
            .await
            .unwrap();
        assert_eq!(ent_gh.token_host.as_deref(), Some("forge-ent.example.test"));
        bot_request::verify_owner(&ent_gh, &settings, "beta")
            .await
            .unwrap();
        assert_eq!(
            bot_request::check(&ent_gh, &settings, "beta", 7, HEAD)
                .await
                .unwrap(),
            Request::Needed
        );
        let ent_log = std::fs::read_to_string(&log_path).unwrap();
        let ent_lines: Vec<&str> = ent_log.lines().collect();
        assert_eq!(
            ent_lines[0],
            "GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=empty|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|ARGV=auth token --hostname forge-ent.example.test"
        );
        assert!(ent_lines[1..].iter().all(|l| {
            l.starts_with(
                "GH_TOKEN=empty|GH_ENTERPRISE_TOKEN=release-ent|GITHUB_TOKEN=empty|GITHUB_ENTERPRISE_TOKEN=empty|",
            ) && l.contains("--hostname forge-ent.example.test")
        }));

        // 3. Cross-host reuse of either release owner client and non-GitHub profiles are refused
        // before spawning gh.
        std::fs::write(&log_path, "").unwrap();
        assert!(matches!(
            bot_request::verify_owner(&pub_gh, &settings, "beta").await,
            Err(Error::Auth(_))
        ));
        assert!(matches!(
            bot_request::check(&pub_gh, &settings, "beta", 7, HEAD).await,
            Err(Error::Auth(_))
        ));
        assert!(matches!(
            bot_request::verify_owner(&ent_gh, &settings, "alpha").await,
            Err(Error::Auth(_))
        ));
        assert!(matches!(
            bot_request::check(&ent_gh, &settings, "alpha", 7, HEAD).await,
            Err(Error::Auth(_))
        ));
        assert!(
            owner_client_with(base.clone(), &settings, "gamma")
                .await
                .is_err()
        );
        let refused_log = std::fs::read_to_string(&log_path).unwrap();
        assert!(
            refused_log.is_empty(),
            "cross-host release credential or non-GitHub profile must not spawn gh:\n{refused_log}"
        );

        // 4. fleet_client_with resolves per-repo credential override before global token_file,
        // pins token_host to the resolved host, and refuses non-GitHub profiles.
        let global_tok = dir.path().join("fleet-global.tok");
        let ent_tok = dir.path().join("fleet-ent.tok");
        for (p, v) in [(&global_tok, "fleet-pub-tok"), (&ent_tok, "fleet-ent-tok")] {
            std::fs::write(p, format!("{v}\n")).unwrap();
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        settings.role_credential.token_file = Some(global_tok);
        settings.repo_credentials.insert(
            "beta".into(),
            hgl_ai_gh::forge::RoleCredential {
                role: Some("fleet".into()),
                token_file: Some(ent_tok),
                landing_token_file: None,
            },
        );
        let pub_fleet = fleet_client_with(base.clone(), &settings, "alpha").unwrap();
        assert_eq!(pub_fleet.token_host.as_deref(), Some("github.com"));
        assert_eq!(pub_fleet.token.as_deref(), Some("fleet-pub-tok"));
        let ent_fleet = fleet_client_with(base.clone(), &settings, "beta").unwrap();
        assert_eq!(
            ent_fleet.token_host.as_deref(),
            Some("forge-ent.example.test")
        );
        assert_eq!(ent_fleet.token.as_deref(), Some("fleet-ent-tok"));
        assert!(fleet_client_with(base, &settings, "gamma").is_err());
    }
}
