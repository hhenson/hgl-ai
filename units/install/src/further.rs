//! The owner installs a verified copy as hgl-v3-seat. The sudo caller
//! chooses neither the target home, command path nor request file paths.
use crate::{
    client::service_path,
    files,
    refusal::{Cause, Found, Part, Told, above, known, look, part},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{adaptor::binding::account_ok, hub::new_id};
use std::{
    ffi::{CStr, OsString},
    fs::{self, File},
    io::{self, BufRead, Read, Write},
    os::unix::{
        ffi::OsStrExt,
        fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        process::CommandExt,
    },
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

/// What the helper's own line on stderr begins with. Its two codes follow, and then their text
/// for a person who called it.
const REFUSED: &str = "hgl-v3-seat: refused ";

fn words(part: Part, cause: Cause) -> String {
    format!("{}: {}", part.text(), cause.text())
}

/// The one line that the helper says of its own failure.
fn refusal(e: &anyhow::Error) -> String {
    let (part, cause) = known(e);
    let text = words(part, cause);
    format!("{REFUSED}{} {}: {text}", part.code(), cause.code())
}

/// What the codes of such a line of `stderr` mean, for the login that called the helper. The
/// text there can be anybody's, so none of it is passed on.
pub(crate) fn heard(stderr: &str) -> Option<String> {
    let line = stderr.lines().find_map(|line| line.strip_prefix(REFUSED))?;
    let (codes, _) = line.split_once(':')?;
    let (part, cause) = codes.split_once(' ')?;
    Some(words(Part::of_code(part)?, Cause::of_code(cause)?))
}

fn passwd_home(uid: u32) -> Result<PathBuf> {
    let mut buf = vec![0u8; 65536];
    let mut pwd = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    // SAFETY: the passwd record and buffer live through the path copy.
    let home = unsafe {
        ensure!(
            libc::getpwuid_r(
                uid,
                pwd.as_mut_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                &mut found
            ) == 0
                && found == pwd.as_mut_ptr()
                && !(*found).pw_dir.is_null(),
            Told::from(Cause::User)
        );
        PathBuf::from(std::ffi::OsStr::from_bytes(
            CStr::from_ptr((*found).pw_dir).to_bytes(),
        ))
    };
    let real = crate::refusal::real_home(&home, "invalid account home");
    part(Part::Home, real)?;
    let parents = above(&home, Path::new("/"), 0, "unprotected home parent");
    part(Part::Above, parents)?;
    Ok(home)
}

pub(crate) fn target(home: &Path, runtime: &str, turn: bool) -> Result<Command> {
    ensure!(
        matches!(runtime, "claude" | "agy" | "kimi" | "codex"),
        Told::from(Cause::Runtime)
    );
    let root = part(Part::Home, files::directory(home, false))?;
    let bin = files::child_dir(&root, &home.join("bin"), false);
    part(Part::Bin, bin)?;
    let settings = files::read_at(&root, &home.join("host.toml"), 1 << 20);
    part(Part::Settings, settings)?;
    let (program, about) = if turn {
        ("confined-turn".to_string(), Part::Turn)
    } else {
        (format!("seat-{runtime}"), Part::Seat)
    };
    let path = home.join("bin").join(program);
    let m = part(about, look(&path))?;
    let found = Found::new(&m).file().owner(root.metadata()?.uid());
    let found = found.exactly(0o700).one_link();
    part(about, found.accept("unsafe executable", &path))?;
    let mut cmd = Command::new(path);
    cmd.env_clear()
        .current_dir(home)
        .env("HOME", home)
        .env("PATH", service_path(home))
        .env("HGL_AI_HOST_FILE", home.join("host.toml"));
    // The helper, login, handover files and usage stay private. Only
    // confined-turn needs group write for the shared worktree.
    // SAFETY: umask is async-signal-safe and runs only in the exec child.
    unsafe {
        cmd.pre_exec(move || {
            libc::umask(if turn { 0o007 } else { 0o077 });
            Ok(())
        });
    }
    if turn {
        cmd.arg(runtime);
    }
    Ok(cmd)
}

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A failure is one line on stderr, which the caller's login may read.
pub fn run() -> ExitCode {
    serve().unwrap_or_else(|e| {
        let _ = writeln!(io::stderr(), "{}", refusal(&e));
        ExitCode::FAILURE
    })
}

fn serve() -> Result<ExitCode> {
    // SAFETY: single-threaded helper before any other work.
    let uid = unsafe {
        libc::umask(0o077);
        libc::geteuid()
    };
    ensure!(uid != 0, Told::from(Cause::Root));
    let args = utf8(std::env::args_os().skip(1))?;
    let home = passwd_home(uid)?;
    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
    let (runtime, words) = words.split_first().context(Told::from(Cause::Runtime))?;
    let mut cmd = target(&home, runtime, words.first() == Some(&"run"))?;
    match words {
        ["places", name] => {
            target(&home, runtime, true)?;
            // Same creation mask as the turn. No other work follows this probe.
            unsafe {
                libc::umask(0o007);
            }
            crate::places::probe(name)?;
            return Ok(ExitCode::SUCCESS);
        }
        ["describe", "--json"] | ["run", ..] => return start(cmd.args(words)),
        ["usage", "--account", name, "--json"] if account_ok(name) => {
            return start(cmd.args(words));
        }
        _ => (),
    }
    let mut input = io::stdin().lock();
    let done = request(&home, &mut cmd, words, &mut input, &mut io::stdout());
    part(Part::Request, done)
}

/// The words of a call. One that is not text is refused, and not shown.
fn utf8(args: impl Iterator<Item = OsString>) -> Result<Vec<String>> {
    args.map(|arg| {
        let word = arg.into_string();
        word.map_err(|_| Told::from(Cause::Encoding).into())
    })
    .collect()
}

/// Become `cmd`. It returns only where that fails.
fn start(cmd: &mut Command) -> Result<ExitCode> {
    part(Part::Start, Err(cmd.exec()))
}

fn payload(home: &Path, words: &[&str], input: &mut impl BufRead) -> Result<serde_json::Value> {
    match words {
        ["login", name, by @ ("device" | "pasted")] if account_ok(name) => {
            let root = files::directory(home, false)?;
            let at = home.join("logins");
            let logins = files::child_dir(&root, &at, false)?;
            files::child_dir(&logins, &at.join(name), true)?;
            Ok(serde_json::json!({"account":name,"by":by}))
        }
        [
            "export" | "accepts" | "import" | "where" | "forget",
            "--request",
            "-",
            "--json",
        ] => {
            let mut line = vec![];
            input.take(1 << 20).read_until(b'\n', &mut line)?;
            ensure!(line.len() < 1 << 20, Told::from(Cause::Large));
            let value = serde_json::from_slice::<serde_json::Value>(&line);
            // The parser's own text can quote the input.
            let value = value.map_err(|_| Told::from(Cause::Json))?;
            ensure!(value.is_object(), Told::from(Cause::Object));
            Ok(value)
        }
        _ => anyhow::bail!(Told::from(Cause::Operation)),
    }
}

fn request(
    home: &Path,
    cmd: &mut Command,
    words: &[&str],
    input: &mut impl BufRead,
    output: &mut impl Write,
) -> Result<ExitCode> {
    let path = home.join(format!(".handover-{}", new_id()));
    fs::DirBuilder::new().mode(0o700).create(&path)?;
    let dir = Temporary(path);
    let bundle = dir.0.join("bundle");
    let mut payload = payload(home, words, input)?;
    // A session travels over the pipes, never through a caller-chosen
    // path. Only the adaptor sees the private path in its request.
    let limit = 256 << 20;
    if words[0] == "import" {
        let mut file = File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&bundle)?;
        ensure!(
            io::copy(&mut input.take(limit + 1), &mut file)? <= limit,
            Told::from(Cause::Large)
        );
        payload["in"] = serde_json::json!(bundle);
    } else if words[0] == "export" {
        payload["out"] = serde_json::json!(bundle);
    }
    let file = dir.0.join("request");
    let mut request = File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&file)?;
    serde_json::to_writer(&mut request, &payload)?;
    drop(request);
    let status = cmd
        .args([words[0], "--request"])
        .arg(file)
        .arg("--json")
        .status()?;
    if status.success() && words[0] == "export" {
        export(&bundle, limit, output)?;
    }
    Ok(ExitCode::from(status.code().unwrap_or(1) as u8))
}

/// Pass on what the adaptor left in `bundle`.
fn export(bundle: &Path, limit: u64, output: &mut impl Write) -> Result<()> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(bundle)
        .with_context(|| format!("cannot open the export {}", bundle.display()))?;
    let m = file.metadata()?;
    let found = Found::new(&m).file().one_link().at_most(limit);
    found.accept("invalid export", bundle)?;
    io::copy(&mut file.take(limit), output)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::refusal::tests::{chmod, file, place, why};

    #[test]
    fn the_caller_reads_which_check_failed_and_nothing_private() {
        let (_dir, home, _) = place();
        let refused = |part: Part, cause: Cause| {
            let line = refusal(&target(&home, "codex", false).unwrap_err());
            let text = words(part, cause);
            assert_eq!(
                line,
                format!("{REFUSED}{} {}: {text}", part.code(), cause.code())
            );
            assert_eq!(heard(&line), Some(text));
        };
        let (bin, config) = (home.join("bin"), home.join("host.toml"));
        let program = bin.join("seat-codex");
        chmod(&home, 0o750);
        refused(Part::Home, Cause::Mode);
        chmod(&home, 0o700);
        refused(Part::Bin, Cause::Missing);
        fs::create_dir(&bin).unwrap();
        chmod(&bin, 0o755);
        refused(Part::Bin, Cause::Mode);
        chmod(&bin, 0o700);
        file(&config, "s3cret", 0o644);
        refused(Part::Settings, Cause::Mode);
        file(&config, "", 0o600);
        refused(Part::Settings, Cause::Empty);
        file(&config, "s3cret", 0o600);
        refused(Part::Seat, Cause::Missing);
        file(&program, "", 0o755);
        refused(Part::Seat, Cause::Mode);
        let other = refusal(&target(&home, "s3cret", false).unwrap_err());
        assert_eq!(
            other,
            "hgl-v3-seat: refused call runtime: the call: its runtime is missing or not supported"
        );
    }

    #[test]
    fn a_malformed_request_is_refused_without_its_text() {
        let (_dir, home, _) = place();
        let said = |words: &[&str], line: &[u8]| {
            let done = payload(&home, words, &mut &*line);
            let e = part(Part::Request, done).unwrap_err();
            assert!(!format!("{e:#}").contains("s3cret"));
            known(&e)
        };
        let export = ["export", "--request", "-", "--json"];
        for (line, cause) in [
            (&b"{\"s3cret\": s3cret\n"[..], Cause::Json),
            (b"\"s3cret\xff\"\n", Cause::Json),
            (b"", Cause::Json),
            (b"\"s3cret\"\n", Cause::Object),
        ] {
            assert_eq!(said(&export, line), (Part::Request, cause));
        }
        assert_eq!(said(&["s3cret"], b""), (Part::Request, Cause::Operation));
    }

    #[test]
    fn a_word_that_is_no_text_is_refused_and_not_shown() {
        use std::os::unix::ffi::OsStringExt;
        let call = |last: &[u8]| {
            let words = [b"codex".to_vec(), last.to_vec()];
            utf8(words.into_iter().map(OsString::from_vec))
        };
        assert_eq!(call(b"run").unwrap(), ["codex", "run"]);
        assert_eq!(
            refusal(&call(b"s3cret\xff").unwrap_err()),
            "hgl-v3-seat: refused call encoding: the call: it has a word that is not UTF-8"
        );
    }

    #[test]
    fn only_codes_of_the_closed_sets_are_heard_and_no_text() {
        let text = Some("bin of the account home: its mode is wrong".to_owned());
        for line in [
            "hgl-v3-seat: refused bin mode: s3cret",
            "hgl-v3-seat: refused bin mode:",
            "sudo: s3cret\nhgl-v3-seat: refused bin mode: x\ns3cret",
        ] {
            assert_eq!(heard(line), text, "{line}");
        }
        for line in [
            "",
            "sudo: a password is required",
            "x hgl-v3-seat: refused bin mode: x",
            "hgl-v3-seat: refused: bin: s3cret",
            "hgl-v3-seat: refused bin mode",
            "hgl-v3-seat: refused bin s3cret: x",
            "hgl-v3-seat: refused s3cret mode: x",
            "hgl-v3-seat: refused bin mode s3cret: x",
        ] {
            assert_eq!(heard(line), None, "{line}");
        }
        // The text of an error that is not made for it stays here.
        assert!(!refusal(&anyhow::anyhow!("s3cret")).contains("s3cret"));
    }

    #[test]
    fn a_refused_program_of_a_seat_is_named_with_what_is_wrong() {
        let (_dir, home, _) = place();
        fs::create_dir(home.join("bin")).unwrap();
        chmod(&home.join("bin"), 0o700);
        file(&home.join("host.toml"), "x", 0o600);
        let path = home.join("bin/seat-codex");
        file(&path, "", 0o755);
        assert_eq!(
            why(target(&home, "codex", false)),
            format!(
                "unsafe executable {}: its mode is 0755, not 0700",
                path.display()
            )
        );
        chmod(&path, 0o700);
        target(&home, "codex", false).unwrap();
    }

    #[test]
    fn a_refused_export_is_named_with_what_is_wrong() {
        let (_dir, root, _) = place();
        let bundle = root.join("bundle");
        let at = bundle.display();
        let gone = why(export(&bundle, 4, &mut vec![]));
        assert!(
            gone.starts_with(&format!("cannot open the export {at}: "))
                && gone.contains("os error 2"),
            "{gone}"
        );
        file(&bundle, "text", 0o600);
        let mut out = vec![];
        export(&bundle, 4, &mut out).unwrap();
        assert_eq!(out, b"text");
        fs::hard_link(&bundle, root.join("second")).unwrap();
        let mut out = vec![];
        assert_eq!(
            why(export(&bundle, 3, &mut out)),
            format!(
                "invalid export {at}: it has 2 hard links, not 1, and it has 4 bytes, more than 3"
            )
        );
        fs::remove_file(&bundle).unwrap();
        fs::create_dir(&bundle).unwrap();
        let said = why(export(&bundle, u64::MAX, &mut out));
        assert_eq!(said, format!("invalid export {at}: it is no plain file"));
        assert!(out.is_empty());
    }
}

crate::integration_items!("src_further.rs");
