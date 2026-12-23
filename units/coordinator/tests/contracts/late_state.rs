//! State reads the same events as the coordinator and can be behind. The task
//! waits for its document then, and nothing waits for the task (#3559).
use super::room::{assigned, end, label, roomy};
use super::*;
use hgl_ai_kit::Level;

const TASK: &str = "doc.state.task.hgl-ai.2385";

/// Take the task's document away. Gives what state writes later.
pub(super) async fn unwritten(p: &Player, m: &Message) -> Value {
    let state = p.connect("state");
    let ready = state.doc_get("doc.state.task.ready").await.unwrap();
    let mut doc = ready.unwrap().value;
    doc["folded"] = json!({"place":m.place.seq,"id":m.env.id});
    revise(p, "state", "doc.state.task.ready", |r| {
        r["issue"] = json!(1);
    })
    .await;
    doc
}

pub(super) async fn written(p: &Player, doc: Value) {
    p.connect("state").doc_create(TASK, doc).await.unwrap();
}

fn wakes(p: &Player) -> Vec<Message> {
    let sent = p.hub.stored().into_iter().map(|s| s.decode().unwrap());
    sent.filter(|m| m.body["rule"] == "task-caught-up")
        .collect()
}

/// The one wake that is due for the wait, and only that one.
pub(super) async fn woken(p: &Player, ctx: &Ctx) -> Message {
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    let mut found = wakes(p);
    assert_eq!(found.len(), 1);
    found.remove(0)
}

async fn waits(ctx: &Ctx) -> Value {
    let doc = ctx.hub.doc_get("doc.coordinator.waits").await.unwrap();
    doc.map_or(json!([]), |d| d.value["waits"].clone())
}

async fn shown(ctx: &Ctx) -> (Level, String) {
    let mut checks = dispatch().checks(ctx).await;
    checks.retain(|c| c.name == "task-documents");
    let check = checks.pop().unwrap();
    (check.level, check.detail)
}

/// A label that is delivered before state has any document of its task.
async fn early() -> (Player, UnitToml, Ctx, Message, Value) {
    let (p, unit, ctx, mut m) = setup().await;
    roomy(&p, 2).await;
    inject(&p, &mut m);
    let doc = unwritten(&p, &m).await;
    (p, unit, ctx, m, doc)
}

#[tokio::test]
async fn a_label_before_its_document_stops_no_other_task_and_starts_when_it_comes() {
    let (mut p, unit, ctx, m, doc) = early().await;
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    assert_eq!(assigned(&p), Vec::<u64>::new());
    let place = m.place.seq;
    assert_eq!(
        waits(&ctx).await,
        json!([{"repo":"hgl-ai","issue":2385,"through":place,"on":"task"}])
    );
    let waiting = format!("waiting for state: hgl-ai#2385 to EVT {place}");
    assert_eq!(shown(&ctx).await, (Level::Ok, waiting));
    // Nothing is due yet, and the label again changes nothing.
    hgl_ai_coordinator::wakes(ctx.hub.as_ref()).await.unwrap();
    assert!(wakes(&p).is_empty());
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);

    let other = label(&p, &m, 50, ("hgl-ai", 77)).await;
    assert_eq!(d.handle(&ctx, &other).await, Handled::Done);
    assert_eq!(assigned(&p), [77]);

    // The watcher of a coordinator that has started again since.
    let watcher = tokio::spawn(hgl_ai_coordinator::watch(ctx.hub.clone()));
    written(&p, doc).await;
    p.hub.until(|_| !wakes(&p).is_empty()).await;
    watcher.abort();
    let wake = woken(&p, &ctx).await;
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), [77, 2385]);
    assert_eq!(waits(&ctx).await, json!([]));
    let none = "no task waits for state".to_owned();
    assert_eq!(shown(&ctx).await, (Level::Ok, none));
    for again in [&m, &wake] {
        assert_eq!(dispatch().handle(&ctx, again).await, Handled::Done);
    }
    assert_eq!(assigned(&p), [77, 2385]);
    assert!(answering.findings().is_empty());
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

#[tokio::test]
async fn a_task_that_is_not_in_the_queue_when_its_document_comes_does_not_start() {
    let (p, unit, ctx, m, mut doc) = early().await;
    let answering = p.answer_requests(&unit).await;
    assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
    doc.as_object_mut().unwrap().remove("queue");
    written(&p, doc).await;
    let wake = woken(&p, &ctx).await;
    assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), Vec::<u64>::new());
    assert_eq!(waits(&ctx).await, json!([]));
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn an_offer_of_room_passes_over_a_task_that_waits_for_its_document() {
    let (p, unit, ctx, m, doc) = early().await;
    let answering = p.answer_requests(&unit).await;
    let d = dispatch();
    assert_eq!(d.handle(&ctx, &m).await, Handled::Done);
    let mut other = end(&m, 50, false);
    other.body["number"] = json!(66);
    assert_eq!(d.handle(&ctx, &other).await, Handled::Done);
    assert_eq!(assigned(&p), Vec::<u64>::new());
    assert_eq!(waits(&ctx).await[0]["issue"], 2385);
    written(&p, doc).await;
    let wake = woken(&p, &ctx).await;
    assert_eq!(d.handle(&ctx, &wake).await, Handled::Done);
    assert_eq!(assigned(&p), [2385]);
    assert!(answering.findings().is_empty());
}

#[tokio::test]
async fn a_cut_at_the_label_or_at_the_wake_loses_no_wait_and_assigns_once() {
    let mut cuts = [0, 0];
    for (i, points) in [
        &["doc.coordinator.pool", "doc.coordinator.waits"][..],
        &[
            "doc.coordinator.pool",
            "doc.coordinator.waits",
            "evt.coordinator.decision",
            IMPL_INBOX,
        ],
    ]
    .into_iter()
    .enumerate()
    {
        for point in points {
            for after in 0.. {
                let (p, unit, ctx, m, doc) = early().await;
                let answering = p.answer_requests(&unit).await;
                // The delivery that is cut, and then given again.
                let cut = async |m: &Message| {
                    let mut d = dispatch();
                    // The hub in memory cuts no note, so its sender fails.
                    if *point != IMPL_INBOX {
                        p.hub.cut(point, after);
                    } else if after == 0 {
                        d.notes = Arc::new(CutDelivery);
                    }
                    let first = d.handle(&ctx, m).await;
                    let whole = first == Handled::Done;
                    assert!(whole || matches!(first, Handled::Stuck(_)), "{first:?}");
                    whole
                };
                let mut whole = i == 0 && cut(&m).await;
                if whole {
                    break;
                }
                assert_eq!(dispatch().handle(&ctx, &m).await, Handled::Done);
                written(&p, doc).await;
                let wake = woken(&p, &ctx).await;
                if i == 1 {
                    whole = cut(&wake).await;
                }
                if whole {
                    break;
                }
                cuts[i] += 1;
                assert_eq!(dispatch().handle(&ctx, &wake).await, Handled::Done);
                assert_eq!(assigned(&p), [2385], "{point} {after}");
                assert_eq!(waits(&ctx).await, json!([]), "{point} {after}");
                assert!(answering.findings().is_empty());
            }
        }
    }
    // The label: the row and its wait. The wake: the row before and after the
    // bind, the decision, the note and the wait.
    assert!(cuts[0] >= 2 && cuts[1] >= 5, "{cuts:?}");
}
