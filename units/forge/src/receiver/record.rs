//! Where each guarded ref last went, kept outside the repository. A backup put
//! back in place has the same directory and so the same identity, but its refs
//! are not where this receiver left them.
use super::{MARK, Place, Update, git, hold, none};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fs::File, os::fd::OwnedFd, path::PathBuf};

/// Without `next` the ref is at `last`. With it a push has prepared the move,
/// and only that push or its holder may say how it ended. Until then a ref at
/// `last` proves nothing: the push may have committed and a backup come back.
#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Move {
    last: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    next: Option<(String, u32)>,
    /// When the process of `next` started. Its number may be used again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    started: Option<u64>,
}

pub(super) struct Record {
    file: PathBuf,
    repo: u64,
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
            repo,
            moves,
            push: place.push,
            _one,
        })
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
        let Some(m) = self.moves.get(name) else {
            return Ok(());
        };
        let next = m.next.as_ref().map(|(next, _)| next.as_str());
        ensure!(
            next.is_none() || next == Some(now) || m.last != now,
            "the end of a push to {name} is not recorded. Try again. If this stays, that push \
             was killed: nothing lands until the operator has checked the repository and run \
             `renew {}` (units/forge/README.md, \"A push with no recorded end\")",
            self.repo
        );
        ensure!(
            next == Some(now) || m.last == now,
            "{name} is not where this receiver left it: the repository was restored, or \
             changed outside the forge. Nothing lands until the operator has checked it \
             and run `renew {}`",
            self.repo
        );
        Ok(())
    }

    /// Under Git's locks on the refs of `all`, before it commits them.
    pub fn prepare(&mut self, main: &str, all: &[Update]) -> Result<()> {
        self.check(main)?;
        let started = Some(hold::started(self.push)?);
        for name in [main, MARK] {
            let moved = all.iter().find(|u| u.name == name);
            // An earlier push that never said it committed has: `check` found
            // the ref where that push put it.
            let open = self.moves.get(name).is_none_or(|m| m.next.is_some());
            if moved.is_some() || open {
                let next = moved.map(|u| (value(&u.new), self.push));
                let last = at(name)?;
                let started = started.filter(|_| next.is_some());
                let m = Move {
                    last,
                    next,
                    started,
                };
                self.moves.insert(name.to_owned(), m);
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

    /// This push is dead and no hook said how it ended. If each ref is where the
    /// push would put it, the push has committed. Any other place proves nothing:
    /// it may have committed and a backup have come back since. The record then
    /// stays open and refuses what comes next, until `renew`. True if closed.
    pub fn resolve(&mut self) -> Result<bool> {
        let push = self.push;
        let own = |m: &&mut Move| m.next.as_ref().is_some_and(|(_, by)| *by == push);
        for (name, m) in &self.moves {
            if let Some((next, by)) = &m.next
                && *by == push
                && at(name)? != *next
            {
                return Ok(false);
            }
        }
        for m in self.moves.values_mut().filter(own) {
            if let Some((next, _)) = m.next.take() {
                m.last = next;
            }
        }
        self.save()?;
        Ok(true)
    }

    /// A push that has prepared a move and still runs, so Git may yet commit it.
    pub fn running(&self) -> Result<Option<(u32, OwnedFd)>> {
        for m in self.moves.values() {
            if let Some((_, push)) = &m.next
                && let Some(process) = hold::running(*push, m.started)?
            {
                return Ok(Some((*push, process)));
            }
        }
        Ok(None)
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
            nonce: Default::default(),
        };
        let [a, b, c] = ["a", "b", "c"].map(|x| x.repeat(40));
        let mut r = Record::open(&place(1), 7).unwrap();
        let next = Some((b.clone(), 1));
        r.moves.insert(
            MARK.into(),
            Move {
                last: a.clone(),
                next,
                started: None,
            },
        );
        r.save().unwrap();
        assert!(r.allows(MARK, &b).is_ok());
        // Not committed yet, or committed and restored since.
        assert!(r.allows(MARK, &a).is_err());
        assert!(r.allows(MARK, &c).is_err());
        drop(r);
        // The same move by a second push is not ended by the first one.
        let mut other = Record::open(&place(2), 7).unwrap();
        other.settle(&moved(MARK, &b), false).unwrap();
        assert!(other.allows(MARK, &b).is_ok());
        drop(other);
        // Its own hook says that Git has aborted it, so the old place stands.
        let text = std::fs::read(dir.path().join("7.refs")).unwrap();
        let mut own = Record::open(&place(1), 7).unwrap();
        own.settle(&moved(MARK, &b), false).unwrap();
        assert!(own.allows(MARK, &a).is_ok() && own.allows(MARK, &b).is_err());
        drop(own);
        std::fs::write(dir.path().join("7.refs"), text).unwrap();
        let mut own = Record::open(&place(1), 7).unwrap();
        own.settle(&moved(MARK, &b), true).unwrap();
        drop(own);
        let r = Record::open(&place(3), 7).unwrap();
        assert!(r.allows(MARK, &b).is_ok());
        // One step back is a restore too.
        assert!(r.allows(MARK, &a).is_err());
        assert!(r.allows("refs/heads/main", &c).is_ok());
    }

    #[test]
    fn a_later_process_with_the_number_of_a_push_is_not_that_push() {
        let dir = tempfile::tempdir().unwrap();
        let push = std::process::id();
        let place = Place {
            file: dir.path().join("receiver.toml"),
            state: dir.path().into(),
            push,
            nonce: Default::default(),
        };
        let own = hold::started(push).unwrap();
        for (next, started, runs) in [
            (Some(("b".repeat(40), push)), own, true),
            (Some(("b".repeat(40), push)), own + 1, false),
            (None, own, false),
        ] {
            let mut r = Record::open(&place, 7).unwrap();
            let m = Move {
                last: "a".repeat(40),
                next,
                started: Some(started),
            };
            r.moves.insert(MARK.into(), m);
            assert_eq!(r.running().unwrap().is_some(), runs);
        }
    }
}
