//! Artifact version from the first-parent history of the unit.
use anyhow::Result;

/// A log of the commits whose change of a path counts on main.
const LOG: [&str; 3] = ["log", "--first-parent", "-m"];

/// The last commit of `rev`'s first parents that changed `dir`. For a unit, a commit
/// of the kit that only refreshed the unit's lock does not count: its landing builds
/// no artifact, so a release would wait for one for good (hgl-ai#2689).
pub(crate) fn version_at(
    dir: &str,
    rev: &str,
    git: impl Fn(&[&str]) -> Result<String>,
) -> Result<String> {
    let last = |of: &[&str]| git(&[&LOG[..], &["--format=%H", "-1", rev, "--"], of].concat());
    let version = last(&[dir])?;
    crate::check_head(&version)?;
    if !dir.starts_with("units/") {
        return Ok(version);
    }
    let lock = format!("{dir}/Cargo.lock");
    let own = last(&[dir, &format!(":(exclude){lock}")])?;
    if own == version || own.is_empty() {
        return Ok(version);
    }
    // The commits since then changed no more of the unit than its lock.
    let range = format!("{own}..{rev}");
    let since = |path: &str| git(&[&LOG[..], &["--format=%H", &range, "--", path]].concat());
    let kit = since(crate::unit::KIT)?;
    let kit: std::collections::HashSet<_> = kit.lines().collect();
    if let Some(own) = since(&lock)?.lines().find(|commit| !kit.contains(commit)) {
        return Ok(own.into());
    }
    Ok(own)
}

/// The kit that `rev` has, as an artifact's record names it (`doc.builder.build.v2`, `kit`):
/// its version as [`version_at`] has it, and the committer time of that commit. None where
/// `rev` has no kit in its history.
#[cfg(any(unix, test))]
pub(crate) fn kit_at(
    rev: &str,
    git: impl Fn(&[&str]) -> Result<String>,
) -> Result<Option<serde_json::Value>> {
    use anyhow::Context;

    let last = ["--format=%H %ct", "-1", rev, "--", crate::unit::KIT];
    let last = git(&[&LOG[..], &last].concat())?;
    if last.is_empty() {
        return Ok(None);
    }
    let (commit, seconds) = last.split_once(' ').context("invalid commit of the kit")?;
    crate::check_head(commit)?;
    let time = chrono::DateTime::from_timestamp(seconds.parse()?, 0);
    let time = hgl_ai_kit::clock::utc_stamp(time.context("invalid time of the kit")?);
    Ok(Some(serde_json::json!({"commit":commit,"time":time})))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const KIT: &str = "9b2e47d05c8f13a6e4d7b0925f6c1a38e07d4b52";

    #[test]
    fn the_kit_has_its_last_commit_and_that_commits_utc_time() {
        let at = |answer: String| {
            kit_at("main", |args| {
                let asked = "log --first-parent -m --format=%H %ct -1 main -- kit";
                assert_eq!(args.join(" "), asked);
                Ok(answer.clone())
            })
        };
        let kit = json!({"commit":KIT,"time":"20261216T093012Z"});
        assert_eq!(at(format!("{KIT} 1797413412")).unwrap(), Some(kit));
        assert_eq!(at(String::new()).unwrap(), None);
        for wrong in [KIT.to_owned(), format!("{KIT} soon"), "9b2e47d 1".into()] {
            assert!(at(wrong.clone()).is_err(), "{wrong}");
        }
    }
}
