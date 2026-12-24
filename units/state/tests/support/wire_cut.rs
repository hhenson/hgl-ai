//! A text that came as `wire_cut`: the thread has a fixed sentence and the mark,
//! and nothing of the text.
use super::*;

const KEY: &str = "thread.demo.17";
const PREFIX: &str = "the start of a text too large";

fn cut_on_the_wire(mut v: Value, size: u64) -> Value {
    let b = v["body"].as_object_mut().unwrap();
    b.remove("body");
    b.remove("cut");
    b.insert(
        "wire_cut".into(),
        json!({"prefix":PREFIX,"original_bytes":size}),
    );
    v
}

fn assert_cut(piece: &Value, size: u64) {
    assert_eq!(
        piece["body"],
        format!(
            "[state: this text is not shown. It has {size} bytes and is too large for one \
             message. Read it on the forge.]"
        )
    );
    assert_eq!(piece["wire_cut"], json!({"original_bytes":size}));
    assert!(piece.get("cut").is_none());
}

fn edited_comment(id: u64) -> Value {
    let mut v = example("evt.forge.comment.v1", "edited-reply");
    v["body"]["comment"] = json!(id);
    if id == 501 {
        v["env"]["about"] = json!({"repo":"demo"});
        v["body"]["number"] = json!(17);
    }
    v
}

fn without(mut v: Value, field: &str) -> Value {
    v["body"].as_object_mut().unwrap().remove(field);
    v
}

/// The last event given again to a new projector folds everything again.
async fn assert_replays(c: &Ctx, last: Value, seq: u64) {
    let before = picture(c).await;
    apply(&Projector::default(), c, last, seq).await;
    assert_eq!(picture(c).await, before);
}

#[tokio::test]
async fn a_wire_cut_edit_leaves_nothing_of_the_old_text() {
    let issue = |name| example("evt.forge.issue.v1", name);
    let review = example("evt.forge.review.v1", "changes-with-text");
    let comment = |name| example("evt.forge.comment.v1", name);
    for (at, setup, first, edit) in [
        (
            "/issue_text",
            vec![],
            issue("opened-with-text"),
            issue("edited-with-text"),
        ),
        (
            "/comments/0",
            vec![],
            comment("created-with-text"),
            edited_comment(501),
        ),
        ("/reviews/0", vec![], review.clone(), review.clone()),
        (
            "/reviews/0/findings/0",
            vec![review.clone()],
            comment("finding"),
            edited_comment(502),
        ),
    ] {
        let (_, c) = context();
        let p = Projector::default();
        let mut whole = first;
        whole["body"]["cut"] = json!(300_000);
        let mut events = vec![ready(18, &"a".repeat(40))];
        events.extend(setup);
        events.push(whole.clone());
        let mut seq = 0;
        for v in events {
            seq += 1;
            apply(&p, &c, v, seq).await;
        }
        let shown = get(&c, KEY).await;
        let piece = shown.pointer(at).unwrap();
        assert_eq!(piece["body"], whole["body"]["body"], "{at}");
        assert_eq!(piece["cut"], 300_000);

        let cut = cut_on_the_wire(edit.clone(), 200_000);
        seq += 1;
        apply(&p, &c, cut.clone(), seq).await;
        let shown = get(&c, KEY).await;
        assert_cut(shown.pointer(at).unwrap(), 200_000);
        let all = shown.to_string();
        assert!(!all.contains(PREFIX), "{at}");
        assert!(
            !all.contains(whole["body"]["body"].as_str().unwrap()),
            "{at}"
        );
        assert_replays(&c, cut, seq).await;

        seq += 1;
        apply(&p, &c, edit.clone(), seq).await;
        let shown = get(&c, KEY).await;
        let piece = shown.pointer(at).unwrap();
        assert_eq!(piece["body"], edit["body"]["body"], "{at}");
        assert!(piece.get("wire_cut").is_none() && piece.get("cut").is_none());
        assert_replays(&c, edit, seq).await;
    }
}

#[tokio::test]
async fn a_title_edit_leaves_the_mark_of_the_text() {
    let (_, c) = context();
    let p = Projector::default();
    let opened = example("evt.forge.issue.v1", "opened-with-text");
    let edited = example("evt.forge.issue.v1", "edited-with-text");
    apply(&p, &c, cut_on_the_wire(opened.clone(), 262_144), 1).await;
    let shown = get(&c, KEY).await;
    assert_cut(&shown["issue_text"], 262_144);
    assert_eq!(shown["issue_text"]["title"], opened["body"]["title"]);
    let title = without(edited.clone(), "body");
    apply(&p, &c, title.clone(), 2).await;
    let shown = get(&c, KEY).await;
    assert_cut(&shown["issue_text"], 262_144);
    assert_eq!(shown["issue_text"]["title"], edited["body"]["title"]);
    assert_replays(&c, title, 2).await;
}

#[tokio::test]
async fn a_late_creation_gives_its_text_only_where_there_is_none() {
    // The edit of the text came first.
    let (_, c) = context();
    let p = Projector::default();
    let created = example("evt.forge.comment.v1", "created-with-text");
    apply(&p, &c, cut_on_the_wire(edited_comment(501), 200_000), 1).await;
    let mut late = created.clone();
    late["body"]["cut"] = json!(300_000);
    apply(&p, &c, late.clone(), 2).await;
    let shown = get(&c, KEY).await;
    assert_cut(&shown["comments"][0], 200_000);
    assert_eq!(shown["comments"][0]["author"], created["body"]["author"]);
    assert_replays(&c, late, 2).await;

    // The other way about: the whole text stays, and takes no mark.
    let (_, c) = context();
    let p = Projector::default();
    let edit = edited_comment(501);
    apply(&p, &c, edit.clone(), 1).await;
    apply(&p, &c, cut_on_the_wire(created, 200_000), 2).await;
    let shown = get(&c, KEY).await;
    assert_eq!(shown["comments"][0]["body"], edit["body"]["body"]);
    assert!(shown["comments"][0].get("wire_cut").is_none());

    // Only the title was edited, so the opening's text is the first.
    let (_, c) = context();
    let p = Projector::default();
    let title = without(example("evt.forge.issue.v1", "edited-with-text"), "body");
    apply(&p, &c, title.clone(), 1).await;
    let opened = example("evt.forge.issue.v1", "opened-with-text");
    let opened = cut_on_the_wire(opened, 200_000);
    apply(&p, &c, opened.clone(), 2).await;
    let shown = get(&c, KEY).await;
    assert_cut(&shown["issue_text"], 200_000);
    assert_eq!(shown["issue_text"]["title"], title["body"]["title"]);
    assert_replays(&c, opened, 2).await;
}

#[tokio::test]
async fn a_deleted_comment_takes_its_mark_along() {
    let (_, c) = context();
    let p = Projector::default();
    let created = example("evt.forge.comment.v1", "created-with-text");
    apply(&p, &c, cut_on_the_wire(created.clone(), 200_000), 1).await;
    assert_cut(&get(&c, KEY).await["comments"][0], 200_000);
    let mut deleted = created;
    deleted["body"] = json!({"kind":"comment-deleted","number":17,"comment":501});
    apply(&p, &c, deleted.clone(), 2).await;
    let shown = get(&c, KEY).await;
    assert!(shown.get("comments").is_none());
    assert_replays(&c, deleted, 2).await;
}
