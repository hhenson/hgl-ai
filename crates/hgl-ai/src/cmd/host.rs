use super::{Ctx, EXIT_OK, server};
use hgl_ai_install::host;

#[derive(clap::Args)]
pub struct Args {
    #[command(subcommand)]
    cmd: Command,
}

#[derive(clap::Subcommand)]
enum Command {
    /// Serve signed orders for this host.
    Run,
    /// Deploy landed main on scheduler ticks in the dedicated hub account.
    Deploy,
    /// Verify supervised deployment status through sudo without starting the daemon.
    VerifyDeploy,
    /// Connect with this host's credential and exit without taking orders.
    Probe,
}

pub async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let connection = || -> anyhow::Result<_> {
        let cfg = ctx.load_config()?;
        let cred = hgl_ai_bus::read_credential(&cfg.token_file()?)?;
        Ok((cfg, cred))
    };
    match args.cmd {
        Command::VerifyDeploy => {
            host::deploy::verify_helper(&server::real_system(ctx)?).map_err(server::lift)?;
            Ok(EXIT_OK)
        }
        Command::Deploy => {
            let (cfg, cred) = connection()?;
            Box::pin(host::deploy::run(&cfg, cred, &server::real_system(ctx)?))
                .await
                .map_err(server::lift)
        }
        Command::Probe => {
            let (cfg, cred) = connection()?;
            host::probe(&cfg, cred).await.map_err(server::lift)?;
            Ok(EXIT_OK)
        }
        Command::Run => {
            let (cfg, cred) = connection()?;
            host::run(&cfg, cred, &server::real_system(ctx)?)
                .await
                .map_err(server::lift)
        }
    }
}
