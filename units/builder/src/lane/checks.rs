//! Which `checks` program judges a build of hgl-ai (hgl-ai#4453): that of the main which
//! the build is on. Not the installed one, which knows the rules of its last update only.
use super::Lane;
use crate::{
    driver::known::Main,
    exec::{JUDGE_DIR, Workspace},
    unit::HOME,
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf};

const UNIT: &str = "checks";
const PROGRAM: &str = "hgl-ai-checks";

/// A passed artifact of `units/checks` whose files are here.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Landed {
    /// The commit of main that last changed the unit.
    pub version: String,
    /// The build that has its files.
    pub build: String,
}

/// The program of one build.
pub(super) struct Judge {
    /// Where the executor has it.
    pub path: String,
    /// What a result depends on.
    pub identity: Value,
    /// What a result calls it.
    pub name: String,
    /// It, unless it is the installed one.
    pub program: Option<Landed>,
    /// The version that main has, unless this one is known to be that (hgl-ai#8350).
    pub outdated: Option<String>,
}

/// The commit in a program's `version`, as the kit's `service::version` writes it.
fn stamp(version: &str) -> Option<&str> {
    let (_, commit) = version.strip_suffix(')')?.rsplit_once(" (")?;
    let hex = |b: u8| matches!(b, b'0'..=b'9' | b'a'..=b'f');
    (commit.len() == 12 && commit.bytes().all(hex)).then_some(commit)
}

/// Which program judges.
#[derive(Debug, PartialEq)]
enum Choice<'a> {
    Landed(&'a Landed),
    /// The installed one, by its version where it is one of main's.
    Installed(Option<&'a str>),
}

/// The newest program by `versions`, those of main with the newest first, and the version
/// that main has where the program is not known to be of it. `installed` gives the commit of
/// the installed program. It is asked only where no landed one is of the newest version.
fn choose<'a>(
    versions: &[&'a str],
    landed: &'a [Landed],
    installed: impl FnOnce() -> Option<String>,
) -> (Choice<'a>, Option<&'a str>) {
    let Some(newest) = versions.first().copied() else {
        return (Choice::Installed(None), None);
    };
    let held = versions.iter().enumerate().find_map(|(at, version)| {
        let program = landed.iter().rfind(|l| l.version == *version)?;
        Some((at, program))
    });
    if let Some((0, program)) = held {
        return (Choice::Landed(program), None);
    }
    let own = installed().and_then(|commit| versions.iter().position(|v| v.starts_with(&commit)));
    let (choice, at) = match held {
        Some((at, program)) if own.is_none_or(|own| at <= own) => {
            (Choice::Landed(program), Some(at))
        }
        _ => (Choice::Installed(own.map(|own| versions[own])), own),
    };
    (choice, (at != Some(0)).then_some(newest))
}

impl Lane {
    /// Whether the operator has set this version of the program aside.
    fn skips_checks(&self, version: &str) -> bool {
        let skips = &self.cfg.checks_skip;
        skips.iter().any(|skip| version.starts_with(skip.as_str()))
    }

    /// The program that build `id` packed.
    fn packed_checks(&self, id: &str) -> PathBuf {
        let artifacts = self.cfg.root.join("artifacts");
        artifacts.join(id).join("pack/bin").join(PROGRAM)
    }

    /// `row` as a program that can judge, if it is one.
    pub(crate) fn landed_checks(&self, row: &Value, work: &str) -> Option<Landed> {
        let version = row["version"].as_str().unwrap_or_default();
        let ours = row["repo"] == HOME && row["unit"] == UNIT && !self.skips_checks(version);
        (ours && crate::build::check_build_id(work).is_ok() && self.packed_checks(work).is_file())
            .then(|| {
            Some(Landed {
                version: row["version"].as_str()?.to_owned(),
                build: work.to_owned(),
            })
        })?
    }

    /// Whether the files of `landed` are still here.
    pub(crate) fn has_checks(&self, landed: &Landed) -> bool {
        self.packed_checks(&landed.build).is_file()
    }

    /// The installed program, by its content: an update keeps its path.
    fn installed_checks(&self) -> Result<Value> {
        let path = self.checks()?;
        let sha256 = match &self.ssh {
            Some(ssh) => Some(ssh.sha256(path).map_err(|e| anyhow::anyhow!("{e:?}"))?),
            // Its steps say that it is not there.
            None => fs::read(path)
                .ok()
                .map(|bytes| hex::encode(Sha256::digest(bytes))),
        };
        Ok(json!({"path":path,"sha256":sha256}))
    }

    /// All that the choice of a program is made from, besides main itself. A gate has no
    /// checkout yet when it looks for a Ready result.
    pub(crate) fn checks_choice(&self, repo: &str, landed: &[Landed]) -> Result<Value> {
        if repo != HOME {
            return Ok(Value::Null);
        }
        let landed: Vec<_> = landed.iter().map(|l| (&l.version, &l.build)).collect();
        Ok(json!({"installed":self.installed_checks()?,"landed":landed}))
    }

    /// The newest program that `main` holds: one of `landed`, or the installed one where it
    /// says that it is newer. Without either, the installed one. A version that the operator
    /// set aside counts as none, so the one before it is not outdated.
    pub(super) fn judge(&self, ws: &Workspace, main: &str, landed: &[Landed]) -> Result<Judge> {
        let dir = crate::unit::dir(UNIT);
        let versions = self.git(
            &ws.src,
            &[
                "log",
                "--first-parent",
                "-m",
                "--format=%H",
                main,
                "--",
                &dir,
            ],
        )?;
        let versions: Vec<_> = versions.lines().filter(|v| !self.skips_checks(v)).collect();
        let (choice, newest) = choose(&versions, landed, || {
            stamp(&self.installed_version()?).map(String::from)
        });
        let outdated = newest.map(String::from);
        let program @ Landed { version, build } = match choice {
            Choice::Landed(program) => program,
            Choice::Installed(version) => {
                let version = version.map(|v| format!(" {v:.12}")).unwrap_or_default();
                return Ok(Judge {
                    path: self.checks()?.to_owned(),
                    identity: self.installed_checks()?,
                    name: format!("the installed checks{version}"),
                    program: None,
                    outdated,
                });
            }
        };
        // Beside the scratch of the steps, which can read it there and not write it.
        let file = self.packed_checks(build);
        let dir = format!("{}/{JUDGE_DIR}", ws.tmp);
        let path = format!("{dir}/{PROGRAM}");
        if let Some(ssh) = &self.ssh {
            let packed = file.parent().context("no program directory")?;
            ssh.upload_tree(packed, &dir)
                .map_err(|e| anyhow::anyhow!("checks: {e:?}"))?;
        } else {
            fs::create_dir_all(&dir)?;
            // A copy that a fork of another thread still has open cannot be started.
            // One that is there can be a link to the packed program, which a copy would empty.
            match fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            if fs::hard_link(&file, &path).is_err() {
                fs::copy(&file, &path)?;
            }
        }
        Ok(Judge {
            path,
            identity: json!(program),
            name: format!("checks {version:.12} of build {build}"),
            program: Some(program.clone()),
            outdated,
        })
    }

    /// The commit of `main` that the change starts from, or `None` when `HEAD` has no
    /// common ancestor with `main`. Any Git or executor error is propagated so a failed
    /// `merge-base` cannot silently disable a strict base guard (hgl-ai#5687).
    pub(super) fn merge_base(&self, ws: &Workspace, main: &str) -> Result<Option<String>> {
        if let Some(base) = &ws.base_sha {
            return Ok(Some(base.clone()));
        }
        let args = ["--no-replace-objects", "merge-base", "HEAD", main];
        let out = self
            .exec
            .git(&ws.src, &args)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        if out.ok {
            let sha = out.stdout.trim();
            crate::check_head(sha).context("merge-base returned an invalid commit")?;
            return Ok(Some(sha.to_owned()));
        }
        if out.code == Some(1) && out.stdout.trim().is_empty() && out.stderr.trim().is_empty() {
            return Ok(None);
        }
        anyhow::bail!("cannot verify checkout (merge-base)")
    }

    /// The commit of main that the change starts from.
    pub(super) fn branched_at(&self, ws: &Workspace, main: &str) -> Result<String> {
        self.merge_base(ws, main)?
            .context("the head has no commit in common with main")
    }

    /// What tells a finding of main from one of the change. A role's build of a head
    /// without a commit of main has none.
    pub(super) fn known_main(
        &self,
        ws: &Workspace,
        main: &str,
        tree: &str,
        judge: Judge,
    ) -> Result<Option<Main>> {
        let Some(commit) = self.merge_base(ws, main)? else {
            return Ok(None);
        };
        let change = self.change(&ws.src, &commit, tree)?;
        let paths = ["base", "tree"]
            .into_iter()
            .filter_map(|side| change[side].as_object());
        let changed = paths.flat_map(|files| files.keys().cloned()).collect();
        Ok(Some(Main {
            commit,
            changed,
            judge: judge.name,
            program: judge.program,
            outdated: judge.outdated,
            met: Default::default(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAIN: [&str; 3] = [
        "cccccccccccccccccccccccccccccccccccccccc",
        "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
    ];

    /// hgl-ai#8350: the newest program judges, wherever it is, and an older one is known.
    #[test]
    fn the_newest_program_judges_and_an_older_one_is_outdated() {
        let [new, mid, old] = MAIN;
        let of = |version: &str| Landed {
            version: version.into(),
            build: "b".into(),
        };
        let own = |version| Choice::Installed(Some(version));
        // The landed programs here, the installed one, who judges, and what main has instead.
        for (landed, installed, judge, outdated) in [
            (vec![], None, Choice::Installed(None), Some(new)),
            (
                vec![],
                Some("dddddddddddd"),
                Choice::Installed(None),
                Some(new),
            ),
            (vec![], Some(&mid[..12]), own(mid), Some(new)),
            (vec![], Some(&new[..12]), own(new), None),
            (vec![of(old)], None, Choice::Landed(&of(old)), Some(new)),
            (vec![of(old)], Some(&mid[..12]), own(mid), Some(new)),
            (vec![of(old)], Some(&new[..12]), own(new), None),
            (
                vec![of(mid)],
                Some(&old[..12]),
                Choice::Landed(&of(mid)),
                Some(new),
            ),
            (
                vec![of(mid)],
                Some(&mid[..12]),
                Choice::Landed(&of(mid)),
                Some(new),
            ),
        ] {
            let chosen = choose(&MAIN, &landed, || installed.map(String::from));
            assert_eq!(chosen, (judge, outdated), "{landed:?} {installed:?}");
        }
        // The installed one is not asked where a landed one is of the newest version.
        let landed = [of(new), of(old)];
        let chosen = choose(&MAIN, &landed, || panic!("asked"));
        assert_eq!(chosen, (Choice::Landed(&landed[0]), None));
        // A main without the unit has no version to be behind.
        let chosen = choose(&[], &landed, || panic!("asked"));
        assert_eq!(chosen, (Choice::Installed(None), None));
    }

    #[test]
    fn the_commit_is_read_as_the_kit_writes_it() {
        let written = hgl_ai_kit::service::version("0.1.0", Some(MAIN[0]));
        assert_eq!(stamp(&written), Some(&MAIN[0][..12]));
        for none in ["0.1.0", "0.1.0 (dev)", "0.1.0 (CCCCCCCCCCCC)", ""] {
            assert_eq!(stamp(none), None, "{none}");
        }
    }
}
