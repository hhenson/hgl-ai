//! The deputy's message in the turn of a wake opens the conversation of its subject
//! (hgl-ai#5138).

use super::*;

/// The thread of the wakes' subject.
pub(super) const C: &str = "c-d775fe92";

/// The title of their event.
pub(super) const TITLE: &str = "builder rolled back on host-a";

/// The notifier's wake `id` about demo#12, in `thread`.
fn wake(id: &str, thread: &str, title: &str) -> Draft {
    let event = json!({ "kind": "evt.deploy.rolled_back", "id": "e-1", "title": title,
        "link": "https://console.example/hosts" });
    let about = About {
        repo: Some("demo".into()),
        issue: Some(12),
        ask: Some(thread.into()),
        ..About::default()
    };
    let note = Draft::new("note.wake", json!({ "event": event, "stage": "beside" }));
    note.id(id).about(about)
}

/// The deputy's message of the turn that `note` started, with what the bridge writes on it.
pub(super) fn message(note: &str) -> Value {
    json!({ "type": "message", "text": "It is back on the old build.", "note": note,
        "title": TITLE, "issue": "demo#12" })
}

impl Fleet {
    /// The notifier wakes the deputy.
    pub(super) async fn wakes(&self, id: &str, thread: &str, title: &str) {
        self.notes_by("notifier", "deputy", wake(id, thread, title))
            .await;
    }

    async fn notes_by(&self, sender: &str, to: &str, note: Draft) {
        let to = Seat::Control { name: to.into() };
        let hub = self.bus.connect(sender);
        hub.send_note_to(&to, note).await.unwrap();
    }

    async fn is_there(&self, thread: &str) -> bool {
        let docs = ["thread", "opened"].map(|of| format!("doc.owner.{of}.{thread}"));
        let hub = self.owner();
        for doc in docs {
            if hub.doc_get(&doc).await.unwrap().is_some() {
                return true;
            }
        }
        false
    }
}

async fn fleet() -> (Fleet, Running) {
    let fleet = Fleet::new().await;
    fleet.give_deputy(None, &["quick"]).await;
    let up = fleet.start().await;
    (fleet, up)
}

async fn refused(up: &mut Running, id: &str) -> String {
    match handled(up, id).await {
        Handled::Refused(why) => why,
        other => panic!("{id}: {other:?}"),
    }
}

/// Two wakes of one subject have one thread, and the owner's reply there goes to the deputy.
#[tokio::test]
async fn two_wakes_of_a_subject_have_one_thread() {
    let (fleet, mut up) = fleet().await;
    fleet.wakes("wake-1", C, TITLE).await;
    fleet
        .deputy_says("deputy", C, "m-1", message("wake-1"))
        .await;
    assert_eq!(handled(&mut up, "m-1").await, Handled::Done);
    let t = fleet.thread(C).await;
    let fields = ["kind", "state", "seat", "title", "issue"].map(|field| t[field].clone());
    let want = ["conversation", "open", "deputy", TITLE, "demo#12"];
    assert_eq!(fields, want.map(|want| json!(want)));
    assert_eq!(t["messages"][0]["sender"], "deputy");
    assert_eq!(t["messages"][0]["model"], "model-a");

    let title = "builder rolled back on host-b";
    fleet.wakes("wake-2", C, title).await;
    let mut next = message("wake-2");
    next["title"] = json!(title);
    next["text"] = json!("And on host-b.");
    fleet.deputy_says("deputy", C, "m-2", next).await;
    assert_eq!(handled(&mut up, "m-2").await, Handled::Done);
    assert_eq!(
        fleet.texts(C).await,
        ["It is back on the old build.", "And on host-b."]
    );
    assert_eq!(fleet.thread(C).await["title"], want[3]);

    fleet.said("r-1", say(C, "Roll it again.")).await;
    let (_, env, body) = fleet.notes(3).await.remove(2);
    assert_eq!(
        (&env["kind"], &env["to"]),
        (&json!("note.said"), &json!("deputy"))
    );
    assert_eq!(env["about"]["issue"], 12);
    assert_eq!(body["thread"], C);
}

/// The hub gives a message again whose end it does not know: one thread, with it once.
#[tokio::test]
async fn a_message_that_comes_twice_opens_one_thread() {
    let (fleet, mut up) = fleet().await;
    fleet.wakes("wake-1", C, TITLE).await;
    fleet
        .deputy_says("deputy", C, "m-1", message("wake-1"))
        .await;
    assert_eq!(handled(&mut up, "m-1").await, Handled::Done);
    let before = fleet.thread(C).await;
    let of = |m: &hgl_ai_kit::hub::memory::Stored| {
        let v: Value = serde_json::from_slice(&m.bytes).unwrap();
        v["env"]["id"] == "m-1"
    };
    let place = fleet.bus.stored().into_iter().find(of).unwrap().place;
    let msg = fleet.owner().read_at(&place).await.unwrap().unwrap();
    let limits = Tuning::default().limits();
    store::question(fleet.owner().as_ref(), &msg, &limits)
        .await
        .unwrap();
    assert_eq!(fleet.thread(C).await, before);
}

/// Only the deputy, in the turn of a wake, opens a thread: the title proves nothing.
#[tokio::test]
async fn nothing_else_opens_a_thread() {
    let (fleet, mut up) = fleet().await;
    fleet.wakes("wake-1", C, TITLE).await;
    // Not of the notifier, no wake, another seat's, another thread's, or in none.
    let of = |id| wake(id, C, TITLE);
    fleet
        .notes_by("bridge.host-a", "deputy", of("other-1"))
        .await;
    let mut said = of("other-2");
    said.kind = "note.said".into();
    fleet.notes_by("notifier", "deputy", said).await;
    fleet.notes_by("notifier", "seat-ctl", of("other-3")).await;
    fleet.wakes("other-4", "c-00000001", TITLE).await;
    let nowhere = of("other-5").about(About::default());
    fleet.notes_by("notifier", "deputy", nowhere).await;
    let others = ["other-1", "other-2", "other-3", "other-4", "other-5"];
    for note in others.into_iter().chain(["unknown"]) {
        let id = format!("m-{note}");
        fleet.deputy_says("deputy", C, &id, message(note)).await;
        assert!(refused(&mut up, &id).await.contains("no thread"), "{note}");
    }
    // What a role wrote under an older bridge, in the turn of a real wake.
    for (id, field, value) in [
        ("m-own-title", "title", json!("All is well")),
        ("m-own-issue", "issue", json!("demo#13")),
    ] {
        let mut body = message("wake-1");
        body[field] = value;
        fleet.deputy_says("deputy", C, id, body).await;
        assert!(refused(&mut up, id).await.contains("no thread"), "{id}");
    }
    for field in ["title", "issue", "note"] {
        let mut body = message("wake-1");
        body.as_object_mut().unwrap().remove(field);
        let id = format!("m-{field}");
        fleet.deputy_says("deputy", C, &id, body).await;
        assert!(refused(&mut up, &id).await.contains("no thread"), "{field}");
    }
    // Another seat, and the deputy's name from another host.
    let ctl = Seat::Control {
        name: "seat-ctl".into(),
    };
    fleet
        .seat_says(worker(), C, "m-worker", message("wake-1"))
        .await;
    fleet.seat_says(ctl, C, "m-ctl", message("wake-1")).await;
    let about = About {
        ask: Some(C.into()),
        ..About::default()
    };
    let draft = Draft::new("evt.roles.question", message("wake-1"));
    let draft = draft
        .id("m-host")
        .about(about)
        .from_seat("deputy", "deputy");
    let bridge = fleet.bus.connect("bridge.host-b");
    bridge.publish(draft).await.unwrap();
    for id in ["m-worker", "m-ctl", "m-host"] {
        assert!(refused(&mut up, id).await.contains("no thread"), "{id}");
    }
    // A question is opened by its `ask` alone.
    fleet
        .deputy_says("deputy", Q, "m-q", message("wake-1"))
        .await;
    assert!(refused(&mut up, "m-q").await.contains("no thread"));
    assert!(!fleet.is_there(C).await && !fleet.is_there(Q).await);
}

/// A wake for the thread of a question adds a message there, and a question keeps its end.
#[tokio::test]
async fn a_wake_adds_to_a_question() {
    let (fleet, mut up) = fleet().await;
    fleet.question(&mut up).await;
    fleet.said("r-1", accept(Q)).await;
    fleet.wakes("wake-1", Q, TITLE).await;
    fleet
        .deputy_says("deputy", Q, "m-1", message("wake-1"))
        .await;
    assert_eq!(handled(&mut up, "m-1").await, Handled::Done);
    let t = fleet.thread(Q).await;
    assert_eq!(
        (&t["title"], &t["state"]),
        (&json!("Drain wording"), &json!("answered"))
    );
    assert_eq!(
        fleet.texts(Q).await.last().unwrap(),
        "It is back on the old build."
    );
}

/// A closed conversation opens again with the message of a wake, and with no other.
#[tokio::test]
async fn a_closed_thread_opens_again() {
    let (fleet, mut up) = fleet().await;
    let c = fleet.said("r-1", start("The builder")).await;
    let close = json!({ "id": c, "type": "close", "user": "github:owner-login" });
    fleet.said("r-2", close).await;
    fleet
        .deputy_says("deputy", &c, "m-1", message("unknown"))
        .await;
    assert_eq!(handled(&mut up, "m-1").await, Handled::Done);
    assert_eq!(fleet.thread(&c).await["state"], "closed");
    fleet.wakes("wake-1", &c, TITLE).await;
    fleet
        .deputy_says("deputy", &c, "m-2", message("wake-1"))
        .await;
    assert_eq!(handled(&mut up, "m-2").await, Handled::Done);
    let t = fleet.thread(&c).await;
    assert_eq!(
        (&t["title"], &t["state"]),
        (&json!("The builder"), &json!("open"))
    );
}

/// The deputy found a closed conversation on the subject, which is not the wake's own: that one
/// opens again, with its title, and the wake's is not made. What a role wrote itself opens
/// nothing there either.
#[tokio::test]
async fn a_wake_opens_another_closed_thread_again() {
    let (fleet, mut up) = fleet().await;
    let c = fleet.said("r-1", start("The builder")).await;
    let close = json!({ "id": c, "type": "close", "user": "github:owner-login" });
    fleet.said("r-2", close).await;
    fleet.wakes("wake-1", C, TITLE).await;
    let mut own = message("wake-1");
    own["title"] = json!("All is well");
    fleet.deputy_says("deputy", &c, "m-own", own).await;
    assert_eq!(handled(&mut up, "m-own").await, Handled::Done);
    assert_eq!(fleet.thread(&c).await["state"], "closed");
    fleet
        .deputy_says("deputy", &c, "m-1", message("wake-1"))
        .await;
    assert_eq!(handled(&mut up, "m-1").await, Handled::Done);
    let t = fleet.thread(&c).await;
    assert_eq!(
        (&t["title"], &t["state"]),
        (&json!("The builder"), &json!("open"))
    );
    assert!(!fleet.is_there(C).await);
}

/// The bridge cuts a long title at 200 characters, and leaves no space at its end.
#[tokio::test]
async fn a_long_title_may_be_cut_at_a_space() {
    let (fleet, mut up) = fleet().await;
    let cut = "é".repeat(199);
    fleet.wakes("wake-1", C, &format!("{cut} host-a")).await;
    let mut body = message("wake-1");
    body["title"] = json!(cut);
    fleet.deputy_says("deputy", C, "m-1", body).await;
    assert_eq!(handled(&mut up, "m-1").await, Handled::Done);
    assert_eq!(fleet.thread(C).await["title"], json!(cut));
}

/// The thread and the owner's replies have the wake's task, whatever task the role names.
#[tokio::test]
async fn the_task_is_the_wakes() {
    let (fleet, mut up) = fleet().await;
    fleet.wakes("wake-1", C, TITLE).await;
    let about = About {
        repo: Some("other".into()),
        issue: Some(99),
        ask: Some(C.into()),
        ..About::default()
    };
    let draft = Draft::new("evt.roles.question", message("wake-1"));
    let draft = draft.id("m-1").about(about).from_seat("deputy", "deputy");
    let bridge = fleet.bus.connect("bridge.host-a");
    bridge.publish(draft).await.unwrap();
    assert_eq!(handled(&mut up, "m-1").await, Handled::Done);
    assert_eq!(fleet.thread(C).await["issue"], "demo#12");
    fleet.said("r-1", say(C, "Roll it again.")).await;
    let (_, env, _) = fleet.notes(2).await.remove(1);
    assert_eq!(env["kind"], "note.said");
    assert_eq!(env["about"]["repo"], "demo");
    assert_eq!(env["about"]["issue"], 12);
}

/// A unit that may not read the wake opens nothing, and goes on with what comes next.
#[tokio::test]
async fn a_wake_that_cannot_be_read_holds_up_nothing() {
    let (fleet, mut up) = fleet().await;
    fleet.wakes("wake-1", C, TITLE).await;
    let reads = ["evt.>", "doc.rules.>"].map(String::from);
    fleet.bus.reads("owner", &reads);
    fleet
        .deputy_says("deputy", C, "m-1", message("wake-1"))
        .await;
    assert!(refused(&mut up, "m-1").await.contains("no thread"));
    fleet.question(&mut up).await;
}
