//! hgl-ai#4378: the operator's way past a release test or a check that is itself at fault.
use super::prepared::{accept, refuse};
use super::*;

const PR: u64 = 40;

impl Fixture {
    /// The turn that the bridge's `ready` override starts at HEAD: the contract's example,
    /// for this fixture's task.
    pub fn overrides(&self) -> Value {
        let mut j =
            contract("roles/cmd.roles.turn.v3.examples/ok/ready-override.json")["request"].take();
        for part in ["seat", "target", "override"] {
            j[part]["issue"] = json!(12);
        }
        j["override"]["head"] = json!(self.head());
        j
    }
    pub fn pull(&self, head: &str) {
        let name = format!("refs/pull/{PR}/head");
        self.git
            .run(&self.forge, ["update-ref", &name, head])
            .unwrap();
    }
}

/// A turn that pushed its work. `pr`: its note named the task's pull request.
fn worked(pr: bool) -> Fixture {
    let f = Fixture::new();
    let mut j = assign();
    if pr {
        j["notes"][0]["note"]["env"]["about"]["pr"] = json!(PR);
    }
    f.pushed(&f.turn(&j));
    f
}

#[test]
fn an_override_makes_the_ready_of_its_head_without_a_model() {
    for pr in [false, true] {
        let f = worked(pr);
        f.pull(&f.head());
        let j = f.overrides();
        // Nothing goes out before the bridge's yes.
        let (r, _) = f.bound(&j, refuse);
        assert_eq!(r["outcome"], "prep-failed", "{r}");
        assert_eq!(r["messages"], json!([]));

        let (r, p) = f.bound(&j, accept);
        assert_eq!(
            p.unwrap(),
            json!({"turn_id":j["turn_id"],"binding":1,"writes":false,"start_head":f.head(),
                "session":"none"})
        );
        assert_eq!(r["outcome"], "clean", "{r}");
        assert_eq!(r["messages"].as_array().unwrap().len(), 1, "{r}");
        let ready = find(&r, "evt.roles.ready").unwrap();
        let mut about = json!({"repo":"demo","issue":12,"head":f.head()});
        if pr {
            about["pr"] = json!(PR);
        }
        assert_eq!(ready["about"], about);
        let body = &ready["body"];
        assert_eq!(body["override"], j["override"]["request"]);
        assert_eq!(
            (&body["branch"], &body["headline"]),
            (&json!("q12-fix"), &json!("Sooner."))
        );
        let text = body["text"].as_str().unwrap();
        for part in ["set the release tests aside", "req-2495-7c1e", "done"] {
            assert!(text.contains(part), "{part}: {text}");
        }
        assert!(!text.contains("passed on build"), "{text}");
        assert_eq!(f.run.runs().len(), 1);
    }
}

#[test]
fn an_override_rechecks_the_review_limits() {
    let f = worked(true);
    f.pull(&f.head());
    f.host_file("[roles]\n[seat-codex]\nmax_prompt_chars = 10\n");
    let result = f.while_held_with(
        &f.overrides(),
        &prepared::ARGS,
        |bridge| {
            assert!(prepared::serve(bridge, accept).is_some());
            review_rules(bridge, "host-a");
        },
        |_| panic!("a model ran"),
    );
    assert!(find(&result, "evt.roles.ready").is_none(), "{result}");
    refused_ready(&f, &result, "10 characters");
    names(
        &result,
        "The review diff is",
        &["10 characters", "Split the change"],
    );
    assert_eq!(f.run.runs().len(), 1);
}

#[test]
fn an_override_makes_no_ready_where_its_head_is_not_the_one_everywhere() {
    let f = worked(true);
    let (head, j) = (f.head(), f.overrides());
    let git = |args: &[&str]| f.git.run(&f.src, args).unwrap();
    let refused = |j: &Value, why: &str| {
        let (r, p) = f.bound(j, |p| panic!("{p}"));
        assert_eq!(p, None);
        assert_eq!(r["outcome"], "failed", "{r}");
        assert_eq!(r["messages"], json!([]));
        let told = r["failure"]["why"].as_str().unwrap();
        assert!(told.contains(why), "{why}: {told}");
    };
    // The pull request.
    refused(&j, "no head of pull request 40");
    f.pull(git(&["rev-parse", "HEAD^"]).trim());
    refused(&j, "pull request 40 is at");
    f.pull(&head);
    // The tree.
    fs::write(f.src.join("left"), "over").unwrap();
    refused(&j, "uncommitted change");
    fs::remove_file(f.src.join("left")).unwrap();
    // The branch on the forge.
    let branch = "refs/heads/q12-fix";
    f.git
        .run(&f.forge, ["update-ref", branch, &format!("{head}^")])
        .unwrap();
    refused(&j, "is not the pushed head");
    f.git.run(&f.forge, ["update-ref", branch, &head]).unwrap();
    // The checkout.
    git(&["commit", "-q", "--allow-empty", "-m", "later"]);
    refused(&j, "the override names");
    assert_eq!(f.run.runs().len(), 1);
}

#[test]
fn an_open_question_holds_an_override_too() {
    let f = worked(false);
    let mut j = f.overrides();
    j["handoff"] = json!({"revision":1,"record":{"role":{
        "turn":"20261219T100000Z-host-a-impl-demo-12-1-1","head":f.head(),
        "asked":["q-0123abcd"]}}});
    let r = f.turn(&j);
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["messages"], json!([]));
    let why = r["failure"]["why"].as_str().unwrap();
    for part in [
        "q-0123abcd",
        "`hgl-ai thread override close ID --reason TEXT`",
        "`hgl-ai coordinator override step demo#12 assign --reason TEXT`",
    ] {
        assert!(why.contains(part), "{part}: {why}");
    }
    // Answered, withdrawn or closed, it is no more in the list.
    j["handoff"]["record"]["role"]["asked"] = json!([]);
    assert!(find(&f.turn(&j), "evt.roles.ready").is_some());
}
