//! An open question to the owner holds its task (#4503).
use super::room::{assigned, full, label, roomy, seat_doc, waits_for};
use super::step::{assign, request, set_aside, take};
use super::*;
use hgl_ai_coordinator::why;

const Q: &str = "q-0123abcd";
const OTHER: &str = "q-89abcdef";

fn key(id: &str) -> String {
    format!("doc.owner.thread.{id}")
}

/// The owner has an open question, which names this issue or pull request.
pub(super) async fn ask(p: &Player, id: &str, issue: Option<&str>) {
    let mut thread = json!({"id":id,"kind":"question","title":"choice","state":"open",
        "seat":"triage","created_at":"20261224T080000Z","updated_at":"20261224T080000Z","seq":1});
    if let Some(issue) = issue {
        thread["issue"] = json!(issue);
    }
    let owner = p.connect("owner");
    owner.doc_create(&key(id), thread).await.unwrap();
}

/// The question is over: `answered`, `withdrawn` or `closed`.
pub(super) async fn answer(p: &Player, id: &str, state: &str) {
    revise(p, "owner", &key(id), |t| t["state"] = json!(state)).await;
}

fn wakes(p: &Player) -> Vec<Message> {
    by_rule(p, "owner-question-over")
}

/// The watcher's word that a question holds a task with a worker.
pub(super) fn holds(p: &Player) -> Vec<Message> {
    by_rule(p, "owner-question-asked")
}

fn by_rule(p: &Player, rule: &str) -> Vec<Message> {
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    sent.filter(|m| m.body["rule"] == rule).collect()
}

/// The newest wake that follows from what the owner's questions say now, which
/// is the `n`th.
pub(super) async fn over(p: &Player, ctx: &Ctx, n: usize) -> Message {
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    let mut found = wakes(p);
    assert_eq!(found.len(), n);
    found.pop().unwrap()
}

/// State holds this text of the first task's issue.
async fn text(p: &Player, body: &str) {
    let state = p.connect("state");
    let key = "doc.state.thread.hgl-ai.2385";
    let old = state.doc_get(key).await.unwrap();
    let edit = old.as_ref().map_or(0, |d| d.revision.0);
    let doc = json!({"repo":"hgl-ai","issue":2385,
        "issue_text":{"title":"a task","author":"hgl-bot","body":body,
            "revision":{"updated_at":"2026-12-24T08:00:00Z","fingerprint":format!("{edit:064x}")}},
        "folded":{"place":1,"id":"text"}});
    match old {
        Some(d) => state.doc_update(key, doc, d.revision).await.unwrap(),
        None => state.doc_create(key, doc).await.unwrap(),
    };
}

async fn handled(ctx: &Ctx, m: &Message) {
    assert_eq!(dispatch().handle(ctx, m).await, Handled::Done);
}

fn reasons(p: &Player) -> Vec<String> {
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    sent.filter(|m| m.body["rule"] == "owner-question")
        .map(|m| m.body["reason"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn a_task_with_an_open_question_takes_no_place_and_starts_once_it_is_over() {
    for (named, state) in [
        (true, "answered"),
        (true, "withdrawn"),
        (false, "answered"),
        (false, "closed"),
    ] {
        let (mut p, unit, ctx, m) = setup().await;
        roomy(&p, 1).await;
        let answering = p.answer_requests(&unit).await;
        if named {
            ask(&p, Q, Some("hgl-ai#2385")).await;
        } else {
            ask(&p, Q, None).await;
            text(&p, "Waits for the owner (`q-0123abcd`).").await;
        }
        handled(&ctx, &m).await;
        assert!(bind_requests(&p).is_empty());
        assert_eq!(waits_for(&p), ["owner"]);
        assert!(reasons(&p)[0].contains(Q), "{:?}", reasons(&p));

        // The only place is still free for the next task.
        let next = label(&p, &m, 2, ("hgl-ai", 77)).await;
        handled(&ctx, &next).await;
        assert_eq!(assigned(&p), [77]);

        // Nothing is over yet, and nothing is said twice.
        hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
        assert!(wakes(&p).is_empty());
        assert_eq!(reasons(&p).len(), 1);

        revise(&p, "rules", "doc.rules.rules", |r| {
            r["tasks_in_hand"] = json!(2);
        })
        .await;
        answer(&p, Q, state).await;
        let wake = over(&p, &ctx, 1).await;
        for _ in 0..2 {
            handled(&ctx, &wake).await;
            assert_eq!(assigned(&p), [77, 2385], "{named} {state}");
        }
        // It is listed no more.
        over(&p, &ctx, 1).await;
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
        assert_eq!(p.refused_reads(&unit), Vec::<String>::new());
    }
}

#[tokio::test]
async fn a_task_waits_for_the_last_of_its_questions() {
    let (p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    ask(&p, Q, Some("hgl-ai#2385")).await;
    ask(&p, OTHER, Some("hgl-ai#2385")).await;
    handled(&ctx, &m).await;
    let said = reasons(&p);
    assert!(said[0].contains(Q) && said[0].contains(OTHER), "{said:?}");

    answer(&p, Q, "answered").await;
    handled(&ctx, &over(&p, &ctx, 1).await).await;
    assert!(assigned(&p).is_empty());
    let said = reasons(&p).pop().unwrap();
    assert!(!said.contains(Q) && said.contains(OTHER), "{said}");

    answer(&p, OTHER, "answered").await;
    handled(&ctx, &over(&p, &ctx, 2).await).await;
    assert_eq!(assigned(&p), [2385]);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_question_that_is_over_or_another_task_s_holds_nothing() {
    for case in ["another issue", "answered", "a conversation"] {
        let (p, unit, ctx, m) = setup().await;
        let answering = p.answer_requests(&unit).await;
        match case {
            "another issue" => ask(&p, Q, Some("hgl-ai#77")).await,
            "answered" => {
                ask(&p, Q, None).await;
                answer(&p, Q, "answered").await;
                text(&p, "The owner decided this in q-0123abcd.").await;
            }
            _ => {
                ask(&p, "c-0123abcd", Some("hgl-ai#2385")).await;
                revise(&p, "owner", &key("c-0123abcd"), |t| {
                    t["kind"] = json!("conversation");
                })
                .await;
            }
        }
        handled(&ctx, &m).await;
        assert_eq!(assigned(&p), [2385], "{case}");
        assert!(reasons(&p).is_empty(), "{case}");
        assert!(answering.findings().is_empty());
    }
}

/// The watcher follows the text of the issue as well as the questions.
#[tokio::test]
async fn an_edit_that_takes_the_question_out_of_the_text_starts_the_task() {
    let (p, unit, ctx, m) = setup().await;
    let answering = p.answer_requests(&unit).await;
    ask(&p, Q, None).await;
    text(&p, "Waits for q-0123abcd.").await;
    handled(&ctx, &m).await;
    assert!(assigned(&p).is_empty());

    let watch = tokio::spawn(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        Default::default(),
        Default::default(),
    ));
    text(&p, "Nothing to decide.").await;
    p.hub.until(|_| !wakes(&p).is_empty()).await;
    watch.abort();
    handled(&ctx, &wakes(&p)[0]).await;
    assert_eq!(assigned(&p), [2385]);
    assert!(answering.findings().is_empty());
}

/// Nothing of the first task goes on, so no event of it offers its place
/// (#4570). The watcher follows the texts of the tasks with a worker as well.
#[tokio::test]
async fn a_question_about_an_idle_task_offers_its_place() {
    for named in [true, false] {
        let (mut p, unit, ctx, _) = full().await;
        let mut binding = bind_requests(&p)[0].body.clone();
        binding.as_object_mut().unwrap().remove("worker");
        seat_doc(&p, 2385, json!([binding]), json!({})).await;
        let answering = p.answer_requests(&unit).await;
        let watch = tokio::spawn(hgl_ai_coordinator::watch(
            ctx.hub.clone(),
            Default::default(),
            Default::default(),
        ));
        if named {
            ask(&p, Q, Some("hgl-ai#2385")).await;
        } else {
            ask(&p, Q, None).await;
            text(&p, "Waits for q-0123abcd.").await;
        }
        p.hub.until(|_| !holds(&p).is_empty()).await;
        watch.abort();
        assert_eq!(assigned(&p), [2385]);
        for _ in 0..2 {
            handled(&ctx, &holds(&p)[0]).await;
            assert_eq!(assigned(&p), [2385, 77], "{named}");
        }
        // A restart says nothing twice.
        hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
        let first = |m: &&Message| m.env.about.as_ref().unwrap().issue == Some(2385);
        assert_eq!(holds(&p).iter().filter(first).count(), 1);
        assert!(answering.findings().is_empty());
        assert_eq!(p.check_published(&unit), Vec::<String>::new());
        assert_eq!(p.refused_reads(&unit), Vec::<String>::new());
    }
}

fn held(p: &Player, issue: u64) -> Vec<Message> {
    let mut said = holds(p);
    said.retain(|m| m.env.about.as_ref().unwrap().issue == Some(issue));
    said
}

/// The question was open, and the watcher had looked, before the worker came.
#[tokio::test]
async fn an_edit_names_a_question_of_a_worker_that_was_bound_after_it() {
    let (p, unit, ctx, _) = full().await;
    let answering = p.answer_requests(&unit).await;
    let mut binding = bind_requests(&p)[0].body.clone();
    binding.as_object_mut().unwrap().remove("worker");
    // The hold of another task shows that the watcher has looked.
    seat_doc(&p, 500, json!([binding]), json!({})).await;
    ask(&p, Q, None).await;
    ask(&p, OTHER, Some("hgl-ai#500")).await;
    let watch = tokio::spawn(hgl_ai_coordinator::watch(
        ctx.hub.clone(),
        Default::default(),
        Default::default(),
    ));
    p.hub.until(|_| !held(&p, 500).is_empty()).await;
    seat_doc(&p, 2385, json!([binding]), json!({})).await;
    text(&p, "Waits for q-0123abcd.").await;
    p.hub.until(|_| !held(&p, 2385).is_empty()).await;
    watch.abort();
    handled(&ctx, &held(&p, 2385)[0]).await;
    assert_eq!(assigned(&p), [2385, 77]);
    assert!(answering.findings().is_empty());
}

/// Each hold offers the place, also a second one by the same question.
#[tokio::test]
async fn a_question_that_the_text_names_again_offers_the_place_again() {
    for seen in [true, false] {
        named_again(seen).await;
    }
}

/// `seen`: the watcher looks between the two edits. Else a task that comes
/// between them is refused, and nothing says that the question was gone.
async fn named_again(seen: bool) {
    let (p, unit, ctx, m) = full().await;
    let answering = p.answer_requests(&unit).await;
    let mut binding = bind_requests(&p)[0].body.clone();
    binding.as_object_mut().unwrap().remove("worker");
    seat_doc(&p, 2385, json!([binding]), json!({})).await;
    let look = async || hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    ask(&p, Q, None).await;
    text(&p, "Waits for q-0123abcd.").await;
    look().await;
    handled(&ctx, &held(&p, 2385)[0]).await;
    assert_eq!(assigned(&p), [2385, 77]);

    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(2);
    })
    .await;
    text(&p, "Nothing to decide.").await;
    if seen {
        handled(&ctx, &over(&p, &ctx, 1).await).await;
    } else {
        let next = label(&p, &m, 4, ("hgl-ai", 88)).await;
        handled(&ctx, &next).await;
    }
    assert_eq!(assigned(&p), [2385, 77]);
    text(&p, "Waits for q-0123abcd.").await;
    look().await;
    assert_eq!(wakes(&p).len(), usize::from(seen));
    let said = held(&p, 2385);
    assert_eq!(said.len(), 2);
    handled(&ctx, &said[1]).await;
    assert_eq!(assigned(&p), [2385, 77, 66]);
    look().await;
    assert_eq!(held(&p, 2385).len(), 2);
    assert!(answering.findings().is_empty());
}

/// The watcher is away while one question takes the place of another, and another
/// event of the task has the coordinator list the new one first.
#[tokio::test]
async fn a_question_that_replaces_another_unseen_offers_the_place_again() {
    let (p, unit, ctx, _) = full().await;
    let answering = p.answer_requests(&unit).await;
    let mut binding = bind_requests(&p)[0].body.clone();
    binding.as_object_mut().unwrap().remove("worker");
    seat_doc(&p, 2385, json!([binding]), json!({})).await;
    let look = async || hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    ask(&p, Q, Some("hgl-ai#2385")).await;
    look().await;
    handled(&ctx, &held(&p, 2385)[0]).await;
    assert_eq!(assigned(&p), [2385, 77]);

    answer(&p, Q, "answered").await;
    ask(&p, OTHER, Some("hgl-ai#2385")).await;
    // N is full, so this event offers no room itself.
    let mut other = held(&p, 2385).remove(0);
    other.env.id = "looks-again".into();
    other.body["rule"] = json!("owner-question-over");
    inject(&p, &mut other);
    handled(&ctx, &other).await;
    assert_eq!(assigned(&p), [2385, 77]);

    revise(&p, "rules", "doc.rules.rules", |r| {
        r["tasks_in_hand"] = json!(2);
    })
    .await;
    look().await;
    let said = held(&p, 2385);
    assert_eq!(said.len(), 2);
    handled(&ctx, &said[1]).await;
    assert_eq!(assigned(&p), [2385, 77, 66]);
    // It is the same hold from here on.
    look().await;
    assert_eq!(held(&p, 2385).len(), 2);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn the_operator_s_step_starts_a_held_task() {
    let (p, unit, ctx, m) = setup().await;
    roomy(&p, 2).await;
    let answering = p.answer_requests(&unit).await;
    ask(&p, Q, Some("hgl-ai#2385")).await;
    handled(&ctx, &m).await;
    assert!(assigned(&p).is_empty());
    let aside = set_aside(take(&ctx, &request("ov-1", 2385, assign())).await);
    assert!(aside.iter().any(|a| a.contains(Q)), "{aside:?}");
    assert_eq!(assigned(&p), [2385]);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn why_names_each_question_that_holds_the_task() {
    let (p, _, ctx, mut m) = setup().await;
    inject(&p, &mut m);
    fold(&p, &m).await;
    timeline(&p, &[&m]).await;
    ask(&p, Q, Some("hgl-ai#2385")).await;
    ask(&p, OTHER, Some("hgl-ai#2385")).await;
    handled(&ctx, &m).await;
    let task = hgl_ai_coordinator::Task {
        repo: "hgl-ai".into(),
        issue: 2385,
    };
    let (done, beside) = why::why(ctx.hub.as_ref(), &task, &Default::default())
        .await
        .unwrap();
    assert!(beside.is_empty(), "{beside:?}");
    let said = done.value["decisions"][0]["reason"].as_str().unwrap();
    assert!(
        said.starts_with("waits for the owner to answer q-0123abcd, q-89abcdef"),
        "{said}"
    );
}
