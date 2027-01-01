//! Check the formatter that roles would select, using the bridge login's PATH.
use crate::kit::Check;
use std::{ffi::OsStr, path::Path, process::Stdio, time::Duration};
use tokio::process::Command;

const SERIES: &str = env!("HGL_AI_RUST_SERIES");

pub(super) async fn check() -> Check {
    let path = std::env::var_os("PATH").unwrap_or_default();
    tokio::time::timeout(Duration::from_secs(3), check_with(&path, probe))
        .await
        .unwrap_or_else(|_| unavailable())
}

/// The check where a test plays the commands: only rustup is asked.
pub(super) fn check_played(played: &super::PlayedCommand) -> Check {
    match played(
        "rustup",
        &serde_json::json!(["run", SERIES, "rustfmt", "--version"]),
    ) {
        Ok(_) => Check::ok("rustfmt", format!("Rust {SERIES} through rustup")),
        Err(_) => unavailable(),
    }
}

pub(super) fn unavailable() -> Check {
    Check::warn(
        "rustfmt",
        format!("pinned Rust {SERIES} formatter did not run"),
        format!(
            "for the bridge login, stage Rust {SERIES} with rustfmt in toolchain/bin on PATH, \
             or put rustup on PATH and run rustup toolchain install {SERIES} --component rustfmt"
        ),
    )
}

async fn probe(program: &Path, args: &[&str]) -> Option<Vec<u8>> {
    let mut command = Command::new(program);
    super::nofile::keep(&mut command);
    let output = command
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .ok()?;
    output.status.success().then_some(output.stdout)
}

async fn check_with(path: &OsStr, run: impl AsyncFn(&Path, &[&str]) -> Option<Vec<u8>>) -> Check {
    // Match roles' first pinned distribution with a rustfmt file. If that
    // formatter is broken, roles will select it anyway, so report the warning.
    for bin in std::env::split_paths(path)
        .filter(|bin| bin.is_absolute() && bin.ends_with("toolchain/bin"))
    {
        let version = run(&bin.join("rustc"), &["--version"]).await;
        let formatter = bin.join("rustfmt");
        if version.as_deref().is_some_and(matches_series) && formatter.is_file() {
            return if run(&formatter, &["--version"]).await.is_some() {
                Check::ok("rustfmt", format!("Rust {SERIES} from toolchain/bin"))
            } else {
                unavailable()
            };
        }
    }
    if run(
        Path::new("rustup"),
        &["run", SERIES, "rustfmt", "--version"],
    )
    .await
    .is_some()
    {
        Check::ok("rustfmt", format!("Rust {SERIES} through rustup"))
    } else {
        unavailable()
    }
}

fn matches_series(version: &[u8]) -> bool {
    String::from_utf8_lossy(version)
        .split_whitespace()
        .nth(1)
        .is_some_and(|release| {
            release == SERIES
                || release
                    .strip_prefix(SERIES)
                    .is_some_and(|suffix| suffix.starts_with('.'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn selects_the_distribution_or_rustup_and_warns_when_the_selected_tool_fails() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("toolchain/bin");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(bin.join("rustfmt"), "").unwrap();

        for (release, distributed, rustup, expected) in [
            (format!("{SERIES}.2"), true, false, "toolchain/bin"),
            (format!("{SERIES}0"), true, true, "rustup"),
            ("0.0.0".to_owned(), false, false, "warn"),
            (SERIES.to_owned(), false, true, "warn"),
        ] {
            let check = check_with(bin.as_os_str(), async |program, args| {
                if program == bin.join("rustc") {
                    assert_eq!(args, ["--version"]);
                    Some(format!("rustc {release}").into_bytes())
                } else if program == bin.join("rustfmt") {
                    assert_eq!(args, ["--version"]);
                    distributed.then(Vec::new)
                } else {
                    assert_eq!(program, Path::new("rustup"));
                    assert_eq!(args, ["run", SERIES, "rustfmt", "--version"]);
                    rustup.then(Vec::new)
                }
            })
            .await;
            if expected == "warn" {
                assert_eq!(check, unavailable());
            } else {
                assert!(check.detail.ends_with(expected), "{check:?}");
                assert!(check.fix.is_none(), "{check:?}");
            }
        }
    }
}
