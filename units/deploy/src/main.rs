use anyhow::{Context, Result};
use futures::FutureExt as _;
use hgl_ai_deploy::{
    Boot, Deploy, Options, command, health, override_ways, serve, status, upgrade,
};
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
        let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
        let rest = args.strip_prefix(&["deploy"]).unwrap_or(&args);
        if ctx.request.is_some() && matches!(rest, ["override", ..]) {
            return Err(cli::Usage("override takes no --request".into()).into());
        }
        if let Some(done) = override_ways(&ctx.args) {
            return Ok(done);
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
    let args: Vec<String> = std::env::args().skip(1).collect();
    if health::usage_error(&args).is_some() {
        let mut stdin = std::io::stdin().lock();
        let code = health::run_args(
            &Cli,
            &args,
            cli::parse_process,
            &mut stdin,
            &mut cli::stdout(),
            &mut std::io::stderr(),
        );
        return std::process::ExitCode::from(u8::try_from(code).unwrap_or(1));
    }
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
                    let mut asked = false;
                    // The service manager can ask while the last message is finished:
                    // from then on that message has `[kit] stop_for`.
                    let signal = async {
                        tracing::info!("stopping for the replaced binary, with no limit until SIGTERM");
                        term.recv().await;
                        asked = true;
                    };
                    running.stop_in_time_on(signal).await?;
                    asked || term.recv().now_or_never().is_some()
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

#[cfg(test)]
mod tests {
    use super::*;

    fn call(args: &[&str], stdin: &str) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = cli::run(&Cli, &args, &mut stdin.as_bytes(), &mut out, &mut err);
        let out = String::from_utf8(out).unwrap();
        let err = String::from_utf8(err).unwrap();
        (code, out, err)
    }

    #[test]
    fn deploy_override_runs_offline_without_host_file_or_hub() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.toml");
        let host = missing.to_str().unwrap();

        let (code, plain, err) = call(&["--host-file", host, "deploy", "override"], "");
        assert_eq!(code, cli::EXIT_OK);
        assert!(err.is_empty(), "{err}");
        for way in ["roll", "end", "skip", "unskip"] {
            assert!(plain.contains(way), "{plain}");
        }

        let (code, bare, err) = call(&["--host-file", host, "override"], "");
        assert_eq!(code, cli::EXIT_OK);
        assert!(err.is_empty(), "{err}");
        assert_eq!(bare, plain);

        let expected = serde_json::json!(["roll", "end", "skip", "unskip"]);
        let json_cases: [&[&str]; 2] = [
            &["--host-file", host, "deploy", "override", "--json"],
            &["--host-file", host, "override", "--json"],
        ];
        for args in json_cases {
            let (code, out, err) = call(args, "");
            assert_eq!(code, cli::EXIT_OK);
            assert!(err.is_empty(), "{err}");
            let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert_eq!(parsed, expected);
        }

        let want = "override takes no --request";
        for line in [
            "deploy override --request -",
            "override --request -",
            "deploy override skip msg-1 --reason stuck --request -",
            "deploy override unskip msg-1 --reason retry --request -",
            "override skip msg-1 --reason stuck --request -",
            "override unskip msg-1 --reason retry --request -",
        ] {
            let args: Vec<&str> = line.split(' ').collect();
            let (code, out, err) = call(&args, "{}");
            assert_eq!(code, cli::EXIT_USAGE, "{line}");
            assert!(out.is_empty(), "{line}: {out}");
            assert!(err.contains(want), "{line}: {err}");
        }
    }
}
