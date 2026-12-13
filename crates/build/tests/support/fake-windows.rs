//! Stand-ins for a Windows remote in `proxy.rs`, run from a `sh` shim as `ssh` or `scp`:
//! they read the PowerShell the proxy sends and act it out on this host. That PowerShell
//! runs the scripts as intended is checked only against a real Windows host. Built only
//! with `integration-tests`.
//!
//! - `checkout-ssh STATE ARGS...`: the checkout transport, with real Git for the bundle.
//!   Files in STATE inject its failures.
//! - `scp STATE ARGS...`: copies the bundle.
//! - `takeover-ssh WORK STUCK ARGS...`: the owner-marker, record, generation and Job
//!   Object protocol against WORK. STUCK lists the Job Objects that do not empty.

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use regex::Regex;

const RECEIVED: &str = "hgl-ai-powershell-stdin-received";

fn main() {
    let mut args = std::env::args().skip(1);
    let mode = args.next().unwrap_or_default();
    let state = PathBuf::from(args.next().expect("a state directory"));
    let code = match mode.as_str() {
        "checkout-ssh" => checkout_ssh(&state, &args.collect::<Vec<_>>()),
        "scp" => scp(&state, &args.collect::<Vec<_>>()),
        "takeover-ssh" => {
            let stuck = PathBuf::from(args.next().expect("the stuck jobs file"));
            takeover_ssh(&state, &stuck, &args.collect::<Vec<_>>())
        }
        other => panic!("no mode {other}"),
    };
    std::process::exit(code);
}

fn capture<'a>(pattern: &str, text: &'a str) -> Option<&'a str> {
    Regex::new(pattern)
        .unwrap()
        .captures(text)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str())
}

/// The script of `-EncodedCommand`: base64 of UTF-16LE.
fn encoded(command: &str) -> String {
    let word = command.split_whitespace().last().unwrap();
    let units: Vec<u16> = STANDARD
        .decode(word)
        .unwrap()
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| u16::from_le_bytes(*pair))
        .collect();
    String::from_utf16(&units).unwrap()
}

/// The base64 the bootstrap reads from stdin.
fn from_stdin() -> Vec<u8> {
    let mut text = String::new();
    std::io::stdin().read_to_string(&mut text).unwrap();
    text.retain(|c| !c.is_whitespace());
    STANDARD.decode(text).unwrap()
}

/// The single-quoted PowerShell strings of `line`.
fn quoted(line: &str) -> Vec<String> {
    Regex::new(r"'((?:''|[^'])*)'")
        .unwrap()
        .captures_iter(line)
        .map(|c| c[1].replace("''", "'"))
        .collect()
}

fn checkout_ssh(state: &Path, args: &[String]) -> i32 {
    let command = args.last().expect("a command");
    if command == "exit 0" {
        return 0;
    }
    let mut script = encoded(command);
    if script.contains("FromBase64String((@($input)") {
        assert!(args.iter().any(|a| a == "ControlPath=none"), "{args:?}");
        let no_ack = state.join("no-ack");
        if no_ack.exists() {
            std::fs::remove_file(no_ack).unwrap();
            std::fs::write(state.join("no-ack-pid"), std::process::id().to_string()).unwrap();
            loop {
                std::thread::park();
            }
        }
        let data = from_stdin();
        let length = capture(r"\$bytes.Length -ne (\d+)", &script).expect("a length check");
        assert_eq!(data.len().to_string(), length);
        let wrapper = String::from_utf8(data).unwrap();
        eprintln!("{RECEIVED}");
        if wrapper.contains("[IO.File]::WriteAllText(($rec + '.cancel.part')") {
            if state.join("fail-fence").exists() {
                return 1;
            }
            let record = capture(r"\$rec = '([^']+)'", &wrapper).expect("a record");
            std::fs::create_dir_all(Path::new(record).parent().unwrap()).unwrap();
            std::fs::write(format!("{record}.cancel.part"), "").unwrap();
            println!("missing=1 empty=0 killed=0");
            return 0;
        }
        script = capture(
            r"& \(\[ScriptBlock\]::Create\('((?:''|[^'])*)'\)\)",
            &wrapper,
        )
        .expect("a script block")
        .replace("''", "'");
        if script.contains("fenced-startup-test") {
            // The stdin bootstrap succeeded, but ownership changed before the payload.
            eprintln!("hgl-ai-fenced: owner 100.2 != 100.1");
            return 77;
        }
        if script.contains("quiet-startup-test") {
            let marker = capture(r"^\[Console\]::Error.WriteLine\('([^']+)'\)", &script).unwrap();
            eprintln!("{marker}");
            std::thread::sleep(Duration::from_secs(31));
            return 0;
        }
    }
    for line in script.lines() {
        if line.starts_with("git -C ") {
            return git(state, &quoted(line));
        }
        if line.starts_with("if (Test-Path -LiteralPath ") {
            return i32::from(!Path::new(&quoted(line)[0]).exists());
        }
        if line.starts_with("New-Item -ItemType Directory ") {
            std::fs::create_dir_all(&quoted(line)[0]).unwrap();
            return 0;
        }
        if line.starts_with("try { $root = Get-Item -LiteralPath ") {
            let path = PathBuf::from(&quoted(line)[0]);
            if path.is_dir() {
                std::fs::remove_dir_all(path).unwrap();
            } else if path.exists() {
                std::fs::remove_file(path).unwrap();
            }
            return 0;
        }
    }
    panic!("{script}");
}

fn git(state: &Path, argv: &[String]) -> i32 {
    let has = |word: &str| argv.iter().any(|a| a == word);
    let bundle = || argv.iter().any(|a| a.ends_with(".bundle"));
    if has("fetch") {
        assert!(
            has("--no-write-fetch-head") && has("protocol.file.allow=always") && bundle(),
            "{argv:?}"
        );
        if state.join("empty-import").exists() {
            return 0;
        }
    }
    if has("submodule") && has("update") {
        assert!(
            has("protocol.allow=never")
                && has("protocol.file.allow=always")
                && argv
                    .iter()
                    .any(|a| a.starts_with("submodule.") && a.ends_with(".bundle")),
            "{argv:?}"
        );
    }
    if has("HEAD^{commit}") && state.join("wrong-head").exists() {
        println!("{}", "f".repeat(40));
        return 0;
    }
    let status = Command::new("git").arg("-C").args(argv).status().unwrap();
    status.code().unwrap_or(1)
}

fn scp(state: &Path, args: &[String]) -> i32 {
    let [.., source, target] = args else {
        panic!("{args:?}");
    };
    let (_, dest) = target.split_once(':').expect("a remote target");
    if state.join("failed-copy").exists()
        || (dest.contains(".hgl-submodule-") && state.join("failed-submodule-copy").exists())
    {
        std::fs::write(dest, "partial").unwrap();
        eprintln!("copy failed");
        return 1;
    }
    std::fs::copy(source, dest).unwrap();
    0
}

/// The highest `owner/<locks>.<generation>` marker.
fn highest_owner(owners: &Path) -> String {
    let marker = Regex::new(r"^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$").unwrap();
    let Ok(entries) = std::fs::read_dir(owners) else {
        return String::new();
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let parts = marker.captures(&name)?;
            let key: (u64, u64) = (parts[1].parse().ok()?, parts[2].parse().ok()?);
            Some((key, name))
        })
        .max()
        .map_or_else(String::new, |(_, name)| name)
}

/// Exit 77, as the remote does, when `script` is fenced by a higher owner.
fn check_owner(owners: &Path, script: &str) {
    let fence = Regex::new(r"\$hi\s*-ne\s*(?:'([^']+)'|\$own)").unwrap();
    let Some(found) = fence.captures(script) else {
        return;
    };
    let own = found
        .get(1)
        .map(|m| m.as_str())
        .or_else(|| capture(r"\$own\s*=\s*'([^']+)'", script))
        .unwrap_or("");
    let highest = highest_owner(owners);
    if highest != own {
        eprintln!("hgl-ai-fenced: owner {highest} != {own}");
        std::process::exit(77);
    }
}

/// The names under `dir` that `keep` accepts.
fn names(dir: &Path, keep: impl Fn(&Path) -> bool) -> Vec<String> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| keep(&e.path()))
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect()
}

fn takeover_ssh(work: &Path, stuck: &Path, args: &[String]) -> i32 {
    let command = args.last().map_or("", String::as_str);
    if command == "exit 0" || !command.contains("-EncodedCommand") {
        return 0;
    }
    let boot = encoded(command);
    let script = if boot.contains("FromBase64String((@($input) -join ''))") {
        let script = String::from_utf8(from_stdin()).unwrap();
        eprintln!("{RECEIVED}");
        script
    } else {
        boot
    };
    let owners = work.join("owner");
    let value = |name: &str| capture(&format!(r"\${name}\s*=\s*'([^']+)'"), &script).unwrap();

    if script.contains("[IO.FileMode]::CreateNew") {
        let (own, instance) = (value("own"), value("inst"));
        std::fs::create_dir_all(&owners).unwrap();
        let marker = owners.join(own);
        match std::fs::File::create_new(&marker) {
            Ok(mut file) => writeln!(file, "{instance}").unwrap(),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if std::fs::read_to_string(&marker).map_or(true, |t| t.trim() != instance) {
                    eprintln!("hgl-ai-owner-exists: {own}");
                    return 78;
                }
            }
            Err(e) => panic!("{}: {e}", marker.display()),
        }
        check_owner(&owners, &script);
        return 0;
    }
    check_owner(&owners, &script);
    if script.contains("Write-Output ([HglJob]::TerminateAndProveEmpty(") {
        let job = capture(r"TerminateAndProveEmpty\('([^']+)'", &script).unwrap();
        let stuck = std::fs::read_to_string(stuck).unwrap_or_default();
        let empty = u8::from(!stuck.lines().any(|line| line == job));
        println!("empty={empty} killed=1");
    } else if script.contains("Write-Output ('GEN '") {
        if let Ok(generation) = std::fs::read_to_string(work.join("generation")) {
            println!("GEN {}", generation.lines().next().unwrap_or("").trim());
        }
        for entry in names(work, |_| true) {
            println!("ENTRY {entry}");
        }
    } else if script.contains("Write-Output ('DIR '") {
        let records = work.join("records");
        for dir in names(&records, Path::is_dir) {
            println!("DIR {dir}");
            for file in names(&records.join(&dir), Path::is_file) {
                println!("FILE {dir} {file}");
            }
        }
    } else if script.contains("[IO.File]::ReadAllBytes($p)") {
        print!("{}", std::fs::read_to_string(value("p")).unwrap());
    } else if script.contains("[IO.Directory]::Delete($p, $false)") {
        let _ = std::fs::remove_dir(value("p"));
    } else if script.contains("[IO.File]::Delete($p)") {
        let _ = std::fs::remove_file(value("p"));
    } else if script.contains("generation.") && script.contains("[IO.File]::Move(") {
        if work.join("fail-generation-write").is_file() {
            return 1;
        }
        let generation = capture(r#"WriteAllText\([^,]+,\s*"(\d+)`n""#, &script).unwrap();
        std::fs::create_dir_all(work).unwrap();
        std::fs::write(work.join("generation"), format!("{generation}\n")).unwrap();
    } else if script.contains("[HglJob]::CreateAndJoin")
        && let Some(dir) = capture(
            r"New-Item -ItemType Directory -Force -Path ''([^']+)''",
            &script,
        )
    {
        std::fs::create_dir_all(dir).unwrap();
    }
    0
}
