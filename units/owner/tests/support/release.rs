//! `evt.release.question` and the owner's answer to it, on the hub in memory.

use super::*;

const COMMIT: &str = "89abcdef0123456789abcdef0123456789abcdef";
const SESSION: &str = "ses-4c1d";

/// The body of the contract's example `name`.
fn example(name: &str) -> Value {
    let path = format!("release/evt.release.question.v1.examples/ok/{name}.json");
    let value: Value = serde_json::from_str(&CONTRACTS[&path]).unwrap();
    value["body"].clone()
}

fn choose(option: &str) -> Value {
    json!({ "id": Q, "type": "answer", "user": "github:owner-login", "handle": "HPH",
        "choice": "option", "option": option })
}

fn in_session(mut body: Value) -> Value {
    body["session"] = json!(SESSION);
    body
}

fn why(handled: Handled) -> String {
    let Handled::Refused(why) = handled else {
        panic!("{handled:?}")
    };
    why
}

impl Fleet {
    /// Unit release's words, once the unit has read them.
    async fn release_says(&self, up: &mut Running, id: &str, body: Value) -> Handled {
        let about = About {
            repo: Some("demo".into()),
            ask: Some(Q.into()),
            ..About::default()
        };
        let draft = Draft::new("evt.release.question", body).id(id).about(about);
        let release = self.bus.connect("release");
        release.publish(draft).await.unwrap();
        handled(up, id).await
    }

    /// A unit that runs, with the open question of a release.
    async fn release_asked(&self) -> Running {
        let mut up = self.start().await;
        let asked = self.release_says(&mut up, "ask-1", example("ask")).await;
        assert_eq!(asked, Handled::Done);
        up
    }

    /// The owner's words by v2 of their contract.
    async fn says_v2(&self, who: &str, id: &str, body: Value) -> Reply {
        let draft = Draft::new("req.owner.answer", body).v(2).id(id);
        self.ask(who, draft).await
    }
}

#[tokio::test]
async fn a_yes_from_the_page_has_its_session() {
    let fleet = Fleet::new().await;
    let mut up = fleet.release_asked().await;
    let t = fleet.thread(Q).await;
    assert_eq!(
        (&t["state"], &t["kind"], &t["seat"], &t["projects"]),
        (
            &json!("open"),
            &json!("question"),
            &json!("release"),
            &json!(["demo"])
        )
    );
    let card = t["context"].as_str().unwrap();
    for part in [
        format!("Version 0.9.42 at commit {COMMIT}, after 0.9.41.").as_str(),
        "- platform linux-x86_64: passed",
        "- reviews: passed, 1 landing, reviewed",
        "- hgraph#812 A slow start with many keys",
        "- Keep the order of a grown map (#4102)",
        "## 0.9.42",
    ] {
        assert!(card.contains(part), "{part}: {card}");
    }
    assert!(!card.contains("Missing"), "{card}");

    let reply = fleet
        .says_v2("console", "r-1", in_session(choose("yes")))
        .await;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    let events = fleet.events();
    assert_eq!(events.len(), 1);
    let (_, env, body) = &events[0];
    assert_eq!(env["about"], json!({ "repo": "demo" }));
    assert_eq!(
        (&body["id"], &body["option"], &body["session"]),
        (&json!(Q), &json!("yes"), &json!(SESSION))
    );
    assert!(body["relayed"].is_null());
    // Unit release reads the event: no seat gets a note.
    let event = env["id"].as_str().unwrap();
    assert_eq!(handled(&mut up, event).await, Handled::Done);
    assert!(fleet.sent("note.").is_empty());
    let t = fleet.thread(Q).await;
    assert_eq!(t["state"], "answered");
    assert_eq!(
        t["decisions"][0]["line"],
        "Release hgraph 0.9.42: Release 0.9.42"
    );
}

/// What is missing is on the card, before the rest.
#[tokio::test]
async fn a_card_says_what_is_missing() {
    for (name, missing) in [
        (
            "ask-with-something-missing",
            "- The proof on windows-x86_64 failed.",
        ),
        (
            "bugs-not-read",
            "- The known open P1 bugs could not be read.",
        ),
    ] {
        let fleet = Fleet::new().await;
        let mut up = fleet.start().await;
        let asked = fleet.release_says(&mut up, "ask-1", example(name)).await;
        assert_eq!(asked, Handled::Done);
        let t = fleet.thread(Q).await;
        let card = t["context"].as_str().unwrap();
        let at = card.find(missing).unwrap();
        assert!(at < card.find("Proofs:").unwrap(), "{card}");
        assert_eq!(card.contains("- not read"), name == "bugs-not-read");
    }
}

/// A context of the question's own hides none of the release's parts, also where the record
/// has to shorten it.
#[tokio::test]
async fn a_context_of_its_own_comes_after_the_parts() {
    let short = "Asked under an override.".to_owned();
    let long = format!("Asked under an override. {}END", "w".repeat(20 << 10));
    for given in [short, long] {
        let fleet = Fleet::new().await;
        let mut up = fleet.start().await;
        let mut body = example("ask-with-something-missing");
        body["context"] = json!(given);
        let asked = fleet.release_says(&mut up, "ask-1", body).await;
        assert_eq!(asked, Handled::Done);
        let t = fleet.thread(Q).await;
        let card = t["context"].as_str().unwrap();
        let at = |part: &str| card.find(part).unwrap_or_else(|| panic!("{part}: {card}"));
        let parts = [
            at(COMMIT),
            at("- The proof on windows-x86_64 failed."),
            at("- platform windows-x86_64: failed"),
            at("- hgraph#812 A slow start with many keys"),
            at("Asked under an override."),
        ];
        assert!(parts.is_sorted(), "{parts:?}: {card}");
        let full = fleet.show(&["show", Q]).await.unwrap().value;
        assert!(full["context"].as_str().unwrap().ends_with(&given));
    }
}

/// Slack, the operator and a page with no session: none can say yes, or claim a session. The
/// question stays open for the page.
#[tokio::test]
async fn a_yes_counts_from_the_page_alone() {
    let fleet = Fleet::new().await;
    let _up = fleet.release_asked().await;
    let open = fleet.thread(Q).await;
    let yes = || choose("yes");
    let claimed = "only the page has a session";
    let elsewhere = "counts only from the console's page";
    for (n, (who, v, body, part)) in [
        ("slack", 1, yes(), elsewhere),
        ("slack", 2, yes(), elsewhere),
        ("slack", 2, in_session(yes()), claimed),
        ("operator", 1, relayed(yes()), elsewhere),
        ("operator", 2, relayed(yes()), elsewhere),
        ("operator", 2, relayed(in_session(yes())), claimed),
        ("console", 1, yes(), elsewhere),
        ("console", 2, yes(), elsewhere),
        // v1 has no session, so one in it says nothing.
        ("console", 1, in_session(yes()), elsewhere),
        ("slack", 1, in_session(yes()), elsewhere),
    ]
    .into_iter()
    .enumerate()
    {
        let draft = Draft::new("req.owner.answer", body).v(v);
        let reply = fleet.ask(who, draft.id(format!("r-{n}"))).await;
        assert!(refusal(&reply).contains(part), "{who} v{v}: {reply:?}");
    }
    let said = fleet
        .owner_says("console", "r-say", say(Q, "What is in it?"))
        .await;
    assert!(refusal(&said).contains("reads no message"), "{said:?}");
    assert_eq!(fleet.thread(Q).await, open);
    assert!(fleet.events().is_empty() && fleet.pending().await.is_empty());

    let reply = fleet.says_v2("console", "r-yes", in_session(yes())).await;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    assert_eq!(fleet.events()[0].2["session"], SESSION);
}

/// A no lets nothing out, so it is taken from anywhere, and says where it came from.
#[tokio::test]
async fn a_no_from_elsewhere_has_no_session() {
    for (who, body) in [
        ("slack", choose("not_now")),
        ("operator", relayed(choose("not_now"))),
    ] {
        let fleet = Fleet::new().await;
        let _up = fleet.release_asked().await;
        let reply = fleet.says_v2(who, "r-1", body).await;
        assert_eq!(reply.state, State::Done, "{who}: {reply:?}");
        let body = &fleet.events()[0].2;
        assert_eq!(body["option"], "not_now");
        assert!(body["session"].is_null(), "{who}: {body}");
        assert_eq!(body["relayed"] == true, who == "operator");
    }
}

/// An answer to a seat's question has the session too, where the page gives one.
#[tokio::test]
async fn any_answer_of_the_page_has_its_session() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let reply = fleet.says_v2("console", "r-1", in_session(accept(Q))).await;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    assert_eq!(fleet.events()[0].2["session"], SESSION);
    assert_eq!(fleet.notes(1).await.len(), 1);
}

#[tokio::test]
async fn a_withdrawn_question_takes_no_yes() {
    let fleet = Fleet::new().await;
    let mut up = fleet.release_asked().await;
    let gone = fleet
        .release_says(&mut up, "w-1", example("withdraw"))
        .await;
    assert_eq!(gone, Handled::Done);
    assert_eq!(fleet.thread(Q).await["state"], "withdrawn");
    assert_eq!(
        fleet.texts(Q).await,
        ["withdrawn: An open issue has the label release-blocker."]
    );
    let late = fleet
        .says_v2("console", "r-1", in_session(choose("yes")))
        .await;
    assert!(refusal(&late).contains("is withdrawn"), "{late:?}");
    assert!(fleet.events().is_empty());
    // It does not open again.
    let again = fleet.release_says(&mut up, "ask-2", example("ask")).await;
    assert!(why(again).contains("exists"));
    assert_eq!(fleet.thread(Q).await["state"], "withdrawn");
}

/// The process ends between the answer and its event: the next one passes it on once, with
/// the session.
#[tokio::test]
async fn a_restart_keeps_the_session() {
    let thread = format!("doc.owner.thread.{Q}");
    for (name, after) in [
        (thread.as_str(), 1),
        ("evt.owner.answer", 0),
        ("doc.owner.pending.r-1", 1),
    ] {
        let fleet = Fleet::new().await;
        fleet.bus.cut(name, after);
        let up = fleet.release_asked().await;
        let reply = fleet
            .says_v2("console", "r-1", in_session(choose("yes")))
            .await;
        assert_eq!(reply.state, State::Accepted, "{name}: {reply:?}");
        up.stop().await.unwrap();
        let up = fleet.start().await;
        assert!(fleet.pending().await.is_empty(), "{name}");
        up.stop().await.unwrap();
        let events = fleet.events();
        assert_eq!(events.len(), 1, "{name}");
        assert_eq!(events[0].2["session"], SESSION, "{name}");
        assert_eq!(fleet.thread(Q).await["state"], "answered", "{name}");
        assert!(fleet.sent("note.").is_empty(), "{name}");
    }
}

/// One thread is one version and one commit, and no seat has a part in it.
#[tokio::test]
async fn a_release_has_its_thread_to_itself() {
    let fleet = Fleet::new().await;
    let mut up = fleet.release_asked().await;
    let open = fleet.thread(Q).await;
    let again = fleet.release_says(&mut up, "ask-2", example("ask")).await;
    assert_eq!(again, Handled::Done);
    let mut other = example("ask");
    other["release"]["commit"] = json!("0".repeat(40));
    let other = fleet.release_says(&mut up, "ask-3", other).await;
    assert!(why(other).contains("exists"));

    // A seat of the same name, too.
    let seat = Seat::Control {
        name: "release".into(),
    };
    for (id, body) in [
        ("m-1", json!({ "type": "message", "text": "All is well." })),
        (
            "m-2",
            json!({ "type": "withdraw", "reason": "Not needed." }),
        ),
    ] {
        fleet.seat_says(seat.clone(), Q, id, body).await;
        let refused = why(handled(&mut up, id).await);
        assert!(refused.contains("its unit alone speaks"), "{refused}");
    }
    assert_eq!(fleet.thread(Q).await, open);
}

/// Unit release has no part in a seat's question.
#[tokio::test]
async fn a_release_withdraws_no_other_question() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    fleet.question(&mut up).await;
    let gone = fleet
        .release_says(&mut up, "w-1", example("withdraw"))
        .await;
    assert!(why(gone).contains("no question of unit release"));
    assert_eq!(fleet.thread(Q).await["state"], "open");
}

/// Closing a question of unit release sends no note and no `evt.owner.answer`.
#[tokio::test]
async fn a_closed_release_question_sends_no_note() {
    let fleet = Fleet::new().await;
    let _up = fleet.release_asked().await;
    let close = json!({ "way": "close", "item": { "id": Q }, "reason": "superseded" });
    let reply = fleet
        .request("operator", "req.owner.override", "o-1", close)
        .await;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    assert_eq!(fleet.thread(Q).await["state"], "closed");
    assert!(fleet.sent("note.").is_empty());
    assert!(fleet.events().is_empty());
}

/// A release question's rendered context uses `record_kib` rather than `text_kib`, so a 128 KiB
/// release note and a long list of what is missing stay whole in the record before the owner
/// decides.
#[tokio::test]
async fn a_long_release_note_and_missing_list_stay_whole_in_the_record() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    let mut body = example("ask-with-something-missing");
    let missing: Vec<String> = (1..=100)
        .map(|n| format!("Missing check {n}: proof did not finish."))
        .collect();
    let note = format!("## 0.9.42\n\n{}END-OF-NOTE", "x".repeat(131_072 - 24));
    body["release"]["missing"] = json!(missing);
    body["release"]["note"] = json!(note);
    let asked = fleet.release_says(&mut up, "ask-1", body).await;
    assert_eq!(asked, Handled::Done);

    let t = fleet.thread(Q).await;
    assert!(t["cut"].is_null(), "expected unshortened record");
    let card = t["context"].as_str().unwrap();
    assert!(card.contains("- Missing check 100: proof did not finish."));
    assert!(card.ends_with("END-OF-NOTE"));

    let reply = fleet
        .says_v2("console", "r-1", in_session(choose("yes")))
        .await;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    let answered = fleet.thread(Q).await;
    assert_eq!(answered["state"], "answered");
    assert!(answered["cut"].is_null());
    let card = answered["context"].as_str().unwrap();
    assert!(card.ends_with("END-OF-NOTE"));
}

/// Past `record_kib`, a release question's context is shortened at its end so the record stays
/// within `record_kib` (and an override close still fits), while `thread show` reads it whole.
#[tokio::test]
async fn a_release_context_past_record_kib_is_shortened_and_show_reads_it_whole() {
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    let mut body = example("ask-with-something-missing");
    let note = format!("## 0.9.42\n\n{}END-OF-HUGE", "x".repeat(300 << 10));
    body["release"]["note"] = json!(note);
    let asked = fleet.release_says(&mut up, "ask-1", body).await;
    assert_eq!(asked, Handled::Done);

    let t = fleet.thread(Q).await;
    assert_eq!(t["cut"], true);
    let encoded = t.to_string().len();
    assert!(encoded <= 256 << 10, "{encoded}");
    let card = t["context"].as_str().unwrap();
    assert!(card.len() > 16 << 10);
    assert!(card.contains("- The proof on windows-x86_64 failed."));
    assert!(card.contains("shortened in the record"));
    assert!(!card.contains("END-OF-HUGE"));

    let full = fleet.show(&["show", Q]).await.unwrap().value;
    assert!(full["cut"].is_null());
    let text = full["context"].as_str().unwrap();
    assert!(text.ends_with("END-OF-HUGE"));

    let close = json!({ "way": "close", "item": { "id": Q }, "reason": "superseded" });
    let reply = fleet
        .request("operator", "req.owner.override", "o-1", close)
        .await;
    assert_eq!(reply.state, State::Done, "{reply:?}");
    assert_eq!(fleet.thread(Q).await["state"], "closed");
}

/// What the schema lets through and the contract leaves to its reader: each is refused, and
/// opens no thread.
#[tokio::test]
async fn an_ask_that_the_reader_checks_refuse_opens_no_thread() {
    let unread = "no known_bugs";
    let no_override = "something missing and no override";
    let nothing_missing = "an override and nothing missing";
    // Each is of something else, also where it quotes a title with the same words.
    let others = json!([
        "Proofs were set aside by override.",
        "The open release-blockers could not be read.",
        "Open release-blocker: demo#7 (The known open P1 bugs could not be read.)",
    ]);
    let cases = [
        ("bugs-not-read", "missing", Some(json!([])), unread),
        ("bugs-not-read", "missing", Some(others), unread),
        ("bugs-not-read", "override", None, no_override),
        ("ask-with-something-missing", "override", None, no_override),
        (
            "ask-with-something-missing",
            "missing",
            None,
            nothing_missing,
        ),
        (
            "ask-with-something-missing",
            "missing",
            Some(json!([])),
            nothing_missing,
        ),
        ("ask", "override", Some(json!("o-1")), nothing_missing),
    ];
    let fleet = Fleet::new().await;
    let mut up = fleet.start().await;
    for (n, (name, field, value, part)) in cases.into_iter().enumerate() {
        let mut body = example(name);
        let release = body["release"].as_object_mut().unwrap();
        match value {
            Some(value) => release.insert(field.into(), value),
            None => release.remove(field),
        };
        let asked = fleet.release_says(&mut up, &format!("ask-{n}"), body).await;
        let why = why(asked);
        assert!(why.contains(part), "{name} {field}: {why}");
    }
    // None of them took the thread's id. Nothing missing may also be said by an empty list.
    let mut body = example("ask");
    body["release"]["missing"] = json!([]);
    let asked = fleet.release_says(&mut up, "ask-good", body).await;
    assert_eq!(asked, Handled::Done);
    assert_eq!(fleet.thread(Q).await["state"], "open");
}

#[tokio::test]
async fn a_withdraw_with_a_part_of_an_ask_is_refused() {
    let fleet = Fleet::new().await;
    let mut up = fleet.release_asked().await;
    let open = fleet.thread(Q).await;
    for field in ["options", "release"] {
        let mut body = example("withdraw");
        body[field] = example("ask")[field].clone();
        let id = format!("w-{field}");
        let why = why(fleet.release_says(&mut up, &id, body).await);
        assert!(why.contains(&format!("has no {field}")), "{why}");
    }
    assert_eq!(fleet.thread(Q).await, open);
}
