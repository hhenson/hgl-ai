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
#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

impl Lane {
    /// The program that build `id` packed.
    fn packed_checks(&self, id: &str) -> PathBuf {
        let artifacts = self.cfg.root.join("artifacts");
        artifacts.join(id).join("pack/bin").join(PROGRAM)
    }

    /// `row` as a program that can judge, if it is one.
    pub(crate) fn landed_checks(&self, row: &Value, work: &str) -> Option<Landed> {
        let version = row["version"].as_str().unwrap_or_default();
        let skipped = |skip: &String| version.starts_with(skip.as_str());
        let ours =
            row["repo"] == HOME && row["unit"] == UNIT && !self.cfg.checks_skip.iter().any(skipped);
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

    /// The newest of `landed` that `main` holds, else the installed one.
    pub(super) fn judge(&self, ws: &Workspace, main: &str, landed: &[Landed]) -> Result<Judge> {
        let dir = crate::unit::dir(UNIT);
        let versions = match landed {
            [] => String::new(),
            _ => self.git(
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
            )?,
        };
        let held = versions
            .lines()
            .find_map(|version| landed.iter().rfind(|l| l.version == version));
        let Some(program @ Landed { version, build }) = held else {
            return Ok(Judge {
                path: self.checks()?.to_owned(),
                identity: self.installed_checks()?,
                name: "the installed checks".into(),
                program: None,
            });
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
            met: Default::default(),
        }))
    }
}
