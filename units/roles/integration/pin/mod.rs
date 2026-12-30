//! hgl-ai#3100: the pin updater's turn, with real Git and no model.
use super::prepared::accept;
use super::*;

pub const AT: &str = "a1b2c3d4e5f60718293a4b5c6d7e8f9011223344";
pub const WANT: &str = "2c2d6c6fe25b39721abd419a26d0e02e56d000b6";
const SECOND: &str = "20261219T110000Z-host-a-pin-demo-12-1-2";

/// The contract's request, for the task that the played tree has.
pub fn pin() -> Value {
    let mut v = contract("roles/cmd.roles.turn.v3.examples/ok/pin-worker.json")["request"].take();
    v["turn_id"] = json!("20261219T091000Z-host-a-pin-demo-12-1-1");
    for path in ["/seat", "/target", "/notes/0/note/env/about"] {
        let task = v.pointer_mut(path).unwrap();
        task["repo"] = json!("demo");
        task["issue"] = json!(12);
    }
    v
}

impl Fixture {
    fn sh(&self, args: &[&str]) -> String {
        self.git.run(&self.src, args).unwrap().trim_end().to_owned()
    }

    /// The tree has a submodule at `vendor/demo` and one that no note names.
    pub fn pinned() -> Self {
        let f = Self::new();
        for path in ["vendor/demo", "vendor/other"] {
            let info = format!("160000,{AT},{path}");
            f.sh(&["update-index", "--add", "--cacheinfo", &info]);
            // As a checkout leaves it.
            fs::create_dir_all(f.src.join(path)).unwrap();
        }
        f.sh(&["commit", "-qm", "submodules"]);
        f
    }

    pub fn gitlink(&self, path: &str) -> String {
        self.sh(&["rev-parse", &format!("HEAD:{path}")])
    }

    /// The paths that the head commit changed.
    fn changed(&self) -> String {
        self.sh(&["diff-tree", "--no-commit-id", "--name-only", "-r", "HEAD"])
    }

    /// The turn says nothing.
    fn quiet(&self, r: &Value) {
        assert_eq!(r["messages"], json!([]), "{r}");
        self.no_model(r);
    }

    /// The turn sends the contract's Ready at HEAD, and nothing else.
    fn readied(&self, r: &Value) {
        let example = contract("roles/cmd.roles.turn.v3.examples/ok/pin-worker-ready.json");
        let mut sent = example["result"]["messages"].clone();
        let (about, head) = (sent[0]["about"].take(), self.head());
        let text = sent[0]["body"]["text"].as_str().unwrap();
        let text = text
            .replace("app#17", "demo#12")
            .replace(about["head"].as_str().unwrap(), &head);
        sent[0]["body"] = json!({"text":text,"branch":"q12-fix"});
        sent[0]["about"] = json!({"repo":"demo","issue":12,"head":head});
        assert_eq!(r["messages"], sent, "{r}");
        self.no_model(r);
    }

    /// No seat adaptor and no cap.
    fn no_model(&self, r: &Value) {
        assert!(r.get("run").is_none());
        assert!(self.location.runs().is_empty() && self.cap.runs().is_empty());
        assert_eq!(r["record"]["family"], Value::Null);
        for key in ["account", "model", "runtime"] {
            assert!(r["record"].get(key).is_none(), "{key}: {r}");
        }
    }
}

#[test]
fn a_pin_is_one_commit_of_its_path_alone_and_a_replay_makes_none() {
    let f = Fixture::pinned();
    let start = f.head();
    let (r, prepared) = f.bound(&pin(), accept);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.readied(&r);
    f.pushed(&r);
    assert_eq!(
        prepared.unwrap(),
        json!({"turn_id":pin()["turn_id"],"binding":1,"writes":true,"start_head":start,"session":"none"})
    );
    assert_eq!(f.sh(&["rev-parse", "HEAD^"]), start);
    assert_eq!(f.changed(), "vendor/demo");
    assert_eq!(f.gitlink("vendor/demo"), WANT);
    assert_eq!(
        f.sh(&["log", "-1", "--format=%B"]).trim_end(),
        "Pin demo at 2c2d6c6f\n\ndemo main at 2c2d6c6f in vendor/demo.\n\n\
         Hgl-Ai-Seat: pin-demo#12\nHgl-Ai-Task: demo#12"
    );
    assert_eq!(r["round_end"]["commits"], json!([f.head()]));
    assert_eq!(
        (&r["record"]["can_write"], &r["record"]["start_head"]),
        (&json!(true), &json!(start))
    );

    // The same note again, with its old `have`.
    let mut again = pin();
    again["turn_id"] = json!(SECOND);
    again["handoff"] = json!({"revision":1,"record":r["handoff"]});
    let head = f.head();
    let r = f.turn(&again);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.readied(&r);
    f.pushed(&r);
    assert_eq!(f.head(), head);
    assert_eq!(r["round_end"]["commits"], json!([]));
    assert_eq!(r["record"]["can_write"], false);
}

#[test]
fn a_pin_s_commit_does_not_depend_on_the_submodule_s_directory() {
    for state in ["empty", "missing", "at another commit"] {
        let f = Fixture::pinned();
        for path in ["vendor/demo", "vendor/other"] {
            let dir = f.src.join(path);
            match state {
                "missing" => fs::remove_dir(&dir).unwrap(),
                "at another commit" => {
                    f.git.run(&dir, ["init", "-q"]).unwrap();
                    let commit = ["commit", "-q", "--allow-empty", "-m", "other"];
                    f.git.run(&dir, commit).unwrap();
                    // What a commit of everything would take.
                    assert!(!f.sh(&["diff", "--", path]).is_empty());
                }
                _ => {}
            }
        }
        let start = f.head();
        let r = f.turn(&pin());
        assert_eq!(r["outcome"], "clean", "{state}: {r}");
        f.readied(&r);
        assert_eq!(r["round_end"]["commits"], json!([f.head()]), "{state}");
        assert_eq!(f.sh(&["rev-parse", "HEAD^"]), start);
        assert_eq!(f.changed(), "vendor/demo", "{state}");
        let pins = (f.gitlink("vendor/demo"), f.gitlink("vendor/other"));
        assert_eq!(pins, (WANT.into(), AT.into()), "{state}");
        let forge = f.git.run(&f.forge, ["rev-parse", "q12-fix"]).unwrap();
        assert_eq!(forge.trim(), f.head());
    }
}

#[test]
fn a_pin_that_moved_or_a_tree_with_another_change_is_left_alone() {
    let f = Fixture::pinned();
    let head = f.head();
    let refused = |req: &Value, part: &str| {
        let (r, prepared) = f.bound(req, |p| panic!("asked: {p}"));
        assert_eq!(prepared, None);
        assert_eq!(r["outcome"], "failed", "{r}");
        f.quiet(&r);
        let why = r["failure"]["why"].as_str().unwrap();
        assert!(
            why.starts_with("no pin was set: ") && why.contains(part),
            "{why}"
        );
        assert!(r.get("round_end").is_none());
        assert_eq!(r["record"]["can_write"], false);
        assert_eq!(
            (f.head(), f.gitlink("vendor/demo")),
            (head.clone(), AT.into())
        );
    };
    let have = |sha: Value| {
        let mut req = pin();
        req["notes"][0]["note"]["body"]["have"][0]["sha"] = sha;
        req
    };
    refused(&have(json!("f".repeat(40))), AT);
    refused(&have(Value::Null), AT);
    // One pin that cannot be set keeps the other from it.
    let mut nowhere = pin();
    let wants = &mut nowhere["notes"][0]["note"]["body"]["want"];
    let mut none = wants[0].clone();
    none["path"] = json!("vendor");
    wants.as_array_mut().unwrap().push(none);
    refused(&nowhere, "vendor is no submodule");
    fs::write(f.src.join("left"), "over").unwrap();
    refused(&pin(), "changes of another writer");
    assert_eq!(f.sh(&["status", "--porcelain"]), "?? left");
    fs::remove_file(f.src.join("left")).unwrap();
    // Nothing is owed after any of them.
    let r = f.turn(&pin());
    assert_eq!(r["outcome"], "clean", "{r}");
    f.pushed(&r);
}

/// The dead turn's recovery is a pin's too: it takes nothing from the checkout.
#[test]
fn a_pin_turn_killed_before_its_commit_is_done_again() {
    let f = Fixture::pinned();
    let start = f.head();
    let (output, _) = f.asked(&pin(), |_, role| {
        role.kill();
        None
    });
    assert!(!output.status.success());
    for path in ["vendor/demo", "vendor/other"] {
        fs::remove_dir(f.src.join(path)).unwrap();
    }
    let mut next = pin();
    next["turn_id"] = json!(SECOND);
    next["owed"] = json!({"turn":"evt-first"});
    let (r, prepared) = f.bound(&next, accept);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.readied(&r);
    assert_eq!(r["owed_end"]["commits"], json!([]));
    assert_eq!(prepared.unwrap()["start_head"], start);
    assert_eq!(r["round_end"]["commits"], json!([f.head()]));
    assert_eq!(f.sh(&["rev-parse", "HEAD^"]), start);
    assert_eq!(f.changed(), "vendor/demo");
}

#[test]
fn a_pin_whose_push_was_refused_is_pushed_once_by_the_next_turn() {
    let f = Fixture::pinned();
    f.shut();
    let r = f.turn(&pin());
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["round_end"]["pushed"], false);
    f.quiet(&r);
    assert_eq!(r["handoff"]["role"]["owed"], true);
    assert_eq!(r["record"]["can_write"], true);
    let head = f.head();
    assert_eq!(f.gitlink("vendor/demo"), WANT);

    f.open();
    let mut next = pin();
    next["turn_id"] = json!(SECOND);
    next["handoff"] = json!({"revision":1,"record":r["handoff"]});
    next["owed"] = json!({"turn":"evt-first","refusal":"declined","committed":head});
    let (r, prepared) = f.bound(&next, accept);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.readied(&r);
    f.pushed(&r);
    assert_eq!(f.head(), head);
    assert_eq!(r["owed_end"]["pushed"], true);
    assert_eq!(prepared.unwrap()["checkpoint"]["committed"], json!(head));
}

#[test]
fn a_pin_that_main_has_already_sends_no_ready() {
    let f = Fixture::pinned();
    let info = format!("160000,{WANT},vendor/demo");
    f.sh(&["update-index", "--cacheinfo", &info]);
    f.sh(&["commit", "-qm", "landed"]);
    f.sh(&["push", "-q", "origin", "HEAD:main"]);
    let head = f.head();
    let r = f.turn(&pin());
    assert_eq!(r["outcome"], "clean", "{r}");
    f.quiet(&r);
    f.pushed(&r);
    assert_eq!(f.head(), head);
    assert_eq!(r["round_end"]["commits"], json!([]));
}

#[test]
fn a_ready_that_could_not_be_checked_is_sent_when_the_note_comes_again() {
    let f = Fixture::pinned();
    let forge = |args: &[&str]| f.git.run(&f.forge, args).unwrap().trim().to_owned();
    // Without a main there is nothing to compare with, and the push goes through.
    let main = forge(&["rev-parse", "main"]);
    forge(&["update-ref", "-d", "refs/heads/main"]);
    let r = f.turn(&pin());
    assert_eq!(r["outcome"], "failed", "{r}");
    f.quiet(&r);
    f.pushed(&r);
    let why = r["failure"]["why"].as_str().unwrap();
    assert!(why.contains("no Ready was sent"), "{why}");
    assert!(r["failure"].get("ready_refused").is_none(), "{r}");
    let head = f.head();

    forge(&["update-ref", "refs/heads/main", &main]);
    let mut again = pin();
    again["turn_id"] = json!(SECOND);
    again["handoff"] = json!({"revision":1,"record":r["handoff"]});
    let r = f.turn(&again);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.readied(&r);
    f.pushed(&r);
    assert_eq!(f.head(), head);
}

/// A second note can name the pull request that the first Ready got.
#[test]
fn a_later_ready_names_the_pull_request_of_its_note() {
    let f = Fixture::pinned();
    let mut req = pin();
    req["notes"][0]["note"]["env"]["about"]["pr"] = json!(40);
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    let (sent, head) = (&r["messages"][0], f.head());
    let about = json!({"repo":"demo","issue":12,"head":head,"pr":40});
    assert_eq!(sent["about"], about);
    let text = format!("[pin-updater] Ready: demo#40 at {head}.");
    assert_eq!(sent["body"]["text"], text);
}
