//! hgl-ai#3793: the role brings the task's branch up to date with main.
use super::*;

const READY: &str =
    "hgl-ai note send --kind ready --headline Sooner. --body done --json >../../../ack";
/// Shell for the agent: main moves while the model works. A run gets no `GIT_CONFIG_GLOBAL`,
/// so this git is given the fixture's: the host user's can have no identity or be unreadable.
const MOVES: &str = "cd ../../../other; echo 2 >theirs; \
     export GIT_CONFIG_GLOBAL=\"$PWD/../gitconfig\" GIT_CONFIG_NOSYSTEM=1; \
     git commit -qam again; git push -q origin HEAD:main; cd \"$OLDPWD\"";
const LATER: &str = "20261219T110000Z-host-a-impl-demo-12-1-2";

impl Fixture {
    /// Main and the branch with these files in common, and the branch pushed. The task
    /// starts there.
    pub fn shared(&self, files: &[(&str, &str)]) {
        self.commit_files(files);
        fs::write(self.root.join("task-main"), self.head()).unwrap();
        self.at(&["push", "-q", "origin", "HEAD:main", "q12-fix"]);
    }
    fn commit_files(&self, files: &[(&str, &str)]) {
        for (name, text) in files {
            let path = self.src.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        self.at(&["add", "--all"]);
        self.at(&["commit", "-qm", "change"]);
    }
    pub fn at(&self, args: &[&str]) -> String {
        self.git.run(&self.src, args).unwrap()
    }
    /// Another author's change on origin's main, which the checkout's clone has not seen.
    /// Returns main.
    pub fn land(&self, files: &[(&str, &str)]) -> String {
        let other = self.root.join("other");
        if !other.exists() {
            let clone = ["clone", "-q", "forge.git", "other"];
            self.git.run(&self.root, clone).unwrap();
        }
        let git = |args: &[&str]| self.git.run(&other, args).unwrap();
        for (name, text) in files {
            let path = other.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        git(&["add", "--all", "--force"]);
        git(&["commit", "-qm", "landed"]);
        git(&["push", "-q", "origin", "HEAD:main"]);
        git(&["rev-parse", "HEAD"]).trim().into()
    }
    fn merges(&self) -> usize {
        self.at(&["rev-list", "--merges", "HEAD"]).lines().count()
    }
    fn told(&self) -> String {
        fs::read_to_string(self.root.join("prompt")).unwrap()
    }
    pub fn settings(&self, text: &str) {
        let dir = self.root.join("config/hgl-ai");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("host.toml"), text).unwrap();
    }
    /// The turn's result, with `settings` as the host file.
    pub fn set_turn(&self, req: &Value) -> Value {
        let file = self.root.join("config/hgl-ai/host.toml");
        let mut cmd = self.command(req);
        let output = cmd.env("HGL_AI_HOST_FILE", file).output().unwrap();
        self.checked(req, &["--request", "request", "--json"], output)
    }
    /// `git` that does `instead`, in shell, at the `nth` command with the word `at`.
    pub fn git_at(&self, at: &str, nth: usize, instead: &str) {
        let real = std::env::split_paths(&std::env::var_os("PATH").unwrap())
            .map(|dir| dir.join("git"))
            .find(|git| git.is_file())
            .unwrap();
        let real = real.display();
        let root = self.root.display();
        script(
            &self.root.join("bin/git"),
            &format!(
                r#"hit=
for a in "$@"; do if [ "$a" = {at} ]; then hit=1; fi; done
real='{real}'
[ -n "$hit" ] || exec "$real" "$@"
echo hit >>"{root}/hits"
[ "$(wc -l <"{root}/hits")" -eq {nth} ] || exec "$real" "$@"
{instead}"#
            ),
        );
    }
}

/// The role dies once the command is done, or before it is.
const DONE: &str = r#""$real" "$@" >/dev/null 2>&1 || :; kill -9 $PPID"#;
const NOT_DONE: &str = "kill -9 $PPID";
/// The word of the one command that moves the task's branch to a journaled commit.
const MOVE: &str = "--create-reflog";

pub fn said() -> Value {
    let mut j = assign();
    let note = &mut j["notes"][0]["note"];
    note["env"]["kind"] = json!("note.said");
    note["body"] = json!({"text":"A word."});
    j
}

#[test]
fn a_turn_starts_with_the_main_that_moved_and_hears_what_both_sides_changed() {
    let f = Fixture::new();
    f.shared(&[("both", "1\n2\n3\n4\n5\n"), ("theirs", "old\n")]);
    f.commit_files(&[("both", "one\n2\n3\n4\n5\n"), ("ours", "ours\n")]);
    f.at(&["push", "-q", "origin", "q12-fix"]);
    let before = f.head();
    let main = f.land(&[("both", "1\n2\n3\n4\nfive\n"), ("theirs", "new\n")]);
    f.model("cat both theirs >seen");
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_eq!(
        (f.rev("HEAD^1"), f.rev("HEAD^2")),
        (Some(before), Some(main.clone()))
    );
    let seen = fs::read_to_string(f.src.join("seen")).unwrap();
    assert_eq!(seen, "one\n2\n3\n4\nfive\nnew\n");
    let told = f.told();
    assert!(told.contains(&format!("merged main at {main}")), "{told}");
    assert!(told.contains("still work together:\n- both\n"), "{told}");
    assert!(
        !told.contains("- theirs") && !told.contains("- ours"),
        "{told}"
    );

    // Main has not moved since: no other merge, and no commit without a change.
    let head = f.head();
    f.model("");
    let mut again = assign();
    again["turn_id"] = LATER.into();
    f.pushed(&f.turn(&again));
    assert_eq!(f.head(), head);
    assert!(!f.told().contains("newest main") && !f.told().contains("merged main"));
}

#[test]
fn a_send_back_and_a_failed_ready_build_take_main_and_no_other_turn_does() {
    let f = Fixture::new();
    f.shared(&[("theirs", "0\n")]);
    f.model("");
    let back = findings();
    let mut failed = f.ready_pass(
        &json!({"role":{"turn":LATER,"head":f.head()}}),
        &json!("20261219-100000-abc123"),
    );
    failed["notes"][0]["note"]["body"]["status"] = json!("fail");
    let mut news = failed.clone();
    news["notes"][0].as_object_mut().unwrap().remove("matched");
    for (n, (req, takes)) in [(back, true), (failed, true), (said(), false), (news, false)]
        .into_iter()
        .enumerate()
    {
        let main = f.land(&[("theirs", &format!("{}\n", n + 1))]);
        let before = f.head();
        let r = f.turn(&req);
        assert_eq!(r["outcome"], "clean", "{r}");
        f.pushed(&r);
        assert_eq!(f.head() != before, takes, "{n}");
        assert_eq!(f.rev("HEAD^2") == Some(main), takes, "{n}");
    }
    assert_eq!(f.merges(), 2);
}

/// hgl-ai#7324: a Ready refused as `moved` is of a head that the branch has left.
#[test]
fn a_send_back_of_an_earlier_head_takes_main_only_with_a_new_ready() {
    let f = Fixture::new();
    f.shared(&[("theirs", "0\n")]);
    let mut late = findings();
    late["notes"][0]["note"]["env"]["about"]["head"] = json!(f.head());
    f.commit_files(&[("ours", "ours\n")]);
    f.at(&["push", "-q", "origin", "q12-fix"]);
    let main = f.land(&[("theirs", "1\n")]);
    let before = f.head();

    f.model("");
    let r = f.turn(&late);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_eq!((f.head(), f.merges()), (before, 0));

    // The worker still has the old file: main comes in after it, for the build alone.
    f.model(&format!("cp theirs ../../../seen; {READY}"));
    late["turn_id"] = LATER.into();
    let r = f.turn(&late);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_eq!(fs::read_to_string(f.root.join("seen")).unwrap(), "0\n");
    assert_eq!((f.rev("HEAD^2"), f.merges()), (Some(main), 1));
    let build = find(&r, "req.builder.run").unwrap();
    assert_eq!(build["body"]["head"], json!(f.head()));
}

/// Review findings: a send-back that names no conflict.
pub fn findings() -> Value {
    let mut j = assign();
    j["notes"][0]["note"]["env"]["kind"] = json!("note.sendback");
    j
}

/// hgl-ai#4921: the worker has no Git, so the marks are all that it sees of main's side.
#[test]
fn a_turn_that_takes_main_starts_with_the_conflict_and_settles_it() {
    for req in [findings(), assign()] {
        let f = Fixture::new();
        let main = f.conflicting();
        let before = f.head();
        f.model(&format!(
            "cp both ../../../seen; echo settled >both; rm gone; echo fix >own; {READY}"
        ));
        let r = f.turn(&req);
        assert_eq!(r["outcome"], "clean", "{r}");
        f.pushed(&r);
        assert_eq!(
            (f.rev("HEAD^1"), f.rev("HEAD^2")),
            (Some(before), Some(main.clone()))
        );
        assert_eq!(f.at(&["show", "HEAD:both"]), "settled\n");
        assert_eq!(f.at(&["show", "HEAD:own"]), "fix\n");
        assert!(f.rev("HEAD:gone").is_none());
        let seen = fs::read_to_string(f.root.join("seen")).unwrap();
        for part in [
            "<<<<<<< ",
            "\ntask\n||||||| ",
            &format!("\nbase\n======= {main}\nmain\n>>>>>>> "),
        ] {
            assert!(seen.contains(part), "{part}: {seen}");
        }
        let told = f.told();
        for part in [
            &format!("merged main at {main}"),
            "- both: both sides changed it\n",
            "- gone: deleted or renamed on this branch, changed on main, no markers\n",
        ] {
            assert!(told.contains(part), "{part}: {told}");
        }
        assert!(!told.contains("newest main"), "{told}");
        let build = find(&r, "req.builder.run").unwrap();
        assert_eq!(build["body"]["head"], json!(f.head()));
    }
}

#[test]
fn a_mark_left_beside_a_fix_loses_neither_the_fix_nor_the_merge() {
    // The `-diff` ones have no lines in a patch, and Git merges their text all the same. The
    // last five are moved with their marks, four of them to a path with another marker size
    // (hgl-ai#4997).
    let hidden = Some("both -diff\nmoved -diff\n");
    for (attributes, moves, marked) in [
        (None, "", "both"),
        (hidden, "", "both"),
        (hidden, "mv both moved;", "moved"),
        (
            Some("both -diff conflict-marker-size=10\nmoved -diff\n"),
            "mv both moved;",
            "moved",
        ),
        (
            Some("both -diff\nmoved -diff conflict-marker-size=10\n"),
            "mv both moved;",
            "moved",
        ),
        (
            Some("both -diff conflict-marker-size=1\nmoved -diff\n"),
            "mv both moved;",
            "moved",
        ),
        (
            Some("both conflict-marker-size=10\n"),
            "mv both moved;",
            "moved",
        ),
    ] {
        let f = Fixture::new();
        let main = if let Some(attributes) = attributes {
            f.shared(&[(".gitattributes", attributes), ("both", "base\n")]);
            f.commit_files(&[("both", "task\n")]);
            f.at(&["push", "-q", "origin", "q12-fix"]);
            f.land(&[("both", "main\n")])
        } else {
            f.conflicting()
        };
        let before = f.head();
        f.model(&format!("echo fix >own; {moves} {READY}"));
        let mut j = findings();
        let r = f.turn(&j);
        let refusal = r["round_end"]["refusal"].as_str().unwrap();
        let why = format!("unresolved conflict: {marked}:");
        assert!(refusal.contains(&why), "{refusal}");
        assert_eq!(r["round_end"]["pushed"], false, "{r}");
        assert!(find(&r, "req.builder.run").is_none(), "{r}");
        assert_eq!((f.head(), f.merges()), (before.clone(), 0));

        f.model(
            "cat own >../../../kept; test ! -e moved || mv moved both; \
             cp both ../../../seen; echo settled >both; echo '> A note' >note.md",
        );
        j["owed"] = json!({"turn":"evt-first","refusal":refusal});
        j["turn_id"] = LATER.into();
        let r = f.turn(&j);
        assert_eq!(r["outcome"], "clean", "{r}");
        f.pushed(&r);
        let said = |file: &str| fs::read_to_string(f.root.join(file)).unwrap();
        assert_eq!(said("kept"), "fix\n");
        assert!(said("seen").contains("\nmain\n>"));
        assert!(f.told().contains("- both: both sides changed it"));
        assert_eq!((f.rev("HEAD^2"), f.merges()), (Some(main), 1));
        assert!(f.rev("HEAD^1:moved").is_none());
        assert_eq!(f.at(&["show", "HEAD^1:both"]), "task\n");
        assert_eq!(f.rev("HEAD^1^"), Some(before));
        assert_eq!(f.at(&["show", "HEAD:both"]), "settled\n");
        assert_eq!(f.at(&["show", "HEAD:own"]), "fix\n");
        assert_eq!(f.at(&["show", "HEAD:note.md"]), "> A note\n");
    }
}

/// hgl-ai#5056: the role labels Git's separator, and not the heading in main's own text.
#[test]
fn a_conflict_settled_down_to_its_separator_is_refused_and_a_heading_is_not() {
    let text = "task\nbase\nTitle\n=======\nmain\n";
    for (attributes, name) in [
        ("", "both"),
        ("", "moved"),
        ("both -diff\nmoved -diff\n", "both"),
        ("both -diff\nmoved -diff\n", "moved"),
        ("both conflict-marker-size=10\n", "moved"),
    ] {
        let f = Fixture::new();
        f.shared(&[(".gitattributes", attributes), ("both", "base\n")]);
        f.commit_files(&[("both", "task\n")]);
        f.at(&["push", "-q", "origin", "q12-fix"]);
        let main = f.land(&[("both", "Title\n=======\nmain\n")]);
        let before = f.head();
        f.model(&format!(
            "sed '/^[<|>]/d' both >new; rm both; mv new {name}; {READY}"
        ));
        let mut j = findings();
        let r = f.turn(&j);
        let refusal = r["round_end"]["refusal"].as_str().unwrap();
        let line = |n: u32| refusal.contains(&format!("{name}:{n}"));
        assert!(refusal.contains("unresolved conflict: "), "{refusal}");
        assert!(line(3) && !line(5), "{refusal}");
        assert!(find(&r, "req.builder.run").is_none(), "{r}");
        assert_eq!((f.head(), f.merges()), (before, 0));

        f.model(&format!(
            "sed '/^==* /d' {name} >new; mv new {name}; printf 'Heading\\n=======\\n' >notes"
        ));
        j["owed"] = json!({"turn":"evt-first","refusal":refusal});
        j["turn_id"] = LATER.into();
        let r = f.turn(&j);
        assert_eq!(r["outcome"], "clean", "{r}");
        f.pushed(&r);
        assert_eq!((f.rev("HEAD^2"), f.merges()), (Some(main), 1));
        assert_eq!(f.at(&["show", &format!("HEAD:{name}")]), text);
        assert_eq!(f.at(&["show", "HEAD:notes"]), "Heading\n=======\n");
    }
}

/// hgl-ai#4997: a quote and a redirection are no markers of a size that the merge used.
#[test]
fn text_like_a_marker_goes_with_the_merge() {
    // Git writes no marker in `whole`.
    for settles in [
        "echo settled >both",
        "rm both",
        "echo settled | tee whole >both",
    ] {
        let f = Fixture::new();
        let files = |side| [("both", side), ("whole", side)];
        f.shared(&[(".gitattributes", "whole -merge conflict-marker-size=1\n")]);
        f.shared(&files("base\n"));
        f.commit_files(&files("task\n"));
        f.at(&["push", "-q", "origin", "q12-fix"]);
        let main = f.land(&files("main\n"));
        let notes = format!("> {main}\n< HEAD\nHeading\n=======\n");
        f.model(&format!(
            "printf '> {main}\\n< HEAD\\nHeading\\n=======\\n' >notes; {settles}"
        ));
        let r = f.turn(&findings());
        assert_eq!(r["outcome"], "clean", "{r}");
        f.pushed(&r);
        assert_eq!((f.rev("HEAD^2"), f.merges()), (Some(main), 1));
        assert_eq!(f.at(&["show", "HEAD:notes"]), notes);
    }
}

/// hgl-ai#4997: a quote of main's commit in the file does not stand for its markers.
#[test]
fn a_moved_conflict_with_long_markers_is_refused_beside_a_quote() {
    let f = Fixture::new();
    let attributes = "both -diff conflict-marker-size=4096\nmoved -diff\n";
    let text = |quote: &str, side: &str| format!("{quote}\n1\n2\n3\n4\n5\n{side}\n");
    f.shared(&[(".gitattributes", attributes), ("both", &text("", "base"))]);
    let main = f.land(&[("both", &text("", "main"))]);
    f.commit_files(&[("both", &text(&format!("> {main}"), "task"))]);
    f.at(&["push", "-q", "origin", "q12-fix"]);
    let before = f.head();
    f.model(&format!("sed 1d both >moved; rm both; {READY}"));
    let r = f.turn(&findings());
    let refusal = r["round_end"]["refusal"].as_str().unwrap();
    assert!(
        refusal.contains("unresolved conflict: moved:6"),
        "{refusal}"
    );
    assert!(find(&r, "req.builder.run").is_none(), "{r}");
    assert_eq!((f.head(), f.merges()), (before, 0));
}

/// hgl-ai#4997: Git adds one to the size where both sides renamed the file, and here a filter
/// hides the markers in the checkout.
#[test]
fn a_moved_conflict_of_a_file_that_both_sides_renamed_is_refused() {
    let f = Fixture::new();
    for (name, tr) in [("smudge", "tr '<>' '()'"), ("clean", "tr '()' '<>'")] {
        f.at(&["config", &format!("filter.signs.{name}"), tr]);
    }
    let attributes = "*.txt filter=signs conflict-marker-size=8\n\
        both.txt conflict-marker-size=7\nmoved.txt conflict-marker-size=7\n";
    let text = |side: &str| format!("1\n2\n3\n4\n5\n{side}\n6\n7\n8\n9\n10\n");
    f.shared(&[(".gitattributes", attributes), ("both.txt", &text("base"))]);
    f.at(&["mv", "both.txt", "left.txt"]);
    f.commit_files(&[("left.txt", &text("task"))]);
    f.at(&["push", "-q", "origin", "q12-fix"]);
    f.land(&[("more", "more\n")]);
    let other = f.root.join("other");
    f.git.run(&other, ["mv", "both.txt", "right.txt"]).unwrap();
    f.land(&[("right.txt", &text("main"))]);
    let before = f.head();
    f.model(&format!(
        "cp left.txt ../../../seen; mv left.txt moved.txt; rm right.txt; {READY}"
    ));
    let r = f.turn(&findings());
    let seen = fs::read_to_string(f.root.join("seen")).unwrap();
    assert!(seen.contains("\n(((((((( HEAD:left.txt\n"), "{seen}");
    let refusal = r["round_end"]["refusal"].as_str().unwrap();
    assert!(
        refusal.contains("unresolved conflict: moved.txt:6"),
        "{refusal}"
    );
    assert!(find(&r, "req.builder.run").is_none(), "{r}");
    assert_eq!((f.head(), f.merges()), (before, 0));
}

/// hgl-ai#5056: each new path has one stage in the index, and the markers name the sides.
#[test]
fn a_heading_in_a_file_that_both_sides_renamed_gets_no_label() {
    // Long enough that Git finds the renames.
    let shared = |from: u32| -> String {
        let lines = from..from + 20;
        lines
            .map(|n| format!("a line that both have, {n}\n"))
            .collect()
    };
    // A quoted marker can name a path that Git refuses, or one that is not there.
    for quote in [
        "",
        "|||||||| empty tree:../example\n|||||||| empty tree:b\n",
    ] {
        let f = Fixture::new();
        let text = |side: &str| format!("{quote}{}{side}\n{}", shared(0), shared(20));
        let heading = "Title\n========\nmain";
        f.shared(&[("both.txt", &text("base"))]);
        f.at(&["mv", "both.txt", "left.txt"]);
        f.commit_files(&[("left.txt", &text("task"))]);
        f.at(&["push", "-q", "origin", "q12-fix"]);
        f.land(&[("more", "more\n")]);
        let other = f.root.join("other");
        f.git.run(&other, ["mv", "both.txt", "right.txt"]).unwrap();
        let main = f.land(&[("right.txt", &text(heading))]);
        f.model("cp left.txt right.txt ../../..; echo settled >left.txt; rm right.txt");
        let r = f.turn(&findings());
        assert_eq!(r["outcome"], "clean", "{r}");
        f.pushed(&r);
        for name in ["left.txt", "right.txt"] {
            let seen = fs::read_to_string(f.root.join(name)).unwrap();
            let part = format!("\nbase\n======== {main}\n{heading}\n>>>>>>>> {main}:right.txt\n");
            assert!(seen.contains(&part), "{name}: {seen}");
        }
    }
}

#[test]
fn a_failed_run_leaves_no_half_merge() {
    let f = Fixture::new();
    let main = f.conflicting();
    let before = f.head();
    f.model("cp both ../../../seen");
    f.run.answer("cannot-start.json").unwrap();
    let r = f.turn(&findings());
    assert_eq!(r["outcome"], "failed", "{r}");
    let seen = fs::read_to_string(f.root.join("seen")).unwrap();
    assert!(seen.contains("<<<<<<< "), "{seen}");
    f.pushed(&r);
    assert_eq!(f.head(), before);
    assert!(f.rev("MERGE_HEAD").is_none());
    assert_eq!(fs::read_to_string(f.src.join("both")).unwrap(), "task\n");
    assert!(!f.src.join("gone").exists() && !f.src.join("other").exists());

    // The next turn has the merge again.
    f.model("echo settled >both");
    f.run.answer("codex-ok.json").unwrap();
    let mut again = findings();
    again["turn_id"] = LATER.into();
    f.pushed(&f.turn(&again));
    assert_eq!(f.rev("HEAD^2"), Some(main));
}

#[test]
fn a_conflict_before_the_ready_build_is_undone_and_the_send_back_has_it() {
    let f = Fixture::new();
    let main = f.conflicting();
    let before = f.head();
    f.model(&format!("echo work >own; {READY}"));
    // This note does not take main at the start.
    let r = f.turn(&said());
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_eq!((f.rev("HEAD^1"), f.merges()), (Some(before), 0));
    assert!(f.rev("MERGE_HEAD").is_none() && !f.src.join("other").exists());
    let build = find(&r, "req.builder.run").unwrap();
    assert_eq!(build["body"]["head"], json!(f.head()));

    f.model("echo settled >both; rm gone");
    let mut back = f.sent_back(&main);
    back["turn_id"] = LATER.into();
    f.pushed(&f.turn(&back));
    assert_eq!((f.rev("HEAD^2"), f.merges()), (Some(main), 1));
}

#[test]
fn a_ready_build_is_at_the_main_of_the_round_end() {
    // The turn's note does not take main at the start. The Ready does at the end.
    for (req, merges) in [(assign(), 2), (said(), 1)] {
        let f = Fixture::new();
        f.shared(&[("theirs", "0\n")]);
        f.land(&[("theirs", "1\n")]);
        // Main moves again while the model works.
        f.model(&format!("echo work >ours; {MOVES}; {READY}"));
        let r = f.turn(&req);
        assert_eq!(r["outcome"], "clean", "{r}");
        f.pushed(&r);
        let tip = f.git.run(&f.forge, ["rev-parse", "main"]).unwrap();
        assert_eq!(f.rev("HEAD^2").as_deref(), Some(tip.trim()));
        assert_eq!(f.merges(), merges);
        assert_eq!(f.at(&["show", "HEAD:theirs"]), "2\n");
        assert_eq!(f.at(&["show", "HEAD^1:ours"]), "work\n");
        let build = find(&r, "req.builder.run").unwrap();
        assert_eq!(build["body"]["head"], json!(f.head()));

        // The pass of that build leaves the head alone, though main moved once more.
        f.land_after(&["pull", "-q", "origin", "main"], &[("theirs", "3\n")]);
        let head = f.head();
        let r = f.turn(&f.ready_pass(&r["handoff"], &build["body"]["id"]));
        assert!(find(&r, "evt.roles.ready").is_some(), "{r}");
        assert_eq!((f.head(), f.run.runs().len()), (head, 1));
    }
}

impl Fixture {
    pub fn land_after(&self, first: &[&str], files: &[(&str, &str)]) {
        self.git.run(&self.root.join("other"), first).unwrap();
        self.land(files);
    }
}

#[test]
fn a_role_killed_around_a_merge_leaves_one_merge_and_all_the_work() {
    // At the start: in the merge, and at its commit after the run. At the round end: in the
    // second merge, and at its commit. A commit in the journal is the dead writer's, before
    // and after the branch moves to it (hgl-ai#3824). The first `commit-tree` is the look of
    // the Ready at the merge that waits.
    for (at, nth, instead, worked, owes) in [
        ("--no-commit", 1, DONE, false, 0),
        ("commit-tree", 2, DONE, true, 1),
        (MOVE, 1, NOT_DONE, true, 1),
        (MOVE, 1, DONE, true, 1),
        ("--no-commit", 2, DONE, true, 1),
        ("commit-tree", 3, DONE, true, 1),
        (MOVE, 2, NOT_DONE, true, 2),
        (MOVE, 2, DONE, true, 2),
    ] {
        let f = Fixture::new();
        f.shared(&[("theirs", "0\n")]);
        let first = f.land(&[("theirs", "1\n")]);
        f.model(&format!("echo work >>ours; {MOVES}; {READY}"));
        f.git_at(at, nth, instead);
        let output = f.command(&assign()).output().unwrap();
        assert!(!output.status.success(), "{at} {nth}: {output:?}");
        fs::remove_file(f.root.join("bin/git")).unwrap();
        assert_eq!(f.run.runs().len(), usize::from(worked), "{at} {nth}");

        f.model("");
        let mut next = assign();
        next["turn_id"] = LATER.into();
        next["owed"] = json!({"turn":"evt-killed"});
        let r = f.turn(&next);
        assert_eq!(r["outcome"], "clean", "{at} {nth}: {r}");
        f.pushed(&r);
        // The dead writer's round end has its work, and no merge that lacked its commit.
        assert_eq!(r["owed_end"]["pushed"], true, "{at} {nth}: {r}");
        let owed = r["owed_end"]["head"].as_str().unwrap();
        let merges = f.at(&["rev-list", "--merges", owed]);
        assert_eq!(merges.lines().count(), owes, "{at} {nth}");
        let tip = f.git.run(&f.forge, ["rev-parse", "main"]).unwrap();
        assert_eq!(tip.trim() != first, worked);
        f.at(&["merge-base", "--is-ancestor", tip.trim(), "HEAD"]);
        assert_eq!(f.merges(), 1 + usize::from(worked), "{at} {nth}");
        assert_eq!(f.src.join("ours").exists(), worked);
        if worked {
            assert_eq!(f.at(&["show", "HEAD:ours"]), "work\n");
        }
    }
}

/// hgl-ai#3824: the same without a kill. The ref can be locked for a moment.
#[test]
fn a_branch_that_does_not_move_at_once_gets_the_merge_commit_in_the_same_round_end() {
    let f = Fixture::new();
    f.shared(&[("theirs", "0\n")]);
    let main = f.land(&[("theirs", "1\n")]);
    f.model(&format!("echo work >ours; {READY}"));
    f.git_at(MOVE, 2, "echo locked >&2; exit 1");
    let r = f.turn(&said());
    let hits = fs::read_to_string(f.root.join("hits")).unwrap();
    assert_eq!(hits.lines().count(), 3);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_eq!((f.rev("HEAD^2"), f.merges()), (Some(main), 1));
    assert_eq!(f.at(&["show", "HEAD^1:ours"]), "work\n");
    let build = find(&r, "req.builder.run").unwrap();
    assert_eq!(build["body"]["head"], json!(f.head()));
}

#[test]
fn the_setting_is_read_at_each_use() {
    let f = Fixture::new();
    f.shared(&[("theirs", "0\n")]);
    f.land(&[("theirs", "1\n")]);
    let before = f.head();
    f.settings("[roles]\nmerge_main = false\n");
    f.model(READY);
    let r = f.set_turn(&assign());
    f.pushed(&r);
    assert_eq!(f.head(), before);
    assert!(find(&r, "req.builder.run").is_some(), "{r}");
    let told = f.told();
    assert!(told.contains("[roles] merge_main is false"), "{told}");

    // Turned on while the model works: the round end merges.
    f.model(&format!(
        "echo '[roles]' >../../../config/hgl-ai/host.toml; {READY}"
    ));
    let mut next = assign();
    next["turn_id"] = LATER.into();
    f.pushed(&f.set_turn(&next));
    assert!(f.told().contains("[roles] merge_main is false"));
    assert_eq!(f.merges(), 1);
}

/// hgl-ai#3442, item 5: Git replaces an ignored file in a merge without a word.
#[test]
fn a_merge_never_takes_an_ignored_local_file() {
    for (ignored, landed, named) in [
        ("local", "local", "local"),
        ("local", "local/deep/file", "local"),
        ("local/deep/file", "local", "local/deep/file"),
    ] {
        for sent_back in [false, true] {
            let f = Fixture::new();
            f.shared(&[(".gitignore", "/local\n")]);
            let path = f.src.join(ignored);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "mine\n").unwrap();
            let main = f.land(&[(landed, "main\n")]);
            let req = if sent_back {
                f.sent_back(&main)
            } else {
                assign()
            };
            f.model("");
            // A run that fails is what would have reset the checkout.
            f.run.answer("cannot-start.json").unwrap();
            let r = f.turn(&req);
            assert_eq!(r["outcome"], "failed", "{r}");
            assert_eq!(fs::read_to_string(&path).unwrap(), "mine\n");
            assert_eq!(f.merges(), 0);
            let told = f.told();
            let why = format!("it would overwrite ignored local files: {named}");
            assert!(told.contains(&why) && told.contains(&main), "{told}");
        }
    }
}

#[test]
fn a_file_that_main_no_longer_ignores_is_not_committed() {
    // With the second the merge conflicts too.
    for theirs in ["0\n", "main\n"] {
        let f = Fixture::new();
        f.shared(&[(".gitignore", "/local\n"), ("theirs", "0\n")]);
        f.commit_files(&[("theirs", "task\n")]);
        f.at(&["push", "-q", "origin", "q12-fix"]);
        fs::write(f.src.join("local"), "mine\n").unwrap();
        f.land(&[(".gitignore", "/other\n"), ("theirs", theirs)]);
        f.model("");
        let before = f.head();
        f.pushed(&f.turn(&assign()));
        assert_eq!(f.head(), before);
        assert_eq!(fs::read_to_string(f.src.join("local")).unwrap(), "mine\n");
        let told = f.told();
        assert!(
            told.contains("no longer ignores local files: local"),
            "{told}"
        );
    }
}

/// The conflicted `.gitignore` still ignores the file. The settled one does not.
#[test]
fn a_file_that_the_settled_conflict_no_longer_ignores_is_not_committed() {
    let f = Fixture::new();
    f.shared(&[(".gitignore", "/local\n/dir/\n")]);
    f.commit_files(&[(".gitignore", "/local\n/dir/\n/task\n")]);
    f.at(&["push", "-q", "origin", "q12-fix"]);
    fs::write(f.src.join("local"), "mine\n").unwrap();
    fs::create_dir(f.src.join("dir")).unwrap();
    fs::write(f.src.join("dir/file"), "mine\n").unwrap();
    let main = f.land(&[(".gitignore", "/other\n")]);
    let before = f.head();
    f.model("echo /other >.gitignore; echo fix >own");
    let mut j = findings();
    let r = f.turn(&j);
    let refusal = r["round_end"]["refusal"].as_str().unwrap();
    assert!(
        refusal.contains("no longer ignores local files: dir/file, local."),
        "{refusal}"
    );
    assert_eq!(r["round_end"]["pushed"], false, "{r}");
    assert_eq!(f.head(), before);

    // The checkpoint of that turn has its own file alone.
    f.model("printf '/local\\n/dir/\\n/other\\n/task\\n' >.gitignore");
    j["owed"] = json!({"turn":"evt-first","refusal":refusal});
    j["turn_id"] = LATER.into();
    let r = f.turn(&j);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert!(f.told().contains("no longer ignores local files"));
    assert_eq!(
        (f.rev("HEAD^2"), f.rev("HEAD^1^")),
        (Some(main), Some(before))
    );
    assert_eq!(f.at(&["show", "HEAD^1:own"]), "fix\n");
    for commit in ["HEAD^1", "HEAD"] {
        let files = f.at(&["ls-tree", "-r", "--name-only", commit]);
        assert!(
            !files.lines().any(|p| p == "local" || p == "dir/file"),
            "{commit}: {files}"
        );
    }
    for file in ["local", "dir/file"] {
        assert_eq!(fs::read_to_string(f.src.join(file)).unwrap(), "mine\n");
    }
}

/// The clone's own main is older than what the role merged.
#[test]
fn the_units_that_main_changed_are_not_the_branchs() {
    let f = Fixture::new();
    let unit = "platforms = [\"linux-x86_64\"]\n";
    f.shared(&[("units/a/unit.toml", unit), ("units/b/unit.toml", unit)]);
    f.commit_files(&[("units/a/file", "work\n")]);
    f.land(&[("units/b/file", "main\n")]);
    f.model("");
    f.pushed(&f.turn(&assign()));
    assert_eq!(f.merges(), 1);
    f.at(&["update-ref", "refs/remotes/origin/main", "HEAD^2^"]);
    let mut next = assign();
    next["turn_id"] = LATER.into();
    f.pushed(&f.turn(&next));
    let told = f.told();
    assert!(told.contains("Your branch changes the unit `a`"), "{told}");
}

/// hgl-ai#4661: Git merges the pin and leaves the submodule's directory at the old commit.
#[test]
fn a_merged_pin_stays_while_the_submodule_s_directory_is_behind_it() {
    // The merge at the start and at the Ready, the latter alone, and that one's commit made
    // again after the branch did not move at once.
    for (req, merges, locked) in [(assign(), 2, false), (said(), 1, false), (said(), 1, true)] {
        let f = Fixture::new();
        let dep = f.src.join("dep");
        fs::create_dir(&dep).unwrap();
        let sub = |args: &[&str]| f.git.run(&dep, args).unwrap().trim().to_owned();
        let commit = || {
            sub(&["commit", "-q", "--allow-empty", "-m", "dep"]);
            sub(&["rev-parse", "HEAD"])
        };
        sub(&["init", "-q"]);
        let old = commit();
        let new = commit();
        sub(&["checkout", "-q", "--detach", &old]);
        f.shared(&[("theirs", "0\n")]);
        assert_eq!(f.rev("HEAD:dep"), Some(old.clone()));
        f.land(&[("theirs", "1\n")]);
        let other = |args: &[&str]| f.git.run(&f.root.join("other"), args).unwrap();
        other(&["update-index", "--cacheinfo", &format!("160000,{new},dep")]);
        other(&["commit", "-qm", "pin"]);
        other(&["push", "-q", "origin", "HEAD:main"]);

        f.model(&format!("echo work >ours; {MOVES}; {READY}"));
        if locked {
            f.git_at(MOVE, 2, "echo locked >&2; exit 1");
        }
        let r = f.turn(&req);
        assert_eq!(r["outcome"], "clean", "{r}");
        assert_eq!(r["round_end"]["pushed"], true, "{r}");
        assert_eq!(f.merges(), merges);
        assert_eq!(f.at(&["show", "HEAD:theirs"]), "2\n");
        assert_eq!(f.rev("HEAD:dep"), Some(new.clone()));
        assert_eq!(sub(&["rev-parse", "HEAD"]), old);
        let build = find(&r, "req.builder.run").expect("a Ready build");
        assert_eq!(build["body"]["head"], json!(f.head()));

        // A later turn whose tree still has the old directory.
        f.model("echo more >>ours");
        let mut next = said();
        next["turn_id"] = LATER.into();
        let r = f.turn(&next);
        assert_eq!(r["round_end"]["commits"], json!([f.head()]), "{r}");
        assert_eq!(f.rev("HEAD:dep"), Some(new.clone()));

        // Another commit there is somebody's change.
        let own = commit();
        next["turn_id"] = LATER.replace("-1-2", "-1-3").into();
        f.pushed(&f.turn(&next));
        assert_eq!(f.rev("HEAD:dep"), Some(own));
    }
}

#[test]
fn ready_refuses_a_merge_that_lost_the_tail_of_a_page() {
    let f = Fixture::new();
    let path = "docs/cheat-sheet.md";
    let tail: String = (2..=440).map(|n| format!("Page line {n}\n")).collect();
    let base = format!("Original title\n{tail}");
    let branch_text = format!("Branch title\n{tail}");
    let main_text = format!("Main title\n{tail}");
    f.shared(&[(path, &base)]);
    f.commit_files(&[(path, &branch_text)]);
    let branch = f.head();
    let main = f.land(&[(path, &main_text)]);
    f.at(&["fetch", "-q", "origin", "main"]);
    let cut = main_text.lines().take(159).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(f.src.join(path), cut).unwrap();
    let merge = push_resolution(&f, &branch, &main);

    // A noisy merge driver must not prevent the replay from returning the conflict.
    f.git_at(
        "merge-tree",
        1,
        r#"head -c 131072 /dev/zero >&2; exec "$real" "$@""#,
    );
    let why = refused_in_turn(&f, &assign());
    for expected in [path, "lost 281 lines", "first lost main line 160"] {
        assert!(why.contains(expected), "{expected}: {why}");
    }

    let declaration = format!(
        "Intentional merge deletion {merge} \"{path}\": Move the reference tables out of this page."
    );
    f.model(&format!("hgl-ai note send --kind ready --headline 'Shorten the reference page.' --body '{declaration}' --json >../../../ack"));
    let mut again = assign();
    again["turn_id"] = LATER.into();
    let asked = f.turn(&again);
    let build = find(&asked, "req.builder.run").expect("Ready build for the stated deletion");
    let passed = f.turn(&f.ready_pass(&asked["handoff"], &build["body"]["id"]));
    let ready = find(&passed, "evt.roles.ready").expect("Ready after the release pass");
    assert!(
        ready["body"]["text"]
            .as_str()
            .unwrap()
            .contains(&declaration)
    );
}

/// What a Ready that is refused inside the turn is told. It leaves no build to ask for.
fn refused_in_turn(f: &Fixture, req: &Value) -> String {
    f.model(&format!("if {READY} 2>../../../refusal; then exit 1; fi"));
    let r = f.turn(req);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(find(&r, "req.builder.run").is_none(), "{r}");
    fs::read_to_string(f.root.join("refusal")).unwrap()
}

/// A page that both sides changed, so that the turn begins with a conflict in it. The text
/// that settles it without a loss is in `whole`. Gives main.
fn conflicting_page(f: &Fixture) -> String {
    let tail: String = (2..=120).map(|n| format!("Page line {n:03}\n")).collect();
    f.shared(&[("page", &format!("Base title\n{tail}"))]);
    f.commit_files(&[("page", &format!("Branch title\n{tail}"))]);
    f.at(&["push", "-q", "origin", "q12-fix"]);
    fs::write(f.root.join("whole"), format!("Settled title\n{tail}")).unwrap();
    f.land(&[("page", &format!("Main title\n{tail}"))])
}

const CUT: &str = "head -n 23 ../../../whole >page";

/// hgl-ai#6611
#[test]
fn a_loss_in_the_merge_that_waits_is_refused_at_once_and_mended_in_that_turn() {
    let f = Fixture::new();
    let main = conflicting_page(&f);
    f.model(&format!(
        "{CUT}; if {READY} 2>../../../refusal; then exit 1; fi; \
         cp ../../../whole page; {READY}"
    ));
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    let refusal = fs::read_to_string(f.root.join("refusal")).unwrap();
    for part in [
        "Ready refused: ",
        "page",
        "lost 98 lines",
        &format!("merge of main {main}"),
        &format!("Intentional merge deletion {main} "),
    ] {
        assert!(refusal.contains(part), "{part}: {refusal}");
    }
    let build = find(&r, "req.builder.run").unwrap_or_else(|| panic!("{r}"));
    assert_eq!(build["body"]["head"], json!(f.head()));
    assert_eq!((f.rev("HEAD^2"), f.merges()), (Some(main), 1));
}

#[test]
fn a_loss_declared_while_the_merge_waits_holds_to_the_ready() {
    let f = Fixture::new();
    let main = conflicting_page(&f);
    // As an author does it: the line of the refusal, with a reason for its last word.
    f.model(&format!(
        "{CUT}; if {READY} 2>../../../refusal; then exit 1; fi; \
         sed -n 's/.*include `\\(.*\\)REASON`.*/\\1It moved./p' ../../../refusal >../../../body; \
         hgl-ai note send --kind ready --headline Shorter. --body-file ../../../body --json >../../../ack"
    ));
    let asked = f.turn(&assign());
    let declared = fs::read_to_string(f.root.join("body")).unwrap();
    let start = format!("Intentional merge deletion {main} ");
    assert!(declared.starts_with(&start), "{declared}");
    assert_eq!(f.rev("HEAD^2"), Some(main));
    assert_ready_remark(&f, &asked, declared.trim());
}

#[test]
fn a_loss_made_after_the_ready_was_taken_is_refused_at_the_round_end() {
    let f = Fixture::new();
    let main = conflicting_page(&f);
    f.model(&format!("cp ../../../whole page; {READY}; {CUT}"));
    let r = f.turn(&assign());
    assert!(find(&r, "req.builder.run").is_none(), "{r}");
    let why = r["failure"]["why"].as_str().unwrap();
    let merge = f.head();
    assert_eq!(f.rev("HEAD^2"), Some(main));
    for part in ["lost 98 lines", &format!("in merge {merge} ")] {
        assert!(why.contains(part), "{part}: {why}");
    }
    refused_ready(&f, &r, "lost 98 lines");
}

/// Install a resolution tree with the same parents a real merge would have.
fn push_resolution(f: &Fixture, branch: &str, main: &str) -> String {
    let merge = resolution_commit(f, branch, main);
    f.at(&["reset", "--hard", &merge]);
    f.at(&["push", "-q", "origin", "q12-fix"]);
    merge
}

fn resolution_commit(f: &Fixture, first: &str, second: &str) -> String {
    f.at(&["add", "--all"]);
    let tree = f.at(&["write-tree"]);
    f.at(&[
        "commit-tree",
        tree.trim(),
        "-p",
        first,
        "-p",
        second,
        "-m",
        "merge",
    ])
    .trim()
    .to_owned()
}

#[test]
fn ready_counts_text_lost_to_a_binary_resolution() {
    let f = Fixture::new();
    let tail: String = (2..=30).map(|n| format!("Page line {n:03}\n")).collect();
    f.shared(&[("page", &format!("Base title\n{tail}"))]);
    f.commit_files(&[("page", &format!("Branch title\n{tail}"))]);
    let branch = f.head();
    let main = f.land(&[("page", &format!("Main title\n{tail}"))]);
    f.at(&["fetch", "-q", "origin", "main"]);
    fs::write(f.src.join("page"), b"\0binary replacement").unwrap();
    push_resolution(&f, &branch, &main);
    let why = refused_in_turn(&f, &assign());
    assert!(
        why.contains("lost 30 lines") && why.contains("first lost main line 1"),
        "{why}"
    );
}

#[test]
fn ready_remarks_when_a_shortened_file_may_have_been_renamed() {
    let f = Fixture::new();
    let lines = |last| {
        (2..=last)
            .map(|n| format!("Page line {n:03}\n"))
            .collect::<String>()
    };
    f.shared(&[("page", &format!("Base title\n{}", lines(200)))]);
    fs::remove_file(f.src.join("page")).unwrap();
    f.commit_files(&[("moved", &format!("Base title\n{}", lines(80)))]);
    let branch = f.head();
    let main = f.land(&[("page", &format!("Main title\n{}", lines(200)))]);
    f.at(&["fetch", "-q", "origin", "main"]);
    fs::write(f.src.join("moved"), format!("Main title\n{}", lines(40))).unwrap();
    push_resolution(&f, &branch, &main);
    f.model(READY);
    let asked = f.turn(&assign());
    assert_ready_remark(&f, &asked, "file correspondence is unclear");
}

#[test]
fn ready_remarks_when_a_merge_has_no_unique_base() {
    let f = Fixture::new();
    f.shared(&[("page", "Title\n"), ("other", "before\n")]);
    let root = f.head();
    let block: String = (1..=30).map(|n| format!("Page line {n:03}\n")).collect();
    f.commit_files(&[("page", &format!("Title\n{block}"))]);
    let left = f.head();
    f.at(&["reset", "--hard", &root]);
    f.commit_files(&[("other", "after\n")]);
    let right = f.head();

    f.commit_files(&[("page", "Branch title\n")]);
    let branch = resolution_commit(&f, &left, &right);
    f.commit_files(&[("page", &format!("Title\n{block}"))]);
    let main = resolution_commit(&f, &right, &left);
    f.at(&["push", "-q", "origin", &format!("{main}:main")]);
    f.at(&["reset", "--hard", &branch]);
    fs::write(f.src.join("page"), "Branch title\n").unwrap();
    push_resolution(&f, &branch, &main);

    f.model(READY);
    let asked = f.turn(&assign());
    assert_ready_remark(&f, &asked, "has no unique merge base");
}

#[test]
fn a_topic_landed_off_the_mainline_does_not_reclassify_a_task_merge() {
    let f = Fixture::new();
    let tail: String = (2..=30).map(|n| format!("Page line {n:03}\n")).collect();
    f.shared(&[("page", &format!("Base title\n{tail}"))]);
    let root = f.head();
    f.commit_files(&[("page", &format!("Topic title\n{tail}"))]);
    let topic = f.head();
    let landed = resolution_commit(&f, &root, &topic);
    f.at(&["push", "-q", "origin", &format!("{landed}:main")]);

    f.at(&["reset", "--hard", &root]);
    f.commit_files(&[("page", &format!("Branch title\n{tail}"))]);
    let branch = f.head();
    fs::write(f.src.join("page"), "Branch title\n").unwrap();
    push_resolution(&f, &branch, &topic);
    // Keep the historical topic merge as the head under examination.
    f.settings("[roles]\nmerge_main = false\n");
    f.model(READY);
    let result = f.set_turn(&assign());
    assert!(find(&result, "req.builder.run").is_some(), "{result}");
}

#[test]
fn a_pin_with_merge_loss_reports_the_pushed_head_for_an_implementor() {
    let f = Fixture::pinned();
    let tail: String = (2..=30).map(|n| format!("Page line {n:03}\n")).collect();
    f.shared(&[("page", &format!("Base title\n{tail}"))]);
    f.commit_files(&[("page", &format!("Branch title\n{tail}"))]);
    let branch = f.head();
    let main = f.land(&[("page", &format!("Main title\n{tail}"))]);
    f.at(&["fetch", "-q", "origin", "main"]);
    fs::write(f.src.join("page"), "Main title\n").unwrap();
    push_resolution(&f, &branch, &main);

    let result = f.turn(&super::pin::pin());
    assert_eq!(result["outcome"], "blocked", "{result}");
    let why = result["why"].as_str().unwrap();
    assert!(why.contains("lost 29 lines"), "{result}");
    assert_eq!(result["round_end"]["pushed"], true, "{result}");
    assert!(find(&result, "evt.roles.ready").is_none(), "{result}");
    let blocked = find(&result, "evt.roles.blocked").unwrap();
    assert_eq!(blocked["about"]["head"], result["round_end"]["head"]);
    assert!(
        blocked["body"]["text"]
            .as_str()
            .unwrap()
            .contains("Assign an implementor")
    );
}

fn assert_ready_remark(f: &Fixture, asked: &Value, expected: &str) {
    let build = find(asked, "req.builder.run").unwrap_or_else(|| panic!("{asked}"));
    let passed = f.turn(&f.ready_pass(&asked["handoff"], &build["body"]["id"]));
    let ready = find(&passed, "evt.roles.ready").unwrap_or_else(|| panic!("{passed}"));
    let text = ready["body"]["text"].as_str().unwrap();
    assert!(text.contains(expected), "{text}");
}

#[test]
fn ready_checks_only_resolutions_shorter_than_both_parents() {
    let f = Fixture::new();
    let lines = |last| {
        (2..=last)
            .map(|n| format!("Page line {n:03}\n"))
            .collect::<String>()
    };
    f.shared(&[("page", &format!("Base title\n{}", lines(80)))]);
    f.commit_files(&[("page", "Branch title\n")]);
    let branch = f.head();
    let main = f.land(&[(
        "page",
        &format!("Main title\n{}{}", lines(80), "New main line\n".repeat(30)),
    )]);
    f.at(&["fetch", "-q", "origin", "main"]);
    fs::write(f.src.join("page"), "Main title\n").unwrap();
    push_resolution(&f, &branch, &main);
    f.model(READY);
    let asked = f.turn(&assign());
    assert!(find(&asked, "req.builder.run").is_some(), "{asked}");
}

#[test]
fn ready_remarks_when_main_may_have_renamed_a_shortened_file() {
    let f = Fixture::new();
    let lines = |last| {
        (2..=last)
            .map(|n| format!("Page line {n:03}\n"))
            .collect::<String>()
    };
    f.shared(&[("page", &format!("Base title\n{}", lines(200)))]);
    f.commit_files(&[("page", &format!("Branch title\n{}", lines(200)))]);
    let branch = f.head();
    let other = f.root.join("other");
    f.git
        .run(&f.root, ["clone", "-q", "forge.git", "other"])
        .unwrap();
    fs::remove_file(other.join("page")).unwrap();
    fs::write(other.join("moved"), format!("Base title\n{}", lines(80))).unwrap();
    f.git.run(&other, ["add", "--all"]).unwrap();
    f.git
        .run(&other, ["commit", "-qm", "rename and shorten on main"])
        .unwrap();
    f.git
        .run(&other, ["push", "-q", "origin", "HEAD:main"])
        .unwrap();
    f.at(&["fetch", "-q", "origin", "main"]);
    let main = f.at(&["rev-parse", "FETCH_HEAD"]);
    fs::remove_file(f.src.join("page")).unwrap();
    fs::write(f.src.join("moved"), format!("Base title\n{}", lines(40))).unwrap();
    push_resolution(&f, &branch, main.trim());
    f.model(READY);
    assert_ready_remark(&f, &f.turn(&assign()), "file correspondence is unclear");
}

#[test]
fn an_oversized_blob_does_not_hide_loss_in_the_next_file() {
    let f = Fixture::new();
    let large = "x".repeat(8 * 1024 * 1024);
    let tail: String = (2..=30).map(|n| format!("Page line {n:03}\n")).collect();
    f.shared(&[
        ("a-large", &format!("Base title\n{large}\n")),
        ("z-page", &format!("Base title\n{tail}")),
    ]);
    f.commit_files(&[
        ("a-large", &format!("Branch title\n{large}\n")),
        ("z-page", &format!("Branch title\n{tail}")),
    ]);
    let branch = f.head();
    let main = f.land(&[
        ("a-large", &format!("Main title\n{large}\n")),
        ("z-page", &format!("Main title\n{tail}")),
    ]);
    f.at(&["fetch", "-q", "origin", "main"]);
    fs::write(f.src.join("a-large"), "Main title\n").unwrap();
    fs::write(f.src.join("z-page"), "Main title\n").unwrap();
    let merge = push_resolution(&f, &branch, &main);
    let why = refused_in_turn(&f, &assign());
    assert!(
        why.contains("z-page") && why.contains("lost 29 lines"),
        "{why}"
    );

    let declaration =
        format!("Intentional merge deletion {merge} \"z-page\": Retire the old page.");
    f.model(&format!(
        "hgl-ai note send --kind ready --headline 'Retire the old page.' --body '{declaration}' --json >../../../ack"
    ));
    let mut again = assign();
    again["turn_id"] = LATER.into();
    let asked = f.turn(&again);
    assert_ready_remark(&f, &asked, r#"a-large\" skipped: Git output exceeds"#);
}

#[test]
fn follow_recovers_on_either_side_of_push_without_a_turn_or_ready() {
    use std::os::unix::process::ExitStatusExt;

    for crash in [NOT_DONE, DONE] {
        let f = Fixture::new();
        f.shared(&[("common", "base\n")]);
        f.commit_files(&[("ours", "topic\n")]);
        f.at(&["push", "-q", "origin", "q12-fix"]);
        let head = f.head();
        let main = f.land(&[("theirs", "main\n")]);
        let request = json!({"repo":"demo","issue":12,"pr":15,"head":head,
            "main":main,"offer_revision":13});
        let place = f.root.join("work/demo-12");
        let mut made =
            contract("tree/cmd.tree.make.v1.examples/ok/implement.json")["result"].clone();
        made["dir"] = json!(place);
        made["reused"] = json!(true);
        made["file"]["start"] = json!(head);
        fs::write(f.root.join("detached"), made.to_string()).unwrap();
        let rows = json!([{
            "host":"host-a", "task":{"repo":"demo","issue":12},
            "key":made["key"], "kind":"task", "branch":made["file"]["branch"],
            "path":made["dir"], "created_at":made["file"]["created_at"],
            "review":false, "life":0, "age_secs":0
        }]);
        fs::write(f.root.join("list-answer"), rows.to_string()).unwrap();
        f.git_at("push", 1, crash);
        let child = f.root.join("bin/hgl-ai");
        fs::rename(&child, child.with_extension("player")).unwrap();
        script(
            &child,
            r#"
[ "$HGL_AI_HOST_FILE" = explicit.toml ] || exit 1
exec "$0.player" "$@""#,
        );
        fs::write(f.root.join("explicit.toml"), "[roles]\n").unwrap();
        let run = || {
            f.role_command("follow", &request)
                .env("HGL_AI_HOST_FILE", "env.toml")
                .args(["--host-file", "explicit.toml"])
                .output()
                .unwrap()
        };
        let interrupted = run();
        assert_eq!(
            interrupted.status.signal(),
            Some(libc::SIGKILL),
            "{interrupted:?}"
        );
        // The Git shim inherits the claim and can outlive the killed Roles process.
        {
            let path = f.root.join("state/hgl-ai/roles/host-a=demo=12.lock");
            let claim = fs::File::open(path).unwrap();
            claim.lock().unwrap();
        }
        let remote_before_retry = f.git.run(&f.forge, ["rev-parse", "q12-fix"]).unwrap();
        assert_eq!(remote_before_retry.trim() == head, crash == NOT_DONE);
        let output = run();
        assert!(output.status.success(), "{output:?}");
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        let remote = f.git.run(&f.forge, ["rev-parse", "q12-fix"]).unwrap();
        assert_eq!(result, json!({"outcome":"pushed","head":remote.trim()}));
        assert_eq!(
            fs::read_to_string(f.root.join("hits"))
                .unwrap()
                .lines()
                .count(),
            if crash == DONE { 1 } else { 2 }
        );
        assert!(f.run.runs().is_empty() && f.cap.runs().is_empty());
        assert_eq!(f.free.runs().len(), 1);
        assert_eq!(f.at(&["status", "--porcelain"]), "");
        let work = read(place.join("work.json"));
        assert!(work["active"].is_null() && work["ready"].is_null() && work["pending"].is_null());
    }
}
