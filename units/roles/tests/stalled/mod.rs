//! hgl-ai#4781: from a state that no turn gets past, by the way that its text names, to
//! the work going on.
use super::*;

const REMOVE: &str = "`hgl-ai bridge override tree remove host-a=demo=12 --reason TEXT`";
const ASSIGN: &str = "`hgl-ai coordinator override step demo#12 assign --reason TEXT`";
const REOPEN: &str = "`hgl-ai tree reopen host-a=demo=12 --reason TEXT`";

impl Fixture {
    fn by_hand(&self, args: &[&str]) {
        self.git.run(&self.src, args).unwrap();
    }

    /// The place as tree makes it once it was removed and opened again: a clean checkout at
    /// `head`, which the forge has, and no journal.
    fn made_anew(&self, head: &str) {
        fs::remove_file(self.src.parent().unwrap().join("work.json")).unwrap();
        self.by_hand(&["reset", "-q", "--hard", head]);
        self.by_hand(&["clean", "-q", "-f", "-d"]);
        fs::write(self.root.join("task-main"), head).unwrap();
    }
}

fn next() -> Value {
    let mut j = assign();
    j["turn_id"] = json!("20261219T110000Z-host-a-impl-demo-12-1-2");
    j
}

#[test]
fn a_debt_is_paid_from_a_place_made_anew_once_the_forge_has_its_commit() {
    // The operator pushed the saved commit alone, or with one more on it.
    for more in [false, true] {
        let f = Fixture::new();
        let base = f.head();
        let hook = f.forge.join("hooks/pre-receive");
        script(&hook, "exit 1");
        let first = f.turn(&assign());
        assert_eq!(first["round_end"]["pushed"], false, "{first}");
        let owed = f.head();
        fs::remove_file(hook).unwrap();
        let mut alone =
            contract("roles/cmd.roles.turn.v2.examples/ok/round-end-alone.json")["request"].take();
        alone["owed"] = json!({"turn":"evt-first","committed":owed});

        // Until then the debt stays, and the text says how to go on.
        f.made_anew(&base);
        let r = f.turn(&alone);
        assert_eq!(r["outcome"], "failed", "{r}");
        assert_eq!(r["owed_end"]["pushed"], false);
        names(&r, "lacks", &[REMOVE, REOPEN, "submodule"]);

        f.by_hand(&["reset", "-q", "--hard", &owed]);
        if more {
            f.by_hand(&["commit", "-q", "--allow-empty", "-m", "by hand"]);
        }
        let tip = f.head();
        f.by_hand(&["push", "-q", "origin", "HEAD:refs/heads/q12-fix"]);
        f.made_anew(&tip);
        let r = f.turn(&alone);
        assert_eq!(r["outcome"], "clean", "{r}");
        let end = &r["owed_end"];
        assert_eq!(
            (&end["turn"], &end["head"], &end["committed"]),
            (&json!("evt-first"), &json!(owed), &json!(owed))
        );
        assert_eq!(end["pushed"], true, "{r}");
        assert_eq!(f.head(), tip);
        assert_eq!(f.run.runs().len(), 1);

        // The bridge has the debt as paid, and the next note's turn does its work.
        let r = f.turn(&next());
        assert_eq!(r["outcome"], "clean", "{r}");
        assert_eq!(r["record"]["start_head"], tip);
        f.pushed(&r);
        assert_eq!(f.run.runs().len(), 2);
    }
}

/// A note's turn takes the debt up before the bridge had it paid alone. The new journal does
/// not name the writer, which the bridge asks for, so the turn pays and does no more.
#[test]
fn a_note_that_meets_the_debt_in_a_new_place_pays_it_and_says_how_to_go_on() {
    let f = Fixture::new();
    f.pushed(&f.turn(&assign()));
    let head = f.head();
    f.made_anew(&head);
    let mut j = next();
    j["owed"] = json!({"turn":"evt-first","committed":head});
    let (r, _) = f.bound(&j, |p| panic!("{p}"));
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["owed_end"]["pushed"], true);
    names(&r, "does not name the turn", &["is paid", ASSIGN]);
    j.as_object_mut().unwrap().remove("owed");
    let (r, _) = f.bound(&j, prepared::accept);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
}

#[test]
fn a_writers_own_blocked_round_end_names_the_way() {
    let f = Fixture::new();
    f.adaptor("git -C \"$9\" checkout -q --detach\nexec run/program \"$@\"");
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["round_end"]["pushed"], false);
    names(&r, "HEAD is detached", &[REMOVE, REOPEN]);
}

#[test]
fn a_make_that_tree_refuses_names_the_way_for_its_reason() {
    let f = Fixture::new();
    let refuse = |code: &str, error: &str| {
        let answer = json!({"code":code,"error":error}).to_string();
        fs::write(f.root.join("make-answer"), answer).unwrap();
    };
    let off = "HEAD is on branch side, not the tree's own q12-fix";
    refuse("not-clean", off);
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    names(&r, "HEAD is on branch side", &[REMOVE, REOPEN]);

    // A tree at another branch than the request's is set to it, and loses nothing.
    let other = "requested branch differs from the working tree";
    refuse("not-clean", other);
    let mut j = assign();
    j["create"] = json!({"kind":"implement","title":"Fix","branch":"q12-other",
        "delivery":{"seq":1,"stream_created":1}});
    let set = "`hgl-ai bridge override tree set-branch host-a=demo=12 q12-other --reason TEXT`";
    names(&f.turn(&j), other, &[set]);

    // No way gets past what only the request has wrong.
    refuse("bad-request", "invalid create");
    assert_eq!(f.turn(&assign())["why"], "invalid create");
    assert!(f.run.runs().is_empty());

    fs::remove_file(f.root.join("make-answer")).unwrap();
    f.pushed(&f.turn(&assign()));
}

#[test]
fn a_journal_that_cannot_be_read_names_the_way_to_a_new_place() {
    let f = Fixture::new();
    f.pushed(&f.turn(&assign()));
    let head = f.head();
    // No JSON, and no text at all.
    for bytes in [&b"{"[..], &b"\xff\xfe"[..]] {
        fs::write(f.src.parent().unwrap().join("work.json"), bytes).unwrap();
        let r = f.turn(&next());
        assert_eq!(r["outcome"], "prep-failed", "{r}");
        names(
            &r,
            "the journal work.json cannot be read",
            &[REMOVE, REOPEN],
        );
    }
    assert_eq!(f.run.runs().len(), 1);

    // Removed, tree refuses the task until the place is opened again. It says the same to a
    // turn of an earlier life, whose place `reopen` finds there.
    f.tree.answer("removed.json").unwrap();
    let r = f.turn(&next());
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    let drop = "`hgl-ai bridge override drop NOTE --at REVISION --reason TEXT`";
    names(&r, "removed", &[REOPEN, "`not-removed`", drop, ASSIGN]);

    f.tree.answer("implement.json").unwrap();
    f.made_anew(&head);
    let r = f.turn(&next());
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_eq!(f.run.runs().len(), 2);
}
