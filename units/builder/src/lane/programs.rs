//! Programs of landed main for the turns of authors (docs/programs.md): what main has now,
//! and the build of one of its steps, which shares nothing that a change's build can write.
use super::*;
use crate::{
    build::{StepStatus, StepSummary},
    exec::resource,
    recipe::Need,
};
use std::{collections::BTreeSet, os::unix::fs::PermissionsExt as _};

/// A row of `turn_programs` (`doc.rules.v2`), without what only the prompt needs.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Row {
    pub name: String,
    pub unit: String,
    pub step: String,
    pub file: String,
    #[serde(default)]
    pub with: Vec<String>,
    #[serde(default = "max_age")]
    pub max_age_hours: u32,
}

fn max_age() -> u32 {
    72
}

/// What a look at landed main found.
#[derive(Clone, Debug, Default)]
pub struct Seen {
    pub tip: String,
    /// Of the commits asked about those that are in main, each with how many commits of main
    /// it does not have. So the newer of two has the smaller number.
    pub landed: BTreeMap<String, u64>,
    /// The `(unit, step)` asked about that main's recipe has for other platforms alone.
    pub elsewhere: BTreeSet<(String, String)>,
}

/// One program to build.
#[derive(Clone, Debug)]
pub struct Ask {
    pub id: String,
    pub repo: String,
    /// The tip of landed main.
    pub main_sha: String,
    pub row: Row,
}

/// A program that was built: its tar lies in `dir` until it is kept.
pub struct Built {
    dir: tempfile::TempDir,
    _writer: crate::lock::FileLock,
    pub tree: String,
    pub recipe_rev: u64,
    pub size: u64,
    pub digest: String,
}

#[cfg(test)]
impl Built {
    /// The program `bytes` of the builder with `root`, as if it had been built.
    pub(crate) fn of(root: &Path, bytes: &[u8]) -> Self {
        let id = "20261218-163500-4c2a19";
        let (dir, _writer) = Store::new(root).stage(id).unwrap();
        fs::write(dir.path().join(TAR), bytes).unwrap();
        Self {
            tree: "b".repeat(40),
            recipe_rev: 7,
            size: bytes.len() as u64,
            digest: resource::sha256(&dir.path().join(TAR)).unwrap(),
            dir,
            _writer,
        }
    }
}

/// Both parts that need the lane.
pub trait Maker: Send + Sync + 'static {
    /// Fetch main of `repo`, and look at it.
    fn look(&self, repo: &str, commits: &[String], rows: &[Row]) -> Result<Seen>;
    /// Build it. Whatever happens, the checkout is given back.
    fn build(&self, ask: &Ask, cancel: &Cancel) -> Result<Built>;
}

const TAR: &str = "tar";
const LOG: &str = "failed-log";

/// The tars of the programs, outside `artifacts/` and its pruning. Each program has a
/// directory, by the SHA-256 of its name, and each tar its digest as its name.
pub(crate) struct Store(PathBuf);

impl Store {
    pub(crate) fn new(root: &Path) -> Self {
        Self(root.join("programs"))
    }

    /// `of` names the program, as the end of its document's name. That can be longer than the
    /// name of a directory.
    fn folder(of: &str) -> String {
        hex::encode(Sha256::digest(of))
    }

    fn dir(&self, of: &str) -> PathBuf {
        self.0.join(Self::folder(of))
    }

    pub(crate) fn path(&self, of: &str, digest: &str) -> Result<PathBuf> {
        ensure!(
            digest.len() == 64 && digest.bytes().all(|c| c.is_ascii_hexdigit()),
            "invalid program digest"
        );
        Ok(self.dir(of).join(digest))
    }

    /// A directory for the build `id` that no sweep removes while it is locked.
    fn stage(&self, id: &str) -> Result<(tempfile::TempDir, crate::lock::FileLock)> {
        fs::create_dir_all(&self.0)?;
        crate::pack::stage(&self.0, id)
    }

    pub(crate) fn keep(&self, of: &str, built: &Built) -> Result<()> {
        let to = self.path(of, &built.digest)?;
        fs::create_dir_all(self.dir(of))?;
        let from = built.dir.path().join(TAR);
        fs::File::open(&from)
            .and_then(|tar| tar.sync_all())
            .and_then(|()| fs::rename(from, to))
            .context("the tar of the program is gone")
    }

    /// Whether the tar is here with these bytes.
    pub(crate) fn has(&self, of: &str, digest: &str) -> bool {
        let found = self.path(of, digest).and_then(|p| resource::sha256(&p));
        found.is_ok_and(|found| found == digest)
    }

    /// Remove what no document names. `named` has each program with a document, and the
    /// digest that it names here. No tar may be on its way from here to its document now. What
    /// cannot be removed keeps nothing else, and is the error.
    pub(crate) fn sweep(&self, named: &BTreeMap<String, Option<String>>) -> Result<()> {
        let named: BTreeMap<_, _> = named
            .iter()
            .map(|(of, digest)| (Self::folder(of), digest))
            .collect();
        let entries = match fs::read_dir(&self.0) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            entries => entries?,
        };
        let clear = |entry: std::io::Result<fs::DirEntry>| -> Result<()> {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(digest) = named.get(&name) else {
                // A staging directory is locked while its build may still use it.
                if let Some(_left) = crate::pack::lock_stage(&entry.path())? {
                    fs::remove_dir_all(entry.path())?;
                }
                return Ok(());
            };
            for file in fs::read_dir(entry.path())? {
                let file = file?;
                let tar = file.file_name().to_string_lossy().into_owned();
                if tar != LOG && digest.as_ref() != Some(&tar) {
                    fs::remove_file(file.path())?;
                }
            }
            Ok(())
        };
        let mut swept = Ok(());
        for entry in entries {
            swept = swept.and(clear(entry));
        }
        swept
    }

    /// Keep the logs `from` of the program's last failure, or with `None` no more.
    fn log(&self, of: &str, from: Option<&Path>) -> Result<()> {
        let to = self.dir(of).join(LOG);
        if to.exists() {
            fs::remove_dir_all(&to)?;
        }
        if let Some(from) = from {
            fs::create_dir_all(self.dir(of))?;
            fs::rename(from, to)?;
        }
        Ok(())
    }
}

/// The end of the name of the program's document, and its directory here.
pub(crate) fn key(repo: &str, platform: &str, name: &str) -> Result<String> {
    let token = |part| hgl_ai_kit::hub::key_token(part).map_err(anyhow::Error::msg);
    Ok(format!(
        "{}.{}.{}",
        token(repo)?,
        token(platform)?,
        token(name)?
    ))
}

/// The step `name` and all that it needs, by the steps of `recipe` for this platform. What it
/// needs on other platforms alone is not among those, and holds up nothing here.
fn needed(recipe: &Recipe, name: &str) -> Result<BTreeSet<String>> {
    let find = |name: &str| recipe.steps.iter().find(|s| s.name == name);
    let step = find(name).with_context(|| format!("no step {name} for this platform"))?;
    let mut wanted = BTreeSet::new();
    let mut next = vec![step];
    while let Some(step) = next.pop() {
        if wanted.insert(step.name.clone()) {
            next.extend(step.needs().iter().filter_map(|need| match need {
                Need::Step(name) => find(name),
                _ => None,
            }));
        }
    }
    Ok(wanted)
}

/// The artifacts of the step that the row takes, by their paths below the step's directory.
fn taken<'a>(row: &Row, step: &'a StepSummary) -> Result<Vec<&'a str>> {
    let prefix = format!("artifacts/{}/", step.name);
    let all: Vec<_> = step
        .artifacts
        .iter()
        .filter_map(|path| path.strip_prefix(&prefix))
        .collect();
    let missing = |path: &str| {
        let made = all.join(", ");
        anyhow::anyhow!("step {} made no artifact {path}, only: {made}", row.step)
    };
    let mut taken = BTreeSet::new();
    ensure!(all.contains(&row.file.as_str()), missing(&row.file));
    taken.insert(row.file.as_str());
    for with in &row.with {
        let below = format!("{with}/");
        let of = |path: &&&str| **path == with.as_str() || path.starts_with(&below);
        let found: Vec<_> = all.iter().filter(of).copied().collect();
        ensure!(!found.is_empty(), missing(with));
        taken.extend(found);
    }
    // By the step's list, which has each name once.
    Ok(all.into_iter().filter(|p| taken.contains(p)).collect())
}

/// Why the build gave no program, for one line of the prompt.
fn failure(s: &Summary) -> String {
    let bad = |step: &&StepSummary| matches!(step.status, StepStatus::Fail | StepStatus::NotRun);
    let why = |text: &str, reason: Option<&str>| match reason {
        Some(reason) => format!("{text}: {reason}"),
        None => text.to_owned(),
    };
    match s.steps.iter().find(bad) {
        Some(step) if step.status == StepStatus::Fail => why(
            &format!("step {} failed", step.name),
            step.reason.as_deref(),
        ),
        Some(step) => why(
            &format!("step {} did not run", step.name),
            step.reason.as_deref(),
        ),
        None => why("the build did not pass", s.reason.as_deref()),
    }
}

/// Stage, verify execute permission, copy the row's artifacts and pack the tar.
#[allow(clippy::too_many_arguments)]
fn pack(
    store: &Store,
    id: &str,
    row: &Row,
    step: &StepSummary,
    from: &Path,
    limit: u64,
    tree: String,
    recipe_rev: u64,
) -> Result<Built> {
    let (dir, _writer) = store.stage(id)?;
    let files = dir.path().join("files");
    let paths = taken(row, step)?;
    // The turn starts it by its path, and the tar keeps what the step gave it.
    ensure!(
        from.join(&row.file).metadata()?.permissions().mode() & 0o111 != 0,
        "{} of step {} is not executable",
        row.file,
        row.step
    );
    for path in paths {
        ensure!(
            path.split('/').all(|p| !matches!(p, "" | "." | "..")),
            "unsafe artifact"
        );
        let to = files.join(path);
        fs::create_dir_all(to.parent().context("no directory")?)?;
        fs::copy(from.join(path), to)?;
    }
    let tar = dir.path().join(TAR);
    resource::tar(dir.path(), "files", &tar, limit)?;
    fs::remove_dir_all(files)?;
    Ok(Built {
        size: tar.metadata()?.len(),
        digest: resource::sha256(&tar)?,
        tree,
        recipe_rev,
        dir,
        _writer,
    })
}

impl Maker for Lane {
    fn look(&self, repo: &str, commits: &[String], rows: &[Row]) -> Result<Seen> {
        self.with_main(repo, |src, tip| {
            let mut seen = Seen {
                tip: tip.into(),
                ..Default::default()
            };
            for commit in commits {
                if let Some(behind) = self.behind(src, commit, tip)? {
                    seen.landed.insert(commit.clone(), behind);
                }
            }
            for row in rows {
                // What is wrong with the recipe is for the build to say.
                let recipe = self.landed_recipe(src, repo, &row.unit, tip, false);
                let here = |s: &crate::recipe::Step| {
                    s.applies(self.exec.platform()) && s.on_arch(Some(&self.arch))
                };
                let other = recipe.is_ok_and(|recipe| {
                    let step = recipe.steps.iter().find(|s| s.name == row.step);
                    step.is_some_and(|step| !here(step))
                });
                if other {
                    seen.elsewhere.insert((row.unit.clone(), row.step.clone()));
                }
            }
            Ok(seen)
        })
    }

    fn build(&self, ask: &Ask, cancel: &Cancel) -> Result<Built> {
        // No record has this build. The marker keeps its checkout findable over a restart.
        let (marker, _held) = self.hold_shell_marker(&ask.id)?;
        let built = self.build_program(ask, cancel);
        let freed = self.free_owned(&ask.id);
        let logs = self.cfg.root.join("logs").join(&ask.id);
        let store = Store::new(&self.cfg.root);
        let kept = key(&ask.repo, &self.platform(), &ask.row.name).and_then(|of| {
            let failed = built.is_err() && !cancel.is_cancelled() && logs.is_dir();
            store.log(&of, failed.then_some(&logs))
        });
        if let Err(error) = kept {
            tracing::warn!(id = %ask.id, %error, "the log of a program's build is not kept");
        }
        if logs.exists() {
            fs::remove_dir_all(&logs)?;
        }
        match freed {
            Ok(true) => fs::remove_file(marker)?,
            // The next sweep of the shells frees it.
            Ok(false) => tracing::warn!(id = %ask.id, "a program's checkout is not free yet"),
            Err(error) => {
                tracing::warn!(id = %ask.id, %error, "cannot free a program's checkout yet")
            }
        }
        built
    }
}

impl Lane {
    /// How many commits of main, which is at `tip`, `commit` does not have. `None`: it is not
    /// in main. Anything but a clear answer of Git is an error.
    fn behind(&self, src: &str, commit: &str, tip: &str) -> Result<Option<u64>> {
        crate::check_head(commit)?;
        for args in [
            &["cat-file", "-e", commit][..],
            &["merge-base", "--is-ancestor", commit, tip],
        ] {
            let out = self
                .exec
                .git(src, args)
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            if out.code == Some(1) {
                return Ok(None);
            }
            ensure!(out.ok, "cannot look for a commit in main ({})", args[0]);
        }
        let range = format!("{commit}..{tip}");
        Ok(Some(
            self.git(src, &["rev-list", "--count", &range])?.parse()?,
        ))
    }

    fn build_program(&self, ask: &Ask, cancel: &Cancel) -> Result<Built> {
        let Ask {
            id,
            repo,
            main_sha,
            row,
        } = ask;
        // As the operator's build of a fixed main: a checkout from the pool of landed
        // commits, main's own recipe, no shared C++ cache and no right to fill any store.
        let body = json!({"id":id,"repo":repo,"unit":row.unit,"head":main_sha,
            "purpose":"main","cold":true});
        let mut record = body.clone();
        record["asked"] = json!({"request":{"body":body}});
        let mut job = self.prepare_as(&record, &[], cancel, false, &|_| ())?;
        ensure!(
            job.checkout == *main_sha
                && job.meta.slot == Some(SlotUse::Cold)
                && job.opts.cxx_bypass().is_some(),
            "a program needs a build directory of its own"
        );
        self.exec
            .keep_apart(&job.ws)
            .map_err(|e| anyhow::anyhow!(e.into_reason()))?;
        if self.exec.platform() == Platform::Macos && self.ssh.is_none() {
            // Else the steps have the lane's Cargo home, which those of a change write.
            let home = format!("{}/cargo-home", job.ws.build);
            self.prepare_tree(&home, &job.ws.tmp)?;
            job.opts.cargo = Some(CargoPaths::Task { home: home.into() });
        }
        // Made for this build alone, and never taken from the store.
        job.landed_resources = false;
        // A program finds its companions by their places beside it.
        job.opts.artifact_paths = true;
        let wanted = needed(&job.recipe, &row.step)?;
        job.recipe.steps.retain(|s| wanted.contains(&s.name));
        // What it could save for later builds is dropped here.
        let driven = self.run_steps(&job, cancel, &mut |_| ()).driven;
        ensure!(!cancel.is_cancelled(), "ended");
        ensure!(!driven.unreachable, "the executor was lost");
        let summary = driven.summary;
        ensure!(summary.status == BuildStatus::Pass, "{}", failure(&summary));
        let step = summary.steps.iter().find(|s| s.name == row.step);
        let step = step.filter(|s| s.status == StepStatus::Pass);
        let step = step.with_context(|| format!("step {} did not run", row.step))?;
        let store = Store::new(&self.cfg.root);
        let from = job.opts.log_dir.join("artifacts").join(&step.name);
        pack(
            &store,
            id,
            row,
            step,
            &from,
            job.opts.artifact_limit.get(),
            job.tree.clone(),
            job.meta.recipe_rev.context("no recipe revision")?,
        )
    }
}

#[cfg(test)]
pub(crate) mod tests;
