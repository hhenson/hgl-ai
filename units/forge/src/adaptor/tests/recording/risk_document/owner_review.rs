//! The owner's review document (hgl-ai#2960). A dismissed, replaced or deleted
//! approval and a head that comes back need no webhook to show in the next read.
use super::*;

const DOC: &str = "doc.forge.owner-review.alpha.40";
const LIST: &str = "pulls/40/reviews?page=0";
const KIND: risk::Kind = risk::Kind::OwnerReview;

fn row(id: u64, state: &str, dismissed: bool, commit: &str, user: Value) -> Value {
    json!({"id":id,"state":state,"dismissed":dismissed,"commit_id":commit,"user":user,
        "comments_count":0,"submitted_at":DATE})
}

fn approval(id: u64) -> Value {
    row(id, "APPROVED", false, HEAD, owner())
}

fn opened() -> Value {
    json!({"by":"opened"})
}

/// The rig with the worker of this document too.
struct Owned {
    rig: Rig,
    work: JoinHandle<()>,
}

impl Owned {
    async fn new(listed: Vec<Value>) -> Self {
        let rig = Rig::new().await;
        rig.world(|w| w.listed = Some(listed));
        Self::on(rig)
    }

    /// The owner has approved the head in review 10, and it was read.
    async fn approved() -> Self {
        let owned = Self::new(vec![approval(10)]).await;
        let read = owned.asked("first", opened()).await;
        assert_eq!(read["head"], HEAD);
        assert_eq!(read["visit"], opened());
        assert_eq!(
            read["decision"],
            json!({"state":"decided","review":10,"verdict":"approved","dismissed":false,
                "commit":HEAD,"author":{"id":8,"login":"owner","owner":true},"at":DATE})
        );
        assert_eq!(read.get("withdrawn"), None);
        owned
    }

    fn on(rig: Rig) -> Self {
        let work = tokio::spawn(risk::work(rig.ingress.clone(), KIND));
        Self { rig, work }
    }

    async fn restarted(self) -> Self {
        self.work.abort();
        Self::on(self.rig.restarted().await)
    }

    fn list(&self, rows: Vec<Value>) {
        self.rig.world(|w| w.listed = Some(rows));
    }

    async fn idle(&self) {
        let ingress = &self.rig.ingress;
        ingress.docs.review.idle(ingress.hub.as_ref()).await;
    }

    async fn found(&self) -> Option<Doc> {
        self.rig.bus.connect(ROLE).doc_get(DOC).await.unwrap()
    }

    async fn doc(&self) -> Doc {
        let doc = self.found().await.unwrap();
        valid("doc.forge.owner-review.v1", &doc.value);
        doc
    }

    async fn ask(&self, id: &str, visit: Value) -> hgl_ai_kit::Reply {
        let mut msg = self.rig.request(id, HEAD, visit);
        msg.env.kind = KIND.request().into();
        self.rig.ask(&msg).await
    }

    /// The result that the answer to a new request names.
    async fn asked(&self, id: &str, visit: Value) -> Value {
        let reply = self.ask(id, visit).await;
        assert_eq!(reply.state, ReplyState::Done, "{reply:?}");
        let doc = self.doc().await;
        assert_eq!(doc.value["state"], "read");
        let read = doc.value["read"].clone();
        let named = json!({"revision":doc.revision.0,"refresh":read["refresh"]["id"]});
        assert_eq!(reply.value, Some(named));
        assert_eq!(read["refresh"]["asks"], json!([id]));
        read
    }

    async fn hook(&self, event: &str, action: &str, review: Value) {
        let pull = self.rig.world(|w| w.pull.clone());
        let payload = json!({"action":action,"pull_request":pull,"sender":owner(),
            "review":review});
        delivery(&self.rig.ingress, signed(event, payload))
            .await
            .unwrap();
        self.idle().await;
    }

    fn events(&self) -> usize {
        let stored = self.rig.bus.stored();
        stored.iter().filter(|m| m.place.stream == "EVT").count()
    }
}

#[tokio::test(start_paused = true)]
async fn a_withdrawal_that_no_webhook_told_is_in_the_next_read_and_a_new_approval_counts() {
    let mut dismissed = approval(10);
    dismissed["dismissed"] = json!(true);
    let changes = row(11, "REQUEST_CHANGES", false, HEAD, owner());
    let cases = [
        ("dismissed", vec![dismissed], json!(10), Some(10)),
        // The order of the list chooses nothing.
        (
            "superseded",
            vec![changes, approval(10)],
            json!(11),
            Some(11),
        ),
        ("deleted", vec![], Value::Null, None),
    ];
    for (how, rows, review, next) in cases {
        let owned = Owned::approved().await;
        owned.list(rows.clone());
        let read = owned.asked("b", opened()).await;
        let decision = &read["decision"];
        assert_eq!(decision["review"], review, "{how}");
        let approves = decision["verdict"] == "approved" && decision["dismissed"] == false;
        assert!(!approves, "{how}: {decision}");
        let found = json!({"review":10,"how":how,"refresh":read["refresh"]["id"]});
        assert_eq!(read["withdrawn"], found);
        // It stays with the decision, also after a restart.
        let owned = owned.restarted().await;
        let read = owned.asked("c", opened()).await;
        assert_eq!(read["withdrawn"], found);
        owned.list([rows, vec![approval(13)]].concat());
        let read = owned.asked("d", opened()).await;
        let decision = &read["decision"];
        assert_eq!(decision["review"], 13, "{how}");
        assert_eq!(decision["verdict"], "approved");
        assert_eq!(decision["dismissed"], false);
        let id = &read["refresh"]["id"];
        let found = next.map(|old| json!({"review":old,"how":"superseded","refresh":id}));
        assert_eq!(read.get("withdrawn"), found.as_ref(), "{how}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_older_approval_counts_only_once_the_newer_decision_is_deleted() {
    let owned = Owned::approved().await;
    // The newer one is of another commit, and the older one of the head.
    let newer = row(14, "APPROVED", false, OTHER, owner());
    owned.list(vec![approval(10), newer]);
    let read = owned.asked("b", opened()).await;
    assert_eq!(read["decision"]["review"], 14);
    assert_eq!(read["decision"]["commit"], OTHER);
    assert_eq!(read["withdrawn"]["how"], "superseded");
    owned.list(vec![approval(10)]);
    let read = owned.asked("c", opened()).await;
    assert_eq!(read["decision"]["review"], 10);
    let id = &read["refresh"]["id"];
    let found = json!({"review":14,"how":"deleted","refresh":id});
    assert_eq!(read["withdrawn"], found);
}

#[tokio::test(start_paused = true)]
async fn a_second_stay_at_the_approved_head_needs_a_read_of_its_own() {
    // The head goes away and back between two reads, and while the list is read.
    for during in [false, true] {
        let owned = Owned::approved().await;
        let back = |w: &mut World| {
            let rows = [push(82, OTHER), push(83, HEAD)];
            w.item(40).timeline.extend(rows);
        };
        owned.rig.world(|w| match during {
            true => w.at(LIST, 1, back),
            false => back(w),
        });
        let reply = owned.ask("b", opened()).await;
        assert_eq!(reply.state, ReplyState::Refused, "{during}: {reply:?}");
        let again = json!({"by":"push","push":83});
        assert_eq!(owned.doc().await.value["read"]["visit"], again);
        // The same approval is still in force, and nothing withdrew it.
        let read = owned.asked("c", again.clone()).await;
        assert_eq!(read["visit"], again);
        assert_eq!(read["decision"]["review"], 10);
        assert_eq!(read.get("withdrawn"), None);
    }
}

#[tokio::test(start_paused = true)]
async fn what_cannot_be_read_is_unknown_and_never_none() {
    const MALFORMED: &str = "a row of the review list is malformed";
    const UNVERIFIED: &str = "the owner's account could not be verified";
    let mut no_flag = approval(11);
    no_flag.as_object_mut().unwrap().remove("dismissed");
    let stranger = json!({"id":9,"login":"Owner"});
    let cases = [
        (
            Some(LIST),
            vec![],
            "the review list could not be read to its end",
        ),
        (Some("users/Owner"), vec![], UNVERIFIED),
        (None, vec![no_flag], MALFORMED),
        (None, vec![approval(10)], MALFORMED),
        (
            None,
            vec![row(11, "APPROVED", false, "abc", owner())],
            MALFORMED,
        ),
        (None, vec![row(11, "NEW", false, HEAD, owner())], MALFORMED),
        (
            None,
            vec![row(11, "APPROVED", false, HEAD, Value::Null)],
            MALFORMED,
        ),
        (
            None,
            vec![row(11, "APPROVED", false, HEAD, stranger)],
            UNVERIFIED,
        ),
    ];
    for (down, more, reason) in cases {
        let owned = Owned::approved().await;
        owned.list([vec![approval(10)], more].concat());
        owned.rig.world(|w| w.down.extend(down));
        let read = owned.asked("b", opened()).await;
        let unknown = json!({"state":"unknown","reason":reason});
        assert_eq!(read["decision"], unknown);
        assert_eq!(read.get("withdrawn"), None);
        // What was decided before it is not forgotten.
        owned.rig.world(|w| w.down.clear());
        owned.list(vec![]);
        let read = owned.asked("c", opened()).await;
        assert_eq!(read["decision"], json!({"state":"none"}));
        assert_eq!(read["withdrawn"]["review"], 10);
        assert_eq!(read["withdrawn"]["how"], "deleted");
    }
}

#[tokio::test(start_paused = true)]
async fn only_a_submitted_decision_of_the_owner_counts() {
    let ghost = json!({"id":-1,"login":"Ghost"});
    let others = vec![
        row(12, "COMMENT", false, HEAD, owner()),
        row(14, "APPROVED", false, HEAD, dev()),
        row(15, "REQUEST_REVIEW", false, "", Value::Null),
        row(16, "APPROVED", false, HEAD, ghost),
        row(20, "PENDING", false, HEAD, owner()),
    ];
    let owned = Owned::new(others.clone()).await;
    let read = owned.asked("a", opened()).await;
    assert_eq!(read["decision"], json!({"state":"none"}));
    assert_eq!(read.get("withdrawn"), None);
    // As in v2, a dismissed review of another kind is a decision too.
    let more = vec![approval(10), row(13, "COMMENT", true, "", owner())];
    owned.list([others, more].concat());
    let read = owned.asked("b", opened()).await;
    let decision = &read["decision"];
    assert_eq!(decision["review"], 13);
    assert_eq!(decision["verdict"], "other");
    assert_eq!(decision["dismissed"], true);
    assert_eq!(decision["commit"], Value::Null);
}

#[tokio::test(start_paused = true)]
async fn each_webhook_of_a_review_begins_a_read_and_a_comment_does_not() {
    let owned = Owned::new(vec![]).await;
    owned.idle().await;
    owned.list(vec![approval(10)]);
    let review = json!({"type":"pull_request_review_approved","id":10,"commit_id":HEAD});
    owned
        .hook("pull_request_approved", "reviewed", review.clone())
        .await;
    let read = owned.doc().await.value["read"].clone();
    assert_eq!(read["decision"]["review"], 10);
    assert_eq!(read["refresh"]["causes"], json!(["event"]));
    let stored = owned.rig.bus.stored();
    let event = stored
        .iter()
        .find(|m| m.decode().is_ok_and(|m| m.body["kind"] == "review"));
    let through = read["refresh"]["through"].as_u64().unwrap();
    assert!(through >= event.unwrap().place.seq);

    // This one publishes nothing.
    let events = owned.events();
    let mut dismissed = approval(10);
    dismissed["dismissed"] = json!(true);
    owned.list(vec![dismissed]);
    owned
        .hook("pull_request_approved", "dismissed", review)
        .await;
    let doc = owned.doc().await;
    assert_eq!(doc.value["read"]["decision"]["dismissed"], true);
    assert_eq!(doc.value["read"]["withdrawn"]["how"], "dismissed");
    assert_eq!(owned.events(), events);

    let comment = json!({"id":9,"body":"closes #41","updated_at":DATE,"created_at":DATE,
        "user":dev(),"html_url":"https://forge.example/c/9"});
    owned.rig.world(|w| w.comments = vec![comment.clone()]);
    let payload = json!({"action":"created","issue":{"number":40},"is_pull":true,
        "comment":comment,"sender":dev()});
    delivery(&owned.rig.ingress, signed("issue_comment", payload))
        .await
        .unwrap();
    owned.rig.hook("issues", "label_updated", 12).await;
    owned.idle().await;
    assert!(owned.events() > events);
    assert_eq!(owned.doc().await.revision, doc.revision);
}

#[tokio::test(start_paused = true)]
async fn a_stop_during_a_read_leaves_no_approval_current() {
    let owned = Owned::approved().await;
    let begin = owned.rig.bus.gate(&format!("put:{DOC}"));
    let review = &owned.rig.ingress.docs.review;
    review.read_asked("alpha", 40, "cut");
    begin.reached().await;
    let commit = owned.rig.bus.gate(&format!("put:{DOC}"));
    begin.open();
    commit.reached().await;
    owned.work.abort();
    commit.open();
    let cut = owned.doc().await.value;
    assert_eq!(cut["state"], "refreshing");
    assert_eq!(cut["read"]["decision"]["review"], 10);
    owned.list(vec![]);
    let owned = owned.restarted().await;
    owned.idle().await;
    let doc = owned.doc().await.value;
    assert_eq!(doc["state"], "read");
    assert_eq!(doc["read"]["refresh"]["causes"], json!(["start"]));
    assert_eq!(doc["read"]["decision"], json!({"state":"none"}));
}

#[tokio::test(start_paused = true)]
async fn a_request_for_one_document_does_not_answer_for_the_other() {
    let owned = Owned::approved().await;
    let before = owned.rig.doc().await.unwrap().revision;
    owned.asked("one", opened()).await;
    owned.rig.idle().await;
    let risk = owned.rig.doc().await.unwrap();
    assert_ne!(risk.value["read"]["refresh"]["asks"], json!(["one"]));
    assert!(risk.revision >= before);
    let other = owned.rig.request("one", HEAD, opened());
    assert_eq!(owned.rig.ask(&other).await.state, ReplyState::Refused);
    // An answer given again is the first one.
    assert!(owned.ask("one", opened()).await.repeated);
}

#[tokio::test(start_paused = true)]
async fn the_document_goes_once_the_pull_request_and_its_task_are_closed() {
    let owned = Owned::approved().await;
    owned.rig.world(|w| {
        w.pull["state"] = json!("closed");
        w.pull["closed_at"] = json!(DATE);
        let row = json!({"id":90,"type":"close","created_at":DATE});
        w.item(40).timeline.push(row);
        w.item(40).closed = true;
    });
    let owned = owned.restarted().await;
    owned.idle().await;
    assert_eq!(owned.doc().await.value["state"], "refreshing");
    owned.rig.world(|w| w.item(12).closed = true);
    owned.rig.hook("issues", "closed", 12).await;
    owned.idle().await;
    assert!(owned.found().await.is_none());
}
