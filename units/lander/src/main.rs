//! The landing service (`serve`), and the land pending and override commands.
use anyhow::{Result, bail, ensure};
use hgl_ai_kit::{UtcClock, command, hub, hub::nats::NatsHub, settings};
use hgl_ai_lander::{
    overrides,
    queue::{PendingLandAsk, read_pending},
    service::{Hosts, Lander},
    settings::{Figures, Live, seconds},
};
use std::sync::Arc;

#[derive(serde::Deserialize)]
struct Settings {
    hub: settings::HubSettings,
    figures: Option<toml::Value>,
}

struct Land;

impl command::Command for Land {
    fn unit(&self) -> &str {
        "lander"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn run(&self, ctx: &command::Ctx) -> Result<command::Done> {
        // The front passes its group word on. `land` alone never starts the service.
        let (front, args) = match ctx.args.as_slice() {
            [group, args @ ..] if group == "land" => (true, args),
            args => (false, args),
        };
        let serve = args == ["serve"] || (args.is_empty() && !front && ctx.request.is_none());
        let (repo, request) = match args {
            _ if serve => (None, None),
            [cmd, args @ ..] if cmd == "override" => {
                if args.is_empty() && ctx.request.is_none() {
                    return Ok(command::Done::new(
                        serde_json::json!(overrides::WAYS),
                        overrides::WAYS.join("\n"),
                    ));
                }
                (None, Some(overrides::draft(args, ctx.request.as_ref())?))
            }
            [cmd, args @ ..] if cmd == "pending" => {
                ensure!(ctx.request.is_none(), "pending takes no request");
                let repo = match args {
                    [] => None,
                    [repo] if !repo.starts_with('-') && hub::is_repo(repo) => Some(repo.as_str()),
                    _ => bail!("expected land pending [REPO]"),
                };
                (repo, None)
            }
            _ => bail!("expected land pending, override or serve"),
        };
        let cfg: Settings = settings::load_from(&ctx.host_file()?, self.unit())?;
        let (figures, bad) = Figures::of_command(cfg.figures);
        if let Some(why) = bad.filter(|_| !serve) {
            tracing::warn!(%why, "invalid figures, the defaults are in force for this command");
        }
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(async {
                let hub = NatsHub::connect(
                    &cfg.hub.url,
                    &cfg.hub.credential_path()?,
                    Arc::new(UtcClock),
                )
                .await?;
                if serve {
                    let live = Live::open(&ctx.host_file()?)?;
                    let lander = Lander::open(Arc::new(hub), Box::new(Hosts), live).await?;
                    lander.run(self.version()).await?;
                    return Ok(command::Done::new(serde_json::Value::Null, ""));
                }
                if let Some(draft) = request {
                    let wait = seconds(figures.override_request_seconds);
                    return overrides::send(&hub, draft, wait).await;
                }
                let asks = read_pending(&hub, repo, figures.overdue_seconds).await?;
                let text = if asks.is_empty() {
                    "No open Land asks.".into()
                } else {
                    asks.iter()
                        .map(PendingLandAsk::line)
                        .collect::<Vec<_>>()
                        .join("\n")
                };
                Ok(command::Done::new(serde_json::to_value(asks)?, text))
            })
    }
}

/// The kit's request errors name the supplied file. Keep only the kind of
/// failure; flag usage errors name no operator text and keep their class.
fn bounded(e: anyhow::Error) -> anyhow::Error {
    if e.downcast_ref::<command::Usage>().is_some() {
        return e;
    }
    if e.chain().any(|c| c.is::<serde_json::Error>()) {
        return anyhow::anyhow!("the request file is not valid JSON");
    }
    match e.chain().find_map(|c| c.downcast_ref::<std::io::Error>()) {
        Some(io) => anyhow::anyhow!("cannot read the request file ({})", io.kind()),
        None => anyhow::anyhow!("cannot read the request file"),
    }
}

fn run(
    args: &[String],
    parsed: Result<command::Ctx>,
    stdin: &mut dyn std::io::Read,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    command::run_parsed(&Land, args, parsed.map_err(bounded), stdin, out, err)
}

fn main() -> std::process::ExitCode {
    hgl_ai_kit::log::init("warn");
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut stdin = std::io::stdin().lock();
    let parsed = command::parse_process(&args, &mut stdin);
    // As the kit's `main`, with no lock on an output: `serve` logs from other threads (hgl-ai#3740).
    let code = run(
        &args,
        parsed,
        &mut stdin,
        &mut command::stdout(),
        &mut std::io::stderr(),
    );
    std::process::ExitCode::from(u8::try_from(code).unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_group_word_of_the_front_changes_no_answer() {
        let answer = |args: &[&str]| {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let parsed = command::parse(&args, &mut std::io::empty());
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run(&args, parsed, &mut std::io::empty(), &mut out, &mut err);
            let text = |b| String::from_utf8(b).unwrap();
            (code, text(out), text(err))
        };
        let ways = format!("{}\n", overrides::WAYS.join("\n"));
        assert_eq!(answer(&["land", "override"]), (0, ways, String::new()));
        let none = "/nonexistent/host.toml";
        for args in [
            &["override"][..],
            &["override", "drop"],
            &["override", "merge", "demo#34", "short", "--reason", "test"],
            &["pending", "--all"],
            &["pending", "demo", "--host-file", none],
            &["serve", "--host-file", none],
            &["other"],
        ] {
            let front = [&["land"], args].concat();
            assert_eq!(answer(&front), answer(args), "{args:?}");
        }
        // The service starts on no words at all, not on the group word alone.
        for args in [&["land"][..], &["land", "land", "pending"]] {
            let (code, out, err) = answer(args);
            assert_eq!((code, out.as_str()), (1, ""), "{args:?}");
            assert_eq!(err, "lander: expected land pending, override or serve\n");
        }
    }

    #[test]
    fn request_errors_omit_the_supplied_name() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let bad = dir.path().join("bad.json");
        std::fs::write(&bad, "{")?;
        let missing = dir.path().join("token=example\nseen");
        for (file, why) in [
            (
                missing.to_str().unwrap(),
                "cannot read the request file (entity not found)",
            ),
            (bad.to_str().unwrap(), "the request file is not valid JSON"),
        ] {
            let args: Vec<String> = ["--json", "override", "--request", file]
                .map(String::from)
                .into();
            let parsed = command::parse(&args, &mut std::io::empty());
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run(&args, parsed, &mut std::io::empty(), &mut out, &mut err);
            assert_eq!(code, 1);
            let value: serde_json::Value = serde_json::from_slice(&out)?;
            assert_eq!(value, serde_json::json!({"error": why}));
            assert_eq!(String::from_utf8(err)?, format!("lander: {why}\n"));
        }
        Ok(())
    }
}
