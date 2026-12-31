//! What the program does with its arguments. Only `serve`, or no words at all, starts the
//! adaptor: the front passes the caller's whole line on, with its flags before the group.
use crate::{
    adaptor::{Receiver, Settings},
    command::Issues,
    way::Forge,
};
use hgl_ai_kit::{
    UtcClock,
    command::{self, Command, Ctx, Done, Usage},
    hub::{nats::NatsHub, relay::RELAY_ENV},
    settings,
};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

const USAGE: &str = "usage: hgl-ai-forge [--host-file FILE] [serve]
       hgl-ai-forge [--host-file FILE] [--json] <health | forge ... | issues ...>
       hgl-ai-forge receive ...";

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Adaptor,
    Issues,
    Forge,
}

fn route(ctx: &Ctx) -> anyhow::Result<Target> {
    let args: Vec<&str> = ctx.args.iter().map(String::as_str).collect();
    match args.as_slice() {
        [] | ["serve"] if ctx.request.is_none() && !ctx.json => Ok(Target::Adaptor),
        ["issues", ..] | ["help", "issues", ..] => Ok(Target::Issues),
        ["forge", ..] | ["help", "forge", ..] => Ok(Target::Forge),
        _ => Err(Usage(USAGE.into()).into()),
    }
}

/// The words of a command line, without the flags that the kit takes out of it.
fn words(args: &[String]) -> Vec<&str> {
    let mut words = Vec::new();
    let mut rest = args.iter().map(String::as_str);
    while let Some(arg) = rest.next() {
        match arg {
            "--json" => {}
            "--host-file" | "--request" => drop(rest.next()),
            _ if arg.starts_with("--host-file=") || arg.starts_with("--request=") => {}
            _ => words.push(arg),
        }
    }
    words
}

/// Why the client of a Mac does not do this. There only what goes by the relay of a seat's
/// turn works: no credential of the forge or of the hub is read.
fn refusal(args: &[String], turn: bool) -> Option<&'static str> {
    match words(args).as_slice() {
        ["receive", ..] => Some("the forge's hook runs on Linux only"),
        [] | ["serve", ..] => Some("the adaptor runs on Linux only: here is the client of a turn"),
        ["forge", ..] => Some("`hgl-ai forge` runs on Linux only: no turn's relay takes it"),
        ["issues", ..] if !turn => {
            Some("on a Mac `hgl-ai issues` works in a seat's turn only, by its relay")
        }
        _ => None,
    }
}

/// Refuse what the client of a Mac does not do, before the kit reads a request: its file can
/// be missing, and standard input can stay open. Gives the exit code.
fn refused(args: &[String], turn: bool, out: &mut dyn Write, err: &mut dyn Write) -> Option<i32> {
    let why = anyhow::anyhow!(refusal(args, turn)?);
    let mut nothing = std::io::empty();
    let code = command::run_parsed(&Program, args, Err(why), &mut nothing, out, err);
    Some(code)
}

/// The program as this platform has it: on a Mac the client alone.
pub fn main() -> ExitCode {
    if cfg!(target_os = "macos") {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let turn = std::env::var_os(RELAY_ENV).is_some();
        let (mut out, mut err) = (std::io::stdout(), std::io::stderr());
        if let Some(code) = refused(&args, turn, &mut out, &mut err) {
            return ExitCode::from(u8::try_from(code).unwrap_or(1));
        }
    }
    command::main(&Program)
}

pub struct Program;

impl Command for Program {
    fn unit(&self) -> &str {
        "forge"
    }

    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }

    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
        self.run_with_io(ctx, &mut std::io::empty(), &mut std::io::sink())
    }

    fn run_with_io(
        &self,
        ctx: &Ctx,
        stdin: &mut dyn BufRead,
        out: &mut dyn Write,
    ) -> anyhow::Result<Done> {
        match route(ctx)? {
            Target::Issues => Issues.run_with_io(ctx, stdin, out),
            Target::Forge => Forge.run_with_io(ctx, stdin, out),
            Target::Adaptor => {
                let file = ctx.host_file()?;
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()?
                    .block_on(adaptor(file))?;
                Ok(Done::new(serde_json::Value::Null, ""))
            }
        }
    }
}

async fn adaptor(file: PathBuf) -> anyhow::Result<()> {
    let cfg: Settings = settings::load_from(&file, "forge")?;
    let hub = NatsHub::connect(
        &cfg.hub.url,
        &cfg.hub.credential_path()?,
        Arc::new(UtcClock),
    )
    .await?;
    let receiver = Receiver::new(&cfg, Some(file), Arc::new(hub))?;
    receiver.run(asked_to_stop()).await
}

/// Ends once this process gets SIGTERM. A standby then gives back at once what the hub gave
/// it, and an adaptor that works finishes what it runs.
async fn asked_to_stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut term) => {
                term.recv().await;
                return;
            }
            Err(error) => tracing::warn!(%error, "SIGTERM ends the adaptor at once"),
        }
    }
    std::future::pending().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::command::{EXIT_FAIL, EXIT_OK, EXIT_USAGE, parse, run};
    use std::io;

    fn call(args: &[&str], stdin: &str) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&Program, &args, &mut stdin.as_bytes(), &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn global_flags_or_unknown_arguments_do_not_start_the_adaptor() {
        for args in [
            &["--config", "f.toml", "forge", "override"][..],
            &["--config=f.toml", "forge", "override"],
            &["--config", "f.toml", "issues", "find", "foo"],
            &["--config=f.toml", "issues", "find", "foo"],
            &["--config", "f.toml", "help", "issues"],
            &["--unknown"],
            &["--help"],
            &["other"],
            &["--json"],
            &["--host-file", "f.toml", "--json"],
            &["--host-file", "f.toml", "--request", "-"],
        ] {
            let (code, out, err) = call(args, "{}");
            assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{args:?}: {err}");
        }

        let (code, out, err) = call(&["--json", "help", "issues"], "");
        assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{err}");
        assert!(err.contains("issues needs a command"), "{err}");

        let (code, out, err) = call(&["--json", "help", "forge"], "");
        assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{err}");
        assert!(err.contains("forge has one command, override"), "{err}");

        let (code, out, err) = call(&["--host-file", "f.toml", "forge", "override"], "");
        assert_eq!((code, err.as_str()), (EXIT_OK, ""));
        assert_eq!(out, "read\nskip\nunskip\n");

        let (code, out, err) = call(&["--host-file=f.toml", "forge", "override", "--json"], "");
        assert_eq!((code, err.as_str()), (EXIT_OK, ""));
        assert_eq!(out.trim(), r#"["read","skip","unskip"]"#);

        let (code, out, err) = call(&["--host-file", "f.toml", "issues", "find"], "");
        assert_eq!((code, out.as_str()), (EXIT_USAGE, ""), "{err}");
        assert!(err.contains("find needs a word"), "{err}");

        let (code, out, err) = call(&["health"], "");
        assert_eq!((code, err.as_str()), (EXIT_OK, ""));
        assert!(out.starts_with("forge "), "{out}");
    }

    #[test]
    fn the_client_of_a_mac_has_only_what_goes_by_the_relay() {
        let call = |args: &[&str], turn: bool| {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = refused(&args, turn, &mut out, &mut err)?;
            assert_eq!((code, out.len()), (EXIT_FAIL, 0), "{args:?}");
            Some(String::from_utf8(err).unwrap())
        };
        // Refused in a turn too. No request is read: this one is not there.
        for args in [
            &[][..],
            &["serve"],
            &["serve", "--request", "-"],
            &["--host-file", "f.toml", "serve"],
            &["--host-file=f.toml", "--request=no-such-file"],
            &["receive", "state"],
            &["forge", "override"],
            &["--request", "no-such-file", "forge", "override"],
        ] {
            for turn in [false, true] {
                let why = call(args, turn).unwrap();
                assert!(why.contains("on Linux only"), "{args:?}: {why}");
            }
        }
        for args in [&["issues", "find", "x"][..], &["issues", "show", "demo#1"]] {
            assert_eq!(call(args, true), None);
            let why = call(args, false).unwrap();
            assert!(why.contains("in a seat's turn only"), "{why}");
        }
        for args in [&["help", "issues"][..], &["health"], &["other"]] {
            assert_eq!(call(args, false), None, "{args:?}");
        }
    }

    #[test]
    fn only_no_words_or_serve_routes_to_the_adaptor() {
        for args in [
            &[][..],
            &["serve"],
            &["--host-file", "f.toml"],
            &["--host-file", "f.toml", "serve"],
        ] {
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let ctx = parse(&args, &mut io::empty()).unwrap();
            assert_eq!(route(&ctx).unwrap(), Target::Adaptor, "{args:?}");
        }
        let args = ["--host-file", "f.toml", "issues", "find", "foo"].map(String::from);
        let ctx = parse(&args, &mut io::empty()).unwrap();
        assert_eq!(ctx.host_file, Some(PathBuf::from("f.toml")));
        assert_eq!(route(&ctx).unwrap(), Target::Issues);
    }
}
