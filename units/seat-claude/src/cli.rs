//! The program: `seat-claude <command> ...`. `run` and `login` write lines before their
//! result and are run here; the rest go through the kit's `command::run`, after the
//! usage check that gives exit 2 (cmd.seat.*.v1: a usage error, no result). `run` has
//! no exit 2: its usage error is a result that cannot start.

use std::io::{self, Read as _, Write as _};

use serde_json::{Value, json};

use crate::claude::{Config, login, run};
use crate::commands::{SeatClaude, usage};

/// A usage error: no result, usage on stderr.
pub const EXIT_USAGE: i32 = 2;

const COMMANDS: &str =
    "seat-claude describe|login|run|usage|export|accepts|import|where|forget|health";

/// One JSON line on stdout, flushed. A reader that went away does not stop the run:
/// the run ends, and its tree is reaped, as if the line were read.
fn line(v: &Value) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{v}");
    let _ = out.flush();
}

fn usage_error(why: &str) -> i32 {
    eprintln!("seat-claude: {why}\nusage: {COMMANDS}");
    EXIT_USAGE
}

fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

pub fn main(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        Some("run") => run_command(&args[1..]),
        Some("login") => login_command(args),
        Some(_) => kit_command(args),
        None => usage_error("no command"),
    }
}

fn run_command(args: &[String]) -> i32 {
    let refuse = |why: String| {
        line(&run::cannot_start(&why));
        1
    };
    // cmd.seat.run.v1 has no usage error: every run writes its result, also one whose
    // arguments are not a run's.
    let a = match run::Args::parse(args) {
        Ok(a) => a,
        Err(run::Usage(why)) => {
            eprintln!("seat-claude: {why}\n{}", run::USAGE);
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
    match io::stdin()
        .lock()
        .take(run::MAX_PROMPT as u64 + 1)
        .read_to_end(&mut prompt)
    {
        Ok(n) if n <= run::MAX_PROMPT => {}
        Ok(_) => return refuse(format!("the prompt is over {} bytes", run::MAX_PROMPT)),
        Err(e) => return refuse(format!("reading the prompt: {e}")),
    }
    match runtime() {
        Ok(rt) => rt.block_on(run::run(&cfg, &ready, &prompt, line)),
        Err(e) => refuse(format!("the runtime: {e}")),
    }
}

fn login_command(args: &[String]) -> i32 {
    // Standard input is the pasted code's: the request is a file.
    let ctx = match hgl_ai_kit::command::parse(args, &mut io::empty()) {
        Ok(c) => c,
        Err(e) => return usage_error(&format!("{e:#}")),
    };
    if let Err(why) = usage(&ctx) {
        return usage_error(&why);
    }
    let req = ctx.request.clone().unwrap_or(Value::Null);
    let (account, by) = match login::request(&req) {
        Ok(r) => r,
        Err(why) => return usage_error(&why),
    };
    let fail = |code: Option<&str>, error: String| {
        let mut v = json!({ "error": error });
        if let Some(c) = code {
            v["code"] = c.into();
        }
        eprintln!("seat-claude: {error}");
        line(&v);
        1
    };
    let cfg = match ctx.host_file().and_then(|h| Config::load(&h)) {
        Ok(c) => c,
        Err(e) => return fail(None, format!("{e:#}")),
    };
    let rt = match runtime() {
        Ok(rt) => rt,
        Err(e) => return fail(None, format!("the runtime: {e}")),
    };
    let pasted = || {
        let mut code = String::new();
        match io::stdin().read_line(&mut code) {
            Ok(n) if n > 0 => Some(code),
            _ => None,
        }
    };
    match rt.block_on(login::login(
        &cfg,
        &account,
        &by,
        login::TIMEOUT,
        line,
        pasted,
    )) {
        Ok(v) => {
            line(&v);
            0
        }
        Err(f) => fail(Some(f.code), f.error),
    }
}

fn kit_command(args: &[String]) -> i32 {
    let from_stdin = args.windows(2).any(|w| w[0] == "--request" && w[1] == "-")
        || args.iter().any(|a| a == "--request=-");
    let mut input = Vec::new();
    if from_stdin {
        let limit = hgl_ai_kit::command::MAX_REQUEST_BYTES as u64;
        if let Err(e) = io::stdin().lock().take(limit + 1).read_to_end(&mut input) {
            return usage_error(&format!("reading standard input: {e}"));
        }
    }
    let ctx = match hgl_ai_kit::command::parse(args, &mut input.as_slice()) {
        Ok(c) => c,
        Err(e) => return usage_error(&format!("{e:#}")),
    };
    if let Err(why) = usage(&ctx) {
        // cmd.seat.usage.v1 has no exit 2: its usage error is a failure with the reason.
        if ctx.args.first().is_some_and(|v| v == "usage") {
            eprintln!("seat-claude: {why}");
            line(&json!({ "error": why }));
            return 1;
        }
        return usage_error(&why);
    }
    hgl_ai_kit::command::run(
        &SeatClaude,
        args,
        &mut input.as_slice(),
        &mut hgl_ai_kit::command::stdout().lock(),
        &mut io::stderr().lock(),
    )
}
