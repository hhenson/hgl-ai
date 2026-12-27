//! A lander status that an `unskip` gives again after EVT was deleted and made
//! again (#6079). Its old place says nothing against the places of today's EVT.
use super::*;
use hgl_ai_kit::Clock;

fn remake(p: &Player) {
    p.clock.advance(chrono::Duration::seconds(1));
    p.hub.remake_stream("EVT");
}

/// What a set-aside keeps of this message: its place and when the hub took it.
fn kept(p: &Player, mut m: Message) -> Message {
    m.place = m.place.with_accepted_at(p.clock.now());
    m
}

async fn land(ctx: &Ctx) -> Value {
    standing(ctx).await["routing"]["land"].clone()
}

fn told(p: &Player) -> Vec<String> {
    let said = decisions(p, "escalate").into_iter();
    said.map(|m| m.body["reason"].as_str().unwrap().to_owned())
        .collect()
}

/// How the old status comes to the coordinator.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Old {
    /// Set aside, and given again after EVT was remade.
    Restored,
    /// The same, by a kit that kept no acceptance time.
    Undated,
    /// Taken in before EVT was remade.
    Saved,
}
const OLD: [Old; 3] = [Old::Restored, Old::Undated, Old::Saved];

/// Remake EVT, with `fresh` and then the old message after it. Each delivery
/// is handled by a new process.
async fn across(p: &Player, ctx: &Ctx, way: Old, old: Message, fresh: &Message) {
    let old = kept(p, old);
    if way == Old::Saved {
        give(ctx, &old).await;
    }
    remake(p);
    give(ctx, fresh).await;
    let old = match way {
        Old::Undated => train::legacy_aside(ctx, &old).await,
        _ => old,
    };
    give(ctx, &old).await;
}

#[tokio::test]
async fn a_missing_receipt_counts_after_a_restored_status() {
    for way in OLD {
        let (mut p, unit, ctx, _a) = queued(carries).await;
        let holds = |seq| re(&p, stands(seq, LATER, "holds"));
        let request = asked(&p)[0].env.id.clone();
        let fresh = holds(52);
        across(&p, &ctx, way, holds(91), &fresh).await;
        let step = land(&ctx).await;
        assert_eq!(step["status"], json!([52, null]), "{way:?}");
        assert_eq!(asks(&p).len(), 1, "{way:?}");

        let missing = names(stands(53, LATER, "missing"), &request);
        give(&ctx, &missing).await;
        let step = land(&ctx).await;
        assert_eq!(
            (&step["state"], &step["request"], &step["denied_at"]),
            (&json!("Queued"), &json!(request), &json!(53)),
            "{way:?}"
        );
        assert_eq!(step["missing"], 53, "{way:?}");
        assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2), "{way:?}");

        // In one EVT a copy and an older status change nothing.
        for m in [&missing, &fresh] {
            give(&ctx, m).await;
            let step = land(&ctx).await;
            assert_eq!(step["status"], json!([53, null]), "{way:?}");
            assert_eq!(step["denied_at"], 53, "{way:?}");
            assert_eq!((asked(&p).len(), asks(&p).len()), (1, 2), "{way:?}");
        }
        // A newer one does.
        let last = names(stands(54, LATER, "holds"), &request);
        give(&ctx, &last).await;
        assert_eq!(land(&ctx).await["denied_at"], 0, "{way:?}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_restored_answer_does_not_take_a_fresh_review_back() {
    for way in [Old::Restored, Old::Undated] {
        for refused in [false, true] {
            let (mut p, unit, ctx, _a) = queued(carries).await;
            let old = if refused {
                refusal(91, "review", "BLOCKED", true)
            } else {
                stands(91, LATER, "missing")
            };
            let fresh = re(&p, stands(52, LATER, "holds"));
            across(&p, &ctx, way, re(&p, old), &fresh).await;
            let step = land(&ctx).await;
            assert_eq!(
                (&step["state"], &step["status"], &step["denied_at"]),
                (&json!("Queued"), &json!([52, null]), &json!(0)),
                "{way:?} {refused}"
            );
            assert_eq!((asked(&p).len(), asks(&p).len()), (1, 1), "{way:?}");
            keeps_contracts(&mut p, &unit);
        }
    }
}

#[tokio::test]
async fn a_saved_refusal_of_the_review_does_not_mask_a_fresh_status() {
    let (mut p, unit, ctx, _a) = queued(carries).await;
    give(&ctx, &re(&p, refusal(91, "review", "BLOCKED", true))).await;
    assert_eq!(land(&ctx).await["denied_at"], 91);
    remake(&p);
    give(&ctx, &re(&p, stands(52, LATER, "holds"))).await;
    let step = land(&ctx).await;
    assert_eq!(
        (&step["status"], &step["denied_at"]),
        (&json!([52, null]), &json!(0))
    );
    keeps_contracts(&mut p, &unit);
}

#[tokio::test]
async fn an_entry_adopted_later_has_the_missing_receipt_of_todays_evt() {
    for way in OLD {
        let (mut p, unit, ctx, _a) = console_asked().await;
        let said = |seq, receipt: &str| names(stands(seq, MAIN, receipt), "console-ask");
        across(&p, &ctx, way, said(91, "holds"), &said(52, "holds")).await;
        let mut missing = said(53, "missing");
        missing.body["review"] = json!({"wrote":["independent"]});
        // An older one of the same EVT comes last.
        for m in [&missing, &missing, &said(52, "holds")] {
            give(&ctx, m).await;
        }
        assert_eq!((asked(&p).len(), asks(&p).len()), (0, 1), "{way:?}");
        // The signoff lets the step stand in that entry.
        give(&ctx, &arch(54, HEAD)).await;
        let step = land(&ctx).await;
        assert_eq!(
            (&step["entry"], &step["denied_at"]),
            (&json!("console-ask"), &json!(53)),
            "{way:?}"
        );
        assert_eq!((asked(&p).len(), asks(&p).len()), (0, 2), "{way:?}");
        keeps_contracts(&mut p, &unit);
    }
}

#[tokio::test]
async fn a_status_kept_before_the_prs_task_is_proved_is_of_todays_evt() {
    for way in OLD {
        let mut wrote = writer(3);
        wrote.body["family"] = json!("gpt");
        let (mut p, unit, ctx) = setup_unopened(14, true, Some(MAIN), Some(wrote)).await;
        revise(&p, "rules", "doc.rules.rules", carries).await;
        let _a = p.answer_requests(&unit).await;
        entries::lists(&p, "console-ask").await;
        let said = |seq, receipt: &str| names(stands(seq, MAIN, receipt), "console-ask");
        across(&p, &ctx, way, said(91, "holds"), &said(52, "holds")).await;
        for m in [said(53, "missing"), said(52, "holds")] {
            give(&ctx, &m).await;
        }
        for m in [
            pr(54, "opened-with-files", HEAD, Some(12)),
            pr(55, "read", HEAD, Some(12)),
            ready(56, HEAD, Some(40)),
        ] {
            give(&ctx, &m).await;
        }
        give(&ctx, &receipt(&asks(&p)[0], 57, NEON, "clean")).await;
        let step = land(&ctx).await;
        assert_eq!(
            (&step["entry"], &step["status"], &step["denied_at"]),
            (&json!("console-ask"), &json!([53, null]), &json!(53)),
            "{way:?}"
        );
        assert_eq!(asked(&p).len(), 0, "{way:?}");
        assert!(told(&p).is_empty(), "{way:?}");
        keeps_contracts(&mut p, &unit);
    }
}
