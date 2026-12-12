//! `hgl-ai gh release-back REPO [--history full|squash] [--dry-run | --once]` (hgl-ai#835, #836).

use std::path::PathBuf;
use std::sync::Arc;

use chrono::Utc;
use hgl_ai_bus::Bus;
use hgl_ai_gh::Settings;
use hgl_ai_gh::exec::{GhCli, GhLaunch};
use hgl_ai_gh::forge::github::app::ReleaseCredentials;
use hgl_ai_gh::release_back::port::{ConfiguredProviders, providers_from_settings};
use hgl_ai_gh::release_back::promote::{BusAlerts, PassOpts, PassOutcome, release_pass};
use hgl_ai_gh::release_back::version::{self, VersionOpts, VersionOutcome, publish_pass};
use hgl_ai_gh::release_back::{
    self, History, PrepareOpts,
    store::{BusReleaseStore, ReleaseStore},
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

fn release_providers(cfg: &hgl_ai_config::Config, settings: &Settings) -> ConfiguredProviders {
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

    providers_from_settings(settings, cfg.github.token_file.clone(), Some(gh_factory))
}

pub(super) async fn fleet_token(
    ctx: &Ctx,
    path: PathBuf,
    publication: Option<String>,
) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let signer = ReleaseCredentials::load(&cfg, &path).map_err(lift)?;
    if let Some(repo) = publication {
        let file = cfg
            .release
            .as_ref()
            .and_then(|r| r.repos.get(&repo))
            .and_then(|r| r.publication_token_file.as_deref())
            .ok_or_else(|| {
                anyhow::anyhow!("configure release.repos.{repo}.publication_token_file")
            })?;
        signer
            .publication_token(&repo, file.as_ref())
            .await
            .map_err(lift)?;
    } else {
        signer.serve().await.map_err(lift)?;
    }
    Ok(EXIT_OK)
}

pub(super) async fn watch(
    ctx: &Ctx,
    apps: Option<PathBuf>,
    verify_credentials: bool,
) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    if verify_credentials {
        ReleaseCredentials::verify_rollout(&cfg).map_err(lift)?;
    }
    let settings = Settings::from_config(&cfg)?;
    let credentials = apps
        .as_ref()
        .map(|path| ReleaseCredentials::load(&cfg, path).map_err(lift))
        .transpose()?;
    if verify_credentials {
        let service = credentials
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("--verify-credentials requires --apps"))?;
        service.refresh(true).await.map_err(lift)?;
        println!("Verified release and fleet installation grants");
        return Ok(EXIT_OK);
    }
    let bus = Bus::connect(&cfg).await?;
    let providers = release_providers(&cfg, &settings);
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let shutdown = async move {
        tokio::select! {
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
    };
    let refresh = async || {
        if let Some(service) = &credentials {
            service.refresh(false).await?;
        }
        Ok(())
    };
    release_back::schedule::watch_with_refresh(&bus, &settings, &providers, refresh, shutdown)
        .await
        .map_err(lift)?;
    Ok(EXIT_OK)
}

pub(super) async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let settings = Settings::from_config(&cfg)?;
    let bus = Bus::connect(&cfg).await?;
    let store = BusReleaseStore::new(&bus);
    let providers = release_providers(&cfg, &settings);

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
        let opts = PassOpts::from_settings(
            &settings,
            PrepareOpts::from_settings(
                &settings,
                &args.repo,
                args.history,
                Utc::now(),
                &known_owners,
                &repo_pins,
            )
            .map_err(lift)?,
            &holder,
        );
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

#[derive(clap::Args)]
pub(super) struct PublishArgs {
    /// Fleet repository whose recorded version release to publish.
    #[arg(value_parser = crate::cmd::repo_arg)]
    pub(super) repo: String,
    /// The owner's history choice for the release back of the version (default: full).
    #[arg(long, default_value = "full", value_name = "full|squash")]
    pub(super) history: History,
    /// Run one pass and exit (3 while a release back, the tag or a run is pending).
    #[arg(long)]
    pub(super) once: bool,
}

#[derive(clap::Args)]
pub(super) struct SupersedeArgs {
    #[arg(value_parser = crate::cmd::repo_arg)]
    pub(super) repo: String,
    /// The version recorded as never published.
    pub(super) version: String,
}

pub(super) fn tap_clients(
    cfg: &hgl_ai_config::Config,
    settings: &Settings,
    release: &hgl_ai_gh::bump::Release,
) -> anyhow::Result<Vec<(String, GhCli)>> {
    let mut clients = Vec::new();
    for target in &release.targets {
        if let hgl_ai_gh::forge::version_only::Target::HomebrewTap { repo, .. } = target {
            let client = super::repo_gh(cfg, settings, repo, GhLaunch::Release)?;
            anyhow::ensure!(
                client.token.is_some(),
                "configure the tap profile's fleet credential for {repo}"
            );
            clients.push((repo.clone(), client));
        }
    }
    Ok(clients)
}

pub(super) fn publication_client(settings: &Settings, repo: &str) -> anyhow::Result<GhCli> {
    let public = hgl_ai_gh::bump::publication_target(settings, repo).map_err(lift)?;
    let host = hgl_ai_gh::exec::host_for_resolved(&public).map_err(lift)?;
    let token = providers_from_settings(settings, None, None)
        .public
        .publication_token(repo)
        .map_err(lift)?;
    Ok(GhCli {
        launch: GhLaunch::Release,
        ..GhCli::default()
    }
    .with_host_token(host, token))
}

/// The owner's GitHub client for the public side (the tag push alone), the fleet App's client
/// (reads, the workflow start, verification), the repository's release entry, the providers
/// and the hub, for FORGE-17 and FORGE-12.
struct Owner {
    settings: Settings,
    bus: Bus,
    gh: GhCli,
    app: GhCli,
    working: GhCli,
    config: hgl_ai_gh::release::Config,
    plan: hgl_ai_gh::bump::PublicationPlan,
    landing: Option<(String, String)>,
    host: String,
    providers: release_back::port::ConfiguredProviders,
    /// The public (GitHub) repository, as the release back resolves it.
    public: hgl_ai_gh::forge::ResolvedRepo,
}

impl Owner {
    async fn connect(ctx: &Ctx, repo: &str) -> anyhow::Result<Self> {
        let cfg = ctx.load_config()?;
        let settings = Settings::from_config(&cfg)?;
        let bus = Bus::connect(&cfg).await?;
        let (mut config, revision) = hgl_ai_gh::release::load(&bus, repo).await.map_err(lift)?;
        let working = super::repo_gh(&cfg, &settings, repo, GhLaunch::Operator)?;
        let mut plan = hgl_ai_gh::bump::PublicationPlan::default();
        let mut landing = None;
        if let Some((record, _)) = BusReleaseStore::new(&bus)
            .load_version(repo)
            .await
            .map_err(lift)?
        {
            plan = hgl_ai_gh::bump::PublicationPlan::load(
                &working,
                &settings,
                repo,
                &record,
                &mut config,
                revision,
            )
            .await
            .map_err(lift)?;
            landing = record.landed.map(|m| (m, record.tag));
        }
        let providers = release_providers(&cfg, &settings);
        let public = hgl_ai_gh::bump::publication_target(&settings, repo).map_err(lift)?;
        let gh = super::bump::owner_client_for(
            GhCli {
                launch: GhLaunch::Release,
                ..GhCli::default()
            },
            &public,
        )
        .await?;
        let app = publication_client(&settings, repo)?;
        Ok(Self {
            gh,
            app,
            working,
            settings,
            bus,
            config,
            plan,
            landing,
            host: cfg.host.clone(),
            providers,
            public,
        })
    }

    fn release(&self, repo: &str) -> anyhow::Result<&hgl_ai_gh::bump::Release> {
        match self
            .config
            .select(repo, self.plan.name.as_deref())
            .map_err(lift)?
        {
            hgl_ai_gh::release::Entry::Sources(r) => Ok(r),
            _ => anyhow::bail!("{repo}'s release needs explicit version sources"),
        }
    }

    fn port<'a>(
        &'a self,
        release: &'a hgl_ai_gh::bump::Release,
        guard: hgl_ai_gh::guard::Guard<'a>,
    ) -> anyhow::Result<hgl_ai_gh::bump::GhVersionPort<'a, GhCli>> {
        hgl_ai_gh::bump::GhVersionPort::new(
            &self.gh,
            &self.app,
            &self.settings,
            release,
            guard,
            POLL,
            self.public.clone(),
        )
        .map(|port| port.with_working(&self.working))
        .map_err(lift)
    }
}

/// `hgl-ai gh release publish REPO`: FORGE-7's version path. Runs the release back bound to
/// the version commit M, then tags R with the owner's credential, adopts or starts the
/// release workflow on the tag, and verifies the assets and the tap at R (FORGE-17, FORGE-12).
pub(super) async fn publish(ctx: &Ctx, args: PublishArgs) -> anyhow::Result<i32> {
    publish_selected(ctx, args, None).await
}

pub(super) async fn publish_bump(
    ctx: &Ctx,
    repo: String,
    commit: String,
    tag: String,
) -> anyhow::Result<i32> {
    publish_selected(
        ctx,
        PublishArgs {
            repo,
            history: History::Full,
            once: false,
        },
        Some((commit, tag)),
    )
    .await
}

async fn publish_selected(
    ctx: &Ctx,
    args: PublishArgs,
    expected: Option<(String, String)>,
) -> anyhow::Result<i32> {
    let owner = Owner::connect(ctx, &args.repo).await?;
    let providers = &owner.providers;
    let store = BusReleaseStore::new(&owner.bus);
    let alerts = BusAlerts {
        bus: &owner.bus,
        settings: &owner.settings,
    };
    let guard = hgl_ai_gh::guard::Guard::new(Some(&owner.bus), None);
    if let Some(expected) = expected {
        anyhow::ensure!(
            owner.landing.as_ref() == Some(&expected),
            "the recorded bump changed before publication"
        );
    }
    let release = owner.release(&args.repo)?;
    let mut port = owner.port(release, guard)?;
    for (repo, client) in tap_clients(&ctx.load_config()?, &owner.settings, release)? {
        port = port.with_tap(repo, client);
    }
    if let Some((commit, tag)) = &owner.landing {
        port = port.for_bump(
            commit.clone(),
            tag.clone(),
            owner.plan.merge_targets.clone(),
        );
    }
    let known_owners: Vec<&str> = providers.known_owners.iter().map(String::as_str).collect();
    let repo_pins = release_back::repo_pins_from_settings(&owner.settings);
    let holder = format!("release-publish:{}", owner.host);
    loop {
        guard
            .check("a version publication pass")
            .await
            .map_err(lift)?;
        let vopts = VersionOpts {
            repo: &args.repo,
            owner: &owner.settings.owner,
            holder: &holder,
            branch: "main",
            now: Utc::now(),
        };
        let outcome = Box::pin(publish_pass(
            &providers.fork,
            &providers.public,
            &store,
            &port,
            &alerts,
            &vopts,
        ))
        .await
        .map_err(lift)?;
        let (state, detail, code) = match &outcome {
            VersionOutcome::NeedsReleaseBack(why) => {
                let mut opts = PassOpts::from_settings(
                    &owner.settings,
                    PrepareOpts::from_settings(
                        &owner.settings,
                        &args.repo,
                        args.history,
                        Utc::now(),
                        &known_owners,
                        &repo_pins,
                    )
                    .map_err(lift)?,
                    &holder,
                );
                let (m, tag) = owner.landing.as_ref().ok_or_else(|| {
                    anyhow::anyhow!("reload the recorded bump before release-back")
                })?;
                opts.expected = Some((m, tag));
                let pass = Box::pin(release_pass(
                    &providers.fork,
                    &providers.public,
                    &providers.public,
                    &store,
                    &alerts,
                    &opts,
                ))
                .await
                .map_err(lift)?;
                match pass {
                    PassOutcome::Released { .. } => continue,
                    // A failed candidate, a stop or nothing to release ends the command: the
                    // fix lands on the fork, or the owner supersedes the version.
                    other => {
                        let (s, d, c) = describe(&other);
                        let c = match other {
                            PassOutcome::Waiting(_) | PassOutcome::Held(_) => c,
                            _ => EXIT_FAIL,
                        };
                        (s, format!("{why}: {d}"), c)
                    }
                }
            }
            VersionOutcome::Waiting(d) => ("waiting", d.clone(), EXIT_NOT_READY),
            VersionOutcome::Published {
                tag,
                release_commit,
                proof,
            } => {
                let mut d = format!("{tag} at {release_commit}");
                for line in proof.assets.iter().chain(&proof.taps) {
                    d.push('\n');
                    d.push_str(line);
                }
                ("published", d, EXIT_OK)
            }
            VersionOutcome::Stopped(d) => ("stopped", d.clone(), EXIT_FAIL),
            VersionOutcome::Nothing(d) => ("nothing", d.clone(), EXIT_OK),
        };
        if state == "waiting" && !args.once {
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

/// `hgl-ai gh release supersede REPO VERSION`: the owner alone (FORGE-17).
pub(super) async fn supersede(ctx: &Ctx, args: SupersedeArgs) -> anyhow::Result<i32> {
    let owner = Owner::connect(ctx, &args.repo).await?;
    let release = owner.release(&args.repo)?;
    let providers = &owner.providers;
    let store = BusReleaseStore::new(&owner.bus);
    let guard = hgl_ai_gh::guard::Guard::new(Some(&owner.bus), None);
    guard.check("superseding a version").await.map_err(lift)?;
    let port = owner.port(release, guard)?;
    let holder = format!("release-supersede:{}", owner.host);
    let vopts = VersionOpts {
        repo: &args.repo,
        owner: &owner.settings.owner,
        holder: &holder,
        branch: "main",
        now: Utc::now(),
    };
    let rec = Box::pin(version::supersede(
        &providers.fork,
        &store,
        &port,
        &vopts,
        &args.version,
    ))
    .await
    .map_err(lift)?;
    if ctx.json {
        println!("{}", serde_json::to_string(&rec)?);
    } else {
        println!(
            "{} {} superseded: never published, tag {} not made",
            args.repo, rec.next, rec.tag
        );
    }
    Ok(EXIT_OK)
}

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
