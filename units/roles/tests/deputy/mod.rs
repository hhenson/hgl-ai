//! hgl-ai#3961: the deputy answers the owner in the thread, with the bridge and the model
//! played.
use super::lines::rules;
use super::relay::{Held, Taken, answer, error, read_doc, send};
use super::said::{kinds, refused};
use super::*;
use std::net::TcpListener;

/// The bridge gives a turn without a binding's number no `--prepared-v1`.
const ARGS: [&str; 3] = ["--request", "request", "--json"];
const QUESTION: &str = "evt.roles.question";
const USAGE: &str = "evt.roles.run";
const THREAD: &str = "c-39470001";
const SECOND: &str = "req-3953-0002";
/// After any run of these tests, by the machine's clock.
const LATER: &str = "20991231T235959Z";
const REPLY: &str =
    "hgl-ai ask reply c-39470001 --link 'demo#12=The plan' --body 'Nothing broke.' >sent\n";

fn request() -> Value {
    contract("roles/cmd.roles.turn.v2.examples/ok/deputy-answers.json")["request"].take()
}

fn messages(req: &mut Value) -> &mut Vec<Value> {
    let all = &mut req["owner_thread"]["record"]["messages"];
    all.as_array_mut().unwrap()
}

/// The owner's second message, as the thread's record has it.
fn second() -> Value {
    json!({"id":SECOND,"sender":"owner","user":"github:owner-login","at":"20261223T160030Z",
        "body":"And the one before?","via":"page"})
}

/// The answer of a run, as the thread's record has it.
fn spoken() -> Value {
    json!({"id":"evt-3953-0010","sender":"deputy","at":LATER,"body":"Nothing broke.",
        "model":"model-b","links":[{"to":"demo#12","text":"The plan"}]})
}

/// `req` for the note of the owner's second message.
fn of_second(mut req: Value) -> Value {
    let item = &mut req["notes"][0];
    item["seq"] = json!(115991);
    item["note"]["env"]["id"] = json!("note-3953-0002");
    item["note"]["body"]["message"] = json!(SECOND);
    req
}

/// Answer the turn's search for what was done since its last one.
fn since(bridge: &TcpListener, reply: &Value) {
    let taken = Taken::next(bridge);
    let send = &taken.1["send"];
    assert_eq!(
        *send,
        json!({"kind":"req.owner.find","body":{"from":"20261223T154500Z"}})
    );
    let (_dir, mut contracts) = schemas();
    let errors = contracts.check_value("req.owner.find.v1", &send["body"]);
    assert!(errors.is_empty(), "{errors:?}");
    taken.answer(&reply.to_string());
}

/// The bridge of today does not let the deputy search yet.
fn not_yet(bridge: &TcpListener) {
    rules(bridge, &json!({}));
    since(bridge, &json!({"error":"the role deputy may not send it"}));
}

impl Fixture {
    fn deputy() -> Self {
        let f = Self::control("deputy");
        // Never the settings of the user who runs these tests, which name a real forge.
        f.host_file("[roles]\n");
        fs::write(f.root.join("session"), "sessions/control.deputy.1").unwrap();
        f
    }
}

#[test]
fn an_answer_goes_to_the_thread_with_its_links() {
    let f = Fixture::deputy();
    let req = request();
    f.agent(&format!(
        "{}{}{}{}{REPLY}",
        refused("ask reply c-39470002 --body elsewhere", "elsewhere"),
        refused("ask reply c-39470001 --outcome --body done", "outcome"),
        refused("ask --title T --priority p2 --question Q", "question"),
        refused("note send --kind done --body done", "note"),
    ));
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.no_tree(&r);
    assert_eq!(kinds(&r), [QUESTION, USAGE]);
    assert_eq!(
        r["messages"][0],
        json!({"kind":QUESTION,"about":{"ask":THREAD},"body":{"type":"message",
            "text":"Nothing broke.","links":[{"to":"demo#12","text":"The plan"}]}})
    );
    for (file, why) in [
        ("elsewhere", "alone"),
        ("outcome", "no outcome to state"),
        ("question", "--asks-back"),
        ("note", "sends no note"),
    ] {
        assert!(f.text(file).contains(why), "{file}: {}", f.text(file));
    }
    // The seat's sandbox, with the session alone to write, which is always a new one.
    let binding = json!({"seat":req["seat"],"number":1});
    assert_eq!(f.location.runs()[0]["request"]["binding"], binding);
    let cap = f.cap.runs();
    let args = cap[0]["args"].as_array().unwrap();
    assert!(args.windows(2).any(|w| w == ["--profile", "seat"]));
    let grants: Vec<_> = args.windows(2).filter(|w| w[0] == "--writable").collect();
    assert_eq!(grants.len(), 1);
    assert_eq!(
        grants[0][1],
        json!(f.root.join("sessions/control.deputy.1"))
    );
    assert!(!args.contains(&json!("--resume")));
    let usage = &r["messages"][1];
    assert!(usage.get("about").is_none() && usage["body"].get("task").is_none());
}

#[test]
fn the_turn_starts_from_its_layers_the_record_and_what_was_done() {
    let f = Fixture::deputy();
    let core = f.layer("wrapper", "docs/core.md", ["Core, old.", "Core, new."]);
    let role = f.layer(
        "wrapper-roles",
        "deputy.md",
        ["Deputy, old.", "Deputy, new."],
    );
    let context = json!({"core":{"repo":"wrapper","path":"docs/core.md"},
        "layers":{"deputy":{"repo":"wrapper-roles","path":"deputy.md"}}});
    let mut req = request();
    req["layers"] = json!({"core":core[0]});
    req["owner_thread"]["record"]["older"] = json!(12);
    let found = contract("owner/find-result.v1.examples/ok/search.json");
    let first = |bridge: &TcpListener| {
        rules(bridge, &context);
        since(
            bridge,
            &json!({"ok":{"id":"req-1","state":"done","value":found}}),
        );
    };
    let r = f.while_held_with(&req, &ARGS, first, |held| {
        // Refused here, so the bridge next takes the requests below.
        for kind in ["req.forge.write", "req.builder.run", "req.rules.set"] {
            let why = error(held.ask(send(kind)));
            assert!(
                why.contains(&format!("deputy may not send {kind}")),
                "{why}"
            );
        }
        let find = json!({"send":{"kind":"req.owner.find","body":{"words":"weekly"}}});
        for (asked, reply) in [
            (read_doc(), r#"{"ok":{"missing":true}}"#),
            (find, r#"{"error":"not served"}"#),
        ] {
            let stream = held.ask(asked);
            held.taken().answer(reply);
            assert_eq!(answer(stream), format!("{reply}\n"));
        }
        say(&held);
    });
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(kinds(&r), [QUESTION, USAGE]);
    assert_eq!(r["layers"], json!({"core":core[0],"role":role[1]}));
    let prompt = f.text("prompt");
    let order = [
        "Core, old.",
        "Deputy, new.",
        "You are seat `deputy`",
        "The thread's record, at revision 7",
        "leaves out 12 older messages",
        "since your last turn",
        "release.cadence: every two weeks.",
        "note-3953-0001",
    ];
    let at = order.map(|part| {
        prompt
            .find(part)
            .unwrap_or_else(|| panic!("{part}: {prompt}"))
    });
    assert!(at.is_sorted(), "{at:?} {prompt}");
}

/// Answer as the run would, with its token.
fn say(held: &Held) {
    let body = json!({"type":"message","text":"Nothing broke.","links":[{"to":"demo#12"}]});
    let sent = held.ask(json!({"ask":{"thread":THREAD,"body":body}}));
    let reply: Value = serde_json::from_str(&answer(sent)).unwrap();
    assert_eq!(reply["ok"], json!({"id":THREAD}));
}

#[test]
fn a_search_that_the_bridge_refuses_holds_up_no_answer() {
    let f = Fixture::deputy();
    let r = f.while_held_with(&request(), &ARGS, not_yet, |held| say(&held));
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(kinds(&r), [QUESTION, USAGE]);
    let prompt = f.text("prompt");
    assert!(
        prompt.contains("is not at hand: the role deputy may not send it"),
        "{prompt}"
    );
}

#[test]
fn one_turn_answers_two_messages_and_the_note_of_the_second_runs_no_model() {
    let f = Fixture::deputy();
    let mut req = request();
    messages(&mut req).push(second());
    f.agent(REPLY);
    let r = f.turn(&req);
    assert_eq!(kinds(&r), [QUESTION, USAGE]);
    assert!(f.text("prompt").contains(&format!("same reply: {SECOND}.")));

    messages(&mut req).push(spoken());
    let r = f.turn(&of_second(req));
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(r["messages"], json!([]));
    f.no_tree(&r);
    let summary = r["record"]["summary"].as_str().unwrap();
    assert!(summary.contains("answered in its thread already"), "{r}");
    assert_eq!(f.run.runs().len(), 1);
}

#[test]
fn a_message_that_came_while_a_run_went_on_gets_an_answer_of_its_own() {
    let f = Fixture::deputy();
    let mut req = request();
    f.agent(REPLY);
    assert_eq!(kinds(&f.turn(&req)), [QUESTION, USAGE]);
    // It stands before that run's answer, which was not given it.
    messages(&mut req).extend([second(), spoken()]);
    let r = f.turn(&of_second(req));
    assert_eq!(kinds(&r), [QUESTION, USAGE], "{r}");
    assert_eq!(f.run.runs().len(), 2);
}

#[test]
fn the_same_note_after_a_stop_gets_no_second_answer() {
    let f = Fixture::deputy();
    let mut req = request();
    f.agent(REPLY);
    assert_eq!(kinds(&f.turn(&req)), [QUESTION, USAGE]);
    // The answer went out, and the bridge stopped before the note was over.
    req["notes"][0]["delivery"] = json!(2);
    messages(&mut req).push(spoken());
    let r = f.turn(&req);
    assert_eq!(
        (&r["outcome"], &r["messages"]),
        (&json!("clean"), &json!([]))
    );
    // Another host knows it by the record alone.
    fs::remove_dir_all(f.root.join("state")).unwrap();
    let own = &mut messages(&mut req)[0];
    own["taken_by"] = json!("deputy");
    own["taken_at"] = json!("20261223T160010Z");
    let r = f.turn(&req);
    assert_eq!(
        (&r["outcome"], &r["messages"]),
        (&json!("clean"), &json!([]))
    );
    assert_eq!(f.run.runs().len(), 1);
}

#[test]
fn a_run_without_an_answer_is_said_in_the_thread() {
    let f = Fixture::deputy();
    f.agent("");
    let r = f.turn(&request());
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(kinds(&r), [QUESTION, USAGE]);
    let said = &r["messages"][0];
    assert_eq!(said["about"], json!({"ask":THREAD}));
    assert_eq!(said["body"]["unknown"], true);
    let text = said["body"]["text"].as_str().unwrap();
    assert!(text.contains("Please ask again"), "{text}");
    assert!(
        r["record"]["error"]
            .as_str()
            .unwrap()
            .contains("without an answer")
    );
}

#[test]
fn a_run_that_dies_unanswered_says_nothing_so_that_its_note_runs_again() {
    let f = Fixture::deputy();
    f.run.answer("cannot-start.json").unwrap();
    f.agent("");
    let r = f.turn(&request());
    assert_eq!(r["outcome"], "failed", "{r}");
    assert!(!kinds(&r).contains(&QUESTION), "{r}");
    assert!(r["failure"].get("task").is_none(), "{r}");
}
