//! Which `checks` program judges a build of the configured judge repository (hgl-ai#4453):
//! the newest one here of the main which the build is on. That is a landed artifact, or the
//! installed program where its health names a newer commit of that main (hgl-ai#8350) or no
//! artifact is here. Either way the build runs a copy of its own, so that an update meanwhile
//! changes no verdict.
use super::Lane;
use crate::{
    driver::known::Main,
    exec::{JUDGE_DIR, Workspace},
};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::{Path, PathBuf},
    process::Command,
};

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
pub(crate) struct Judge {
    /// Where the executor has the copy of this build.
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

/// The installed program as it was seen once from a private copy. Its digest, health and
/// execution come from that same copy, so an update or rollback meanwhile mixes no two
/// executables.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(crate) struct Installed {
    path: String,
    sha256: String,
    /// What its health says its version is. None: it did not say.
    version: Option<String>,
}

/// Failure while snapshotting the installed checks program.
enum SnapshotError {
    /// The installed file is absent and no copy writer remains running.
    Absent(anyhow::Error),
    /// A host, transport, cancellation, or unproven-writer failure.
    Host(anyhow::Error),
}

impl SnapshotError {
    fn into_error(self) -> anyhow::Error {
        match self {
            Self::Absent(err) | Self::Host(err) => err,
        }
    }
}

/// A private copy of the installed checks program for one build, together with the digest
/// and health read from that copy.
pub(super) struct Snapshot {
    pub installed: Installed,
    path: String,
}

impl Installed {
    /// What a result depends on. A pass from before hgl-ai#8601 can be of a program that had
    /// taken the place of this one, so its identity had another form.
    fn identity(&self) -> Value {
        json!({"copied":self})
    }

    /// With its content too: a version can name no commit.
    fn name(&self) -> String {
        let version = self.version.as_deref().unwrap_or("of unknown version");
        let version = crate::redact::single_line(version, 60);
        format!("the installed checks {version}, sha256 {:.12}", self.sha256)
    }
}

/// The newest program by `versions`, those of main with the newest first, and the version
/// that main has where the program is not known to be of it. No program: the installed one,
/// whose commit is `installed` where it names one.
fn choose<'a>(
    versions: &'a [String],
    landed: &'a [Landed],
    installed: Option<&str>,
) -> (Option<&'a Landed>, Option<&'a str>) {
    let held = versions.iter().enumerate().find_map(|(at, version)| {
        let program = landed.iter().rfind(|l| l.version == *version)?;
        Some((at, program))
    });
    let own = installed.and_then(|commit| versions.iter().position(|v| v.starts_with(commit)));
    let (program, at) = match held {
        Some((at, program)) if own.is_none_or(|own| at <= own) => (Some(program), Some(at)),
        _ => (None, own),
    };
    let newest = versions.first().filter(|_| at != Some(0));
    (program, newest.map(String::as_str))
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
        let ours = row["repo"]
            .as_str()
            .is_some_and(|repo| self.cfg.is_judge(repo))
            && row["unit"] == UNIT
            && !self.skips_checks(version);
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

    /// Copy the installed program `from` into `dir` as [`PROGRAM`], returning the copy path
    /// and its SHA-256. No link, as an update can write in place.
    fn snapshot_local(
        &self,
        from: &str,
        dir: &str,
    ) -> std::result::Result<(String, String), SnapshotError> {
        let copy = format!("{dir}/{PROGRAM}");
        fs::create_dir_all(dir).map_err(|e| SnapshotError::Host(e.into()))?;
        // One that is there can be a link to the packed program, which a copy would empty.
        match fs::remove_file(&copy) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(SnapshotError::Host(e.into()));
            }
            _ => {}
        }
        if let Some(launcher) = self.exec.unit_launcher() {
            // By a child: a copy that a fork of another thread still has open cannot be
            // started.
            let mut command = Command::new("cp");
            command.args(["--", from, &copy]);
            let out = launcher
                .unit_output("checks", &[Path::new(dir)], &mut command)
                .map_err(|e| SnapshotError::Host(e.into()))?;
            if !out.status.success() {
                let err = anyhow::anyhow!("cannot copy {from}");
                return Err(
                    if out.status.code().is_some()
                        && fs::metadata(from)
                            .err()
                            .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
                    {
                        SnapshotError::Absent(err)
                    } else {
                        SnapshotError::Host(err)
                    },
                );
            }
        } else if let Err(e) = fs::copy(from, &copy) {
            let err = anyhow::Error::new(e).context(format!("cannot copy {from}"));
            return Err(
                if err
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound)
                {
                    SnapshotError::Absent(err)
                } else {
                    SnapshotError::Host(err)
                },
            );
        }
        let sha256 = hex::encode(Sha256::digest(
            fs::read(&copy)
                .with_context(|| format!("cannot read {copy}"))
                .map_err(SnapshotError::Host)?,
        ));
        Ok((copy, sha256))
    }

    /// The installed program, from a temporary copy whose digest and health are read together.
    /// None for a repository that no such program judges.
    pub(crate) fn installed_checks(&self, repo: &str) -> Result<Option<Installed>> {
        if !self.cfg.is_judge(repo) {
            return Ok(None);
        }
        let path = self.checks()?;
        let (sha256, version) = if let Some(ssh) = &self.ssh {
            ssh.inspect_program(path)
                .map_err(|e| anyhow::anyhow!("checks: {e:?}"))?
        } else {
            fs::create_dir_all(&self.cfg.root)?;
            let temp = tempfile::Builder::new()
                .prefix(".checks-")
                .tempdir_in(&self.cfg.root)?;
            let dir = temp.path().to_str().context("checks snapshot path")?;
            let (copy, sha256) = self
                .snapshot_local(path, dir)
                .map_err(SnapshotError::into_error)?;
            let version = self.installed_version(&copy);
            (sha256, version)
        };
        Ok(Some(Installed {
            path: path.to_owned(),
            sha256,
            version,
        }))
    }

    /// Snapshot the installed program into `ws`'s judge directory and read its digest and
    /// health from that copy.
    fn snapshot_checks(&self, ws: &Workspace) -> std::result::Result<Snapshot, SnapshotError> {
        let path = self.checks().map_err(SnapshotError::Host)?;
        // Beside the scratch of the steps, which can read it there and not write it.
        let dir = format!("{}/{JUDGE_DIR}", ws.tmp);
        let (copy, sha256, version) = if let Some(ssh) = &self.ssh {
            let sha256 = ssh
                .copy_program_checked(path, &dir, PROGRAM)
                .map_err(|e| match e {
                    crate::exec::ssh::CopyError::Absent(why) => {
                        SnapshotError::Absent(anyhow::anyhow!("checks: {why}"))
                    }
                    crate::exec::ssh::CopyError::Host(err) => {
                        SnapshotError::Host(anyhow::anyhow!("checks: {err:?}"))
                    }
                })?;
            let copy = format!("{dir}/{PROGRAM}");
            let version = ssh
                .version_at(&copy, &dir)
                .map_err(|e| SnapshotError::Host(anyhow::anyhow!("checks: {e:?}")))?;
            (copy, sha256, version)
        } else {
            let (copy, sha256) = self.snapshot_local(path, &dir)?;
            let version = self.installed_version(&copy);
            (copy, sha256, version)
        };
        Ok(Snapshot {
            installed: Installed {
                path: path.to_owned(),
                sha256,
                version,
            },
            path: copy,
        })
    }

    /// All that the choice of a program is made from, besides main itself. A gate has no
    /// checkout yet when it looks for a Ready result.
    pub(crate) fn checks_choice(&self, installed: Option<&Installed>, landed: &[Landed]) -> Value {
        let Some(installed) = installed else {
            return Value::Null;
        };
        let landed: Vec<_> = landed.iter().map(|l| (&l.version, &l.build)).collect();
        json!({"installed":installed.identity(),"landed":landed,"skip":self.cfg.checks_skip})
    }

    /// The newest program that `main` holds: one of `landed`, or the installed one where it
    /// says that it is newer. Without either, the installed one. A version that the operator
    /// set aside counts as none, so the one before it is not outdated. When the installed
    /// program is proven absent with no live writer, a usable landed program still judges;
    /// otherwise preparation fails with the host error from snapshotting it.
    pub(crate) fn judge(
        &self,
        repo: &str,
        ws: &Workspace,
        main: &str,
        landed: &[Landed],
    ) -> Result<Option<(Judge, Option<Installed>)>> {
        if !self.cfg.is_judge(repo) {
            return Ok(None);
        }
        let git = |args: &[&str]| self.git(&ws.src, args);
        let mut versions = crate::history::versions(&crate::unit::dir(UNIT), main, git)?;
        versions.retain(|version| !self.skips_checks(version));
        let snapshot = match self.snapshot_checks(ws) {
            Ok(snapshot) => Ok(snapshot),
            Err(SnapshotError::Absent(err)) => Err(err),
            Err(SnapshotError::Host(err)) => return Err(err),
        };
        let commit = snapshot
            .as_ref()
            .ok()
            .and_then(|s| s.installed.version.as_deref())
            .and_then(stamp);
        let (program, newest) = choose(&versions, landed, commit);
        let outdated = newest.map(String::from);
        let dir = format!("{}/{JUDGE_DIR}", ws.tmp);
        let path = format!("{dir}/{PROGRAM}");
        let Some(program @ Landed { version, build }) = program else {
            let snapshot = snapshot?;
            let judge = Judge {
                path: snapshot.path,
                identity: snapshot.installed.identity(),
                name: snapshot.installed.name(),
                program: None,
                outdated,
            };
            return Ok(Some((judge, Some(snapshot.installed))));
        };
        // Settle any writer still touching `dir` (such as a timed-out health probe) before
        // placing the landed executable there.
        self.exec
            .settle(Some(&dir))
            .map_err(|e| anyhow::anyhow!("checks: {e:?}"))?;
        let file = self.packed_checks(build);
        if let Some(ssh) = &self.ssh {
            let packed = file.parent().context("no program directory")?;
            ssh.upload_tree(packed, &dir)
                .map_err(|e| anyhow::anyhow!("checks: {e:?}"))?;
        } else {
            fs::create_dir_all(&dir)?;
            // Replace any installed snapshot; a former entry can be a link to a packed program.
            match fs::remove_file(&path) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            if fs::hard_link(&file, &path).is_err() {
                // The link goes first, as a copy that a fork of another thread still has open
                // cannot be started.
                fs::copy(&file, &path)?;
            }
        }
        let installed = snapshot.ok().map(|s| s.installed);
        let judge = Judge {
            path,
            identity: json!(program),
            name: format!("checks {version:.12} of build {build}"),
            program: Some(program.clone()),
            outdated,
        };
        Ok(Some((judge, installed)))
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
        let main = MAIN.map(String::from);
        let unknown = "dddddddddddd";
        // The landed programs here and the installed one. Then the landed one that judges,
        // where it is not the installed one, and whether main has a newer one.
        type Case<'a> = (&'a [&'a str], Option<&'a str>, Option<&'a str>, bool);
        let cases: [Case; 11] = [
            (&[], None, None, true),
            (&[], Some(unknown), None, true),
            (&[], Some(mid), None, true),
            (&[], Some(new), None, false),
            (&[old], None, Some(old), true),
            (&[old], Some(unknown), Some(old), true),
            (&[old], Some(mid), None, true),
            (&[old], Some(new), None, false),
            (&[mid], Some(old), Some(mid), true),
            (&[mid], Some(mid), Some(mid), true),
            (&[new, old], Some(new), Some(new), false),
        ];
        for (landed, installed, judge, outdated) in cases {
            let landed: Vec<_> = landed
                .iter()
                .map(|version| Landed {
                    version: (*version).into(),
                    build: "b".into(),
                })
                .collect();
            let (program, newest) = choose(&main, &landed, installed.map(|v| &v[..12]));
            let case = format!("{landed:?} {installed:?}");
            assert_eq!(program.map(|p| p.version.as_str()), judge, "{case}");
            assert_eq!(newest, outdated.then_some(new), "{case}");
        }
        // A main without the unit has no version to be behind.
        assert_eq!(choose(&[], &[], Some(&new[..12])), (None, None));
    }

    #[test]
    fn an_installed_program_is_named_by_what_it_says_and_by_its_content() {
        let named = |version: Option<&str>, sha256: &str| {
            Installed {
                path: "checks".into(),
                sha256: sha256.into(),
                version: version.map(String::from),
            }
            .name()
        };
        let known = named(Some("0.1.0"), MAIN[0]);
        assert_eq!(known, "the installed checks 0.1.0, sha256 cccccccccccc");
        let none = named(None, MAIN[1]);
        assert_eq!(
            none,
            "the installed checks of unknown version, sha256 bbbbbbbbbbbb"
        );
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
