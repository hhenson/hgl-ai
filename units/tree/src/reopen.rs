//! A removed place stays refused to the life of the task that it ended with. A later
//! life opens it again, or the operator does by hand. `life.json` lies beside the
//! trees and is moved away with them, so one rename still removes the whole place.
use super::*;
use crate::place::{Place, User, invalid, publish, real_dir};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::ErrorKind;

const LIFE: &str = "life.json";
/// The longest reason, as the override contract has it (override.v2).
const REASON_CHARS: usize = 4096;

/// What a place keeps of the task's lives. The mark of a removed place has the same.
#[derive(Default, Serialize, Deserialize)]
pub(crate) struct Life {
    /// Where the life began: the EVT place at which the issue was opened again. The
    /// first life, and one that no request has named, is 0.
    #[serde(default)]
    pub life: u64,
    /// The task's branch in the place that was removed.
    #[serde(default)]
    pub branch: Option<String>,
    /// Each opening of a removed place, with what its mark said.
    #[serde(default)]
    pub opened: Vec<Value>,
}

fn read(path: &Path) -> Result<Option<Value>> {
    match read_regular(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|_| invalid("invalid record of a place")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(TreeError::io(path, e)),
    }
}

impl Place {
    /// Whether a removed place was opened again. Its mark stays until the next removal.
    pub fn opened(&self) -> Result<bool> {
        let path = self.root.join(LIFE);
        match path.symlink_metadata() {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(TreeError::io(&path, e)),
        }
    }

    /// The life that the place is of, or for a removed place the one that it ended with.
    pub fn life(&self) -> Result<Life> {
        if let Some(life) = read(&self.root.join(LIFE))? {
            return place::parse(&life);
        }
        let Some(mark) = read(&self.mark())? else {
            return Ok(Life::default());
        };
        let mut life: Life = place::parse(&mark)?;
        life.branch = mark["result"]["branch"].as_str().map(str::to_owned);
        Ok(life)
    }

    fn keep_life(&self, life: &Life) -> Result<()> {
        mkdir(&self.root)?;
        publish(&self.root.join(LIFE), life)
    }

    /// Open the removed place. Its cleanup is finished and its mark is on the disk.
    fn open(&self, life: Option<u64>, mut why: Value) -> Result<Life> {
        let mut now = self.life()?;
        let mark = read(&self.mark())?.unwrap_or_default();
        why["after"] = json!({"life":now.life,"result":mark["result"],"old":mark["old"],
            "saved":mark["saved"]});
        now.life = life.unwrap_or(now.life);
        now.opened.push(why);
        self.keep_life(&now)?;
        Ok(now)
    }
}

fn removed(key: &str) -> TreeError {
    TreeError::Refused("removed", format!("place for {key} removed"))
}

impl Trees {
    /// Let a request in by the life that it names, under the place lock. A late one of
    /// an earlier life finds the place removed, whether or not a later life has it now.
    pub(crate) fn admit(&self, p: &Place, life: Option<u64>, user: &User) -> Result<()> {
        if p.removed()? {
            let Some(life) = life else {
                return Err(removed(&p.key));
            };
            if real_dir(&p.retired())? {
                let _guard = self.lock_clone(&p.repo)?;
                self.finish_place(p)?;
            }
            if life <= p.life()?.life {
                return Err(removed(&p.key));
            }
            p.open(Some(life), json!({"at":utc_now_stamp(),"life":life}))?;
            return Ok(());
        }
        let mut now = p.life()?;
        match life {
            Some(life) if life > now.life => {
                p.check_user(Some(user))?;
                now.life = life;
                p.keep_life(&now)
            }
            Some(life) if life < now.life => Err(removed(&p.key)),
            // Builds and test runs name no life yet. A turn without one is of the first.
            None if now.life > 0 && matches!(user, User::Turn { .. }) => Err(removed(&p.key)),
            _ => Ok(()),
        }
    }

    /// The way out by hand: open a removed place again, in the life that it ended with.
    pub(crate) fn reopen(&self, key: &str, reason: &str) -> Result<Value> {
        let p = Place::parse(self, key)?;
        if p.task.is_none() || p.suffix.is_some() {
            return Err(invalid("reopen takes a task's whole place"));
        }
        if reason.trim().is_empty() || reason.chars().count() > REASON_CHARS {
            return Err(invalid("a reason has 1 to 4096 characters"));
        }
        let _held = self.inspect_lock(&p.root)?;
        if !p.removed()? {
            return Err(TreeError::Refused(
                "not-removed",
                format!("{key} is no removed place"),
            ));
        }
        let _guard = self.lock_clone(&p.repo)?;
        if real_dir(&p.retired())? {
            self.finish_place(&p)?;
        }
        self.check_saved(&p)?;
        let at = utc_now_stamp();
        let reason = single_line(reason, 4 * REASON_CHARS);
        let life = p.open(None, json!({"at":at,"reason":reason}))?;
        Ok(json!({"key":key,"opened_at":at,"reason":reason,"branch":life.branch,"life":life.life}))
    }

    /// Refuse while the mark names work that a new tree would start without, of this removal
    /// or of an earlier one: a salvage that is still where the removal put it, or a branch
    /// tip that the forge lacks now. Requires the clone lock.
    fn check_saved(&self, p: &Place) -> Result<()> {
        let mut mark = read(&p.mark())?.unwrap_or_default();
        if self.name_salvaged(&mut mark)? {
            // Before a refusal: the operator can move the index away first.
            publish(&p.mark(), &mark)?;
        }
        let opened = mark["opened"].as_array().map_or(&[][..], Vec::as_slice);
        let unsaved = |what: String| Err(TreeError::Refused("not-on-forge", what));
        let mut left = Vec::new();
        for record in std::iter::once(&mark).chain(opened.iter().map(|o| &o["after"])) {
            for path in saved_files(record) {
                match path.symlink_metadata() {
                    Ok(_) => {
                        // From the work root: a home path is masked in an error.
                        let name = path.strip_prefix(self.layout.root()).unwrap_or(&path);
                        let name = name.display().to_string();
                        if !left.contains(&name) {
                            left.push(name);
                        }
                    }
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    Err(e) => return Err(TreeError::io(&path, e)),
                }
            }
        }
        if !left.is_empty() {
            return unsaved(format!(
                "unsaved work in {}: push it to the task's branch, then move each file away",
                left.join(", ")
            ));
        }
        let earlier = opened.iter().filter_map(|o| o["after"]["old"].as_str());
        let last = mark["old"].as_str();
        let tips_then: Vec<_> = last.into_iter().chain(earlier).collect();
        if tips_then.is_empty() {
            return Ok(());
        }
        let clone = self.ensure_clone(&p.repo)?;
        let (_, tips) = self.pushed_heads(&clone, &p.repo, "")?;
        for old in tips_then {
            check_head(old)?;
            if tips.iter().any(|tip| tip == old) {
                continue;
            }
            // Git drops a commit that no ref names in time: then nobody can push it.
            if last != Some(old) && !self.has_commit(&clone, old)? {
                tracing::warn!(key = %p.key, %old, "an earlier tip of the task's branch is gone");
                continue;
            }
            if !self.is_pushed(&clone, old, &tips)? {
                return unsaved(format!(
                    "the task's branch ended at {old}, which no branch on the forge holds: push it first"
                ));
            }
        }
        Ok(())
    }

    /// Complete the records of a mark that do not name the files of their salvage, as those
    /// of an earlier version. Whether one was changed.
    fn name_salvaged(&self, mark: &mut Value) -> Result<bool> {
        let mut changed = self.name_files(mark)?;
        if let Some(opened) = mark.get_mut("opened").and_then(Value::as_array_mut) {
            for after in opened.iter_mut().filter_map(|o| o.get_mut("after")) {
                changed |= self.name_files(after)?;
            }
        }
        Ok(changed)
    }

    fn name_files(&self, record: &mut Value) -> Result<bool> {
        if record["saved"].is_array() {
            return Ok(false);
        }
        let Some(file) = record["result"]["salvage"].as_str() else {
            return Ok(false);
        };
        let files = self.salvaged(Path::new(file))?;
        if files.is_empty() {
            return Ok(false);
        }
        record["saved"] = json!(files);
        Ok(true)
    }

    /// The files of the salvage at `file`, a patch or an index of patches: each patch, the
    /// bundle beside it and the separate patch of staged changes that it names.
    pub(crate) fn salvaged(&self, file: &Path) -> Result<Vec<PathBuf>> {
        let load = |path: &Path| match std::fs::read(path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(TreeError::io(path, e)),
        };
        let patches: Vec<PathBuf> = if file.extension().is_some_and(|e| e == "json") {
            let Some(index) = load(file)? else {
                return Ok(Vec::new());
            };
            serde_json::from_slice::<BTreeMap<String, PathBuf>>(&index)
                .map_err(|source| TreeError::Json {
                    path: file.to_owned(),
                    source,
                })?
                .into_values()
                .collect()
        } else {
            vec![file.to_owned()]
        };
        let dir = self.layout.salvage_dir();
        let mut files = Vec::new();
        for patch in patches {
            let bundle = patch.with_extension("bundle");
            if bundle.symlink_metadata().is_ok() {
                files.push(bundle);
            }
            let text = load(&patch)?.unwrap_or_default();
            files.extend(
                text.split(|&b| b == b'\n')
                    .filter_map(|line| line.strip_prefix(STAGED_PATCH.as_bytes()))
                    .filter_map(|path| std::str::from_utf8(path).ok())
                    .map(PathBuf::from)
                    // A commit message in the patch can have such a line too.
                    .filter(|path| path.parent() == Some(dir.as_path())),
            );
            files.push(patch);
        }
        Ok(files)
    }
}

/// The salvage that the record of a removal names, with the files that belong to it.
fn saved_files(record: &Value) -> Vec<PathBuf> {
    let saved = record["saved"].as_array().into_iter().flatten();
    std::iter::once(&record["result"]["salvage"])
        .chain(saved)
        .filter_map(Value::as_str)
        .map(PathBuf::from)
        .collect()
}
