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
    /// Install the forge from `[forge]`: its user, a verified binary, `app.ini`, the service.
    /// Run as root on the forge's host.
    Install {
        /// Print what would change; change nothing.
        #[arg(long)]
        dry_run: bool,
    },
    /// Make the forge's users, tokens, permissions and `main` protection match `[forge]`.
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

fn forge_config(sys: &dyn System) -> anyhow::Result<hgl_ai_config::ForgeInstall> {
    let cfg = install::load_config(sys, sys.env())
        .map_err(super::server::lift)?
        .ok_or_else(|| {
            anyhow::anyhow!("no configuration in {}", sys.env().config_path.display())
        })?;
    cfg.resolve_forge_install()?
        .ok_or_else(|| anyhow::anyhow!("no [forge_install] in {}", sys.env().config_path.display()))
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let real = RealSystem::new(Env::from_process(ctx.config_path()?)?);
    let dry = DryRun::new(&real);
    match args.cmd {
        Sub::Install { dry_run } => {
            let sys: &dyn System = if dry_run { &dry } else { &real };
            let f = forge_config(sys)?;
            for line in forge::install::install(sys, &f).map_err(super::server::lift)? {
                println!("{line}");
            }
        }
        Sub::Provision { dry_run } => {
            let sys: &dyn System = if dry_run { &dry } else { &real };
            let f = forge_config(sys)?;
            let client = api::Client::for_install(&f).map_err(anyhow::Error::msg)?;
            for line in forge::provision::provision(sys, &f, &client)
                .await
                .map_err(super::server::lift)?
            {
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
    }
    Ok(EXIT_OK)
}
