//! A removed place stays refused to the life of the task that it ended with. A later
//! life opens it again, or the operator does by hand. `life.json` lies beside the
//! trees and is moved away with them, so one rename still removes the whole place.
use super::*;
use crate::place::{Place, User, invalid, publish, real_dir};
use crate::retire::removal_id;
use hgl_ai_kit::hub::new_id;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;

const LIFE: &str = "life.json";
/// The opening of a place that has no `life.json`, which would say that the place was opened
/// again. Where both are there, this one is of an earlier opening. A task can have left a
/// file of that name: only exactly what [`Place::opening_record`] gives is tree's.
pub(crate) const OPENING: &str = "opening.json";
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
    /// The id of the present opening. A mark has that of the removed place in its receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opening: Option<String>,
    /// Each opening of a removed place, with what its mark said.
    #[serde(default)]
    pub opened: Vec<Value>,
    /// No record says which life ended here. Then no request opens the place, because a
    /// late one could be of that life; only the operator does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub unknown: bool,
}

/// The arguments of `tree reopen`:
/// `KEY --reason TEXT [--branch BRANCH]`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct ReopenAsk<'a> {
    pub key: &'a str,
    pub reason: &'a str,
    pub branch: Option<&'a str>,
}

impl<'a> ReopenAsk<'a> {
    /// Parse the words after `tree reopen`. `None` is a usage error.
    pub fn read(args: &[&'a str]) -> Option<Self> {
        let [key, flags @ ..] = args else {
            return None;
        };
        if key.starts_with("--") {
            return None;
        }
        let (mut reason, mut branch) = (None, None);
        let mut it = flags.iter().copied();
        while let Some(arg) = it.next() {
            let (flag, value) = match arg.split_once('=') {
                Some(pair) => pair,
                None => (arg, it.next()?),
            };
            let given = match flag {
                "--reason" => &mut reason,
                "--branch" => &mut branch,
                _ => return None,
            };
            if given.replace(value).is_some() {
                return None;
            }
        }
        Some(Self {
            key,
            reason: reason?,
            branch,
        })
    }
}

/// The operator's reason as a record has it: on one line, with secrets taken out.
pub(crate) fn stated_reason(reason: &str) -> Result<String> {
    if reason.trim().is_empty() || reason.chars().count() > REASON_CHARS {
        return Err(invalid("a reason has 1 to 4096 characters"));
    }
    Ok(single_line(reason, 4 * REASON_CHARS))
}

fn there(path: &Path) -> bool {
    !matches!(path.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound)
}

fn read(path: &Path) -> Result<Option<Value>> {
    match read_record(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|_| invalid("invalid record of a place")),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(TreeError::io(path, e)),
    }
}

/// Whether something other than a regular file stands at `path`, such as a link.
fn no_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|m| !m.is_file())
}

/// Whether `e` says that what stands there is no record that can be read. Asking again does
/// not change that, unlike a failure of the disk.
fn unreadable(e: &TreeError) -> bool {
    use ErrorKind::{InvalidData, Other, PermissionDenied};
    match e {
        TreeError::Invalid(_) => true,
        TreeError::Io { source, .. } => {
            matches!(source.kind(), InvalidData | Other | PermissionDenied)
        }
        _ => false,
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
        let mark = read(&self.mark())?;
        let numbered = there(&self.numbered());
        // An opened place has its own record. The mark is only of the life before.
        let stands = real_dir(&self.root)? && !read_dir(&self.root)?.is_empty();
        if stands && (mark.is_some() || numbered) {
            return Err(invalid("the place has lost the record of its life"));
        }
        let Some(mark) = mark else {
            if numbered {
                return Err(invalid("the place has lost the mark of its removal"));
            }
            return Ok(Life::default());
        };
        let number = mark["life"].is_u64();
        let whole = match mark.get("result") {
            Some(result) => result["key"] == self.place_key() && result.get("salvage").is_some(),
            // Of a place that was never made here. Earlier versions wrote the key alone.
            None => {
                let alone = mark.as_object().is_some_and(|mark| mark.len() == 1);
                mark["key"] == self.place_key() && (number || alone && !numbered)
            }
        };
        if !whole {
            return Err(invalid("the mark of the removed place is not whole"));
        }
        let mut life: Life = place::parse(&mark)?;
        life.unknown |= !number && mark.get("result").is_some();
        // A later life was opened since, whose place and mark are lost.
        let last = read(&self.numbered()).ok().flatten();
        let last = last.and_then(|last| last["life"].as_u64());
        life.unknown |= last.is_some_and(|last| last > life.life);
        life.branch = mark["result"]["branch"].as_str().map(str::to_owned);
        Ok(life)
    }

    /// Beside the place, and written once a request numbers its life and at each removal, also
    /// of the first life. Without it a place with no record was never numbered or removed.
    pub fn numbered(&self) -> PathBuf {
        self.root.with_file_name(format!(
            ".life-{}",
            self.root.file_name().unwrap().to_string_lossy()
        ))
    }

    /// Where a renewal that is not over saved the place's mark, more than once if it stopped.
    pub fn moving(&self) -> Vec<PathBuf> {
        let number = read(&self.numbered()).ok().flatten().unwrap_or_default();
        let saved = number["moving"].as_array().into_iter().flatten();
        let saved = saved.filter_map(|to| to.as_str().map(PathBuf::from));
        saved.filter(|to| there(to)).collect()
    }

    /// The receipt in the new mark of a renewal that is not over.
    pub fn renewed(&self) -> Option<Value> {
        self.life().ok()?;
        let mut mark = read(&self.mark()).ok().flatten()?;
        let receipt = mark["result"].take();
        (!self.moving().is_empty() && receipt["salvage"].is_string()).then_some(receipt)
    }

    pub fn end_renewal(&self) -> Result<()> {
        let mut number = read(&self.numbered())?.unwrap_or_default();
        number["moving"] = Value::Null;
        publish(&self.numbered(), &number)
    }

    /// Whether the retired place does not contradict the life in its removal's journal.
    pub fn life_agrees(&self, journal: &Value) -> bool {
        let Some(life) = journal["life"].as_u64() else {
            return false;
        };
        match read(&self.retired().join(LIFE)) {
            Ok(Some(own)) => own["life"].as_u64().is_none_or(|own| own <= life),
            _ => true,
        }
    }

    /// [`Place::life`] of a place whose records may be damaged. Only the record that has the
    /// last word counts: an older one would let a late request of an ended life in.
    pub fn life_left(&self) -> Life {
        let retired = self.retired();
        if there(&retired) {
            return self.retired_life_left(&retired);
        }
        let life = self.root.join(LIFE);
        let first = !there(&self.mark()) && !there(&self.numbered());
        if !there(&life) && there(&self.root) && first {
            // Its first life, which no record names.
            return Life::default();
        }
        // Of a place that stands, a mark is only that of the life before.
        let path = if there(&life) || there(&self.root) {
            life
        } else {
            self.mark()
        };
        let mut text = read(&path).ok().flatten().unwrap_or_default();
        if text["result"]["key"]
            .as_str()
            .is_some_and(|key| key != self.place_key())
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

    /// [`Place::life_left`] of a retired place. The removal's journal may end a later life
    /// than the checkout's own `life.json`; preserve the recorded end even when missing
    /// salvage files keep the journal from being whole.
    fn retired_life_left(&self, retired: &Path) -> Life {
        let own_path = retired.join(LIFE);
        let journal_path = self.journal_path(retired);
        let mark_path = self.mark();
        let own_record = |path: &Path| -> Option<Value> {
            let v = read(path).ok().flatten()?;
            if v["superseded"] == true {
                return None;
            }
            if v["result"]["key"]
                .as_str()
                .is_some_and(|key| key != self.place_key())
            {
                return None;
            }
            Some(v)
        };
        let journal = own_record(&journal_path).or_else(|| own_record(&mark_path));
        let own = read(&own_path).ok().flatten();
        let base = journal.as_ref().or(own.as_ref());
        let mut life = base
            .and_then(|v| place::parse::<Life>(v).ok())
            .unwrap_or_default();
        if life.branch.is_none() {
            life.branch = [journal.as_ref(), own.as_ref()]
                .into_iter()
                .flatten()
                .find_map(|v| {
                    v["result"]["branch"]
                        .as_str()
                        .or(v["branch"].as_str())
                        .map(str::to_owned)
                });
        }
        if life.opened.is_empty()
            && let Some(opened) = own.as_ref().and_then(|v| v["opened"].as_array()).cloned()
        {
            life.opened = opened;
        }
        let journal_num = journal.as_ref().and_then(|v| v["life"].as_u64());
        let own_num = own.as_ref().and_then(|v| v["life"].as_u64());
        let recorded = [journal_num, own_num].into_iter().flatten().max();
        let numbered = read(&self.numbered())
            .ok()
            .flatten()
            .and_then(|v| v["life"].as_u64());
        life.life = [recorded, numbered]
            .into_iter()
            .flatten()
            .max()
            .unwrap_or(0);
        let own_unknown = there(&own_path) && own_num.is_none();
        let explicit_unknown = journal.as_ref().is_some_and(|v| v["unknown"] == true)
            || own.as_ref().is_some_and(|v| v["unknown"] == true);
        let lost_later = matches!((numbered, recorded), (Some(n), Some(r)) if n > r);
        life.unknown |= recorded.is_none() || own_unknown || explicit_unknown || lost_later;
        life
    }

    /// The id of the present opening of a task's place that stands. `None` where none is on
    /// record, as in a place from before openings had an id, or in one that lost the record of its
    /// life. Requires the place lock.
    pub fn opening(&self) -> Result<Option<String>> {
        if self.task.is_none() {
            return Ok(None);
        }
        if self.opened()? {
            if no_file(&self.root.join(LIFE)) {
                return Ok(None);
            }
            let id = match self.life() {
                Err(e) if unreadable(&e) => None,
                life => life?.opening,
            };
            return Ok(id.filter(|id| removal_id(id)));
        }
        self.first_opening(&self.root)
    }

    /// The id that tree wrote in `opening.json` of the place, which is at `root` now. It counts
    /// only in a first life: each later one leaves a trace beside the place.
    fn first_opening(&self, root: &Path) -> Result<Option<String>> {
        if there(&self.mark()) || there(&self.numbered()) {
            return Ok(None);
        }
        self.own_opening(root)
    }

    fn own_opening(&self, root: &Path) -> Result<Option<String>> {
        let path = root.join(OPENING);
        if no_file(&path) {
            return Ok(None);
        }
        let text = match read_record(&path).map_err(|e| TreeError::io(&path, e)) {
            Err(TreeError::Io { source, .. }) if source.kind() == ErrorKind::NotFound => {
                return Ok(None);
            }
            Err(e) if unreadable(&e) => return Ok(None),
            text => text?,
        };
        let record: Value = serde_json::from_str(&text).unwrap_or_default();
        let id = record["opening"].as_str().filter(|id| removal_id(id));
        // To the letter: a saved answer of `make` has the key and the opening too, and a file
        // with anything more in it can be the only copy of that.
        let own = id.filter(|id| {
            let whole = self.opening_record(id).to_string();
            text == whole
        });
        Ok(own.map(str::to_owned))
    }

    /// All that `opening.json` holds. Its names are in order, as some builds of JSON sort them.
    pub(crate) fn opening_record(&self, id: &str) -> Value {
        json!({"key":self.place_key(),"opening":id,"record":"tree.opening.v1"})
    }

    /// Whether `opening.json` in the place is tree's, and no file that a task left.
    pub(crate) fn owns_opening(&self) -> bool {
        matches!(self.own_opening(&self.root), Ok(Some(_)))
    }

    /// Move what a task left at the name of the record to a free name beside it, where a
    /// removal finds it with the task's other files.
    fn clear_opening(&self) -> Result<()> {
        let path = self.root.join(OPENING);
        if !there(&path) || self.owns_opening() {
            return Ok(());
        }
        let to = (1u64..)
            .map(|n| self.root.join(format!("{OPENING}.{n}")))
            .find(|to| !there(to))
            .expect("a free name");
        std::fs::rename(&path, &to).map_err(|e| TreeError::io(&path, e))
    }

    /// [`Place::opening`], with a new id where none is on record. The place's directory is
    /// there.
    pub(crate) fn keep_opening(&self) -> Result<String> {
        if let Some(id) = self.opening()? {
            return Ok(id);
        }
        // A place that lost its life gets no id.
        let mut now = self.life()?;
        let id = new_id();
        if self.opened()? {
            now.opening = Some(id.clone());
            publish(&self.root.join(LIFE), &now)?;
        } else {
            self.clear_opening()?;
            publish(&self.root.join(OPENING), &self.opening_record(&id))?;
        }
        Ok(id)
    }

    /// The id of the opening that a retired place had. The removal's own journal has the last
    /// word: only without one is the place still whole, with its own records.
    pub(crate) fn retired_opening(&self) -> Option<String> {
        self.task.as_ref()?;
        let retired = self.retired();
        let valid = |id: &Value| {
            let id = id.as_str().filter(|id| removal_id(id));
            id.map(str::to_owned)
        };
        for path in [self.journal_path(&retired), self.mark()] {
            if let Ok(Some(journal)) = read(&path)
                && journal["superseded"] != true
                && journal["result"]["key"] == self.place_key()
            {
                return valid(&journal["result"]["opening"]);
            }
        }
        let life = retired.join(LIFE);
        if there(&life) {
            return valid(&read(&life).ok()??["opening"]);
        }
        self.first_opening(&retired).ok()?
    }

    fn keep_life(&self, life: &Life) -> Result<()> {
        mkdir(&self.root)?;
        publish(&self.root.join(LIFE), life)?;
        self.keep_number(life.life)
    }

    pub(crate) fn keep_number(&self, life: u64) -> Result<()> {
        publish(&self.numbered(), &json!({"life":life}))
    }

    /// Open the removed place. Its cleanup is finished and its mark is on the disk.
    fn open(&self, life: Option<u64>, branch: Option<&str>, mut why: Value) -> Result<Life> {
        let mut now = self.life()?;
        let mark = read(&self.mark())?.unwrap_or_default();
        // As the mark has them: each alone can name what is left, and a reopening completes
        // a record without `saved`, as from an earlier version. A long `kept` is trimmed to
        // its directory (as the answer had it), while a short one stays whole for `--id` replay.
        let result = crate::retire::told(mark["result"].clone());
        let mut after = json!({"life":now.life,"result":result,"old":mark["old"],
            "saved":mark["saved"],"files":mark["files"],"kept":mark["kept"]});
        if let Some(ids) = mark.get("ids") {
            after["ids"] = ids.clone();
        }
        if let Some(branch) = branch {
            now.branch = Some(branch.to_owned());
        }
        if why.get("reason").is_some() {
            why["branch"] = json!(now.branch);
        }
        why["after"] = after;
        now.life = life.unwrap_or(now.life);
        now.unknown = false;
        now.opening = Some(new_id());
        now.opened.push(why);
        self.keep_life(&now)?;
        Ok(now)
    }

    /// What removals of this place in earlier lives saved and is still there, each as
    /// `tree remove`'s `salvage` named it.
    pub(crate) fn earlier_saved(&self) -> Result<Vec<String>> {
        let life = self.life()?;
        let mut found = Vec::new();
        for record in life.opened.iter().map(|o| &o["after"]) {
            let mut added = false;
            for path in keep::saved_paths(record) {
                if there(Path::new(&path)) {
                    if !found.contains(&path) {
                        found.push(path);
                    }
                    added = true;
                }
            }
            if !added {
                for file in record["files"].as_array().into_iter().flatten() {
                    if let Some(path) = file["path"].as_str()
                        && there(Path::new(path))
                    {
                        let path = path.to_owned();
                        if !found.contains(&path) {
                            found.push(path);
                        }
                    }
                }
            }
        }
        Ok(found)
    }
}

fn removed(key: &str) -> TreeError {
    TreeError::Refused("removed", format!("place for {key} removed"))
}

impl Trees {
    /// Let a request in by the life that it names, under the place lock. A late one of
    /// an earlier life finds the place removed, whether or not a later life has it now.
    /// `check` can still refuse one that would be let in, by the record of the place as it
    /// stands: it comes before anything is written, a stopped release's record included.
    pub(crate) fn admit(
        &self,
        p: &Place,
        life: Option<u64>,
        user: &User,
        check: &dyn Fn(&Life) -> Result<()>,
    ) -> Result<()> {
        if p.removed()? {
            let Some(life) = life else {
                return Err(removed(&p.key));
            };
            if real_dir(&p.retired())? {
                let left = p.life_left();
                if !left.unknown && life > left.life {
                    check(&left)?;
                }
                let _guard = self.lock_clone(&p.repo)?;
                // `p` can be a copy. What was removed is the whole place.
                self.finish_place(&Place::parse(self, &p.place_key())?)?;
            }
            let ended = p.life()?;
            if ended.unknown || life <= ended.life {
                return Err(removed(&p.key));
            }
            check(&ended)?;
            p.open(Some(life), None, json!({"at":utc_now_stamp(),"life":life}))?;
            return Ok(());
        }
        let mut now = p.life()?;
        match life {
            Some(life) if life > now.life => {
                check(&now)?;
                p.check_user(Some(user))?;
                now.life = life;
                // One record has both: no stop leaves the later life under the old id.
                now.opening = Some(new_id());
                p.keep_life(&now)
            }
            Some(life) if life < now.life => Err(removed(&p.key)),
            // Builds and test runs name no life yet. A turn without one is of the first.
            None if now.life > 0 && matches!(user, User::Turn { .. }) => Err(removed(&p.key)),
            _ => {
                check(&now)?;
                // An earlier version numbered it, or a stop came between the two records.
                if p.opened()? && !there(&p.numbered()) {
                    p.keep_number(now.life)?;
                }
                Ok(())
            }
        }
    }

    /// The way out by hand: open a removed place again, in the life that it ended with.
    #[cfg(test)]
    pub(crate) fn reopen(&self, key: &str, reason: &str) -> Result<Value> {
        self.reopen_with_branch(key, reason, None)
    }

    pub(crate) fn reopen_asked(&self, ask: &ReopenAsk<'_>) -> Result<Value> {
        self.reopen_with_branch(ask.key, ask.reason, ask.branch)
    }

    pub(crate) fn reopen_with_branch(
        &self,
        key: &str,
        reason: &str,
        branch: Option<&str>,
    ) -> Result<Value> {
        let p = Place::parse(self, key)?;
        if p.task.is_none() || p.suffix.is_some() {
            return Err(invalid("reopen takes a task's whole place"));
        }
        self.past(&p, self.reopen_place(&p, reason, branch))
    }

    fn reopen_place(&self, p: &Place, reason: &str, branch: Option<&str>) -> Result<Value> {
        let key = &p.key;
        let reason = stated_reason(reason)?;
        if let Some(branch) = branch {
            check_branch(branch).map_err(|_| invalid("invalid branch name"))?;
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
        let life = p.open(None, branch, json!({"at":at,"reason":reason}))?;
        Ok(json!({"key":key,"opened_at":at,"reason":reason,"branch":life.branch,"life":life.life}))
    }

    /// The mark of a place that is gone cannot be read, so no life gets past it. For the
    /// operator: save it, and mark the place anew. A reopening by hand waits until someone
    /// dealt with what is saved, since it may name unsaved work. The renewal is over with
    /// [`Place::end_renewal`].
    pub(crate) fn renew_mark(&self, p: &Place, request_id: Option<&str>) -> Result<Value> {
        let mark = p.mark();
        let life = p.life_left();
        let number = read(&p.numbered()).ok().flatten();
        let mut number = number
            .filter(|number| number["life"].is_u64())
            .unwrap_or_else(|| json!({"life":life.life}));
        // Each has a directory of its own: none takes the name of another.
        let mut saved = p.moving();
        // A file that an earlier try linked is saved.
        let id = |path: &Path| path.symlink_metadata().ok().map(|m| (m.dev(), m.ino()));
        if there(&mark) && !saved.iter().any(|to| id(to) == id(&mark)) {
            saved.push(self.mark_dir(p)?);
            // Named before it is there. This also keeps the task's place shut until the
            // next mark.
            number["moving"] = json!(saved);
            publish(&p.numbered(), &number)?;
            let to = &saved[saved.len() - 1];
            // No file replaces a directory.
            let moved = if mark.is_dir() {
                std::fs::rename(&mark, to)
            } else {
                std::fs::hard_link(&mark, to)
            };
            moved.map_err(|e| TreeError::io(&mark, e))?;
        }
        let salvage = match saved.as_slice() {
            [only] => only.clone(),
            all => {
                let named = all.iter().enumerate();
                self.write_index(
                    &named
                        .map(|(n, path)| (n.to_string(), path.clone()))
                        .collect(),
                )?
            }
        };
        let mut receipt = json!({"key":p.key,"dir":p.root,"branch":life.branch,"local_branch":null,
            "freed_bytes":0,"trees":[],"salvage":salvage,"deregistered":false,"marked":true});
        if !life.unknown {
            receipt["life"] = life.life.into();
        }
        if let Some(id) = request_id {
            receipt["id"] = id.into();
        }
        publish(
            &mark,
            &json!({"result":receipt,"old":null,"life":life.life,"unknown":life.unknown,
                "opened":life.opened,"saved":[salvage]}),
        )?;
        Ok(receipt)
    }

    /// Refuse while the mark names work that a new tree would start without, of this removal
    /// or of an earlier one: a salvage that is still where the removal put it, or a branch
    /// tip that the forge lacks now. Requires the clone lock.
    fn check_saved(&self, p: &Place) -> Result<()> {
        let unknown = p.life()?.unknown;
        let mut mark = read(&p.mark())?.unwrap_or_default();
        if self.name_salvaged(&mut mark)? {
            // Before a refusal: the operator can move the index away first.
            publish(&p.mark(), &mark)?;
        }
        let opened = mark["opened"].as_array().map_or(&[][..], Vec::as_slice);
        let unsaved = |what: String| {
            // A later life gets past the mark, unless nobody knows which one is later.
            let later = "; or close the issue and open it again: its next life has a new place";
            let later = if unknown { "" } else { later };
            Err(TreeError::Refused("not-on-forge", format!("{what}{later}")))
        };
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

    /// The files of the salvage at `file`, a patch or an index of patches, for a record that
    /// does not name them: each patch, the bundle beside it and its patch of staged changes.
    fn salvaged(&self, file: &Path) -> Result<Vec<PathBuf>> {
        let patches: Vec<PathBuf> = if file.extension().is_some_and(|e| e == "json") {
            let Some(index) = saved_text(file)? else {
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
        let mut files = Vec::new();
        for patch in patches {
            let bundle = patch.with_extension("bundle");
            if bundle.symlink_metadata().is_ok() {
                files.push(bundle);
            }
            if let Some(text) = saved_text(&patch)? {
                files.extend(self.staged_beside(&text)?);
            }
            files.push(patch);
        }
        Ok(files)
    }

    /// The patch of staged changes that the salvage patch `text` names after its commits. A
    /// commit message can have such a line too, so the file must say that it is of the same
    /// tree and checkout.
    fn staged_beside(&self, text: &[u8]) -> Result<Option<PathBuf>> {
        let lines = || text.split(|&b| b == b'\n');
        let named = lines()
            .rev()
            .find_map(|line| line.strip_prefix(STAGED_PATCH.as_bytes()))
            .and_then(|path| std::str::from_utf8(path).ok())
            .map(PathBuf::from)
            .filter(|path| path.parent() == Some(self.layout.salvage_dir().as_path()));
        let checkout = lines()
            .nth(2)
            .and_then(|line| line.strip_prefix(b"# checkout: "));
        let (Some(path), Some(checkout)) = (named, checkout) else {
            return Ok(None);
        };
        if !salvage_of(lines().next()).is_some_and(|tree| named_for(&path, tree)) {
            return Ok(None);
        }
        let Some(staged) = saved_text(&path)? else {
            // What stands there and is no regular file is named unread.
            return Ok(path.symlink_metadata().is_ok().then_some(path));
        };
        let mut theirs = staged.split(|&b| b == b'\n');
        let same_tree = salvage_of(theirs.next()) == salvage_of(lines().next());
        let base = theirs
            .next()
            .and_then(|line| line.strip_prefix(b"# staged changes against "));
        Ok((same_tree && base == Some(checkout)).then_some(path))
    }
}

/// The first line of a salvage patch without its time.
fn salvage_of(line: Option<&[u8]>) -> Option<&[u8]> {
    let line = line?.strip_prefix(b"# hgl-ai salvage of ")?;
    let end = line.windows(4).rposition(|w| w == b" at ")?;
    Some(&line[..end])
}

/// Whether `path` has the name that a salvage patch of `tree`, `<seat> <repo>#<issue>`, gets:
/// `<seat>-<repo>-<issue>-<time>.patch`, with `-<n>` after the time where that was taken.
fn named_for(path: &Path, tree: &[u8]) -> bool {
    let time = || {
        let (seat, task) = std::str::from_utf8(tree).ok()?.split_once(' ')?;
        let (repo, issue) = task.rsplit_once('#')?;
        let name = path.file_name()?.to_str()?;
        name.strip_prefix(&format!("{seat}-{repo}-{issue}-"))?
            .strip_suffix(".patch")
    };
    time().is_some_and(|time| {
        let (time, n) = time.split_once('-').unwrap_or((time, "2"));
        parse_stamp(time).is_some() && !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())
    })
}

/// What a file of a salvage says. `None` where it is gone or no regular file: one that
/// stands there still refuses the opening, unread.
fn saved_text(path: &Path) -> Result<Option<Vec<u8>>> {
    use std::io::Read;
    match path.symlink_metadata() {
        Ok(m) if m.is_file() => {}
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(TreeError::io(path, e)),
    }
    let mut text = Vec::new();
    open_regular(path)
        .and_then(|mut file| file.read_to_end(&mut text))
        .map_err(|e| TreeError::io(path, e))?;
    Ok(Some(text))
}

/// Each place where the record of a removal says that work is saved, with each file of it.
fn saved_files(record: &Value) -> Vec<PathBuf> {
    let mut paths: Vec<_> = keep::saved_paths(record)
        .into_iter()
        .map(PathBuf::from)
        .collect();
    for file in record["files"].as_array().into_iter().flatten() {
        if let Some(path) = file["path"].as_str().map(PathBuf::from)
            && !paths.contains(&path)
        {
            paths.push(path);
        }
    }
    paths
}

#[test]
fn reopen_ask_parses_reason_and_optional_branch() {
    assert_eq!(
        ReopenAsk::read(&["host-a=demo=12", "--reason", "again"]),
        Some(ReopenAsk {
            key: "host-a=demo=12",
            reason: "again",
            branch: None,
        })
    );
    assert_eq!(
        ReopenAsk::read(&[
            "host-a=demo=12",
            "--reason",
            "again",
            "--branch",
            "v3/q12-task"
        ]),
        Some(ReopenAsk {
            key: "host-a=demo=12",
            reason: "again",
            branch: Some("v3/q12-task"),
        })
    );
    assert_eq!(
        ReopenAsk::read(&["host-a=demo=12", "--branch=v3/q12-task", "--reason=a=b"]),
        Some(ReopenAsk {
            key: "host-a=demo=12",
            reason: "a=b",
            branch: Some("v3/q12-task"),
        })
    );
    for bad in [
        &[][..],
        &["host-a=demo=12"][..],
        &["--reason", "again"][..],
        &["host-a=demo=12", "--branch", "v3/q12-task"][..],
        &["host-a=demo=12", "--reason", "a", "--reason", "b"][..],
        &[
            "host-a=demo=12",
            "--reason",
            "a",
            "--branch",
            "b1",
            "--branch",
            "b2",
        ][..],
        &["host-a=demo=12", "--reason", "a", "--branch"][..],
        &["host-a=demo=12", "--reason", "a", "--unknown", "x"][..],
    ] {
        assert_eq!(ReopenAsk::read(bad), None, "{bad:?}");
    }
}

#[test]
fn a_salvage_patch_is_named_for_one_tree() {
    for (name, own) in [
        ("task-demo-12-20261224T000000Z.patch", true),
        ("task-demo-12-20261224T000000Z-3.patch", true),
        // Of the repository `demo-12`.
        ("task-demo-12-99-20261224T000000Z.patch", false),
        ("task-demo-12-99-20261224T000000Z-3.patch", false),
        ("task-demo-99-20261224T000000Z.patch", false),
        ("task-demo-12-20261224T000000Z-.patch", false),
        ("task-demo-12-20261224T000000Z.bundle", false),
        ("task-demo-12-.patch", false),
    ] {
        assert_eq!(named_for(Path::new(name), b"task demo#12"), own, "{name}");
    }
}
