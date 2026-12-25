use anyhow::{Context, Result};
use futures::FutureExt as _;
use hgl_ai_deploy::{Boot, Deploy, Options, command, health, serve, status, upgrade};
use hgl_ai_kit::{
    Check, UtcClock,
    clock::utc_stamp,
    hub::{cred::Credential, nats::NatsHub},
    way::boot_id,
};
use std::sync::Arc;
use tokio::signal::unix::{SignalKind, signal};

use hgl_ai_kit::command::{self as cli, Command, Ctx, Done};

struct Cli;
impl Command for Cli {
    fn unit(&self) -> &str {
        "deploy"
    }
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }
    fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        health::checks(ctx)
    }
    fn run(&self, ctx: &Ctx) -> Result<Done> {
        if let Some(done) = health::try_run(self, ctx) {
            return done;
        }
        if status::is_status_args(&ctx.args) {
            status::parse_args(&ctx.args[2..])?;
        }
        let options = Options::load(&ctx.host_file()?)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        runtime.block_on(run(options, &ctx.args))
    }
}

fn main() -> std::process::ExitCode {
    // Before another program can have its name.
    let _ = upgrade::own_program();
    cli::main(&Cli)
}

async fn run(options: Options, args: &[String]) -> Result<Done> {
    let hub =
        Arc::new(NatsHub::connect(&options.hub, &options.credential, Arc::new(UtcClock)).await?);
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["serve"] => {
            let signer =
                Credential::read(options.signer.as_deref().context("missing signer")?)?.keypair();
            let boot = hgl_ai_kit::way::boot().context("cannot read boot")?;
            let deploy = Deploy::new(options, signer)?;
            let live = deploy.live();
            let mut running = deploy.start(hub, boot, boot_id().as_deref()).await?;
            // From here on the signal no longer ends the process by itself.
            let mut term = signal(SignalKind::terminate())?;
            let mut watch = upgrade::watch_binary(live);
            let asked = tokio::select! {
                biased;
                _ = term.recv() => {
                    running.stop_in_time().await?;
                    true
                }
                _ = upgrade::fired(&mut watch) => {
                    running.stop().await?;
                    // The service manager can ask while the last message is finished.
                    term.recv().now_or_never().is_some()
                }
                _ = running.wait(|_| false) => {
                    running.join().await?;
                    false
                }
            };
            if asked {
                let value = serde_json::json!({"stopped": true});
                return status::format_done(args, value);
            }
            std::process::exit(upgrade::EXIT_RESTART);
        }
        ["agent"] => {
            let boot = hgl_ai_kit::way::boot().context("cannot read boot")?;
            let boot = Boot {
                at: utc_stamp(boot),
                id: boot_id(),
            };
            serve(hub, &options, &boot).await?;
            std::process::exit(upgrade::EXIT_RESTART);
        }
        ["deploy", "status", flags @ ..] => {
            let filter = status::StatusFilter::parse(flags)?;
            status::query_done(hub.as_ref(), &filter).await
        }
        ["deploy", "recover", id, "--reason", reason] => {
            let value = options.recover(hub.as_ref(), id, reason).await?;
            status::format_done(args, value)
        }
        _ => {
            let value = command(hub.as_ref(), args).await?;
            status::format_done(args, value)
        }
    }
}
