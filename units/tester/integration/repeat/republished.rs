//! The builder lost the acknowledgement of its event and published it again, later than the
//! hub knows a repeated id (hgl-ai#6295).
use super::*;
use hgl_ai_kit::{Clock, clock::utc_stamp, testing::layout::DUPLICATE_WINDOW};

const RUNS: &str = "doc.tester.run.";

#[tokio::test]
async fn an_event_published_again_a_day_later_gives_no_second_run_and_fresh_still_does() {
    let mut t = passed_build().await;
    let day = chrono::Duration::from_std(DUPLICATE_WINDOW).unwrap();
    t.p.clock.set(message(&t.built).env.time + day);
    t.built["env"]["time"] = utc_stamp(t.p.clock.now()).into();
    deliver_build(&mut t.p, &mut t.service, &t.built).await;
    t.w.drained().await;
    assert_eq!(t.h.doc_keys(RUNS).await.unwrap().len(), 1);
    assert_eq!(events(&t.p, "evt.tester.verdict").len(), 1);
    assert_eq!(events(&t.p, "evt.tester.run").len(), 2);

    // A run that the owner asks for is another one, and the event does not repeat it either.
    let mut ov = fixture(&t.p, "override.tester.v2", "fresh.json");
    let original = message(&ov).env;
    let lifetime = original.until.unwrap() - original.time;
    let now = t.p.clock.now();
    ov["env"]["time"] = utc_stamp(now).into();
    ov["env"]["until"] = utc_stamp(now + lifetime).into();
    ov["body"]["item"]["id"] = t.first.clone();
    let reply = ask(&mut t.p, &mut t.service, "override.tester.v2", &ov).await;
    assert_eq!(reply, fresh_done(&reply));
    t.w.drained().await;
    t.p.clock.advance(day);
    t.built["env"]["time"] = utc_stamp(t.p.clock.now()).into();
    deliver_build(&mut t.p, &mut t.service, &t.built).await;
    t.w.drained().await;
    let verdicts = events(&t.p, "evt.tester.verdict");
    assert_eq!(verdicts.len(), 2);
    assert_eq!(verdicts[1].body["replaces"], t.first);
    assert_eq!(t.h.doc_keys(RUNS).await.unwrap().len(), 2);
    t.stop().await;
}
