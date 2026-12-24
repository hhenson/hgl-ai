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
    /// No record says which life ended here. Then no request opens the place, because a
    /// late one could be of that life; only the operator does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unknown: bool,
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
            if !life["life"].is_u64() {
                return Err(invalid("the record of the place names no life"));
            }
            return place::parse(&life);
        }
        let Some(mark) = read(&self.mark())? else {
            return Ok(Life::default());
        };
        // An opened place has its own record. The mark is only of the life before.
        if real_dir(&self.root)? && !read_dir(&self.root)?.is_empty() {
            return Err(invalid("the place has lost the record of its life"));
        }
        let mut life: Life = place::parse(&mark)?;
        life.branch = mark["result"]["branch"].as_str().map(str::to_owned);
        Ok(life)
    }

    /// [`Place::life`] of a place whose records may be damaged. Only the record that has the
    /// last word counts: an older one would let a late request of an ended life in.
    pub fn life_left(&self) -> Life {
        let there = |path: &PathBuf| !matches!(path.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound);
        let retired = self.retired();
        let path = if there(&retired) {
            let life = retired.join(LIFE);
            if there(&life) {
                life
            } else {
                self.journal_path(&retired)
            }
        } else {
            let life = self.root.join(LIFE);
            if !there(&life) && there(&self.root) && !there(&self.mark()) {
                // Its first life, which no record names.
                return Life::default();
            }
            // Of a place that stands, a mark is only that of the life before.
            if there(&life) || there(&self.root) {
                life
            } else {
                self.mark()
            }
        };
        let mut text = read(&path).ok().flatten().unwrap_or_default();
        if text["result"]["key"]
            .as_str()
            .is_some_and(|key| key != self.key)
        {
            text = Value::Null;
        }
        let mut life = place::parse::<Life>(&text).unwrap_or_default();
        let number = text["life"].as_u64();
        life.life = number.unwrap_or_default();
        life.unknown |= number.is_none();
        if let Some(branch) = text["result"]["branch"]
            .as_str()
            .or(text["branch"].as_str())
        {
            life.branch = Some(branch.to_owned());
        }
        life
    }

    fn keep_life(&self, life: &Life) -> Result<()> {
        mkdir(&self.root)?;
        publish(&self.root.join(LIFE), life)
    }

    /// Open the removed place. Its cleanup is finished and its mark is on the disk.
    fn open(&self, life: Option<u64>, mut why: Value) -> Result<Life> {
        let mut now = self.life()?;
        let mark = read(&self.mark())?.unwrap_or_default();
        why["after"] = json!({"life":now.life,"result":mark["result"],"old":mark["old"]});
        now.life = life.unwrap_or(now.life);
        now.unknown = false;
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
            let ended = p.life()?;
            if ended.unknown || life <= ended.life {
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
        self.past(&p, self.reopen_place(&p, reason))
    }

    fn reopen_place(&self, p: &Place, reason: &str) -> Result<Value> {
        let key = &p.key;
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
            self.finish_place(p)?;
        }
        self.check_saved(p)?;
        let at = utc_now_stamp();
        let reason = single_line(reason, 4 * REASON_CHARS);
        let life = p.open(None, json!({"at":at,"reason":reason}))?;
        Ok(json!({"key":key,"opened_at":at,"reason":reason,"branch":life.branch,"life":life.life}))
    }

    /// The mark of a place that is gone cannot be read, so no life gets past it. For the
    /// operator: save it, and mark the place anew. A reopening by hand waits until someone
    /// dealt with what is saved, since it may name unsaved work.
    pub(crate) fn renew_mark(&self, p: &Place) -> Result<Value> {
        let salvage = self.layout.salvage_dir();
        real_dir(&salvage)?;
        mkdir(&salvage)?;
        let name = p.root.file_name().unwrap_or_default().to_string_lossy();
        let mark = p.mark();
        let life = p.life_left();
        // Each has a directory of its own: none takes the name of another.
        let dir = tempfile::Builder::new()
            .prefix(&format!("mark-{name}-"))
            .tempdir_in(&salvage)
            .map_err(|e| TreeError::io(&salvage, e))?;
        let saved = dir.path().join("mark.json");
        std::fs::hard_link(&mark, &saved).map_err(|e| TreeError::io(&mark, e))?;
        let _ = dir.keep();
        let receipt = json!({"key":p.key,"dir":p.root,"branch":life.branch,"local_branch":null,
            "freed_bytes":0,"trees":[],"salvage":saved,"deregistered":false,"marked":true});
        publish(
            &mark,
            &json!({"result":receipt,"old":null,"life":life.life,"unknown":life.unknown,
                "opened":life.opened}),
        )?;
        Ok(receipt)
    }

    /// Refuse while the mark names work that a new tree would start without: a salvage
    /// that is still where the removal put it, or a branch tip that the forge lacks now.
    /// Requires the clone lock.
    fn check_saved(&self, p: &Place) -> Result<()> {
        let mark = read(&p.mark())?.unwrap_or_default();
        let unsaved = |what: String| {
            // A later life gets past the mark, unless nobody knows which one is later.
            let later = "; or close the issue and open it again: its next life has a new place";
            let later = if mark["unknown"] == true { "" } else { later };
            Err(TreeError::Refused("not-on-forge", format!("{what}{later}")))
        };
        if let Some(saved) = mark["result"]["salvage"].as_str() {
            match Path::new(saved).symlink_metadata() {
                Ok(_) => {
                    // From the work root: a home path is masked in an error.
                    let name = Path::new(saved);
                    let name = name.strip_prefix(self.layout.root()).unwrap_or(name);
                    let name = name.display();
                    return unsaved(format!(
                        "unsaved work in {name}: push it to the task's branch, then move the file away"
                    ));
                }
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(TreeError::io(Path::new(saved), e)),
            }
        }
        if let Some(old) = mark["old"].as_str() {
            check_head(old)?;
            let clone = self.ensure_clone(&p.repo)?;
            let (_, tips) = self.pushed_heads(&clone, &p.repo, "")?;
            if !tips.iter().any(|tip| tip == old) && !self.is_pushed(&clone, old, &tips)? {
                return unsaved(format!(
                    "the task's branch ended at {old}, which no branch on the forge holds: push it first"
                ));
            }
        }
        Ok(())
    }
}
