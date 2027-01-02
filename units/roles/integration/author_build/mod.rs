//! hgl-ai#7356: an implementor asks for a build of its change before the work is done.
use super::*;

const RECIPE: &str = "[[step]]\nname = \"fmt\"\nrun = \"true\"\n\
    [[step]]\nname = \"compile\"\nrun = \"true\"\n\
    [[step]]\nname = \"slow\"\nrun = \"true\"\non = [\"main\"]\n\
    [[step]]\nname = \"night\"\nrun = \"true\"\non = [\"nightly\"]\n";
const TESTS: &str = "[[step]]\nname = \"unit\"\nrun = \"true\"\n";

/// Each request for a build in the result.
fn builds(r: &Value) -> Vec<&Value> {
    let all = r["messages"].as_array().unwrap().iter();
    all.filter(|m| m["kind"] == "req.builder.run").collect()
}

impl Fixture {
    /// An implementor that runs `text`, with the edit of `file` where there is a file `edits`.
    fn author(&self, text: &str) {
        fs::write(self.src.join("recipe.toml"), RECIPE).unwrap();
        fs::write(self.src.join("tests.toml"), TESTS).unwrap();
        fs::write(self.root.join("edits"), "").unwrap();
        self.author_text(text);
    }

    fn author_text(&self, text: &str) {
        script(
            &self.root.join("bin/seat-claude"),
            &format!(
                r#"
if [ "$1" = where ]; then exec location/program "$@"; fi
cat >prompt
if [ -f edits ]; then echo change >>"$9/file"; fi
env >run-env
{text}
exec run/program "$@"
"#
            ),
        );
    }

    /// The turn that brings the failed tests of `build`, which the author asked for.
    fn failed_tests(&self, build: &Value) -> Value {
        let mut j = self.ready_pass(
            &json!({"role":{"turn":assign()["turn_id"],
            "head":self.head(),"commits":[]}}),
            build,
        );
        let item = &mut j["notes"][0];
        item["matched"]["purpose"] = json!("iterate");
        item["matched"].as_object_mut().unwrap().remove("platform");
        let body = &mut item["note"]["body"];
        body["purpose"] = json!("iterate");
        body["kind"] = json!("custom");
        body["status"] = json!("fail");
        body["steps"] = json!([{"name":"unit","status":"fail"}]);
        j["handoff"]["record"]["role"]["asked"] = json!(["evt-ready"]);
        j["binding"]["session"] = json!("continued");
        j
    }
}

#[test]
fn an_author_s_turn_ends_with_one_build_of_the_pushed_head() {
    let f = Fixture::new();
    f.settings("[roles]\nauthor_cargo = { demo = false }\n");
    f.author(
        r#"
if hgl-ai roles run-build --tests other >no-test 2>&1; then exit 1; fi
hgl-ai roles run-build --tests unit --json >ack
if hgl-ai roles run-build >no-second 2>&1; then exit 1; fi
if hgl-ai note send --kind ready --headline Sooner. --body done >no-ready 2>&1; then exit 1; fi
"#,
    );
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    let [build] = builds(&r)[..] else {
        panic!("{r}");
    };
    let body = &build["body"];
    assert_eq!(body["purpose"], "iterate");
    assert_eq!(body["head"], f.head());
    assert_eq!(body["test"], json!({"steps":["unit"],"times":1}));
    assert_eq!(build["about"]["head"], f.head());
    assert!(find(&r, "evt.roles.ready").is_none(), "{r}");
    assert_eq!(read(f.root.join("ack"))["deferred"], true);
    let said = |file: &str| fs::read_to_string(f.root.join(file)).unwrap();
    assert!(said("no-test").contains("no step other"));
    for file in ["no-second", "no-ready"] {
        assert!(said(file).contains("asked for its build already"), "{file}");
    }
    // The repository is switched off.
    assert!(!said("run-env").contains("CARGO_"));
    assert!(!f.root.join("work/demo-12/tmp/author-cargo").exists());
    assert!(said("prompt").contains("hgl-ai roles run-build --tests A,B"));

    // Its answer starts a turn of the model. The same ask at that commit sends nothing.
    let id = body["id"].clone();
    let req = f.failed_tests(&id);
    fs::remove_file(f.root.join("edits")).unwrap();
    f.author_text("if hgl-ai roles run-build --tests unit >again 2>&1; then exit 1; fi");
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(builds(&r).is_empty(), "{r}");
    let id = id.as_str().unwrap();
    let again = said("again");
    assert!(again.contains(id) && again.contains("fail"), "{again}");
    let prompt = said("prompt");
    assert!(prompt.contains(&format!("run-build` is {id}")), "{prompt}");
    // Without tests it is another ask, of the build steps alone. The role names each
    // step of the platform, and the builder skips `slow` and `night` for their `on`. It would
    // take the request without `steps` too, and run the same on the same platform and processor.
    // An empty list it refuses, so `test` is absent.
    f.author_text("hgl-ai roles run-build >ack");
    let mut req = req;
    req["turn_id"] = json!("20261219T120000Z-host-a-impl-demo-12-1-3");
    let r = f.turn(&req);
    let [build] = builds(&r)[..] else {
        panic!("{r}");
    };
    assert_eq!(
        build["body"]["steps"],
        json!(["fmt", "compile", "slow", "night"])
    );
    assert!(build["body"].get("test").is_none());
    assert!(build["body"].get("worktree_trigger").is_none());
}

/// hgl-ai#8521
#[test]
fn an_author_runs_its_tests_at_an_earlier_commit_and_the_ready_says_the_result() {
    let f = Fixture::new();
    let main = f.head();
    f.author("true");
    let r = f.turn(&assign());
    f.pushed(&r);
    let tests = f.head();

    // The repair goes onto the tests in the turn that asks.
    f.author_text(&format!(
        r#"
if hgl-ai roles run-build --at {main} --tests unit >no-tests 2>&1; then exit 1; fi
if hgl-ai roles run-build --at {tests} >no-names 2>&1; then exit 1; fi
if hgl-ai roles run-build --at 0123456789 --tests unit >no-commit 2>&1; then exit 1; fi
hgl-ai roles run-build --at {} --tests unit --json >ack
"#,
        &tests[..10]
    ));
    let mut req = assign();
    req["turn_id"] = json!("20261219T110000Z-host-a-impl-demo-12-1-2");
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
    assert_ne!(f.head(), tests);
    let [build] = builds(&r)[..] else {
        panic!("{r}");
    };
    let body = &build["body"];
    assert_eq!(body["head"], tests);
    assert_eq!(build["about"]["head"], tests);
    assert_eq!(body["purpose"], "iterate");
    assert_eq!(body["tree"], "host-a=demo=12=test");
    assert_eq!(read(f.root.join("ack"))["at"], tests);
    let said = |file: &str| fs::read_to_string(f.root.join(file)).unwrap();
    // The commit where the branch left main has no such tests.
    assert!(said("no-tests").contains("no tests.toml"));
    assert!(said("no-names").contains("name them with --tests"));
    assert!(said("no-commit").contains("no one commit"));

    let mut req = f.failed_tests(&body["id"]);
    req["turn_id"] = json!("20261219T120000Z-host-a-impl-demo-12-1-3");
    req["handoff"]["record"]["role"]["turn"] = json!("20261219T110000Z-host-a-impl-demo-12-1-2");
    let item = &mut req["notes"][0];
    item["matched"]["head"] = json!(tests);
    item["note"]["env"]["about"]["head"] = json!(tests);
    item["note"]["body"]["head"] = json!(tests);
    fs::remove_file(f.root.join("edits")).unwrap();
    f.author_text("hgl-ai note send --kind ready --headline Sooner. --body done >ready-ack");
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    let result = format!("at an earlier commit of the branch, and not at its head ({tests})");
    assert!(said("prompt").contains(&result));
    let [build] = builds(&r)[..] else {
        panic!("{r}");
    };
    assert_eq!(build["body"]["purpose"], "ready");
    assert_eq!(build["body"]["head"], f.head());
    let kept = read(f.root.join("work/demo-12/work.json"));
    let text = kept["ready"][1].as_str().unwrap();
    assert!(text.starts_with("done") && text.contains(&result), "{text}");
}

/// hgl-ai#8521: `--at` the head itself is the usual build, and the turn says so as the round
/// end does.
#[test]
fn the_head_named_as_an_earlier_commit_is_the_usual_build() {
    let f = Fixture::new();
    f.author("true");
    f.pushed(&f.turn(&assign()));
    let head = f.head();
    fs::remove_file(f.root.join("edits")).unwrap();
    f.author_text(&format!(
        "hgl-ai roles run-build --at {head} --tests unit >ack"
    ));
    let mut req = assign();
    req["turn_id"] = json!("20261219T110000Z-host-a-impl-demo-12-1-2");
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(f.head(), head);
    let [build] = builds(&r)[..] else {
        panic!("{r}");
    };
    assert_eq!(build["body"]["head"], head);
    assert!(build["body"].get("tree").is_none(), "{build}");
    let said = |file: &str| fs::read_to_string(f.root.join(file)).unwrap();
    let ack = said("ack");
    assert!(
        ack.contains(&format!("Build of commit {head} deferred")),
        "{ack}"
    );

    // Its answer is one of the head, so the same ask is refused in the turn.
    let mut req = f.failed_tests(&build["body"]["id"]);
    req["turn_id"] = json!("20261219T120000Z-host-a-impl-demo-12-1-3");
    req["handoff"]["record"]["role"]["turn"] = json!("20261219T110000Z-host-a-impl-demo-12-1-2");
    f.author_text(&format!(
        "if hgl-ai roles run-build --at {head} --tests unit >again 2>&1; then exit 1; fi"
    ));
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert!(builds(&r).is_empty(), "{r}");
    assert!(said("again").contains("has answered already"));
}

/// hgl-ai#8521: a merged side branch can have commits from before the task left main.
#[test]
fn a_side_branch_s_older_commit_is_not_one_of_the_branch() {
    let f = Fixture::new();
    let git = |args: &[&str]| f.git.run(&f.src, args).unwrap().trim().to_owned();
    let side = git(&["commit-tree", "HEAD^{tree}", "-p", "HEAD", "-m", "side"]);
    git(&["commit", "-q", "--allow-empty", "-m", "main goes on"]);
    let fork = f.head();
    git(&["push", "-q", "origin", "HEAD:main"]);
    git(&["fetch", "-q", "origin", "main:refs/remotes/origin/main"]);
    git(&["merge", "-q", "--no-ff", "-m", "take the side in", &side]);
    f.author(&format!(
        "if hgl-ai roles run-build --at {side} --tests unit >refused 2>&1; then exit 1; fi"
    ));
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    let why = fs::read_to_string(f.root.join("refused")).unwrap();
    assert!(
        why.contains(&format!("left main, which is {fork}")),
        "{why}"
    );
}

/// hgl-ai#7867
#[test]
fn an_author_names_a_build_step_that_only_main_runs() {
    let f = Fixture::new();
    f.author(
        r#"
if hgl-ai roles run-build --steps night >no-step 2>&1; then exit 1; fi
hgl-ai roles run-build --steps slow --tests unit >ack
"#,
    );
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "clean", "{r}");
    let [build] = builds(&r)[..] else {
        panic!("{r}");
    };
    let body = &build["body"];
    assert_eq!(body["head"], f.head());
    assert_eq!(body["steps"], json!(["slow"]));
    assert_eq!(body["worktree_trigger"], "manual");
    assert_eq!(body["test"], json!({"steps":["unit"],"times":1}));
    let why = fs::read_to_string(f.root.join("no-step")).unwrap();
    assert!(why.contains("refuses night (on: nightly;"), "{why}");
}

#[test]
fn a_refused_push_asks_for_no_build() {
    let f = Fixture::new();
    f.author("hgl-ai roles run-build --tests unit >ack");
    let hook = f.forge.join("hooks/pre-receive");
    fs::create_dir_all(hook.parent().unwrap()).unwrap();
    script(&hook, "exit 1");
    let r = f.turn(&assign());
    assert_eq!(r["round_end"]["pushed"], false, "{r}");
    names(&r, "push refused", &[]);
    assert!(builds(&r).is_empty(), "{r}");
}

#[test]
fn a_failed_run_asks_for_no_build() {
    let f = Fixture::new();
    f.author("hgl-ai roles run-build --tests unit >ack\nexit 3");
    let r = f.turn(&assign());
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["round_end"]["pushed"], true, "{r}");
    let ack = fs::read_to_string(f.root.join("ack")).unwrap();
    assert!(ack.contains("deferred"), "{ack}");
    assert!(builds(&r).is_empty(), "{r}");
}
