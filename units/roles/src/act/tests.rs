use super::*;
use crate::{Trees, job::example, work::WorkRecord};

const THREAD: &str = "c-39470001";
/// The owner's message that the example's note is of.
const FIRST: &str = "req-3953-0001";
const SHA: &str = "1f0d3c4b5a69788796a5b4c3d2e1f00112233445";
const BUILD: &str = "20261223-150102-7f3a01";

fn request() -> Value {
    let mut v = example("deputy-answers");
    let record = &mut v["owner_thread"]["record"];
    let said = json!({"id":"evt-1","sender":"deputy","at":"20261223T155900Z","body":"Yes."});
    record["messages"].as_array_mut().unwrap().push(said);
    record["proposals"] = json!([{"id":"prop-old","state":"waiting"},
        {"id":"prop-done","state":"done"}]);
    v
}

fn job() -> Job {
    Job::parse(&request()).unwrap()
}

fn rules() -> Value {
    let hold = json!({"id":3,"reason":"x","by":"operator","at":"20261223T150000Z"});
    json!({"tasks_in_hand":6,"fleet":{"open_prs":{"demo":2}},"newer":{"a":1},
        "ways":{"short":{"text":"Short.","roles":["all"]}},
        "dispatch_hold":{"next":4,"holds":[hold]},
        "seat":[{"name":"arch-1","role":"architect"},{"name":"triage-1","role":"triage"}]})
}

fn command(args: &[&str]) -> Result<Act> {
    let common = ["--thread", THREAD, "--sentence", "What it is."];
    let args = [&args[..1], &common, &args[1..]].concat();
    let args: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
    parse(&args, &mut "from the input".as_bytes())
}

fn proposal(args: &[&str]) -> Result<Made> {
    made(&job(), command(args)?, Ok(rules()))
}

/// The request of a right act, or the whole body where it has none, and what the card shows.
fn right(args: &[&str]) -> (Value, Value) {
    let made = proposal(args).unwrap_or_else(|e| panic!("{args:?}: {e:#}"));
    let mut whole = named(&made.body, "prop-3");
    assert!(made.unread.is_none());
    match whole.get_mut("request") {
        Some(request) => (request.take(), made.shows),
        None => (whole, made.shows),
    }
}

#[test]
fn a_right_act_is_the_request_that_unit_owner_would_send() {
    let task = [
        "task",
        "--repo",
        "demo",
        "--title",
        " A log ",
        "--body-file",
        "-",
    ];
    let write = |body: Value| json!({"kind":"req.forge.write","body":body});
    let key = "deputy:prop-3";
    assert_eq!(
        right(&task),
        (
            write(
                json!({"op":"create_issue","key":key,"repo":"demo","title":"A log",
                "body":"from the input","first_attempt":"2026-12-23T16:00:00Z"})
            ),
            json!({"title":"A log","text":"from the input"})
        )
    );
    assert_eq!(
        right(&["task", "--issue", "demo#12", "--body", "More."]),
        (
            write(
                json!({"op":"post_comment","key":key,"repo":"demo","number":12,
                "body":"More."})
            ),
            json!({"text":"More."})
        )
    );
    for (more, op) in [(&[][..], "add_label"), (&["--off"], "remove_label")] {
        let args = [&["priority", "--issue", "demo#12"][..], more].concat();
        let label = write(json!({"op":op,"key":key,"repo":"demo","number":12,
            "label":"priority"}));
        assert_eq!(right(&args), (label, Value::Null));
    }
    for (flag, kind) in [
        ("--build", "req.builder.again"),
        ("--run", "req.tester.again"),
    ] {
        let again = json!({"kind":kind,"body":{"id":BUILD}});
        assert_eq!(right(&["again", flag, BUILD]), (again, Value::Null));
    }
    let wait = json!({"seat":{"kind":"control","name":"arch-1"},
        "task":{"repo":"demo","issue":12},"ask":"build-1"});
    for (flag, given, field, value) in [
        ("--turn", "turn-1".to_owned(), "turn", json!("turn-1")),
        ("--wait", wait.to_string(), "wait", wait),
    ] {
        let mut body = json!({"decision":{"action":"end"},"reason":"Stopped."});
        body[field] = value;
        let end = json!({"kind":"req.bridge.run","body":body});
        let args = ["end-run", flag, &given, "--reason", "Stopped."];
        assert_eq!(right(&args), (end, Value::Null));
    }
    let about = json!({"repo":"demo","pr":16,"head":SHA});
    assert_eq!(
        right(&["land", "--pr", "demo#16", "--head", SHA]),
        (
            json!({"kind":"req.lander.land","body":{"thread":THREAD},"about":about}),
            about
        )
    );
    assert_eq!(
        right(&["deploy", "--unit", "owner", "--version", SHA]),
        (
            json!({"kind":"req.deploy.roll","body":{"unit":"owner","version":SHA}}),
            json!({"unit":"owner","then":SHA})
        )
    );
}

#[test]
fn a_question_passed_on_and_a_decision_name_the_owners_message() {
    assert_eq!(
        right(&["pass", "--to", "arch-1", "--message", FIRST]),
        (
            json!({"id":"prop-3","act":"pass","sentence":"What it is.","to":"arch-1",
                "message":FIRST}),
            Value::Null
        )
    );
    let decision = [
        "decision",
        "--line",
        "Every two weeks.",
        "--message",
        FIRST,
        "--issue",
        "demo#12",
        "--instead-of",
        "q-0badc0de:dec-1",
    ];
    assert_eq!(
        right(&decision).0,
        json!({"id":"prop-3","act":"decision","sentence":"What it is.",
            "line":"Every two weeks.","message":FIRST,"issue":"demo#12",
            "instead_of":{"thread":"q-0badc0de","id":"dec-1"}})
    );
    // What the record leaves out is unit owner's to look up.
    let mut v = request();
    v["owner_thread"]["record"]["older"] = json!(3);
    let act = command(&["decision", "--line", "Yes.", "--message", "req-0"]).unwrap();
    assert!(made(&Job::parse(&v).unwrap(), act, Ok(Value::Null)).is_ok());
}

#[test]
fn a_rule_has_its_value_now_and_the_one_that_it_would_get() {
    let hold = r#"{"id":4,"host":"host-a","reason":"Heat.","at":"20261223T160000Z"}"#;
    let held = json!({"id":4,"host":"host-a","reason":"Heat.","at":"20261223T160000Z",
        "by":"deputy"});
    for (key, given, now, then) in [
        ("tasks_in_hand", "8", json!(6), json!(8)),
        ("fleet.open_prs.demo", "3", json!(2), json!(3)),
        ("fleet.open_prs.other", "3", Value::Null, json!(3)),
        // One that this program does not know, and the rules have.
        ("newer", "[]", json!({"a":1}), json!([])),
        ("dispatch_hold.4", hold, Value::Null, held),
    ] {
        let args = ["rule", "--key", key, "--value", given, "--reason", "Why."];
        let set = json!({"key":key,"value":then,"reason":"Why.","by":"deputy","thread":THREAD});
        assert_eq!(
            right(&args),
            (
                json!({"kind":"req.rules.set","body":set}),
                json!({"key":key,"now":now,"then":then})
            )
        );
    }
    let gone = [
        "rule",
        "--key",
        "dispatch_hold.3",
        "--remove",
        "--reason",
        "Over.",
    ];
    let (set, shows) = right(&gone);
    assert_eq!(
        (&set["body"]["value"], &shows["now"]["id"]),
        (&Value::Null, &json!(3))
    );

    let way = ["way", "--id", "short", "--reason", "Asked."];
    let kept = [
        &way[..],
        &["--text", "Shorter.", "--role", "deputy", "--role", "triage"],
    ];
    let (set, shows) = right(&kept.concat());
    assert_eq!(set["body"]["key"], "ways.short");
    assert_eq!(shows["now"]["text"], "Short.");
    assert_eq!(
        shows["then"],
        json!({"text":"Shorter.","roles":["deputy","triage"],"thread":THREAD})
    );
    let (set, _) = right(&[&way[..], &["--remove"]].concat());
    assert_eq!(set["body"].get("value"), Some(&Value::Null));

    // Without the rules it is proposed all the same, and says so.
    let act = command(&[
        "rule",
        "--key",
        "tasks_in_hand",
        "--value",
        "8",
        "--reason",
        "W",
    ]);
    let made = made(&job(), act.unwrap(), Err("the hub is away".into())).unwrap();
    assert_eq!(made.shows, json!({"key":"tasks_in_hand","then":8}));
    assert_eq!(made.unread.as_deref(), Some("the hub is away"));
}

#[test]
fn a_wrong_act_says_what_is_wrong() {
    let rule = |key: &'static str, value: &'static str| {
        ["rule", "--key", key, "--value", value, "--reason", "Why."]
    };
    let all: &[(&[&str], &str)] = &[
        (&["release"], "is no act"),
        (&["task", "--body", "x"], "give --repo with --title"),
        (&["task", "--repo", "demo", "--body", "x"], "--title"),
        (
            &["task", "--repo", "a b", "--title", "T", "--body", "x"],
            "no repository's name",
        ),
        (
            &["task", "--repo", "demo", "--title", "T", "--body", " "],
            "an empty text",
        ),
        (&["task", "--repo", "demo", "--title", "T"], "--body-file"),
        (
            &["task", "--issue", "#12", "--body", "x"],
            "expected repo#n",
        ),
        (
            &[
                "task", "--issue", "demo#12", "--body", "x", "--label", "ready",
            ],
            "unexpected argument",
        ),
        (&["pass", "--to", "arch-1"], "needs --message"),
        (
            &["pass", "--to", "triage-1", "--message", FIRST],
            "Their seats are: arch-1",
        ),
        (
            &["pass", "--to", "arch-1", "--message", "evt-1"],
            "is not the owner's",
        ),
        (
            &["pass", "--to", "arch-1", "--message", "req-0"],
            "no such message",
        ),
        (
            &["decision", "--line", "a\nb", "--message", FIRST],
            "--line is one plain sentence",
        ),
        (
            &[
                "decision",
                "--line",
                "a",
                "--message",
                FIRST,
                "--instead-of",
                "dec-1",
            ],
            "expected THREAD:ID",
        ),
        (&["priority", "--issue", "demo#0"], "expected repo#n"),
        (
            &["priority", "--issue", "demo#1", "--off=no"],
            "takes no value",
        ),
        (
            &["rule", "--key", "tasks_in_hand", "--reason", "x"],
            "--remove",
        ),
        (
            &["rule", "--key", "tasks_in_hand", "--value", "8"],
            "--reason",
        ),
        (&rule("tasks_in_hand", "six"), "no JSON"),
        (&rule("tasks_in_hand", "\"8\""), "value: not of type"),
        (&rule("fleet.open_prs.demo", "-1"), "value: below minimum"),
        (&rule("fleet.open_prs", "{}"), "fleet.FIELD.NAME"),
        (&rule("no_such", "1"), "no section \"no_such\""),
        (&rule("ways.short", "{}"), "hgl-ai act way"),
        (&rule("pins", "{}"), "Name one entry"),
        (&rule("dispatch_hold.3", "{\"id\":3}"), "that is 4 now"),
        (
            &rule("dispatch_hold.4", "{\"id\":5}"),
            "not the 4 of the key",
        ),
        (&rule("dispatch_hold.04", "null"), "named by its number"),
        (
            &[
                "rule",
                "--key",
                "dispatch_hold.bad",
                "--remove",
                "--reason",
                "x",
            ],
            "named by its number",
        ),
        (
            &rule("dispatch_hold.4", "{\"id\":4}"),
            "\"reason\" is required",
        ),
        (
            &["way", "--id", "a", "--text", "Short.", "--reason", "x"],
            "at least one --role",
        ),
        (
            &[
                "way", "--id", "a", "--text", "S", "--role", "cook", "--reason", "x",
            ],
            "value/roles/0: not one of",
        ),
        (&["again", "--build", BUILD, "--run", BUILD], "give one of"),
        (&["again", "--build", "last"], "req.builder.again.v2: /id"),
        (&["end-run", "--turn", "t-1"], "needs --reason"),
        (
            &["end-run", "--wait", "{\"ask\":\"b\"}", "--reason", "x"],
            "req.bridge.run.v1: /wait: \"seat\" is required; /wait: \"task\" is required",
        ),
        (
            &["land", "--pr", "demo#16", "--head", "1f0d3c4"],
            "no whole",
        ),
        (&["land", "--pr", "demo#16"], "needs --head"),
        (
            &["deploy", "--unit", "owner", "--version", "main"],
            "req.deploy.roll.v1: /version",
        ),
    ];
    for (args, why) in all {
        let e = proposal(args).err().unwrap_or_else(|| panic!("{args:?}"));
        let e = format!("{e:#}");
        assert!(e.contains(why), "{args:?}: {e}");
    }
    let long = "x".repeat(LINE_MAX + 1);
    for (thread, sentence, why) in [
        ("c-39470002", "What it is.", "in c-39470001 alone"),
        (THREAD, " ", "--sentence is one plain"),
        (THREAD, "One.\nTwo.", "--sentence is one plain"),
        (THREAD, &long, "--sentence is one plain"),
    ] {
        let mut act = command(&["again", "--build", BUILD]).unwrap();
        (act.thread, act.sentence) = (thread.into(), sentence.into());
        let e = made(&job(), act, Ok(Value::Null)).err().unwrap();
        assert!(e.to_string().contains(why), "{e}");
    }
}

/// What the endpoint says to each of `acts` in one turn, and what the turn then sends.
async fn turn(v: &Value, acts: Vec<Value>) -> (Vec<Result<Value, String>>, Vec<Value>) {
    let j = Job::parse(v).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let trees = Trees::new(dir.path().to_owned(), crate::Git::default());
    let kept = WorkRecord::default();
    let env = crate::Env::new();
    let handler = TurnHandler {
        env: &env,
        job: &j,
        trees: &trees,
        dir: dir.path(),
        start: None,
        scope: None,
        kept: &kept,
        tests: None,
        debug: None,
        out: Default::default(),
    };
    let mut said = Vec::new();
    for act in acts {
        said.push(handler.act(act, None, std::future::pending()).await);
    }
    (said, handler.out.into_inner().messages)
}

fn given(args: &[&str]) -> Value {
    serde_json::to_value(command(args).unwrap()).unwrap()
}

/// An act on issue `n`, in place of the proposal `old`.
fn first(n: u32, old: Option<&str>) -> Value {
    let mut act = given(&["priority", "--issue", &format!("demo#{n}")]);
    act["replaces"] = json!(old);
    act
}

fn id_of(said: &Result<Value, String>) -> String {
    said.as_ref().unwrap()["id"].as_str().unwrap().into()
}

#[tokio::test]
async fn two_acts_of_a_turn_are_two_proposals_and_one_given_again_is_the_same() {
    let (said, sent) = turn(&request(), vec![first(12, None), first(13, None)]).await;
    assert_eq!(sent.len(), 2);
    for (said, sent) in said.iter().zip(&sent) {
        let id = id_of(said);
        assert_eq!(
            *said,
            Ok(json!({"id":id,"act":"priority","state":"proposed"}))
        );
        assert_eq!(
            (&sent["kind"], &sent["about"]),
            (&json!(KIND), &json!({"ask":THREAD}))
        );
        assert_eq!(sent["body"]["id"], *id);
        assert_eq!(
            sent["body"]["request"]["body"]["key"],
            format!("deputy:{id}")
        );
        assert!(sent["body"].get("note").is_none());
    }
    assert_ne!(id_of(&said[0]), id_of(&said[1]));

    let (said, sent) = turn(&request(), vec![first(12, None), first(12, None)]).await;
    assert_eq!((id_of(&said[0]), sent.len()), (id_of(&said[1]), 1));

    // Also where only the white space around a text differs, which the request leaves out.
    let task = |title: &str| {
        let args = [
            "task", "--repo", "demo", "--title", title, "--body", "Gone.",
        ];
        given(&args)
    };
    let (said, sent) = turn(&request(), vec![task("A log"), task(" A log ")]).await;
    assert_eq!((id_of(&said[0]), sent.len()), (id_of(&said[1]), 1));
}

#[tokio::test]
async fn an_act_replaces_one_that_waits() {
    let (said, sent) = turn(&request(), vec![first(12, Some("prop-old"))]).await;
    assert!(said[0].is_ok(), "{said:?}");
    assert_eq!(sent[0]["body"]["replaces"], "prop-old");
    for (old, why) in [
        ("prop-done", "it is done already"),
        ("prop-none", "no such proposal"),
    ] {
        let (said, sent) = turn(&request(), vec![first(12, Some(old))]).await;
        let e = said[0].as_ref().unwrap_err();
        assert!(e.contains(why) && sent.is_empty(), "{e}");
    }
    let acts = vec![first(12, Some("prop-old")), first(13, Some("prop-old"))];
    let (said, sent) = turn(&request(), acts).await;
    assert!(
        said[1]
            .as_ref()
            .unwrap_err()
            .contains("replaces it already")
    );
    assert_eq!(sent.len(), 1);
    // A record that is cut has dropped only what has ended.
    let mut v = request();
    v["owner_thread"]["record"]["cut"] = json!(true);
    let (said, sent) = turn(&v, vec![first(12, Some("prop-none"))]).await;
    let e = said[0].as_ref().unwrap_err();
    assert!(e.contains("no such proposal") && sent.is_empty(), "{e}");
}

#[test]
fn a_flag_is_not_the_value_of_the_one_before_it() {
    let parsed = |more: &[&str]| {
        let args = [
            &["priority", "--issue", "demo#12", "--thread", THREAD],
            more,
        ]
        .concat();
        let args: Vec<_> = args.iter().map(|s| (*s).to_owned()).collect();
        parse(&args, &mut std::io::empty())
    };
    for more in [["--sentence", "--off"], ["--sentence", "--replaces=prop-1"]] {
        let e = parsed(&more).unwrap_err().to_string();
        assert!(e.contains("--sentence needs a value"), "{e}");
    }
    assert_eq!(parsed(&["--sentence=--off"]).unwrap().sentence, "--off");
}

#[test]
fn a_hold_is_checked_without_the_rules_too() {
    let value = r#"{"id":5,"reason":"Heat.","at":"20261223T160000Z"}"#;
    for (key, ok) in [("dispatch_hold.5", true), ("dispatch_hold.4", false)] {
        let act = command(&["rule", "--key", key, "--value", value, "--reason", "W"]);
        let made = made(&job(), act.unwrap(), Err("the hub is away".into()));
        assert_eq!(made.is_ok(), ok, "{key}");
    }
}

/// Both would be done where the table lets the act through at once.
#[tokio::test]
async fn one_that_replaces_another_of_the_turn_goes_out_alone() {
    let j = job();
    let dir = tempfile::tempdir().unwrap();
    let trees = Trees::new(dir.path().to_owned(), crate::Git::default());
    let kept = WorkRecord::default();
    let env = crate::Env::new();
    let handler = TurnHandler {
        env: &env,
        job: &j,
        trees: &trees,
        dir: dir.path(),
        start: None,
        scope: None,
        kept: &kept,
        tests: None,
        debug: None,
        out: Default::default(),
    };
    let act = async |act: Value| handler.act(act, None, std::future::pending()).await;
    let old = id_of(&act(first(12, Some("prop-old"))).await);
    let new = act(first(13, Some(&old))).await.unwrap();
    // Its answer was lost, and the same command comes again.
    assert_eq!(act(first(13, Some(&old))).await.unwrap(), new);
    let mut spaced = first(13, Some(&old));
    spaced["sentence"] = json!(" What it is. ");
    assert_eq!(act(spaced).await.unwrap(), new);
    assert_eq!(new["in_place_of"], *old);
    assert!(told(&new).contains(&format!("takes the place of {old}")));
    let sent = handler.out.borrow().messages.clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0]["body"]["id"], new["id"]);
    // The older card of the thread is still replaced.
    assert_eq!(sent[0]["body"]["replaces"], "prop-old");
    // What another has replaced is not proposed beside it.
    let newest = act(first(14, new["id"].as_str())).await.unwrap();
    let e = act(first(13, Some(&old))).await.unwrap_err();
    assert!(e.contains("has its place already"), "{e}");
    let sent = handler.out.borrow().messages.clone();
    assert_eq!((sent.len(), &sent[0]["body"]["id"]), (1, &newest["id"]));
}

#[tokio::test]
async fn another_role_and_a_command_that_is_gone_propose_nothing() {
    for name in ["assign", "review-with-effort"] {
        let (said, sent) = turn(&example(name), vec![first(12, None)]).await;
        assert_eq!(said[0].as_ref().unwrap_err(), NOT_DEPUTY, "{name}");
        assert!(sent.is_empty());
    }
    let none = send_in_turn(&crate::Env::new(), &[], &mut std::io::empty()).await;
    let e = none.err().unwrap();
    let value = &e.downcast_ref::<WithValue>().unwrap().value;
    assert_eq!(value["code"], "not-the-deputy");

    let j = job();
    let dir = tempfile::tempdir().unwrap();
    let trees = Trees::new(dir.path().to_owned(), crate::Git::default());
    let kept = WorkRecord::default();
    let env = crate::Env::new();
    let handler = TurnHandler {
        env: &env,
        job: &j,
        trees: &trees,
        dir: dir.path(),
        start: None,
        scope: None,
        kept: &kept,
        tests: None,
        debug: None,
        out: Default::default(),
    };
    let sent = handler.act(first(12, None), None, std::future::ready(()));
    assert!(sent.await.unwrap_err().contains("is gone"));
    assert!(handler.out.into_inner().messages.is_empty());
}

#[tokio::test]
async fn a_wake_proposes_nothing_before_its_message_or_without_a_thread_of_its_note() {
    let mut wake = request();
    wake.as_object_mut().unwrap().remove("owner_thread");
    wake["notes"][0]["note"] = crate::job::contract("roles/note.wake.v1.examples/ok/beside.json");
    let mut in_thread = wake.clone();
    in_thread["notes"][0]["note"]["body"]["event"]["link"] =
        json!(format!("https://console.example/t/{THREAD}"));
    let mut blank = first(12, None);
    blank["thread"] = json!("");
    let mut named = wake.clone();
    named["notes"][0]["note"]["env"]["about"] = json!({"ask":THREAD});
    for (v, why) in [
        (wake, "names no thread to propose in"),
        (in_thread, "names no thread to propose in"),
        (named, "only after its message there"),
    ] {
        let (said, sent) = turn(&v, vec![first(12, None), blank.clone()]).await;
        for said in said {
            let said = said.unwrap_err();
            assert!(said.contains(why), "{said}");
        }
        assert!(sent.is_empty());
    }
}

#[tokio::test]
async fn a_text_goes_out_masked_and_a_value_with_a_secret_does_not() {
    let secret = ["token=", "abcdef0123456789"].concat();
    let body = format!("Use {secret}.");
    let task = given(&["task", "--issue", "demo#12", "--body", &body]);
    let (said, sent) = turn(&request(), vec![task]).await;
    assert!(said[0].is_ok() && !json!(sent).to_string().contains(&secret));
    assert!(json!(sent).to_string().contains("[redacted]"), "{sent:?}");

    let value = json!({"text":body,"roles":["all"]}).to_string();
    let key = "schedules.x";
    let rule = given(&["rule", "--key", key, "--value", &value, "--reason", "Why."]);
    let name = ["ghp_", "abcdefghijkl"].concat();
    let value = Value::from_iter([(name.clone(), json!("x"))]).to_string();
    let in_name = given(&["rule", "--key", key, "--value", &value, "--reason", "Why."]);
    let way = given(&[
        "way", "--id", "a", "--text", &body, "--role", "all", "--reason", "Why.",
    ]);
    let (said, sent) = turn(&request(), vec![rule, in_name, way]).await;
    for said in said {
        let e = said.unwrap_err();
        assert!(
            e.contains("looks like a secret") && !e.contains(&secret) && !e.contains(&name),
            "{e}"
        );
    }
    assert!(sent.is_empty());
}

/// Its mask is one line.
#[tokio::test]
async fn a_text_of_several_lines_is_refused_also_where_a_mask_would_hide_them() {
    let key = [
        "-----BEGIN ",
        "PRIVATE KEY-----\nabc\n-----END ",
        "PRIVATE KEY-----",
    ]
    .concat();
    let mut sentence = first(12, None);
    sentence["sentence"] = json!(key);
    let line = given(&["decision", "--line", &key, "--message", FIRST]);
    let (said, sent) = turn(&request(), vec![sentence, line]).await;
    for (said, flag) in said.iter().zip(["--sentence", "--line"]) {
        let e = said.as_ref().unwrap_err();
        assert!(e.contains(&format!("{flag} is one plain sentence")), "{e}");
    }
    assert!(sent.is_empty());
}

#[test]
fn the_command_says_that_nothing_is_done_and_what_the_card_shows() {
    let sent = json!({"id":"prop-1","act":"rule","state":"proposed",
        "shows":{"key":"tasks_in_hand","now":6,"then":8}});
    let s = told(&sent);
    for part in [
        "prop-1\n",
        "nothing is done yet",
        "never \"done\"",
        "key: tasks_in_hand",
        "now: 6",
        "then: 8",
        "--replaces",
    ] {
        assert!(s.contains(part), "{part}: {s}");
    }
    let s = told(&json!({"id":"prop-1","act":"priority","state":"proposed"}));
    assert!(s.contains("nothing that the card shows") && s.contains("whether it has the priority"));
    let unread = json!({"id":"prop-1","act":"pass","state":"proposed","rules_unread":"away"});
    assert!(told(&unread).contains("could not be read, so they were not compared: away"));
}
