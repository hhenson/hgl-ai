//! hgl-ai#4781: from a state that no turn gets past, by the way that its text names, to
//! the work going on.
use super::*;

const REMOVE: &str = "`hgl-ai bridge override tree remove host-a=demo=12 --reason TEXT`";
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
        let why = r["failure"]["why"].as_str().unwrap();
        for part in [REMOVE, REOPEN] {
            assert!(why.contains(part), "{part}: {why}");
        }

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

#[test]
fn a_journal_that_cannot_be_read_names_the_way_to_a_new_place() {
    let f = Fixture::new();
    f.pushed(&f.turn(&assign()));
    let head = f.head();
    fs::write(f.src.parent().unwrap().join("work.json"), "{").unwrap();
    let r = f.turn(&next());
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    let why = r["why"].as_str().unwrap();
    for part in [REMOVE, REOPEN] {
        assert!(why.contains(part), "{part}: {why}");
    }
    assert_eq!(f.run.runs().len(), 1);

    // Removed, tree refuses the task until the place is opened again.
    f.tree.answer("removed.json").unwrap();
    let r = f.turn(&next());
    assert_eq!(r["outcome"], "prep-failed", "{r}");
    let why = r["why"].as_str().unwrap();
    assert!(why.contains(REOPEN), "{why}");

    f.tree.answer("implement.json").unwrap();
    f.made_anew(&head);
    let r = f.turn(&next());
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_eq!(f.run.runs().len(), 2);
}
