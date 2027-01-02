//! Artifact version from the first-parent history of the unit.
use anyhow::Result;

/// A log of the commits whose change of a path counts on main.
const LOG: [&str; 3] = ["log", "--first-parent", "-m"];

/// The last commit of `rev`'s first parents that changed `dir`. For a unit or shared
/// library, a commit of the kit that only refreshed its lock does not count: its landing
/// builds no artifact, so a release would wait for one for good (hgl-ai#2689).
pub(crate) fn version_at(
    dir: &str,
    rev: &str,
    git: impl Fn(&[&str]) -> Result<String>,
) -> Result<String> {
    let last = |of: &[&str]| git(&[&LOG[..], &["--format=%H", "-1", rev, "--"], of].concat());
    let version = last(&[dir])?;
    crate::check_head(&version)?;
    if !dir.starts_with("units/") && !crate::unit::is_lib_dir(dir) {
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

/// Each version that the unit in `dir` has had on `rev`, the newest first, by the rule of
/// [`version_at`]: the first is what it gives there.
#[cfg(any(unix, test))]
pub(crate) fn versions(
    dir: &str,
    rev: &str,
    git: impl Fn(&[&str]) -> Result<String>,
) -> Result<Vec<String>> {
    let log = |of: &[&str]| git(&[&LOG[..], &["--format=%H", rev, "--"], of].concat());
    let all = log(&[dir])?;
    if all.is_empty() {
        return Ok(Vec::new());
    }
    let own = log(&[dir, &format!(":(exclude){dir}/Cargo.lock")])?;
    if own == all {
        return Ok(all.lines().map(String::from).collect());
    }
    if own.is_empty() {
        return Ok(all.lines().take(1).map(String::from).collect());
    }
    let kit = log(&[crate::unit::KIT])?;
    let [own, kit] = [&own, &kit].map(|log| {
        let commits: std::collections::HashSet<_> = log.lines().collect();
        commits
    });
    let builds = |commit: &&str| own.contains(commit) || !kit.contains(commit);
    Ok(all.lines().filter(builds).map(String::from).collect())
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

    fn log_commits(commits: &[&[&str]], args: &[&str]) -> Result<String> {
        let split = args.iter().position(|a| *a == "--").unwrap();
        let (options, paths) = args.split_at(split);
        let until = options.last().unwrap().strip_suffix("..main");
        let hits = commits.iter().enumerate().filter(|(_, files)| {
            files.iter().any(|file| {
                let under = |p: &&str| file.starts_with(*p);
                let out = |p: &&str| p.strip_prefix(":(exclude)") == Some(*file);
                paths[1..].iter().any(under) && !paths[1..].iter().any(out)
            })
        });
        let hits = hits
            .map(|(at, _)| format!("{at:040x}"))
            .take_while(|hit| Some(hit.as_str()) != until);
        let most = if options.contains(&"-1") {
            1
        } else {
            usize::MAX
        };
        Ok(hits.take(most).collect::<Vec<_>>().join("\n"))
    }

    /// hgl-ai#8350: a landing of the kit that only refreshed the unit's lock has no artifact.
    #[test]
    fn the_versions_of_a_unit_are_the_commits_that_build_an_artifact() {
        const LOCK: &str = "units/checks/Cargo.lock";
        const OWN: &str = "units/checks/src/lib.rs";
        // The paths of each commit, the newest first, and which commits are versions.
        let cases: [(&[&[&str]], &[usize]); 6] = [
            (&[&["kit/a", LOCK], &["kit/a"], &[OWN]], &[2]),
            (&[&["kit/a", LOCK], &[LOCK], &[OWN, LOCK]], &[1, 2]),
            (&[&["kit/a", LOCK, OWN], &["kit/a", LOCK], &[OWN]], &[0, 2]),
            (&[&[OWN], &["kit/a"], &[OWN]], &[0, 2]),
            (&[&["kit/a", LOCK], &["kit/a", LOCK]], &[0]),
            (&[&["kit/a"]], &[]),
        ];
        for (commits, versions_of) in cases {
            let git = |args: &[&str]| log_commits(commits, args);
            let found = versions("units/checks", "main", git).unwrap();
            let wanted: Vec<_> = versions_of.iter().map(|at| format!("{at:040x}")).collect();
            assert_eq!(found, wanted, "{commits:?}");
            if let Some(newest) = found.first() {
                let at = version_at("units/checks", "main", git).unwrap();
                assert_eq!(&at, newest, "{commits:?}");
            }
        }
    }

    #[test]
    fn a_library_version_skips_kit_only_lock_refreshes() {
        const LOCK: &str = "libs/recipe/Cargo.lock";
        const OWN: &str = "libs/recipe/src/lib.rs";
        let commits: [&[&str]; 3] = [&["kit/a", LOCK], &["kit/a"], &[OWN]];
        let git = |args: &[&str]| log_commits(&commits, args);
        let expected = format!("{:040x}", 2);
        assert_eq!(version_at("libs/recipe", "main", git).unwrap(), expected);
        assert_eq!(versions("libs/recipe", "main", git).unwrap(), [expected]);
    }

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
