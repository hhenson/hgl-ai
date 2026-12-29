//! Probe the formatter that roles can use for this release's pinned Rust.
use kit::Check;
use std::{ffi::OsStr, path::PathBuf, process::Stdio, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};

const NAME: &str = "formatter";
const LIMIT: Duration = Duration::from_secs(5);

pub(super) fn unavailable() -> Check {
    let fix = if cfg!(target_os = "macos") {
        "install the pinned Rust distribution with rustfmt in the bridge login's toolchain directory and restart the bridge with toolchain/bin on PATH"
    } else {
        "install the pinned Rust toolchain with the rustfmt component for the bridge login and make rustup or the distribution's toolchain/bin available on PATH"
    };
    Check::warn(NAME, "cannot run rustfmt for the pinned Rust toolchain", fix)
}

pub(super) async fn check() -> Check {
    let pin = include_str!("../../../rust-toolchain.toml");
    let channel = pin
        .lines()
        .find_map(|line| line.strip_prefix("channel = \"")?.strip_suffix('"'));
    let Some(channel) = channel else {
        return unavailable();
    };
    let path = std::env::var_os("PATH").unwrap_or_default();
    if tokio::time::timeout(LIMIT, available(channel, &path, version))
        .await
        .unwrap_or(false)
    {
        Check::ok(NAME, format!("rustfmt runs for Rust {channel}"))
    } else {
        unavailable()
    }
}

async fn available(
    channel: &str,
    path: &OsStr,
    mut version: impl AsyncFnMut(PathBuf, Vec<&str>) -> Option<String>,
) -> bool {
    // Use the same distribution selection as the turn-end formatter in roles.
    for bin in std::env::split_paths(path)
        .filter(|dir| dir.is_absolute() && dir.ends_with("toolchain/bin"))
    {
        let fmt = bin.join("rustfmt");
        let rust = version(bin.join("rustc"), vec!["--version"]).await;
        if rust.as_deref().is_some_and(|output| {
            output.split_whitespace().nth(1).is_some_and(|v| {
                v == channel
                    || v.strip_prefix(channel)
                        .is_some_and(|rest| rest.starts_with('.'))
            })
        }) && fmt.is_file()
        {
            return version(fmt, vec!["--version"]).await.is_some();
        }
    }
    version("rustup".into(), vec!["run", channel, "rustfmt", "--version"])
        .await
        .is_some()
}

async fn version(program: PathBuf, args: Vec<&str>) -> Option<String> {
    let mut child = Command::new(program)
        .args(args)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let mut output = Vec::new();
    child
        .stdout
        .take()?
        .take(4096)
        .read_to_end(&mut output)
        .await
        .ok()?;
    if output.len() == 4096 || !child.wait().await.ok()?.success() {
        return None;
    }
    String::from_utf8(output).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn matching_distribution_must_run_its_own_formatter() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("toolchain/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("rustfmt"), "").unwrap();
        for works in [false, true] {
            let available = available("1.100", bin.as_os_str(), async |program, args| {
                assert_eq!(args, ["--version"]);
                if program == bin.join("rustc") {
                    return Some("rustc 1.100.1 (example)".into());
                }
                assert_eq!(program, bin.join("rustfmt"));
                works.then(String::new)
            })
            .await;
            assert_eq!(available, works);
        }
    }

    #[tokio::test]
    async fn other_rust_series_checks_the_pinned_rustup_channel() {
        let home = tempfile::tempdir().unwrap();
        let bin = home.path().join("toolchain/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("rustfmt"), "").unwrap();
        assert!(
            available("1.100", bin.as_os_str(), async |program, args| {
                if program == bin.join("rustc") {
                    return Some("rustc 1.1000.1 (example)".into());
                }
                assert_eq!(program, PathBuf::from("rustup"));
                assert_eq!(args, ["run", "1.100", "rustfmt", "--version"]);
                Some("rustfmt 1.0.0-stable".into())
            })
            .await
        );
    }
}
