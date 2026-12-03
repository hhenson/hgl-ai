//! `hgl-ai forge`: install, provision and upgrade the fleet's internal forge
//! (docs/install-profiles.md, Forge). `doctor` checks it.

use hgl_ai_install::forge::{self, api};
use hgl_ai_install::{self as install, DryRun, Env, RealSystem, System};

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

fn forge_config(sys: &dyn System) -> anyhow::Result<hgl_ai_config::Forge> {
    install::load_config(sys, sys.env())
        .map_err(super::server::lift)?
        .and_then(|c| c.forge)
        .ok_or_else(|| anyhow::anyhow!("no [forge] in {}", sys.env().config_path.display()))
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
            let client = api::Client::new(&f.url).map_err(anyhow::Error::msg)?;
            for line in forge::provision::provision(sys, &f, &client)
                .await
                .map_err(super::server::lift)?
            {
                println!("{line}");
            }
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
                if let Some(f) = cfg.forge.as_mut() {
                    f.version = to;
                }
                install::save_config(sys, sys.env(), &cfg).map_err(super::server::lift)?;
            }
        }
    }
    Ok(EXIT_OK)
}
