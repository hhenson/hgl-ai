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
    fn of_user(key: &str, at: &str, user: Value) -> Value {
        json!({"way":"release","key":key,"at":at,"reason":"x",
            "released_at":"20261219T110000Z","user":user})
    }
    fn of_file(kept: &Path) -> Value {
        json!({"way":"release","key":KEY,"at":UNREADABLE,"reason":"x",
            "released_at":"20261219T110000Z","kept":kept})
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
            self.root.join("work/.tasks/demo-12/released").join(name)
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
        // Nobody has it: the answer names the last release, whichever was asked for.
        let (why, told) = code(f.release(KEY, LOST));
        assert_eq!(why, "not-held");
        let when = second["released_at"].as_str().unwrap();
        assert!(told.contains(NEXT) && told.contains(when), "{told}");
        assert!(!told.contains(LOST), "{told}");
        assert_eq!((f.read("1.json"), f.read("2.json")), (done, second));
        // The records hold no removal.
        std::fs::remove_file(tree.join("src/draft")).unwrap();
        f.trees.remove_place(KEY, false).unwrap();
    }

    /// A reader has the key of the task's tree, and a claim of its own (hgl-ai#8146).
    #[test]
    fn a_readers_claim_is_released_without_the_writers() {
        let f = Fixture::new();
        let tree = f.make(LOST);
        let head = f.git.run(&f.seed, ["rev-parse", "main"]).unwrap();
        let mut user = turn(NEXT);
        user["seat"]["role"] = json!("review");
        let ask = json!({"task":{"repo":"demo","issue":12},"user":user,"at":head.trim()});
        let read = || {
            let made = f.trees.take(&ask, false).unwrap();
            PathBuf::from(made["dir"].as_str().unwrap())
        };
        let own = read();
        let done = f.release(KEY, NEXT).unwrap();
        assert_eq!((&done["user"], &done["key"]), (&user, &json!(KEY)));
        assert_eq!(done["reader"], "demo-12-read-review");
        assert!(!own.join("user.json").exists() && tree.join("user.json").is_file());
        // After a lost answer it tells of the reader's release, and not of the writer.
        let (why, told) = code(f.release(KEY, NEXT));
        assert_eq!(why, "not-held");
        let when = done["released_at"].as_str().unwrap();
        assert!(told.contains(NEXT) && told.contains(when), "{told}");
        assert!(!told.contains(LOST), "{told}");

        // A stop left the record of the next one pending. Only the reader's tree settles it.
        assert_eq!(read(), own);
        let mut record = of_user(KEY, NEXT, user.clone());
        record["reader"] = json!("demo-12-read-review");
        std::fs::write(f.record("2.pending"), record.to_string()).unwrap();
        f.free(LOST);
        assert!(f.record("2.pending").exists());
        assert!(f.trees.remove_place(KEY, false).is_err());
        assert!(!f.record("2.pending").exists() && own.join("user.json").is_file());

        // One that ended the claim before it stopped is finished by the retry.
        std::fs::write(f.record("2.pending"), record.to_string()).unwrap();
        std::fs::remove_file(own.join("user.json")).unwrap();
        let (why, told) = code(f.release(KEY, NEXT));
        assert!(why == "not-held" && told.contains(NEXT), "{told}");
        assert!(!f.record("2.pending").exists());
        assert_eq!(f.read("2.json"), record);
        assert_eq!(read(), own);

        // A later turn of the reviewer was released too: a retry tells of its own, and of the last.
        const LATER: &str = "20261219T123000Z-later";
        let first = f.release(KEY, NEXT).unwrap();
        let mut ask = ask.clone();
        ask["user"]["turn"] = json!(LATER);
        f.trees.take(&ask, false).unwrap();
        assert_eq!(code(f.release(KEY, NEXT)).0, "in-use");
        f.release(KEY, LATER).unwrap();
        let (why, told) = code(f.release(KEY, NEXT));
        assert_eq!(why, "not-held");
        let when = first["released_at"].as_str().unwrap();
        assert!(told.contains(NEXT) && told.contains(when), "{told}");
        assert!(told.find(NEXT) < told.find(LATER), "{told}");
        let (_, told) = code(f.release(KEY, LATER));
        assert!(told.contains(LATER) && !told.contains(NEXT), "{told}");

        assert_eq!(read(), own);
        std::fs::write(own.join("user.json"), "{").unwrap();
        let done = f.release(KEY, UNREADABLE).unwrap();
        assert_eq!(done["reader"], "demo-12-read-review");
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
        let stopped = of_user(KEY, LOST, turn(LOST));
        f.pend(&stopped);
        f.free(LOST);
        assert!(!f.record("1.pending").exists());
        let (why, told) = code(f.release(KEY, LOST));
        assert!(why == "not-held" && !told.contains("released"), "{told}");

        // The same of a claim that cannot be read, whose new directory is still empty.
        std::fs::write(tree.join("user.json"), "{").unwrap();
        let empty = f.root.join("work/salvage/user-demo-12-x");
        std::fs::create_dir_all(&empty).unwrap();
        f.pend(&of_file(&empty.join("user.json")));
        let done = f.release(KEY, UNREADABLE).unwrap();
        assert!(!empty.exists());
        assert_eq!(f.read("1.json"), done);
    }

    #[test]
    fn a_release_that_stopped_after_its_end_is_told() {
        let f = Fixture::new();
        let tree = f.make(LOST);
        let stopped = of_user(KEY, LOST, turn(LOST));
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
        let foreign = salvage.join("user-demo-13-x");
        std::fs::create_dir_all(&foreign).unwrap();
        let earlier = salvage.join("user-demo-12-y");
        std::fs::create_dir(&earlier).unwrap();
        std::fs::write(earlier.join("user.json"), "{").unwrap();
        let without = |name: &str| {
            let mut record = of_user(KEY, LOST, turn(LOST));
            record.as_object_mut().unwrap().remove(name);
            record
        };
        let asked = json!({"key":KEY,"user":turn(LOST)});
        for record in [
            Value::Null,
            json!({"key":KEY,"user":turn(LOST)}),
            without("key"),
            without("way"),
            without("reason"),
            without("released_at"),
            without("user"),
            // Its own words differ, or another user has the tree.
            of_user(KEY, LOST, turn(NEXT)),
            of_user(KEY, NEXT, turn(NEXT)),
            of_user(KEY, LOST, json!({"kind":"turn"})),
            of_user("host-a=demo=13", LOST, turn(LOST)),
            of_user("host-a=demo", LOST, turn(LOST)),
            of_file(&other.join("user.json")),
            of_file(&foreign.join("user.json")),
            of_file(&salvage.join("user-demo-12-x/../../../other/user.json")),
            // One that an earlier release kept.
            of_file(&earlier.join("user.json")),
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
        f.pend(&of_user(&format!("{KEY}=test"), ID, build()));
        f.free(LOST);
        assert!(f.record("1.pending").is_file());
    }

    #[test]
    fn a_claim_that_went_without_a_trace_was_not_released() {
        let f = Fixture::new();
        let tree = f.make(LOST);
        std::fs::remove_file(tree.join("user.json")).unwrap();
        let lost = f.root.join("work/salvage/user-demo-12-x/user.json");
        f.pend(&of_file(&lost));
        let (why, told) = code(f.release(KEY, UNREADABLE));
        assert!(why == "not-held" && !told.contains("released"), "{told}");
        assert!(!f.record("1.json").exists());
    }

    #[test]
    fn a_finished_record_is_never_replaced() {
        let f = Fixture::new();
        let tree = f.make(LOST);
        let first = f.release(KEY, LOST).unwrap();
        f.pend(&of_user(KEY, NEXT, turn(NEXT)));
        assert_eq!(code(f.release(KEY, LOST)).0, "user-unknown");
        assert_eq!(f.read("1.json"), first);
        assert!(f.record("1.pending").is_file() && tree.is_dir());

        // Nor is the pending one dropped where its user still has the tree.
        std::fs::remove_file(f.record("1.pending")).unwrap();
        f.make(LOST);
        f.pend(&of_user(KEY, LOST, turn(LOST)));
        let freed = f.trees.free(&json!({"key":KEY,"user":turn(LOST)}));
        assert_eq!(code(freed).0, "user-unknown");
        assert!(f.record("1.pending").is_file() && tree.join("user.json").is_file());
    }

    #[test]
    fn a_salvage_directory_that_is_a_link_is_not_followed() {
        let f = Fixture::new();
        let user = f.make(LOST).join("user.json");
        let outside = f.root.join("outside");
        let empty = outside.join("user-demo-12-x");
        std::fs::create_dir_all(&empty).unwrap();
        let salvage = f.root.join("work/salvage");
        assert!(!salvage.exists());
        std::os::unix::fs::symlink(&outside, &salvage).unwrap();
        f.pend(&of_file(&salvage.join("user-demo-12-x/user.json")));
        let freed = f.trees.free(&json!({"key":KEY,"user":turn(LOST)}));
        assert_eq!(code(freed).0, "user-unknown");
        assert!(empty.is_dir() && user.is_file());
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
        // The gate gets the build output with the builder's record of it.
        let seeded = [("build/out", "warm"), ("tmp/build-generation", "roots")];
        for (name, text) in seeded {
            std::fs::write(tree.join(name), text).unwrap();
        }
        let ask = json!({"task":{"repo":"demo","issue":12},"purpose":"gate","user":build(),
            "merge":{"head":head,"base":base}});
        let made = f.trees.take(&ask, true).unwrap();
        let copy = Path::new(made["dir"].as_str().unwrap());
        for (name, text) in seeded {
            assert_eq!(std::fs::read_to_string(copy.join(name)).unwrap(), text);
        }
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
