//! The owner installs a verified copy as hgl-v3-seat. The sudo caller
//! chooses neither the target home, command path nor request file paths.
use crate::{client::service_path, files};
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
    ensure!(
        home.is_absolute() && home.canonicalize()? == home && !home.to_string_lossy().contains(':'),
        "invalid account home"
    );
    for dir in home.ancestors().skip(1) {
        let m = dir.symlink_metadata()?;
        ensure!(
            m.is_dir() && m.uid() == 0 && m.mode() & 0o022 == 0,
            "unprotected home parent"
        );
    }
    Ok(home)
}

pub(crate) fn target(home: &Path, runtime: &str, turn: bool) -> Result<Command> {
    ensure!(
        matches!(runtime, "claude" | "agy" | "kimi" | "codex"),
        "unsupported runtime"
    );
    let root = files::directory(home, false)?;
    files::child_dir(&root, "bin", false)?;
    files::read_at(&root, "host.toml", 1 << 20)?;
    let program = if turn {
        "confined-turn".to_string()
    } else {
        format!("seat-{runtime}")
    };
    let path = home.join("bin").join(program);
    let m = path.symlink_metadata()?;
    ensure!(
        m.is_file()
            && m.uid() == root.metadata()?.uid()
            && m.mode() & 0o7777 == 0o700
            && m.nlink() == 1,
        "unsafe executable"
    );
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
            let logins = files::child_dir(&root, "logins", false)?;
            files::child_dir(&logins, name, true)?;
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
        let file = File::options()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(bundle)?;
        let m = file.metadata()?;
        ensure!(
            m.is_file() && m.nlink() == 1 && m.len() <= limit,
            "invalid export"
        );
        io::copy(&mut file.take(limit), output)?;
    }
    Ok(ExitCode::from(status.code().unwrap_or(1) as u8))
}

#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn handover_uses_private_files_and_target_owned_commands() -> Result<()> {
        let temp = OwnedDir::new("further")?;
        let home = temp.path().canonicalize()?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        for dir in ["bin", "logins"] {
            files::directory(&home.join(dir), true)?;
        }
        let put = |path: &str, body: &str, mode| -> Result<()> {
            fs::write(home.join(path), body)?;
            fs::set_permissions(home.join(path), fs::Permissions::from_mode(mode))?;
            Ok(())
        };
        put("host.toml", "fixture", 0o600)?;
        put("bin/confined-turn", "#!/bin/sh\nexit 0\n", 0o700)?;
        put(
            "bin/seat-claude",
            r#"#!/bin/sh
set -eu
[ "$HOME" = "$PWD" ]
[ "$HGL_AI_HOST_FILE" = "$HOME/host.toml" ]
[ "$2" = --request ] && [ "$4" = --json ] || exit 1
dir=$(dirname "$3")
[ "$(dirname "$dir")" = "$HOME" ]
case "$1" in
    export) grep -Fq "$dir/bundle" "$3"; printf transfer > "$dir/bundle" ;;
    import) grep -Fq "$dir/bundle" "$3"; [ "$(cat "$dir/bundle")" = transfer ] ;;
    login) [ -d logins/selected ] ;;
    where|accepts|forget) grep -Fq selected "$3" ;;
    *) exit 1 ;;
esac
"#,
            0o700,
        )?;
        assert_eq!(
            target(&home, "claude", true)?.get_program(),
            home.join("bin/confined-turn")
        );
        for verb in ["login", "accepts", "export", "import", "where", "forget"] {
            let mut cmd = target(&home, "claude", false)?;
            let mut output = vec![];
            let args = if verb == "login" {
                vec![verb, "selected", "pasted"]
            } else {
                vec![verb, "--request", "-", "--json"]
            };
            let mut input =
                &b"{\"account\":\"selected\",\"in\":\"host.toml\",\"out\":\"host.toml\"}\ntransfer"
                    [..];
            assert_eq!(
                request(&home, &mut cmd, &args, &mut input, &mut output)?,
                ExitCode::SUCCESS
            );
            if verb == "export" {
                assert_eq!(output, b"transfer");
            }
            assert_eq!(fs::read(home.join("host.toml"))?, b"fixture");
            assert!(!fs::read_dir(&home)?.any(|e| {
                e.unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".handover-")
            }));
        }
        let mut cmd = target(&home, "claude", false)?;
        assert!(
            request(
                &home,
                &mut cmd,
                &["export", "--request", "host.toml", "--json"],
                &mut io::empty(),
                &mut vec![]
            )
            .is_err()
        );
        assert!(target(&home, "../bin/seat-claude", false).is_err());
        let exe = home.join("bin/seat-claude");
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o770))?;
        assert!(target(&home, "claude", false).is_err());
        fs::remove_file(&exe)?;
        symlink(home.join("bin/confined-turn"), &exe)?;
        assert!(target(&home, "claude", false).is_err());
        fs::set_permissions(&home, fs::Permissions::from_mode(0o770))?;
        assert!(target(&home, "claude", true).is_err());
        Ok(())
    }
}
