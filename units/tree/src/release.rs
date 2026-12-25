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

/// A record that stands in the way of each change of the claim, until a person has looked.
fn unsettled(path: &Path, why: &str) -> TreeError {
    let path = path.display();
    let why = format!(
        "whether a release of the claim was finished is not known: {path}: {why}. Mend that file \
         on the host, or move it out of the place"
    );
    TreeError::Refused("user-unknown", why)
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
        let listed = self
            .releases()
            .map_err(|e| unsettled(&self.root.join(RELEASED), &e.to_string()))?;
        for (number, _) in listed.into_iter().filter(|(_, pending)| *pending) {
            let path = self.release_path(number, true);
            let text = read_record(&path).map_err(|e| unsettled(&path, &e.to_string()))?;
            let record: Value = serde_json::from_str(&text).unwrap_or_default();
            let Some(key) = record["key"].as_str() else {
                return Err(unsettled(&path, "it names no tree"));
            };
            if key != self.key {
                // Of another tree of the place, which settles its own.
                continue;
            }
            let ended = if record["user"].is_object() {
                let released = User::read(&record["user"])
                    .map_err(|_| unsettled(&path, "it names no user"))?;
                self.has_ended(&released)?
            } else {
                let kept = record["kept"].as_str().map(Path::new);
                let Some(kept) = kept.filter(|kept| self.is_claim_file(kept)) else {
                    return Err(unsettled(&path, "it names no claim"));
                };
                // The move alone puts a file there.
                let moved = there(kept)?;
                if !moved {
                    // Only an empty directory goes.
                    let _ = std::fs::remove_dir(kept.parent().unwrap());
                }
                moved
            };
            if ended {
                self.complete_release(number)?;
            } else {
                std::fs::remove_file(&path).map_err(|e| TreeError::io(&path, e))?;
            }
        }
        Ok(())
    }

    /// Whether the claim of `released` is gone, or another one is there now.
    fn has_ended(&self, released: &User) -> Result<bool> {
        match user_at(&self.dir) {
            Ok(now) => Ok(now.as_ref() != Some(released)),
            // A claim that was damaged since is not one that was released.
            Err(_) if there(&self.dir.join("user.json"))? => Ok(false),
            Err(e) => Err(e),
        }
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
        dir.parent() == Some(self.salvage.as_path())
            && named.is_some_and(|name| name.starts_with(&self.claim_prefix()))
            && path == dir.join("user.json")
            && real_dir(dir).is_ok()
    }

    /// The last release of this tree. It only explains, so one that cannot be read is
    /// passed over.
    fn last_release(&self) -> Option<Value> {
        let found = self.releases().ok()?;
        let mut done = found.iter().rev().filter(|(_, pending)| !pending);
        done.find_map(|(number, _)| {
            let text = read_record(&self.release_path(*number, false)).ok()?;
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

/// With real Git. Who runs in the tree is told, since a test's sandbox hides the host's
/// processes. `tests/integration/ways.rs` has the cases with real ones.
#[cfg(all(test, feature = "integration"))]
mod integration {
    use super::*;

    const KEY: &str = "host-a=demo=12";
    const MAIN: &str = "host-a=demo";
    const ID: &str = "20261219-090500-ab12cd";
    const LOST: &str = "20261219T103000Z-lost";
    const NEXT: &str = "20261219T113000Z-next";

    struct Fixture {
        root: PathBuf,
        git: Git,
        seed: PathBuf,
        trees: Trees,
        _temp: tempfile::TempDir,
    }

    fn turn(id: &str) -> Value {
        json!({"kind":"turn","turn":id,
            "seat":{"kind":"worker","role":"impl","repo":"demo","issue":12}})
    }
    fn build() -> Value {
        json!({"kind":"build","build":ID})
    }
    fn code(result: Result<Value>) -> (&'static str, String) {
        match result.unwrap_err() {
            TreeError::Refused(code, why) => (code, why),
            e => panic!("{e}"),
        }
    }

    impl Fixture {
        fn new() -> Self {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let git = testing::git(&root);
            let (_, seed) = testing::remote(&git, &root, "demo");
            let remote = Remote {
                clone_url: format!("{}/{{repo}}.git", root.display()),
                branch_prefix: String::new(),
            };
            let layout = Layout::new(root.join("work")).unwrap();
            let trees = Trees::with(layout, "host-a", &remote, git.clone());
            Self {
                root,
                git,
                seed,
                trees,
                _temp: temp,
            }
        }
        fn make(&self, id: &str) -> PathBuf {
            let ask = json!({"task":{"repo":"demo","issue":12},"user":turn(id),
                "create":{"kind":"implement","title":"Fix",
                    "delivery":{"seq":3,"stream_created":42}}});
            let made = self.trees.take(&ask, false).unwrap();
            PathBuf::from(made["dir"].as_str().unwrap())
        }
        fn main(&self) -> Value {
            let ask = json!({"kind":"main","repo":"demo","user":build()});
            self.trees.take(&ask, false).unwrap()
        }
        fn release(&self, key: &str, at: &str) -> Result<Value> {
            let (at, reason) = (Some(at), Some("the bridge lost it"));
            self.trees
                .release_unless(&Ask { key, at, reason }, |_| Ok(None))
        }
        fn free(&self, id: &str) {
            let freed = self.trees.free(&json!({"key":KEY,"user":turn(id)}));
            assert_eq!(freed.unwrap()["freed"], true);
        }
        fn record(&self, name: &str) -> PathBuf {
            self.root.join("work/.tasks/demo#12/released").join(name)
        }
        fn read(&self, name: &str) -> Value {
            serde_json::from_slice(&std::fs::read(self.record(name)).unwrap()).unwrap()
        }
        /// As a stop leaves the record of a release.
        fn pend(&self, record: &Value) {
            std::fs::create_dir_all(self.record("")).unwrap();
            std::fs::write(self.record("1.pending"), record.to_string()).unwrap();
        }
    }

    /// The turn's edits stay, and the next user has the tree.
    #[test]
    fn a_claim_that_stayed_is_released() {
        let f = Fixture::new();
        assert_eq!(code(f.release(KEY, LOST)).0, "not-held");
        let tree = f.make(LOST);
        std::fs::write(tree.join("src/draft"), "draft").unwrap();
        let done = f.release(KEY, LOST).unwrap();
        assert_eq!(done["user"], turn(LOST));
        assert_eq!((&done["at"], &done["key"]), (&json!(LOST), &json!(KEY)));
        assert_eq!(f.read("1.json"), done);
        assert!(!f.record("1.pending").exists());
        assert!(!tree.join("user.json").exists());
        assert!(tree.join("src/draft").is_file());

        // After a lost answer it says so, and it does not touch the next user's claim.
        let (why, told) = code(f.release(KEY, LOST));
        assert_eq!(why, "not-held");
        let when = done["released_at"].as_str().unwrap();
        assert!(told.contains(LOST) && told.contains(when), "{told}");
        f.make(NEXT);
        for at in [LOST, UNREADABLE] {
            assert_eq!(code(f.release(KEY, at)).0, "in-use");
        }
        let second = f.release(KEY, NEXT).unwrap();
        assert_eq!((f.read("1.json"), f.read("2.json")), (done, second));
        // The records hold no removal.
        std::fs::remove_file(tree.join("src/draft")).unwrap();
        f.trees.remove_place(KEY, false).unwrap();
    }

    #[test]
    fn a_process_or_an_unproved_look_keeps_the_claim() {
        let f = Fixture::new();
        let tree = f.make(LOST);
        let (at, reason) = (Some(LOST), Some("x"));
        for (found, why) in [
            (Ok(Some(20)), "running"),
            (Err("hidden".to_owned()), "not-known"),
        ] {
            let ask = Ask {
                key: KEY,
                at,
                reason,
            };
            let refused = f.trees.release_unless(&ask, |_| found.clone());
            assert_eq!(code(refused).0, why);
        }
        assert!(tree.join("user.json").is_file() && !f.record("").exists());
    }

    #[test]
    fn a_build_s_claim_on_a_main_tree_is_released() {
        let f = Fixture::new();
        f.main();
        assert_eq!(f.release(MAIN, ID).unwrap()["user"], build());
        assert_eq!(f.main()["reused"], true);
        f.release(MAIN, ID).unwrap();
        f.trees.remove_place(MAIN, false).unwrap();
    }

    #[test]
    fn a_claim_that_cannot_be_read_is_kept_whole() {
        let f = Fixture::new();
        let user = f.make(LOST).join("user.json");
        // Its first MiB is a valid claim.
        let mut long = turn(LOST).to_string();
        long.push_str(&" ".repeat((1 << 20) - long.len()));
        long.push_str("more");
        for text in ["{", &long] {
            std::fs::write(&user, text).unwrap();
            assert_eq!(code(f.release(KEY, LOST)).0, "user-unknown");
            let done = f.release(KEY, UNREADABLE).unwrap();
            assert!(done.get("user").is_none());
            let kept = Path::new(done["kept"].as_str().unwrap());
            assert!(kept.starts_with(f.root.join("work/salvage")));
            assert!(std::fs::read_to_string(kept).unwrap() == text);
            assert!(!user.exists());
        }
        assert_eq!(code(f.release(KEY, UNREADABLE)).0, "not-held");
    }

    #[test]
    fn a_release_that_stopped_before_its_end_is_no_release() {
        let f = Fixture::new();
        let tree = f.make(LOST);
        let stopped = json!({"way":"release","key":KEY,"at":LOST,"reason":"x",
            "released_at":"20261219T110000Z","user":turn(LOST)});
        f.pend(&stopped);
        f.free(LOST);
        assert!(!f.record("1.pending").exists());
        let (why, told) = code(f.release(KEY, LOST));
        assert!(why == "not-held" && !told.contains("released"), "{told}");

        // The same of a claim that cannot be read, whose new directory is still empty.
        std::fs::write(tree.join("user.json"), "{").unwrap();
        let empty = f.root.join("work/salvage/user-demo#12-x");
        std::fs::create_dir_all(&empty).unwrap();
        f.pend(&json!({"key":KEY,"kept":empty.join("user.json")}));
        let done = f.release(KEY, UNREADABLE).unwrap();
        assert!(!empty.exists());
        assert_eq!(f.read("1.json"), done);
    }

    #[test]
    fn a_release_that_stopped_after_its_end_is_told() {
        let f = Fixture::new();
        let tree = f.make(LOST);
        let stopped = json!({"way":"release","key":KEY,"at":LOST,"reason":"x",
            "released_at":"20261219T110000Z","user":turn(LOST)});
        f.pend(&stopped);
        std::fs::remove_file(tree.join("user.json")).unwrap();
        // The same turn has the tree again: its new claim is not the one that ended.
        f.make(LOST);
        assert_eq!(f.read("1.json"), stopped);
        f.free(LOST);
        let (_, told) = code(f.release(KEY, LOST));
        assert!(told.contains("20261219T110000Z"), "{told}");
    }

    /// Neither the claim nor anything else changes for a record that says too little.
    #[test]
    fn a_pending_record_that_cannot_be_trusted_holds_the_claim() {
        let f = Fixture::new();
        let user = f.make(LOST).join("user.json");
        let other = f.root.join("other");
        std::fs::create_dir(&other).unwrap();
        let salvage = f.root.join("work/salvage");
        let foreign = salvage.join("user-demo#13-x");
        std::fs::create_dir_all(&foreign).unwrap();
        let asked = json!({"key":KEY,"user":turn(LOST)});
        for record in [
            Value::Null,
            json!({"kept":other.join("user.json")}),
            json!({"key":KEY}),
            json!({"key":KEY,"user":{"kind":"turn"}}),
            json!({"key":KEY,"kept":other.join("user.json")}),
            json!({"key":KEY,"kept":foreign.join("user.json")}),
            json!({"key":KEY,"kept":salvage.join("user-demo#12-x/../../../other/user.json")}),
        ] {
            f.pend(&record);
            for refused in [f.trees.free(&asked), f.release(KEY, LOST)] {
                assert_eq!(code(refused).0, "user-unknown", "{record}");
            }
            assert!(user.is_file() && f.record("1.pending").is_file());
            assert!(other.is_dir() && foreign.is_dir(), "{record}");
        }
        // One that cannot be read at all, such as a directory.
        std::fs::remove_file(f.record("1.pending")).unwrap();
        std::fs::create_dir(f.record("1.pending")).unwrap();
        assert_eq!(code(f.trees.free(&asked)).0, "user-unknown");
        std::fs::remove_dir(f.record("1.pending")).unwrap();
        // Another tree of the place settles its own.
        f.pend(&json!({"key":format!("{KEY}=test"),"user":build()}));
        f.free(LOST);
        assert!(f.record("1.pending").is_file());
    }

    #[test]
    fn a_claim_that_went_without_a_trace_was_not_released() {
        let f = Fixture::new();
        let tree = f.make(LOST);
        std::fs::remove_file(tree.join("user.json")).unwrap();
        let lost = f.root.join("work/salvage/user-demo#12-x/user.json");
        f.pend(&json!({"key":KEY,"kept":lost}));
        let (why, told) = code(f.release(KEY, UNREADABLE));
        assert!(why == "not-held" && !told.contains("released"), "{told}");
        assert!(!f.record("1.json").exists());
    }

    #[test]
    fn a_finished_record_is_never_replaced() {
        let f = Fixture::new();
        let tree = f.make(LOST);
        let first = f.release(KEY, LOST).unwrap();
        f.pend(&json!({"key":KEY,"user":turn(NEXT)}));
        assert_eq!(code(f.release(KEY, LOST)).0, "user-unknown");
        assert_eq!(f.read("1.json"), first);
        assert!(f.record("1.pending").is_file() && tree.is_dir());
    }

    #[test]
    fn a_build_s_claim_on_a_gate_tree_is_released_alone() {
        let f = Fixture::new();
        f.git
            .run(&f.seed, ["checkout", "--quiet", "-b", "topic"])
            .unwrap();
        let head = testing::commit(&f.git, &f.seed, "topic", "here", "topic");
        f.git
            .run(&f.seed, ["push", "--quiet", "origin", "topic"])
            .unwrap();
        f.git.run(&f.seed, ["checkout", "--quiet", "main"]).unwrap();
        let base = testing::commit(&f.git, &f.seed, "base", "there", "base");
        f.git
            .run(&f.seed, ["push", "--quiet", "origin", "main"])
            .unwrap();
        let tree = f.make(LOST);
        let ask = json!({"task":{"repo":"demo","issue":12},"purpose":"gate","user":build(),
            "merge":{"head":head,"base":base}});
        f.trees.take(&ask, true).unwrap();
        let gate = format!("{KEY}=gate");
        assert_eq!(f.release(&gate, ID).unwrap()["user"], build());
        assert_eq!(code(f.release(&gate, ID)).0, "not-held");
        // The task's own tree keeps its user.
        assert!(tree.join("user.json").is_file());
        f.free(LOST);
    }

    #[test]
    fn a_record_with_the_last_number_is_an_error() {
        let f = Fixture::new();
        let tree = f.make(LOST);
        std::fs::create_dir_all(f.record("")).unwrap();
        std::fs::write(f.record(&format!("{}.json", u64::MAX)), "{").unwrap();
        let why = f.release(KEY, LOST).unwrap_err();
        assert!(matches!(why, TreeError::Invalid(_)), "{why}");
        assert!(tree.join("user.json").is_file());
    }

    #[test]
    fn records_beside_a_partial_task_tree_are_not_tree_s() {
        let f = Fixture::new();
        let tree = f.make(LOST);
        f.free(LOST);
        std::fs::remove_file(tree.join(TASK_FILE)).unwrap();
        let task = Place::parse(&f.trees, KEY).unwrap();
        assert!(task.partial_has_source().unwrap());
        std::fs::create_dir(tree.join(RELEASED)).unwrap();
        assert!(task.partial_has_source().is_err());
        f.main();
        f.release(MAIN, ID).unwrap();
        let main = Place::parse(&f.trees, MAIN).unwrap();
        assert!(main.partial_has_source().unwrap());
    }
}
