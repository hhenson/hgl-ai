//! Read the globals once. The kit owns dispatch, diagnostics and output framing.

use std::cell::{Cell, RefCell};
use std::io::{self, BufRead, Cursor, Read, Write};

use crate::commands::{SeatAgy, invalid, usage};
use hgl_ai_kit::command;

pub type Input = Box<dyn BufRead + Send>;
pub(crate) const MAX_CODE: u64 = 4096;

/// The kit borrows its reader. Move only the blocking read to a thread so the
/// login deadline can still kill and reap the CLI while a person is away.
#[derive(Default)]
pub(crate) struct Paste {
    input: Cell<Option<Input>>,
    line: RefCell<Cursor<Vec<u8>>>,
}

impl Paste {
    pub(crate) async fn prepare(&self) {
        let Some(input) = self.input.take() else {
            return;
        };
        let (tx, rx) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let mut line = Vec::new();
            if input
                .take(MAX_CODE + 1)
                .read_until(b'\n', &mut line)
                .is_ok()
            {
                let _ = tx.send(line);
            }
        });
        if let Ok(line) = rx.await {
            *self.line.borrow_mut() = Cursor::new(line);
        }
    }
}

impl Read for &Paste {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.line.borrow_mut().read(buf)
    }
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

pub fn main(args: &[String], input: Input, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    dispatch(args, input, out, err, command::parse_process)
}

fn dispatch(
    args: &[String],
    mut input: Input,
    out: &mut dyn Write,
    err: &mut dyn Write,
    parse: impl FnOnce(&[String], &mut dyn Read) -> anyhow::Result<command::Ctx>,
) -> i32 {
    let verb = verb_of(args).map(|(_, v)| v);
    let mut flags = args.to_vec();
    // The seat contracts always print JSON, even when --json was omitted.
    // Add the flag only after parsing so it cannot fill a missing option value.
    let parsed = if matches!(verb, Some("run" | "login")) {
        // The prompt or pasted code owns stdin. A request must come from a file.
        parse(args, &mut io::empty())
    } else {
        parse(args, &mut input)
    }
    .map_err(|e| invalid(verb, format!("{e:#}")))
    .and_then(|ctx| {
        if verb == Some("health") {
            usage(&ctx).map_err(|why| invalid(verb, why))?;
        }
        Ok(ctx)
    });
    if verb != Some("health") && !args.iter().any(|a| a == "--json") {
        flags.push("--json".into());
    }
    if verb == Some("login") {
        let paste = Paste::default();
        paste.input.set(Some(input));
        let cmd = SeatAgy::with_paste(&paste);
        command::run_parsed(&cmd, &flags, parsed, &mut &paste, out, err)
    } else {
        command::run_parsed(&SeatAgy::default(), &flags, parsed, &mut input, out, err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use command::EXIT_USAGE;
    use serde_json::{Value, json};

    fn call(args: &[&str], input: &[u8]) -> (i32, Vec<Value>, String) {
        let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let home = tempfile::tempdir().unwrap();
        let home_dir = home.path().canonicalize().unwrap();
        let code = dispatch(
            &args,
            Box::new(std::io::Cursor::new(input.to_vec())),
            &mut out,
            &mut err,
            |args, input| {
                let mut ctx = command::parse(args, input)?;
                ctx.env.insert("HOME".into(), home_dir.clone().into());
                Ok(ctx)
            },
        );
        let lines = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        (code, lines, String::from_utf8(err).unwrap())
    }

    #[test]
    fn invalid_input_is_classified_before_loading_settings() {
        let (code, lines, err) = call(&["run", "--host-file"], b"");
        assert_eq!((code, lines.len()), (1, 1));
        assert_eq!(lines[0]["ended"]["kind"], "cannot-start");
        assert!(err.contains("usage"));

        let d = tempfile::tempdir().unwrap();
        let req = d.path().join("login.json");
        std::fs::write(&req, r#"{"account":"agy-a","by":"email"}"#).unwrap();
        let (code, lines, err) = call(
            &[
                "--host-file",
                d.path().to_str().unwrap(),
                "login",
                "--request",
                req.to_str().unwrap(),
            ],
            b"",
        );
        assert_eq!((code, lines.len()), (EXIT_USAGE, 0));
        assert!(err.contains("usage"));
    }

    /// Point 8 of #2483: the lines go to the writer given, the input comes from the
    /// reader given, and the program is the host file's (no `agy` is looked for).
    #[test]
    fn the_lines_go_to_the_writer_that_is_given() {
        let d = tempfile::tempdir().unwrap();
        let host = d.path().join("host.toml");
        let program = d.path().join("no-agy");
        std::fs::write(
            &host,
            format!(
                "[seat-agy]\nlogins = \"{}\"\nprogram = \"{}\"\n",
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
        std::fs::write(&req, r#"{"account": "agy-a", "by": "device"}"#).unwrap();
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
        call(args, b"")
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
                "[seat-agy]\nlogins = \"{}\"\nprogram = \"{}\"\n",
                d.path().join("logins").display(),
                d.path().join("no-agy").display()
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
        std::fs::write(&req, r#"{"account": "agy-a", "by": "device"}"#).unwrap();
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
        let (code, lines, _) = call_main(&["--host-file", host, "usage", "--account", "agy-a"]);
        assert_eq!((code, lines[0]["code"].clone()), (1, json!("no-login")));
        let wreq = d.path().join("where.json");
        std::fs::write(
            &wreq,
            r#"{"account": "agy-a", "binding": {"seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12}, "number": 1}}"#,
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
        std::fs::write(&bad, "[seat-agy]\nnope = 1\n").unwrap();
        let (code, lines, _) = call_main(&["describe", "--host-file", bad.to_str().unwrap()]);
        assert_eq!(code, 1);
        assert!(lines[0]["error"].is_string(), "{lines:?}");
    }
}
