use hgl_ai_forge::adaptor::{Receiver, Settings};
use hgl_ai_forge::command::Issues;
use hgl_ai_forge::way::Forge;
use hgl_ai_kit::{
    UtcClock,
    command::{Command, Ctx, Done, Usage},
    hub::nats::NatsHub,
    settings,
};
use std::io::{BufRead, Write};
use std::path::PathBuf;
use std::process::{ExitCode, Termination as _};
use std::sync::Arc;

const USAGE: &str = "usage: hgl-ai-forge [serve | health | receive ... | forge ... | issues ...]";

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

struct Program;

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

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    // Git runs this program as a hook of the forge's repositories. It has a
    // hub identity of its own and no API token there.
    if let Some((first, rest)) = args.split_first()
        && first == "receive"
    {
        return hgl_ai_forge::receiver::run(rest).report();
    }
    hgl_ai_kit::command::main(&Program)
}

async fn adaptor(file: PathBuf) -> anyhow::Result<()> {
    let cfg: Settings = settings::load_from(&file, "forge")?;
    let hub = NatsHub::connect(
        &cfg.hub.url,
        &cfg.hub.credential_path()?,
        Arc::new(UtcClock),
    )
    .await?;
    let receiver = Receiver::bind(&cfg, Some(file), Arc::new(hub)).await?;
    receiver.run().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::command::{EXIT_OK, EXIT_USAGE, parse, run};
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
