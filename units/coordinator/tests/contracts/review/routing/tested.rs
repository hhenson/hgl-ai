//! The record of the passing Ready run in a review request (#7199).
use super::super::landing::give;
use super::disputes::said;
use super::*;

const NONE: &str = "The coordinator has no result of a passing Ready run at this head.";
const RECORD: &str = "The record of the passing Ready run that the Ready names.";
const EARLIER: &str = "The record of an earlier passing Ready run at this head.";

/// The tester's verdict on a Ready build of the task's implementor.
pub(in crate::review::routing) fn verdict(
    p: &Player,
    id: &str,
    head: &str,
    edit: impl FnOnce(&mut Message),
) -> Message {
    let mut m = event("tester/evt.tester.verdict.v2.examples/ok/ready-merged", 0);
    m.env.id = format!("run-{id}-v");
    let a = m.env.about.as_mut().unwrap();
    a.issue = Some(12);
    a.head = Some(head.into());
    m.body["id"] = json!(id);
    m.body["head"] = json!(head);
    m.body["notify_parts"]["issue"] = json!(12);
    edit(&mut m);
    inject(p, &mut m);
    m
}

pub(in crate::review::routing) const RUN: &str = "20261220-020200-cd0001";

pub(in crate::review::routing) const BUILD: &str = "20261220-020100-ab0001";
const MAKER: &str = "20261220-010000-ab0009";

/// The build of that verdict, with its very head, base and tree.
pub(in crate::review::routing) async fn build(p: &Player, id: &str, edit: impl FnOnce(&mut Value)) {
    let run = example("tester/evt.tester.verdict.v2.examples/ok/ready-merged.json");
    let mut doc = example("builder/doc.builder.build.v2.examples/ok/ready-worker.json");
    doc["id"] = json!(id);
    doc["head"] = json!(HEAD);
    for key in ["base_sha", "tree"] {
        doc[key] = run["body"][key].clone();
    }
    doc["wall_ms"] = json!(61_000);
    doc["steps"] = json!([{"name":"clippy","status":"pass","wall_ms":900}]);
    edit(&mut doc);
    let hub = p.connect(&p.identity("builder"));
    let key = format!("doc.builder.build.{id}");
    hub.doc_create(&key, doc).await.unwrap();
}

pub(in crate::review::routing) async fn run_doc(
    p: &Player,
    id: &str,
    edit: impl FnOnce(&mut Value),
) {
    let mut doc = example("tester/doc.tester.run.v2.examples/ok/ready-worker.json");
    doc["id"] = json!(id);
    doc["head"] = json!(HEAD);
    edit(&mut doc);
    let hub = p.connect(&p.identity("tester"));
    let key = format!("doc.tester.run.{id}");
    hub.doc_create(&key, doc).await.unwrap();
}

/// A Ready as the bridge writes it for the pass of this run.
fn passed(p: &Player, id: &str, run: &str) -> Message {
    let words = format!(
        "Ready\n\nThe bridge added this result after the author's text above.\n\n\
         Release tests passed at this head ({HEAD}).\n\nBuild {BUILD} (pass) on linux/x86_64, \
         host build-a.\n- clippy pass\n\nTest run {run} (pass) on linux/x86_64, host test-a.\n\
         - unit pass"
    );
    said(p, id, HEAD, &words)
}

#[tokio::test]
async fn a_review_request_has_the_record_of_the_run_at_its_head() {
    let (mut p, unit, ctx, _) = setup_route(14, true, false).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    build(&p, BUILD, |_| ()).await;
    let run = verdict(&p, RUN, HEAD, |_| ());
    give(&ctx, &run).await;
    give(&ctx, &run).await;
    // A later run at another head is not this one's.
    let other = verdict(&p, "20261220-030200-cd0002", NEXT, |_| ());
    give(&ctx, &other).await;
    assert!(asks(&p).is_empty());
    give(&ctx, &passed(&p, "ready-1", RUN)).await;
    let notes = asks(&p);
    assert_eq!(notes.len(), 1);
    let shown = text(&notes[0]);
    // It stands outside the quote of the author's words.
    let own = shown.lines().position(|l| l.starts_with(RECORD)).unwrap();
    assert!(shown.lines().position(|l| l == "> Ready").unwrap() < own);
    for line in [
        format!("- head {HEAD}"),
        "- base 1111111111111111111111111111111111111111: merged onto it".into(),
        "- build 20261220-020100-ab0001 on build-a: pass, 1 min 1 s".into(),
        "- test step unit: pass, time not stated".into(),
        "- build step clippy: pass, 900 ms".into(),
    ] {
        assert!(shown.lines().any(|l| l == line), "{line}\n{shown}");
    }
    assert!(shown.contains(&format!("- test run {RUN} on test-a")));
    assert!(!shown.contains("cd0002") && !shown.contains(NONE));
    assert_eq!(p.check_published(&unit), Vec::<String>::new());
}

/// The work of other tasks costs a review request nothing.
#[tokio::test]
async fn a_review_request_lists_no_runs_and_no_builds() {
    let (p, unit, ctx, _) = setup_route(14, true, false).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    build(&p, BUILD, |_| ()).await;
    give(&ctx, &verdict(&p, RUN, HEAD, |_| ())).await;
    let (counting, calls) = altered::counted(&ctx);
    give(&counting, &passed(&p, "ready-1", RUN)).await;
    assert!(text(&asks(&p)[0]).contains(RECORD));
    let calls = calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with("doc_get doc.builder.build."))
    );
    for prefix in ["doc.tester.run.", "doc.builder.build."] {
        let list = format!("doc_keys {prefix}");
        assert!(!calls.contains(&list), "{calls:?}");
    }
}

/// The tester's first version of the verdict is of the head alone.
#[tokio::test]
async fn a_verdict_of_the_first_version_counts_too() {
    let (p, unit, ctx, _) = setup_route(14, true, false).await;
    upgrade(&p, 20);
    let _a = p.answer_requests(&unit).await;
    let run = verdict(&p, RUN, HEAD, |m| {
        m.env.v = 1;
        let body = m.body.as_object_mut().unwrap();
        body.remove("base_sha");
        body.remove("tree");
    });
    give(&ctx, &run).await;
    give(&ctx, &passed(&p, "ready-1", RUN)).await;
    let notes = asks(&p);
    let shown = text(&notes[0]);
    assert!(shown.contains("\n- tree not stated\n- base: none, the head alone\n"));
    assert!(shown.contains("on build-a: its record is gone"));
}

#[tokio::test]
async fn a_run_that_proves_nothing_gives_no_record() {
    for case in ["none", "fail", "gate", "topic", "replaced"] {
        let (p, unit, ctx, _) = setup_route(14, true, false).await;
        upgrade(&p, 20);
        let _a = p.answer_requests(&unit).await;
        if case != "none" {
            let m = verdict(&p, RUN, HEAD, |m| match case {
                "fail" => {
                    m.body["status"] = json!("fail");
                    m.body["word"] = json!("fail");
                }
                "gate" => {
                    m.env.v = 1;
                    m.body["purpose"] = json!("gate");
                    m.body.as_object_mut().unwrap().remove("notify_parts");
                }
                "topic" => {
                    m.body["notify_parts"] =
                        json!({"kind":"topic","name":"designer","repo":"demo","issue":12});
                }
                _ => (),
            });
            give(&ctx, &m).await;
        }
        if case == "replaced" {
            let by = json!({"by":"20261220-040200-cd0003"});
            run_doc(&p, RUN, |doc| doc["replaced"] = by).await;
        }
        give(&ctx, &passed(&p, "ready-1", RUN)).await;
        let notes = asks(&p);
        assert_eq!(notes.len(), 1, "{case}");
        let shown = text(&notes[0]);
        assert!(shown.contains(NONE) && !shown.contains(RECORD), "{case}");
    }
}

#[tokio::test]
async fn a_verdict_of_another_sender_or_task_is_refused() {
    let (p, _, ctx, _) = setup_route(14, true, false).await;
    upgrade(&p, 20);
    let refused = async |m: Message| {
        let done = service().handle(&ctx, &m).await;
        assert!(matches!(done, Handled::Refused(_)), "{done:?}");
    };
    refused(verdict(&p, RUN, HEAD, |m| {
        m.env.sender = "bridge.host-a".into()
    }))
    .await;
    let id = "20261220-020200-cd0004";
    refused(verdict(&p, id, HEAD, |m| {
        m.body["notify_parts"]["issue"] = json!(13);
    }))
    .await;
    let id = "20261220-020200-cd0005";
    refused(verdict(&p, id, HEAD, |m| m.body["head"] = json!(NEXT))).await;
}

/// The tester's rules on what was replaced (`units/tester/src/service/in_force.rs`).
#[tokio::test]
async fn a_run_counts_only_while_its_build_and_what_it_reuses_stand() {
    for (case, counts) in [
        ("head", false),
        ("base_sha", false),
        ("tree", false),
        ("build replaced", false),
        ("maker replaced", false),
        ("maker fenced", true),
        ("maker fenced for this ask", false),
        ("leader replaced", false),
        ("leader's build replaced", false),
        ("leader stands", true),
    ] {
        let (p, unit, ctx, _) = setup_route(14, true, false).await;
        upgrade(&p, 20);
        let _a = p.answer_requests(&unit).await;
        let leader = "20261220-010200-cd0009";
        let by = json!({"by":"20261220-040100-ab0003"});
        let fence = json!({"by":"20261220-040100-ab0003","ready_run":leader});
        let leads = case.starts_with("leader");
        build(&p, BUILD, |doc| match case {
            "head" => doc["head"] = json!(NEXT),
            "base_sha" | "tree" => doc[case] = json!("3".repeat(40)),
            "build replaced" => doc["replaced"] = by.clone(),
            _ if !leads => {
                doc["reused"] = json!({"from":MAKER,"host":"build-b","how":"pass"});
            }
            _ => (),
        })
        .await;
        build(&p, MAKER, |doc| {
            if case == "maker replaced" || case == "leader's build replaced" {
                doc["replaced"] = by.clone();
            }
            if case.starts_with("maker fenced") {
                doc["replaced"] = fence.clone();
            }
            if case == "maker fenced" {
                doc["asked"]["request"]["env"]["id"] = json!("ask-other");
            }
        })
        .await;
        run_doc(&p, leader, |doc| {
            doc["build"] = json!(MAKER);
            if case == "leader replaced" {
                doc["replaced"] = json!({"by":"20261220-040200-cd0003"});
            }
        })
        .await;
        let m = verdict(&p, RUN, HEAD, |m| {
            if leads {
                m.body["reused"] = json!({"from":leader,"host":"test-b","how":"pass"});
            }
        });
        give(&ctx, &m).await;
        give(&ctx, &passed(&p, "ready-1", RUN)).await;
        let notes = asks(&p);
        let shown = text(&notes[0]);
        assert_eq!(shown.contains(RECORD), counts, "{case}\n{shown}");
        assert_eq!(shown.contains(NONE), !counts, "{case}");
        let lost = format!("The Ready names the test run {RUN}. The coordinator has no result");
        assert_eq!(shown.contains(&lost), !counts, "{case}");
    }
}

/// The request goes out for a Ready that waited, and more passed since.
#[tokio::test]
async fn the_record_is_of_the_run_that_the_ready_names() {
    const LATER: &str = "20261220-030200-cd0002";
    const CASES: [&str; 7] = [
        "named",
        "waits by a rule",
        "not named",
        "override",
        "pushed",
        "pushed, other need",
        "only later",
    ];
    for case in CASES {
        let (p, unit, ctx) = setup_unopened(14, true, Some(MAIN), {
            let mut w = writer(3);
            w.body["family"] = json!("gpt");
            Some(w)
        })
        .await;
        upgrade(&p, 20);
        let _a = p.answer_requests(&unit).await;
        if case != "only later" {
            give(&ctx, &verdict(&p, RUN, HEAD, |_| ())).await;
        }
        let ready = match case {
            "named" => passed(&p, "ready-1", RUN),
            // The author's own text can quote the result of a real earlier pass.
            "waits by a rule" | "override" | "pushed" | "pushed, other need" => {
                let mut m = ready(0, HEAD, Some(40));
                m.env.id = "ready-1".into();
                m.body = passed(&p, "unsent", RUN).body;
                let rule = |needs: Value| json!({"id":"compiler","rev":812,"needs":needs});
                match case {
                    "waits by a rule" => m.body["rule"] = rule(json!(["tested-alone"])),
                    "override" => m.body["override"] = json!("request-1"),
                    "pushed" => m.body["rule"] = rule(json!([])),
                    "pushed, other need" => m.body["rule"] = rule(json!(["other"])),
                    _ => unreachable!(),
                }
                inject(&p, &mut m);
                m
            }
            _ => said(&p, "ready-1", HEAD, "Ready"),
        };
        give(&ctx, &ready).await;
        assert!(asks(&p).is_empty(), "{case}");
        // It waits for its pull request, and the same head passes once more.
        give(&ctx, &verdict(&p, LATER, HEAD, |_| ())).await;
        for (id, file) in [("opened", "opened-with-files"), ("read", "read")] {
            let mut m = pr(0, file, HEAD, Some(12));
            m.env.id = id.into();
            inject(&p, &mut m);
            give(&ctx, &m).await;
        }
        let notes = asks(&p);
        assert_eq!(notes.len(), 1, "{case}");
        let shown = text(&notes[0]);
        assert!(!shown.contains(LATER), "{case}");
        let named = matches!(case, "named" | "waits by a rule");
        assert_eq!(shown.contains(RECORD), named, "{case}");
        let earlier = !named && case != "only later";
        assert_eq!(shown.contains(EARLIER), earlier, "{case}");
        assert_eq!(shown.contains(NONE), case == "only later", "{case}");
    }
}

/// A Ready that states its run in `tested`, with nothing of it in the text.
pub(in crate::review::routing) fn stated(p: &Player, id: &str, words: &str) -> Message {
    altered(p, id, words, |body| {
        body["tested"] = json!({"run":RUN,"build":BUILD});
    })
}

fn altered(p: &Player, id: &str, words: &str, edit: impl FnOnce(&mut Value)) -> Message {
    let mut m = ready(0, HEAD, Some(40));
    m.env.id = id.into();
    m.body["text"] = json!(words);
    edit(&mut m.body);
    inject(p, &mut m);
    m
}

#[tokio::test]
async fn the_record_is_of_the_run_that_the_field_states() {
    const OTHER: &str = "20261220-010200-cd0002";
    for case in [
        "field",
        "field before text",
        "beside a rule",
        "override",
        "other build",
        "other build beside a rule",
        "unknown run",
        "replaced",
    ] {
        let (p, unit, ctx, _) = setup_route(14, true, false).await;
        upgrade(&p, 20);
        let _a = p.answer_requests(&unit).await;
        build(&p, BUILD, |_| ()).await;
        if case != "unknown run" {
            give(&ctx, &verdict(&p, RUN, HEAD, |_| ())).await;
        }
        if case == "replaced" {
            let by = json!({"by":"20261220-040200-cd0003"});
            run_doc(&p, RUN, |doc| doc["replaced"] = by).await;
        }
        let quoted = passed(&p, "unsent", OTHER).body["text"].clone();
        let m = altered(&p, "ready-1", "Ready", |body| {
            body["tested"] = json!({"run":RUN,"build":BUILD});
            match case {
                "field before text" => body["text"] = quoted,
                "beside a rule" => {
                    body["rule"] = json!({"id":"compiler","rev":812,"needs":[]});
                }
                "override" => body["override"] = json!("request-1"),
                "other build" => body["tested"]["build"] = json!(MAKER),
                "other build beside a rule" => {
                    body["tested"]["build"] = json!(MAKER);
                    body["rule"] = json!({"id":"compiler","rev":812,"needs":[]});
                }
                _ => (),
            }
        });
        give(&ctx, &m).await;
        let notes = asks(&p);
        assert_eq!(notes.len(), 1, "{case}");
        let shown = text(&notes[0]);
        let counts = matches!(case, "field" | "field before text" | "beside a rule");
        assert_eq!(shown.contains(RECORD), counts, "{case}\n{shown}");
        // An override sets the field aside, as if it were not there.
        assert_eq!(shown.contains(EARLIER), case == "override", "{case}");
        let lost = format!("The Ready names the test run {RUN}. The coordinator has no result");
        let none = !counts && case != "override";
        assert_eq!(shown.contains(&lost), none, "{case}\n{shown}");
        assert_eq!(shown.contains(NONE), none, "{case}");
    }
}
