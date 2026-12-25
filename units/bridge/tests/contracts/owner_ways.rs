//! The owner's ways of working in a turn's request (hgl-ai#3985): the lines of its role, and
//! what changed since the session was given them last.
use super::*;

fn way(text: &str, role: &str) -> Value {
    json!({"text":text,"roles":[role]})
}

fn line(id: &str, text: &str) -> Value {
    json!({"id":id,"text":text})
}

impl W {
    /// Set the section `ways` of the rules. Gives their revision.
    async fn ways(&self, ways: Value) -> u64 {
        let mut rules = worker_rules();
        rules["ways"] = ways;
        self.h.change(rules).await;
        let hub = self.h.p.connect("rules");
        hub.doc_get(RULES).await.unwrap().unwrap().revision.0
    }

    /// The next turn of the desk's topic. Gives the request's `ways`.
    async fn talk(&self, id: &str) -> Value {
        let place = self.h.send_task(id).await;
        self.h.ack(&place).await;
        let run = self.roles.runs().pop().unwrap();
        assert_eq!(notes_of(std::slice::from_ref(&run)), [id]);
        run["ways"].clone()
    }
}

#[tokio::test(start_paused = true)]
async fn a_session_is_told_once_what_changed_in_the_owners_ways() {
    let mut w = W::new().await;
    let talked = json!({"outcome":"clean","messages":[],
        "run":{"session":"model-a-[desk-demo#12]","result_ok":true}});
    w.roles.answers(talked.clone());
    let plain = way("Plain words.", "all");
    let other = way("With figures.", "architect");
    let set = |short: &str| json!({"other":other,"plain":plain,"short":way(short, "designer")});
    let one = w.ways(set("Short.")).await;
    let running = w.start().await;
    let (all, short) = (line("plain", "Plain words."), line("short", "Short."));
    let first = json!({"revision":one,"lines":[all, short]});
    assert_eq!(w.talk("first").await, first);
    assert_eq!(w.h.doc(TOPIC).await["bindings"][0]["ways"], first);

    let two = w.ways(set("Two lines.")).await;
    let short = line("short", "Two lines.");
    let changed = json!({"revision":two,"lines":[all, short],
        "since":{"revision":one,"changed":["short"],"gone":[]}});
    // A turn that ran no model told its session nothing.
    w.roles.answers(quiet());
    assert_eq!(w.talk("unread").await, changed);
    w.roles.answers(talked);
    assert_eq!(w.talk("changed").await, changed);
    let same = json!({"revision":two,"lines":[all, short]});
    assert_eq!(w.talk("same").await, same);

    // One is taken back, then the other.
    let three = w.ways(json!({"short":way("Two lines.", "designer")})).await;
    let less = json!({"revision":three,"lines":[short],
        "since":{"revision":two,"changed":[],"gone":[all]}});
    assert_eq!(w.talk("less").await, less);
    let four = w.ways(json!({})).await;
    let none = json!({"revision":four,"lines":[],
        "since":{"revision":three,"changed":[],"gone":[short]}});
    assert_eq!(w.talk("none").await, none);
    assert_eq!(w.talk("still-none").await, Value::Null);

    // The seat's own turn has a new session each time.
    let five = w.ways(set("Short.")).await;
    w.roles.answers(quiet());
    let own = w.h.send("own").await;
    w.h.ack(&own).await;
    let whole = json!({"revision":five,"lines":[all, line("short", "Short.")]});
    assert_eq!(w.roles.runs().last().unwrap()["ways"], whole);
    running.stop().await.unwrap();
    w.check();
}

#[tokio::test(start_paused = true)]
async fn a_worker_whose_role_has_no_lines_gets_none_and_takes_no_wake() {
    let mut w = W::new().await;
    w.ways(json!({"short":way("Short.", "designer")})).await;
    let running = w.start().await;
    w.bind("impl", 1).await;
    let hub = w.h.p.connect("notifier");
    let note = Draft::new("note.wake", wake()).id("astray");
    let astray = hub.send_note_to(&worker("impl"), note).await.unwrap().place;
    let first = w.assign("first").await;
    w.h.ack(&first).await;
    w.h.p
        .hub
        .until(|hub| hub.events(&astray).contains(&Ev::Term))
        .await;
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), ["first"]);
    assert!(runs[0].get("ways").is_none());
    assert!(
        w.h.doc(DOC).await["bindings"][0].get("ways").is_none(),
        "nothing was given"
    );
    running.stop().await.unwrap();
    w.check();
}

/// A first review again has a new session beside the saved one, and the round after it goes
/// on with that. Neither is told of a line that only the session before them had.
#[tokio::test(start_paused = true)]
async fn a_first_review_again_is_not_told_of_a_line_taken_back() {
    let mut w = W::new().await;
    let one = w.ways(json!({"plain":way("Plain words.", "all")})).await;
    let running = w.start().await;
    w.bind("review", 1).await;
    w.roles.answers(json!({"outcome":"clean","messages":[],
        "run":{"session":"model-a-[review-demo#12]","result_ok":true}}));
    for (id, round) in [("one", 1), ("again", 1), ("two", 2)] {
        if id == "again" {
            w.ways(json!({})).await;
        }
        let body = json!({"text":"look","review":{"round":round}});
        let place = w.note("review", id, "note.review", body).await;
        w.h.ack(&place).await;
    }
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), ["one", "again", "two"]);
    let first = json!({"revision":one,"lines":[line("plain", "Plain words.")]});
    assert_eq!(runs[0]["ways"], first);
    for run in &runs[1..] {
        assert_eq!(run["binding"]["session"], "model-a-[review-demo#12]");
        assert!(run.get("ways").is_none());
    }
    running.stop().await.unwrap();
    w.check();
}
