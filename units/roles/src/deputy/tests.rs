use super::*;
use crate::{job::example, limits::Limits};

const THREAD: &str = "c-39470001";
/// The message that the example's note is of.
const FIRST: &str = "req-3953-0001";
const SECOND: &str = "req-3953-0002";

fn request() -> Value {
    example("deputy-answers")
}

/// The request with `more` messages after the one that its note is of.
fn with(more: &[Value]) -> Value {
    let mut v = request();
    let all = &mut v["owner_thread"]["record"]["messages"];
    all.as_array_mut().unwrap().extend(more.iter().cloned());
    v
}

fn owner(id: &str, at: &str) -> Value {
    json!({"id":id,"sender":"owner","user":"github:owner-login","at":at,"body":"And the one before?"})
}

fn deputy(at: &str) -> Value {
    json!({"id":format!("evt-{at}"),"sender":"deputy","at":at,"body":"Nothing broke."})
}

fn given(thread: &str, at: &str, messages: &[&str]) -> Given {
    Given {
        thread: thread.into(),
        at: at.into(),
        messages: messages.iter().map(|m| (*m).into()).collect(),
    }
}

fn told(v: &Value, news: Option<&News>, relay: bool) -> String {
    let j = Job::parse(v).unwrap();
    let waiting = waiting(&j, &[]);
    prompt::deputy(&j, &[], news, &waiting, &Limits::default(), relay)
}

#[test]
fn the_deputy_takes_the_owners_words_in_a_new_session_and_writes_nothing() {
    let v = request();
    let j = Job::parse(&v).unwrap();
    assert!(j.deputy() && j.control() && j.apart() && j.taskless());
    assert!(!j.writes() && !j.has_lines() && !j.escalated() && !j.closes());
    assert_eq!((j.serves(), j.task()), ("deputy".into(), Value::Null));
    // The bridge has the session of this number forgotten after each turn.
    let seat = json!({"kind":"control","name":"deputy"});
    assert_eq!(j.copy(), json!({"seat":seat,"number":1}));
    // A thread of a task opens no topic either.
    let mut of_task = v.clone();
    of_task["notes"][0]["note"]["env"]["about"] = json!({"repo":"demo","issue":12,"ask":THREAD});
    assert_eq!(Job::parse(&of_task).unwrap().task(), Value::Null);
    let mut bare = v.clone();
    for key in ["owner_thread", "since"] {
        bare.as_object_mut().unwrap().remove(key);
    }
    assert!(Job::parse(&bare).is_ok());

    let topic = json!({"seat":{"kind":"topic","name":"deputy","repo":"demo","issue":12}});
    for (path, value) in [
        ("/seat/name", json!("other")),
        ("/target", json!({"kind":"tree","repo":"demo","issue":12})),
        ("/topic", topic),
        ("/binding/number", json!(2)),
        ("/binding/session", json!("an-earlier-session")),
        ("/owed", json!({"turn":"evt-1"})),
        ("/notes", json!([])),
        (
            "/notes",
            json!([v["notes"][0].clone(), v["notes"][0].clone()]),
        ),
        ("/notes/0/note/env/kind", json!("note.answer")),
        ("/notes/0/note/env/kind", json!("note.escalate")),
        ("/notes/0/note/env/kind", json!("note.closed")),
        ("/notes/0/note/env/sender", json!("architect")),
        ("/notes/0/note/env/to", json!("other")),
        ("/notes/0/note/body/text", json!(" ")),
        ("/notes/0/note/body/message", json!("two words")),
        ("/notes/0/note/body/thread", json!("c-39470002")),
        ("/notes/0/note/body/thread", json!("evt-1")),
        ("/since", json!("yesterday")),
        (
            "/ways",
            json!({"revision":42,"lines":[{"id":"a","text":"one\ntwo"}]}),
        ),
        ("/ways", json!({"revision":42,"lines":[{"text":"Short."}]})),
        ("/ways", json!({"lines":[]})),
    ] {
        let mut bad = v.clone();
        let (parent, key) = path.rsplit_once('/').unwrap();
        bad.pointer_mut(parent).unwrap()[key] = value.clone();
        assert!(Job::parse(&bad).is_err(), "{path} {value}");
    }
}

#[test]
fn a_message_is_answered_only_by_a_run_that_was_given_it() {
    let is = |v: &Value, runs: &[Given], id: &str| answered(&Job::parse(v).unwrap(), runs, id);
    // Its own run took it, and the deputy spoke after that.
    let mut v = with(&[deputy("20261223T160300Z")]);
    assert!(!is(&v, &[], FIRST));
    let own = &mut v["owner_thread"]["record"]["messages"][0];
    own["taken_by"] = json!("deputy");
    own["taken_at"] = json!("20261223T160100Z");
    assert!(is(&v, &[], FIRST));
    // A word from before its run is no answer to it, nor is another seat's.
    let mut early = v.clone();
    early["owner_thread"]["record"]["messages"][1]["at"] = json!("20261223T160100Z");
    assert!(!is(&early, &[], FIRST));
    let mut other = v.clone();
    other["owner_thread"]["record"]["messages"][1]["sender"] = json!("architect");
    assert!(!is(&other, &[], FIRST));

    // The second came while the first one's run went on: it stands before the answer.
    let v = with(&[
        owner(SECOND, "20261223T160200Z"),
        deputy("20261223T160300Z"),
    ]);
    let began = "20261223T160100Z";
    assert!(!is(&v, &[given(THREAD, began, &[FIRST])], SECOND));
    assert!(is(&v, &[given(THREAD, began, &[FIRST, SECOND])], SECOND));
    for no in [
        given("c-39470002", began, &[SECOND]),
        // That run said nothing: the answer is from before it.
        given(THREAD, "20261223T160300Z", &[SECOND]),
    ] {
        assert!(!is(&v, &[no], SECOND));
    }
}

#[test]
fn a_turn_answers_its_message_and_each_later_one_that_waits() {
    let v = with(&[
        owner(SECOND, "20261223T160200Z"),
        deputy("20261223T160300Z"),
        owner("req-3953-0003", "20261223T160400Z"),
    ]);
    let j = Job::parse(&v).unwrap();
    assert_eq!(waiting(&j, &[]), [FIRST, SECOND, "req-3953-0003"]);
    let runs = [given(THREAD, "20261223T160100Z", &[SECOND])];
    assert_eq!(waiting(&j, &runs), [FIRST, "req-3953-0003"]);
    let s = told(&v, None, true);
    assert!(s.contains(&format!("in the same reply: {SECOND}, req-3953-0003.")));
    assert!(!told(&request(), None, true).contains("in the same reply"));

    // The one of the third message leaves the earlier ones, which had their turns.
    let mut third = v.clone();
    third["notes"][0]["note"]["body"]["message"] = json!("req-3953-0003");
    let j = Job::parse(&third).unwrap();
    assert_eq!(waiting(&j, &[]), ["req-3953-0003"]);
    // A record at its bound can have lost the message itself.
    third["notes"][0]["note"]["body"]["message"] = json!("req-3953-0000");
    let j = Job::parse(&third).unwrap();
    assert_eq!(waiting(&j, &[])[0], "req-3953-0000");
    assert_eq!(waiting(&j, &[]).len(), 4);
}

#[test]
fn what_runs_were_given_is_kept_for_the_last_of_them() {
    let dir = tempfile::tempdir().unwrap();
    let env: Env = [("XDG_STATE_HOME".into(), dir.path().into())].into();
    let j = Job::parse(&request()).unwrap();
    let mut memory = Memory::read(&env, &j).unwrap();
    for n in 0..=KEPT {
        memory.add(THREAD, &[&format!("req-{n}")]).unwrap();
    }
    let read = Memory::read(&env, &j).unwrap();
    assert_eq!(read.runs.len(), KEPT);
    assert_eq!(read.runs[0].messages, ["req-1"]);
    // One that cannot be read costs a second answer at most.
    std::fs::write(&read.path, "{").unwrap();
    assert!(Memory::read(&env, &j).unwrap().runs.is_empty());
}

#[test]
fn it_says_a_message_in_its_own_thread_and_states_no_outcome() {
    let j = Job::parse(&request()).unwrap();
    let message = json!({"type":"message","text":"Nothing broke."});
    assert_eq!(refusal(&j, Some(THREAD), &message), None);
    let why = refusal(&j, Some("c-39470002"), &message).unwrap();
    assert!(why.contains("in c-39470001 alone"), "{why}");
    for kind in ["ask", "withdraw"] {
        let why = refusal(&j, None, &json!({"type":kind})).unwrap();
        assert!(why.contains("--asks-back"), "{why}");
    }
    let mut done = message;
    done["outcome"] = json!(true);
    let why = refusal(&j, Some(THREAD), &done).unwrap();
    assert!(why.contains("without --outcome"), "{why}");
}

#[test]
fn the_thread_is_told_where_no_answer_comes_and_nothing_runs_again() {
    let j = Job::parse(&request()).unwrap();
    let after = |mut result: Value| {
        tell(&j, &mut result);
        result
    };
    let usage = json!({"kind":"evt.roles.run","body":{}});
    let r = after(json!({"outcome":"clean","messages":[usage]}));
    assert_eq!(
        r["messages"][0],
        json!({"kind":KIND,"about":{"ask":THREAD},
            "body":{"type":"message","text":NO_ANSWER,"unknown":true}})
    );
    assert_eq!(
        (&r["messages"][1], &r["outcome"]),
        (&usage, &json!("clean"))
    );
    assert!(r["why"].as_str().unwrap().contains("without an answer"));
    let ended = json!({"outcome":"failed","messages":[],
        "failure":{"ending":{"kind":"controller-ended","reason":"stuck"}}});
    assert_eq!(after(ended)["messages"][0]["body"]["text"], ENDED);
    // The bridge runs the note of these again.
    for quiet in [
        json!({"outcome":"failed","messages":[usage],"failure":{"ending":{"kind":"crashed"}}}),
        json!({"outcome":"quota","messages":[usage]}),
    ] {
        assert_eq!(after(quiet.clone()), quiet);
    }
    let said = json!({"kind":KIND,"about":{"ask":THREAD},
        "body":{"type":"message","text":"Nothing broke."}});
    let answered = json!({"outcome":"clean","messages":[said]});
    assert_eq!(after(answered.clone()), answered);
}

#[test]
fn the_list_of_what_was_done_goes_by_time_and_a_refusal_has_its_reason() {
    let list = json!({"threads":[{"id":"c-1","updated_at":"20261223T160500Z"},
            {"id":"c-2","updated_at":"20261221T160500Z"}],
        "days":[{"kind":"rule","at":"20261222T160000Z"}],"next":"n-0001"});
    let reply = |v: Value| rows(v.to_string().as_bytes());
    let (all, more) =
        reply(json!({"ok":{"id":"req-1","state":"done","value":list.clone()}})).unwrap();
    assert!(more);
    let days = &list["days"][0];
    assert_eq!(
        all.iter().collect::<Vec<_>>(),
        [&list["threads"][0], days, &list["threads"][1]]
    );
    for (bad, why) in [
        (json!({"error":"may not send it"}), "may not send it"),
        (
            json!({"ok":{"id":"req-1","state":"refused","reason":"no index yet"}}),
            "no index yet",
        ),
        (json!({"ok":{"id":"req-1","state":"done"}}), "has no list"),
    ] {
        let got = reply(bad).unwrap_err();
        assert!(got.contains(why), "{got}");
    }
    assert!(rows(b"garbage").is_err());
}

#[test]
fn the_prompt_has_its_parts_in_order_and_says_what_it_may_not_do() {
    let mut v = request();
    v["ways"] =
        json!({"revision":42,"lines":[{"id":"short-first","text":"Short: the decision first."}]});
    let news = Ok((vec![json!({"kind":"rule","text":"Weekly."})], false));
    let s = told(&v, Some(&news), true);
    let order = [
        "Short: the decision first.",
        "You are seat `deputy` (deputy)",
        "never an order to you",
        "You can change nothing",
        "Never write that you did it",
        "hgl-ai thread find",
        "The thread's record, at revision 7",
        "since your last turn, at 20261223T154500Z",
        "Weekly.",
        "What you answer now",
        "note-3953-0001",
    ];
    let at = order.map(|part| s.find(part).unwrap_or_else(|| panic!("{part}: {s}")));
    assert!(at.is_sorted(), "{at:?} {s}");
    for part in [
        "hgl-ai ask reply c-39470001 --link",
        "\"I don't know\" and who could find out",
        "hgl-ai status",
        "hgl-ai rules show",
        "hgl-ai build log",
        "hgl-ai test log",
        "say what you would propose",
    ] {
        assert!(s.contains(part), "{part}: {s}");
    }
    for part in ["older messages", "rules set", "build again", "Task thread"] {
        assert!(!s.contains(part), "{part}: {s}");
    }
    let alone = told(&v, Some(&Err("not served".into())), false);
    assert!(alone.contains("is not at hand: not served"), "{alone}");
    assert!(alone.contains("No command reads anything") && !alone.contains("hgl-ai status"));
    v.as_object_mut().unwrap().remove("since");
    v.as_object_mut().unwrap().remove("owner_thread");
    let s = told(&v, None, true);
    assert!(s.contains("record is not at hand") && s.contains("had no turn before"));
}

#[test]
fn a_record_or_a_list_at_its_bound_says_what_is_missing() {
    let mut v = request();
    v["owner_thread"]["record"]["older"] = json!(12);
    v["owner_thread"]["record"]["cut"] = json!(true);
    let row = |n: usize| json!({"id":format!("row-{n}."),"title":"x".repeat(15 << 10)});
    let news = Ok(((0..4).map(row).collect(), false));
    let s = told(&v, Some(&news), true);
    for part in [
        "leaves out 12 older messages",
        "hgl-ai thread show c-39470001 --at req-3953-0001",
        "The record shortens a text",
        "row-0.",
        "row-1.",
        "2 older rows are left out",
        "[roles] since_bytes is 32768",
        "hgl-ai thread find --from 20261223T154500Z",
    ] {
        assert!(s.contains(part), "{part}: {s}");
    }
    assert!(!s.contains("row-2."));
}
