//! Where each guarded ref last went, kept outside the repository. A backup put
//! back in place has the same directory and so the same identity, but its refs
//! are not where this receiver left them.
use super::{MARK, Place, Update, git, none};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs::File, path::PathBuf};

/// Without `next` the ref is at `last`. With it a push has prepared the move,
/// and only that push may say how it ended.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Move {
    last: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next: Option<(String, u32)>,
}

pub(super) struct Record {
    file: PathBuf,
    moves: BTreeMap<String, Move>,
    push: u32,
    _one: File,
}

fn at(name: &str) -> Result<String> {
    let oid = git(&["for-each-ref", "--format=%(objectname)", name])?;
    Ok(oid.trim().to_owned())
}

fn value(oid: &str) -> String {
    if none(oid) { "" } else { oid }.to_owned()
}

impl Record {
    fn file(place: &Place, repo: u64) -> PathBuf {
        place.state.join(format!("{repo}.refs"))
    }

    /// Alone until dropped. A push writes its move here before Git commits it,
    /// so no ref can pass the record while this is open.
    pub fn open(place: &Place, repo: u64) -> Result<Self> {
        let _one = place.lock(&format!("{repo}.lock"))?;
        let file = Self::file(place, repo);
        let moves = match std::fs::read_to_string(&file) {
            Ok(text) => serde_json::from_str(&text)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => return Err(err.into()),
        };
        Ok(Self {
            file,
            moves,
            push: place.push,
            _one,
        })
    }

    pub fn names(&self) -> Vec<String> {
        self.moves.keys().cloned().collect()
    }

    fn save(&self) -> Result<()> {
        super::replace(&self.file, &serde_json::to_string(&self.moves)?)
    }

    /// Main and the mark are where this receiver last saw them go.
    pub fn check(&self, main: &str) -> Result<()> {
        for name in [main, MARK] {
            self.allows(name, &at(name)?)?;
        }
        Ok(())
    }

    fn allows(&self, name: &str, now: &str) -> Result<()> {
        let known = self
            .moves
            .get(name)
            .is_none_or(|m| m.last == now || m.next.as_ref().is_some_and(|(next, _)| next == now));
        ensure!(
            known,
            "{name} is not where this receiver left it: the repository was restored, or \
             changed outside the forge. After a check, `renew` its identity"
        );
        Ok(())
    }

    /// Under Git's locks on the refs of `all`, before it commits them.
    pub fn prepare(&mut self, main: &str, all: &[Update]) -> Result<()> {
        self.check(main)?;
        for name in [main, MARK] {
            let moved = all.iter().find(|u| u.name == name);
            if moved.is_some() || !self.moves.contains_key(name) {
                let next = moved.map(|u| (value(&u.new), self.push));
                let last = at(name)?;
                self.moves.insert(name.to_owned(), Move { last, next });
            }
        }
        self.save()
    }

    /// The push has ended. A later push may have written its own move already.
    pub fn settle(&mut self, all: &[Update], committed: bool) -> Result<()> {
        let mut changed = false;
        for u in all {
            let Some(m) = self.moves.get_mut(&u.name) else {
                continue;
            };
            let new = value(&u.new);
            if m.next.as_ref() == Some(&(new.clone(), self.push)) {
                m.next = None;
                if committed {
                    m.last = new;
                }
                changed = true;
            }
        }
        if changed { self.save() } else { Ok(()) }
    }

    /// The next moves start a new record.
    pub fn forget(self) -> Result<()> {
        match std::fs::remove_file(&self.file) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn moved(name: &str, new: &str) -> Vec<Update> {
        super::super::updates(&format!("{} {new} {name}\n", "0".repeat(40)))
    }

    #[test]
    fn only_the_push_that_prepared_a_move_settles_it() {
        let dir = tempfile::tempdir().unwrap();
        let place = |push| Place {
            file: dir.path().join("receiver.toml"),
            state: dir.path().into(),
            push,
        };
        let [a, b, c] = ["a", "b", "c"].map(|x| x.repeat(40));
        let mut r = Record::open(&place(1), 7).unwrap();
        let next = Some((b.clone(), 1));
        r.moves.insert(
            MARK.into(),
            Move {
                last: a.clone(),
                next,
            },
        );
        r.save().unwrap();
        for at in [&a, &b] {
            assert!(r.allows(MARK, at).is_ok());
        }
        assert!(r.allows(MARK, &c).is_err());
        drop(r);
        // The same move by a second push is not ended by the first one.
        let mut other = Record::open(&place(2), 7).unwrap();
        other.settle(&moved(MARK, &b), false).unwrap();
        assert!(other.allows(MARK, &b).is_ok());
        drop(other);
        let mut own = Record::open(&place(1), 7).unwrap();
        own.settle(&moved(MARK, &b), true).unwrap();
        drop(own);
        let r = Record::open(&place(3), 7).unwrap();
        assert!(r.allows(MARK, &b).is_ok());
        // One step back is a restore too.
        assert!(r.allows(MARK, &a).is_err());
        assert!(r.allows("refs/heads/main", &c).is_ok());
    }
}
