//! hgl-ai#3794: a later round is a delta although main moved.
use super::*;

const TEN: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n";

/// A change of `file` and `shared` that was reviewed at `earlier` on main `old`.
struct Reviewed {
    f: Fixture,
    old: String,
    earlier: String,
}

impl Reviewed {
    fn new() -> Self {
        let f = Fixture::reviewer();
        let r = Self {
            old: String::new(),
            earlier: String::new(),
            f,
        };
        r.git(&["reset", "-q", "--hard", r.task_main().as_str()]);
        r.commit("shared", TEN);
        let old = r.land();
        r.commit("shared", &TEN.replace("1\n2\n", "one\n2\n"));
        r.commit("file", "first\nwrong\n");
        let earlier = r.f.head();
        Self { old, earlier, ..r }
    }
    fn git(&self, args: &[&str]) -> String {
        self.f.git.run(&self.f.src, args).unwrap()
    }
    fn task_main(&self) -> String {
        fs::read_to_string(self.f.root.join("task-main")).unwrap()
    }
    fn commit(&self, file: &str, text: &str) {
        fs::write(self.f.src.join(file), text).unwrap();
        self.git(&["add", file]);
        self.git(&["commit", "-qm", file]);
    }
    /// HEAD is main now, on the forge too.
    fn land(&self) -> String {
        self.git(&["push", "-q", "origin", "HEAD:main"]);
        fs::write(self.f.root.join("task-main"), self.f.head()).unwrap();
        self.f.head()
    }
    /// Another author's change of `file` on main, from where the branch began.
    fn main_moves(&self, file: &str, text: &str) -> String {
        self.git(&["checkout", "-q", "--detach", &self.old]);
        self.commit(file, text);
        let main = self.land();
        self.git(&["checkout", "-q", "q12-fix"]);
        main
    }
    /// The prompt of the second round at HEAD, with the first one on `main`.
    fn second(&self, main: &str, stamp: &[(&str, Value)]) -> String {
        let f = &self.f;
        self.git(&["push", "-q", "--force", "origin", "q12-fix"]);
        let mut req = f.review("review", "clean");
        let review = &mut req["notes"][0]["note"]["body"]["review"];
        *review = json!({"round":2,"earlier":self.earlier,"earlier_scope":[main,null]});
        let mut receipt = read(f.root.join("receipt"));
        for (key, value) in stamp {
            review[key] = value.clone();
            if *key == "review_base" {
                receipt[key] = value.clone();
            }
        }
        fs::write(f.root.join("receipt"), receipt.to_string()).unwrap();
        f.checked_review(&req, "clean");
        fs::read_to_string(f.root.join("prompt")).unwrap()
    }
}

fn whole(prompt: &str) -> bool {
    let whole = prompt.contains("whole assigned diff");
    assert_ne!(whole, prompt.contains("Do not review the rest"), "{prompt}");
    // The line that the author did not touch since the round before.
    assert_eq!(whole, prompt.contains("+one\n"), "{prompt}");
    whole
}

#[test]
fn a_fix_is_all_that_is_shown_when_main_moved() {
    for takes_main in [false, true] {
        let r = Reviewed::new();
        let main = r.main_moves("shared", &TEN.replace("10\n", "landed\n"));
        if takes_main {
            r.git(&["merge", "-q", "--no-edit", &main]);
        }
        r.commit("file", "first\nright\n");
        let prompt = r.second(&r.old, &[]);
        assert!(!whole(&prompt));
        assert!(
            prompt.contains("-wrong\n+right\n") && !prompt.contains("+landed"),
            "{prompt}"
        );
        let moved = format!("Main moved from {} to {main}", r.old);
        assert!(prompt.contains(&moved), "{prompt}");
        assert!(prompt.contains("in the checkout:\n- shared\nCheck each"));
        assert!(!prompt.contains("It is empty"));

        // The same main in both rounds, which only the later head has.
        let prompt = r.second(&main, &[]);
        assert!(!whole(&prompt));
        assert!(prompt.contains("+right\n") && !prompt.contains("+landed"));
        let took = format!("The branch took in main at {main}");
        assert_eq!(prompt.contains(&took), takes_main);
        let heads = format!("`git diff {} {}`", r.earlier, r.f.head());
        assert_eq!(prompt.contains(&heads), !takes_main);
        assert!(!prompt.contains("Main changed these files"));
    }
}

#[test]
fn a_head_that_only_took_in_main_is_an_empty_delta() {
    let r = Reviewed::new();
    let main = r.main_moves("landed", "landed\n");
    r.git(&["merge", "-q", "--no-edit", &main]);
    let prompt = r.second(&r.old, &[]);
    assert!(!whole(&prompt));
    assert!(
        prompt.contains("the author changed nothing and only took in main"),
        "{prompt}"
    );
    assert!(!prompt.contains("+landed") && !prompt.contains("Main changed these files"));
}

#[test]
fn a_conflict_or_another_scope_shows_the_whole_change() {
    let r = Reviewed::new();
    let first = r.old.clone();
    r.commit("file", "first\nright\n");
    for (key, value) in [
        ("earlier_scope", Value::Null),
        ("earlier_scope", json!([first])),
        ("earlier_scope", json!(["f".repeat(40), null])),
        ("earlier_scope", json!(["--output=x", null])),
        ("review_base", json!(first)),
    ] {
        assert!(whole(&r.second(&first, &[(key, value)])), "{key}");
    }
    // Both heads conflict with the main that moved. Then the author settles it, and only
    // the earlier one does.
    let main = r.main_moves("shared", &TEN.replace("1\n2\n", "uno\n2\n"));
    assert!(whole(&r.second(&first, &[])));
    r.f.git
        .output(&r.f.src, ["merge", "-q", "--no-edit", &main])
        .unwrap();
    r.commit("shared", &TEN.replace("1\n2\n", "one\n2\n"));
    assert!(whole(&r.second(&first, &[])));
}
