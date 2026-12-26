//! hgl-ai#2991: a conflict sent back to an implementor whose model only edits files.
use super::*;

impl Fixture {
    /// A task whose branch conflicts with main in `both`, and in `gone`, which it deleted.
    /// The checkout is a linked worktree. Returns main.
    pub fn conflicting(&self) -> String {
        self.conflicting_with(&[])
    }

    /// The same with more files that the branch deleted and main changed.
    fn conflicting_with(&self, more: &[String]) -> String {
        let shared = self.root.join("clone");
        fs::rename(&self.src, &shared).unwrap();
        let clone = |args: &[&str]| self.git.run(&shared, args).unwrap();
        let commit = |files: &[(&str, &str)]| {
            for (name, text) in files {
                fs::write(shared.join(name), text).unwrap();
            }
            clone(&["add", "--all"]);
            clone(&["commit", "-qm", "change"]);
        };
        let put = |text: &str| {
            for name in more {
                let path = shared.join(name);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, text).unwrap();
            }
        };
        put("base\n");
        commit(&[("both", "base\n"), ("gone", "base\n")]);
        clone(&["checkout", "-q", "-B", "main"]);
        put("main\n");
        // Main's own content is not for the author's checks to refuse.
        commit(&[
            ("both", "main\n"),
            ("gone", "main\n"),
            ("other", "see /home/someone\n"),
            ("run.log", "main\n"),
        ]);
        clone(&["push", "-q", "origin", "main"]);
        clone(&["checkout", "-q", "q12-fix"]);
        fs::remove_file(shared.join("gone")).unwrap();
        for name in more {
            fs::remove_file(shared.join(name)).unwrap();
        }
        commit(&[("both", "task\n")]);
        clone(&["push", "-q", "origin", "q12-fix"]);
        clone(&["checkout", "-q", "--detach"]);
        let src = self.src.to_str().unwrap();
        clone(&["worktree", "add", "-q", src, "q12-fix"]);
        clone(&["rev-parse", "main"]).trim().into()
    }

    /// The model's part: `edit` in the checkout, and no other change.
    pub fn model(&self, edit: &str) {
        script(
            &self.root.join("bin/seat-claude"),
            &format!(
                "if [ \"$1\" = where ]; then exec location/program \"$@\"; fi\ncat >prompt\n(cd \"$9\"; {edit})\nexec run/program \"$@\""
            ),
        );
    }

    fn show(&self, what: &str) -> String {
        self.git.run(&self.src, ["show", what]).unwrap()
    }

    pub fn rev(&self, rev: &str) -> Option<String> {
        let args = ["rev-parse", "--verify", "--quiet", rev];
        let out = self.git.run(&self.src, args).ok()?;
        Some(out.trim().to_owned())
    }

    /// The coordinator's note that the branch, as it is now, conflicts with main.
    pub fn sent_back(&self, base: &str) -> Value {
        let mut j = assign();
        let note = &mut j["notes"][0]["note"];
        note["env"]["kind"] = json!("note.sendback");
        note["env"]["about"]["pr"] = json!(40);
        note["env"]["about"]["head"] = json!(self.head());
        note["body"] = json!({"text":"The branch conflicts with main.","conflict":{"base":base}});
        j
    }

    /// `gone` alone is left to settle, and it has no markers. Returns the branch's head.
    fn only_gone(&self) -> String {
        let git = |args: &[&str]| self.git.run(&self.src, args).unwrap();
        fs::write(self.src.join("both"), "main\n").unwrap();
        git(&["commit", "-qam", "as main"]);
        git(&["push", "-q", "origin", "q12-fix"]);
        self.head()
    }

    fn prompt(&self) -> String {
        fs::read_to_string(self.root.join("prompt")).unwrap()
    }
}

#[test]
fn a_model_that_only_edits_files_settles_a_conflict_with_main() {
    let f = Fixture::new();
    let main = f.conflicting();
    let before = f.head();
    f.model("echo settled >both; rm gone");
    let note = f.sent_back(&main);
    let r = f.turn(&note);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_eq!(
        (f.rev("HEAD^1"), f.rev("HEAD^2")),
        (Some(before), Some(main.clone()))
    );
    assert_eq!(f.show("HEAD:both"), "settled\n");
    assert_eq!(f.show("HEAD:other"), "see /home/someone\n");
    assert!(f.rev("HEAD:gone").is_none());
    let prompt = f.prompt();
    for part in [
        "Git is not available in this turn.",
        &format!("merged main at {main}"),
        "- both: both sides changed it\n",
        "- gone: deleted or renamed on this branch, changed on main, no markers\n",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }

    // The same note again finds that commit in the branch.
    f.model("echo more >>both");
    let mut again = note;
    again["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
    f.pushed(&f.turn(&again));
    assert!(f.rev("HEAD^2").is_none());
    assert!(!f.prompt().contains("merged main at"));
}

/// hgl-ai#4880: the model has no Git to tell apart two names that are cut.
#[test]
fn long_names_of_conflicted_files_are_told_whole() {
    let f = Fixture::new();
    let long = "long/".repeat(50);
    let more = ["a", "b"].map(|end| format!("{long}{end}"));
    let main = f.conflicting_with(&more);
    f.model("echo settled >both; rm -r gone long");
    let r = f.turn(&f.sent_back(&main));
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    let prompt = f.prompt();
    for name in &more {
        let line =
            format!("- {name}: deleted or renamed on this branch, changed on main, no markers\n");
        assert!(prompt.contains(&line), "{line}: {prompt}");
    }
}

#[test]
fn markers_left_in_a_file_hold_the_merge_until_a_later_turn_settles_them() {
    let f = Fixture::new();
    let main = f.conflicting();
    let before = f.head();
    f.model("cp both seen; echo new >own");
    let mut j = f.sent_back(&main);
    let r = f.turn(&j);
    assert_eq!(r["round_end"]["pushed"], false, "{r}");
    assert_eq!(r["round_end"]["head"], before);
    let refusal = r["round_end"]["refusal"].as_str().unwrap();
    assert!(refusal.contains("unresolved conflict: both:"), "{refusal}");
    assert_eq!(f.rev("origin/q12-fix"), Some(before.clone()));
    // The markers hold the common base too: the model has no `git diff`.
    let seen = fs::read_to_string(f.src.join("seen")).unwrap();
    for part in [
        "<<<<<<< ",
        "\ntask\n||||||| ",
        &format!("\nbase\n======= {main}\nmain\n>>>>>>> "),
    ] {
        assert!(seen.contains(part), "{seen}");
    }

    f.model("rm seen; echo settled >both");
    j["owed"] = json!({"turn":"evt-first","refusal":refusal});
    j["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
    j["notes"][0]["note"] = assign()["notes"][0]["note"].clone();
    let r = f.turn(&j);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_eq!(f.rev("HEAD^2"), Some(main));
    assert_eq!(f.show("HEAD:both"), "settled\n");
    assert!(f.prompt().contains("- both: both sides changed it\n"));
    // The checkpoint of the first writer holds its own file and nothing of main.
    assert_eq!(f.rev("HEAD^1^"), Some(before));
    assert_eq!(f.show("HEAD^1:own"), "new\n");
    assert!(f.rev("HEAD^1:other").is_none() && f.rev("HEAD^1:gone").is_none());
}

/// hgl-ai#4572: the worker has no Git, so the role brings back what it spoiled.
#[test]
fn a_spoiled_merge_is_offered_afresh_as_a_file_or_whole() {
    let f = Fixture::new();
    let main = f.conflicting();
    let before = f.head();
    let said = |file: &str| fs::read_to_string(f.root.join(file)).unwrap();
    let whole = |file: &str| {
        let text = said(file);
        for part in [
            "<<<<<<< ",
            "\ntask\n||||||| ",
            &format!("\nbase\n======= {main}\nmain\n>>>>>>> "),
        ] {
            assert!(text.contains(part), "{file}: {part}: {text}");
        }
    };
    let held = |r: &Value| {
        let why = r["round_end"]["refusal"].as_str().unwrap_or_default();
        assert!(why.contains("unresolved conflict: both:"), "{r}");
        why.to_owned()
    };
    let later = |n: u32, refusal: &str| {
        let mut j = assign();
        j["owed"] = json!({"turn":format!("evt-{n}"),"refusal":refusal});
        j["turn_id"] = json!(format!("20261219T1{n}0000Z-host-a-impl-demo-12-1-{n}"));
        j
    };

    // One turn empties the file and asks for it: the next one finds it whole.
    f.model(": >both; test ! -s both; hgl-ai roles merge-again --file both >../../../first");
    let why = held(&f.turn(&f.sent_back(&main)));

    // That one loses it, and a marker holds the merge.
    f.model("cp both ../../../next; echo '<<<<<<< lost' >both");
    let why = held(&f.turn(&later(2, &why)));
    whole("next");

    // A later one gets the file back too, and nothing else is touched.
    f.model(
        "if hgl-ai roles merge-again --file nothing >../../../none 2>&1; then exit 1; fi; \
         rm both gone; mkdir both; echo mine >both/new; \
         if hgl-ai roles merge-again --file both >../../../way 2>&1; then exit 1; fi; \
         mv both/new ../../../new; rmdir both; \
         hgl-ai roles merge-again --file both >../../../one; \
         test ! -e gone; cp both ../../../file",
    );
    let why = held(&f.turn(&later(3, &why)));
    whole("file");
    assert_eq!(said("new"), "mine\n");
    assert!(
        said("way").contains("both is in the way"),
        "{}",
        said("way")
    );
    assert!(said("none").contains("the merge left no file nothing"));
    let one = said("one");
    assert!(one.contains("- both: both sides changed it\n"), "{one}");
    assert!(f.prompt().contains("hgl-ai roles merge-again --file FILE"));

    // Then the whole merge begins again, without what was done to it.
    f.model(
        ": >both; echo mine >other; echo new >own; hgl-ai roles merge-again >../../../all; \
         test ! -e own; cp gone other ../../..",
    );
    let why = held(&f.turn(&later(4, &why)));
    assert_eq!(said("gone"), "main\n");
    assert_eq!(said("other"), f.show(&format!("{main}:other")));
    assert!(said("all").contains("The merge began again."));

    // The turn after it finds the file whole, and settles the same merge.
    f.model("cp both ../../../found; echo settled >both");
    let r = f.turn(&later(5, &why));
    whole("found");
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_eq!(
        (f.rev("HEAD^1"), f.rev("HEAD^2")),
        (Some(before), Some(main))
    );
    assert_eq!(f.show("HEAD:both"), "settled\n");
    assert!(f.rev("HEAD:own").is_none());

    // No merge waits any more.
    f.model("if hgl-ai roles merge-again >../../../none 2>&1; then exit 1; fi");
    let mut j = assign();
    j["turn_id"] = json!("20261219T160000Z-host-a-impl-demo-12-1-6");
    f.pushed(&f.turn(&j));
    assert!(said("none").contains("no merge of the role waits"));
}

#[test]
fn a_run_that_never_looked_leaves_no_merge() {
    let f = Fixture::new();
    let main = f.conflicting();
    let git = |args: &[&str]| f.git.run(&f.src, args).unwrap();
    let before = f.only_gone();
    f.model("");
    f.run.answer("cannot-start.json").unwrap();
    let r = f.turn(&f.sent_back(&main));
    assert_eq!(r["failure"]["ending"]["kind"], "start-failed", "{r}");
    assert_eq!(r["round_end"]["pushed"], true);
    assert_eq!(f.head(), before);
    assert!(git(&["status", "--porcelain"]).is_empty());

    f.run.answer("codex-ok.json").unwrap();
    f.pushed(&f.turn(&f.sent_back(&main)));
    assert_eq!(f.rev("HEAD^2"), Some(main));
    assert_eq!(f.show("HEAD:gone"), "main\n");
}

/// hgl-ai#4879: Git's own choice for `gone` is a resolution only once a run left it so.
#[test]
fn a_role_killed_with_an_untouched_merge_commits_it_only_after_a_run_that_ended_well() {
    for ran in [false, true] {
        let f = Fixture::new();
        let main = f.conflicting();
        f.only_gone();
        if ran {
            f.model("");
            f.git_at("commit-tree", 1, "kill -9 $PPID");
        } else {
            // The role asks the adaptor where the seat is, and dies before the launch.
            // Somebody's own change is no resolution.
            let own = format!("echo own >'{}'\nkill -9 $PPID", f.src.join("own").display());
            script(&f.root.join("bin/seat-claude"), &own);
        }
        let output = f.command(&f.sent_back(&main)).output().unwrap();
        assert!(!output.status.success(), "{output:?}");
        assert_eq!(f.run.runs().len(), usize::from(ran));
        assert_eq!(f.rev("MERGE_HEAD"), Some(main.clone()));
        if ran {
            fs::remove_file(f.root.join("bin/git")).unwrap();
        }

        f.model("");
        let mut next = main_moved::said();
        next["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
        next["owed"] = json!({"turn":"evt-killed"});
        let r = f.turn(&next);
        assert_eq!(r["outcome"], "clean", "{r}");
        f.pushed(&r);
        assert_eq!(r["owed_end"]["head"], json!(f.head()), "{r}");
        if ran {
            assert_eq!(f.rev("HEAD^2"), Some(main));
            assert_eq!(f.show("HEAD:gone"), "main\n");
        } else {
            assert_eq!(
                (f.rev("HEAD^2"), f.show("HEAD:own")),
                (None, "own\n".into())
            );
            assert!(!f.src.join("gone").exists());
        }
    }
}

/// hgl-ai#4879: an unrelated edit after the prompt is shown does not accept an untouched
/// markerless conflict when the run fails or is killed, while settling it keeps the merge.
#[test]
fn an_unrelated_edit_after_launch_does_not_keep_an_unaccepted_merge() {
    for mode in ["failed", "killed", "settled"] {
        let f = Fixture::new();
        let main = f.conflicting();
        f.only_gone();
        match mode {
            "failed" => {
                script(
                    &f.root.join("bin/seat-claude"),
                    "if [ \"$1\" = where ]; then exec location/program \"$@\"; fi\n\
                     cat >prompt\n\
                     echo own >\"$9/own\"\n\
                     echo '{\"line\":\"result\",\"result_ok\":false,\"ended\":{\"kind\":\"exited\",\"status\":1}}'\n\
                     exit 1",
                );
                let r = f.turn(&f.sent_back(&main));
                assert_eq!(r["outcome"], "failed", "{r}");
                f.pushed(&r);
                assert_eq!(
                    (f.rev("HEAD^2"), f.show("HEAD:own")),
                    (None, "own\n".into())
                );
                assert!(f.rev("MERGE_HEAD").is_none() && !f.src.join("gone").exists());
            }
            "killed" => {
                f.fifo("started");
                f.fifo("hold");
                script(
                    &f.root.join("bin/seat-claude"),
                    &format!(
                        "if [ \"$1\" = where ]; then exec location/program \"$@\"; fi\n\
                         cat >prompt\n\
                         echo own >\"$9/own\"\n\
                         echo ready >'{root}/started'\n\
                         exec cat '{root}/hold'",
                        root = f.root.display()
                    ),
                );
                let mut child = f
                    .command(&f.sent_back(&main))
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                let mut started = BufReader::new(fs::File::open(f.root.join("started")).unwrap());
                let mut line = String::new();
                started.read_line(&mut line).unwrap();
                assert_eq!(line, "ready\n");
                child.kill().unwrap();
                let status = child.wait().unwrap();
                assert!(!status.success());
                fs::write(f.root.join("hold"), "").unwrap();
                assert_eq!(f.rev("MERGE_HEAD"), Some(main.clone()));

                f.model("");
                let mut next = main_moved::said();
                next["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
                next["owed"] = json!({"turn":"evt-killed"});
                let r = f.turn(&next);
                assert_eq!(r["outcome"], "clean", "{r}");
                f.pushed(&r);
                assert_eq!(r["owed_end"]["head"], json!(f.head()), "{r}");
                assert_eq!(
                    (f.rev("HEAD^2"), f.show("HEAD:own")),
                    (None, "own\n".into())
                );
                assert!(f.rev("MERGE_HEAD").is_none() && !f.src.join("gone").exists());
            }
            _ => {
                // Deleting `gone` matches HEAD's absence, yet settles the merge path and keeps
                // the merge.
                script(
                    &f.root.join("bin/seat-claude"),
                    "if [ \"$1\" = where ]; then exec location/program \"$@\"; fi\n\
                     cat >prompt\n\
                     rm \"$9/gone\"\n\
                     echo '{\"line\":\"result\",\"result_ok\":false,\"ended\":{\"kind\":\"exited\",\"status\":1}}'\n\
                     exit 1",
                );
                let r = f.turn(&f.sent_back(&main));
                assert_eq!(r["outcome"], "failed", "{r}");
                f.pushed(&r);
                assert_eq!(f.rev("HEAD^2"), Some(main));
                assert!(f.rev("HEAD:gone").is_none() && f.rev("MERGE_HEAD").is_none());
            }
        }
    }
}

/// hgl-ai#4879: a start that failed, in cap or in the adaptor, shows nobody the merge,
/// whatever else changed or ended the run.
#[test]
fn a_run_that_never_started_was_not_shown_the_merge() {
    for (cap, ending) in [
        (None, "start-failed"),
        (Some("not-found"), "start-failed"),
        (Some("time"), "limit"),
    ] {
        let f = Fixture::new();
        let main = f.conflicting();
        f.only_gone();
        if let Some(cap) = cap {
            let own = f.src.join("own");
            let own = own.display();
            script(
                &f.root.join("bin/seat-claude"),
                &format!("echo own >'{own}'\nexec location/program \"$@\""),
            );
            if cap == "time" {
                let limit = r#"s/"time_limit":false/"time_limit":true/"#;
                fs::write(f.root.join("not-started"), format!("{limit}\n")).unwrap();
            } else {
                f.cap.answer("not-found.json").unwrap();
            }
        } else {
            f.model("echo own >own");
            f.run.answer("cannot-start.json").unwrap();
        }
        let r = f.turn(&f.sent_back(&main));
        assert_eq!(r["failure"]["ending"]["kind"], ending, "{r}");
        f.pushed(&r);
        assert_eq!(f.rev("HEAD^2"), None);
        assert_eq!(f.show("HEAD:own"), "own\n");
        assert_eq!(f.rev("MERGE_HEAD"), None);
        assert!(!f.src.join("gone").exists());
    }
}

/// hgl-ai#4879: a start that is denied beside signs of a run can have shown the merge. What
/// was settled is committed, and stands in the way of no later turn.
#[test]
fn a_denied_start_that_something_contradicts_keeps_the_settled_merge() {
    let spent = r#"echo '{"line":"result","result_ok":false,"input_tokens":8,"ended":{"kind":"spawn-failed","why":"waiting failed"}}'"#;
    let mut other: Value = serde_json::from_str(&cap_without_start(1, false)).unwrap();
    other["command_status"] = json!(2);
    let mut ran = other.clone();
    ran["started"] = json!(true);
    let unspent = spent.replace(":8", ":0");
    for (says, cap, ending) in [
        (spent, Some(cap_without_start(1, false)), "crashed"),
        (spent, None, "start-failed"),
        (":", Some(other.to_string()), "crashed"),
        (unspent.as_str(), Some(ran.to_string()), "crashed"),
    ] {
        let f = Fixture::new();
        let main = f.conflicting();
        script(
            &f.root.join("bin/seat-claude"),
            &format!(
                "if [ \"$1\" = where ]; then exec location/program \"$@\"; fi\ncat >prompt\necho settled >\"$9/both\"\n{says}\nexit 1"
            ),
        );
        if let Some(cap) = cap {
            fs::write(f.root.join("cap-reply"), cap).unwrap();
        }
        let r = f.turn(&f.sent_back(&main));
        assert_eq!(r["failure"]["ending"]["kind"], ending, "{r}");
        f.pushed(&r);
        assert_eq!(f.rev("HEAD^2"), Some(main));
        assert_eq!(f.show("HEAD:both"), "settled\n");
        assert_eq!(f.rev("MERGE_HEAD"), None);
    }
}

/// hgl-ai#4879: the branch moved between the refusal and the note's turn.
#[test]
fn a_late_conflict_of_another_head_is_not_merged() {
    let f = Fixture::new();
    let main = f.conflicting();
    let late = f.sent_back(&main);
    let of = f.head();
    let now = f.only_gone();
    f.model("echo note >own");
    let r = f.turn(&late);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_eq!(f.rev("HEAD^1"), Some(now.clone()));
    assert!(f.rev("HEAD^2").is_none());
    let prompt = f.prompt();
    let why = format!("is of head {of}, and the branch is at {now}");
    assert!(prompt.contains(&why), "{prompt}");
}

#[test]
fn only_a_commit_on_main_is_merged() {
    let f = Fixture::new();
    f.conflicting();
    let before = f.head();
    for base in [&before, &"1".repeat(40)] {
        let r = f.turn(&f.sent_back(base));
        assert_eq!(r["outcome"], "prep-failed", "{r}");
        let why = r["why"].as_str().unwrap();
        assert!(why.ends_with("is not on main at origin"), "{why}");
    }
    let out = f.command(&f.sent_back("main")).output().unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(f.run.runs().is_empty());
    assert_eq!(f.head(), before);
}

#[test]
fn a_conflict_that_no_edit_settles_is_not_merged_and_the_prompt_says_why() {
    let f = Fixture::new();
    f.conflicting();
    let git = |args: &[&str]| f.git.run(&f.src, args).unwrap();
    let pin = |to: &str| {
        let info = format!("160000,{},dep", to.repeat(40));
        git(&["update-index", "--add", "--cacheinfo", &info]);
        git(&["commit", "-qm", "pin"]);
    };
    pin("2");
    git(&["push", "-q", "origin", "q12-fix"]);
    git(&["checkout", "-q", "--detach", "origin/main"]);
    pin("3");
    git(&["push", "-q", "origin", "HEAD:main"]);
    let main = f.head();
    git(&["checkout", "-q", "q12-fix"]);
    // Sent back, and met by a turn that takes main of itself.
    let mut own = main_moved::findings();
    own["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
    for (req, said) in [
        (f.sent_back(&main), "could not merge main"),
        (own, "goes on without the newest main"),
    ] {
        let before = f.head();
        f.model("echo note >>own");
        let r = f.turn(&req);
        f.pushed(&r);
        assert_eq!(f.rev("HEAD^1"), Some(before));
        assert!(f.rev("HEAD^2").is_none());
        let prompt = f.prompt();
        assert!(prompt.contains(said), "{prompt}");
        assert!(
            prompt.contains("both sides moved the submodule dep"),
            "{prompt}"
        );
    }
}
