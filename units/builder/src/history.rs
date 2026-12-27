//! Artifact version from the first-parent history of the unit.
use anyhow::Result;

/// The last commit of `rev`'s first parents that changed `dir`. For a unit, a commit
/// of the kit that only refreshed the unit's lock does not count: its landing builds
/// no artifact, so a release would wait for one for good (hgl-ai#2689).
pub(crate) fn version_at(
    dir: &str,
    rev: &str,
    git: impl Fn(&[&str]) -> Result<String>,
) -> Result<String> {
    let log = ["log", "--first-parent", "-m", "--format=%H"];
    let last = |of: &[&str]| git(&[&log[..], &["-1", rev, "--"], of].concat());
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
    let since = |path: &str| git(&[&log[..], &[&range, "--", path]].concat());
    let kit = since(crate::unit::KIT)?;
    let kit: std::collections::HashSet<_> = kit.lines().collect();
    if let Some(own) = since(&lock)?.lines().find(|commit| !kit.contains(commit)) {
        return Ok(own.into());
    }
    Ok(own)
}
