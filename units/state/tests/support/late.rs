//! A pull request whose first events come before the one that names its task.
use super::*;
use saved::{entries, give, health};

const REVIEW: &str = "evt.forge.review.v1";

fn head() -> String {
    "a".repeat(40)
}

/// Of demo#18, which has no task until its opening names demo#17.
fn unlinked(id: &str, name: &str) -> Value {
    let mut v = example(id, name);
    v["env"]["about"] = json!({"repo":"demo","pr":18,"head":head()});
    v
}

fn opening() -> Value {
    let mut v = forge_pr_at("opened", &head());
    v["env"]["about"]["issue"] = json!(17);
    v
}

fn filler(issue: u64) -> Value {
    let mut v = example("evt.forge.issue.v1", "opened-with-text");
    v["body"]["number"] = json!(issue);
    v
}

fn counted() -> (MemoryHub, Ctx, Arc<rejection::RejectOnce>) {
    let (bus, mut c) = context();
    let hub = rejection::RejectOnce::new(c.hub.clone());
    c.hub = hub.clone();
    (bus, c, hub)
}

/// Fold `events` live, and each time all of them in full. The one at `late` reads back to
/// `first` and no further. From `same` on both give the same.
async fn fold_both(name: &str, events: &[Value], first: u64, late: u64, same: u64) -> Ctx {
    let (_, c, hub) = counted();
    let (_, whole) = context();
    let p = Projector::default();
    for (event, seq) in events.iter().zip(1..) {
        entries(&hub);
        apply(&p, &c, event.clone(), seq).await;
        if seq == late {
            let read = entries(&hub);
            assert!(read.contains(&first), "{name}: {read:?}");
            assert!(read.iter().all(|&at| at >= first), "{name}: {read:?}");
        }
        // Each has no picture, saved or not, so it folds everything.
        apply(&Projector::default(), &whole, event.clone(), seq).await;
        if seq >= same {
            assert_eq!(picture(&c).await, picture(&whole).await, "{name} {seq}");
        }
    }
    c
}

#[tokio::test]
async fn a_late_link_gives_what_a_full_fold_gives() {
    let review = || unlinked(REVIEW, "changes-with-text");
    let comment = || example("evt.forge.comment.v1", "finding");
    let result = || {
        let mut v = unlinked("evt.builder.not_run.v1", "no-builder");
        v["body"]["repo"] = json!("demo");
        v["body"]["head"] = json!(head());
        v
    };
    let landing = || {
        let mut v = demo_landing();
        v["env"]["about"] = json!({"repo":"demo","pr":18,"head":head()});
        v
    };
    for (name, earlier) in [
        ("threads", vec![unlinked(REVIEW, "threads-resolved")]),
        ("review", vec![review(), comment()]),
        ("comment", vec![comment(), review()]),
        ("result", vec![result(), review()]),
        ("landing", vec![review(), landing()]),
        ("all", vec![comment(), result(), review(), landing()]),
    ] {
        let mut events = vec![filler(17), decision("assign", 115900)];
        let first = events.len() as u64 + 1;
        events.extend(earlier);
        // Others come between, one of them of the same task.
        events.push(filler(12));
        events.push(ready(19, &"b".repeat(40)));
        let link = events.len() as u64 + 1;
        events.push(opening());
        // What comes next finds the same picture.
        events.push(forge_pr_at("read", &head()));
        events.push(ready_for(17, &head()));
        events.push(forge_pr_at("synchronized", &"c".repeat(40)));

        let c = fold_both(name, &events, first, link, link).await;
        let timeline = get(&c, "timeline.demo.17").await;
        let rows = timeline["rows"].as_array().unwrap();
        assert!(rows.iter().any(|r| r["place"] == first), "{name}");
    }
}

#[tokio::test]
async fn two_new_pull_requests_at_once_each_get_their_events() {
    let of = |mut v: Value, pr: u64, issue: Option<u64>| {
        v["env"]["about"]["pr"] = json!(pr);
        if let Some(issue) = issue {
            v["env"]["about"]["issue"] = json!(issue);
        }
        v
    };
    let review = || unlinked(REVIEW, "changes-with-text");
    // Each links while the other still has no task, in both orders.
    for order in [[(18, 17), (20, 12)], [(20, 12), (18, 17)]] {
        let mut events = vec![
            filler(17),
            filler(12),
            of(review(), 18, None),
            of(review(), 20, None),
        ];
        events.extend(order.map(|(pr, issue)| of(opening(), pr, Some(issue))));
        let (_, c, hub) = counted();
        let (_, whole) = context();
        let p = Projector::default();
        for (n, event) in events.into_iter().enumerate() {
            let seq = n as u64 + 1;
            entries(&hub);
            apply(&p, &c, event.clone(), seq).await;
            assert!(seq < 3 || entries(&hub).iter().all(|&at| at >= 3));
            apply(&Projector::default(), &whole, event, seq).await;
            assert_eq!(picture(&c).await, picture(&whole).await, "{order:?} {seq}");
        }
    }
}

#[tokio::test]
async fn an_opening_after_its_review_reads_as_much_whatever_came_before() {
    let mut counts = Vec::new();
    for before in [3, 60] {
        let (_, c, hub) = counted();
        let p = Projector::default();
        for seq in 1..=before {
            apply(&p, &c, filler(100 + seq), seq).await;
        }
        let review = unlinked(REVIEW, "threads-resolved");
        apply(&p, &c, review, before + 1).await;
        entries(&hub);
        apply(&p, &c, opening(), before + 2).await;
        let read = entries(&hub);
        assert!(read.iter().all(|&at| at > before), "{read:?}");
        counts.push(read.len());
        assert_eq!(get(&c, "pr.demo.18").await["task"]["issue"], 17);
    }
    assert_eq!(counts[0], counts[1]);
}

#[tokio::test]
async fn the_saved_picture_stays_through_a_late_link() {
    // Saved before the review: also a restart between the two uses it.
    let (_, c, hub) = counted();
    let p = Projector::saving_every(1);
    for seq in 1..=3 {
        apply(&p, &c, filler(100 + seq), seq).await;
    }
    let review = || unlinked(REVIEW, "changes-with-text");
    apply(&Projector::default(), &c, review(), 4).await;
    entries(&hub);
    apply(&Projector::default(), &c, opening(), 5).await;
    let read = entries(&hub);
    assert!(read.iter().all(|&at| at > 3), "{read:?}");
    assert_eq!(get(&c, HEAD).await["through"], 3);
    assert_eq!(get(&c, "thread.demo.17").await["reviews"][0]["id"], 45);

    // Saved between them: it is saved again with the link.
    let (_, c, hub) = counted();
    let (_, whole) = context();
    let p = Projector::saving_every(4);
    for seq in 1..=3 {
        let event = filler(100 + seq);
        apply(&p, &c, event.clone(), seq).await;
        apply(&Projector::default(), &whole, event, seq).await;
    }
    apply(&p, &c, review(), 4).await;
    apply(&Projector::default(), &whole, review(), 4).await;
    assert_eq!(get(&c, HEAD).await["through"], 4);
    drop(p);
    entries(&hub);
    apply(&Projector::saving_every(4), &c, opening(), 5).await;
    let read = entries(&hub);
    assert_eq!(read.iter().filter(|&&at| at == 4).count(), 1, "{read:?}");
    assert!(read.iter().all(|&at| at >= 4), "{read:?}");
    apply(&Projector::default(), &whole, opening(), 5).await;
    assert_eq!(picture(&c).await, picture(&whole).await);
    let thread = get(&c, "thread.demo.17").await;
    let reviews = thread["reviews"].as_array().unwrap();
    assert_eq!(reviews.len(), 1);
    assert_eq!(reviews[0]["id"], 45);
    assert_eq!(get(&c, HEAD).await["through"], 5);
    entries(&hub);
    let next = forge_pr_at("read", &head());
    apply(&Projector::default(), &c, next, 6).await;
    let read = entries(&hub);
    assert!(read.iter().all(|&at| at > 5), "{read:?}");
    assert_eq!(get(&c, "thread.demo.17").await["reviews"][0]["id"], 45);
}

#[tokio::test]
async fn health_answers_during_a_full_fold_and_says_why_it_runs() {
    let (bus, c) = context();
    let mut service = hgl_ai_state::start(c.hub.clone()).await.unwrap();
    let mut last = 0;
    for n in 0..3 {
        last = give(&bus, &mut service, filler(100 + n as u64), n).await;
    }
    bus.only("req.*.health", &["operator"]);
    let operator = bus.connect("operator");
    assert_eq!(health(&operator).await["level"], "ok");
    let mut skip = example("override-record.v1", "skip-done");
    skip["env"]["id"] = json!("a-skip");
    skip["env"]["kind"] = json!("evt.state.override");
    skip["body"]["item"]["id"] = json!("given-0");
    let reading = bus.gate(&format!("get:doc.state.event.{last:020}"));
    let place = bus.inject("evt.state.override", serde_json::to_vec(&skip).unwrap());
    reading.reached().await;
    let check = health(&operator).await;
    assert_eq!(check["level"], "warn");
    let detail = check["detail"].as_str().unwrap();
    for part in [
        " events read",
        "all of it",
        "evt.state.override a-skip at EVT",
    ] {
        assert!(detail.contains(part), "{detail}");
    }
    // An invalid request is refused at once, and a valid one waits.
    let bad = "state/override.state.v1.examples/bad/key-of-another-unit.json";
    let mut bad: Value = serde_json::from_str(&inputs::CONTRACTS[bad]).unwrap();
    let mut rebuild = example("override.state.v1", "rebuild");
    let mut whole = example("override.state.v2", "rebuild-thread");
    for (request, id) in [
        (&mut bad, "a-bad-one"),
        (&mut rebuild, "a-rebuild"),
        (&mut whole, "a-whole-thread"),
    ] {
        request["env"]["id"] = json!(id);
        bus.inject("req.state.override", serde_json::to_vec(request).unwrap());
    }
    let told = service
        .wait(|s| s.deferred.iter().any(|id| id == "a-whole-thread"))
        .await;
    assert!(told.answered.iter().any(|id| id == "a-bad-one"));
    assert_eq!(told.deferred, ["a-rebuild", "a-whole-thread"]);
    reading.open();
    let done = service
        .wait(|s| s.handled.iter().any(|(p, _, _)| p == &place))
        .await;
    let handled = done.handled.iter().find(|(p, _, _)| p == &place);
    assert_eq!(handled.unwrap().2, Handled::Done);
    assert_eq!(health(&operator).await["level"], "ok");
    service.stop().await.unwrap();
}

#[tokio::test]
async fn a_late_link_after_a_retry_keeps_the_retry_apart() {
    let mut skip = example("override-record.v1", "skip-done");
    skip["env"]["kind"] = json!("evt.state.override");
    skip["body"]["item"]["id"] = json!("event-1");
    let events = [
        (filler(12), 1),
        (skip, 2),
        (unlinked(REVIEW, "changes-with-text"), 3),
        // Given again by an unskip, whose record has not come.
        (filler(12), 1),
        (opening(), 4),
    ];
    let (_, c, hub) = counted();
    let (_, whole) = context();
    let p = Projector::saving_every(1);
    for (event, seq) in events {
        entries(&hub);
        apply(&p, &c, event.clone(), seq).await;
        apply(&Projector::default(), &whole, event, seq).await;
    }
    let read = entries(&hub);
    assert!(read.iter().all(|&at| at >= 3), "{read:?}");
    let entry = |seq: u64| format!("event.{seq:020}");
    assert_eq!(get(&c, &entry(1)).await["retried_after"], 2);
    assert!(get(&c, &entry(4)).await["retried_after"].is_null());
    // The outcome of the retry is not recorded, so no picture is saved.
    assert!(get(&c, HEAD).await["through"].is_null());
    assert_eq!(picture(&c).await, picture(&whole).await);
}

#[tokio::test]
async fn health_names_no_saved_picture_after_a_full_fold() {
    let (_, c) = context();
    apply(&Projector::saving_every(1), &c, filler(100), 2).await;
    let p = Projector::default();
    let detail = async || {
        let checks = p.checks(&c).await;
        let check = checks.iter().find(|check| check.name == "picture");
        check.unwrap().detail.clone()
    };
    apply(&p, &c, filler(101), 3).await;
    assert!(detail().await.contains("the picture saved at place 2"));
    // It comes before all that is saved.
    apply(&p, &c, filler(102), 1).await;
    assert_eq!(detail().await, "history read");
}

#[tokio::test]
async fn a_late_review_of_an_earlier_task_folds_again_from_its_first_comment() {
    let other = "b".repeat(40);
    let mut edit = example("evt.forge.comment.v1", "edited-reply");
    edit["env"]["about"] = json!({"repo":"demo"});
    let reply = example("evt.forge.comment.v1", "reply");
    let finding = example("evt.forge.comment.v1", "finding");
    for (name, comments) in [
        ("edit", [edit.clone(), reply.clone(), finding.clone()]),
        ("reply", [reply.clone(), edit.clone(), finding.clone()]),
        ("finding", [finding, edit, reply]),
    ] {
        let mut events = vec![
            filler(17),
            ready_for(17, &head()),
            forge_pr_at("synchronized", &other),
            ready_for(12, &other),
        ];
        let first = events.len() as u64 + 1;
        events.extend(comments);
        events.push(filler(12));
        let late = events.len() as u64 + 1;
        events.push(example(REVIEW, "changes-with-text"));
        // What comes next finds the same picture.
        events.push(ready_for(12, &other));
        let live = fold_both(name, &events, first, late, 1).await;
        // Starts from a picture saved before all of them, and from one between.
        for saved in [first - 1, first + 1] {
            let (_, c) = context();
            let p = Projector::saving_every(1);
            for (event, seq) in events.iter().zip(1..) {
                if seq <= saved {
                    apply(&p, &c, event.clone(), seq).await;
                } else {
                    apply(&Projector::default(), &c, event.clone(), seq).await;
                }
            }
            assert_eq!(
                picture(&c).await,
                picture(&live).await,
                "{name}: saved at {saved}"
            );
        }
        let places = async |issue: u64| -> Vec<u64> {
            let timeline = get(&live, &format!("timeline.demo.{issue}")).await;
            let rows = timeline["rows"].as_array().unwrap().iter();
            rows.map(|row| row["place"].as_u64().unwrap()).collect()
        };
        let of_review = [first, first + 1, first + 2, late];
        let (old, new) = (places(17).await, places(12).await);
        assert!(of_review.iter().all(|at| old.contains(at)), "{old:?}");
        assert!(of_review.iter().all(|at| !new.contains(at)), "{new:?}");
    }
}

#[tokio::test]
async fn a_comment_whose_task_is_settled_takes_no_copy_from_a_late_link() {
    let other = "b".repeat(40);
    let of = |name: &str, comment: u64| {
        let mut v = example("evt.forge.comment.v1", name);
        v["env"]["about"] = json!({"repo":"demo","pr":18});
        v["body"]["number"] = json!(18);
        v["body"]["comment"] = json!(comment);
        v
    };
    // More than there are copies, each settled by its second event.
    let plain = |n: u64| {
        [
            of("edited-reply", 600 + n),
            of("created-with-text", 600 + n),
        ]
    };
    let confirmed = |n: u64| {
        let mut finding = of("finding", 600 + n);
        let mut review = example(REVIEW, "changes-with-text");
        finding["body"]["review"] = json!(700 + n);
        review["body"]["review"] = json!(700 + n);
        review["env"]["about"]["head"] = json!(other);
        [finding, review]
    };
    for (name, comments) in [
        ("plain", (0..9).flat_map(plain).collect::<Vec<_>>()),
        ("confirmed", (0..9).flat_map(confirmed).collect()),
    ] {
        let mut waits = unlinked(REVIEW, "changes-with-text");
        waits["env"]["about"]["pr"] = json!(20);
        let mut link = opening();
        link["env"]["about"]["pr"] = json!(20);
        let mut events = vec![
            ready_for(17, &head()),
            forge_pr_at("synchronized", &other),
            ready_for(12, &other),
        ];
        let first = events.len() as u64 + 1;
        events.push(waits);
        events.extend(comments);
        events.push(link);
        let late = events.len() as u64;
        fold_both(name, &events, first, late, late).await;
    }
}

/// The numbers of the points in the saved picture, and its bytes.
async fn saved_points(c: &Ctx) -> (Vec<u64>, u64) {
    let head = get(c, HEAD).await;
    let sections = head["sections"].as_array().unwrap().iter();
    let links = sections.filter_map(|s| {
        let name = s["name"].as_str().unwrap();
        name.strip_prefix("point/")?.strip_suffix("/link")
    });
    let mut points: Vec<_> = links.map(|n| n.parse().unwrap()).collect();
    points.sort_unstable();
    let sizes = head["sizes"].as_object().unwrap().values();
    (points, sizes.map(|n| n.as_u64().unwrap()).sum())
}

#[tokio::test]
async fn a_picture_over_its_limit_is_saved_without_its_oldest_points() {
    let of = |mut v: Value, pr: u64| {
        v["env"]["about"]["pr"] = json!(pr);
        v
    };
    let mut events = vec![filler(17)];
    for pr in [18, 20, 22] {
        events.push(of(unlinked(REVIEW, "changes-with-text"), pr));
        events.push(filler(100 + pr));
    }
    let run = async |p: Projector| {
        let (_, c, hub) = counted();
        for (n, event) in events.iter().enumerate() {
            apply(&p, &c, event.clone(), n as u64 + 1).await;
        }
        (c, hub)
    };
    let (c, _) = run(Projector::saving_every(1)).await;
    let (points, bytes) = saved_points(&c).await;
    assert_eq!(points, [0, 1, 2]);

    let last = events.len() as u64;
    // Each restart reads what the saved picture has not. The place of the first event of
    // pull request 18 is 2, and that of 22 is 6.
    for (pr, first) in [(18, 1), (22, 6)] {
        let (c, hub) = run(Projector::saving_every(1).within(bytes - 1)).await;
        let (points, now) = saved_points(&c).await;
        assert_eq!(points, [1, 2]);
        assert!(now < bytes, "{now} and {bytes}");
        entries(&hub);
        let link = of(opening(), pr);
        apply(&Projector::default(), &c, link.clone(), last + 1).await;
        assert_eq!(entries(&hub).into_iter().min(), Some(first), "{pr}");
        let (_, whole) = context();
        for (n, event) in events.iter().chain([&link]).enumerate() {
            let p = Projector::default();
            apply(&p, &whole, event.clone(), n as u64 + 1).await;
        }
        assert_eq!(picture(&c).await, picture(&whole).await, "{pr}");
    }

    // What does not fit without points is not saved at all, and the last picture stays.
    let (c, _) = run(Projector::saving_every(1)).await;
    let before = c.hub.doc_get(&format!("doc.state.{HEAD}")).await.unwrap();
    let parts = get(&c, saved::FOLDS).await;
    let p = Projector::saving_every(1).within(1);
    apply(&p, &c, filler(300), last + 1).await;
    let after = c.hub.doc_get(&format!("doc.state.{HEAD}")).await.unwrap();
    assert_eq!(after, before);
    assert_eq!(get(&c, saved::FOLDS).await, parts);
    saved::assert_whole(&c, env!("HGL_STATE_FOLD")).await;
    let checks = p.checks(&c).await;
    let check = checks
        .iter()
        .find(|check| check.name == "saved picture")
        .unwrap();
    assert!(
        check.detail.contains("state.picture_bytes"),
        "{}",
        check.detail
    );
}
