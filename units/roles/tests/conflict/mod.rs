//! hgl-ai#2991: a conflict sent back to an implementor whose model only edits files.
use super::*;

impl Fixture {
    /// A task whose branch conflicts with main in `both`, and in `gone`, which it deleted.
    /// The checkout is a linked worktree. Returns main.
    pub fn conflicting(&self) -> String {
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
        commit(&[("both", "base\n"), ("gone", "base\n")]);
        clone(&["checkout", "-q", "-B", "main"]);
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

    fn prompt(&self) -> String {
        fs::read_to_string(self.root.join("prompt")).unwrap()
    }
}

pub fn sent_back(base: &str) -> Value {
    let mut j = assign();
    let note = &mut j["notes"][0]["note"];
    note["env"]["kind"] = json!("note.sendback");
    note["body"] = json!({"text":"The branch conflicts with main.","conflict":{"base":base}});
    j
}

#[test]
fn a_model_that_only_edits_files_settles_a_conflict_with_main() {
    let f = Fixture::new();
    let main = f.conflicting();
    let before = f.head();
    f.model("echo settled >both; rm gone");
    let r = f.turn(&sent_back(&main));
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
    let mut again = sent_back(&main);
    again["turn_id"] = "20261219T110000Z-host-a-impl-demo-12-1-2".into();
    f.pushed(&f.turn(&again));
    assert!(f.rev("HEAD^2").is_none());
    assert!(!f.prompt().contains("merged main at"));
}

#[test]
fn markers_left_in_a_file_hold_the_merge_until_a_later_turn_settles_them() {
    let f = Fixture::new();
    let main = f.conflicting();
    let before = f.head();
    f.model("cp both seen; echo new >own");
    let mut j = sent_back(&main);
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
        "\nbase\n=======\nmain\n>>>>>>> ",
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

#[test]
fn a_run_that_never_looked_leaves_no_merge() {
    let f = Fixture::new();
    let main = f.conflicting();
    // `gone` alone is left to settle, and it has no markers.
    let git = |args: &[&str]| f.git.run(&f.src, args).unwrap();
    fs::write(f.src.join("both"), "main\n").unwrap();
    git(&["commit", "-qam", "as main"]);
    git(&["push", "-q", "origin", "q12-fix"]);
    let before = f.head();
    f.model("");
    f.run.answer("cannot-start.json").unwrap();
    let r = f.turn(&sent_back(&main));
    assert_eq!(r["failure"]["ending"]["kind"], "start-failed", "{r}");
    assert_eq!(r["round_end"]["pushed"], true);
    assert_eq!(f.head(), before);
    assert!(git(&["status", "--porcelain"]).is_empty());

    f.run.answer("codex-ok.json").unwrap();
    f.pushed(&f.turn(&sent_back(&main)));
    assert_eq!(f.rev("HEAD^2"), Some(main));
    assert_eq!(f.show("HEAD:gone"), "main\n");
}

#[test]
fn only_a_commit_on_main_is_merged() {
    let f = Fixture::new();
    f.conflicting();
    let before = f.head();
    for base in [&before, &"1".repeat(40)] {
        let r = f.turn(&sent_back(base));
        assert_eq!(r["outcome"], "prep-failed", "{r}");
        let why = r["why"].as_str().unwrap();
        assert!(why.ends_with("is not on main at origin"), "{why}");
    }
    let out = f.command(&sent_back("main")).output().unwrap();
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
    let before = f.head();
    git(&["checkout", "-q", "--detach", "origin/main"]);
    pin("3");
    git(&["push", "-q", "origin", "HEAD:main"]);
    let main = f.head();
    git(&["checkout", "-q", "q12-fix"]);
    f.model("echo note >own");
    let r = f.turn(&sent_back(&main));
    f.pushed(&r);
    assert_eq!(f.rev("HEAD^1"), Some(before));
    assert!(f.rev("HEAD^2").is_none());
    let prompt = f.prompt();
    assert!(prompt.contains("could not merge main"), "{prompt}");
    assert!(
        prompt.contains("both sides moved the submodule dep"),
        "{prompt}"
    );
}
