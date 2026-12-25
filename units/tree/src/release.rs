//! The way out of a claim that stayed: `tree override release` (hgl-ai#5042). It ends the
//! one claim that the operator read, and keeps a record of it in the place.
use super::*;
use crate::place::{Place, User, build_id, invalid, real_dir, turn_id};
use serde_json::{Value, json};
use std::io::Write as _;

/// The directory of the records, in the place: one numbered file for each release.
pub(crate) const RELEASED: &str = "released";
/// `--at` for a claim that cannot be read.
const UNREADABLE: &str = "unreadable";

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
        let user = self.named_claim(&p, at)?;
        match processes::running_in(&p.dir) {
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
        // A claim that cannot be read is moved whole, whatever it is.
        let kept = match &user {
            Some(user) => {
                record["user"] = json!(user);
                None
            }
            None => {
                let dir = self.claim_dir(&p)?;
                record["kept"] = json!(dir.path().join("user.json"));
                Some(dir)
            }
        };
        let written = p.record_release(&record)?;
        let ended = match &kept {
            Some(dir) => std::fs::rename(&claim, dir.path().join("user.json")),
            None => std::fs::remove_file(&claim),
        };
        if let Err(e) = ended {
            // The claim stays, so nothing may say that it was released.
            let _ = std::fs::remove_file(written);
            return Err(TreeError::io(&claim, e));
        }
        if let Some(dir) = kept {
            let _ = dir.keep();
        }
        Ok(record)
    }

    /// The claim on the tree, if it is the one that `at` names. `None` is one that cannot be
    /// read. Requires the place lock.
    fn named_claim(&self, p: &Place, at: &str) -> Result<Option<User>> {
        let key = &p.key;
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
                if let Some(last) = p.last_release() {
                    let claim = match User::read(&last["user"]) {
                        Ok(user) => format!("the claim of {}", user.named()),
                        Err(_) => "a claim that could not be read".into(),
                    };
                    let when = last["released_at"].as_str().unwrap_or("an unknown time");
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

    /// A new directory for a claim that cannot be read. It goes again unless it is kept.
    fn claim_dir(&self, p: &Place) -> Result<tempfile::TempDir> {
        let salvage = self.layout.salvage_dir();
        real_dir(&salvage)?;
        mkdir(&salvage)?;
        let name = p.dir.file_name().unwrap_or_default().to_string_lossy();
        tempfile::Builder::new()
            .prefix(&format!("user-{name}-"))
            .tempdir_in(&salvage)
            .map_err(|e| TreeError::io(&salvage, e))
    }
}

impl Place {
    /// The numbers of the place's records of releases, in order.
    fn releases(&self) -> Result<Vec<u64>> {
        let dir = self.root.join(RELEASED);
        if !real_dir(&dir)? {
            return Ok(Vec::new());
        }
        let mut found: Vec<u64> = read_dir(&dir)?
            .iter()
            .filter_map(|e| e.file_name().to_str()?.strip_suffix(".json")?.parse().ok())
            .collect();
        found.sort_unstable();
        Ok(found)
    }

    /// Put the record on the disk before the claim ends, and return its path.
    fn record_release(&self, record: &Value) -> Result<PathBuf> {
        let next = self.releases()?.last().map_or(1, |last| last + 1);
        let dir = self.root.join(RELEASED);
        mkdir(&dir)?;
        let path = dir.join(format!("{next}.json"));
        let write = || {
            let mut file = tempfile::NamedTempFile::new_in(&dir)?;
            writeln!(file, "{record}")?;
            file.as_file().sync_all()?;
            file.persist_noclobber(&path).map_err(|e| e.error)?;
            std::fs::File::open(&dir)?.sync_all()
        };
        write().map_err(|e| TreeError::io(&path, e))?;
        Ok(path)
    }

    /// The last release of this tree. It only explains, so one that cannot be read is
    /// passed over.
    fn last_release(&self) -> Option<Value> {
        let dir = self.root.join(RELEASED);
        self.releases().ok()?.iter().rev().find_map(|number| {
            let text = read_regular(&dir.join(format!("{number}.json"))).ok()?;
            let record: Value = serde_json::from_str(&text).ok()?;
            (record["key"] == self.key).then_some(record)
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
