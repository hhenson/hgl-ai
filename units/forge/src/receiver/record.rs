//! Where each guarded ref last went, kept outside the repository. A backup put
//! back in place has the same directory and so the same identity, but its refs
//! are not where this receiver left them.
use super::{MARK, Place, Update, hold, none, refs, report};
use anyhow::{Context, Result, ensure};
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
    /// The file cannot be parsed and is still in place, so it refuses every push.
    unread: bool,
    _one: File,
}

/// A guarded ref as the repository has it.
struct Seen {
    now: String,
    /// What Git's lock file on the ref says it will become. `None` without one.
    lock: Option<String>,
}

fn see(name: &str) -> Result<Seen> {
    let dir = PathBuf::from(std::env::var_os("GIT_DIR").context("not run by Git")?);
    let lock = match std::fs::read_to_string(dir.join(format!("{name}.lock"))) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        text => Some(text?.trim().to_owned()),
    };
    Ok(Seen {
        now: at(name)?,
        lock,
    })
}

/// Git may run the hooks of a push for a ref that it has already refused to that
/// push, because another push moved the ref or has it locked. The move is this
/// push's own only if the ref is where the push expects it and Git's lock has
/// the push's value. Git writes that before the `prepared` hook, but not for a
/// deletion or for the value that the ref has.
fn holds(u: &Update, seen: &Seen) -> bool {
    (none(&u.old) || u.old == seen.now)
        && (none(&u.new) || u.new == seen.now || seen.lock.as_ref() == Some(&u.new))
}

fn at(name: &str) -> Result<String> {
    Ok(refs(name)?.remove(name).unwrap_or_default())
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
            Ok(text) => serde_json::from_str(&text).with_context(|| {
                format!(
                    "the record of where main and the mark went is not readable. Nothing lands \
                     until the operator has checked the repository and run `renew {repo}`"
                )
            })?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
            Err(err) => return Err(err.into()),
        };
        Ok(Self {
            file,
            repo,
            moves,
            push: place.push,
            unread: false,
            _one,
        })
    }

    /// As [`Self::open`], for `renew` alone. For a record that cannot be parsed an empty
    /// one is given: it would lock `renew` too, which is the way past it. The file stays
    /// in place until [`Self::forget`], so an interrupted `renew` lets no push pass.
    pub fn open_to_renew(place: &Place, repo: u64) -> Result<Self> {
        let _one = place.lock(&format!("{repo}.lock"))?;
        let file = Self::file(place, repo);
        let moves = match std::fs::read(&file) {
            Ok(text) => serde_json::from_slice(&text).ok(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Some(BTreeMap::new()),
            Err(err) => return Err(err.into()),
        };
        // It cannot say which push is open. A landing's holder still can.
        if moves.is_none()
            && let Some(push) = hold::any(place)?
        {
            anyhow::bail!(
                "the record is not readable, and process {push} may be a push that was \
                 accepted. Run this again once it has ended. If it is no push, remove \
                 {push}.wait in the state directory"
            );
        }
        Ok(Self {
            file,
            repo,
            unread: moves.is_none(),
            moves: moves.unwrap_or_default(),
            push: place.push,
            _one,
        })
    }

    /// The record in one line, for the log.
    pub fn line(&self) -> Result<String> {
        Ok(serde_json::to_string(&self.moves)?)
    }

    /// What stalls, and the way past it. `now`: where each guarded ref is.
    pub fn case(&self, now: &BTreeMap<String, String>, runs: Option<u32>) -> String {
        let repo = self.repo;
        if let Some(push) = runs {
            return format!(
                "Push {push} has passed its check and has not ended. Wait for it. If it hangs, end \
                 process {push} and ask again."
            );
        }
        let at = |name: &str| now.get(name).map(String::as_str).unwrap_or_default();
        let next = |m: &Move| m.next.as_ref().map(|(next, _)| next.clone());
        let stalls = |(name, m): &(&String, &Move)| {
            let here = at(name);
            match next(m) {
                Some(next) => next != here,
                None => m.last != here,
            }
        };
        let stalled: Vec<_> = self.moves.iter().filter(stalls).collect();
        if stalled.is_empty() {
            return "Nothing is stalled: the next push goes on.".into();
        }
        let elsewhere = |(name, m): &&(&String, &Move)| m.last != at(name);
        if let Some((name, m)) = stalled.iter().find(elsewhere) {
            let left = next(m).unwrap_or_else(|| m.last.clone());
            return format!(
                "{name} is not where a push left it: a backup was put back, or someone moved it \
                 outside the forge. If {left} is not in it, a landing is missing: recover that \
                 first, or accept its loss. Then run `renew {repo}`."
            );
        }
        // Each stalled one is where it was before a push whose end nobody recorded.
        let moved = self
            .moves
            .iter()
            .any(|(name, m)| next(m).is_some_and(|next| next == at(name) && next != m.last));
        if moved {
            return format!(
                "The push was killed between its two refs: only one has moved. Decide whether it \
                 counts. If it does, put each ref where it would have gone, in the repository:\n{}\
                 If it does not, put each back where it was:\n{}\
                 Do all of one list and none of the other. Then run `renew {repo}`.",
                self.puts(now, |m| m.next.as_ref().map(|(next, _)| next)),
                self.puts(now, |m| m.next.as_ref().map(|_| &m.last)),
            );
        }
        format!(
            "A push was killed, and no ref shows its move. If no backup was put back since, it \
             never landed and nothing is missing. If one was, recover the landing first, or \
             accept its loss. Then run `renew {repo}`."
        )
    }

    /// A command for each ref that is not where `to` has it. Main and the mark never
    /// share a commit, so each has its own. Git refuses one if the ref has moved since.
    fn puts(
        &self,
        now: &BTreeMap<String, String>,
        to: impl Fn(&Move) -> Option<&String>,
    ) -> String {
        const GIT: &str = "git -c core.hooksPath=/dev/null update-ref";
        let mut text = String::new();
        for (name, m) in &self.moves {
            let here = now.get(name).map(String::as_str).unwrap_or_default();
            let Some(to) = to(m).filter(|to| *to != here) else {
                continue;
            };
            text += &match (to.as_str(), here) {
                ("", here) => format!("  {GIT} -d {name} {here}\n"),
                // Git's own word for a ref that must not be there.
                (to, "") => format!("  {GIT} {name} {to} {}\n", "0".repeat(40)),
                (to, here) => format!("  {GIT} {name} {to} {here}\n"),
            };
        }
        text
    }

    /// A line for each guarded ref: where it is, was and would have gone.
    pub fn places(&self, now: &BTreeMap<String, String>) -> String {
        let shown = |oid: &str| if oid.is_empty() { "nothing" } else { oid }.to_owned();
        let mut text = String::new();
        for (name, m) in &self.moves {
            let here = shown(now.get(name).map(String::as_str).unwrap_or_default());
            text += &format!("{name}: now {here}, last {}", shown(&m.last));
            if let Some((next, push)) = &m.next {
                text += &format!(", and push {push} would put it at {}", shown(next));
            }
            text.push('\n');
        }
        text
    }

    /// The names of the refs that it follows.
    pub fn names(&self) -> impl Iterator<Item = &String> {
        self.moves.keys()
    }

    fn save(&self) -> Result<()> {
        super::replace(&self.file, &serde_json::to_string(&self.moves)?)
    }

    /// No other push is open, and main and the mark are where this receiver last
    /// saw them go.
    pub fn check(&self, main: &str) -> Result<()> {
        self.alone(self.running(Some(self.push))?.is_some())?;
        for name in [main, MARK] {
            self.allows(name, &at(name)?)?;
        }
        Ok(())
    }

    /// Even where the open push has moved its refs already, only its own hook
    /// writes down how it ended.
    fn alone(&self, other: bool) -> Result<()> {
        ensure!(
            !other,
            "another push to main or the mark has passed its check and has not ended. Try again"
        );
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
             was killed: nothing lands until the operator has asked `state {0}`, done what it \
             says and run `renew {0}` (units/forge/README.md, \"A push with no recorded end\")",
            self.repo
        );
        ensure!(
            next == Some(now) || m.last == now,
            "{name} is not where this receiver left it: the repository was restored, or \
             changed outside the forge. Nothing lands until the operator has asked `state {0}`, \
             done what it says and run `renew {0}`",
            self.repo
        );
        Ok(())
    }

    /// Under Git's locks on the refs of `all`, before it commits them. An error
    /// leaves the record as it was.
    pub fn prepare(&mut self, main: &str, all: &[Update]) -> Result<()> {
        let started = hold::started(self.push)?;
        let other = self.running(Some(self.push))?.is_some();
        self.take(
            [(main, see(main)?), (MARK, see(MARK)?)],
            all,
            started,
            other,
        )
    }

    /// `prepare` with what it read: the refs, when this push started, and
    /// whether another push is open.
    fn take(
        &mut self,
        seen: [(&str, Seen); 2],
        all: &[Update],
        started: u64,
        other: bool,
    ) -> Result<()> {
        self.alone(other)?;
        for (name, seen) in &seen {
            self.allows(name, &seen.now)?;
            ensure!(
                all.iter().all(|u| u.name != *name || holds(u, seen)),
                "another push to {name} came first or has it locked. Try again"
            );
        }
        for (name, seen) in seen {
            let moved = all.iter().find(|u| u.name == name);
            // An earlier push that never said it committed has: `allows` found
            // the ref where that push put it.
            let open = self.moves.get(name).is_none_or(|m| m.next.is_some());
            if moved.is_some() || open {
                let next = moved.map(|u| (value(&u.new), self.push));
                let m = Move {
                    last: seen.now,
                    started: next.is_some().then_some(started),
                    next,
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
    /// `but` is a push that does not count.
    pub fn running(&self, but: Option<u32>) -> Result<Option<(u32, OwnedFd)>> {
        for m in self.moves.values() {
            if let Some((_, push)) = &m.next
                && Some(*push) != but
                && let Some(process) = hold::running(*push, m.started)?
            {
                return Ok(Some((*push, process)));
            }
        }
        Ok(None)
    }

    /// The next moves start a new record. Only once the new identity is durable: the
    /// old one's attempts pass without the record.
    pub fn forget(self, place: &Place) -> Result<()> {
        if self.unread {
            std::fs::rename(&self.file, self.file.with_extension("refs.unread"))?;
            report::note(
                place,
                &format!(
                    "the record of repository {} was not readable: it is kept beside. A \
                     fence or an owner's merge that was accepted and has not ended cannot be \
                     seen without it, and can still move a ref: see that no push runs there",
                    self.repo
                ),
            );
            return Ok(());
        }
        match std::fs::remove_file(&self.file) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err.into()),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{super::updates, *};

    fn moved(name: &str, new: &str) -> Vec<Update> {
        updates(&format!("{} {new} {name}\n", "0".repeat(40)))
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
            assert_eq!(r.running(None).unwrap().is_some(), runs);
            assert!(r.running(Some(push)).unwrap().is_none());
        }
    }

    const MAIN: &str = "refs/heads/main";

    /// Two pushes to main from the same place, as Git shows them to the hooks.
    struct Two {
        dir: tempfile::TempDir,
        base: String,
        /// Main itself, and the push that has Git's lock on it.
        now: String,
        lock: Option<u32>,
        /// The pushes that passed their check and have not ended.
        open: Vec<u32>,
    }

    impl Two {
        fn new() -> Self {
            let base = "0a".repeat(20);
            let two = Self {
                dir: tempfile::tempdir().unwrap(),
                now: base.clone(),
                base,
                lock: None,
                open: Vec::new(),
            };
            // An earlier push has left main at the base.
            let mut r = two.record(9);
            let m = Move {
                last: two.base.clone(),
                next: None,
                started: None,
            };
            r.moves.insert(MAIN.into(), m);
            r.save().unwrap();
            drop(r);
            two
        }

        fn record(&self, push: u32) -> Record {
            let place = Place {
                file: self.dir.path().join("receiver.toml"),
                state: self.dir.path().into(),
                push,
                nonce: Default::default(),
            };
            Record::open(&place, 7).unwrap()
        }

        fn text(&self) -> String {
            std::fs::read_to_string(self.dir.path().join("7.refs")).unwrap()
        }

        fn value(push: u32) -> String {
            push.to_string().repeat(40)
        }

        fn update(&self, push: u32) -> Vec<Update> {
            updates(&format!("{} {} {MAIN}\n", self.base, Self::value(push)))
        }

        /// Git takes its lock if it can. It runs the hook even if it cannot.
        fn prepare(&mut self, push: u32) -> Result<()> {
            if self.lock.is_none() && self.now == self.base {
                self.lock = Some(push);
            }
            let main = Seen {
                now: self.now.clone(),
                lock: self.lock.map(Self::value),
            };
            let mark = Seen {
                now: String::new(),
                lock: None,
            };
            let other = self.open.iter().any(|p| *p != push);
            let all = self.update(push);
            self.record(push)
                .take([(MAIN, main), (MARK, mark)], &all, 1, other)?;
            self.open.push(push);
            Ok(())
        }

        /// Git moves main and gives up its lock before it runs the hook.
        fn finish(&mut self, push: u32, commits: bool) {
            if self.lock == Some(push) {
                self.lock = None;
                if commits {
                    self.now = Self::value(push);
                }
            }
        }

        fn hook(&mut self, push: u32, committed: bool) {
            let all = self.update(push);
            self.record(push).settle(&all, committed).unwrap();
            self.open.retain(|p| *p != push);
        }
    }

    /// The first push has the lock. The second one comes at each point of the
    /// first one's way, and the first one commits or aborts.
    #[test]
    fn two_pushes_to_main_in_any_order_leave_the_record_right() {
        for commits in [true, false] {
            for point in 0..=3 {
                let why = format!("commits: {commits}, point: {point}");
                let second = |two: &mut Two, at: i32| {
                    if at != point {
                        return;
                    }
                    let before = two.text();
                    let free = two.lock.is_none() && two.now == two.base && two.open.is_empty();
                    let taken = two.prepare(2);
                    if free {
                        taken.unwrap();
                        two.finish(2, true);
                        two.hook(2, true);
                        return;
                    }
                    let said = taken.expect_err(&why).to_string();
                    assert!(said.contains("Try again"), "{why}: {said}");
                    // Git aborts it and runs that hook too.
                    two.finish(2, false);
                    two.hook(2, false);
                    assert_eq!(two.text(), before, "{why}");
                };
                let mut two = Two::new();
                // Git has locked main for the first push, whose hook comes next.
                two.lock = Some(1);
                second(&mut two, 0);
                two.prepare(1).unwrap();
                second(&mut two, 1);
                two.finish(1, commits);
                second(&mut two, 2);
                two.hook(1, commits);
                second(&mut two, 3);
                let lands = match (commits, point) {
                    (true, _) => Two::value(1),
                    (false, 3) => Two::value(2),
                    (false, _) => two.base.clone(),
                };
                assert_eq!(two.now, lands, "{why}");
                let r = two.record(3);
                r.allows(MAIN, &two.now).unwrap();
                assert_eq!(r.moves[MAIN].last, two.now, "{why}");
                assert_eq!(r.moves[MAIN].next, None, "{why}");
                // A backup from before the landing still locks.
                if two.now != two.base {
                    assert!(r.allows(MAIN, &two.base).is_err(), "{why}");
                }
            }
        }
    }

    /// With no other push in the record, Git's own state must tell.
    #[test]
    fn a_push_takes_only_a_ref_that_git_has_locked_for_it() {
        let oids = ["a", "b", "c", "0"].map(|x| x.repeat(40));
        let [a, b, c, z] = oids.each_ref().map(String::as_str);
        for (old, new, now, lock, own) in [
            (a, b, a, Some(b), true),
            // Another push has the lock, or has moved the ref.
            (a, b, a, Some(c), false),
            (a, b, a, None, false),
            (a, b, c, None, false),
            (a, b, c, Some(b), false),
            // A first value.
            (z, b, "", Some(b), true),
            (z, b, "", Some(c), false),
            // Git writes no value for a deletion, or for one that is there.
            (a, z, a, Some(""), true),
            (b, b, b, Some(""), true),
        ] {
            let u = &updates(&format!("{old} {new} {MAIN}\n"))[0];
            let seen = Seen {
                now: now.to_owned(),
                lock: lock.map(str::to_owned),
            };
            assert_eq!(holds(u, &seen), own, "{u:?} {now} {lock:?}");
        }
    }

    /// Each state of the record gets its own next step (#4307).
    #[test]
    fn the_state_of_a_stalled_record_says_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place {
            file: dir.path().join("receiver.toml"),
            state: dir.path().into(),
            push: 1,
            nonce: Default::default(),
        };
        let [a, b, c] = ["a", "b", "c"].map(|x| x.repeat(40));
        // Main and the mark, each with whether the push that was killed had it.
        let case = |open: bool, main: &str, mark: &str| {
            let mut r = Record::open(&place, 7).unwrap();
            for name in [MAIN, MARK] {
                let m = Move {
                    last: a.clone(),
                    next: open.then(|| (b.clone(), 5)),
                    started: None,
                };
                r.moves.insert(name.into(), m);
            }
            let now = [(MAIN, main), (MARK, mark)];
            let now = now.map(|(name, oid)| (name.to_owned(), oid.to_owned()));
            r.case(&now.into(), None)
        };
        for (open, main, mark, says, renews) in [
            (false, &a, &a, "Nothing is stalled", false),
            (true, &b, &b, "Nothing is stalled", false),
            (true, &a, &a, "no ref shows its move", true),
            (true, &b, &a, "only one has moved", true),
            (true, &c, &a, "refs/heads/main is not where", true),
            (false, &a, &c, "refs/lander/mark is not where", true),
        ] {
            let said = case(open, main, mark);
            assert!(said.contains(says), "{said}");
            assert_eq!(said.contains("`renew 7`"), renews, "{said}");
        }
        // Main and the mark go to different commits, so each command names its own.
        let [m, n] = ["d", "e"].map(|x| x.repeat(40));
        let mut r = Record::open(&place, 7).unwrap();
        for (name, last, next) in [(MAIN, &a, &b), (MARK, &m, &n)] {
            let m = Move {
                last: last.clone(),
                next: Some((next.clone(), 5)),
                started: None,
            };
            r.moves.insert(name.into(), m);
        }
        let git = "git -c core.hooksPath=/dev/null update-ref";
        for (main, mark, counts, not) in [
            (&b, &m, format!("{MARK} {n} {m}"), format!("{MAIN} {a} {b}")),
            (&a, &n, format!("{MAIN} {b} {a}"), format!("{MARK} {m} {n}")),
        ] {
            let now = [(MAIN, main), (MARK, mark)];
            let now = now.map(|(name, oid)| (name.to_owned(), oid.clone()));
            let said = r.case(&now.into(), None);
            let (yes, no) = said.split_once("If it does not").unwrap();
            for (list, command) in [(yes, counts), (no, not)] {
                assert!(list.contains(&format!("  {git} {command}\n")), "{said}");
                assert_eq!(list.matches(git).count(), 1, "{said}");
            }
        }
        // The first mark: there was none before.
        r.moves.get_mut(MARK).unwrap().last.clear();
        let now = [(MAIN.to_owned(), a.clone()), (MARK.to_owned(), n.clone())];
        let said = r.case(&now.into(), None);
        assert!(said.contains(&format!("{git} -d {MARK} {n}\n")), "{said}");
        // It has the record's lock until then, and the next one waits for that.
        drop(r);
        let r = Record::open(&place, 7).unwrap();
        assert!(r.case(&BTreeMap::new(), Some(5)).contains("process 5"));
    }

    #[test]
    fn a_record_that_is_not_readable_locks_all_but_a_renewal() {
        let dir = tempfile::tempdir().unwrap();
        let place = Place {
            file: dir.path().join("receiver.toml"),
            state: dir.path().into(),
            push: 1,
            nonce: Default::default(),
        };
        std::fs::write(dir.path().join("7.refs"), "{").unwrap();
        let said = format!("{:#}", Record::open(&place, 7).err().unwrap());
        assert!(said.contains("run `renew 7`"), "{said}");
        // A landing may still be under way: this process stands for its push.
        let own = std::process::id();
        let wait = dir.path().join(format!("{own}.wait"));
        std::fs::write(&wait, "2s").unwrap();
        let said = format!("{:#}", Record::open_to_renew(&place, 7).err().unwrap());
        assert!(said.contains(&format!("remove {own}.wait")), "{said}");
        assert!(Record::open(&place, 7).is_err());
        std::fs::remove_file(&wait).unwrap();
        let r = Record::open_to_renew(&place, 7).unwrap();
        assert!(r.moves.is_empty());
        // Until it is forgotten the file refuses every push.
        drop(r);
        assert!(Record::open(&place, 7).is_err());
        let r = Record::open_to_renew(&place, 7).unwrap();
        // The lock that it was read under is still held.
        let lock = File::open(dir.path().join("7.lock")).unwrap();
        assert!(lock.try_lock().is_err());
        r.forget(&place).unwrap();
        assert!(Record::open(&place, 7).is_ok());
        let kept = std::fs::read_to_string(dir.path().join("7.refs.unread"));
        assert_eq!(kept.unwrap(), "{");
    }
}
