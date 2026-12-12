//! `hgl-ai forge`: install, provision and upgrade the fleet's internal forge
//! (docs/install-profiles.md, Forge). `doctor` checks it.

use hgl_ai_install::forge::{self, api};
use hgl_ai_install::{self as install, DryRun, Env, RealSystem, System};

use std::io::Read as _;

use super::{Ctx, EXIT_OK};

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Sub,
}

#[derive(clap::Subcommand)]
enum Sub {
    /// Run the loopback receiver for one configured Forgejo webhook.
    Adaptor {
        #[command(subcommand)]
        cmd: AdaptorCmd,
    },
    /// Install the forge from `[forge]`: its user, a verified binary, `app.ini`, the service.
    /// Run as root on the forge's host.
    Install {
        /// Print what would change; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Make repositories, teams, labels, users, tokens, permissions and `main` protection match `[forge]`.
    /// Run as the forge's service user, on its host.
    Provision {
        /// Look and print what would change; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Place the token the hub issued for this host, after checking it is that user's and has
    /// its row's rights and no others. Run as the bridge's own user on the consuming host.
    Credential {
        #[command(subcommand)]
        cmd: CredentialCmd,
    },
    /// What this context can do with the forge: the credential, a fetch, a port read
    /// (what `doctor` runs in the bridge's context and a turn's).
    #[command(hide = true)]
    Probe,
    /// Upgrade within the LTS line: dump, switch the binary, restart, and go back on failure.
    /// Run as root on the forge's host.
    Upgrade {
        /// The version to install, MAJOR.MINOR.PATCH.
        #[arg(long, value_name = "VERSION")]
        to: String,
        /// Print what would change; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Hourly database dump (and hub store copy if on this host) to the second host (FORGE-15).
    Backup {
        /// Install and enable the hourly systemd backup timer instead of running a dump now.
        #[arg(long)]
        install_timer: bool,
        /// Wait for fresh scheduler ticks for forge-backup using the forge-backup hub credential.
        #[arg(long, conflicts_with_all = ["install_timer", "install_watch", "dry_run"])]
        watch: bool,
        /// Install and enable the systemd service that watches forge-backup ticks.
        #[arg(long, conflicts_with = "install_timer", requires = "credential")]
        install_watch: bool,
        /// Path to a forge-backup hub credential readable by the Forge service user.
        #[arg(long, requires = "install_watch", value_name = "FILE")]
        credential: Option<std::path::PathBuf>,
        /// Print what would change; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Run the FORGE-15 post-restore reconciliation pass for one or all configured repositories.
    Reconcile {
        /// Repository name (default: every repository in `[forge_install]`).
        #[arg(long)]
        repo: Option<String>,
        /// Optional public remote URL (GitHub `main`) for reconciling `public` and the release record.
        #[arg(long)]
        public_remote: Option<String>,
        /// Which host survived a loss (`primary-lost` by default, or `second-host-lost`).
        #[arg(long, value_enum, default_value_t = CliSurvivor::PrimaryLost)]
        survivor: CliSurvivor,
        /// Active release provider for this repository (`forge` or `github`; default: resolved per repository from `[forge]`).
        #[arg(long, value_enum)]
        release_provider: Option<CliReleaseProvider>,
    },
}

#[derive(clap::Subcommand)]
enum AdaptorCmd {
    /// Publish signed Forgejo deliveries under the forge-adaptor hub credential.
    Run {
        /// Name under [forge.webhooks].
        #[arg(long, default_value = "adaptor")]
        webhook: String,
    },
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum CliSurvivor {
    PrimaryLost,
    SecondHostLost,
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum CliReleaseProvider {
    Forge,
    Github,
}

#[derive(clap::Subcommand)]
enum CredentialCmd {
    /// Install the token: `--from FILE`, or `--from -` for standard input.
    Install {
        #[arg(long, value_name = "FILE")]
        from: String,
        /// The attestation `forge provision` wrote beside the token (`<token file>.attest`).
        #[arg(long, value_name = "FILE")]
        attest: String,
    },
}

fn config(sys: &dyn System) -> anyhow::Result<hgl_ai_config::Config> {
    install::load_config(sys, sys.env())
        .map_err(super::server::lift)?
        .ok_or_else(|| anyhow::anyhow!("no configuration in {}", sys.env().config_path.display()))
}

fn forge_config(sys: &dyn System) -> anyhow::Result<hgl_ai_config::ForgeInstall> {
    let cfg = config(sys)?;
    cfg.resolve_forge_install()?
        .ok_or_else(|| anyhow::anyhow!("no [forge_install] in {}", sys.env().config_path.display()))
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let real = RealSystem::new(Env::from_process(ctx.config_path()?)?);
    let dry = DryRun::new(&real);
    match args.cmd {
        Sub::Adaptor {
            cmd: AdaptorCmd::Run { webhook },
        } => run_adaptor(ctx, &webhook).await?,
        Sub::Install { dry_run } => {
            let sys: &dyn System = if dry_run { &dry } else { &real };
            let f = forge_config(sys)?;
            for line in forge::install::install(sys, &f).map_err(super::server::lift)? {
                println!("{line}");
            }
        }
        Sub::Provision { dry_run } => {
            let sys: &dyn System = if dry_run { &dry } else { &real };
            let cfg = config(sys)?;
            let f = cfg.resolve_forge_install()?.ok_or_else(|| {
                anyhow::anyhow!("no [forge_install] in {}", sys.env().config_path.display())
            })?;
            let client = api::Client::for_install(&f).map_err(anyhow::Error::msg)?;
            let lines = match &cfg.forge {
                Some(inventory) => {
                    forge::provision::provision_with_inventory(sys, &f, inventory, &client).await
                }
                None => forge::provision::provision(sys, &f, &client).await,
            };
            for line in lines.map_err(super::server::lift)? {
                println!("{line}");
            }
        }
        Sub::Credential {
            cmd: CredentialCmd::Install { from, attest },
        } => {
            let f = forge_config(&real)?;
            let text = if from == "-" {
                let mut t = String::new();
                std::io::Read::read_to_string(&mut std::io::stdin().take(1024), &mut t)?;
                t
            } else {
                std::fs::read_to_string(&from)?
            };
            let client = api::Client::for_install(&f).map_err(anyhow::Error::msg)?;
            let attestation = std::fs::read_to_string(&attest)?;
            for line in
                forge::credential::install_credential(&real, &f, &client, &text, &attestation)
                    .await
                    .map_err(super::server::lift)?
            {
                println!("{line}");
            }
        }
        Sub::Probe => {
            let f = forge_config(&real)?;
            let client = api::Client::for_install(&f).map_err(anyhow::Error::msg)?;
            print!("{}", forge::probe::run(&real, &f, &client).await);
        }
        Sub::Upgrade { to, dry_run } => {
            let sys: &dyn System = if dry_run { &dry } else { &real };
            let f = forge_config(sys)?;
            for line in forge::install::upgrade(sys, &f, &to).map_err(super::server::lift)? {
                println!("{line}");
            }
            if !dry_run {
                let mut cfg = install::load_config(sys, sys.env())
                    .map_err(super::server::lift)?
                    .ok_or_else(|| anyhow::anyhow!("configuration vanished"))?;
                if let Some(f) = cfg.forge_install.as_mut() {
                    f.version = to;
                }
                install::save_config(sys, sys.env(), &cfg).map_err(super::server::lift)?;
            }
        }
        Sub::Backup {
            install_timer,
            watch,
            install_watch: _,
            credential,
            dry_run,
        } => {
            let sys: &dyn System = if dry_run { &dry } else { &real };
            let cfg = config(sys)?;
            let f = cfg.resolve_forge_install()?.ok_or_else(|| {
                anyhow::anyhow!("no [forge_install] in {}", sys.env().config_path.display())
            })?;
            // The backup service may have a different home from the hub's service user.
            let hub_store = if f.backup.as_ref().is_some_and(|b| b.hub_store_dir.is_some()) {
                None
            } else {
                cfg.server.as_ref().map(|s| sys.env().expand(&s.store_dir))
            };
            let lines = if install_timer {
                forge::backup::install_timer(sys, &f).map_err(super::server::lift)?
            } else if let Some(credential) = credential {
                let credential = std::path::absolute(credential)?;
                forge::backup::install_watch(sys, &f, &credential).map_err(super::server::lift)?
            } else if watch {
                let credential = forge::backup::watch_credential(sys, &cfg.token_file()?)
                    .map_err(super::server::lift)?;
                let bus = hgl_ai_bus::Bus::connect_with(&cfg.hub.url, Some(credential)).await?;
                #[cfg(unix)]
                let mut term =
                    tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
                let shutdown = async move {
                    let sigterm = async {
                        #[cfg(unix)]
                        {
                            term.recv().await;
                        }
                        #[cfg(not(unix))]
                        std::future::pending::<()>().await;
                    };
                    tokio::select! {
                        _ = sigterm => {}
                        _ = tokio::signal::ctrl_c() => {}
                    }
                };
                forge::backup::watch(&bus, sys.env().clone(), f, hub_store, shutdown)
                    .await
                    .map_err(super::server::lift)?;
                return Ok(EXIT_OK);
            } else {
                forge::backup::backup(sys, &f, hub_store.as_deref()).map_err(super::server::lift)?
            };
            for line in lines {
                println!("{line}");
            }
        }
        Sub::Reconcile {
            repo,
            public_remote,
            survivor,
            release_provider,
        } => {
            let cfg = ctx.load_config()?;
            let f = cfg.resolve_forge_install()?.ok_or_else(|| {
                anyhow::anyhow!("no [forge_install] in {}", real.env().config_path.display())
            })?;
            let s = f
                .server
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("no [forge_install.server] on this host"))?;
            let b = f
                .backup
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("no [forge_install.backup] on this host"))?;
            let lander = f
                .lander()
                .ok_or_else(|| anyhow::anyhow!("[forge_install] names no lander user"))?;
            let lander_token = forge::read_token(&real, &forge::token_path(s, lander))
                .map_err(super::server::lift)?;
            let admin_token = forge::admin_token(&real, &f).map_err(super::server::lift)?;
            let client = api::Client::for_install(&f).map_err(anyhow::Error::msg)?;
            let bus = hgl_ai_bus::Bus::connect(&cfg).await?;
            let numbering = forge::reconcile::default_numbering(&real, &f);
            let work_root = std::path::PathBuf::from(&s.data_dir).join("reconcile-work");
            real.mkdir(&work_root)?;
            let repos: Vec<String> = match repo {
                Some(r) => vec![r],
                None => f.repos.clone(),
            };
            let multi_repo = repos.len() > 1;
            let data_dir = std::path::PathBuf::from(&s.data_dir);
            let controller_seat = cfg.controller()?.to_string();
            for r in repos {
                let forge_git_url = f.clone_url(&r);
                let mirror_url = b.mirror_url_for(f.owner(), &r);
                let public_url =
                    resolve_public_remote(public_remote.as_deref(), b, f.owner(), &r, multi_repo)
                        .map_err(anyhow::Error::msg)?;
                let repo_provider =
                    resolve_release_provider(&cfg, release_provider, &r, multi_repo)?;
                let report = forge::reconcile::reconcile_repo(
                    &real,
                    &bus,
                    &client,
                    numbering.as_ref(),
                    &forge::reconcile::ReconcileRepoConfig {
                        repo: &r,
                        owner: f.owner(),
                        main_branch: &f.main_branch,
                        forge_git_url: &forge_git_url,
                        lander_user: lander,
                        lander_token: &lander_token,
                        admin_token: &admin_token,
                        mirror_url: &mirror_url,
                        public_remote_url: public_url.as_deref(),
                        work_root: &work_root,
                        data_dir: Some(&data_dir),
                        survivor: match survivor {
                            CliSurvivor::PrimaryLost => {
                                forge::reconcile::SurvivingHost::PrimaryLost
                            }
                            CliSurvivor::SecondHostLost => {
                                forge::reconcile::SurvivingHost::SecondHostLost
                            }
                        },
                        release_provider: repo_provider,
                        controller_seat: Some(&controller_seat),
                    },
                )
                .await?;
                if ctx.json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!(
                        "reconciled {}: main={} closed_prs={} recovered={} missing={}",
                        report.repo,
                        &report.main_sha[..8],
                        report.closed_landed_prs.len(),
                        report.recovered_prs.len(),
                        report.missing_from_db.len()
                    );
                    for line in &report.controller_lines {
                        println!("  controller: {line}");
                    }
                }
            }
        }
    }
    Ok(EXIT_OK)
}

async fn run_adaptor(ctx: &Ctx, webhook: &str) -> anyhow::Result<()> {
    use hgl_ai_gh::forge::forgejo::adaptor::{ROLE, Receiver};

    let cfg = ctx.load_config()?;
    let credential = hgl_ai_bus::read_credential(&cfg.token_file()?)
        .ok()
        .flatten()
        .filter(|credential| credential.role() == Some(ROLE))
        .ok_or_else(|| {
            anyhow::anyhow!("Forgejo adaptor requires a hub NKey with role forge-adaptor")
        })?;
    let bus = hgl_ai_bus::Bus::connect_with(&cfg.hub.url, Some(credential)).await?;
    let receiver = Receiver::bind(&cfg, webhook, bus).await?;
    tracing::info!(addr = %receiver.local_addr()?, "Forgejo adaptor listening");
    receiver.serve(super::bridge::shutdown_signal()).await?;
    Ok(())
}

fn resolve_release_provider(
    cfg: &hgl_ai_config::Config,
    cli_provider: Option<CliReleaseProvider>,
    repo: &str,
    multi_repo: bool,
) -> anyhow::Result<forge::reconcile::ReleaseProvider> {
    if let Some(cli) = cli_provider {
        if multi_repo {
            anyhow::bail!(
                "`--release-provider` cannot apply a single override across multiple repositories; pass `--repo <name>` or omit it to use each repository's `[forge]` provider"
            );
        }
        return Ok(match cli {
            CliReleaseProvider::Forge => forge::reconcile::ReleaseProvider::Forge,
            CliReleaseProvider::Github => forge::reconcile::ReleaseProvider::GitHub,
        });
    }
    let key = hgl_ai_proto::repo_key(repo);
    let provider = if cfg.github.repos.contains(&key) {
        Some(cfg.resolve_forge_repo(&key)?.provider)
    } else if let Some(forge) = &cfg.forge {
        Some(
            forge
                .resolve_repo(&key)
                .map_err(anyhow::Error::msg)?
                .provider,
        )
    } else {
        None
    };
    // The provider→release-provider mapping is the config enum's own (`is_github`), never a
    // branch on the provider's variants here (FORGE-2, §13 step 2, hgl-ai#948).
    Ok(if provider.is_some_and(|p| p.is_github()) {
        forge::reconcile::ReleaseProvider::GitHub
    } else {
        forge::reconcile::ReleaseProvider::Forge
    })
}

fn resolve_public_remote(
    cli_public: Option<&str>,
    b: &hgl_ai_config::ForgeBackup,
    owner: &str,
    repo: &str,
    multi_repo: bool,
) -> std::result::Result<Option<String>, String> {
    if let Some(cli) = cli_public {
        if cli.contains("{repo}") || cli.contains("{owner}") {
            return Ok(Some(cli.replace("{owner}", owner).replace("{repo}", repo)));
        }
        if multi_repo {
            return Err(
                "`--public-remote` without `{repo}` cannot apply to multiple repositories; pass `--repo <name>` or configure `[forge_install.backup] public_url`".into(),
            );
        }
        return Ok(Some(cli.to_string()));
    }
    Ok(b.public_url_for(owner, repo))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_remote_resolves_per_repo_template_and_rejects_fixed_multi_repo() {
        let b = hgl_ai_config::ForgeBackup {
            mirror_url: "/srv/mirror/{repo}.git".into(),
            public_url: Some("ssh://git@public/{owner}/{repo}.git".into()),
            off_host_dir: "/srv/dumps".into(),
            dump_dir: None,
            hub_store_dir: None,
            max_dump_age_secs: 7200,
        };
        assert_eq!(
            resolve_public_remote(None, &b, "fleet", "one", true).unwrap(),
            Some("ssh://git@public/fleet/one.git".into())
        );
        assert_eq!(
            resolve_public_remote(Some("/srv/pub/{repo}.git"), &b, "fleet", "two", true).unwrap(),
            Some("/srv/pub/two.git".into())
        );
        assert!(resolve_public_remote(Some("/srv/pub/one.git"), &b, "fleet", "one", true).is_err());
        assert_eq!(
            resolve_public_remote(Some("/srv/pub/one.git"), &b, "fleet", "one", false).unwrap(),
            Some("/srv/pub/one.git".into())
        );
    }

    #[test]
    fn release_provider_resolves_per_repo_and_rejects_fixed_multi_repo() {
        let cfg: hgl_ai_config::Config = toml::from_str(
            r#"
host = "test"
[github]
repos = ["alpha", "beta"]
branch_prefix = "codex/"
wrapper = "w"

[forge]
default_profile = "internal"

[forge.profiles.internal]
provider = "forgejo"
owner = "fleet"
web_base = "https://forge.example"
api_base = "https://forge.example/api/v1"
clone_url = "https://forge.example/{owner}/{repo}.git"

[forge.profiles.upstream]
provider = "github"
owner = "hhenson"
web_base = "https://github.com"
api_base = "https://api.github.com"
clone_url = "https://github.com/{owner}/{repo}.git"

[forge.repos.beta]
profile = "upstream"
"#,
        )
        .unwrap();
        assert_eq!(
            resolve_release_provider(&cfg, None, "alpha", true).unwrap(),
            forge::reconcile::ReleaseProvider::Forge
        );
        assert_eq!(
            resolve_release_provider(&cfg, None, "beta", true).unwrap(),
            forge::reconcile::ReleaseProvider::GitHub
        );
        assert!(
            resolve_release_provider(&cfg, Some(CliReleaseProvider::Forge), "alpha", true).is_err()
        );
        assert_eq!(
            resolve_release_provider(&cfg, Some(CliReleaseProvider::Github), "alpha", false)
                .unwrap(),
            forge::reconcile::ReleaseProvider::GitHub
        );
    }
}
