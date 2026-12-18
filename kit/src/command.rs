//! A unit that is a command: `--json`, the exit codes 0, 1, 3 and 10, `health`, a request
//! file in and JSON out. Standard output keeps v2's policy (`crates/output`): a reader
//! that closed it ends the command with success.

use std::io::{self, Read, Write};
use std::path::Path;

use serde_json::Value;

use crate::hub::HubError;
use crate::way::{self, Check};

/// The exit codes that every unit's commands use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Done = 0,
    Failed = 1,
    /// A gate is not met.
    Gate = 3,
    /// The hub cannot be reached.
    Unreachable = 10,
}

impl Exit {
    pub fn code(self) -> i32 {
        self as i32
    }
}

/// A command that did not finish: its exit code, why, and any JSON it has.
#[derive(Debug, Clone, PartialEq)]
pub struct Failure {
    pub exit: Exit,
    pub why: String,
    pub value: Option<Value>,
}

impl Failure {
    pub fn failed(why: impl Into<String>) -> Self {
        Self {
            exit: Exit::Failed,
            why: why.into(),
            value: None,
        }
    }

    pub fn gate(why: impl Into<String>, value: Value) -> Self {
        Self {
            exit: Exit::Gate,
            why: why.into(),
            value: Some(value),
        }
    }
}

impl From<HubError> for Failure {
    fn from(e: HubError) -> Self {
        let exit = match e {
            HubError::Unreachable(_) => Exit::Unreachable,
            _ => Exit::Failed,
        };
        Self {
            exit,
            why: e.to_string(),
            value: None,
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

/// One run's arguments: `--json` and `--request FILE` (`-` for standard input) taken
/// out, the rest in order.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Invocation {
    pub json: bool,
    pub args: Vec<String>,
    pub request: Option<Value>,
}

/// A unit's command.
pub trait Command {
    fn unit(&self) -> &str;
    fn version(&self) -> &str;
    /// The checks of `<command> health`.
    fn checks(&self) -> Vec<Check> {
        Vec::new()
    }
    fn run(&self, inv: &Invocation) -> Result<Done, Failure>;
}

/// Parse the arguments after the program's name.
pub fn parse(args: &[String], stdin: &mut dyn Read) -> Result<Invocation, Failure> {
    let mut inv = Invocation::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => inv.json = true,
            "--request" => {
                let file = it
                    .next()
                    .ok_or_else(|| Failure::failed("--request needs a file"))?;
                inv.request = Some(read_request(file, stdin)?);
            }
            _ => match a.strip_prefix("--request=") {
                Some(file) => inv.request = Some(read_request(file, stdin)?),
                None => inv.args.push(a.clone()),
            },
        }
    }
    Ok(inv)
}

fn read_request(file: &str, stdin: &mut dyn Read) -> Result<Value, Failure> {
    let mut text = String::new();
    let read = match file {
        "-" => stdin.read_to_string(&mut text).map(drop),
        f => std::fs::read_to_string(Path::new(f)).map(|t| text = t),
    };
    read.map_err(|e| Failure::failed(format!("reading the request {file}: {e}")))?;
    serde_json::from_str(&text).map_err(|e| Failure::failed(format!("the request {file}: {e}")))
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
    let result = parse(args, stdin).and_then(|inv| match inv.args.first().map(String::as_str) {
        Some("health") => health(cmd),
        _ => cmd.run(&inv),
    });
    let (exit, value, text) = match result {
        Ok(done) => (Exit::Done, done.value, done.text),
        Err(f) => {
            let mut value = f.value.unwrap_or_else(|| serde_json::json!({}));
            if let Value::Object(map) = &mut value {
                map.entry("error").or_insert_with(|| f.why.clone().into());
            }
            drop(writeln!(err, "{}: {}", cmd.unit(), f.why));
            (f.exit, value, String::new())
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
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => 0,
        Err(_) => Exit::Failed.code(),
        Ok(()) => exit.code(),
    }
}

fn health(cmd: &dyn Command) -> Result<Done, Failure> {
    let checks = cmd.checks();
    let value = way::health(cmd.version(), &checks);
    let text = checks
        .iter()
        .map(|c| match &c.detail {
            Some(d) => format!("{} {}: {d}", if c.ok { "ok" } else { "FAILED" }, c.name),
            None => format!("{} {}", if c.ok { "ok" } else { "FAILED" }, c.name),
        })
        .collect::<Vec<_>>()
        .join("\n");
    if checks.iter().all(|c| c.ok) {
        Ok(Done::new(
            value,
            format!("{} {}\n{text}", cmd.unit(), cmd.version()),
        ))
    } else {
        Err(Failure {
            exit: Exit::Failed,
            why: "a check failed".into(),
            value: Some(value),
        })
    }
}

/// The program's `main`: the process's arguments, standard input and output.
pub fn main(cmd: &dyn Command) -> std::process::ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let code = run(
        cmd,
        &args,
        &mut io::stdin().lock(),
        &mut io::stdout().lock(),
        &mut io::stderr().lock(),
    );
    std::process::ExitCode::from(u8::try_from(code).unwrap_or(1))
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
        fn checks(&self) -> Vec<Check> {
            vec![Check::ok("store")]
        }
        fn run(&self, inv: &Invocation) -> Result<Done, Failure> {
            match inv.args.first().map(String::as_str) {
                Some("say") => Ok(Done::new(json!({ "said": inv.request.clone() }), "said it")),
                Some("gate") => Err(Failure::gate("not met", json!({ "missing": ["linux"] }))),
                Some("hub") => Err(HubError::Unreachable("no route".into()).into()),
                _ => Err(Failure::failed("no such verb")),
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
    }

    #[test]
    fn the_exit_codes() {
        let (code, out, err) = call(&["gate", "--json"], "");
        assert_eq!(code, 3);
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            json!({ "missing": ["linux"], "error": "not met" })
        );
        assert_eq!(err, "echo: not met\n");
        assert_eq!(call(&["hub"], "").0, 10);
        assert_eq!(call(&["nothing"], "").0, 1);
        assert_eq!(call(&["say", "--request", "-"], "not json").0, 1);
    }

    #[test]
    fn health() {
        let (code, out, _) = call(&["health", "--json"], "");
        assert_eq!(code, 0);
        assert_eq!(
            serde_json::from_str::<Value>(&out).unwrap(),
            json!({ "version": "v1", "checks": [{ "name": "store", "ok": true }] })
        );
    }
}
