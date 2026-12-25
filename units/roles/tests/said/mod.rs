//! hgl-ai#3867: a control seat asks the owner, and takes the owner's answer and messages,
//! with the bridge played.
use super::prepared::accept;
use super::*;

const QUESTION: &str = "evt.roles.question";
const USAGE: &str = "evt.roles.run";
const CONVERSATION: &str = "c-39470001";
/// A question of an earlier turn of the seat.
const EARLIER: &str = "q-89ab4567";
const ASK: &str = "hgl-ai ask --title Wording --priority p2 --question 'Keep it?' \
    --option 'a:Keep it' --option 'b:Change it' --suggest a >asked\n";

pub fn kinds(r: &Value) -> Vec<&str> {
    let sent = r["messages"].as_array().unwrap().iter();
    sent.map(|m| m["kind"].as_str().unwrap()).collect()
}

/// Shell for the agent: a command that has to be refused, with the reason in `file`.
pub fn refused(command: &str, file: &str) -> String {
    format!("if hgl-ai {command} >{file} 2>&1; then exit 1; fi\n")
}

impl Fixture {
    pub fn agent(&self, text: &str) {
        fs::write(self.root.join("before"), format!("set -e\n{text}")).unwrap();
    }

    /// The request as the bridge writes it for a note in the topic of demo#12.
    fn in_topic(&self, role: &str, mut note: Value) -> Value {
        let topic = json!({"kind":"topic","name":role,"repo":"demo","issue":12});
        note["env"]["to"] = json!(role);
        let mut req = assign();
        req.as_object_mut().unwrap().remove("create");
        req["turn_id"] = json!(format!("20261219T100000Z-host-a-{role}-demo-12-1-1"));
        req["role"] = json!(role);
        req["seat"] = json!({"kind":"control","name":role});
        req["target"] = json!({"kind":"inbox"});
        req["topic"] = json!({"seat":topic});
        req["topics"] = json!([topic]);
        req["notes"][0]["note"] = note;
        let session = format!("sessions/topic.{role}.demo.12.1");
        fs::write(self.root.join("session"), session).unwrap();
        req
    }

    /// The request for the owner's message in a conversation that names no task.
    pub fn in_inbox(&self, role: &str) -> Value {
        let path = "roles/note.said.v1.examples/ok/in-a-thread-no-model.json";
        let mut req = self.in_topic(role, contract(path));
        for key in ["topic", "topics", "thread"] {
            req.as_object_mut().unwrap().remove(key);
        }
        req["binding"].as_object_mut().unwrap().remove("number");
        req["turn_id"] = json!(format!("20261219T100000Z-host-a-{role}-1-1"));
        let session = format!("sessions/control.{role}.1");
        fs::write(self.root.join("session"), session).unwrap();
        req
    }

    /// The turn took no tree and made no round end.
    pub fn no_tree(&self, r: &Value) {
        assert!(self.tree.runs().is_empty() && self.free.runs().is_empty());
        for key in ["round_end", "owed_end", "handoff"] {
            assert!(r.get(key).is_none(), "{key}: {r}");
        }
        assert_eq!(r["record"]["can_write"], false);
        assert!(r["record"].get("start_head").is_none(), "{r}");
    }
}

fn answer(id: &str) -> Value {
    let mut note = contract("roles/note.answer.v1.examples/ok/answer.json");
    note["env"]["about"]["ask"] = json!(id);
    note
}

#[test]
fn a_control_seat_asks_and_replies_to_the_answer_with_an_outcome() {
    let f = Fixture::control("controller");
    let mut escalation = contract("roles/note.escalate.v1.examples/ok/review-route.json");
    escalation["env"]["about"]["issue"] = json!(12);
    let req = f.in_topic("controller", escalation);
    f.agent(ASK);
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(kinds(&r), [QUESTION, USAGE]);
    let text = f.text("asked");
    let id = text.lines().next().unwrap();
    let asked = &r["messages"][0];
    let about = json!({"repo":"demo","issue":12,"ask":id});
    assert_eq!(asked["about"], about);
    assert_eq!(asked["body"]["issue"], "demo#12");

    let mut req = f.in_topic("controller", answer(id));
    f.agent(&format!(
        "{}{}hgl-ai ask reply {id} --outcome --body 'The wording is kept.' >sent\n\
         hgl-ai ask withdraw {EARLIER} >sent\n",
        refused(&format!("ask withdraw {id}"), "late"),
        refused("note send --kind done --body settled", "note"),
    ));
    for session in ["new", "resume"] {
        let (r, prepared) = f.bound(&req, accept);
        assert_eq!(r["outcome"], "clean", "{r}");
        f.no_tree(&r);
        assert_eq!(
            prepared.unwrap(),
            json!({"turn_id":req["turn_id"],"binding":1,"writes":false,
                "start_head":null,"session":session})
        );
        assert_eq!(kinds(&r), [QUESTION, QUESTION, USAGE]);
        assert_eq!(r["messages"][0]["about"], about);
        assert_eq!(
            r["messages"][0]["body"],
            json!({"type":"message","text":"The wording is kept.","outcome":true})
        );
        assert_eq!(r["messages"][1]["body"]["type"], "withdraw");
        assert!(f.text("late").contains("no open question of this seat"));
        assert!(f.text("note").contains("sends no note"));
        let prompt = f.text("prompt");
        assert!(prompt.contains(&format!("ask reply {id} --outcome")));
        assert_eq!(prompt.contains("Task thread"), session == "new");
        req["topic"]["session"] = r["run"]["session"].clone();
        req.as_object_mut().unwrap().remove("thread");
    }
}

#[test]
fn a_conversation_that_names_no_task_gets_its_reply_from_the_inbox() {
    let f = Fixture::control("designer");
    let req = f.in_inbox("designer");
    f.agent(&format!(
        "{}hgl-ai ask reply {CONVERSATION} --body 'Nothing broke.' >sent\n{ASK}",
        refused(&format!("ask withdraw {CONVERSATION}"), "conversation"),
    ));
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.no_tree(&r);
    assert_eq!(kinds(&r), [QUESTION, QUESTION, USAGE]);
    assert_eq!(
        r["messages"][0],
        json!({"kind":QUESTION,"about":{"ask":CONVERSATION},
            "body":{"type":"message","text":"Nothing broke."}})
    );
    // Nothing of the turn names a task or a binding, which it does not have.
    let asked = &r["messages"][1];
    assert!(asked["about"].get("repo").is_none() && asked["body"].get("issue").is_none());
    let usage = &r["messages"][2];
    assert!(usage.get("about").is_none(), "{usage}");
    for stated in [&usage["body"], &r["record"]] {
        assert!(stated.get("task").is_none() && stated.get("binding").is_none());
        assert_eq!(stated["seat"], req["seat"]);
    }
    let binding = json!({"seat":req["seat"],"number":req["notes"][0]["seq"]});
    assert_eq!(f.location.runs()[0]["request"]["binding"], binding);
    let runs = f.run.runs();
    let args = runs[0]["args"].as_array().unwrap();
    assert!(args.windows(2).any(|w| w == ["--serves", "designer"]));
    assert!(!args.contains(&json!("--resume")));
}

#[test]
fn a_message_of_the_owner_without_a_reply_fails_the_turn() {
    let f = Fixture::control("architect");
    let req = f.in_inbox("architect");
    f.agent(ASK);
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "failed", "{r}");
    let why = r["failure"]["why"].as_str().unwrap();
    assert!(
        why.contains(CONVERSATION) && why.contains("got no reply"),
        "{why}"
    );
    assert!(r["failure"].get("task").is_none(), "{r}");
    // What it asked has its id already, and goes out.
    assert_eq!(kinds(&r), [QUESTION, USAGE]);

    // Words in no thread have none to reply in.
    let said = contract("roles/note.said.v1.examples/ok/said.json");
    let req = f.in_topic("architect", said);
    f.agent("");
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    assert_eq!(kinds(&r), [USAGE]);
}

#[test]
fn an_answer_without_its_outcome_fails_the_turn() {
    let f = Fixture::control("designer");
    let req = f.in_topic("designer", answer(EARLIER));
    let plain = format!("hgl-ai ask reply {EARLIER} --body 'Which one?' >sent\n");
    for (text, sent) in [("", &[USAGE][..]), (&plain, &[QUESTION, USAGE])] {
        f.agent(text);
        let r = f.turn(&req);
        assert_eq!(r["outcome"], "failed", "{r}");
        let why = r["failure"]["why"].as_str().unwrap();
        assert!(why.contains(EARLIER) && why.contains("no outcome"), "{why}");
        assert_eq!(kinds(&r), sent);
    }
}

#[test]
fn a_question_beside_a_signoff_goes_out_and_is_no_answer_to_it() {
    let f = Fixture::architect();
    let req = f.signoff();
    f.agent(ASK);
    f.signed(&req, "clean", &[QUESTION, "evt.roles.signoff"]);
    assert!(f.text("prompt").contains("hgl-ai ask --title"));
    fs::remove_file(f.root.join("receipt")).unwrap();
    let r = f.signed(&req, "failed", &[QUESTION]);
    names(
        &r,
        "missing sign-off",
        &["hgl-ai land override merge demo#40"],
    );
}

#[test]
fn a_session_that_goes_on_is_told_a_changed_line_once() {
    let f = Fixture::control("designer");
    let ways = |name: &str| {
        let path = format!("roles/cmd.roles.turn.v2.examples/ok/{name}.json");
        contract(&path)["request"]["ways"].take()
    };
    let mut req = f.in_topic("designer", answer(EARLIER));
    f.agent(&format!(
        "hgl-ai ask reply {EARLIER} --outcome --body 'It is kept.' >sent\n"
    ));
    let mut changed = ways("ways-changed");
    let since = changed.as_object_mut().unwrap().remove("since").unwrap();
    let mut told = |ways: Value| {
        req["ways"] = ways;
        let (r, _) = f.bound(&req, accept);
        assert_eq!(r["outcome"], "clean", "{r}");
        req["topic"]["session"] = r["run"]["session"].clone();
        f.text("prompt")
    };
    let first = told(ways("ways-first-in-session"));
    // Only what is said of the layers comes before them.
    let at = first.find("The owner's ways of working, at revision 42");
    assert!(at.is_some() && at < first.find("You are seat"), "{first}");
    let mut with = changed.clone();
    with["since"] = since;
    let second = told(with);
    for part in ["- link-each: ", "Taken back", "- times-gst: "] {
        assert!(second.contains(part), "{part}: {second}");
    }
    assert!(!second.contains("- plain-words: "), "{second}");
    let third = told(changed);
    assert!(!third.contains("ways of working"), "{third}");
}

#[test]
fn a_closed_question_starts_a_turn_that_owes_no_outcome() {
    let f = Fixture::control("controller");
    let note = contract("roles/note.answer.v1.examples/ok/closed-without-an-answer.json");
    let id = note["env"]["about"]["ask"].as_str().unwrap().to_owned();
    let req = f.in_topic("controller", note);
    f.agent(&format!(
        "{}{}",
        refused(&format!("ask withdraw {id}"), "late"),
        refused("note send --kind done --body settled", "note"),
    ));
    let r = f.turn(&req);
    assert_eq!(r["outcome"], "clean", "{r}");
    f.no_tree(&r);
    assert_eq!(kinds(&r), [USAGE]);
    assert!(f.text("late").contains("no open question of this seat"));
    assert!(f.text("note").contains("sends no note"));
    let prompt = f.text("prompt");
    for part in [
        id.as_str(),
        "operator's reason",
        "no decision of the owner",
        "owe no outcome",
        "asked again as q-feedf00e",
    ] {
        assert!(prompt.contains(part), "{part}: {prompt}");
    }
    let outcome = format!("ask reply {id} --outcome");
    for absent in ["owner's words", outcome.as_str(), "Without that outcome"] {
        assert!(!prompt.contains(absent), "{absent}: {prompt}");
    }
}
