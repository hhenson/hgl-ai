//! The owner installs a verified copy as hgl-v3-seat. The sudo caller
//! chooses neither the target home, command path nor request file paths.
use crate::{
    client::service_path,
    files,
    refusal::{Found, above, look},
};
use anyhow::{Context, Result, ensure};
use hgl_ai_kit::{adaptor::binding::account_ok, hub::new_id};
use std::{
    ffi::CStr,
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
            "no target user"
        );
        PathBuf::from(std::ffi::OsStr::from_bytes(
            CStr::from_ptr((*found).pw_dir).to_bytes(),
        ))
    };
    crate::refusal::real_home(&home, "invalid account home")?;
    above(&home, Path::new("/"), 0, "unprotected home parent")?;
    Ok(home)
}

pub(crate) fn target(home: &Path, runtime: &str, turn: bool) -> Result<Command> {
    ensure!(
        matches!(runtime, "claude" | "agy" | "kimi" | "codex"),
        "unsupported runtime"
    );
    let root = files::directory(home, false)?;
    files::child_dir(&root, &home.join("bin"), false)?;
    files::read_at(&root, &home.join("host.toml"), 1 << 20)?;
    let program = if turn {
        "confined-turn".to_string()
    } else {
        format!("seat-{runtime}")
    };
    let path = home.join("bin").join(program);
    let m = look(&path)?;
    let found = Found::new(&m).file().owner(root.metadata()?.uid());
    let found = found.exactly(0o700).one_link();
    found.accept("unsafe executable", &path)?;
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

pub fn run() -> Result<ExitCode> {
    // SAFETY: single-threaded helper before any other work.
    let uid = unsafe {
        libc::umask(0o077);
        libc::geteuid()
    };
    ensure!(uid != 0, "refuse root");
    let home = passwd_home(uid)?;
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let words = args.iter().map(String::as_str).collect::<Vec<_>>();
    let (runtime, words) = words.split_first().context("runtime")?;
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
        ["describe", "--json"] | ["run", ..] => return Err(cmd.args(words).exec().into()),
        ["usage", "--account", name, "--json"] if account_ok(name) => {
            return Err(cmd.args(words).exec().into());
        }
        _ => (),
    }
    let mut input = io::stdin().lock();
    request(&home, &mut cmd, words, &mut input, &mut io::stdout())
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
    let mut payload = match words {
        ["login", name, by @ ("device" | "pasted")] if account_ok(name) => {
            let root = files::directory(home, false)?;
            let at = home.join("logins");
            let logins = files::child_dir(&root, &at, false)?;
            files::child_dir(&logins, &at.join(name), true)?;
            serde_json::json!({"account":name,"by":by})
        }
        [
            "export" | "accepts" | "import" | "where" | "forget",
            "--request",
            "-",
            "--json",
        ] => {
            let mut line = vec![];
            input.take(1 << 20).read_until(b'\n', &mut line)?;
            ensure!(line.len() < 1 << 20, "request too large");
            let value: serde_json::Value = serde_json::from_slice(&line)?;
            ensure!(value.is_object(), "invalid request");
            value
        }
        _ => anyhow::bail!("unsupported operation"),
    };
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
            "oversized import"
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
