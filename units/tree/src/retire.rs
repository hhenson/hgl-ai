//! One preflight and one rename for the entire place. A retired directory is
//! already a tombstone. Retrying remove finishes pruning even after a stop.
use super::*;
use crate::place::{Place, invalid, publish, real_dir};
use serde_json::{Value, json};

const JOURNAL: &str = ".removal.json";
/// The longest list of files that an answer has. The bridge reads 1 MiB of an answer, and the
/// names alone can be more than that.
const TOLD_BYTES: usize = 64 << 10;

/// The receipt as an answer has it: of a long `kept` only the directory. The removal's record
/// on the disk has the whole list.
pub(crate) fn told(mut receipt: Value) -> Value {
    if let Some(copies) = receipt.get_mut("kept").and_then(Value::as_object_mut)
        && json!(copies).to_string().len() > TOLD_BYTES
    {
        copies.retain(|name, _| name == "dir");
    }
    receipt
}

impl Place {
    /// Where a removal's journal is, with the place at `root`. A task's moves with the
    /// whole place so its permanent mark cannot precede the rename. Main has no tombstone
    /// and its root is the checkout itself, which must stay retryable until the rename.
    pub(crate) fn journal_path(&self, root: &Path) -> PathBuf {
        if self.task.is_some() {
            root.join(JOURNAL)
        } else {
            self.mark()
        }
    }
}

/// The arguments of v3's `tree remove`:
/// `PLACE [--salvage] [--life N | --opening OPENING] [--id ID]`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RemoveAsk<'a> {
    pub key: &'a str,
    pub salvage: bool,
    pub life: Option<&'a str>,
    pub opening: Option<&'a str>,
    pub id: Option<&'a str>,
}

impl<'a> RemoveAsk<'a> {
    /// Parse the words after `tree remove`. `None` is a usage error (or v2's form).
    pub fn read(args: &[&'a str]) -> Option<Self> {
        let [key, flags @ ..] = args else {
            return None;
        };
        if key.starts_with("--") {
            return None;
        }
        let mut salvage = false;
        let (mut life, mut opening, mut id) = (None, None, None);
        let mut it = flags.iter().copied();
        while let Some(arg) = it.next() {
            if arg == "--salvage" {
                if salvage {
                    return None;
                }
                salvage = true;
                continue;
            }
            let (flag, value) = match arg.split_once('=') {
                Some(pair) => pair,
                None => (arg, it.next()?),
            };
            let given = match flag {
                "--life" => &mut life,
                "--opening" => &mut opening,
                "--id" => &mut id,
                _ => return None,
            };
            if given.replace(value).is_some() {
                return None;
            }
        }
        if life.is_some() && opening.is_some() {
            return None;
        }
        Some(Self {
            key,
            salvage,
            life,
            opening,
            id,
        })
    }
}

/// Validated options of a v3 `tree remove`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Remove<'a> {
    pub salvage: bool,
    pub life: Option<u64>,
    /// Remove the place only in this opening.
    pub opening: Option<&'a str>,
    pub id: Option<&'a str>,
}

enum Recorded {
    Done(Value),
    Renewing(Value),
    Retired,
}

pub(crate) fn removal_id(s: &str) -> bool {
    (1..=160).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn parse_life(s: &str) -> Result<u64> {
    let canonical = s == "0"
        || (s.starts_with(|c: char| matches!(c, '1'..='9'))
            && s.bytes().all(|b| b.is_ascii_digit()));
    if !canonical {
        return Err(invalid("invalid life"));
    }
    s.parse().map_err(|_| invalid("invalid life"))
}

fn read_json(path: &Path) -> Option<Value> {
    read_record(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
}

fn read_optional_json(path: &Path) -> Result<Option<Value>> {
    match read_record(path) {
        Ok(text) => serde_json::from_str(&text)
            .map(Some)
            .map_err(|_| invalid("invalid removal record")),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(TreeError::io(path, e)),
    }
}

fn record_matches_id(record: &Value, key: &str, id: &str) -> Option<Value> {
    let receipt = &record["result"];
    if receipt["key"] != key {
        return None;
    }
    let direct = receipt["id"].as_str() == Some(id);
    let extra = record["ids"]
        .as_array()
        .is_some_and(|ids| ids.iter().any(|v| v.as_str() == Some(id)));
    (direct || extra).then(|| receipt.clone())
}

fn opened_matches_id(record: &Value, key: &str, id: &str) -> Option<Value> {
    record["opened"]
        .as_array()?
        .iter()
        .rev()
        .find_map(|o| record_matches_id(&o["after"], key, id))
}

impl Trees {
    /// `remove`: a whole place. With `salvage`, for the operator, each state of the place has
    /// an end: what tree cannot save as patches it keeps whole (`keep.rs`).
    #[cfg(all(test, feature = "integration"))]
    pub(crate) fn remove_place(&self, key: &str, salvage: bool) -> Result<Value> {
        self.remove_with(
            key,
            Remove {
                salvage,
                life: None,
                opening: None,
                id: None,
            },
        )
    }

    pub(crate) fn remove_asked(&self, ask: &RemoveAsk<'_>) -> Result<Value> {
        let life = ask.life.map(parse_life).transpose()?;
        if let Some(id) = ask.id
            && !removal_id(id)
        {
            return Err(invalid("invalid removal id"));
        }
        if let Some(opening) = ask.opening
            && !removal_id(opening)
        {
            return Err(invalid("invalid opening"));
        }
        self.remove_with(
            ask.key,
            Remove {
                salvage: ask.salvage,
                life,
                opening: ask.opening,
                id: ask.id,
            },
        )
    }

    fn remove_with(&self, key: &str, ask: Remove<'_>) -> Result<Value> {
        let p = Place::parse(self, key)?;
        if p.suffix.is_some() {
            return Err(invalid("remove takes a whole place"));
        }
        if ask.life.is_some() && p.task.is_none() {
            return Err(invalid("--life is for a task's place"));
        }
        if ask.opening.is_some() && p.task.is_none() {
            return Err(invalid("--opening is for a task's place"));
        }
        self.past(&p, self.retire(&p, ask).map(told))
    }

    fn retire(&self, p: &Place, ask: Remove<'_>) -> Result<Value> {
        let key = &p.key;
        let _held = self.inspect_lock(&p.root)?;
        if let Some(id) = ask.id {
            match self.recorded_removal(p, id)? {
                Some(Recorded::Done(receipt)) => {
                    return self.repeated_receipt(p, receipt, id, ask.salvage);
                }
                Some(Recorded::Renewing(receipt)) => {
                    if ask.salvage {
                        p.end_renewal()?;
                    }
                    return self.repeated_receipt(p, receipt, id, ask.salvage);
                }
                Some(Recorded::Retired) => {
                    let _guard = self.lock_clone(&p.repo)?;
                    let receipt = if ask.salvage {
                        self.finish_or_keep(p, true, ask)?
                    } else {
                        self.finish_plain(p)?
                    };
                    return self.repeated_receipt(p, receipt, id, ask.salvage);
                }
                None => {}
            }
        }
        if real_dir(&p.retired())? {
            if let Some(opening) = ask.opening
                && p.retired_opening().as_deref() != Some(opening)
            {
                // That opening ended before this removal, or none is on record.
                return Err(TreeError::Refused("gone", format!("{key} is gone")));
            }
            let _guard = self.lock_clone(&p.repo)?;
            if let Some(req_life) = ask.life {
                match self.retired_life(p) {
                    Some(rl) if rl > req_life => {
                        return Err(TreeError::Refused("gone", format!("{key} is gone")));
                    }
                    Some(rl) if rl < req_life => {
                        if ask.salvage {
                            self.finish_or_keep(
                                p,
                                true,
                                Remove {
                                    salvage: true,
                                    life: None,
                                    opening: None,
                                    id: None,
                                },
                            )?;
                        } else {
                            self.finish_plain(p)?;
                        }
                        self.advance_mark(p, req_life)?;
                        return Err(self.gone(p, ask));
                    }
                    None => {
                        return Err(TreeError::Refused("gone", format!("{key} is gone")));
                    }
                    Some(_) => {}
                }
            }
            if ask.salvage {
                return self.finish_or_keep(p, true, ask);
            }
            let receipt = self.finish_plain(p)?;
            // A plain request may finish an earlier salvage's cleanup, but
            // only the salvage command can return that saved work's path.
            if !receipt["salvage"].is_null() {
                return Err(TreeError::Refused("gone", format!("{key} is gone")));
            }
            return self.attach_id(p, receipt, ask.id);
        }
        let removed = p.removed()?;
        if removed {
            // An opening that stopped before its record left the directory empty.
            let _ = std::fs::remove_dir(&p.root);
        }
        if !real_dir(&p.root)? {
            if ask.opening.is_some() {
                // It ends no life, so it marks nothing.
                return Err(self.gone(p, ask));
            }
            let moved = !p.moving().is_empty();
            if p.task.is_some()
                && (moved && !removed || ask.salvage && (moved || removed && p.life().is_err()))
            {
                // A mark that cannot be read, or a renewal of it that stopped halfway, also
                // after the new mark was there. It is over once the operator hears where the
                // old one is.
                let receipt = match p.renewed() {
                    Some(receipt) => receipt,
                    None => self.renew_mark(p, ask.id)?,
                };
                if ask.salvage {
                    let receipt = self.attach_id(p, receipt, ask.id)?;
                    p.end_renewal()?;
                    return Ok(receipt);
                }
            } else if p.task.is_some() && !removed {
                mkdir(p.root.parent().unwrap())?;
                // With the number of a life left behind, the mark was lost.
                let lost = p.numbered().symlink_metadata().is_ok();
                let life = if lost { 0 } else { ask.life.unwrap_or(0) };
                publish(&p.mark(), &json!({"key":key,"life":life,"unknown":lost}))?;
                if !lost {
                    p.keep_number(life)?;
                }
            } else if p.task.is_some()
                && removed
                && let Some(req_life) = ask.life
            {
                self.advance_mark(p, req_life)?;
            }
            return Err(self.gone(p, ask));
        }
        if let Some(req_life) = ask.life {
            let place_life = p.life()?;
            if place_life.unknown {
                return Err(invalid("the place's life is unknown"));
            }
            if place_life.life > req_life {
                return Err(TreeError::Refused(
                    "later-life",
                    format!(
                        "{key} is of life {}, later than {req_life}",
                        place_life.life
                    ),
                ));
            }
        }
        if let Some(asked) = ask.opening {
            let present = p.opening()?;
            if present.as_deref() != Some(asked) {
                let has = match present {
                    Some(id) => format!("has the opening {id} of life {}", p.life()?.life),
                    None => "has no opening on record".to_owned(),
                };
                return Err(TreeError::Refused(
                    "other-opening",
                    format!("{key} {has}, and {asked} is to end"),
                ));
            }
        }
        for tree in p.every(self)?.into_iter().chain(p.readers()?) {
            tree.check_user(None)?;
        }
        let _guard = self.lock_clone(&p.repo)?;
        let clone = self.layout.clone_dir(&p.repo)?;
        let mut written = Vec::new();
        let mut pending = evidence::Copies::default();
        let surveyed = self.survey(p, &clone, ask, &mut written, &mut pending);
        // Until the place is renamed no record lists what is written: the error does.
        let unlisted = |e| self.name_written(p, e, &written);
        if ask.salvage {
            // Whatever the survey needed: without the forge the caller asks again.
            self.forge_answers(p).map_err(unlisted)?;
        }
        let journal = match surveyed {
            Ok(journal) => journal,
            Err(why) if ask.salvage => {
                return self
                    .keep_place(p, &clone, &why, &written, ask)
                    .map_err(unlisted);
            }
            Err(why) => return Err(why),
        };
        self.commit_removal(p, &journal).map_err(unlisted)?;
        pending.commit();
        if ask.salvage {
            return self.finish_or_keep(p, false, ask);
        }
        self.finish_plain(p)
    }

    /// Look up an earlier removal of `p` carried out under `id`, across any retired
    /// journal, mark, `life.json` or main receipt.
    fn recorded_removal(&self, p: &Place, id: &str) -> Result<Option<Recorded>> {
        let retired = real_dir(&p.retired())?;
        if p.task.is_none() {
            if retired && let Some(journal) = read_json(&p.mark()) {
                if record_matches_id(&journal, &p.key, id).is_some() {
                    return Ok(Some(Recorded::Retired));
                }
                if let Some(earlier) = journal["earlier"].as_array()
                    && let Some(receipt) = earlier
                        .iter()
                        .rev()
                        .find(|r| r["key"] == p.key && r["id"].as_str() == Some(id))
                {
                    return Ok(Some(Recorded::Done(receipt.clone())));
                }
            }
            if let Some(record) = self.read_main_receipt(p)? {
                if let Some(receipt) = record_matches_id(&record, &p.key, id) {
                    return Ok(Some(Recorded::Done(receipt)));
                }
                if let Some(earlier) = record["earlier"].as_array()
                    && let Some(receipt) = earlier
                        .iter()
                        .rev()
                        .find(|r| r["key"] == p.key && r["id"].as_str() == Some(id))
                {
                    return Ok(Some(Recorded::Done(receipt.clone())));
                }
            }
            return Ok(None);
        }
        if retired {
            for path in [p.journal_path(&p.retired()), p.mark()] {
                let Some(journal) = read_json(&path) else {
                    continue;
                };
                if journal["superseded"] == true {
                    if let Some(receipt) = record_matches_id(&journal, &p.key, id)
                        .or_else(|| opened_matches_id(&journal, &p.key, id))
                    {
                        return Ok(Some(Recorded::Done(receipt)));
                    }
                    continue;
                }
                if record_matches_id(&journal, &p.key, id).is_some() {
                    return Ok(Some(Recorded::Retired));
                }
                if let Some(receipt) = opened_matches_id(&journal, &p.key, id) {
                    return Ok(Some(Recorded::Done(receipt)));
                }
            }
            if let Some(life) = read_json(&p.retired().join("life.json"))
                && let Some(receipt) = opened_matches_id(&life, &p.key, id)
            {
                return Ok(Some(Recorded::Done(receipt)));
            }
            return Ok(None);
        }
        if let Some(mark) = read_json(&p.mark())
            && mark["superseded"] != true
        {
            if let Some(receipt) = record_matches_id(&mark, &p.key, id) {
                if !p.moving().is_empty() && p.renewed().is_some() {
                    return Ok(Some(Recorded::Renewing(receipt)));
                }
                return Ok(Some(Recorded::Done(receipt)));
            }
            if let Some(receipt) = opened_matches_id(&mark, &p.key, id) {
                return Ok(Some(Recorded::Done(receipt)));
            }
        }
        if real_dir(&p.root)?
            && let Some(life) = read_json(&p.root.join("life.json"))
            && let Some(receipt) = opened_matches_id(&life, &p.key, id)
        {
            return Ok(Some(Recorded::Done(receipt)));
        }
        Ok(None)
    }

    fn repeated_receipt(
        &self,
        p: &Place,
        mut receipt: Value,
        id: &str,
        salvage: bool,
    ) -> Result<Value> {
        if !salvage {
            if !receipt["salvage"].is_null() {
                return Err(TreeError::Refused("gone", format!("{} is gone", p.key)));
            }
            if let Some(map) = receipt.as_object_mut() {
                map.remove("mark");
            }
        }
        receipt["id"] = id.into();
        receipt["repeated"] = true.into();
        Ok(receipt)
    }

    /// The life that a retired place is of, or `None` when unknown.
    fn retired_life(&self, p: &Place) -> Option<u64> {
        if let Ok((_, journal)) = self.journal(p) {
            return (journal["unknown"] == false)
                .then(|| journal["life"].as_u64())
                .flatten();
        }
        let life = p.life_left();
        (!life.unknown).then_some(life.life)
    }

    /// Advance an existing task mark to end `req_life`, unless it already ends a later life
    /// or does not say which life ended.
    fn advance_mark(&self, p: &Place, req_life: u64) -> Result<()> {
        let Ok(ended) = p.life() else {
            return Ok(());
        };
        if ended.unknown || req_life <= ended.life {
            return Ok(());
        }
        let Some(mut mark) = read_json(&p.mark()) else {
            return Ok(());
        };
        mark["life"] = req_life.into();
        if mark.get("unknown").is_none() {
            mark["unknown"] = false.into();
        }
        publish(&p.mark(), &mark)?;
        p.keep_number(req_life)
    }

    /// Record `id` on a finished removal's receipt and mark when a cut-short removal without
    /// it was completed under `id`. Any previous id on that mark is kept in `ids`.
    pub(crate) fn attach_id(
        &self,
        p: &Place,
        mut receipt: Value,
        id: Option<&str>,
    ) -> Result<Value> {
        let Some(id) = id else {
            return Ok(receipt);
        };
        if receipt["id"].as_str() == Some(id) {
            return Ok(receipt);
        }
        let path = p.receipt_path();
        if let Some(mut record) = read_optional_json(&path)?
            && record["result"]["key"] == p.key
        {
            if let Some(prev) = record["result"]["id"].as_str().map(str::to_owned)
                && prev != id
                && let Some(map) = record.as_object_mut()
            {
                let ids = map.entry("ids").or_insert_with(|| json!([]));
                if let Some(list) = ids.as_array_mut()
                    && !list.iter().any(|v| v.as_str() == Some(prev.as_str()))
                {
                    list.push(prev.into());
                }
            }
            record["result"]["id"] = id.into();
            publish(&path, &record)?;
        }
        receipt["id"] = id.into();
        Ok(receipt)
    }

    /// Read and validate `.main/.gone-<repo>`. `Ok(None)` only when the file is absent;
    /// any unreadable, malformed or incomplete record is an error so it is never treated as
    /// empty history or overwritten.
    fn read_main_receipt(&self, p: &Place) -> Result<Option<Value>> {
        let Some(record) = read_optional_json(&p.receipt_path())? else {
            return Ok(None);
        };
        let valid_receipt = |r: &Value, need_id: bool| {
            let salvage_ok = match r.get("salvage") {
                Some(Value::Null) => true,
                Some(Value::String(s)) => !s.is_empty(),
                _ => false,
            };
            let id_ok = match r.get("id") {
                None => !need_id,
                Some(Value::String(id)) => removal_id(id),
                Some(_) => false,
            };
            let opt_str = |k: &str| matches!(r.get(k), None | Some(Value::Null | Value::String(_)));
            let trees_ok = match r.get("trees") {
                None => true,
                Some(Value::Array(list)) => list.iter().all(Value::is_string),
                Some(_) => false,
            };
            r.is_object()
                && r["key"] == p.key
                && r["dir"].as_str().is_some_and(|s| !s.is_empty())
                && r["freed_bytes"].is_u64()
                && r["deregistered"].is_boolean()
                && salvage_ok
                && id_ok
                && opt_str("branch")
                && opt_str("local_branch")
                && matches!(r.get("marked"), None | Some(Value::Bool(_)))
                && trees_ok
        };
        if !record.is_object() || !valid_receipt(&record["result"], false) {
            return Err(invalid("invalid main removal record"));
        }
        let valid_ids = match record.get("ids") {
            None => true,
            Some(Value::Array(list)) => list.iter().all(|v| v.as_str().is_some_and(removal_id)),
            Some(_) => false,
        };
        let valid_earlier = match record.get("earlier") {
            None => true,
            Some(Value::Array(list)) => list.iter().all(|r| valid_receipt(r, true)),
            Some(_) => false,
        };
        if !valid_ids || !valid_earlier {
            return Err(invalid("invalid main removal history"));
        }
        Ok(Some(record))
    }

    /// Previous `--id` receipts of a main tree, kept in `.main/.gone-<repo>` across recreations.
    /// Fails closed if the record exists on disk and is unreadable or invalid.
    pub(crate) fn earlier_main(&self, p: &Place) -> Result<Vec<Value>> {
        let Some(record) = self.read_main_receipt(p)? else {
            return Ok(Vec::new());
        };
        let mut earlier = record["earlier"].as_array().cloned().unwrap_or_default();
        let last = told(record["result"].clone());
        let mut ids: Vec<String> = record["ids"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        if let Some(id) = last["id"].as_str() {
            ids.push(id.to_owned());
        }
        for id in ids {
            if !earlier
                .iter()
                .any(|r| r["id"].as_str() == Some(id.as_str()))
            {
                let mut copy = last.clone();
                copy["id"] = id.into();
                earlier.push(copy);
            }
        }
        Ok(earlier)
    }

    /// Why there is nothing to remove. A plain request comes at a task's end, where it is
    /// enough that no place is there. The operator's can be one whose first answer was lost:
    /// it hears what that removal did, or that none is known.
    fn gone(&self, p: &Place, ask: Remove<'_>) -> TreeError {
        let key = &p.key;
        let gone = || TreeError::Refused("gone", format!("{key} is gone"));
        if !ask.salvage {
            return gone();
        }
        let record: Value = read_record(&p.receipt_path())
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let receipt = &record["result"];
        // A removal of another opening is not the one that is asked for.
        let asked = ask
            .opening
            .is_none_or(|opening| receipt["opening"] == opening);
        if asked && receipt["key"] == *key && record["superseded"] != true {
            // From the work root: a home path is masked in an error.
            let kept = &receipt["kept"]["dir"];
            let saved: Vec<_> = [&receipt["salvage"], &receipt["rest"], kept]
                .into_iter()
                .filter_map(|path| path.as_str().map(Path::new))
                .map(|path| path.strip_prefix(self.layout.root()).unwrap_or(path))
                .map(|path| path.display().to_string())
                .collect();
            let what = if saved.is_empty() {
                "saved no work".to_owned()
            } else {
                format!("saved its work in {}", saved.join(" and "))
            };
            let why = format!("{key} is gone: an earlier removal took it and {what}");
            return TreeError::Gone(why, Box::new(told(receipt.clone())));
        }
        // A removal of a place that was never made marks the task too, with no receipt.
        let named = ask.life.is_some() || ask.opening.is_some();
        if named || receipt.is_object() || p.life().map_or(true, |life| life.unknown) {
            return gone();
        }
        TreeError::Refused(
            "no-place",
            format!("there is no place {key}, and no record that one was removed"),
        )
    }

    /// Keep what the finished removal answers, as `receipt` has it now.
    pub(crate) fn keep_receipt(&self, p: &Place, journal: &mut Value, receipt: &Value) {
        if journal["result"] == *receipt {
            return;
        }
        journal["result"] = receipt.clone();
        // The place is gone, and the record from before the cleanup names the saved work.
        if let Err(e) = publish(&p.receipt_path(), journal) {
            tracing::warn!(key = %p.key, "the receipt of a removal is not up to date: {e}");
        }
    }

    /// [`Trees::finish_place`] for a plain request, which hears of no saved mark. The mark
    /// of this removal names it, for `reopen`.
    fn finish_plain(&self, p: &Place) -> Result<Value> {
        let mut receipt = self.finish_place(p)?;
        if let Some(receipt) = receipt.as_object_mut() {
            receipt.remove("mark");
        }
        Ok(receipt)
    }

    /// Whether the forge has the place's repository now. Asked apart from the clone, which
    /// can be what is broken, and whatever step failed.
    fn forge_answers(&self, p: &Place) -> Result<()> {
        let url = self.remote.clone_url_for(&p.repo);
        let args = ["ls-remote", "--heads", "--", &url];
        self.git
            .git
            .run(self.layout.root(), args)
            .map(drop)
            .map_err(|error| {
                restore::probe_failure(
                    "the forge does not answer for the repository; the place is kept",
                    "ls-remote",
                    error,
                )
            })
    }

    /// The one step of each removal: its journal, then the rename of the whole place.
    pub(crate) fn commit_removal(&self, p: &Place, journal: &Value) -> Result<()> {
        let mark = p.mark();
        // The mark of an earlier removal never stands in for this one's journal.
        if p.task.is_some()
            && let Ok(text) = read_record(&mark)
            && let Ok(mut old) = serde_json::from_str::<Value>(&text)
            && old.is_object()
        {
            old["superseded"] = true.into();
            publish(&mark, &old)?;
        }
        publish(&p.journal_path(&p.root), journal)?;
        std::fs::rename(&p.root, p.retired()).map_err(|e| TreeError::io(&p.root, e))
    }

    /// Judge each tree of the place, and save its work where `salvage` asks for it. Returns
    /// the removal's journal. `files` gets each file of the salvage, also where a later step
    /// fails.
    fn survey(
        &self,
        p: &Place,
        clone: &Path,
        ask: Remove<'_>,
        files: &mut Vec<PathBuf>,
        pending: &mut evidence::Copies,
    ) -> Result<Value> {
        let salvage = ask.salvage;
        let key = &p.key;
        let life = if p.task.is_some() {
            p.life()?
        } else {
            Default::default()
        };
        let ended_life = if p.task.is_some() {
            ask.life.map_or(life.life, |req| req.max(life.life))
        } else {
            life.life
        };
        let trees = p.trees(self)?;
        // A gate tree is scratch: what it holds is never saved.
        let kept_of: Vec<_> = trees
            .iter()
            .filter(|tree| tree.suffix != Some("gate"))
            .map(|tree| tree.dir.clone())
            .collect();
        let mut work = Vec::new();
        let mut tips = None;
        let mut branch = None;
        let mut local = None;
        let mut old = None;
        let mut copies = Vec::new();
        let mut unpublished = Vec::new();
        let mut patches = BTreeMap::new();
        let mut loose = None;
        for tree in trees {
            if tree.suffix.is_some() {
                copies.push(tree.key.clone())
            }
            if tree.suffix == Some("gate") {
                continue;
            }
            let recorded = tree.recorded()?;
            if !recorded && !tree.partial_has_source()? {
                continue;
            }
            let Some(task) = &tree.task else {
                self.clean_head(&tree.dir, &tree.repo)?;
                self.keep_submodule_work(&tree.dir.join("src"))?;
                continue;
            };
            let file = recorded.then(|| tree.file(task)).transpose()?;
            self.verify_checkout(&tree.dir, &tree.repo)?;
            let tip = match &file {
                Some(file) => self.local_tip(clone, file)?,
                None => None,
            };
            if tree.suffix.is_none()
                && let Some(file) = &file
            {
                branch = file.branch.clone();
                if let (Some(b), Some(oid)) = (file.local(), &tip)
                    && self
                        .live_tree_of(clone, &p.repo, b, Some(&tree.dir))?
                        .is_none()
                {
                    old = Some(oid.clone());
                    local = Some(b.to_owned());
                }
            }
            let src = tree.dir.join("src");
            let head = self.head_and_state(&src)?;
            if tree.suffix.is_none()
                && let Some(file) = &file
            {
                // The unchanged merge of a review stands for the head that it reviews.
                work.push(match &file.head {
                    Some(topic) if file.review && head == file.start => topic.clone(),
                    _ => head.clone(),
                });
                work.extend(tip.clone());
            }
            // The proof covers exactly HEAD. A detached checkout can also
            // own a different local branch tip, which still needs live proof.
            // A staged fast-forward can leave its proof before task.json.
            let kept = !salvage && (recorded || tree.suffix.is_none()) && tree.kept_head(&head);
            let other_tip = tip.as_deref().filter(|oid| *oid != head);
            if (!kept || other_tip.is_some()) && tips.is_none() {
                // Callers retry a failed lookup but park work reported as not-on-forge.
                tips = Some(self.pushed_heads(clone, &tree.repo, "")?.1);
            }
            let tips = tips.as_deref().unwrap_or_default();
            let commits = match (&file, kept, other_tip) {
                (_, true, None) => false,
                (_, true, Some(oid)) => !self.is_pushed(&src, oid, tips)?,
                (Some(file), false, _) => !self.published(&tree.dir, file, &head, tips)?,
                (None, false, _) => !self.partial_pushed(&src, &tree.repo, &head, tips)?,
            };
            if !salvage {
                let mut what = Vec::new();
                if commits {
                    what.push("commit".to_owned());
                }
                let inside = self.submodule_work(&src)?;
                if let Err(e) = self.checkout_is_clean(&src, &head) {
                    let why = e.why();
                    if !why.starts_with("submodule ") {
                        what.push("edit".into());
                    } else if inside.is_empty() {
                        what.push(why);
                    }
                }
                what.extend(inside);
                if !what.is_empty() {
                    unpublished.push(format!("{} ({})", tree.key, what.join(" and ")));
                }
                continue;
            }
            self.keep_submodule_work(&src)?;
            // A pristine replay merge needs no bundle. With edits, keep the
            // merge too so the patch has a recoverable base.
            let edits = self.check_changes(&src, &head, true)?;
            if commits || edits {
                let refs = file
                    .as_ref()
                    .and_then(TaskFile::local)
                    .map(|b| format!("refs/heads/{b}"))
                    .into_iter()
                    .collect::<Vec<_>>();
                if loose.is_none() {
                    // It can refuse the place, so it comes before the first file of the
                    // salvage. The task's own tree is the first: `work` is complete.
                    loose = Some(self.loose_files(p, &kept_of, clone, &work)?);
                }
                let who = Seat::new(tree.suffix.unwrap_or("task"))?;
                let origin = SalvageOrigin::Advertised(tips);
                let patch = self
                    .salvage_tree(&who, task, &tree.dir, &refs, origin, files)?
                    .ok_or_else(|| invalid("could not save unpublished work"))?;
                let bundle = patch.with_extension("bundle");
                files.extend(bundle.symlink_metadata().is_ok().then_some(bundle));
                patches.insert(tree.key, patch);
            }
        }
        if !unpublished.is_empty() {
            return Err(TreeError::Refused(
                "not-on-forge",
                format!("work not on forge in {}", unpublished.join(", ")),
            ));
        }
        let saved = self.salvage_path(patches)?;
        // The mark names each file of the salvage: the first can be moved away alone.
        files.extend(saved.clone());
        files.sort();
        files.dedup();
        let files = keep::list(files)?;
        let branch = branch.or(life.branch);
        let mut receipt = json!({"key":key,"dir":p.root,"branch":branch,"local_branch":local,
            "freed_bytes":dir_size(&p.root),"trees":copies,"salvage":saved,
            "deregistered":false,"marked":p.task.is_some()});
        if p.task.is_some() && !life.unknown {
            receipt["life"] = ended_life.into();
        }
        if let Some(opening) = p.opening()? {
            receipt["opening"] = opening.into();
        }
        if let Some(id) = ask.id {
            receipt["id"] = id.into();
        }
        let mut manifest = Value::Null;
        // Last: a place that is kept whole needs no copy of its files.
        if p.task.is_some() {
            let loose = match loose {
                Some(loose) => loose,
                None => self.loose_files(p, &kept_of, clone, &work)?,
            };
            if !loose.is_empty() {
                (receipt["kept"], manifest) = self.keep_evidence(p, loose, pending)?;
            }
        }
        let mut journal = json!({"result":receipt,"old":old,"life":ended_life,"unknown":life.unknown,
            "opened":life.opened,"disposal":"delete","copies":manifest,
            "saved":saved.iter().collect::<Vec<_>>(),"files":files});
        if p.task.is_none() {
            let earlier = self.earlier_main(p)?;
            if !earlier.is_empty() {
                journal["earlier"] = json!(earlier);
            }
        }
        Ok(journal)
    }

    /// Keep v2's patch path for a single tree. For multiple trees return
    /// one index of all the patches, each beside its optional Git bundle.
    fn salvage_path(&self, mut patches: BTreeMap<String, PathBuf>) -> Result<Option<PathBuf>> {
        if patches.len() <= 1 {
            return Ok(patches.pop_first().map(|(_, path)| path));
        }
        self.write_index(&patches).map(Some)
    }

    pub(crate) fn write_index(&self, patches: &BTreeMap<String, PathBuf>) -> Result<PathBuf> {
        let dir = self.layout.salvage_dir();
        let mut index = tempfile::Builder::new()
            .prefix("trees-")
            .suffix(".json")
            .tempfile_in(&dir)
            .map_err(|e| TreeError::io(&dir, e))?;
        serde_json::to_writer_pretty(&mut index, patches).map_err(|source| TreeError::Json {
            path: index.path().to_owned(),
            source,
        })?;
        let (_, path) = index.keep().map_err(|e| TreeError::io(&dir, e.error))?;
        Ok(path)
    }

    /// The record of the removal that retired the place, and where it is.
    pub(crate) fn journal(&self, p: &Place) -> Result<(PathBuf, Value)> {
        // The journal in the directory is always this removal's. Once it is gone the mark has
        // it too, unless that is still the one of an earlier removal.
        let moved = p.journal_path(&p.retired());
        let path = if moved.symlink_metadata().is_ok() {
            moved
        } else {
            p.mark()
        };
        let journal: Value =
            serde_json::from_str(&read_record(&path).map_err(|e| TreeError::io(&path, e))?)
                .map_err(|_| invalid("invalid removal journal"))?;
        if journal["result"]["key"] != p.key {
            return Err(invalid("removal journal names another place"));
        }
        if journal["superseded"] == true || !self.is_whole(p, &journal) {
            return Err(invalid(
                "the removal journal does not say what becomes of the place",
            ));
        }
        Ok((path, journal))
    }

    /// Only its own word deletes or moves the place: what becomes of it, where the work is
    /// and which life ended must agree. What misses a part, as from an earlier version, is
    /// not believed.
    fn is_whole(&self, p: &Place, journal: &Value) -> bool {
        let named = &journal["result"]["salvage"];
        let Some(saved) = journal["saved"].as_array() else {
            return false;
        };
        let disposed = match (journal["disposal"].as_str(), journal["kept"].as_str()) {
            // The files may be the only copy once the place is gone: each patch that an
            // index names, each staged patch and each bundle.
            (Some("delete"), None) => {
                let files = journal["files"].as_array();
                files.is_some_and(|files| {
                    evidence::intact(p, journal)
                        && files.iter().all(keep::is_listed)
                        && saved
                            .iter()
                            .all(|path| files.iter().any(|file| file["path"] == *path))
                })
            }
            (Some("keep"), Some(kept)) => {
                // The receipt names the rest apart from what was saved before.
                let rest = &journal["result"]["rest"];
                let told = if saved.len() > 1 {
                    *rest == journal["kept"]
                } else {
                    rest.is_null()
                };
                told && self.is_kept(Path::new(kept)) && saved.last() == Some(&journal["kept"])
            }
            _ => false,
        };
        disposed
            && journal["result"].get("salvage").is_some()
            && saved.first().unwrap_or(&Value::Null) == named
            && journal["unknown"].is_boolean()
            && p.life_agrees(journal)
    }

    /// Requires both the place and clone locks.
    pub(crate) fn finish_place(&self, p: &Place) -> Result<Value> {
        let retired = p.retired();
        let marker = p.mark();
        let (path, mut journal) = self.journal(p)?;
        let keep = journal["disposal"] == "keep";
        // Keep the journal outside the directory before clearing it.
        if path != marker {
            if marker.is_dir() {
                // No file replaces it. The journal names its new place before it moves.
                let to = match journal["result"]["mark"].as_str().map(PathBuf::from) {
                    Some(to) if to.parent().is_some_and(Path::is_dir) && !to.exists() => to,
                    _ => self.mark_dir(p)?,
                };
                journal["result"]["mark"] = json!(to);
                publish(&path, &journal)?;
                std::fs::rename(&marker, &to).map_err(|e| TreeError::io(&marker, e))?;
            }
            publish(&marker, &journal)?;
        }
        let mut receipt = journal["result"].clone();
        if p.task.is_some()
            && journal["unknown"] == false
            && receipt.get("life").is_none()
            && let Some(life) = journal["life"].as_u64()
        {
            receipt["life"] = life.into();
        }
        if p.task.is_some() {
            // Without the mark this still tells that the place was removed.
            p.keep_number(journal["life"].as_u64().unwrap_or_default())?;
        }
        let clone = self.layout.clone_dir(&p.repo)?;
        if real_dir(&clone)? {
            if !keep {
                self.unpin_below(&clone, &p.root)?;
            }
            let pruned = self
                .git
                .run(&clone, ["worktree", "prune", "--expire", "now"]);
            match pruned {
                // What is kept is locked, and the next tree prunes too.
                Err(e) if keep => tracing::warn!(key = %p.key, "pruning worktrees: {e}"),
                pruned => drop(pruned?),
            }
            if let (Some(branch), Some(old)) =
                (receipt["local_branch"].as_str(), journal["old"].as_str())
            {
                check_branch(branch)?;
                check_head(old)?;
                let name = format!("refs/heads/{branch}");
                if self.has_ref(&clone, &name)?
                    && self.rev(&clone, &name)? == old
                    && self.live_tree_of(&clone, &p.repo, branch, None)?.is_none()
                {
                    self.git
                        .run(&clone, ["update-ref", "--no-deref", "-d", &name, old])?;
                }
            }
        }
        if p.task.is_none() {
            // Main's journal goes with the cleanup.
            publish(&p.receipt_path(), &journal)?;
        }
        if keep {
            receipt["freed_bytes"] = self.set_aside(p, &clone, &journal)?.into();
        } else {
            // Git cleanup can take time after the journal was read.
            if !evidence::intact(p, &journal) {
                return Err(invalid(
                    "a copy of a file beside the checkout is missing or damaged",
                ));
            }
            self.remove_dir(&retired)?;
        }
        self.keep_receipt(p, &mut journal, &receipt);
        if p.task.is_none() {
            std::fs::remove_file(&marker).map_err(|e| TreeError::io(&marker, e))?;
        }
        Ok(receipt)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_of_a_removal() {
        let read = |words: &str| {
            let words: Vec<_> = words.split(' ').collect();
            RemoveAsk::read(&words).map(|ask| {
                (
                    ask.key.to_owned(),
                    ask.salvage,
                    ask.life.map(str::to_owned),
                    ask.id.map(str::to_owned),
                )
            })
        };
        assert_eq!(read("K"), Some(("K".into(), false, None, None)));
        assert_eq!(read("K --salvage"), Some(("K".into(), true, None, None)));
        assert_eq!(
            read("K --life 70 --id req-1 --salvage"),
            Some(("K".into(), true, Some("70".into()), Some("req-1".into())))
        );
        assert_eq!(
            read("K --id=req-1 --life=0"),
            Some(("K".into(), false, Some("0".into()), Some("req-1".into())))
        );
        for words in ["K --opening a --id b", "K --id=b --opening=a"] {
            let words: Vec<_> = words.split(' ').collect();
            let ask = RemoveAsk::read(&words).unwrap();
            assert_eq!(
                (ask.opening, ask.id, ask.life),
                (Some("a"), Some("b"), None)
            );
        }
        for bad in [
            "--salvage K",
            "K --salvage --salvage",
            "K --life",
            "K --id",
            "K --life 0 --life 1",
            "K --id a --id b",
            "K --life 0 --life=1",
            "K --opening",
            "K --opening a --opening=b",
            "K --life 0 --opening a",
            "K --opening=a --id b --life=0",
            "K --unknown",
            "worker demo 12",
            "worker demo 12 --review",
            "worker demo 12 --life 0",
        ] {
            assert_eq!(read(bad), None, "{bad}");
        }
    }

    #[test]
    fn removal_life_and_id_validation() {
        assert_eq!(parse_life("0").unwrap(), 0);
        assert_eq!(parse_life("70").unwrap(), 70);
        assert_eq!(parse_life(&u64::MAX.to_string()).unwrap(), u64::MAX);
        for bad in [
            "",
            "-1",
            "+1",
            "00",
            "01",
            "abc",
            " 0",
            "18446744073709551616",
        ] {
            assert!(parse_life(bad).is_err(), "{bad}");
        }
        let max_id = "a".repeat(160);
        let long = "a".repeat(161);
        assert!(removal_id("req-1_A"));
        assert!(removal_id(&max_id));
        for bad in ["", "a b", "a.b", "a/b", long.as_str()] {
            assert!(!removal_id(bad), "{bad}");
        }
    }
}

#[cfg(test)]
mod evidence_tests {
    use super::*;
    use crate::scripted::{Fixture, fixture};

    fn gate() -> (Fixture, Place) {
        let f = fixture();
        let p = Place::parse(&f.trees, "test=demo=12").unwrap();
        let gate = Place::parse(&f.trees, "test=demo=12=gate").unwrap();
        std::fs::create_dir_all(gate.dir).unwrap();
        std::fs::write(p.root.join("note"), "only copy").unwrap();
        (f, p)
    }

    fn removal() -> Remove<'static> {
        Remove {
            salvage: true,
            life: None,
            opening: None,
            id: None,
        }
    }

    #[test]
    fn retry_requires_the_copy_at_its_original_size() {
        for missing in [true, false] {
            let (f, p) = gate();
            let clone = f.trees.layout.clone_dir(&p.repo).unwrap();
            let mut pending = evidence::Copies::default();
            let journal = f
                .trees
                .survey(&p, &clone, removal(), &mut Vec::new(), &mut pending)
                .unwrap();
            f.trees.commit_removal(&p, &journal).unwrap();
            pending.commit();
            let copy = Path::new(journal["result"]["kept"]["dir"].as_str().unwrap()).join("note");
            assert_eq!(std::fs::read_to_string(&copy).unwrap(), "only copy");
            assert!(f.trees.journal(&p).is_ok());
            let mut earlier = journal.clone();
            earlier.as_object_mut().unwrap().remove("copies");
            assert!(!f.trees.is_whole(&p, &earlier));
            if missing {
                std::fs::remove_file(copy).unwrap()
            } else {
                std::fs::write(copy, "short").unwrap()
            }
            assert!(f.trees.finish_place(&p).is_err());
            assert_eq!(
                std::fs::read_to_string(p.retired().join("note")).unwrap(),
                "only copy"
            );
            let kept = f.trees.finish_or_keep(&p, true, removal()).unwrap();
            assert!(kept["kept"]["files"].is_null());
            let saved = Path::new(kept["salvage"].as_str().unwrap());
            assert_eq!(
                std::fs::read_to_string(saved.join("note")).unwrap(),
                "only copy"
            );
        }
    }

    #[test]
    fn losing_a_copy_during_the_second_prune_keeps_the_original() {
        let (f, p) = gate();
        let clone = f.trees.layout.clone_dir(&p.repo).unwrap();
        std::fs::create_dir_all(&clone).unwrap();
        let mut pending = evidence::Copies::default();
        let mut journal = f
            .trees
            .survey(&p, &clone, removal(), &mut Vec::new(), &mut pending)
            .unwrap();
        let head = "a".repeat(40);
        journal["result"]["local_branch"] = "side".into();
        journal["old"] = json!(head);
        f.trees.commit_removal(&p, &journal).unwrap();
        pending.commit();
        let copy = Path::new(journal["result"]["kept"]["dir"].as_str().unwrap()).join("note");
        f.script.expect(&[
            ("worktree prune", 0, ""),
            ("show-ref --exists refs/heads/side", 0, ""),
            ("rev-parse --verify refs/heads/side", 0, &head),
            ("worktree list", 0, ""),
            ("update-ref --no-deref -d", 128, ""),
        ]);
        f.script.remove_during("worktree prune", copy);
        f.script.expect(&[("worktree prune", 0, "")]);
        let kept = f.trees.finish_or_keep(&p, true, removal()).unwrap();
        f.script.done();
        assert!(kept["kept"]["files"].is_null());
        let saved = Path::new(kept["salvage"].as_str().unwrap());
        assert_eq!(
            std::fs::read_to_string(saved.join("note")).unwrap(),
            "only copy"
        );
    }

    #[test]
    fn a_failed_journal_write_discards_the_copies() {
        let (f, p) = gate();
        std::fs::create_dir(p.journal_path(&p.root)).unwrap();
        f.script.expect(&[("ls-remote", 0, "")]);
        assert!(f.trees.retire(&p, removal()).is_err());
        f.script.done();
        assert!(p.root.join("note").is_file());
        assert!(std::fs::read_dir(&p.salvage).unwrap().next().is_none());
    }

    #[test]
    fn offline_retries_leave_no_unreported_copies() {
        let (f, p) = gate();
        for _ in 0..2 {
            f.script.expect(&[("ls-remote", 128, "")]);
            let err = f.trees.retire(&p, removal()).unwrap_err();
            assert!(err.to_string().contains("forge"), "{err}");
            f.script.done();
            assert!(p.root.join("note").is_file());
            assert!(std::fs::read_dir(&p.salvage).unwrap().next().is_none());
        }
    }
}
