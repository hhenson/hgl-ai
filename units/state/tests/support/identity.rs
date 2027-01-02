//! Work and questions that outlive a PR link, and late review identity.
use super::*;

#[tokio::test]
async fn pr_only_run_ends_on_the_task_that_displayed_it_before_sendback() {
    let head = "b".repeat(40);
    let about = json!({"repo":"demo","pr":40,"head":head});
    let mut start = example("evt.tester.run.v1", "gate-release-started");
    let mut progress = example("evt.tester.progress.v1", "suite-ends");
    let mut end = example("evt.tester.run.v1", "custom-ended");
    for event in [&mut start, &mut progress, &mut end] {
        event["env"]["about"] = about.clone();
        event["body"].as_object_mut().unwrap().remove("task");
    }
    progress["body"]["work"]["id"] = start["body"]["run"].clone();
    end["body"]["run"] = start["body"]["run"].clone();
    end["body"]["kind"] = json!("release");
    end["body"]["counts"] = json!({"passed":1,"failed":0});
    end["body"]["passed"] = json!(true);
    let mut pass = example("evt.tester.verdict.v1", "gate-pass");
    pass["env"]["about"] = about;
    pass["body"]["repo"] = json!("demo");
    pass["body"]["head"] = json!(head);
    pass["body"]["build"] = start["body"]["build"].clone();
    pass["body"]["id"] = start["body"]["run"].clone();
    let mut sendback = decision("sendback", 115924);
    sendback["env"]["about"] = demo_landing()["env"]["about"].clone();
    for show_progress in [false, true] {
        let mut events = vec![ready(40, &head), start.clone()];
        if show_progress {
            events.push(progress.clone());
        }
        let before = events.len() - 1;
        events.extend([sendback.clone(), end.clone(), pass.clone(), demo_landing()]);
        let states = replay_steps(&events).await;
        let old = "doc.state.task.demo.17";
        let new = "doc.state.task.demo.12";
        assert_eq!(states[before][old]["state"]["name"], "TESTING");
        assert_eq!(states[before][old].get("progress").is_some(), show_progress);
        for state in &states[before + 2..=before + 3] {
            assert_eq!(state[old]["state"]["name"], "QUEUED");
            assert!(state[old].get("progress").is_none());
            assert!(state[old].get("pr").is_none());
            assert_eq!(state[new]["slot"]["seq"], 115924);
            assert_eq!(state[new]["pr"]["number"], 40);
        }
        assert_eq!(states.last().unwrap()[new]["state"]["name"], "DONE");
    }
}

#[tokio::test]
async fn retry_retires_only_the_wait_identified_by_its_run() {
    let stop = headless_test();
    let mut progress = example("evt.tester.progress.v1", "suite-ends");
    progress["body"]["work"]["id"] = stop["body"]["id"].clone();
    let mut pass = example("evt.tester.verdict.v1", "gate-pass");
    pass["env"]["about"] = stop["env"]["about"].clone();
    pass["body"].as_object_mut().unwrap().remove("head");
    pass["body"]["build"] = stop["body"]["build"].clone();
    pass["body"]["retry_of"] = stop["body"]["id"].clone();
    let mut other = stop.clone();
    other["env"]["about"] = json!({"repo":"hgl-ai","issue":12,"pr":2421});
    other["body"]["id"] = json!("20261218-172241-4b5c6e");
    for (a, b) in [(&stop, &pass), (&pass, &stop)] {
        let states = replay_steps(&[other.clone(), progress.clone(), a.clone(), b.clone()]).await;
        let task = "doc.state.task.hgl-ai.2448";
        if a == &stop {
            assert_eq!(states[2][task]["state"]["for"], "test");
        }
        assert_eq!(states[3][task]["state"]["name"], "QUEUED");
        assert!(states[3][task].get("waits").is_none());
        assert_eq!(
            states[3]["doc.state.task.hgl-ai.12"]["state"]["for"],
            "test"
        );
        assert!(!states[3].contains_key("doc.state.pr.hgl-ai.2420"));
    }
}

#[tokio::test]
async fn question_answer_still_matches_after_close() {
    let head = "a".repeat(40);
    for with_pr in [false, true] {
        let mut blocked = example("evt.roles.blocked.v1", "blocked");
        let mut answer = example("evt.owner.answer.v1", "accept");
        blocked["env"]["about"]["ask"] = answer["body"]["id"].clone();
        answer["env"]["about"] = json!({"repo":"demo","issue":12});
        if with_pr {
            answer["env"]["about"]["pr"] = json!(18);
        }
        let mut wrong = answer.clone();
        wrong["body"]["id"] = json!("q-0123abce");
        let states = replay_steps(&[
            ready_for(12, &head),
            blocked,
            close_at(&head),
            wrong,
            answer,
        ])
        .await;
        let key = "doc.state.task.demo.12";
        for state in &states[2..=3] {
            assert_eq!(state[key]["state"]["for"], "owner");
        }
        assert_eq!(states[4][key]["state"]["name"], "QUEUED");
        assert!(states[4][key].get("pr").is_none());
        assert!(states[4][key].get("waits").is_none());
    }
}

#[tokio::test]
async fn an_edit_that_leaves_out_the_pull_request_follows_its_comment() {
    let mut created = example("evt.forge.comment.v1", "created-with-text");
    created["env"]["about"] = json!({"repo":"demo","pr":18});
    created["body"]["number"] = json!(18);
    let link = ready_for(17, &"a".repeat(40));
    // The forge adaptor names the number as the issue where it has no pull request.
    for about in [
        json!({"repo":"demo"}),
        json!({"repo":"demo","issue":18}),
        json!({"repo":"demo","pr":18}),
    ] {
        let mut edit = example("evt.forge.comment.v1", "edited-reply");
        edit["env"]["about"] = about.clone();
        edit["body"]["comment"] = json!(501);
        let mut delete = example("evt.forge.comment.v1", "deleted");
        delete["env"]["about"] = about.clone();
        delete["body"]["number"] = json!(18);
        delete["body"]["comment"] = json!(501);
        for (name, events) in [
            ("edit last", [&link, &created, &edit]),
            ("edit first", [&link, &edit, &created]),
            ("link between", [&edit, &link, &created]),
            ("link last", [&created, &edit, &link]),
            ("edit first, link last", [&edit, &created, &link]),
        ] {
            let mut events: Vec<_> = events.into_iter().cloned().collect();
            events.push(delete.clone());
            let states = replay_steps(&events).await;
            let comments = &states[2]["doc.state.thread.demo.17"]["comments"];
            assert_eq!(comments.as_array().unwrap().len(), 1, "{name} {about}");
            assert_eq!(comments[0]["body"], edit["body"]["body"], "{name} {about}");
            assert_eq!(comments[0]["author"], "sam", "{name} {about}");
            assert_eq!(comments[0]["pr"], 18, "{name} {about}");
            for state in &states[2..] {
                for kind in ["task", "timeline"] {
                    let doc = state.get(&format!("doc.state.{kind}.demo.18"));
                    assert!(
                        doc.is_none_or(|doc| doc["withdrawn"] == true),
                        "{name} {about} {kind}"
                    );
                }
                let rows = state["doc.state.timeline.demo.17"]["rows"].as_array();
                let places: Vec<_> = rows.unwrap().iter().map(|row| &row["place"]).collect();
                assert_eq!(places[..3], [1, 2, 3], "{name} {about}");
                if let Some(other) = state.get("doc.state.thread.demo.18") {
                    assert!(other.get("comments").is_none(), "{name} {about}");
                }
            }
            let thread = &states[3]["doc.state.thread.demo.17"];
            assert!(thread.get("comments").is_none(), "{name} {about}");
        }
    }
}

#[tokio::test]
async fn a_moved_comment_leaves_the_history_of_the_others() {
    let comment = |name: &str, id: u64, about: Value| {
        let mut event = example("evt.forge.comment.v1", name);
        event["env"]["about"] = about;
        event["env"]["id"] = json!(format!("{name}-{id}"));
        event["body"]["number"] = json!(18);
        event["body"]["comment"] = json!(id);
        event
    };
    let edit = |id| comment("edited-reply", id, json!({"repo":"demo"}));
    let create = |id| comment("created-with-text", id, json!({"repo":"demo","pr":18}));
    let link = ready_for(17, &"a".repeat(40));
    let states = replay_steps(&[edit(501), edit(502), link, create(501), create(502)]).await;
    let places = |state: &BTreeMap<String, Value>, issue: u64| -> Vec<u64> {
        let rows = &state[&format!("doc.state.timeline.demo.{issue}")]["rows"];
        let rows = rows.as_array().unwrap().iter();
        rows.map(|row| row["place"].as_u64().unwrap()).collect()
    };
    assert_eq!(places(&states[3], 18), [2]);
    assert!(
        states[3]["doc.state.task.demo.18"]
            .get("withdrawn")
            .is_none()
    );
    // Its wait began with its own first event, not with the moved one.
    assert_eq!(states[3]["doc.state.task.demo.18"]["state"]["place"], 2);
    assert_eq!(places(&states[3], 17), [1, 3, 4]);
    assert_eq!(states[4]["doc.state.task.demo.18"]["withdrawn"], true);
    assert_eq!(places(&states[4], 17), [1, 2, 3, 4, 5]);
}

#[tokio::test]
async fn a_comment_moves_out_of_and_into_timelines_of_several_parts() {
    // Two of these do not fit one part of a timeline.
    let large = |issue: u64, n: u64| {
        let mut note = whole::dropped_note(n);
        for part in [
            "/env/about",
            "/body/seat",
            "/body/task",
            "/body/notify_parts",
        ] {
            if let Some(part) = note.pointer_mut(part).filter(|v| v["issue"] == 20) {
                part["issue"] = json!(issue);
            }
        }
        note["env"]["id"] = json!(format!("large-{issue}-{n}"));
        note
    };
    let mut edit = example("evt.forge.comment.v1", "edited-reply");
    edit["env"]["about"] = json!({"repo":"demo"});
    edit["body"]["number"] = json!(18);
    edit["body"]["comment"] = json!(501);
    let mut created = example("evt.forge.comment.v1", "created-with-text");
    created["env"]["about"] = json!({"repo":"demo","pr":18});
    created["body"]["number"] = json!(18);
    let mut events = vec![ready_for(17, &"a".repeat(40)), edit];
    events.extend([large(17, 1), large(17, 2), large(18, 3), large(18, 4)]);
    events.push(created);
    let states = replay_steps(&events).await;
    let places = |state: &BTreeMap<String, Value>, issue: u64| -> Vec<Vec<u64>> {
        let first = format!("doc.state.timeline.demo.{issue}");
        let count = state[&first]["parts"].as_u64().unwrap();
        let later = (2..=count).map(|n| format!("{first}.{n}"));
        let parts = std::iter::once(first.clone()).chain(later);
        parts
            .map(|key| {
                let rows = state[&key]["rows"].as_array().unwrap().iter();
                rows.map(|row| row["place"].as_u64().unwrap()).collect()
            })
            .collect()
    };
    assert_eq!(places(&states[5], 17), [vec![1, 3], vec![4]]);
    assert_eq!(places(&states[5], 18), [vec![2, 5], vec![6]]);
    assert_eq!(places(&states[6], 17), [vec![1, 2, 3], vec![4, 7]]);
    assert_eq!(places(&states[6], 18), [vec![5], vec![6]]);
}

#[tokio::test]
async fn an_edit_makes_no_task_for_a_pull_request_that_has_none() {
    let mut edit = example("evt.forge.comment.v1", "edited-reply");
    edit["env"]["about"] = json!({"repo":"demo"});
    edit["body"]["number"] = json!(18);
    edit["body"]["comment"] = json!(501);
    let mut created = example("evt.forge.comment.v1", "created-with-text");
    created["env"]["about"] = json!({"repo":"demo","pr":18});
    created["body"]["number"] = json!(18);
    for events in [[edit.clone(), created.clone()], [created, edit]] {
        let states = replay_steps(&events).await;
        for kind in ["task", "timeline", "thread"] {
            let doc = states[1].get(&format!("doc.state.{kind}.demo.18"));
            assert!(doc.is_none_or(|doc| doc["withdrawn"] == true), "{kind}");
        }
    }
}

#[tokio::test]
async fn a_reply_and_its_edits_follow_the_review_even_when_it_arrives_last() {
    let (a, b) = ("a".repeat(40), "b".repeat(40));
    let review = example("evt.forge.review.v1", "changes-with-text");
    let reply = example("evt.forge.comment.v1", "reply");
    let edit = example("evt.forge.comment.v1", "edited-reply");
    let mut delete = example("evt.forge.comment.v1", "deleted");
    delete["env"]["about"] = json!({"repo":"demo","pr":18});
    delete["body"]["number"] = json!(18);
    delete["body"]["comment"] = json!(503);
    for (pushed, delayed) in [(false, false), (true, false), (true, true)] {
        for (edit_first, named) in [(false, true), (true, true), (false, false), (true, false)] {
            let mut edit = edit.clone();
            if !named {
                edit["env"]["about"] = json!({"repo":"demo"});
            }
            let mut events = vec![ready_for(17, &a)];
            if pushed {
                events.extend([
                    forge_pr_at("synchronized", &b),
                    ready_for(12, &b),
                    close_at(&b),
                ]);
                if !delayed {
                    events.push(review.clone());
                }
            } else {
                let mut landing = demo_landing();
                landing["env"]["about"] = json!({"repo":"demo","issue":12,"pr":18,"head":a});
                events.extend([review.clone(), landing]);
            }
            if edit_first {
                events.extend([edit.clone(), reply.clone()]);
            } else {
                events.extend([reply.clone(), edit.clone()]);
            }
            if delayed {
                events.push(review.clone());
            }
            events.push(delete.clone());
            let states = replay_steps(&events).await;
            let last = states.len() - 1;
            let key = "doc.state.thread.demo.17";
            let findings = &states[last - 1][key]["reviews"][0]["findings"];
            assert_eq!(findings.as_array().unwrap().len(), 1);
            assert_eq!(findings[0]["id"], 503);
            assert_eq!(findings[0]["body"], edit["body"]["body"]);
            assert_eq!(findings[0]["author"], "alex");
            assert_eq!(findings[0]["thread"], "502");
            assert!(states[last][key]["reviews"][0].get("findings").is_none());
            // All of them are in the history of the task that the review is of.
            for (n, event) in events.iter().enumerate() {
                let id = event["env"]["id"].as_str().unwrap();
                if !id.starts_with("comment-") && !id.starts_with("review-") {
                    continue;
                }
                let count = |issue: u64| {
                    let timeline = states[last].get(&format!("doc.state.timeline.demo.{issue}"));
                    let rows = timeline.and_then(|doc| doc["rows"].as_array());
                    rows.into_iter()
                        .flatten()
                        .filter(|row| row["place"] == n + 1)
                        .count()
                };
                let case = format!("{id} {pushed} {delayed} {edit_first} {named}");
                assert_eq!([count(17), count(12), count(18)], [1, 0, 0], "{case}");
            }
            for state in &states[last - 1..] {
                let pr = &state["doc.state.pr.demo.18"];
                assert_eq!(pr["task"]["issue"], 12);
                assert_eq!(pr["closed"], true);
                if let Some(thread) = state.get("doc.state.thread.demo.12") {
                    assert!(thread.get("comments").is_none());
                    assert!(thread.get("reviews").is_none());
                }
            }
        }
    }
}
