//! A stand-in program for a command contract, which answers from its examples. So a
//! unit that runs another unit needs none built.
//!
//! The program is a small launcher script that runs the test program itself, into the
//! test that [`command_player_test!`](crate::command_player_test) defines. A test target
//! that uses a player puts that macro in once. Each `ok` example of the contract is
//! `{"args": [...], "request": ..., "result": ..., "exit": N}`; a run answers with the
//! first whose `args` are its own, or with the example that [`CommandPlayer::answer`]
//! chose. Every run is kept, for the test to check what the unit asked.

use std::io::Read;
use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::testing::player::Contracts;

const DIR_ENV: &str = "HGL_AI_KIT_PLAY";
const OUT_ENV: &str = "HGL_AI_KIT_PLAY_OUT";
const ARGC_ENV: &str = "HGL_AI_KIT_ARGC";
const ARG_ENV: &str = "HGL_AI_KIT_ARG_";
/// The name of the test that a stand-in runs as.
pub const TEST: &str = "kit_command_player";

/// Defines the test that a stand-in program runs in. Outside a stand-in it does nothing.
#[macro_export]
macro_rules! command_player_test {
    () => {
        #[test]
        fn kit_command_player() {
            $crate::testing::command_player::serve_if_asked();
        }
    };
}

/// One stand-in program, in a directory of its own.
pub struct CommandPlayer {
    dir: PathBuf,
    program: PathBuf,
}

impl CommandPlayer {
    /// A program that answers as the command contract `id`, made in `dir`.
    pub fn new(contracts: &[PathBuf], id: &str, dir: &Path) -> Result<Self, String> {
        let (ok, _) = Contracts::open(contracts)?.examples(id)?;
        if ok.is_empty() {
            return Err(format!("{id} has no ok example to answer with"));
        }
        let examples: Vec<Value> = ok
            .iter()
            .map(|e| {
                let name = e.file.file_name().unwrap_or_default().to_string_lossy();
                json!({ "name": name, "example": e.value })
            })
            .collect();
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let write = |name: &str, text: String| {
            std::fs::write(dir.join(name), text).map_err(|e| format!("{name}: {e}"))
        };
        write("examples.json", Value::Array(examples).to_string())?;
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let program = launcher(dir, &exe)?;
        Ok(Self {
            dir: dir.to_owned(),
            program,
        })
    }

    pub fn program(&self) -> &Path {
        &self.program
    }

    /// Answer every later run with the example in the file `name` (`ok/<name>`).
    pub fn answer(&self, name: &str) -> Result<(), String> {
        std::fs::write(self.dir.join("answer"), name).map_err(|e| e.to_string())
    }

    /// Each run so far: `{"args": [...], "request": ...}`, in order.
    pub fn runs(&self) -> Vec<Value> {
        std::fs::read_to_string(self.dir.join("runs.jsonl"))
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect()
    }
}

#[cfg(unix)]
fn quote(p: &Path) -> String {
    format!("'{}'", p.display().to_string().replace('\'', r"'\''"))
}

#[cfg(unix)]
fn launcher(dir: &Path, exe: &Path) -> Result<PathBuf, String> {
    use std::os::unix::fs::PermissionsExt;
    let program = dir.join("program");
    let script = format!(
        r#"#!/bin/sh
i=0
for a in "$@"; do export "{ARG_ENV}$i=$a"; i=$((i+1)); done
export {ARGC_ENV}=$i {DIR_ENV}={dir} {OUT_ENV}={dir}/out.$$
{exe} {TEST} --quiet --nocapture --test-threads 1 >/dev/null
code=$?
if [ -f "${OUT_ENV}" ]; then cat "${OUT_ENV}"; rm -f "${OUT_ENV}"; fi
exit $code
"#,
        dir = quote(dir),
        exe = quote(exe),
    );
    std::fs::write(&program, script).map_err(|e| e.to_string())?;
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755))
        .map_err(|e| e.to_string())?;
    Ok(program)
}

#[cfg(windows)]
fn launcher(dir: &Path, exe: &Path) -> Result<PathBuf, String> {
    let program = dir.join("program.cmd");
    let script = format!(
        "@echo off\r\nsetlocal\r\nset /a i=0\r\n:args\r\nif \"%~1\"==\"\" goto run\r\n\
         set \"{ARG_ENV}%i%=%~1\"\r\nset /a i+=1\r\nshift\r\ngoto args\r\n:run\r\n\
         set {ARGC_ENV}=%i%\r\nset \"{DIR_ENV}={dir}\"\r\nset \"{OUT_ENV}={dir}\\out.txt\"\r\n\
         \"{exe}\" {TEST} --quiet --nocapture --test-threads 1 >nul\r\nset code=%errorlevel%\r\n\
         if exist \"%{OUT_ENV}%\" type \"%{OUT_ENV}%\" & del \"%{OUT_ENV}%\"\r\nexit /b %code%\r\n",
        dir = dir.display(),
        exe = exe.display(),
    );
    std::fs::write(&program, script).map_err(|e| e.to_string())?;
    Ok(program)
}

/// The stand-in's body: in a run that a launcher started, answer and exit; else nothing.
pub fn serve_if_asked() {
    let Some(dir) = std::env::var_os(DIR_ENV).map(PathBuf::from) else {
        return;
    };
    let (code, out) = match serve(&dir) {
        Ok(answer) => answer,
        Err(e) => {
            eprintln!("command player: {e}");
            (1, String::new())
        }
    };
    if let Some(file) = std::env::var_os(OUT_ENV) {
        let _ = std::fs::write(file, out);
    }
    std::process::exit(code);
}

fn serve(dir: &Path) -> Result<(i32, String), String> {
    let argc: usize = std::env::var(ARGC_ENV)
        .ok()
        .and_then(|n| n.parse().ok())
        .ok_or("no arguments were passed")?;
    let args: Vec<String> = (0..argc)
        .map(|i| std::env::var(format!("{ARG_ENV}{i}")).unwrap_or_default())
        .collect();
    let (plain, request) = split(&args)?;
    let run = json!({ "args": plain, "request": request });
    let mut runs = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("runs.jsonl"))
        .map_err(|e| e.to_string())?;
    std::io::Write::write_all(&mut runs, format!("{run}\n").as_bytes())
        .map_err(|e| e.to_string())?;
    let text = std::fs::read_to_string(dir.join("examples.json")).map_err(|e| e.to_string())?;
    let examples: Vec<Value> = serde_json::from_str(&text).map_err(|e| e.to_string())?;
    let forced = std::fs::read_to_string(dir.join("answer")).ok();
    let chosen = examples
        .iter()
        .find(|e| match &forced {
            Some(name) => e["name"] == name.trim(),
            None => e["example"]["args"] == json!(plain),
        })
        .map(|e| &e["example"])
        .ok_or_else(|| format!("no example answers {plain:?}"))?;
    let code = chosen["exit"].as_i64().unwrap_or(0) as i32;
    let out = match chosen.get("result") {
        Some(result) => format!("{result}\n"),
        None => String::new(),
    };
    Ok((code, out))
}

/// The arguments without `--json` and `--request FILE`, and the request read.
fn split(args: &[String]) -> Result<(Vec<String>, Value), String> {
    let mut plain = Vec::new();
    let mut request = Value::Null;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let file = match a.as_str() {
            "--json" => continue,
            "--request" => it.next().cloned().ok_or("--request needs a file")?,
            other => match other.strip_prefix("--request=") {
                Some(f) => f.to_owned(),
                None => {
                    plain.push(a.clone());
                    continue;
                }
            },
        };
        let mut text = String::new();
        match file.as_str() {
            "-" => std::io::stdin()
                .read_to_string(&mut text)
                .map(drop)
                .map_err(|e| e.to_string())?,
            f => text = std::fs::read_to_string(f).map_err(|e| format!("{f}: {e}"))?,
        }
        request = serde_json::from_str(&text).map_err(|e| format!("the request: {e}"))?;
    }
    Ok((plain, request))
}
