//! A unit that is a command: `--json`, the exit codes 0, 1, 3 and 10, `health`, a request
//! file in and JSON out. v2's command part (`crates/hgl-ai/src/cmd/mod.rs`: `Ctx`,
//! `NotReady`, `exit_code_for`; `crates/hgl-ai/src/cmd/note.rs`: a body file read as
//! `--body-file` is) and its standard output policy (`crates/output`): a reader that
//! closed it ends the command with success.

use std::io::{self, Read, Write};
use std::path::PathBuf;

use anyhow::{Context as _, bail};
use serde_json::Value;

use crate::hub::HubError;
use crate::settings;
use crate::way::{self, Check};

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAIL: i32 = 1;
pub const EXIT_NOT_READY: i32 = 3;
pub const EXIT_UNREACHABLE: i32 = 10;

/// The most a request file may hold: v2's `MAX_NOTE_BYTES`.
pub const MAX_REQUEST_BYTES: usize = 1 << 20;

/// A gate that is not satisfied; maps to exit status 3.
#[derive(Debug, thiserror::Error)]
#[error("not ready: {0}")]
pub struct NotReady(pub String);

pub fn exit_code_for(e: &anyhow::Error) -> i32 {
    if let Some(w) = e.downcast_ref::<WithValue>() {
        return exit_code_for(&w.error);
    }
    if e.downcast_ref::<NotReady>().is_some() {
        return EXIT_NOT_READY;
    }
    if let Some(HubError::Unreachable { .. }) = e.downcast_ref::<HubError>() {
        return EXIT_UNREACHABLE;
    }
    EXIT_FAIL
}

/// Global options every command sees.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Ctx {
    pub host_file: Option<PathBuf>,
    pub json: bool,
    /// The rest of the arguments, in order.
    pub args: Vec<String>,
    /// The request file's JSON (`--request FILE`, `-` for standard input).
    pub request: Option<Value>,
}

impl Ctx {
    pub fn host_file(&self) -> anyhow::Result<PathBuf> {
        match &self.host_file {
            Some(p) => Ok(p.clone()),
            None => Ok(settings::default_path()?),
        }
    }
}

/// What a run printed: the JSON, and the text a person reads without `--json`.
#[derive(Debug, Clone, PartialEq)]
pub struct Done {
    pub value: Value,
    pub text: String,
}

impl Done {
    pub fn new(value: Value, text: impl Into<String>) -> Self {
        Self {
            value,
            text: text.into(),
        }
    }
}

/// A command that did not finish with JSON to print: a gate's findings, a failed health.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct WithValue {
    pub error: anyhow::Error,
    pub value: Value,
    /// What a person reads without `--json`, such as the checks of a failed health.
    pub text: String,
}

impl WithValue {
    pub fn new(error: impl Into<anyhow::Error>, value: Value) -> Self {
        Self {
            error: error.into(),
            value,
            text: String::new(),
        }
    }

    pub fn text(mut self, text: impl Into<String>) -> Self {
        self.text = text.into();
        self
    }
}

/// A unit's command.
pub trait Command {
    fn unit(&self) -> &str;
    fn version(&self) -> &str;
    /// The checks of `<command> health`.
    fn checks(&self, _ctx: &Ctx) -> Vec<Check> {
        Vec::new()
    }
    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done>;
}

/// Read up to `limit` bytes of UTF-8: v2's `read_bounded`.
pub fn read_bounded(r: impl Read, what: &str, limit: usize) -> anyhow::Result<String> {
    let mut buf = Vec::new();
    r.take(limit as u64 + 1)
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {what}"))?;
    if buf.len() > limit {
        bail!("{what} is over the {limit} byte limit");
    }
    String::from_utf8(buf).with_context(|| format!("{what} is not UTF-8"))
}

/// Parse the arguments after the program's name: `--json`, `--host-file FILE` and
/// `--request FILE` taken out, the rest in order.
pub fn parse(args: &[String], stdin: &mut dyn Read) -> anyhow::Result<Ctx> {
    let mut ctx = Ctx::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_owned())),
            _ => (a.as_str(), None),
        };
        let mut value = |name: &str| match inline.clone() {
            Some(v) => Ok(v),
            None => it
                .next()
                .cloned()
                .with_context(|| format!("{name} needs a file")),
        };
        match flag {
            "--json" if inline.is_none() => ctx.json = true,
            "--host-file" => ctx.host_file = Some(value("--host-file")?.into()),
            "--request" => {
                let file = value("--request")?;
                let text = match file.as_str() {
                    "-" => read_bounded(&mut *stdin, "standard input", MAX_REQUEST_BYTES)?,
                    f => {
                        let r = std::fs::File::open(f).with_context(|| format!("opening {f}"))?;
                        read_bounded(r, f, MAX_REQUEST_BYTES)?
                    }
                };
                let json =
                    serde_json::from_str(&text).with_context(|| format!("the request {file}"))?;
                ctx.request = Some(json);
            }
            _ => ctx.args.push(a.clone()),
        }
    }
    Ok(ctx)
}

/// Run one command and print its result; returns the exit code.
pub fn run(
    cmd: &dyn Command,
    args: &[String],
    stdin: &mut dyn Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let json = args.iter().any(|a| a == "--json");
    let result = parse(args, stdin).and_then(|ctx| match ctx.args.first().map(String::as_str) {
        Some("health") => health(cmd, &ctx),
        _ => cmd.run(&ctx),
    });
    let (code, value, text) = match result {
        Ok(done) => (EXIT_OK, done.value, done.text),
        Err(e) => {
            let code = exit_code_for(&e);
            let (mut value, text) = match e.downcast_ref::<WithValue>() {
                Some(w) => (w.value.clone(), w.text.clone()),
                None => (serde_json::json!({}), String::new()),
            };
            if let Value::Object(map) = &mut value {
                map.entry("error")
                    .or_insert_with(|| format!("{e:#}").into());
            }
            drop(writeln!(err, "{}: {e:#}", cmd.unit()));
            (code, value, text)
        }
    };
    let printed = if json {
        writeln!(out, "{value}")
    } else if text.is_empty() {
        Ok(())
    } else {
        writeln!(out, "{}", text.trim_end())
    };
    match printed {
        // A reader that closed standard output: the command still did its work.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => EXIT_OK,
        Err(_) => EXIT_FAIL,
        Ok(()) => code,
    }
}

fn health(cmd: &dyn Command, ctx: &Ctx) -> anyhow::Result<Done> {
    let checks = cmd.checks(ctx);
    let value = way::health(cmd.unit(), cmd.version(), &checks);
    let lines: Vec<String> = checks.iter().map(Check::line).collect();
    let text = format!("{} {}\n{}", cmd.unit(), cmd.version(), lines.join("\n"));
    if way::any_fail(&checks) {
        return Err(WithValue::new(anyhow::anyhow!("a check failed"), value)
            .text(text)
            .into());
    }
    Ok(Done::new(value, text))
}

/// The program's `main`: the log set-up, the process's arguments, standard input and
/// output.
pub fn main(cmd: &dyn Command) -> std::process::ExitCode {
    crate::log::init("warn");
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = run(
        cmd,
        &args,
        &mut io::stdin().lock(),
        &mut stdout().lock(),
        &mut io::stderr().lock(),
    );
    std::process::ExitCode::from(u8::try_from(code).unwrap_or(1))
}

#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        $crate::command::print_result(write!($crate::command::stdout(), $($arg)*));
    }};
}

#[macro_export]
macro_rules! println {
    () => {{
        use std::io::Write as _;
        $crate::command::print_result(writeln!($crate::command::stdout()));
    }};
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        $crate::command::print_result(writeln!($crate::command::stdout(), $($arg)*));
    }};
}

/// Standard output, which exits the process with success when its reader has closed it.
pub struct Stdout(io::Stdout);

impl Stdout {
    pub fn lock(&self) -> StdoutLock {
        StdoutLock(self.0.lock())
    }
}

impl Write for Stdout {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        stdout_result(self.0.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        stdout_result(self.0.flush())
    }
}

pub struct StdoutLock(io::StdoutLock<'static>);

impl Write for StdoutLock {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        stdout_result(self.0.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        stdout_result(self.0.flush())
    }
}

pub fn stdout() -> Stdout {
    Stdout(io::stdout())
}

/// Stdout without the quiet-exit adapter, for callers that must clean up before exiting.
pub fn raw_stdout() -> io::Stdout {
    io::stdout()
}

fn stdout_result<T>(result: io::Result<T>) -> io::Result<T> {
    match result {
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => std::process::exit(0),
        result => result,
    }
}

#[doc(hidden)]
pub fn print_result(result: io::Result<()>) {
    result.unwrap_or_else(|e| panic!("failed printing to stdout: {e}"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Echo;

    impl Command for Echo {
        fn unit(&self) -> &str {
            "echo"
        }
        fn version(&self) -> &str {
            "v1"
        }
        fn checks(&self, ctx: &Ctx) -> Vec<Check> {
            match ctx.args.get(1).map(String::as_str) {
                Some("broken") => vec![Check::fail("store", "gone", "make it")],
                _ => vec![Check::ok("store", "here")],
            }
        }
        fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
            match ctx.args.first().map(String::as_str) {
                Some("say") => Ok(Done::new(json!({ "said": ctx.request.clone() }), "said it")),
                Some("gate") => Err(WithValue::new(
                    NotReady("not met".into()),
                    json!({ "missing": ["linux"] }),
                )
                .into()),
                Some("hub") => Err(HubError::Unreachable {
                    url: "nats://hub".into(),
                    reason: "no route".into(),
                }
                .into()),
                _ => bail!("no such verb"),
            }
        }
    }

    fn call(args: &[&str], stdin: &str) -> (i32, String, String) {
        let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&Echo, &args, &mut stdin.as_bytes(), &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn a_request_in_and_json_out() {
        let (code, out, _) = call(&["say", "--json", "--request", "-"], r#"{"n":1}"#);
        assert_eq!(code, 0);
        assert_eq!(out.trim(), r#"{"said":{"n":1}}"#);
        assert_eq!(call(&["say"], "").1, "said it\n");
        let big = "x".repeat(MAX_REQUEST_BYTES + 1);
        let (code, _, err) = call(&["say", "--request=-"], &big);
        assert_eq!(code, 1);
        assert!(err.contains("over the"), "{err}");
    }

    /// With v2's `bus_cli::unreachable_hub_is_status_10`, at the mapping: the hub's half
    /// is hgl-ai#2384's.
    #[test]
    fn the_exit_codes() {
        let (code, out, err) = call(&["gate", "--json"], "");
        assert_eq!(code, EXIT_NOT_READY);
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            json!({ "missing": ["linux"], "error": "not ready: not met" })
        );
        assert_eq!(err, "echo: not ready: not met\n");
        let (code, _, err) = call(&["hub"], "");
        assert_eq!(code, EXIT_UNREACHABLE);
        assert!(err.contains("hub unreachable"), "{err}");
        assert_eq!(call(&["nothing"], "").0, EXIT_FAIL);
        assert_eq!(call(&["say", "--request", "-"], "not json").0, EXIT_FAIL);
    }

    #[test]
    fn health() {
        let (code, out, _) = call(&["health", "--json"], "");
        assert_eq!(code, 0);
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            json!({ "unit": "echo", "version": "v1",
                "checks": [{ "name": "store", "level": "ok", "detail": "here" }] })
        );
        assert_eq!(call(&["health"], "").1, "echo v1\nok   store: here\n");
        // Without `--json`, a failed health still shows which check failed and its fix.
        let (code, out, err) = call(&["health", "broken"], "");
        assert_eq!(code, EXIT_FAIL);
        assert_eq!(out, "echo v1\nFAIL store: gone; fix: make it\n");
        assert_eq!(err, "echo: a check failed\n");
        let (code, out, _) = call(&["health", "broken", "--json"], "");
        assert_eq!(code, EXIT_FAIL);
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap()["checks"][0]["level"],
            "fail"
        );
    }

    /// v2's `bounded_reads`: at the limit, over it, and not UTF-8.
    #[test]
    fn bounded_reads() {
        let exact = "x".repeat(8);
        assert_eq!(read_bounded(exact.as_bytes(), "f", 8).unwrap(), exact);
        assert_eq!(read_bounded(&b"abc"[..], "f", 8).unwrap(), "abc");
        let over = read_bounded("x".repeat(9).as_bytes(), "f", 8).unwrap_err();
        assert!(over.to_string().contains("over the 8 byte limit"), "{over}");
        let bad = read_bounded(&[0xff, 0xfe][..], "f", 8).unwrap_err();
        assert!(bad.to_string().contains("not UTF-8"), "{bad}");
    }

    #[test]
    fn the_host_file_is_an_option() {
        let args = ["--host-file", "h.toml", "x"].map(String::from);
        let ctx = parse(&args, &mut io::empty()).unwrap();
        assert_eq!(ctx.host_file().unwrap(), PathBuf::from("h.toml"));
        assert_eq!(ctx.args, ["x"]);
    }
}
