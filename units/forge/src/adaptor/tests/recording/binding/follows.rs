//! In a repository that v3 only follows no event's record is written, whatever row it
//! has (#3112). Its webhooks are published as any other's.
use super::*;

const SAVED: [&str; 3] = ["doc.forge.landed.", "doc.forge.receipt.", "doc.forge.tier."];

/// As [`start`], with the line `followed` in the landing settings.
fn follow(bus: &MemoryHub, state: &Arc<StdMutex<Forge>>) -> Arc<Ingress> {
    let mut ingress = start(bus, state);
    Arc::get_mut(&mut ingress).unwrap().rows = following(&["demo"]);
    ingress
}

/// Task 12 has PR 40, by a Ready from before the line.
async fn bound() -> (
    MemoryHub,
    hgl_ai_kit::ScriptedClock,
    Arc<StdMutex<Forge>>,
    Arc<Ingress>,
) {
    let (bus, clock) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let served = start(&bus, &state);
    let ready = ready_note(&served);
    assert_eq!(apply(&served, &ready).await, Handled::Done);
    (bus, clock, state, served)
}

/// A landing, a verdict and a tier decision of PR 40.
async fn hear(ingress: &Ingress, clock: &hgl_ai_kit::ScriptedClock) {
    let hub = ingress.hub.as_ref();
    let mut landing = landed::message(clock, landed::event(Some(12)));
    landing.body["mark"] = json!("followed");
    let done = landings::handle(ingress, hub, &landing).await;
    assert_eq!(done, Handled::Done);
    let receipt = receipt_text::example("evt-1", 10);
    let done = receipts::handle(ingress, hub, &receipt).await;
    assert_eq!(done, Handled::Done);
    let decision = tier_label::decision(11, HEAD, 2);
    let done = tiers::handle(ingress, hub, &decision).await;
    assert_eq!(done, Handled::Done);
}

/// The documents of each kind of record.
async fn saved(ingress: &Ingress) -> Vec<String> {
    let mut keys = Vec::new();
    for prefix in SAVED {
        keys.extend(ingress.hub.doc_keys(prefix).await.unwrap());
    }
    keys
}

/// Let each worker try all that is due.
async fn work(ingress: &Arc<Ingress>, clock: &hgl_ai_kit::ScriptedClock) {
    use hgl_ai_kit::Clock as _;
    let workers = [
        tokio::spawn(landings::work(ingress.clone())),
        tokio::spawn(receipts::work(ingress.clone())),
        tokio::spawn(tiers::work(ingress.clone())),
    ];
    let now = clock.now();
    ingress.landings.idle(now).await;
    ingress.receipts.idle(now).await;
    ingress.tiers.idle(now).await;
    for worker in workers {
        worker.abort();
    }
}

fn nothing_written(state: &StdMutex<Forge>) {
    let f = state.lock().unwrap();
    assert_eq!(f.written, Vec::<String>::new());
    assert_eq!(f.labelled, Vec::<String>::new());
}

#[tokio::test(start_paused = true)]
async fn each_recorded_event_writes_nothing() {
    let (bus, clock, state, _) = bound().await;
    let ingress = follow(&bus, &state);
    hear(&ingress, &clock).await;
    assert_eq!(saved(&ingress).await, Vec::<String>::new());
    work(&ingress, &clock).await;
    nothing_written(&state);
}

#[tokio::test(start_paused = true)]
async fn what_was_saved_before_the_line_is_settled_and_not_written() {
    let (bus, clock, state, served) = bound().await;
    // The same events, where the repository is served. No worker has written yet.
    hear(&served, &clock).await;
    assert_eq!(saved(&served).await.len(), SAVED.len());
    let ingress = follow(&bus, &state);
    landings::load(&ingress).await.unwrap();
    receipts::load(&ingress).await.unwrap();
    tiers::load(&ingress).await.unwrap();
    work(&ingress, &clock).await;
    nothing_written(&state);
    for key in saved(&ingress).await {
        let doc = ingress.hub.doc_get(&key).await.unwrap().unwrap();
        assert_eq!(doc.value["settled"], true, "{key}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_ready_is_refused_and_opens_no_pull_request() {
    let (bus, _) = MemoryHub::scripted();
    let state = Arc::new(StdMutex::new(Forge::default()));
    let ingress = follow(&bus, &state);
    let hub = ingress.hub.as_ref();
    let done = ready::handle(&ingress, hub, &ready_note(&ingress)).await;
    let why = match done {
        Handled::Refused(why) => why,
        other => panic!("not refused: {other:?}"),
    };
    assert!(why.contains("only follows demo"), "{why}");
    assert_eq!(state.lock().unwrap().posts, 0);
    nothing_written(&state);
}

#[tokio::test(start_paused = true)]
async fn its_webhooks_are_published() {
    let (bus, _) = MemoryHub::scripted();
    let mut ingress = receiver(&bus);
    Arc::get_mut(&mut ingress).unwrap().rows = following(&["alpha"]);
    let opened = json!({"action":"opened","issue":issue(12)});
    delivery(&ingress, signed("issues", opened)).await.unwrap();
    let first = bus.stored()[0].decode().unwrap();
    assert_eq!(first.body["kind"], "issue-opened");
}
