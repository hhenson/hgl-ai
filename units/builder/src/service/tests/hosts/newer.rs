//! hgl-ai#7372: the older build of an author is on another host than its newer one.
use super::{away::stop, placement::role_request, *};

const NEW: &str = "20261218-164000-1b0c33";

fn of_author(id: &str, head: &str) -> Message {
    let mut ask = role_request(id);
    ask.env.role = Some("implementor".into());
    ask.env.about.as_mut().unwrap().head = Some(head.into());
    ask.body["head"] = head.into();
    ask.body["purpose"] = "iterate".into();
    ask.body["steps"] = json!(["lint"]);
    ask
}

#[tokio::test(start_paused = true)]
async fn the_host_of_the_older_build_is_woken_and_stops_it() {
    let (memory, _) = fleet();
    let a = Site::new(&memory, LINUX).await;
    let b = Site::new(&memory, MAC).await;
    let asked = json!({"request":of_author(FIRST, &"a".repeat(40)).to_json()});
    let mut old = a.worker.initial(a.h.as_ref(), FIRST, asked);
    old["status"] = "running".into();
    a.h.doc_create(&key(FIRST), old).await.unwrap();
    let cancel = Cancel::default();
    let running = (FIRST.to_owned(), cancel.clone());
    a.worker.active.lock().unwrap().extend([running]);

    b.control("draining").await;
    let asked = json!({"request":of_author(NEW, &"b".repeat(40)).to_json()});
    let new = b.worker.initial(b.h.as_ref(), NEW, asked);
    b.worker.submit(b.h.clone(), new).await.unwrap();
    // Only its own builder stops a build.
    assert!(!cancel.is_cancelled());
    assert_eq!(
        get(b.h.as_ref(), FIRST).await.unwrap().value["status"],
        "running"
    );
    let wake = a.h.doc_get(&owner::late_doc(LINUX)).await.unwrap();
    assert!(wake.is_some());
    a.worker.stop_superseded(a.h.as_ref()).await.unwrap();
    assert!(cancel.is_cancelled());

    let d = get(a.h.as_ref(), FIRST).await.unwrap();
    a.worker
        .finish(a.h.as_ref(), d, Some("ended"))
        .await
        .unwrap();
    let row = get(a.h.as_ref(), FIRST).await.unwrap().value;
    assert_eq!(row["status"], "not-run", "{row}");
    assert_eq!(row["reason"], superseded::reason(NEW), "{row}");
    a.worker.active.lock().unwrap().clear();
    stop(&b.worker).await;
}
