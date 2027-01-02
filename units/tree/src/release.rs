//! The way out of a claim that stayed: `tree override release` (hgl-ai#5042). It ends the
//! one claim that the operator read, and keeps a record of it in the place.
use super::*;
use crate::place::{Place, User, build_id, invalid, real_dir, turn_id, user_at};
use serde_json::{Value, json};
use std::io::Write as _;

/// The directory of the records, in the place: `<n>.json` for each release, and
/// `<n>.pending` for one that has not ended its claim, or was stopped before it could say so.
pub(crate) const RELEASED: &str = "released";
/// `--at` for a claim that cannot be read.
pub(crate) const UNREADABLE: &str = "unreadable";

/// What `tree override release` was asked.
pub(crate) struct Ask<'a> {
    key: &'a str,
    at: Option<&'a str>,
    reason: Option<&'a str>,
}

impl<'a> Ask<'a> {
    /// The words after `tree override`. `None` is a usage error.
    pub fn read(args: &[&'a str]) -> Option<Self> {
        let ["release", key, flags @ ..] = args else {
            return None;
        };
        let (mut at, mut reason) = (None, None);
        let (pairs, rest) = flags.as_chunks::<2>();
        if key.starts_with("--") || !rest.is_empty() {
            return None;
        }
        for [flag, value] in pairs {
            let to = match *flag {
                "--at" => &mut at,
                "--reason" => &mut reason,
                _ => return None,
            };
            if to.replace(*value).is_some() {
                return None;
            }
        }
        let key = *key;
        Some(Self { key, at, reason })
    }
}

impl Trees {
    pub(crate) fn release(&self, ask: &Ask) -> Result<Value> {
        self.release_unless(ask, processes::running_in)
    }

    /// `running` looks for a process in the tree.
    fn release_unless(
        &self,
        ask: &Ask,
        running: impl Fn(&Path) -> processes::Found,
    ) -> Result<Value> {
        let key = ask.key;
        let p = Place::parse(self, key)?;
        let at = ask.at.ok_or_else(|| {
            TreeError::Invalid(format!("--at is missing: `tree list` shows who has {key}"))
        })?;
        if at != UNREADABLE && !turn_id(at) && !build_id(at) {
            return Err(invalid(
                "--at takes the id of a turn, a build or a run, or `unreadable`",
            ));
        }
        let reason = ask.reason.ok_or_else(|| invalid("--reason is missing"))?;
        let reason = reopen::stated_reason(reason)?;

        let _held = self.inspect_lock(&p.root).map_err(|e| match e {
            // Here `in-use` is another user's claim.
            TreeError::Refused("in-use", why) => {
                TreeError::Refused("not-clean", format!("{why}: ask again"))
            }
            e => e,
        })?;
        let p = p.claimed(at)?;
        p.settle_releases()?;
        let user = self.named_claim(&p, at)?;
        match running(&p.dir) {
            Ok(None) => {}
            Ok(Some(pid)) => {
                let why = format!("process {pid} runs in {key}");
                return Err(TreeError::Refused("running", why));
            }
            Err(why) => {
                let why = format!("could not look for processes in {key}: {why}");
                return Err(TreeError::Refused("not-known", why));
            }
        }

        let claim = p.dir.join("user.json");
        let mut record = json!({"way":"release","key":key,"at":at,
            "released_at":utc_now_stamp(),"reason":reason});
        if let Some(name) = p.reader_name() {
            record["reader"] = name.into();
        }
        // A claim that cannot be read is moved whole, whatever it is.
        let kept = match &user {
            Some(user) => {
                record["user"] = json!(user);
                None
            }
            None => {
                let to = self.claim_dir(&p)?.join("user.json");
                record["kept"] = json!(to);
                Some(to)
            }
        };
        // Until the claim has ended the record is pending. A stop anywhere leaves it so, and
        // the next command that asks for the claim settles it.
        let number = p.record_release(&record)?;
        let ended = match &kept {
            Some(to) => std::fs::rename(&claim, to),
            None => std::fs::remove_file(&claim),
        };
        if let Err(e) = ended {
            p.settle_releases()?;
            return Err(TreeError::io(&claim, e));
        }
        if let Some(to) = &kept {
            sync_dir(to.parent().unwrap())?;
        }
        sync_dir(&p.dir)?;
        p.complete_release(number)?;
        Ok(record)
    }

    /// The claim on the tree, if it is the one that `at` names. `None` is one that cannot be
    /// read. Requires the place lock.
    fn named_claim(&self, p: &Place, at: &str) -> Result<Option<User>> {
        let key = p.reader_name().unwrap_or(&p.key);
        match p.owner() {
            Ok(Some(user)) if user.id() == at => Ok(Some(user)),
            Ok(Some(user)) => {
                let who = user.named();
                let why = if at == UNREADABLE {
                    format!("{who} has {key}, and its claim can be read: it stays")
                } else {
                    format!("{who} has {key}, not {at}: its claim stays")
                };
                Err(TreeError::Refused("in-use", why))
            }
            Ok(None) => {
                let mut why = format!("nobody has {key}");
                let last = p.last_release(|_| true);
                // A reader's tree is found by its record, so a retry is told of that one too.
                let asked = p
                    .reader_name()
                    .and_then(|_| p.last_release(|r| r["at"] == at));
                let asked = asked.filter(|asked| Some(asked) != last.as_ref());
                for record in asked.iter().chain(&last) {
                    let claim = match User::read(&record["user"]) {
                        Ok(user) => format!("the claim of {}", user.named()),
                        Err(_) => "a claim that could not be read".into(),
                    };
                    let when = record["released_at"].as_str().unwrap_or("an unknown time");
                    why = format!("{why}; {claim} was released at {when}");
                }
                Err(TreeError::Refused("not-held", why))
            }
            Err(e) => {
                // A link in the tree's place is no claim.
                if !real_dir(&p.dir)? {
                    return Err(e);
                }
                if at != UNREADABLE {
                    let why =
                        format!("the claim on {key} cannot be read: `--at {UNREADABLE}` names it");
                    return Err(TreeError::Refused("user-unknown", why));
                }
                Ok(None)
            }
        }
    }

    /// A new directory for a claim that cannot be read.
    fn claim_dir(&self, p: &Place) -> Result<PathBuf> {
        let salvage = self.layout.salvage_dir();
        real_dir(&salvage)?;
        mkdir(&salvage)?;
        let dir = tempfile::Builder::new()
            .prefix(&p.claim_prefix())
            .tempdir_in(&salvage)
            .map_err(|e| TreeError::io(&salvage, e))?;
        // Never deleted with what it holds.
        Ok(dir.keep())
    }
}

fn sync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| TreeError::io(dir, e))
}

/// Whether something has the name `path`. An error where that is not known.
fn there(path: &Path) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(TreeError::io(path, e)),
    }
}

/// The user in a record that has all that [`Trees::release`] writes, and `None` for a claim
/// that could not be read. The error says what is wrong with the record.
fn whole_record(record: &Value) -> std::result::Result<Option<User>, &'static str> {
    let text = |name: &str| record[name].as_str().filter(|text| !text.is_empty());
    let (Some("release"), Some(at), Some(_), Some(when)) =
        (text("way"), text("at"), text("reason"), text("released_at"))
    else {
        return Err("it is not a whole record");
    };
    if parse_stamp(when).is_none() {
        return Err("it has no time");
    }
    match (record.get("user"), text("kept")) {
        (Some(user), None) if record.get("kept").is_none() => match User::read(user) {
            Ok(user) if user.id() == at => Ok(Some(user)),
            Ok(_) => Err("its user is not the one that it names"),
            Err(_) => Err("its user cannot be read"),
        },
        (None, Some(_)) if at == UNREADABLE => Ok(None),
        _ => Err("it names no claim"),
    }
}

/// A record that stands in the way of each change of the claim, until a person has looked.
fn unsettled(path: &Path, why: &str) -> TreeError {
    let path = path.display();
    let why = format!(
        "whether a release of the claim was finished is not known: {path}: {why}. Mend that file \
         on the host, or move it out of the place"
    );
    TreeError::Refused("user-unknown", why)
}

/// A release of a tree that was stopped, and whether its claim had ended by then.
pub(crate) struct Stopped {
    number: u64,
    ended: bool,
    /// Where a claim that could not be read was to be kept.
    kept: Option<PathBuf>,
}

impl Place {
    fn release_path(&self, number: u64, pending: bool) -> PathBuf {
        let kind = if pending { "pending" } else { "json" };
        self.root.join(RELEASED).join(format!("{number}.{kind}"))
    }

    /// The numbers of the place's records of releases in order, each with whether it is
    /// pending. An error where not all can be listed.
    fn releases(&self) -> Result<Vec<(u64, bool)>> {
        let dir = self.root.join(RELEASED);
        if !real_dir(&dir)? {
            return Ok(Vec::new());
        }
        let list = || -> std::io::Result<Vec<_>> { std::fs::read_dir(&dir)?.collect() };
        let mut found = Vec::new();
        for entry in list().map_err(|e| TreeError::io(&dir, e))? {
            let name = entry.file_name();
            let Some((number, kind)) = name.to_str().and_then(|name| name.split_once('.')) else {
                continue;
            };
            let pending = match kind {
                "json" => false,
                "pending" => true,
                _ => continue,
            };
            if let Ok(number) = number.parse() {
                found.push((number, pending));
            }
        }
        found.sort_unstable();
        Ok(found)
    }

    /// Put the pending record on the disk before the claim ends, and return its number.
    fn record_release(&self, record: &Value) -> Result<u64> {
        let last = self.releases()?.last().map_or(0, |(number, _)| *number);
        let dir = self.root.join(RELEASED);
        let number = last.checked_add(1).ok_or_else(|| {
            let dir = dir.display();
            TreeError::Invalid(format!(
                "no number is left after {dir}/{last}: move it away"
            ))
        })?;
        mkdir(&dir)?;
        let path = self.release_path(number, true);
        let write = || -> std::io::Result<()> {
            let mut file = tempfile::NamedTempFile::new_in(&dir)?;
            writeln!(file, "{record}")?;
            file.as_file().sync_all()?;
            file.persist_noclobber(&path).map_err(|e| e.error)?;
            Ok(())
        };
        write().map_err(|e| TreeError::io(&path, e))?;
        sync_dir(&dir)?;
        sync_dir(&self.root)?;
        Ok(number)
    }

    /// The claim of the pending record has ended. Requires the place lock, under which alone
    /// a record gets its name.
    fn complete_release(&self, number: u64) -> Result<()> {
        let from = self.release_path(number, true);
        let to = self.release_path(number, false);
        if there(&to)? {
            return Err(unsettled(&from, "another record has its number"));
        }
        std::fs::rename(&from, &to).map_err(|e| TreeError::io(&from, e))?;
        sync_dir(&self.root.join(RELEASED))
    }

    /// Finish the record of each release of this tree that was stopped, or drop it where
    /// nothing shows that its claim ended. Requires the place lock, and goes before each
    /// change of the claim: after one, nothing tells which of the two it was. So a record
    /// that cannot be read or is not whole is an error, and the claim stays as it is.
    pub(crate) fn settle_releases(&self) -> Result<()> {
        for stopped in self.stopped_releases()? {
            if stopped.ended {
                self.complete_release(stopped.number)?;
                continue;
            }
            if let Some(dir) = stopped.kept.as_deref().and_then(Path::parent) {
                // Only an empty directory goes.
                let _ = std::fs::remove_dir(dir);
            }
            let path = self.release_path(stopped.number, true);
            std::fs::remove_file(&path).map_err(|e| TreeError::io(&path, e))?;
        }
        Ok(())
    }

    /// What [`Place::settle_releases`] has to settle, with its errors. It changes nothing.
    pub(crate) fn stopped_releases(&self) -> Result<Vec<Stopped>> {
        let mut found = Vec::new();
        let listed = self
            .releases()
            .map_err(|e| unsettled(&self.root.join(RELEASED), &e.to_string()))?;
        for (number, _) in listed.into_iter().filter(|(_, pending)| *pending) {
            let path = self.release_path(number, true);
            let text = read_record(&path).map_err(|e| unsettled(&path, &e.to_string()))?;
            let record: Value = serde_json::from_str(&text).unwrap_or_default();
            let released = whole_record(&record).map_err(|why| unsettled(&path, why))?;
            if !self.is_recorded(&record) {
                if self.is_of_place(&record["key"]) {
                    // Another tree of the place settles its own.
                    continue;
                }
                return Err(unsettled(&path, "it names no tree of this place"));
            }
            if there(&self.release_path(number, false))? {
                return Err(unsettled(&path, "a finished record has its number"));
            }
            let ended = match &released {
                Some(user) => self.has_ended(user, &path)?,
                None => self.has_moved(&record["kept"], &path)?,
            };
            found.push(Stopped {
                number,
                ended,
                kept: record["kept"].as_str().map(PathBuf::from),
            });
        }
        Ok(found)
    }

    /// The name of a reader's tree, which has the key of the task's.
    fn reader_name(&self) -> Option<&str> {
        let name = self.dir.file_name().and_then(OsStr::to_str);
        name.filter(|_| self.suffix == Some(crate::place::READ))
    }

    /// The reader's tree in the newest record of a release that ended the claim `at`, or was
    /// to end it. None: there is no record, or it was of the task's tree.
    pub(crate) fn released_reader(&self, at: &str) -> Option<String> {
        let found = self.releases().ok()?;
        let record = found.iter().rev().find_map(|(number, pending)| {
            let text = read_record(&self.release_path(*number, *pending)).ok()?;
            let record: Value = serde_json::from_str(&text).ok()?;
            (record["key"] == self.key && record["at"] == at).then_some(record)
        })?;
        let name = record["reader"].as_str()?;
        (!name.contains(['/', '\\'])).then(|| name.to_owned())
    }

    /// Whether the release in `record` was of this tree.
    fn is_recorded(&self, record: &Value) -> bool {
        record["key"] == self.key && record["reader"].as_str() == self.reader_name()
    }

    fn is_of_place(&self, key: &Value) -> bool {
        let place = self.place_key();
        let copies = ["=test", "=debug", "=gate"].map(|tail| format!("{place}{tail}"));
        *key == place || self.task.is_some() && copies.iter().any(|copy| *key == *copy)
    }

    /// Whether the claim of `released` is gone. Each command settles the record at `path`
    /// before it gives the tree out, so no other claim can have followed a release.
    fn has_ended(&self, released: &User, path: &Path) -> Result<bool> {
        match user_at(&self.dir) {
            Ok(None) => Ok(true),
            Ok(Some(now)) if now == *released => Ok(false),
            Ok(Some(_)) => Err(unsettled(path, "another user has the tree")),
            // A claim that was damaged since is not one that was released.
            Err(_) if there(&self.dir.join("user.json"))? => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Whether the claim that could not be read was moved to `kept`, as the record at `path`
    /// says. The move alone puts a file there, and leaves none in the tree.
    fn has_moved(&self, kept: &Value, path: &Path) -> Result<bool> {
        let kept = kept.as_str().map(Path::new);
        let Some(kept) = kept.filter(|kept| self.is_claim_file(kept)) else {
            return Err(unsettled(path, "it names no file that keeps a claim"));
        };
        if !there(kept)? {
            return Ok(false);
        }
        if there(&self.dir.join("user.json"))? {
            return Err(unsettled(path, "the claim is both kept and in the tree"));
        }
        Ok(true)
    }

    /// The start of the name of each directory that keeps an unreadable claim of this tree.
    fn claim_prefix(&self) -> String {
        let name = self.dir.file_name().unwrap_or_default().to_string_lossy();
        format!("user-{name}-")
    }

    /// Whether `path` is one that [`Trees::claim_dir`] gives for a claim of this tree.
    fn is_claim_file(&self, path: &Path) -> bool {
        let dir = path.parent().unwrap_or(path);
        let named = dir.file_name().and_then(OsStr::to_str);
        // No link leads out of the work root.
        real_dir(&self.salvage).is_ok()
            && dir.parent() == Some(self.salvage.as_path())
            && named.is_some_and(|name| name.starts_with(&self.claim_prefix()))
            && path == dir.join("user.json")
            && real_dir(dir).is_ok()
    }

    /// The last release of this tree that is `wanted`. It only explains, so one that cannot be
    /// read is passed over.
    fn last_release(&self, wanted: impl Fn(&Value) -> bool) -> Option<Value> {
        let found = self.releases().ok()?;
        let mut done = found.iter().rev().filter(|(_, pending)| !pending);
        done.find_map(|(number, _)| {
            let text = read_record(&self.release_path(*number, false)).ok()?;
            let record: Value = serde_json::from_str(&text).ok()?;
            (self.is_recorded(&record) && wanted(&record)).then_some(record)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_words_of_a_release() {
        let read = |words: &str| {
            let words: Vec<_> = words.split(' ').collect();
            Ask::read(&words).map(|ask| {
                let own = |word: Option<&str>| word.map(str::to_owned);
                (ask.key.to_owned(), own(ask.at), own(ask.reason))
            })
        };
        let some = |word: &str| Some(word.to_owned());
        let whole = Some(("K".into(), some("A"), some("R")));
        assert_eq!(read("release K --at A --reason R"), whole);
        assert_eq!(read("release K --reason R --at A"), whole);
        // These get an answer that says what is missing.
        assert_eq!(
            read("release K --reason R"),
            Some(("K".into(), None, some("R")))
        );
        assert_eq!(read("release K"), Some(("K".into(), None, None)));
        for bad in [
            "release",
            "remove K --at A --reason R",
            "release --at A --reason R",
            "release K --at",
            "release K --at A --at B",
            "release K --force yes",
        ] {
            assert_eq!(read(bad), None, "{bad}");
        }
    }
}

crate::integration_items!("src_release.rs");
