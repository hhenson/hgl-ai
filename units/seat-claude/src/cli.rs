//! The program: `seat-claude <command> ...`, on the reader, the writer and the
//! diagnostics that it is given. `run` and `login` write lines before their result,
//! through [`lines`] (#2483 point 8, until the kit's `Command` can, #2499 and #2500);
//! the rest go through the kit's `command::run`, after the usage check that gives exit 2
//! (cmd.seat.*.v1: a usage error, no result). `run` has no exit 2: its usage error is a
//! result that cannot start.

use std::io::{self, BufRead, Read as _, Write};

use serde_json::{Value, json};

use crate::claude::{Config, login, run};
use crate::commands::{SeatClaude, usage};

/// A usage error: no result, usage on stderr.
pub const EXIT_USAGE: i32 = 2;

const COMMANDS: &str =
    "seat-claude describe|login|run|usage|export|accepts|import|where|forget|health";

/// The writer of a command's lines.
pub type Out<'a> = &'a mut (dyn Write + Send);

/// The reader of a command's input: owned, so that a login reads its pasted code on a
/// thread of its own, and its timeout holds while the person is away.
pub type Input = Box<dyn BufRead + Send>;

/// One JSON line, flushed: every line of `run` and `login`, and their results, go out
/// here. A reader that went away does not stop the run: the run ends, and its tree is
/// reaped, as if the line were read.
fn line(out: &mut (dyn Write + Send), v: &Value) {
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

fn usage_error(err: &mut dyn Write, why: &str) -> i32 {
    let _ = writeln!(err, "seat-claude: {why}\nusage: {COMMANDS}");
    EXIT_USAGE
}

fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

/// The command and where it is: the first argument that is not one of the kit's global
/// options (`--json`, `--host-file FILE`, `--request FILE`), which may come before it,
/// as the kit's `command::parse` takes them.
pub fn verb_of(args: &[String]) -> Option<(usize, &str)> {
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => i += 1,
            "--host-file" | "--request" => i += 2,
            a if a.starts_with("--host-file=") || a.starts_with("--request=") => i += 1,
            a => return Some((i, a)),
        }
    }
    None
}

/// The arguments without the command, the global options kept where they were.
fn without(args: &[String], at: usize) -> Vec<String> {
    let mut rest = args.to_vec();
    rest.remove(at);
    rest
}

/// The program on `input`, `out` and `err`; the exit code back.
pub fn main(args: &[String], input: Input, out: Out, err: &mut dyn Write) -> i32 {
    match verb_of(args) {
        Some((_, "run" | "login")) => lines(args, input, out, err),
        Some(_) => kit_command(args, input, out, err),
        None => usage_error(err, "no command"),
    }
}

/// `run` and `login`: the commands that write lines before their result. `input` is
/// the prompt of a run and the pasted code of a login.
pub fn lines(args: &[String], input: Input, out: Out, err: &mut dyn Write) -> i32 {
    match verb_of(args) {
        Some((at, "run")) => run_command(&without(args, at), input, out, err),
        Some((_, "login")) => login_command(args, input, out, err),
        _ => usage_error(err, "not a command with lines"),
    }
}

fn run_command(args: &[String], input: Input, out: Out, err: &mut dyn Write) -> i32 {
    let mut refuse = |why: String| {
        line(out, &run::cannot_start(&why));
        1
    };
    // cmd.seat.run.v1 has no usage error: every run writes its result, also one whose
    // arguments are not a run's.
    let a = match run::Args::parse(args) {
        Ok(a) => a,
        Err(run::Usage(why)) => {
            let _ = writeln!(err, "seat-claude: {why}\n{}", run::USAGE);
            return refuse(why);
        }
    };
    let host = match &a.host_file {
        Some(p) => p.clone(),
        None => match hgl_ai_kit::settings::default_path() {
            Ok(p) => p,
            Err(e) => return refuse(format!("the host file: {e}")),
        },
    };
    let cfg = match Config::load(&host) {
        Ok(c) => c,
        Err(e) => return refuse(format!("{e:#}")),
    };
    let ready = match run::check(&cfg, &a) {
        Ok(r) => r,
        Err(why) => return refuse(why),
    };
    let mut prompt = Vec::new();
    match input
        .take(run::MAX_PROMPT as u64 + 1)
        .read_to_end(&mut prompt)
    {
        Ok(n) if n <= run::MAX_PROMPT => {}
        Ok(_) => return refuse(format!("the prompt is over {} bytes", run::MAX_PROMPT)),
        Err(e) => return refuse(format!("reading the prompt: {e}")),
    }
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(e) => return refuse(format!("the runtime: {e}")),
    };
    rt.block_on(run::run(&cfg, &ready, &prompt, |v| line(out, v)))
}

fn login_command(args: &[String], input: Input, out: Out, err: &mut dyn Write) -> i32 {
    // Standard input is the pasted code's: the request is a file.
    let ctx = match hgl_ai_kit::command::parse(args, &mut io::empty()) {
        Ok(c) => c,
        Err(e) => return usage_error(err, &format!("{e:#}")),
    };
    if let Err(why) = usage(&ctx) {
        return usage_error(err, &why);
    }
    let req = ctx.request.clone().unwrap_or(Value::Null);
    let (account, by) = match login::request(&req) {
        Ok(r) => r,
        Err(why) => return usage_error(err, &why),
    };
    let fail = |out: Out, err: &mut dyn Write, code: Option<&str>, error: String| {
        let mut v = json!({ "error": error });
        if let Some(c) = code {
            v["code"] = c.into();
        }
        let _ = writeln!(err, "seat-claude: {error}");
        line(out, &v);
        1
    };
    let cfg = match ctx.host_file().and_then(|h| Config::load(&h)) {
        Ok(c) => c,
        Err(e) => return fail(out, err, None, format!("{e:#}")),
    };
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(e) => return fail(out, err, None, format!("the runtime: {e}")),
    };
    // Read off the runtime's thread: the timeout holds while the person is away, and a
    // thread still waiting on its input when the login ends does not keep the process.
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut code = String::new();
        let got = match input.take(1 << 12).read_line(&mut code) {
            Ok(n) if n > 0 => Some(code),
            _ => None,
        };
        let _ = tx.send(got);
    });
    let pasted = async { rx.await.ok().flatten() };
    let mut shown = |v: &Value| line(out, v);
    let signed = rt.block_on(async {
        // The timer is the runtime's: made inside it.
        let give_up = tokio::time::sleep(login::TIMEOUT);
        login::login(&cfg, &account, &by, give_up, &mut shown, pasted).await
    });
    match signed {
        Ok(v) => {
            line(out, &v);
            0
        }
        Err(f) => fail(out, err, f.code, f.error),
    }
}

fn kit_command(args: &[String], stdin: Input, out: Out, err: &mut dyn Write) -> i32 {
    // cmd.seat.usage.v1 has no exit 2: a usage error of `usage` is a failure with the
    // reason, also one the kit's own parse finds.
    let verb = verb_of(args).map(|(_, v)| v);
    let usage_verb = verb == Some("usage");
    let mut refused = |why: &str| {
        if usage_verb {
            let _ = writeln!(err, "seat-claude: {why}");
            line(out, &json!({ "error": why }));
            1
        } else {
            usage_error(err, why)
        }
    };
    let from_stdin = args.windows(2).any(|w| w[0] == "--request" && w[1] == "-")
        || args.iter().any(|a| a == "--request=-");
    let mut input = Vec::new();
    if from_stdin {
        let limit = hgl_ai_kit::command::MAX_REQUEST_BYTES as u64;
        if let Err(e) = stdin.take(limit + 1).read_to_end(&mut input) {
            return refused(&format!("reading standard input: {e}"));
        }
    }
    let ctx = match hgl_ai_kit::command::parse(args, &mut input.as_slice()) {
        Ok(c) => c,
        Err(e) => return refused(&format!("{e:#}")),
    };
    if let Err(why) = usage(&ctx) {
        return refused(&why);
    }
    // The JSON is the contract's, on success and on failure alike: a seat command always
    // writes it (`health` alone keeps the kit's text without `--json`).
    let mut args = args.to_vec();
    if verb != Some("health") && !ctx.json {
        args.push("--json".into());
    }
    hgl_ai_kit::command::run(&SeatClaude, &args, &mut input.as_slice(), out, err)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(args: &[&str], input: &[u8]) -> (i32, Vec<Value>, String) {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = lines(
            &args,
            Box::new(std::io::Cursor::new(input.to_vec())),
            &mut out,
            &mut err,
        );
        let lines = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (code, lines, String::from_utf8(err).unwrap())
    }

    /// Point 8 of #2483: the lines go to the writer given, the input comes from the
    /// reader given, and the program is the host file's (no `claude` is looked for).
    #[test]
    fn the_lines_go_to_the_writer_that_is_given() {
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("host.toml");
        let program = d.path().join("no-claude");
        std::fs::write(
            &host,
            format!(
                "[seat-claude]\nlogins = \"{}\"\nprogram = \"{}\"\n",
                d.path().join("logins").display(),
                program.display()
            ),
        )
        .unwrap();
        let host = host.to_str().unwrap();

        let (code, lines, _) = call(&["run", "--host-file", host, "--model", "m"], b"prompt");
        assert_eq!(code, 1);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["ended"]["kind"], "cannot-start");
        let (code, lines, err) = call(&["run", "--bogus"], b"");
        assert_eq!((code, lines[0]["line"].clone()), (1, json!("result")));
        assert!(err.contains("usage"));

        let req = d.path().join("req.json");
        std::fs::write(&req, r#"{"account": "claude-a", "by": "device"}"#).unwrap();
        let req = req.to_str().unwrap();
        let (code, lines, _) = call(
            &["login", "--request", req, "--json", "--host-file", host],
            b"",
        );
        assert_eq!(code, 1);
        assert_eq!(
            lines,
            [json!({"error": lines[0]["error"], "code": "not-available"})]
        );
        let (code, lines, err) = call(&["login", "--json", "--host-file", host], b"");
        assert_eq!((code, lines.len()), (EXIT_USAGE, 0));
        assert!(err.contains("usage"));
    }

    fn call_main(args: &[&str]) -> (i32, Vec<Value>, String) {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = main(
            &args,
            Box::new(std::io::Cursor::new(Vec::new())),
            &mut out,
            &mut err,
        );
        let lines = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (code, lines, String::from_utf8(err).unwrap())
    }

    /// Review r28 1 and 2: the kit's global options may come before the command, and a
    /// seat command writes its JSON with or without `--json`.
    #[test]
    fn global_options_before_the_command_and_json_without_the_flag() {
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("host.toml");
        std::fs::write(
            &host,
            format!(
                "[seat-claude]\nlogins = \"{}\"\nprogram = \"{}\"\n",
                d.path().join("logins").display(),
                d.path().join("no-claude").display()
            ),
        )
        .unwrap();
        let host = host.to_str().unwrap();
        assert_eq!(
            verb_of(&[
                "--host-file".into(),
                "h".into(),
                "--json".into(),
                "run".into()
            ]),
            Some((3, "run"))
        );
        assert_eq!(
            verb_of(&["--request=r".into(), "where".into()]),
            Some((1, "where"))
        );
        assert_eq!(verb_of(&["--json".into()]), None);

        // run: a result line, never exit 2.
        let (code, lines, _) = call_main(&["--host-file", host, "run", "--model", "m"]);
        assert_eq!(code, 1);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["ended"]["kind"], "cannot-start");
        assert!(
            lines[0]["ended"]["why"]
                .as_str()
                .unwrap()
                .contains("--account")
        );

        // login: the command is found after the options.
        let req = d.path().join("req.json");
        std::fs::write(&req, r#"{"account": "claude-a", "by": "device"}"#).unwrap();
        let req = req.to_str().unwrap();
        let (code, lines, _) =
            call_main(&["--host-file", host, "login", "--request", req, "--json"]);
        assert_eq!(
            (code, lines[0]["code"].clone()),
            (1, json!("not-available"))
        );

        // usage: exit 1 with its reason, never 2; JSON also without --json.
        for args in [
            &["--json", "usage"][..],
            &["--host-file", host, "usage", "--bogus"],
            &["usage", "--host-file"],
        ] {
            let (code, lines, _) = call_main(args);
            assert_eq!(code, 1, "{args:?}");
            assert!(lines[0]["error"].is_string(), "{args:?}: {lines:?}");
        }
        let (code, lines, _) = call_main(&["--host-file", host, "usage", "--account", "claude-a"]);
        assert_eq!((code, lines[0]["code"].clone()), (1, json!("no-login")));
        let wreq = d.path().join("where.json");
        std::fs::write(
            &wreq,
            r#"{"account": "claude-a", "binding": {"seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12}, "number": 1}}"#,
        )
        .unwrap();
        let (code, lines, _) = call_main(&[
            "where",
            "--host-file",
            host,
            "--request",
            wreq.to_str().unwrap(),
        ]);
        assert_eq!((code, lines[0]["code"].clone()), (1, json!("no-login")));
        // A host file that does not read: still the JSON of a failure.
        let bad = d.path().join("bad.toml");
        std::fs::write(&bad, "[seat-claude]\nnope = 1\n").unwrap();
        let (code, lines, _) = call_main(&["describe", "--host-file", bad.to_str().unwrap()]);
        assert_eq!(code, 1);
        assert!(lines[0]["error"].is_string(), "{lines:?}");
    }
}
