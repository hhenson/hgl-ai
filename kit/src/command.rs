//! A unit that is a command: `--json`, the exit codes 0, 1, 2, 3 and 10, `health`, a request
//! file in and JSON out. v2's command part (`crates/hgl-ai/src/cmd/mod.rs`: `Ctx`,
//! `NotReady`, `exit_code_for`; `crates/hgl-ai/src/cmd/note.rs`: a body file read as
//! `--body-file` is) and its standard output policy (`crates/output`). A closed
//! reader ends the pipeline quietly. A raw writer preserves a command's failure.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::io::{self, BufRead, Read, Write};
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, bail};
use serde_json::Value;

use crate::clock::UtcClock;
use crate::hub::nats::NatsHub;
use crate::hub::relay::RelayHub;
use crate::hub::{Hub, HubError};
use crate::settings::{self, HubSettings};
use crate::way::{self, Check};

mod handled;

pub const EXIT_OK: i32 = 0;
pub const EXIT_FAIL: i32 = 1;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_NOT_READY: i32 = 3;
pub const EXIT_UNREACHABLE: i32 = 10;

/// The most a request file may hold: v2's `MAX_NOTE_BYTES`.
pub const MAX_REQUEST_BYTES: usize = 1 << 20;

/// A gate that is not satisfied; maps to exit status 3.
#[derive(Debug, thiserror::Error)]
#[error("not ready: {0}")]
pub struct NotReady(pub String);

/// Return before writing any lines. As in v2's Cli::try_parse, only stderr gets the usage.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Usage(pub String);

pub fn exit_code_for(e: &anyhow::Error) -> i32 {
    if let Some(w) = e.downcast_ref::<WithValue>() {
        // A caller that supplied a result has mapped a usage error to a failure.
        return match exit_code_for(&w.error) {
            EXIT_USAGE => EXIT_FAIL,
            code => code,
        };
    }
    if e.is::<Usage>() {
        return EXIT_USAGE;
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
#[derive(Clone, Default, PartialEq)]
pub struct Ctx {
    pub host_file: Option<PathBuf>,
    pub json: bool,
    /// The rest of the arguments, in order.
    pub args: Vec<String>,
    /// The request file's JSON (`--request FILE`, `-` for standard input).
    pub request: Option<Value>,
    /// The caller's environment, as in v2's seats::adapter::command_with_env.
    /// Give a child this environment with `env_clear().envs(&ctx.env)`.
    pub env: BTreeMap<OsString, OsString>,
}

// The inherited environment may hold credentials.
impl std::fmt::Debug for Ctx {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ctx")
            .field("host_file", &self.host_file)
            .field("json", &self.json)
            .field("args", &self.args)
            .field("request", &self.request)
            .finish_non_exhaustive()
    }
}

impl Ctx {
    pub fn host_file(&self) -> anyhow::Result<PathBuf> {
        match &self.host_file {
            Some(p) => Ok(p.clone()),
            None => Ok(settings::default_path()?),
        }
    }
}

/// The hub of a command that ends, by where it runs. In a control seat's turn, where
/// [`Ctx::env`] has `HGL_AI_RELAY`, it is the turn's relay ([`RelayHub`]): `settings` is
/// not called and no credential is read. Anywhere else it is the hub that `settings`
/// names. A relay that is named and cannot be used is an error, and never the hub.
///
/// A service never uses this: it connects as its own identity.
pub async fn hub(
    ctx: &Ctx,
    settings: impl FnOnce() -> anyhow::Result<HubSettings>,
) -> anyhow::Result<Arc<dyn Hub>> {
    let clock = Arc::new(UtcClock);
    if let Some(relay) = RelayHub::of(&ctx.env, clock.clone())? {
        return Ok(Arc::new(relay));
    }
    let hub = settings()?;
    let hub = NatsHub::connect(&hub.url, &hub.credential_path()?, clock).await?;
    Ok(Arc::new(hub))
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

/// A failure with a result to print. Wrapping [Usage] gives exit 1 with that result.
#[derive(Debug, thiserror::Error)]
#[error("{error:#}")]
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
    /// The program's command groups by another name than the unit's, for `GROUP handled`.
    /// Without one here such a group passes the words on to [`Command::run`]. Name one only
    /// if the word after it is always a verb: in `restart HOST` it is the caller's own.
    fn groups(&self) -> &[&str] {
        &[]
    }
    /// The checks of `<command> health`.
    fn checks(&self, _ctx: &Ctx) -> Vec<Check> {
        Vec::new()
    }
    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done>;

    /// Words before the example's arguments, such as `["tree", "list"]`.
    fn words(&self, _id: &str) -> Vec<String> {
        Vec::new()
    }

    /// A command with a conversation can [write_line] and read before returning its result.
    fn run_with_io(
        &self,
        ctx: &Ctx,
        _stdin: &mut dyn BufRead,
        _out: &mut dyn Write,
    ) -> anyhow::Result<Done> {
        self.run(ctx)
    }
}

/// One JSON object before the result, visible even while the command waits for input.
pub fn write_line(out: &mut dyn Write, line: &Value) -> anyhow::Result<()> {
    anyhow::ensure!(line.is_object(), "a command line must be a JSON object");
    writeln!(out, "{line}")?;
    out.flush()?;
    Ok(())
}

/// Read up to `limit` bytes of UTF-8: v2's `read_bounded`.
pub fn read_bounded(r: impl Read, what: &str, limit: usize) -> anyhow::Result<String> {
    let mut buf = Vec::new();
    r.take((limit as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .with_context(|| format!("reading {what}"))?;
    if buf.len() > limit {
        bail!("{what} is over the {limit} byte limit");
    }
    String::from_utf8(buf).with_context(|| format!("{what} is not UTF-8"))
}

/// Only the player takes out --binding. On a real command it belongs to the unit.
pub(crate) enum Arg<'a> {
    Json,
    File {
        flag: &'a str,
        path: &'a str,
        inline: bool,
    },
    Word(&'a str),
}

#[derive(Default)]
enum OptionSlot {
    #[default]
    None,
    /// An override option whose next word is always a literal value, even `--json` or `--`.
    Override,
    /// Another word in an override command; its value may be spelled like an override option.
    Other,
}

#[derive(Default)]
struct ArgScanner {
    words: usize,
    after_override: bool,
    message_way: bool,
    needs_message: bool,
    value_of: OptionSlot,
    after_separator: bool,
}

enum Step {
    Json,
    File { flag: &'static str, inline: bool },
    Word,
}

fn split_flag(arg: &OsStr) -> (Option<&str>, bool) {
    let bytes = arg.as_encoded_bytes();
    match bytes.iter().position(|&b| b == b'=') {
        Some(eq) => (std::str::from_utf8(&bytes[..eq]).ok(), true),
        None => (arg.to_str(), false),
    }
}

impl ArgScanner {
    fn classify(&mut self, arg: &OsStr, binding: bool) -> Step {
        if self.after_separator {
            return Step::Word;
        }
        // Removing a global flag here could move the next word into the message slot.
        // A reason, a thread or a request id can also be --json or --. Keep these words
        // for the override parser.
        let is_value = matches!(self.value_of, OptionSlot::Override);
        if std::mem::take(&mut self.needs_message) || is_value {
            self.value_of = OptionSlot::None;
            return Step::Word;
        }
        let (flag, inline) = split_flag(arg);
        match flag {
            Some("--") if !inline => {
                self.after_separator = true;
                Step::Word
            }
            Some("--json") if !inline => Step::Json,
            Some(flag @ ("--host-file" | "--request" | "--binding"))
                if binding || flag != "--binding" =>
            {
                let flag = match flag {
                    "--host-file" => "--host-file",
                    "--request" => "--request",
                    _ => "--binding",
                };
                Step::File { flag, inline }
            }
            _ => {
                if self.message_way {
                    // Only an option word can introduce a value. The value of a unit's own
                    // option can itself be spelled --thread.
                    if matches!(self.value_of, OptionSlot::None) {
                        self.value_of = match arg.to_str() {
                            Some("--reason" | "--thread" | "--id") => OptionSlot::Override,
                            _ => OptionSlot::Other,
                        };
                    } else {
                        self.value_of = OptionSlot::None;
                    }
                } else {
                    self.message_way = self.after_override
                        && matches!(arg.to_str(), Some(way::SKIP | way::UNSKIP));
                    self.needs_message = self.message_way;
                    self.after_override = self.words < 2 && arg == "override";
                    self.words += 1;
                }
                Step::Word
            }
        }
    }
}

pub(crate) fn arguments(
    args: &[String],
    binding: bool,
) -> impl Iterator<Item = Result<Arg<'_>, Usage>> {
    let mut it = args.iter();
    let mut scanner = ArgScanner::default();
    std::iter::from_fn(move || {
        let a = it.next()?;
        Some(match scanner.classify(OsStr::new(a), binding) {
            Step::Json => Ok(Arg::Json),
            Step::File { flag, inline: true } => {
                let path = a.split_once('=').map_or("", |(_, v)| v);
                Ok(Arg::File {
                    flag,
                    path,
                    inline: true,
                })
            }
            Step::File {
                flag,
                inline: false,
            } => it
                .next()
                .map(|path| Arg::File {
                    flag,
                    path: path.as_str(),
                    inline: false,
                })
                .ok_or_else(|| Usage(format!("{flag} needs a file"))),
            Step::Word => Ok(Arg::Word(a)),
        })
    })
}

/// Whether the shared `--json` flag is given in `args`, by the same rules as [parse].
/// Has no side effects: reads no file and touches no process state.
/// The value of an option may be `--`, and what follows a real `--` belongs to the child
/// program.
pub fn has_json(args: impl IntoIterator<Item: AsRef<OsStr>>) -> bool {
    let mut it = args.into_iter();
    let mut scanner = ArgScanner::default();
    while let Some(arg) = it.next() {
        match scanner.classify(arg.as_ref(), false) {
            Step::Json => return true,
            Step::File { inline: false, .. } => {
                it.next();
            }
            Step::File { inline: true, .. } | Step::Word => {
                if scanner.after_separator {
                    return false;
                }
            }
        }
    }
    false
}

pub(crate) fn read_json(file: &str, stdin: &mut dyn Read) -> anyhow::Result<Value> {
    let text = match file {
        "-" => read_bounded(stdin, "standard input", MAX_REQUEST_BYTES)?,
        f => {
            let r = std::fs::File::open(f).with_context(|| format!("opening {f}"))?;
            read_bounded(r, f, MAX_REQUEST_BYTES)?
        }
    };
    serde_json::from_str(&text).with_context(|| format!("reading JSON from {file}"))
}

/// Parse the arguments after the program's name: `--json`, `--host-file FILE` and
/// `--request FILE` taken out, the rest in order. What follows a real `--` belongs to the
/// child program and stays in [Ctx::args]. Leaves [Ctx::env] empty.
pub fn parse(args: &[String], stdin: &mut dyn Read) -> anyhow::Result<Ctx> {
    let mut ctx = Ctx::default();
    for arg in arguments(args, false) {
        match arg? {
            Arg::Json => ctx.json = true,
            Arg::File {
                flag: "--host-file",
                path,
                ..
            } => ctx.host_file = Some(path.into()),
            Arg::File { path, .. } => ctx.request = Some(read_json(path, stdin)?),
            Arg::Word(a) => ctx.args.push(a.to_owned()),
        }
    }
    Ok(ctx)
}

/// Like [parse], with the process environment that [main] gives the command.
/// Omits `NOTIFY_SOCKET` from [Ctx::env]. To remove it from the process environment
/// too, call [crate::service::take_socket] at single-threaded startup.
/// Give it the full request stream. For `--request -` it reads up to
/// [MAX_REQUEST_BYTES] plus one byte to detect overflow.
pub fn parse_process(args: &[String], stdin: &mut dyn Read) -> anyhow::Result<Ctx> {
    let mut ctx = parse(args, stdin)?;
    ctx.env = std::env::vars_os().collect();
    crate::service::omit_socket(&mut ctx.env);
    if let Some(path) = &ctx.host_file {
        settings::name_process_path(path);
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
    let parsed = parse(args, stdin);
    run_parsed(cmd, args, parsed, stdin, out, err)
}

// Tag only broken pipes from this output. A command may also write to a child
// or read from a pipe, and those errors must still reach the caller.
#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct ClosedOutput(io::Error);

fn output_error(e: io::Error) -> io::Error {
    match e.kind() {
        io::ErrorKind::BrokenPipe => io::Error::new(e.kind(), ClosedOutput(e)),
        _ => e,
    }
}

struct CommandOutput<'a>(&'a mut dyn Write);

impl Write for CommandOutput<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.write(buf).map_err(output_error)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush().map_err(output_error)
    }
}

/// Run the result of [parse] or [parse_process] with the caller's streams.
/// The caller can map a parse error to [Usage] or [WithValue] before dispatch.
/// A caller can add `--json` to `args` after parsing to require a JSON result.
/// On a parse error, a global `--json` selects JSON output. So does one in the place of a
/// missing file after `--host-file` or `--request`, where the added flag can land. One that
/// is the value of an override's option selects nothing.
/// The command gets `stdin` as supplied here, without reading the request again.
pub fn run_parsed(
    cmd: &dyn Command,
    args: &[String],
    parsed: anyhow::Result<Ctx>,
    stdin: &mut dyn Read,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> i32 {
    let json = match &parsed {
        Ok(ctx) => ctx.json || has_json(args),
        // The caller may have mapped the error, so it cannot tell who wrote the flag.
        Err(_) => arguments(args, false).any(|arg| {
            matches!(
                arg,
                Ok(Arg::Json
                    | Arg::File {
                        path: "--json",
                        inline: false,
                        ..
                    })
            )
        }),
    };
    let result = parsed.and_then(|ctx| match ctx.args.first().map(String::as_str) {
        Some("health") => health(cmd, &ctx),
        _ => match handled::asked(cmd, &ctx)? {
            Some(asked) => handled::run(&asked, &ctx),
            None => cmd.run_with_io(
                &ctx,
                &mut io::BufReader::new(stdin),
                &mut CommandOutput(out),
            ),
        },
    });
    let (code, value, text) = match result {
        Ok(done) => (EXIT_OK, done.value, done.text),
        Err(e) => {
            if e.downcast_ref::<io::Error>()
                .and_then(io::Error::get_ref)
                .is_some_and(|cause| cause.is::<ClosedOutput>())
            {
                return EXIT_OK;
            }
            let code = exit_code_for(&e);
            drop(writeln!(err, "{}: {e:#}", cmd.unit()));
            if code == EXIT_USAGE {
                return code;
            }
            let (mut value, text) = match e.downcast_ref::<WithValue>() {
                Some(w) => (w.value.clone(), w.text.clone()),
                None => (serde_json::json!({}), String::new()),
            };
            if let Value::Object(map) = &mut value {
                map.entry("error")
                    .or_insert_with(|| format!("{e:#}").into());
            }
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
        // By the final write the command has already succeeded or failed.
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => code,
        Err(e) => {
            let outcome = if code == EXIT_OK {
                "succeeded"
            } else {
                "failed"
            };
            drop(writeln!(
                err,
                "{}: command {outcome}, writing its result failed: {e}",
                cmd.unit()
            ));
            EXIT_FAIL
        }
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
/// output. Call it before the program starts a thread: it takes `NOTIFY_SOCKET` out of the
/// environment, so that only this process's service speaks to systemd.
pub fn main(cmd: &dyn Command) -> std::process::ExitCode {
    // SAFETY: this entry point runs before the program starts any other thread.
    unsafe { crate::service::take_socket() };
    crate::log::init("warn");
    let args: Vec<String> = std::env::args().skip(1).collect();
    // Other threads of a serving command may use any of the three streams.
    let mut stdin = io::stdin();
    let parsed = parse_process(&args, &mut stdin);
    // Let run_parsed distinguish a closed pipeline mid-command from a failed final result.
    let code = run_parsed(
        cmd,
        &args,
        parsed,
        &mut stdin,
        &mut raw_stdout(),
        &mut io::stderr(),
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
                Some("override") => Ok(Done::new(json!(ctx.args), ctx.args.join(" "))),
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
    fn a_caller_can_require_a_json_result_after_parsing() {
        let mut args = vec!["gate".to_owned()];
        let mut stdin = io::empty();
        let parsed = parse(&args, &mut stdin);
        args.push("--json".into());
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_parsed(&Echo, &args, parsed, &mut stdin, &mut out, &mut err);
        assert_eq!(code, EXIT_NOT_READY);
        assert_eq!(
            serde_json::from_slice::<Value>(&out).unwrap(),
            json!({ "missing": ["linux"], "error": "not ready: not met" })
        );
    }

    /// The seat commands map the parse error, then add the flag.
    #[test]
    fn a_json_result_can_be_required_after_an_option_without_its_file() {
        for flag in ["--host-file", "--request"] {
            let mut args = vec!["run".to_owned(), flag.to_owned()];
            let mut stdin = io::empty();
            let parsed = parse(&args, &mut stdin).map_err(|e| {
                assert!(e.is::<Usage>(), "{e:#}");
                WithValue::new(anyhow::anyhow!("{e:#}"), json!({ "ended": "cannot-start" })).into()
            });
            args.push("--json".into());
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run_parsed(&Echo, &args, parsed, &mut stdin, &mut out, &mut err);
            assert_eq!(code, EXIT_FAIL);
            assert_eq!(
                serde_json::from_slice::<Value>(&out).unwrap(),
                json!({ "ended": "cannot-start", "error": format!("{flag} needs a file") })
            );
        }
        let (code, out, _) = call(&["say", "--request", "-", "--host-file=--json"], "bad");
        assert_eq!((code, &*out), (EXIT_FAIL, ""));
    }

    #[test]
    fn only_a_global_json_flag_selects_json_output_for_an_override() {
        for way in [way::SKIP, way::UNSKIP] {
            for message in ["--json", "--message=--json"] {
                let mut args = vec![
                    "override", way, message, "--thread", "--json", "--reason", "restore",
                ];
                let (code, out, _) = call(&args, "");
                assert_eq!(code, EXIT_OK);
                assert_eq!(out, format!("{}\n", args.join(" ")));
                args.push("--json");
                let (code, out, _) = call(&args, "");
                assert_eq!(code, EXIT_OK);
                assert_eq!(
                    serde_json::from_str::<Value>(&out).unwrap(),
                    json!(args[..args.len() - 1])
                );
            }
        }
        let (code, out, err) = call(
            &[
                "override",
                "skip",
                "m-1",
                "--reason",
                "--json",
                "--request",
                "-",
            ],
            "bad",
        );
        assert_eq!(code, EXIT_FAIL);
        assert!(out.is_empty(), "{out}");
        assert!(err.contains("reading JSON"), "{err}");
        let (code, out, _) = call(&["say", "--request", "-", "--json"], "bad");
        assert_eq!(code, EXIT_FAIL);
        assert!(serde_json::from_str::<Value>(&out).unwrap()["error"].is_string());
        let (code, out, _) = call(&["say", "--request", "-", "--", "--json"], "bad");
        assert_eq!((code, &*out), (EXIT_FAIL, ""));
    }

    #[test]
    fn has_json_matches_the_command_argument_rules() {
        for way in [way::SKIP, way::UNSKIP] {
            for prefix in [&[][..], &["missing"][..]] {
                let mut reason_dash = prefix.to_vec();
                reason_dash.extend(["override", way, "m-1", "--reason", "--", "--json"]);
                assert!(has_json(&reason_dash), "{reason_dash:?}");
                let owned: Vec<String> = reason_dash.iter().map(|s| (*s).to_owned()).collect();
                let ctx = parse(&owned, &mut io::empty()).unwrap();
                assert!(ctx.json, "{reason_dash:?}");
                assert_eq!(ctx.args, &owned[..owned.len() - 1]);

                let mut reason_json = prefix.to_vec();
                reason_json.extend(["override", way, "m-1", "--reason", "--json"]);
                assert!(!has_json(&reason_json), "{reason_json:?}");
                let owned: Vec<String> = reason_json.iter().map(|s| (*s).to_owned()).collect();
                let ctx = parse(&owned, &mut io::empty()).unwrap();
                assert!(!ctx.json, "{reason_json:?}");
                assert_eq!(ctx.args, owned);

                let mut separator_after_reason = reason_dash[..reason_dash.len() - 1].to_vec();
                separator_after_reason.extend(["--", "--json"]);
                assert!(
                    !has_json(&separator_after_reason),
                    "{separator_after_reason:?}"
                );

                for opt in ["--thread", "--id"] {
                    let mut opt_dash = prefix.to_vec();
                    opt_dash.extend(["override", way, "m-1", opt, "--", "--json"]);
                    assert!(has_json(&opt_dash), "{opt_dash:?}");
                }
            }
        }

        // What follows a real `--` belongs to the child program.
        let child = ["missing", "--", "--json"];
        assert!(!has_json(child));
        let owned: Vec<String> = child.iter().map(|s| (*s).to_owned()).collect();
        let ctx = parse(&owned, &mut io::empty()).unwrap();
        assert!(!ctx.json);
        assert_eq!(ctx.args, owned);
        let child_flag = ["missing", "--", "--host-file"].map(String::from);
        let ctx = parse(&child_flag, &mut io::empty()).unwrap();
        assert_eq!(ctx.host_file, None);
        assert_eq!(ctx.args, child_flag);
        assert!(!has_json(["--", "--json"]));
        assert!(has_json(["missing", "--json", "--", "child"]));

        // An option's file value may be `--` or `--json`, and has_json reads no files.
        for flag in ["--host-file", "--request"] {
            assert!(has_json(["say", flag, "--", "--json"]));
            assert!(!has_json(["say", flag, "--json"]));
            assert!(!has_json(["say", flag]));
            assert!(has_json(["say", &format!("{flag}=--"), "--json"]));
            assert!(!has_json(["say", &format!("{flag}=--json")]));
        }
        assert!(has_json(["say", "--request", "-", "--json"]));
        assert!(!has_json(["say", "--json=true"]));
        assert!(!has_json([
            "missing",
            "--host-file=h.toml",
            "override",
            "skip",
            "m-1",
            "--reason",
            "--json",
        ]));
        assert!(has_json([
            "missing",
            "--host-file=h.toml",
            "override",
            "skip",
            "m-1",
            "--reason",
            "--json",
            "--json",
        ]));

        // Non-UTF-8 OsString arguments (as the front CLI sees) are handled without failing.
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let raw = OsStr::from_bytes(b"a\xffb");
            let inline_raw = OsStr::from_bytes(b"--host-file=a\xffb");
            let words: Vec<OsString> = vec![
                "cap".into(),
                "--".into(),
                raw.to_os_string(),
                "--json".into(),
            ];
            assert!(!has_json(&words));
            let words: Vec<OsString> = vec![
                "missing".into(),
                "--host-file".into(),
                raw.to_os_string(),
                "--json".into(),
            ];
            assert!(has_json(&words));
            let words: Vec<OsString> =
                vec!["missing".into(), inline_raw.to_os_string(), "--json".into()];
            assert!(has_json(&words));
        }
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
        let mut expected = json!({ "unit": "echo", "version": "v1",
            "checks": [{ "name": "store", "level": "ok", "detail": "here" }] });
        if let Some(commit) = crate::service::BUILD_COMMIT {
            expected["running_commit"] = json!(commit);
        }
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap(), expected);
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
        assert_eq!(read_bounded(&b"ok"[..], "f", usize::MAX).unwrap(), "ok");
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

    /// Reads a document of the hub that [hub] gives, on a runtime of its own.
    struct Reads;

    impl Command for Reads {
        fn unit(&self) -> &str {
            "reads"
        }
        fn version(&self) -> &str {
            "v1"
        }
        fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            runtime.block_on(async {
                let hub = hub(ctx, || bail!("the settings are read")).await?;
                let doc = hub.doc_get("doc.rules.a").await?.context("no document")?;
                Ok(Done::new(doc.value, ""))
            })
        }
    }

    async fn reads(env: BTreeMap<OsString, OsString>) -> (i32, String, String) {
        let run = move || {
            let args = ["--json".to_owned()];
            let mut ctx = parse(&args, &mut io::empty()).unwrap();
            ctx.env = env;
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let stdin = &mut io::empty();
            let code = run_parsed(&Reads, &args, Ok(ctx), stdin, &mut out, &mut err);
            let text = |b| String::from_utf8(b).unwrap();
            (code, text(out), text(err))
        };
        tokio::task::spawn_blocking(run).await.unwrap()
    }

    /// A relay that cannot be used, and turns with no relay, given a turn's `env`.
    async fn assert_only_a_named_relay(env: BTreeMap<OsString, OsString>) {
        // One that cannot be used is an error, and never the hub.
        let mut broken = env.clone();
        broken.insert("HGL_AI_RELAY".into(), "hub:4222".into());
        let (code, _, err) = reads(broken).await;
        assert_eq!(code, EXIT_FAIL);
        assert!(err.contains("HGL_AI_RELAY"), "{err}");

        // Without it, also in a turn of v2, the settings name the hub.
        let mut v2 = env;
        let address = v2.remove(&OsString::from("HGL_AI_RELAY")).unwrap();
        v2.insert("HGL_AI_NOTE_ENDPOINT".into(), address);
        v2.insert("HGL_AI_TURN".into(), "t".into());
        for env in [v2, BTreeMap::new()] {
            let (code, _, err) = reads(env).await;
            assert_eq!((code, &*err), (EXIT_FAIL, "reads: the settings are read\n"));
        }
    }

    #[tokio::test]
    async fn a_command_in_a_turn_has_the_relay_and_reads_no_setting() {
        let env = BTreeMap::from([
            ("HGL_AI_RELAY".into(), "127.0.0.1:9".into()),
            ("HGL_AI_NOTE_TOKEN".into(), "t".into()),
        ]);
        let mut ctx = parse(&[], &mut io::empty()).unwrap();
        ctx.env = env.clone();
        // The relay connects at its first call, and there is none here.
        let relay = hub(&ctx, || bail!("the settings are read")).await.unwrap();
        assert_eq!(relay.identity(), crate::hub::relay::IDENTITY);
        assert_only_a_named_relay(env).await;
    }

    /// The played relay has a real socket, so in the integration tier.
    #[cfg(feature = "integration")]
    #[tokio::test]
    async fn a_command_in_a_turn_reads_through_the_relay() {
        let (memory, _clock) = crate::hub::memory::MemoryHub::scripted();
        let rules = memory.connect("rules");
        rules.doc_create("doc.rules.a", json!(7)).await.unwrap();
        let bridge = Arc::new(memory.connect("bridge.host-a"));
        let relay =
            crate::testing::relay::PlayedRelay::serve(bridge, "desk", "controller", &[]).await;
        let relay = relay.unwrap();
        assert_eq!(reads(relay.env()).await, (0, "7\n".into(), String::new()));
        assert_only_a_named_relay(relay.env()).await;
        assert_eq!(relay.exchanges().len(), 1);
    }
}
