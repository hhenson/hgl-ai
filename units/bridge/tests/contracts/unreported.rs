//! An ask for a helper that nobody serves (hgl-ai#4217), on virtual time.
use super::*;

const DEBUG: &str = "evt-0034-7c1e";
const RUN: &str = "20261218-170500-9c2e41";

/// The ask is on the hub, and its row in the document `name` of its asker.
pub(super) async fn ask_for_a_debugger(w: &W, name: &str) {
    let hub = w.h.p.connect(&w.h.p.identity("bridge"));
    let body = json!({"ask":"debug","run":RUN,"text":"Investigate"});
    let event = Draft::new("evt.roles.asked", body).id(DEBUG).about(demo());
    hub.publish(event).await.unwrap();
    w.amend(PLAYED_HOST, name, |d| {
        d["asks"] = json!([{"id":DEBUG,"kind":"debug","ref":RUN,"ref_kind":"run",
            "turn":"20261217T000000Z-gone","task":{"repo":"demo","issue":12}}]);
    })
    .await;
}

pub(super) fn words(hub: &MemoryHub) -> Vec<Message> {
    let stored = hub.stored().into_iter().map(|s| s.decode().unwrap());
    stored.filter(|m| m.env.kind == "note.report").collect()
}

#[tokio::test(start_paused = true)]
async fn a_worker_goes_on_when_no_report_came_in_time() {
    let mut w = W::new().await;
    w.h.opts.tuning.helper_report_s = 120;
    // A writer's turn with no round end would owe one, which runs alone after it.
    w.roles.answers(wrote(H1));
    let running = w.start().await;
    w.bind("impl", 1).await;
    ask_for_a_debugger(&w, DOC).await;
    w.beats(3).await;
    assert!(words(&w.h.p.hub).is_empty() && w.roles.runs().is_empty());
    w.beats(1).await;
    let doc = w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    assert_eq!(doc["asks"], json!([]));
    let sent = words(&w.h.p.hub);
    assert_eq!((sent.len(), sent[0].env.v), (1, 2));
    w.h.ack(&sent[0].place).await;
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), [json!(sent[0].env.id)]);
    assert_eq!(runs[0]["notes"][0]["matched"]["id"], DEBUG);
    // A restart says it no second time.
    running.stop().await.unwrap();
    let running = w.start().await;
    w.beats(2).await;
    assert_eq!(words(&w.h.p.hub).len(), 1);
    running.stop().await.unwrap();
    w.check();
}

/// The coordinator refuses the ask: the wait ends at once, with its text.
#[tokio::test(start_paused = true)]
async fn a_worker_goes_on_when_the_coordinator_refuses_its_ask() {
    let mut w = W::new().await;
    // A writer's turn with no round end would owe one, which runs alone after it.
    w.roles.answers(wrote(H1));
    let running = w.start().await;
    w.bind("impl", 1).await;
    ask_for_a_debugger(&w, DOC).await;
    w.beats(1).await;
    assert!(w.roles.runs().is_empty());
    let text = "No debugger starts: the role `debug` has no entry in the mix.";
    let body = json!({"of":"debug","ask":DEBUG,"run":RUN,"text":text});
    let about = kit::About {
        ask: Some(DEBUG.into()),
        ..demo()
    };
    let note = Draft::new("note.report", body).v(3);
    let note = note.id("refusal").about(about);
    let hub = w.h.p.connect("coordinator");
    let place = hub.send_note_to(&worker("impl"), note).await.unwrap().place;
    w.h.ack(&place).await;
    let doc = w.until(DOC, |d| d["turns"][0]["published"] == true).await;
    assert_eq!(doc["asks"], json!([]));
    let runs = w.roles.runs();
    assert_eq!(notes_of(&runs), [json!("refusal")]);
    let given = &runs[0]["notes"][0];
    assert_eq!(given["matched"]["id"], DEBUG);
    assert_eq!(given["note"]["body"]["text"], text);
    // The bridge adds no word of its own.
    assert_eq!(words(&w.h.p.hub).len(), 1);
    running.stop().await.unwrap();
    w.check();
}

/// The limit of the host file holds from the next beat, and a bad one does not.
#[tokio::test(start_paused = true)]
async fn the_limit_changes_without_a_restart() {
    let mut w = W::new().await;
    w.roles.answers(quiet());
    let file = w.h.opts.data_dir.join("host.toml");
    let set = |limit: u32| {
        let o = &w.h.opts;
        let (roles, data) = (o.roles.display(), o.data_dir.display());
        let text = format!(
            "[bridge]\nhost='{}'\nroles='{roles}'\ndata_dir='{data}'\n\
             [bridge.tuning]\nhelper_report_s={limit}\n",
            o.host
        );
        std::fs::write(&file, text).unwrap();
    };
    set(7200);
    let mut read = Options::load_from(&file).unwrap();
    read.tree = w.h.opts.tree.clone();
    let running = w.start_as(read).await;
    w.bind("impl", 1).await;
    ask_for_a_debugger(&w, DOC).await;
    w.beats(3).await;
    set(0);
    w.beats(2).await;
    assert!(words(&w.h.p.hub).is_empty());
    set(60);
    w.beats(1).await;
    w.h.p.hub.until(|hub| !words(hub).is_empty()).await;
    // The login of that file is not read here, so the turn itself does not start.
    assert_eq!(words(&w.h.p.hub)[0].body["waited_s"], 60);
    running.stop().await.unwrap();
    w.check();
}

/// A control seat's own ask: the word goes to the topic of its task, whose turn
/// it starts, and the seat waits no more.
#[tokio::test(start_paused = true)]
async fn a_control_seat_is_told_too() {
    let mut w = W::new().await;
    w.h.opts.tuning.helper_report_s = 60;
    w.roles.answers(quiet());
    let running = w.start().await;
    w.h.state("idle", None).await;
    running.stop().await.unwrap();
    ask_for_a_debugger(&w, SEAT).await;
    let running = w.start().await;
    w.beats(3).await;
    w.h.p.hub.until(|hub| !words(hub).is_empty()).await;
    let sent = words(&w.h.p.hub).remove(0);
    w.h.ack(&sent.place).await;
    assert_eq!(w.h.record().await["asks"], json!([]));
    assert_eq!(notes_of(&w.roles.runs()), [json!(sent.env.id)]);
    running.stop().await.unwrap();
    w.check();
}
