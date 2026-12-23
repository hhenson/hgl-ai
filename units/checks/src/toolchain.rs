//! The `rust-floor` rule of `units` (hgl-ai#3907): the tree states the oldest Rust that a
//! gate runs on, in `units/checks/rust-floor`, and the host that judges it has that Rust or
//! a newer one. It is a floor and no pin: nothing chooses or installs a toolchain.
//!
//! The file is the setting. It holds one version, `N.N.N` or `N.N`, beside `#` comments,
//! and is read at each run. A file that states no version is refused, so `main` keeps the
//! last good one. A tree without the file has no floor. The floor and the host's version
//! are in the run's output.

use std::{path::Path, process::Command};

use anyhow::{Context, Result, anyhow, bail};
use serde_json::json;

use crate::{
    finding::{Finding, Report},
    source::Source,
};

const FLOOR: &str = "units/checks/rust-floor";
const RULE: &str = "rust-floor";

/// A version by its numbers, and whether it is a release: a `-beta` or a `-nightly` is
/// older than the release of the same numbers.
type Version = (u64, u64, u64, bool);

fn version(text: &str) -> Option<Version> {
    let (numbers, release) = match text.split_once('-') {
        Some((numbers, _)) => (numbers, false),
        None => (text, true),
    };
    let mut parts = numbers.split('.').map(|part| {
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse::<u64>().ok())
            .flatten()
    });
    let major = parts.next()??;
    let minor = parts.next()??;
    let patch = match parts.next() {
        Some(patch) => patch?,
        None => 0,
    };
    parts
        .next()
        .is_none()
        .then_some((major, minor, patch, release))
}

/// The one version that the file states, and its line.
fn stated(text: &str) -> Result<(usize, &str), String> {
    let mut lines = text
        .lines()
        .enumerate()
        .map(|(at, line)| (at + 1, line.trim()))
        .filter(|(_, line)| !line.is_empty() && !line.starts_with('#'));
    let Some((at, value)) = lines.next() else {
        return Err("states no version".into());
    };
    if lines.next().is_some() {
        return Err("states more than one version".into());
    }
    match version(value) {
        Some((.., true)) => Ok((at, value)),
        _ => Err(format!(
            "not a release version, N.N.N or N.N: {:?}",
            value.chars().take(40).collect::<String>()
        )),
    }
}

/// The `release` that `rustc -vV` names, of the compiler that the host's cargo runs in
/// `root`: `RUSTC` where it is set, else `rustc` of the path.
pub fn host_rustc(root: Option<&Path>) -> Result<String> {
    let program = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let mut command = Command::new(&program);
    command.arg("-vV");
    if let Some(root) = root {
        command.current_dir(root);
    }
    let out = command
        .output()
        .with_context(|| format!("{} -vV", program.to_string_lossy()))?;
    if !out.status.success() {
        bail!(
            "{} -vV: {}",
            program.to_string_lossy(),
            String::from_utf8_lossy(&out.stderr).trim_end()
        );
    }
    release(&String::from_utf8_lossy(&out.stdout))
}

fn release(verbose: &str) -> Result<String> {
    verbose
        .lines()
        .find_map(|line| line.strip_prefix("release: "))
        .map(|release| release.trim().to_owned())
        .ok_or_else(|| anyhow!("rustc -vV names no release"))
}

/// Judge the host against the tree's floor. `rustc` is asked only where there is one.
pub fn check(
    head: &dyn Source,
    rustc: &dyn Fn() -> Result<String>,
    out: &mut Report,
) -> Result<()> {
    let Some(text) = head.read(FLOOR)? else {
        return Ok(());
    };
    let (at, floor) = match stated(&text) {
        Ok(stated) => stated,
        Err(message) => {
            out.push(Finding::new(RULE, FLOOR, message));
            return Ok(());
        }
    };
    let have = rustc()?;
    let (Some(want), Some(got)) = (version(floor), version(&have)) else {
        bail!("rustc names the release {have:?}, which is no version");
    };
    out.set("rust_floor", json!(floor));
    out.set("rustc", json!(have));
    out.note(format!("rust floor {floor}; this host has rustc {have}"));
    if got < want {
        out.push(
            Finding::new(
                RULE,
                FLOOR,
                format!(
                    "rustc {have} on this host is older than the floor {floor}: update the \
                     host's toolchain"
                ),
            )
            .at(at),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::Mem;

    /// The repository's own floor: the gate of this unit fails where it is gone or bad.
    #[test]
    fn the_repository_states_a_floor() {
        assert!(stated(include_str!("../rust-floor")).is_ok());
    }

    /// The findings, each as rule, line and message; and whether `rustc` was asked.
    type Judged = (Vec<(&'static str, Option<usize>, String)>, bool);

    fn judged(file: &str, host: &str) -> Judged {
        let asked = std::cell::Cell::new(false);
        let mut out = Report::new("units");
        check(
            &Mem::new([(FLOOR, file)]),
            &|| {
                asked.set(true);
                Ok(host.to_owned())
            },
            &mut out,
        )
        .unwrap();
        let found = out
            .findings()
            .iter()
            .map(|f| (f.rule, f.line, f.message.clone()))
            .collect();
        (found, asked.get())
    }

    #[test]
    fn a_host_below_the_floor_is_refused_and_a_newer_one_passes() {
        let file = "# a floor\n\n1.100.0\n";
        for host in ["1.100.0", "1.100.1", "1.101.0-nightly", "2.0.0"] {
            assert_eq!(judged(file, host).0, [], "{host}");
        }
        // By numbers, not by text: 1.98 is below 1.100.
        for host in ["1.98.1", "1.99.9", "1.100.0-beta.2", "0.200.0"] {
            let (found, _) = judged(file, host);
            assert_eq!(found.len(), 1, "{host}");
            assert_eq!((found[0].0, found[0].1), (RULE, Some(3)), "{host}");
            assert!(found[0].2.contains(host), "{}", found[0].2);
        }
        assert_eq!(judged("1.98\n", "1.98.0").0, []);
    }

    #[test]
    fn a_floor_that_is_no_version_is_refused_without_asking_rustc() {
        for file in [
            "",
            "# only a comment\n",
            "stable\n",
            "1\n",
            "1.2.3.4\n",
            "1..0\n",
            "+1.2\n",
            "1.100.0-nightly\n",
            "1.100.0\n1.101.0\n",
        ] {
            let (found, asked) = judged(file, "1.100.0");
            assert_eq!(found.len(), 1, "{file:?}");
            assert_eq!(found[0].0, RULE, "{file:?}");
            assert!(!asked, "{file:?}");
        }
    }

    #[test]
    fn a_tree_without_the_file_has_no_floor() {
        let mut out = Report::new("units");
        check(&Mem::default(), &|| bail!("not asked"), &mut out).unwrap();
        assert_eq!(out.findings(), []);
    }

    #[test]
    fn a_host_whose_compiler_cannot_be_read_is_not_judged() {
        let head = Mem::new([(FLOOR, "1.100.0\n")]);
        let mut out = Report::new("units");
        assert!(check(&head, &|| bail!("no rustc"), &mut out).is_err());
        assert!(check(&head, &|| Ok("unknown".into()), &mut out).is_err());
        assert_eq!(
            release("rustc 1.98.1\nhost: x\nrelease: 1.98.1\n").unwrap(),
            "1.98.1"
        );
        assert!(release("rustc 1.98.1\n").is_err());
    }
}
