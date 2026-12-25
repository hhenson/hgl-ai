//! hgl-ai#5372: a test writer's turns, from the ask to the report. The bridge is played, and
//! tree gives a detached copy beside the task's own tree.
use super::prepared::{ARGS, TOKEN, Wake, accept};
use super::*;
use std::{net::TcpListener, thread};

const BUILD: &str = "20261218-164657-83181b";
const KEY: &str = "host-b=demo=12=test";
const ASK: &str = "evt-0035-7c1e";

fn copy_dir(f: &Fixture) -> PathBuf {
    f.root.join("work/demo-12-test")
}

/// A fixture whose tree has a test tree at the task's head, and whose agent runs `agent`.
fn fixture(agent: &str) -> Fixture {
    let f = Fixture::new();
    let src = copy_dir(&f).join("src");
    fs::create_dir_all(copy_dir(&f)).unwrap();
    let src = src.to_str().unwrap();
    f.git
        .run(&f.src, ["worktree", "add", "-q", "--detach", src, "HEAD"])
        .unwrap();
    let player = f.root.join("bin/hgl-ai");
    fs::rename(&player, player.with_extension("player")).unwrap();
    // `tree copy` and `tree free` answer for the test tree, and keep what they were asked.
    script(
        &player,
        r#"
if [ "$1" = tree ]; then
    echo "$2" >>tree-verbs
    cp "$4" "tree-$2"
    cat "$2-answer"
    exit 0
fi
exec "$0.player" "$@""#,
    );
    let made = json!({"key":KEY,"dir":copy_dir(&f),"reused":true,"file":{"repo":"demo",
        "issue":12,"base":"main","start":f.head(),"review":true,
        "created_at":"20261218T171000Z"}});
    fs::write(f.root.join("copy-answer"), made.to_string()).unwrap();
    let freed = json!({"key":KEY,"freed":true});
    fs::write(f.root.join("free-answer"), freed.to_string()).unwrap();
    script(
        &f.root.join("bin/seat-claude"),
        &format!(
            r#"
if [ "$1" = where ]; then exec location/program "$@"; fi
cat >prompt
echo check >>"$9/drain-test"
{agent}
exec run/program "$@""#
        ),
    );
    f
}

fn first() -> Value {
    let path = "roles/cmd.roles.turn.v2.examples/ok/debug-first-turn.json";
    let mut v = contract(path)["request"].take();
    v["seat"]["role"] = json!("test");
    v["role"] = json!("test-writer");
    v["turn_id"] = json!("20261218T171000Z-host-b-test-demo-12-1-1");
    v["target"]["tree"] = json!(KEY);
    v["notes"][0]["note"] = contract("roles/note.write-tests.v1.examples/ok/tests.json");
    v
}

/// Run a bound turn. The played bridge gives the rules, the build's record and its leave.
/// Returns the result and what the role prepared.
fn bound(f: &Fixture, req: &Value) -> (Value, Option<Value>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut cmd = f.bridged(req, &listener, &ARGS);
    let done = thread::spawn(move || {
        let _wake = Wake(address);
        cmd.output().unwrap()
    });
    let mut prepared = None;
    loop {
        let (mut stream, _) = listener.accept().unwrap();
        let mut line = String::new();
        BufReader::new(&stream).read_line(&mut line).unwrap();
        if line.is_empty() {
            break;
        }
        let mut asked: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(asked["token"], TOKEN);
        let reply = if asked["read"] == json!({"doc":"doc.rules"}) {
            json!({"ok":{"revision":7,"value":{"context":{}}}}).to_string()
        } else if asked["read"] == json!({"doc":format!("doc.builder.build.{BUILD}")}) {
            let record = json!({"id":BUILD,"repo":"demo","head":f.head(),"unit":"demo",
                "purpose":"ready","platform":"linux","arch":"x86_64"});
            json!({"ok":{"revision":8,"value":record}}).to_string()
        } else {
            let p = asked["prepared"].take();
            let yes = accept(&p).unwrap();
            assert!(prepared.replace(p).is_none(), "a second preparation");
            yes
        };
        writeln!(stream, "{reply}").unwrap();
    }
    let output = done.join().unwrap();
    (f.checked(req, &ARGS, output), prepared)
}

/// What the forge has of the probe branch of a result.
fn on_forge(f: &Fixture, branch: &str) -> String {
    let name = format!("refs/heads/{branch}");
    f.git
        .run(&f.forge, ["rev-parse", &name])
        .unwrap()
        .trim()
        .into()
}

fn asked_of_tree(f: &Fixture, verb: &str) -> Value {
    read(f.root.join(format!("tree-{verb}")))
}

#[test]
fn an_ask_is_run_with_its_times_and_then_reported_to_the_asker() {
    let f = fixture(
        r#"for kind in ready receipt signoff done debug write-tests; do
    if hgl-ai note send --kind $kind --body no >"no-$kind" 2>&1; then exit 1; fi
done
if hgl-ai ask --title T --priority p2 --question Q >no-ask 2>&1; then exit 1; fi
if hgl-ai roles merge-again >no-merge 2>&1; then exit 1; fi
if hgl-ai note send --kind report --ask evt-other --body no >no-other 2>&1; then exit 1; fi
hgl-ai roles run-tests --steps drain --json >ack
if hgl-ai note send --kind report --body early >no-second 2>&1; then exit 1; fi"#,
    );
    let task = f.head();
    let req = first();
    let (r, prepared) = bound(&f, &req);
    assert_eq!(r["outcome"], "clean", "{r}");
    let prepared = prepared.unwrap();
    assert_eq!(
        (&prepared["writes"], &prepared["start_head"]),
        (&json!(false), &json!(task))
    );
    let copy = asked_of_tree(&f, "copy");
    assert_eq!(
        (&copy["at"], &copy["from_build"]),
        (&json!(task), &json!(BUILD))
    );
    assert_eq!(copy["purpose"], "test");
    assert_eq!(asked_of_tree(&f, "free")["key"], KEY);

    let said = |name: &str| fs::read_to_string(f.root.join(name)).unwrap();
    for kind in [
        "ready",
        "receipt",
        "signoff",
        "done",
        "debug",
        "write-tests",
    ] {
        let why = said(&format!("no-{kind}"));
        assert!(
            why.contains("a test writer sends a report"),
            "{kind}: {why}"
        );
    }
    assert!(said("no-ask").contains("asks the owner nothing"));
    assert!(said("no-other").contains(ASK));
    assert!(said("no-second").contains("already"));
    let ack = read(f.root.join("ack"));
    assert_eq!((&ack["deferred"], &ack["times"]), (&json!(true), &json!(5)));

    let end = &r["round_end"];
    let head = end["head"].as_str().unwrap().to_owned();
    assert_eq!(
        (&end["branch"], &end["pushed"]),
        (&json!("probe"), &json!(true))
    );
    assert_ne!(head, task);
    assert_eq!(r["record"]["can_write"], false);
    let run = find(&r, "req.builder.run").unwrap();
    let body = &run["body"];
    assert_eq!((&body["head"], &body["for"]), (&json!(head), &json!(BUILD)));
    assert_eq!(body["test"], json!({"steps":["drain"],"times":5}));
    assert_eq!(
        (&body["tree"], &body["purpose"]),
        (&json!(KEY), &json!("custom"))
    );
    assert!(find(&r, "note.report").is_none() && find(&r, "evt.roles.done").is_none());
    // The task's own tree and branch have none of it.
    assert_eq!(f.head(), task);
    assert!(!f.src.join("drain-test").exists());
    let prompt = said("prompt");
    for part in [BUILD, "runs 5 times", "roles run-tests", "--kind report"] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }

    // The result of that run starts the next turn, which reports.
    let agent = said("bin/seat-claude");
    let (before, _) = agent.split_once("for kind in").unwrap();
    script(
        &f.root.join("bin/seat-claude"),
        &format!(
            "{before}\nhgl-ai note send --kind report --body 'One fails.' --json >ack\nexec run/program \"$@\""
        ),
    );
    let mut next = first();
    next["turn_id"] = json!("20261218T181000Z-host-b-test-demo-12-1-2");
    next["binding"]["session"] = json!("continued");
    let mut note = contract("roles/note.test.v1.examples/ok/ready-pass.json");
    service::sent(&mut note);
    note["env"]["about"] = json!({"repo":"demo","issue":12});
    note["body"]["purpose"] = json!("custom");
    note["body"]["kind"] = json!("custom");
    next["notes"][0]["note"] = note;
    let (r, _) = bound(&f, &next);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(asked_of_tree(&f, "copy")["at"], head);
    let report = find(&r, "note.report").unwrap();
    assert_eq!(report["to"], req["notes"][0]["note"]["body"]["asker"]);
    let body = &report["body"];
    assert_eq!((&body["ask"], &body["build"]), (&json!(ASK), &json!(BUILD)));
    assert_eq!(body["head"], r["round_end"]["head"]);
    let branch = body["branch"].as_str().unwrap();
    assert_eq!(on_forge(&f, branch), body["head"].as_str().unwrap());
    let done = &find(&r, "evt.roles.done").unwrap()["body"];
    assert_eq!((&done["for"], &done["ask"]), (&json!("tests"), &json!(ASK)));
    assert!(find(&r, "req.builder.run").is_none());
    let receipt = json!({"args":["--kind","report","--body","x","--json"],
        "result":read(f.root.join("ack")),"exit":0});
    let errors = check("cmd.roles.note-send.v1", &receipt);
    assert!(errors.is_empty(), "{errors:?}");
}

#[test]
fn a_turn_that_says_nothing_fails_and_a_refused_push_sends_no_report() {
    let f = fixture(":");
    let (r, _) = bound(&f, &first());
    names(&r, "no report, no test run", &[]);
    assert_eq!(r["round_end"]["pushed"], true);

    let f = fixture("hgl-ai note send --kind report --body found >ack");
    f.shut();
    let (r, _) = bound(&f, &first());
    assert_eq!(r["outcome"], "failed", "{r}");
    assert_eq!(r["round_end"]["pushed"], false);
    assert!(find(&r, "note.report").is_none() && find(&r, "evt.roles.done").is_none());
    let left = r["record"]["end_head"].clone();

    // The next turn pays that round end first, and then does the ask that came again.
    f.open();
    let mut again = first();
    again["turn_id"] = json!("20261218T181000Z-host-b-test-demo-12-1-2");
    again["owed"] = json!({"turn":"evt-owed"});
    let (r, _) = bound(&f, &again);
    assert_eq!(r["outcome"], "clean", "{r}");
    let owed = &r["owed_end"];
    assert_eq!(
        (&owed["turn"], &owed["pushed"]),
        (&json!("evt-owed"), &json!(true))
    );
    assert_eq!(owed["head"], left);
    assert_eq!(asked_of_tree(&f, "copy")["at"], left);
    assert!(find(&r, "note.report").is_some());
}
