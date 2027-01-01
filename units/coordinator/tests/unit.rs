// v2 picker, rotation and admission scenarios on the v3 rows.
use hgl_ai_coordinator::*;
use hgl_ai_kit::clock::parse_stamp;
use serde_json::{Value, json};
use std::collections::BTreeSet;

#[path = "unit/accounts.rs"]
mod accounts;
#[path = "unit/accounts_cli.rs"]
mod accounts_cli;
#[path = "unit/blocked_cli.rs"]
mod blocked_cli;
#[path = "unit/cause.rs"]
mod cause;
#[path = "unit/faulty_read_hub.rs"]
mod faulty_read_hub;
#[path = "unit/health_cli.rs"]
mod health_cli;
#[path = "unit/review_failover.rs"]
mod review_failover;
#[path = "unit/triage_cli.rs"]
mod triage_cli;

const NOW: &str = "20261214T180000Z";
const CLASS: Complexity = Complexity::Standard;

fn task(issue: u64) -> Task {
    Task {
        repo: "demo".into(),
        issue,
    }
}
fn row(role: &str, models: Value) -> Value {
    json!({"role":role,"class":"standard","models":models})
}
fn offer(model: &str, accounts: &[&str]) -> Value {
    json!({"model":model,"accounts":accounts})
}
fn record(login: &str, host: &str, used: f64, observed: &str, collected: &str) -> UsageRecord {
    serde_json::from_value(json!({
        "runtime":"codex","login":login,"user":"user","host":host,
        "account":"0123456789ab","observed_at":observed,"collected_at":collected,
        "source_age_s":0,"place":1,"buckets":[{"scope":"all","window":"week","used_pct":used},
        {"scope":"other","window":"week","used_pct":99.0}]
    }))
    .unwrap()
}

struct Fixture {
    rules: Rules,
    usage: Vec<UsageRecord>,
    snapshot: Snapshot,
    signed_out: BTreeSet<Login>,
}

fn fixtures() -> Fixture {
    let mut accounts = json!({});
    let mut usage = Vec::new();
    for name in ["a", "b", "c"] {
        accounts[name] =
            json!({"host":name,"user":"user","runtime":"codex","plan":"plan","workers":2});
        usage.push(record(name, name, 50., NOW, NOW));
    }
    let mix = json!([
        row(
            "impl",
            json!([offer("balanced", &["a"]), offer("frontier", &["b"])])
        ),
        row("review", json!([offer("frontier", &["b", "c"])])),
        row("review-final", json!([offer("final", &["b"])])),
        row("debug", json!([offer("frontier", &["b"])])),
        row("test", json!([offer("frontier", &["b"])]))
    ]);
    Fixture {
        rules: serde_json::from_value(json!({
            "models": {
                "balanced":{"family":"one"},
                "frontier":{"family":"two"},
                "final":{"family":"three"}
            },
            "tasks_in_hand":2,"accounts":accounts,"mix":mix
        }))
        .unwrap(),
        usage,
        snapshot: Snapshot::default(),
        signed_out: BTreeSet::new(),
    }
}

impl Fixture {
    fn pool(&self) -> Pool<'_> {
        Pool {
            rules: &self.rules,
            snapshot: &self.snapshot,
            usage: &self.usage,
            signed_out: &self.signed_out,
            now: parse_stamp(NOW).unwrap(),
        }
    }
    fn select(&self, n: u64, role: &str) -> Result<Binding, String> {
        self.pool()
            .recommend(&task(n).worker(role), CLASS, Request::Bind, None)
            .map(|p| p.binding)
            .map_err(|refusal| refusal.why)
    }
    fn bound(&mut self, n: u64, role: &str, account: &str, model: &str) {
        self.snapshot
            .seat(json!({"seat":task(n).worker(role).parts(),
            "bindings":[{"number":1,"host":account,"account":account,"model":model}]}))
            .unwrap();
        self.snapshot.tasks.entry(task(n)).or_default().class = Some(CLASS);
    }
    fn limit(&mut self, login: &str, n: usize) {
        self.rules.accounts.get_mut(login).unwrap().workers = Some(n);
    }
    fn rotation(&mut self) {
        self.rules.usage_dispatch=serde_json::from_value(json!({"guards":{"a":{
            "runtime":"codex","profile":"a","model":"balanced","account":"0123456789ab","max_age_s":1800,
            "limits":[{"scope":"all","window":"week","stop_at_pct":85}]
        }},"reservations":[]})).unwrap();
    }
}

/// Its last figures are fresh, and no guard names it.
#[test]
fn a_login_that_is_signed_out_gets_no_worker_whatever_its_figures_say() {
    let mut f = fixtures();
    f.rules.mix.truncate(1);
    let out = |host: &str| {
        BTreeSet::from([Login {
            host: host.into(),
            login: "a".into(),
        }])
    };
    // The other host has a login of the same name.
    f.signed_out = out("b");
    assert_eq!(f.select(1, "impl").unwrap().account.as_deref(), Some("a"));
    f.signed_out = out("a");
    assert_eq!(f.select(1, "impl").unwrap().account.as_deref(), Some("b"));
    f.rules.mix[0].models.truncate(1);
    let why = f.select(1, "impl").unwrap_err();
    assert!(why.contains("a: signed-out"), "{why}");
}

#[test]
fn scripted_assignment_preferences_and_fallbacks() {
    let mut f = fixtures();
    f.rules.mix.truncate(1);
    let w = task(1).worker("impl");
    let pick = |f: &Fixture| f.pool().recommend(&w, CLASS, Request::Bind, None).unwrap();
    assert_eq!(pick(&f), pick(&f));
    assert_eq!(pick(&f).binding.model.as_deref(), Some("balanced"));
    assert!(pick(&f).reason.contains("balanced"));
    assert!(
        f.pool()
            .recommend(&w, Complexity::Complex, Request::Bind, None)
            .is_err()
    );
    f.limit("a", 0);
    assert_eq!(pick(&f).binding.model.as_deref(), Some("frontier"));
    f.limit("b", 0);
    assert!(f.select(1, "impl").is_err());
}

#[test]
fn a_task_counts_once_from_assignment_through_rework_and_landing() {
    let mut f = fixtures();
    f.rules.tasks_in_hand = Some(1);
    let b = f.select(1, "impl").unwrap();
    f.snapshot.pending.insert(task(1).worker("impl"), b);
    assert!(f.select(2, "impl").unwrap_err().contains("tasks in hand"));
    f.bound(1, "impl", "a", "balanced");
    assert!(f.select(1, "review").is_ok());
    f.bound(1, "review", "c", "frontier");
    assert_eq!(f.snapshot.in_hand().len(), 1);
    assert!(f.select(1, "review-final").is_ok());
    assert!(f.select(2, "impl").is_err());
    f.snapshot.tasks.get_mut(&task(1)).unwrap().ended = true;
    assert!(f.select(2, "impl").is_ok());
}

#[test]
fn seven_pending_plus_a_draft_block_the_ninth_but_allow_followups() {
    let mut f = fixtures();
    // The existing seven tasks have room for all their reviews.
    for a in ["a", "b", "c"] {
        f.limit(a, 20);
    }
    f.rules.tasks_in_hand = Some(10);
    f.rules.fleet.open_prs.insert("demo".into(), 8);
    f.snapshot
        .pulls
        .entry("demo".into())
        .or_default()
        .insert(100);
    for n in 1..=7 {
        f.snapshot.pending.insert(
            task(n).worker("impl"),
            Binding {
                effort: None,
                number: 1,
                host: "a".into(),
                account: Some("a".into()),
                model: Some("balanced".into()),
            },
        );
        f.snapshot.tasks.entry(task(n)).or_default().class = Some(CLASS);
    }
    assert!(f.select(9, "impl").unwrap_err().contains("cap reached"));
    assert!(f.select(1, "review").is_ok());
    f.snapshot.task_prs.insert(task(1), 100);
    f.snapshot.slots.extend([task(1), task(2)]);
    assert!(f.select(9, "impl").is_ok());
}

#[test]
fn a_pull_can_cover_only_one_task_and_exact_identity_wins() {
    let mut f = fixtures();
    f.rules.mix.truncate(1);
    f.rules.fleet.open_prs.insert("demo".into(), 2);
    f.snapshot.pulls.insert("demo".into(), [100].into());
    f.snapshot.slots.extend([task(1), task(2)]);
    f.snapshot.task_prs.insert(task(1), 100);
    f.snapshot.task_prs.insert(task(2), 100);
    assert_eq!(
        f.select(3, "impl").unwrap_err(),
        "cap reached: demo 2 of 2 open pull requests, with the started tasks that have none yet"
    );

    f.snapshot.slots = [task(100)].into();
    assert!(f.select(3, "impl").is_ok());
    f.snapshot.slots.insert(task(1));
    assert_eq!(
        f.select(3, "impl").unwrap_err(),
        "cap reached: demo 2 of 2 open pull requests, with the started tasks that have none yet"
    );
}

#[test]
fn either_final_can_take_the_last_slot_after_a_limit_shrinks() {
    let mut f = fixtures();
    for n in [1, 2] {
        f.bound(n, "impl", "a", "balanced");
        f.bound(n, "review", "c", "frontier");
    }
    f.limit("b", 1);
    for n in [1, 2] {
        assert_eq!(f.select(n, "review-final").unwrap().host, "b");
    }
    f.bound(1, "review-final", "b", "final");
    assert!(f.select(2, "review-final").is_err());
    f.snapshot.tasks.get_mut(&task(1)).unwrap().ended = true;
    assert_eq!(f.select(2, "review-final").unwrap().host, "b");
}

#[test]
fn two_first_reviews_share_a_reduced_pool_one_landing_at_a_time() {
    let mut f = fixtures();
    for n in [1, 2] {
        f.bound(n, "impl", "a", "balanced");
    }
    f.limit("c", 0);
    // Neither task can request its final until its first review runs.
    // Let the higher-numbered task go first, even if a tie favors task 1.
    for n in [1, 2] {
        assert_eq!(f.select(n, "review").unwrap().host, "b");
    }
    let first = task(2).worker("review");
    let binding = f.select(2, "review").unwrap();
    f.snapshot.pending.insert(first.clone(), binding);
    assert!(f.select(1, "review").is_err());
    f.snapshot.pending.remove(&first);
    f.bound(2, "review", "b", "frontier");
    assert!(f.select(1, "review").is_err());
    assert_eq!(f.select(2, "review-final").unwrap().host, "b");
    f.bound(2, "review-final", "b", "final");
    assert!(f.select(1, "review").is_err());

    f.snapshot.tasks.get_mut(&task(2)).unwrap().ended = true;
    assert_eq!(f.select(1, "review").unwrap().host, "b");
    f.bound(1, "review", "b", "frontier");
    assert_eq!(f.select(1, "review-final").unwrap().host, "b");
}

#[test]
fn a_blocked_review_leaves_another_task_room_to_land() {
    // A needs b then a. B needs both c and b. After the cut the authors
    // fill a, so only B can finish, whichever stage of B needs b.
    for (first, last) in [("c", "b"), ("b", "c")] {
        let mut f = fixtures();
        f.rules.mix[1].models[0].accounts = vec!["b".into()];
        f.rules.mix[2].models[0].accounts = vec!["a".into()];
        for (role, model, login) in [
            ("review", "frontier", first),
            ("review-final", "final", last),
        ] {
            f.rules.mix.push(Row {
                role: role.into(),
                class: Complexity::Complex,
                models: vec![Offer {
                    effort: None,
                    model: model.into(),
                    accounts: vec![login.into()],
                }],
            });
        }
        f.limit("a", 3);
        f.limit("c", 1);
        f.bound(1, "impl", "a", "balanced");
        f.bound(2, "impl", "a", "balanced");
        f.snapshot.tasks.get_mut(&task(2)).unwrap().class = Some(Complexity::Complex);
        assert_eq!(f.select(1, "review").unwrap().host, "b");

        f.limit("a", 2);
        f.limit("b", 1);
        let why = f.select(1, "review").unwrap_err();
        assert!(
            why.contains("no landing order") && why.contains("account limit"),
            "{why}"
        );
        for (role, login) in [("review", first), ("review-final", last)] {
            let worker = task(2).worker(role);
            let pick = f
                .pool()
                .recommend(&worker, Complexity::Complex, Request::Bind, None)
                .unwrap();
            assert_eq!(pick.binding.host, login);
            f.snapshot.pending.insert(worker.clone(), pick.binding);
            assert!(f.select(1, "review").is_err());
            let bound = f.snapshot.pending.remove(&worker).unwrap();
            f.snapshot.workers.entry(worker).or_default().current = Some(bound);
            assert!(f.select(1, "review").is_err());
        }
        f.snapshot.tasks.get_mut(&task(2)).unwrap().ended = true;
        let review = f.select(1, "review").unwrap();
        assert_eq!(review.host, "b");
        f.snapshot.pending.insert(task(1).worker("review"), review);
        assert_eq!(f.select(1, "review-final").unwrap().host, "a");
    }
}

#[test]
fn review_failover_counts_the_slot_it_is_about_to_free() {
    let mut f = fixtures();
    f.rules.tasks_in_hand = Some(3);
    f.limit("a", 4);
    f.limit("b", 3);
    f.limit("c", 1);
    // A needs b or c, then a. B needs b then c. C needs only b.
    f.rules.mix[2].models[0].accounts = vec!["a".into()];
    for (class, role, model, login) in [
        (Complexity::Complex, "review", "final", "b"),
        (Complexity::Complex, "review-final", "frontier", "c"),
        (Complexity::Simple, "review", "final", "b"),
    ] {
        f.rules.mix.push(Row {
            class,
            role: role.into(),
            models: vec![Offer {
                effort: None,
                model: model.into(),
                accounts: vec![login.into()],
            }],
        });
    }
    for (n, class) in [
        (1, CLASS),
        (2, Complexity::Complex),
        (3, Complexity::Simple),
    ] {
        f.bound(n, "impl", "a", "balanced");
        f.snapshot.tasks.get_mut(&task(n)).unwrap().class = Some(class);
    }
    let pick = |f: &Fixture, n, role: &str| {
        let class = f.snapshot.tasks[&task(n)].class.unwrap();
        f.pool()
            .recommend(&task(n).worker(role), class, Request::Bind, None)
    };
    let reviewer = task(1).worker("review");
    let first = pick(&f, 1, "review").unwrap().binding;
    assert_eq!(first.host, "b");
    f.snapshot
        .seat(json!({"seat":reviewer.parts(),"bindings":[first]}))
        .unwrap();

    f.limit("a", 3);
    f.limit("b", 1);
    f.usage[1].exhaustion = serde_json::from_value(json!([
        {"scope":"frontier","resets_at":"20261215T000000Z"}
    ]))
    .unwrap();
    for n in [2, 3] {
        let why = pick(&f, n, "review").unwrap_err().why;
        assert!(why.contains("account limit"), "{why}");
    }
    let next = f
        .pool()
        .recommend(&reviewer, CLASS, Request::Failover, None)
        .unwrap()
        .binding;
    assert_eq!(next.host, "c");
    f.snapshot.pending.insert(reviewer.clone(), next.clone());
    assert!(pick(&f, 3, "review").is_err());
    f.snapshot.pending.remove(&reviewer);
    f.snapshot
        .seat(json!({"seat":reviewer.parts(),"bindings":[first,next]}))
        .unwrap();

    // C releases an author slot for A's final. A then releases c for B.
    assert!(pick(&f, 1, "review-final").is_err());
    assert!(pick(&f, 2, "review").is_err());
    for (n, role, host) in [
        (3, "review", "b"),
        (1, "review-final", "a"),
        (2, "review", "b"),
        (2, "review-final", "c"),
    ] {
        let binding = pick(&f, n, role).unwrap().binding;
        assert_eq!(binding.host, host);
        f.snapshot
            .seat(json!({"seat":task(n).worker(role).parts(),"bindings":[binding]}))
            .unwrap();
        if n == 3 || role == "review-final" {
            f.snapshot.tasks.get_mut(&task(n)).unwrap().ended = true;
        }
    }
    assert!(f.snapshot.in_hand().is_empty());
}

#[test]
fn an_ordinary_review_cannot_take_the_last_feasible_final_after_a_cut() {
    let mut f = fixtures();
    for n in [1, 2] {
        f.bound(n, "impl", "a", "balanced");
    }
    f.bound(1, "review", "c", "frontier");
    f.limit("b", 1);
    f.limit("c", 1);
    assert!(f.select(2, "review").is_err());
    assert_eq!(f.select(1, "review-final").unwrap().host, "b");
    f.limit("c", 2);
    assert_eq!(f.select(2, "review").unwrap().host, "c");
}

#[test]
fn sequential_review_picks_leave_the_final_its_only_account() {
    let mut f = fixtures();
    f.limit("b", 1);
    f.limit("c", 1);
    let author = f.select(1, "impl").unwrap();
    f.snapshot.pending.insert(task(1).worker("impl"), author);
    let first = f.select(1, "review").unwrap();
    assert_eq!(first.host, "c");
    f.snapshot.pending.insert(task(1).worker("review"), first);
    assert_eq!(f.select(1, "review-final").unwrap().host, "b");
}

#[test]
fn reviews_share_the_remaining_room_and_can_rearrange_tentative_choices() {
    let mut f = fixtures();
    f.limit("b", 1);
    f.limit("c", 1);
    // The first pass has only b. The tentative final can move to c.
    f.rules.mix[1].models[0].accounts = vec!["b".into()];
    f.rules.mix[2].models[0].accounts.push("c".into());
    assert!(f.select(1, "impl").is_ok());
    f.bound(1, "impl", "a", "balanced");
    let why = f.select(2, "impl").unwrap_err();
    assert!(why.contains("review") && why.contains("family"), "{why}");
    f.limit("b", 2);
    f.limit("c", 2);
    assert!(f.select(2, "impl").is_ok());
    f.rules
        .accounts
        .get_mut("b")
        .unwrap()
        .models
        .insert("frontier".into(), Limit { workers: 1 });
    assert!(f.select(2, "impl").is_err());
}

#[test]
fn eligible_candidates_exclude_all_writers_before_preferences() {
    let mut f = fixtures();
    f.rules.mix[1]
        .models
        .push(serde_json::from_value(offer("final", &["c"])).unwrap());
    f.snapshot
        .record_turn(&json!({"task":task(1),"can_write":true,"family":"two","wrote":["one"]}))
        .unwrap();
    f.snapshot
        .record_turn(&json!({"task":task(1),"can_write":false,"family":"three"}))
        .unwrap();
    assert_eq!(
        f.select(1, "review").unwrap().model.as_deref(),
        Some("final")
    );
    f.snapshot
        .record_turn(&json!({"task":task(1),"can_write":true,"family":"three"}))
        .unwrap();
    assert!(f.select(1, "review").unwrap_err().contains("wrote"));
    assert!(f.select(1, "review-final").is_err());
}

#[test]
fn topic_turns_and_carried_writers_survive_a_rebuild() {
    let mut f = fixtures();
    let topic = json!({"kind":"topic","name":"designer","repo":"demo","issue":1});
    f.snapshot
        .seat(json!({
            "seat":topic,
            "turns":[{"body":{"seat":topic,"can_write":true,"family":"two"}}],
            "bindings":[{"number":1,"host":"a","wrote":["three"]}]
        }))
        .unwrap();
    assert!(f.snapshot.in_hand().is_empty());
    assert!(f.snapshot.workers.is_empty());
    assert!(f.select(1, "review").unwrap_err().contains("two wrote"));
    assert!(
        f.select(1, "review-final")
            .unwrap_err()
            .contains("three wrote")
    );

    let worker = task(2).worker("impl").parts();
    f.snapshot
        .seat(json!({
            "seat":worker,
            "bindings":[{"number":1,"host":"a","account":"a","model":"balanced","wrote":["two"]}]
        }))
        .unwrap();
    assert!(f.select(2, "review").unwrap_err().contains("two wrote"));
    f.snapshot
        .record_turn(&json!({
            "seat":worker,"can_write":true,"family":"three","target":{"kind":"inbox"}
        }))
        .unwrap();
    assert!(
        f.select(2, "review-final")
            .unwrap_err()
            .contains("three wrote")
    );
}

#[test]
fn control_assignments_count_separately_from_their_seats_and_pins() {
    let mut f = fixtures();
    f.rules.seat.push(Control {
        role: None,
        name: "ctl".into(),
        account: Some("a".into()),
        model: Some("balanced".into()),
        ..Default::default()
    });
    f.limit("a", 1);
    assert!(f.snapshot.in_hand().is_empty());
    f.rules.mix.truncate(1);
    assert_eq!(f.select(1, "impl").unwrap().account.as_deref(), Some("b"));
    f.snapshot.tasks.insert(
        task(1),
        Work {
            control: Some("ctl".into()),
            class: Some(CLASS),
            ..Work::default()
        },
    );
    f.rules.tasks_in_hand = Some(1);
    assert!(f.select(2, "impl").is_ok());
    let pin = f.select(2, "pin").unwrap();
    assert_eq!((&pin.account, &pin.model), (&None, &None));
    f.snapshot.pending.insert(task(2).worker("pin"), pin);
    assert!(f.snapshot.in_hand().is_empty());
    assert_eq!(f.select(3, "pin").unwrap().host, "b");
}

#[test]
fn a_control_takes_a_place_only_with_a_worker_bound_or_about_to_be() {
    let mut f = fixtures();
    f.rules.mix.truncate(1);
    f.rules.tasks_in_hand = Some(2);
    f.rules.seat.push(Control {
        name: "ctl".into(),
        model: Some("balanced".into()),
        ..Default::default()
    });
    for n in 1..=5 {
        let work = f.snapshot.tasks.entry(task(n)).or_default();
        work.control = Some("ctl".into());
        work.class = Some(CLASS);
    }
    assert!(f.snapshot.in_hand().is_empty());
    assert!(f.select(9, "impl").is_ok());

    f.bound(1, "impl", "a", "balanced");
    assert!(f.select(9, "impl").is_ok());
    // A reviewer that is about to be bound is a worker of the task too.
    let reviewer = Binding {
        effort: None,
        number: 1,
        host: "c".into(),
        account: Some("c".into()),
        model: Some("frontier".into()),
    };
    f.snapshot
        .pending
        .insert(task(2).worker("review"), reviewer);
    assert_eq!(f.snapshot.in_hand(), [task(1), task(2)].into());
    assert_eq!(
        f.select(9, "impl").unwrap_err(),
        "tasks in hand: 2 of 2 (demo#1, demo#2)"
    );

    f.snapshot
        .workers
        .get_mut(&task(1).worker("impl"))
        .unwrap()
        .cleared = true;
    assert_eq!(f.snapshot.in_hand(), [task(2)].into());
    assert!(f.select(9, "impl").is_ok());
}

#[test]
fn a_task_that_waits_for_the_owner_holds_no_place_until_its_answer_is_taken() {
    let question = json!({"id":"q-0123abcd","kind":"question"});
    let build = json!({"id":"ask-1","kind":"build","ref":"b-1"});
    let mut f = fixtures();
    f.rules.mix.truncate(1);
    f.rules.tasks_in_hand = Some(1);
    let seat = |f: &mut Fixture, asks: Value, turn: Value| {
        f.snapshot
            .seat(
                json!({"seat":task(1).worker("impl").parts(),"asks":asks,"turn":turn,
            "bindings":[{"number":1,"host":"a","account":"a","model":"balanced"}]}),
            )
            .unwrap();
    };
    f.snapshot.tasks.entry(task(1)).or_default().class = Some(CLASS);
    let running = json!({"id":"turn-1"});
    for (asks, turn, counts) in [
        (json!([]), Value::Null, true),
        // It still works in the turn that asked.
        (json!([question]), running.clone(), true),
        (json!([question, build]), Value::Null, true),
        (json!([question]), Value::Null, false),
        // The answer is there, and its turn runs.
        (json!([]), running, true),
    ] {
        seat(&mut f, asks, turn);
        assert_eq!(f.snapshot.in_hand().contains(&task(1)), counts);
        let other = f.select(9, "impl");
        if counts {
            assert_eq!(other.unwrap_err(), "tasks in hand: 1 of 1 (demo#1)");
        } else {
            assert!(other.is_ok(), "{other:?}");
        }
        // It has its worker all the while, and gets no second one.
        assert_eq!(f.select(1, "impl").unwrap_err(), "task already held");
    }

    // Its worker keeps its place on the account.
    seat(&mut f, json!([question]), Value::Null);
    f.rules.mix[0].models.truncate(1);
    f.limit("a", 1);
    let why = f.select(9, "impl").unwrap_err();
    assert!(why.contains("a: account limit: 1 of 1 workers"), "{why}");

    // Another worker of the task is about to work.
    let reviewer = Binding {
        effort: None,
        number: 1,
        host: "c".into(),
        account: Some("c".into()),
        model: Some("frontier".into()),
    };
    f.snapshot
        .pending
        .insert(task(1).worker("review"), reviewer);
    assert_eq!(f.snapshot.in_hand(), [task(1)].into());
}

#[test]
fn only_a_task_with_a_place_has_a_review_place_kept() {
    let mut f = fixtures();
    f.rules.mix.truncate(2);
    f.rules.mix[0].models.truncate(1);
    f.rules.mix[1].models[0].accounts = vec!["c".into()];
    f.rules.tasks_in_hand = Some(9);
    f.limit("a", 9);
    // One review at a time fits.
    f.limit("c", 1);
    f.bound(1, "impl", "a", "balanced");
    let why = f.select(9, "impl").unwrap_err();
    assert!(
        why.contains("no room in limits") && why.contains("c has 0 of 1 workers"),
        "{why}"
    );

    // It waits for the owner.
    f.snapshot
        .seat(json!({"seat":task(1).worker("impl").parts(),
            "asks":[{"id":"q-0123abcd","kind":"question"}],
            "bindings":[{"number":1,"host":"a","account":"a","model":"balanced"}]}))
        .unwrap();
    assert!(f.select(9, "impl").is_ok());
    // Its own review can still be picked.
    assert_eq!(f.select(1, "review").unwrap().host, "c");

    // Blocked, with no worker.
    f.snapshot.workers.clear();
    for n in 1..=5 {
        let work = f.snapshot.tasks.entry(task(n)).or_default();
        work.control = Some("ctl".into());
        work.class = Some(CLASS);
    }
    assert!(f.select(9, "impl").is_ok());
}

/// The state is in the reason, which `why` shows (#7194).
#[test]
fn a_parked_task_keeps_no_review_place_until_it_goes_on() {
    let mut f = fixtures();
    f.rules.mix.truncate(2);
    f.rules.mix[0].models.truncate(1);
    f.rules.mix[1].models[0].accounts = vec!["c".into()];
    f.rules.tasks_in_hand = Some(9);
    f.limit("a", 9);
    f.limit("c", 2);
    f.bound(1, "impl", "a", "balanced");
    f.bound(2, "impl", "a", "balanced");
    let stands = |f: &mut Fixture, one, two| {
        f.snapshot.stands = [(task(1), one), (task(2), two)].into();
    };

    stands(&mut f, Stand::Works, Stand::Asked);
    let why = f.select(9, "impl").unwrap_err();
    assert!(
        why.contains("held for demo#1 review (in work), demo#2 review (review asked for)"),
        "{why}"
    );

    stands(&mut f, Stand::Parked, Stand::Asked);
    assert!(f.select(9, "impl").is_ok());
    // It has its place in `tasks_in_hand` still, and its own review is picked.
    assert!(f.snapshot.in_hand().contains(&task(1)));
    assert_eq!(f.select(1, "review").unwrap().host, "c");

    // Others took the room meanwhile. It waits as they do.
    f.bound(3, "review", "c", "frontier");
    f.bound(4, "review", "c", "frontier");
    let why = f.select(1, "review").unwrap_err();
    assert!(why.contains("account limit: 2 of 2 workers"), "{why}");
}

#[test]
fn the_first_review_of_a_control_seats_task_leaves_the_final_its_only_account() {
    let mut f = fixtures();
    f.rules.seat.push(Control {
        name: "ctl".into(),
        model: Some("balanced".into()),
        ..Default::default()
    });
    let work = f.snapshot.tasks.entry(task(1)).or_default();
    work.control = Some("ctl".into());
    work.class = Some(CLASS);
    assert!(f.snapshot.in_hand().is_empty());
    // With room for both, the first review takes the first account.
    assert_eq!(f.select(1, "review").unwrap().host, "b");
    // The final can go to `b` alone.
    f.limit("b", 1);
    f.limit("c", 1);
    let first = f.select(1, "review").unwrap();
    assert_eq!(first.host, "c");
    f.snapshot.pending.insert(task(1).worker("review"), first);
    assert_eq!(f.select(1, "review-final").unwrap().host, "b");
}

#[test]
fn helper_counts_only_during_its_own_open_asks() {
    for role in ["test", "debug"] {
        let mut f = fixtures();
        f.limit("b", 1);
        f.bound(1, role, "b", "frontier");
        assert!(f.select(1, "review-final").is_ok());
        let ask = task(1);
        f.snapshot
            .tasks
            .get_mut(&ask)
            .unwrap()
            .asks
            .insert(role.into(), ["x".into(), "y".into()].into());
        assert_eq!(f.select(1, role).unwrap_err(), "earlier ask open");
        assert!(f.select(1, "review-final").is_err());
        f.snapshot
            .tasks
            .get_mut(&ask)
            .unwrap()
            .asks
            .get_mut(role)
            .unwrap()
            .remove("x");
        assert_eq!(f.select(1, role).unwrap_err(), "earlier ask open");
        assert!(f.select(1, "review-final").is_err());
        f.snapshot
            .tasks
            .get_mut(&ask)
            .unwrap()
            .asks
            .get_mut(role)
            .unwrap()
            .remove("y");
        assert_eq!(f.select(1, role).unwrap().number, 1);
        f.bound(1, "review-final", "b", "final");
        assert!(f.select(1, role).is_err());
    }
}

#[test]
fn final_then_review_then_ask_then_start() {
    let mut f = fixtures();
    f.limit("b", 1);
    f.rules.mix[1].models[0].accounts.truncate(1);
    let ready = ["impl", "test", "review", "review-final"].map(|r| (task(1).worker(r), CLASS));
    let picks = plan(&f.pool(), ready.into());
    assert_eq!(
        picks
            .iter()
            .map(|(w, _)| w.role.as_str())
            .collect::<Vec<_>>(),
        ["review-final", "review", "test", "impl"]
    );
    assert!(picks[0].1.is_ok());
    assert!(picks[1..].iter().all(|(_, r)| r.is_err()));
}

#[test]
fn load_and_holders_follow_the_effective_handoff() {
    let mut f = fixtures();
    let w = task(1).worker("review");
    f.rules.mix[1].models[0].accounts.push("a".into());
    f.snapshot
        .seat(json!({"seat":w.parts(),"voided":[4],"bindings":[
            {"number":1,"host":"c","account":"c","model":"frontier","released":true},
            {"number":2,"host":"b","account":"b","model":"frontier"},
            {"number":3,"host":"a","account":"a","model":"frontier","void":true}
        ]}))
        .unwrap();
    let pick = |f: &Fixture, request| {
        f.pool()
            .recommend(&w, CLASS, request, None)
            .unwrap()
            .binding
    };
    assert_eq!(pick(&f, Request::Rebind).host, "b");
    assert_eq!(pick(&f, Request::Failover).number, 5);
    f.snapshot.workers.get_mut(&w).unwrap().owed = Some("c".into());
    assert_eq!(pick(&f, Request::Failover).host, "c");
    f.usage[2].limit_reached = Some("spent".into());
    assert!(
        f.pool()
            .recommend(&w, CLASS, Request::Failover, None)
            .is_err()
    );
}

/// Each of these documents is refused as a whole (#4394).
#[test]
fn a_seat_document_that_cannot_be_read_still_takes_its_place() {
    let bound = json!({"number":1,"host":"a","account":"a","model":"balanced"});
    let turn = json!({"body":{"binding":1,"host":"a","account":"a","model":"balanced"}});
    let other = task(9).worker("impl").parts();
    let mut with_text = bound.clone();
    with_text["number"] = json!("1");
    for (bad, places) in [
        (json!({"bindings":[bound],"voided":[1]}), 1),
        (json!({"bindings":[bound],"turns":"none"}), 1),
        (json!({"bindings":[with_text]}), 1),
        (
            json!({"bindings":[{"number":1,"host":"a"}],"turns":[turn]}),
            1,
        ),
        (
            json!({"bindings":[{"number":1,"host":"a","account":"a"}]}),
            1,
        ),
        (
            json!({"bindings":[bound],"voided":"none","cleared":true}),
            0,
        ),
        (json!({"bindings":[],"voided":"none"}), 0),
        // The key alone still names the worker.
        (json!({"bindings":[bound],"seat":"none"}), 1),
        (json!({"bindings":[bound],"seat":{"kind":"work"}}), 1),
        (json!({"bindings":[bound],"seat":other}), 1),
    ] {
        let mut f = fixtures();
        f.rules.mix.truncate(1);
        f.limit("a", 1);
        let w = task(1).worker("impl");
        let mut doc = bad.clone();
        if bad.get("seat").is_none() {
            doc["seat"] = w.parts();
            assert!(f.snapshot.clone().seat(doc.clone()).is_err(), "{bad}");
        }
        let key = format!("doc.bridge.seat.{}", w.seat().key().unwrap());
        f.snapshot.take(&key, &doc);
        assert_eq!(f.snapshot.in_hand().len(), places, "{bad}");
        let host = if places == 1 { "b" } else { "a" };
        assert_eq!(f.select(2, "impl").unwrap().host, host, "{bad}");
        // The place in N is taken as well.
        f.rules.tasks_in_hand = Some(1);
        assert_eq!(f.select(2, "impl").is_err(), places == 1, "{bad}");
    }
}

#[test]
fn only_a_later_handover_leaving_work_on_the_owed_host_releases_it() {
    let mut f = fixtures();
    let w = task(1).worker("review");
    let mut seat = json!({
        "seat":w.parts(),
        "bindings":[
            {"number":1,"host":"b","account":"b","model":"frontier"},
            {"number":2,"host":"c","account":"c","model":"frontier","left_work":"a"}
        ],
        "turns":[{"body":{"binding":1},"owed":{"host":"b"}}]
    });
    let rebind = |f: &Fixture| f.pool().recommend(&w, CLASS, Request::Rebind, Some("c"));
    f.snapshot.seat(seat.clone()).unwrap();
    assert!(rebind(&f).unwrap_err().why.contains("host required: b"));

    seat["bindings"][1]["left_work"] = json!("b");
    f.snapshot.seat(seat.clone()).unwrap();
    assert_eq!(rebind(&f).unwrap().binding.host, "c");

    // Returning to the same host can incur a fresh obligation there.
    seat["bindings"]
        .as_array_mut()
        .unwrap()
        .push(json!({"number":3,"host":"b","account":"b","model":"frontier"}));
    seat["turns"]
        .as_array_mut()
        .unwrap()
        .push(json!({"body":{"binding":3},"owed":{"host":"b"}}));
    f.snapshot.seat(seat).unwrap();
    assert!(rebind(&f).unwrap_err().why.contains("host required: b"));
}

#[test]
fn voiding_an_unproven_handover_does_not_restore_the_displaced_owed_host() {
    let mut snapshot = Snapshot::default();
    let w = task(1).worker("impl");
    let turn = "20261214T180000Z-a-impl-1-1";
    let mut seat = json!({
        "seat":w.parts(),
        "bindings":[
            {"number":1,"host":"a","account":"a","model":"balanced","proven":true},
            {"number":2,"host":"b","account":"b","model":"frontier",
             "level":"task-only","proven":false,"over":turn,"left_work":"a"}
        ],
        "turns":[{"body":{"id":turn,"binding":1},"owed":{"host":"a"},"published":true}]
    });
    snapshot.seat(seat.clone()).unwrap();
    assert_eq!(snapshot.workers[&w].owed, None);

    seat["bindings"][1]["void"] = json!(true);
    seat["bindings"]
        .as_array_mut()
        .unwrap()
        .push(json!({"number":3,"host":"c","account":"c","model":"frontier"}));
    snapshot.seat(seat).unwrap();
    let history = &snapshot.workers[&w];
    assert_eq!(history.owed, None);
    assert_eq!(history.current.as_ref().unwrap().number, 3);
    assert!(!history.hosts.contains("b"));
}

#[test]
fn failover_prefers_model_then_runtime_and_cannot_consume_the_last_family() {
    let mut f = fixtures();
    f.bound(1, "impl", "a", "balanced");
    f.rules.mix[0].models[0].accounts.push("c".into());
    f.rules.mix[0].models.reverse();
    let w = task(1).worker("impl");
    let pick = |f: &Fixture| f.pool().recommend(&w, CLASS, Request::Failover, None);
    assert_eq!(pick(&f).unwrap().binding.account.as_deref(), Some("c"));
    f.limit("c", 0);
    assert!(pick(&f).is_err());
    f.rules.mix.truncate(1);
    assert_eq!(pick(&f).unwrap().binding.account.as_deref(), Some("b"));
    f.rules.accounts.get_mut("c").unwrap().runtime = "other".into();
    f.usage[2].runtime = "other".into();
    f.limit("c", 2);
    assert_eq!(pick(&f).unwrap().binding.account.as_deref(), Some("b"));
}

#[test]
fn a_class_upgrade_follows_the_new_mix_even_when_the_old_model_is_available() {
    let mut f = fixtures();
    f.bound(1, "impl", "a", "balanced");
    f.rules.mix[0].class = Complexity::Complex;
    f.rules.mix[0].models.reverse();
    let pick = f
        .pool()
        .recommend(
            &task(1).worker("impl"),
            Complexity::Complex,
            Request::Rebind,
            None,
        )
        .unwrap();
    assert_eq!(pick.binding.model.as_deref(), Some("frontier"));
    let reviewer = task(1).worker("review");
    f.bound(1, "review", "c", "frontier");
    let upgrade = |f: &Fixture| {
        f.pool()
            .recommend(
                &task(1).worker("impl"),
                Complexity::Complex,
                Request::Rebind,
                None,
            )
            .unwrap()
            .binding
    };
    assert_eq!(upgrade(&f).model.as_deref(), Some("balanced"));
    f.snapshot.pending.insert(
        reviewer.clone(),
        Binding {
            effort: None,
            number: 2,
            host: "b".into(),
            account: Some("b".into()),
            model: Some("final".into()),
        },
    );
    assert_eq!(upgrade(&f).model.as_deref(), Some("balanced"));
    f.snapshot.pending.remove(&reviewer);
    let old = f.snapshot.workers.remove(&reviewer).unwrap();
    f.snapshot.pending.insert(reviewer, old.current.unwrap());
    assert_eq!(upgrade(&f).model.as_deref(), Some("balanced"));
}

#[test]
fn an_open_ask_allows_failover_but_no_rebind_for_a_later_build() {
    let mut f = fixtures();
    f.bound(1, "debug", "b", "frontier");
    f.rules.mix[3].models[0].accounts.push("c".into());
    let helper = task(1).worker("debug");
    f.snapshot
        .tasks
        .get_mut(&task(1))
        .unwrap()
        .asks
        .insert("debug".into(), ["first".into()].into());
    let on_c = |f: &Fixture, request| f.pool().recommend(&helper, CLASS, request, Some("c"));
    let open = on_c(&f, Request::Rebind).unwrap_err();
    assert_eq!(open.why, "earlier ask open");
    assert!(on_c(&f, Request::Failover).is_ok());
    f.snapshot.tasks.get_mut(&task(1)).unwrap().asks.clear();
    assert!(on_c(&f, Request::Rebind).is_ok());
}

#[test]
fn an_outgoing_author_only_excludes_its_family_if_it_wrote() {
    let mut f = fixtures();
    f.bound(1, "impl", "a", "balanced");
    f.rules.mix[1].models = vec![serde_json::from_value(offer("balanced", &["c"])).unwrap()];
    let w = task(1).worker("impl");
    let pick = |f: &Fixture| f.pool().recommend(&w, CLASS, Request::Failover, None);
    assert_eq!(pick(&f).unwrap().binding.model.as_deref(), Some("frontier"));
    f.snapshot.workers.get_mut(&w).unwrap().cleared = true;
    assert!(f.select(1, "review").is_ok());
    f.snapshot
        .record_turn(&json!({"seat":w.parts(),"can_write":true,"family":"one"}))
        .unwrap();
    assert!(f.select(1, "review").is_err());
    f.snapshot.workers.get_mut(&w).unwrap().cleared = false;
    assert!(pick(&f).unwrap_err().why.contains("independent"));
    f.rules.mix[1]
        .models
        .push(serde_json::from_value(offer("frontier", &["c"])).unwrap());
    assert!(pick(&f).unwrap_err().why.contains("independent"));
}

#[test]
fn a_held_reviewer_still_needs_an_independent_family_after_failover() {
    let mut f = fixtures();
    let w = task(1).worker("impl");
    f.bound(1, "impl", "a", "balanced");
    f.snapshot
        .record_turn(&json!({"seat":w.parts(),"can_write":true,"family":"one"}))
        .unwrap();
    f.rules.dispatch_hold.holds = vec![json!({"covers":{"kind":"account","account":"c"}})];
    f.rules.mix[1].models = serde_json::from_value(json!([
        offer("frontier", &["c"]),
        offer("balanced", &["c"]),
        offer("final", &["missing"])
    ]))
    .unwrap();
    let pick = |f: &Fixture| f.pool().recommend(&w, CLASS, Request::Failover, None);
    // Neither a writer nor an offer without a configured account suffices.
    assert!(pick(&f).unwrap_err().why.contains("independent"));
    // The hold affects today's landing count, but c can review after release.
    f.rules.mix[1].models[2].accounts.push("c".into());
    assert_eq!(pick(&f).unwrap().binding.host, "b");
}

#[test]
fn a_held_final_cannot_hide_loss_of_the_first_review_on_rebind() {
    let mut f = fixtures();
    f.bound(1, "impl", "a", "balanced");
    f.rules.dispatch_hold.holds = vec![json!({"covers":{"kind":"role","role":"review-final"}})];
    for row in &mut f.rules.mix[..3] {
        row.class = Complexity::Complex;
    }
    f.rules.mix[0].models.reverse();
    // Another class's independent offer cannot rescue the upgrade.
    f.rules
        .mix
        .push(serde_json::from_value(row("review", json!([offer("final", &["c"])]))).unwrap());
    let pick = f
        .pool()
        .recommend(
            &task(1).worker("impl"),
            Complexity::Complex,
            Request::Rebind,
            None,
        )
        .unwrap();
    assert_eq!(pick.binding.model.as_deref(), Some("balanced"));
}

#[test]
fn an_existing_writer_can_move_even_if_the_review_mix_is_already_blocked() {
    let mut f = fixtures();
    let worker = task(1).worker("impl");
    f.bound(1, "impl", "a", "balanced");
    f.snapshot
        .record_turn(&json!({"seat":worker.parts(),"can_write":true,"family":"two"}))
        .unwrap();
    // The sole review family already wrote. Moving to it adds no writer.
    let next = f
        .pool()
        .recommend(&worker, CLASS, Request::Failover, None)
        .unwrap();
    assert_eq!(next.binding.model.as_deref(), Some("frontier"));
}

#[test]
fn an_existing_review_conflict_allows_an_unrelated_replacement_author() {
    let w = task(1).worker("impl");
    for request in [Request::Failover, Request::Rebind] {
        let mut f = fixtures();
        f.bound(1, "impl", "a", "balanced");
        f.bound(1, "review", "c", "frontier");
        f.snapshot
            .record_turn(&json!({"seat":w.parts(),"can_write":true,"family":"two"}))
            .unwrap();
        f.rules.mix[0].models.remove(0);
        let pick = |f: &Fixture| f.pool().recommend(&w, CLASS, request, None);
        assert!(pick(&f).unwrap_err().why.contains("independent"));
        f.rules.mix[0]
            .models
            .push(serde_json::from_value(offer("balanced", &["c"])).unwrap());
        assert_eq!(pick(&f).unwrap().binding.host, "c");
    }
}

#[test]
fn a_bound_review_conflict_does_not_park_an_unrelated_assignment() {
    for role in ["review", "review-retired"] {
        let mut f = fixtures();
        f.bound(1, "impl", "a", "balanced");
        f.bound(1, role, "c", "frontier");
        f.wrote("two");
        // The current role has an independent replacement on c. The retired
        // role has no offers. Neither binding can be moved by task 2's pick.
        f.rules.mix[1]
            .models
            .push(serde_json::from_value(offer("final", &["c"])).unwrap());
        assert!(f.select(2, "impl").is_ok(), "{role}");
    }
}

#[test]
fn a_fresh_reading_at_or_over_the_limit_blocks_until_it_drops() {
    let mut f = fixtures();
    f.rotation();
    for (used, blocked) in [(85., true), (84.9, false), (100., true)] {
        f.usage[0].buckets[0].used_pct = used;
        assert_eq!(f.select(1, "impl").is_err(), blocked);
    }
}

#[test]
fn only_the_all_models_week_bucket_counts_for_a_weekly_guard() {
    let mut f = fixtures();
    f.rotation();
    assert!(f.select(1, "impl").is_ok());
    f.usage[0].buckets.remove(0);
    assert!(f.select(1, "impl").is_err());
}

#[test]
fn a_guard_names_the_scope_that_holds_the_model_of_an_agy_login() {
    let mut f = fixtures();
    f.rules.accounts.get_mut("b").unwrap().runtime = "agy".into();
    f.usage[1].runtime = "agy".into();
    // The windows of units/seat-agy/fixtures/agy-usage.txt.
    f.usage[1].buckets = serde_json::from_value(json!([
        {"scope":"gemini","window":"week","used_pct":19.0},
        {"scope":"gemini","window":"5h","used_pct":10.0},
        {"scope":"claude+gpt","window":"week","used_pct":10.0},
        {"scope":"claude+gpt","window":"5h","used_pct":100.0}
    ]))
    .unwrap();
    let why = f.select(1, "review-final").unwrap_err();
    assert!(
        why.contains(r#"no collected usage for final: the reading has only the scopes {"claude+gpt", "gemini"}"#),
        "{why}"
    );

    f.rules.usage_dispatch = serde_json::from_value(json!({"guards":{"b":{
        "runtime":"agy","profile":"b","model":"final","account":"0123456789ab","max_age_s":1800,
        "limits":[{"scope":"gemini","window":"week","stop_at_pct":90}]
    }}}))
    .unwrap();
    assert_eq!(f.select(1, "review-final").unwrap().host, "b");
    f.usage[1].buckets[0].used_pct = 90.;
    let why = f.select(1, "review-final").unwrap_err();
    assert!(why.contains("gemini week is 90% used"), "{why}");

    // A spent window of the scope counts, also one that the guard does not list.
    f.usage[1].buckets[0].used_pct = 19.;
    f.usage[1].buckets[1].used_pct = 100.;
    let why = f.select(1, "review-final").unwrap_err();
    assert!(why.contains("account spent"), "{why}");

    // A guard counts for its own model alone.
    f.usage[1].buckets[1].used_pct = 10.;
    let why = f.select(1, "debug").unwrap_err();
    assert!(why.contains("no collected usage for frontier"), "{why}");
}

#[test]
fn a_window_without_a_threshold_still_needs_unused_allowance() {
    for limit in [
        json!({"scope":"all","window":"session"}),
        json!({"scope":"all","window":"session","stop_at_pct":null}),
    ] {
        let mut f = fixtures();
        f.rules.usage_dispatch = serde_json::from_value(json!({"guards":{"a":{
            "runtime":"codex","profile":"a","model":"balanced","account":"0123456789ab","max_age_s":1800,
            "limits":[{"scope":"all","window":"week","stop_at_pct":85},limit]
        }}})).unwrap();
        assert!(f.select(1, "impl").is_err());
        f.usage[0].buckets.push(Bucket {
            scope: "all".into(),
            window: "session".into(),
            used_pct: 100.,
            resets_at: None,
        });
        assert!(f.select(1, "impl").is_err());
        f.usage[0].buckets.last_mut().unwrap().used_pct = 99.;
        assert!(f.select(1, "impl").is_ok());
    }
}

#[test]
fn the_latest_collected_reading_wins_and_reopens_rotation() {
    let mut f = fixtures();
    f.rotation();
    f.usage.push(record(
        "a",
        "a",
        90.,
        "20261214T175000Z",
        "20261214T175000Z",
    ));
    assert!(f.select(1, "impl").is_ok());
    f.usage.reverse();
    assert!(f.select(1, "impl").is_ok());
}

#[test]
fn a_later_superseded_record_cannot_hide_the_current_login() {
    let mut f = fixtures();
    f.rotation();
    let mut old = record("a", "a", 99., NOW, NOW);
    old.account = "fedcba987654".into();
    old.replaced_by = Some(f.usage[0].account.clone());
    old.place = f.usage[0].place + 1;
    f.usage.push(old);
    assert_eq!(f.select(1, "impl").unwrap().host, "a");
    f.usage.reverse();
    assert_eq!(f.select(1, "impl").unwrap().host, "a");
}

#[test]
fn missing_and_stale_readings_count_as_over_the_limit() {
    let mut f = fixtures();
    f.rotation();
    // The other logins have their own vendor accounts.
    f.usage[1].account = "bbbbbbbbbbbb".into();
    f.usage[2].account = "cccccccccccc".into();
    for (stamp, ok) in [
        ("20261214T173000Z", true),
        ("20261214T172959Z", false),
        ("20261214T180001Z", false),
        ("not-a-stamp", false),
    ] {
        f.usage[0] = record("a", "a", 10., stamp, stamp);
        assert_eq!(f.select(1, "impl").is_ok(), ok);
    }
    f.usage[0] = record("a", "a", 10., "20261214T172959Z", NOW);
    assert!(f.select(1, "impl").is_err());
    f.usage[0] = record("a", "a", 10., NOW, NOW);
    f.usage[0].replaced_by = Some("fedcba987654".into());
    assert!(f.select(1, "impl").is_err());
    f.usage.remove(0);
    assert!(f.select(1, "impl").is_err());
}

#[test]
fn without_a_vendor_account_profile_identity_is_per_serving_host() {
    let mut f = cause::alone(&["a"]);
    f.rules.usage_dispatch = serde_json::from_value(json!({"guards":{"a":{
        "runtime":"codex","profile":"a","model":"balanced","max_age_s":1800,
        "limits":[{"scope":"all","window":"week"}]
    }}}))
    .unwrap();
    assert!(f.select(1, "impl").is_ok());
    for field in ["host", "user", "login"] {
        let mut wrong = record("a", "a", 10., NOW, NOW);
        match field {
            "host" => wrong.host = "other".into(),
            "user" => wrong.user = Some("other".into()),
            _ => wrong.login = Some("other".into()),
        }
        f.usage[0] = wrong;
        assert!(f.select(1, "impl").is_err());
    }
}

#[test]
fn either_host_can_collect_for_both_logins_of_one_vendor_account() {
    let mut f = cause::alone(&["a", "b"]);
    let guard = |login| {
        json!({
            "runtime":"codex","profile":login,"model":"balanced","account":"0123456789ab",
            "max_age_s":1800,"limits":[{"scope":"all","window":"week","stop_at_pct":85}]
        })
    };
    f.rules.usage_dispatch = serde_json::from_value(json!({
        "guards":{"a":guard("a"),"b":guard("b")}
    }))
    .unwrap();
    for writer in ["a", "b"] {
        f.usage = vec![record(writer, writer, 50., NOW, NOW)];
        let mut pool = f.pool();
        let open = json!(pool.accounts());
        pool.now += chrono::Duration::seconds(1801);
        let stale = json!(pool.accounts());
        for login in ["a", "b"] {
            assert_eq!(open[login]["open"], true);
            assert_eq!(open[login]["usage"], "codex.0123456789ab");
            assert_eq!(stale[login]["open"], false);
            assert_eq!(stale[login]["detail"], "usage reading is stale");
        }
    }
}

#[test]
fn only_a_current_reading_of_the_guarded_runtime_and_account_counts() {
    let mut f = cause::alone(&["a"]);
    f.rotation();
    f.usage = vec![record("b", "b", 50., NOW, NOW)];
    assert!(f.select(1, "impl").is_ok());
    let mut stopped = record("c", "c", 85., NOW, NOW);
    stopped.place = 2;
    f.usage.insert(0, stopped);
    assert!(f.select(1, "impl").unwrap_err().contains("rotation limit"));
    f.usage.remove(0);
    f.usage[0].runtime = "claude".into();
    assert!(f.select(1, "impl").is_err());
    f.usage[0].runtime = "codex".into();
    f.usage[0].replaced_by = Some("bbbbbbbbbbbb".into());
    assert!(f.select(1, "impl").is_err());
    f.usage[0].replaced_by = None;
    f.usage[0].account = "bbbbbbbbbbbb".into();
    assert!(f.select(1, "impl").is_err());
    f.usage[0].login = Some("a".into());
    f.usage[0].host = "a".into();
    let mut matching = record("b", "b", 50., NOW, NOW);
    matching.place = 2;
    f.usage.push(matching);
    assert!(f.select(1, "impl").is_err());
    let state = json!(f.pool().accounts());
    assert_eq!(state["a"]["cause"], "unread");
    assert!(state["a"].get("usage").is_none());
}

#[test]
fn all_guards_of_a_login_must_agree_before_sharing_a_reading() {
    let mut f = cause::alone(&["a"]);
    f.rules.mix[0]
        .models
        .push(serde_json::from_value(offer("frontier", &["a"])).unwrap());
    f.usage = vec![record("b", "b", 50., NOW, NOW)];
    let guard = |model, age| {
        json!({
            "runtime":"codex","profile":"a","model":model,"max_age_s":age,
            "limits":[{"scope":"all","window":"week"}]
        })
    };
    let mut first = guard("balanced", 1800);
    first["account"] = json!("0123456789ab");
    let mut other = guard("frontier", 60);
    other["account"] = json!("bbbbbbbbbbbb");
    for second in [&other, &guard("balanced", 60)] {
        f.rules.usage_dispatch = serde_json::from_value(json!({
            "guards":{"first":first,"second":second}
        }))
        .unwrap();
        for elapsed in [0, 61] {
            let mut pool = f.pool();
            pool.now += chrono::Duration::seconds(elapsed);
            assert!(
                pool.recommend(&task(1).worker("impl"), CLASS, Request::Bind, None)
                    .is_err()
            );
            let state = json!(pool.accounts());
            assert_eq!(state["a"]["cause"], "unread");
            assert!(state["a"].get("usage").is_none());
        }
    }
    // Identity is shared, but each model keeps its own age limit.
    other["account"] = first["account"].clone();
    f.rules.usage_dispatch = serde_json::from_value(json!({
        "guards":{"first":first,"second":other}
    }))
    .unwrap();
    let mut pool = f.pool();
    pool.now += chrono::Duration::seconds(61);
    let state = json!(pool.accounts());
    assert_eq!(state["a"]["usage"], "codex.0123456789ab");
    assert_eq!(state["a"]["models"]["balanced"]["open"], true);
    assert_eq!(
        state["a"]["models"]["frontier"]["detail"],
        "usage reading is stale"
    );
}

#[test]
fn sleeping_workers_are_excluded_even_when_preferred() {
    let mut f = fixtures();
    f.rules.mix.truncate(1);
    for hold in [
        json!({"kind":"host","host":"a"}),
        json!({"kind":"account","account":"a"}),
    ] {
        f.rules.dispatch_hold.holds = vec![json!({"covers":hold})];
        assert_eq!(f.select(1, "impl").unwrap().host, "b");
    }
    for hold in [
        json!({"kind":"fleet"}),
        json!({"kind":"role","role":"impl"}),
        json!({"kind":"task","task":task(1)}),
        json!({"kind":"seat","seat":task(1).worker("impl").parts()}),
    ] {
        f.rules.dispatch_hold.holds = vec![json!({"covers":hold})];
        assert!(f.select(1, "impl").is_err());
    }
}

#[test]
fn a_hold_applies_until_the_rules_revision_that_removes_it() {
    let mut f = fixtures();
    f.rules.mix.truncate(1);
    for hold in [
        json!({"covers":{"kind":"host","host":"a"},"until":"20261201T000000Z"}),
        json!({"host":"a","seats":[]}),
    ] {
        f.rules.dispatch_hold.holds = vec![hold];
        assert_eq!(f.select(1, "impl").unwrap().host, "b");
    }
    f.rules.dispatch_hold = serde_json::from_value(json!({"next":4})).unwrap();
    assert_eq!(f.select(1, "impl").unwrap().host, "a");
}

#[test]
fn account_order_then_usage_then_history_load_and_name() {
    let mut f = fixtures();
    let choose = |f: &Fixture| f.select(1, "review").unwrap().host;
    // Within an offer the host name breaks a complete tie.
    f.rules.mix[1].models[0].accounts.reverse();
    assert_eq!(choose(&f), "b");
    f.bound(2, "impl", "b", "balanced");
    assert_eq!(choose(&f), "c");
    f.bound(1, "test", "b", "frontier");
    // Familiarity only wins once b has room for task 2's final as well.
    assert_eq!(choose(&f), "c");
    f.limit("b", 3);
    assert_eq!(choose(&f), "b");
    f.usage[2].buckets[0].used_pct = 10.;
    assert_eq!(choose(&f), "c");
    let preferred = serde_json::from_value(offer("frontier", &["b"])).unwrap();
    f.rules.mix[1].models.insert(0, preferred);
    assert_eq!(choose(&f), "b");
    f.usage[1].limit_reached = Some("spent".into());
    assert_eq!(choose(&f), "c");
}

#[test]
fn idle_seat_with_one_active_task_is_free_below_limit() {
    let mut f = fixtures();
    f.rules.mix.truncate(1);
    f.bound(1, "impl", "a", "balanced");
    assert_eq!(f.select(2, "impl").unwrap().host, "a");
    assert!(f.select(1, "impl").unwrap_err().contains("already held"));
    f.rules
        .accounts
        .get_mut("a")
        .unwrap()
        .models
        .insert("balanced".into(), Limit { workers: 1 });
    assert_eq!(f.select(2, "impl").unwrap().host, "b");
    f.snapshot.tasks.get_mut(&task(1)).unwrap().ended = true;
    assert_eq!(f.select(2, "impl").unwrap().host, "a");
}

#[test]
fn a_first_ask_and_a_later_ask_both_reserve_room() {
    let mut f = fixtures();
    f.limit("b", 1);
    for already_bound in [false, true] {
        if already_bound {
            f.bound(1, "debug", "b", "frontier");
        }
        let picks = plan(
            &f.pool(),
            vec![
                (task(1).worker("debug"), CLASS),
                (task(2).worker("test"), CLASS),
            ],
        );
        assert!(picks[0].1.is_ok());
        assert!(picks[1].1.is_err());
    }
}

#[test]
fn key_tokens_keep_worker_names_distinct() {
    let t = Task {
        repo: "x.y_z".into(),
        issue: 3,
    };
    assert_eq!(
        t.worker("review-final").seat().key().unwrap(),
        "worker.review-final.x_2ey_5fz.3"
    );
    let escaped = Task {
        repo: "x_2ey_5fz".into(),
        issue: 3,
    };
    assert_ne!(
        t.worker("impl").seat().key().unwrap(),
        escaped.worker("impl").seat().key().unwrap()
    );
    let other = Task {
        repo: "final-x.y_z".into(),
        issue: 3,
    };
    assert_ne!(
        other.worker("review").seat().key().unwrap(),
        t.worker("review-final").seat().key().unwrap()
    );
}

#[test]
fn a_new_author_may_not_invalidate_a_bound_review() {
    let mut f = fixtures();
    f.bound(1, "impl", "a", "balanced");
    f.bound(1, "review", "c", "frontier");
    let w = task(1).worker("impl");
    assert!(
        f.pool()
            .recommend(&w, CLASS, Request::Failover, None)
            .unwrap_err()
            .why
            .contains("independent")
    );
    f.rules.mix[0].models[0].accounts.push("c".into());
    assert_eq!(
        f.pool()
            .recommend(&w, CLASS, Request::Failover, None)
            .unwrap()
            .binding
            .host,
        "c"
    );
}

/// One rule, whose stages are `review` and `review-final`.
fn stages(first: Value, last: Value) -> Value {
    let stage = |id: &str, more: Value| {
        let mut s = json!({"id":id,"proof":["bridge"],"main":"any"});
        s.as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        s
    };
    json!({"id":"r","path":[{"id":"p","stage":[stage("first",first),stage("final",last)]}]})
}

impl Fixture {
    /// Every model is of one family, and these are the review rules.
    fn one_family(rules: Value) -> Self {
        let mut f = fixtures();
        for model in f.rules.models.values_mut() {
            model.family = "one".into();
        }
        f.review(rules);
        f
    }
    fn review(&mut self, rules: Value) {
        let doc: Rules = serde_json::from_value(json!({"review":{"rule":rules}})).unwrap();
        self.rules.review = doc.review;
    }
    fn wrote(&mut self, family: &str) {
        self.snapshot
            .record_turn(&json!({"task":task(1),"can_write":true,"family":family}))
            .unwrap();
    }
}

fn on() -> Value {
    json!({"writer_family_counts":true})
}

/// #3470: two logins of one family write and review where the policy says so.
#[test]
fn the_policy_says_for_each_stage_whether_the_writers_family_reviews() {
    let off = || json!({});
    for (first, last, blocks) in [
        (off(), off(), Some("review-final")),
        (on(), off(), Some("review-final")),
        (off(), on(), Some("review")),
        (on(), on(), None),
        (json!({"writer_family_counts":false}), on(), Some("review")),
        // The document still excludes the families that it names.
        (
            json!({"writer_family_counts":true,"family_not_in":["authors"]}),
            on(),
            Some("review"),
        ),
    ] {
        let mut f = Fixture::one_family(json!([stages(first.clone(), last.clone())]));
        let bound = f.select(1, "impl");
        match blocks {
            None => assert!(bound.is_ok(), "{bound:?}"),
            Some(role) => {
                let why = bound.unwrap_err();
                assert!(why.contains(&format!("{role} needs an indep")), "{why}");
            }
        }
        f.wrote("one");
        for (role, stage) in [("review", &first), ("review-final", &last)] {
            let counts =
                stage["writer_family_counts"] == true && stage.get("family_not_in").is_none();
            let pick = f.select(1, role);
            assert_eq!(pick.is_ok(), counts, "{role} {stage}: {pick:?}");
            if let Err(why) = pick {
                assert!(why.contains("one wrote the change"), "{why}");
            }
        }
    }
}

#[test]
fn a_bound_reviewer_of_the_writers_family_holds_the_task_only_where_it_does_not_count() {
    for counts in [false, true] {
        let stage = json!({"writer_family_counts":counts});
        let mut f = Fixture::one_family(json!([stages(stage.clone(), stage)]));
        f.bound(1, "impl", "a", "balanced");
        f.bound(1, "review", "c", "frontier");
        f.wrote("one");
        // The other stage's pick needs the whole task to be able to land.
        let last = f.select(1, "review-final");
        assert_eq!(last.is_ok(), counts, "{last:?}");
        let moved = f
            .pool()
            .recommend(&task(1).worker("impl"), CLASS, Request::Failover, None);
        assert_eq!(moved.is_ok(), counts, "{moved:?}");
    }
}

#[test]
fn rows_that_cannot_be_read_or_do_not_match_let_no_writer_review() {
    let all = || stages(on(), on());
    let only = |when: Value| {
        let mut rule = all();
        rule["when"] = when;
        json!([rule])
    };
    for (rules, counts) in [
        (json!([all()]), true),
        (json!([]), false),
        (json!([stages(json!({"unknown":1}), on())]), false),
        (only(json!({"repo":["other"]})), false),
        (only(json!({"authors_within":["one"]})), true),
        (only(json!({"authors_within":["two"]})), false),
        (only(json!({"class":["standard"]})), true),
        (only(json!({"class":["complex"]})), false),
    ] {
        let mut f = Fixture::one_family(rules.clone());
        f.wrote("one");
        assert_eq!(f.select(1, "review").is_ok(), counts, "{rules}");
    }
}

#[test]
fn a_rule_that_the_risk_leaves_open_must_let_the_writer_review_too() {
    let mut sensitive = stages(json!({}), json!({}));
    sensitive["id"] = json!("sensitive");
    sensitive["when"] = json!({"risk":["sensitive"]});
    let mut f = Fixture::one_family(json!([sensitive, stages(on(), on())]));
    f.wrote("one");
    assert!(f.select(1, "review").is_err());
    for (risk, counts) in [(Risk::Sensitive, false), (Risk::Ordinary, true)] {
        f.snapshot.tasks.get_mut(&task(1)).unwrap().risk = Some(risk);
        assert_eq!(f.select(1, "review").is_ok(), counts, "{risk:?}");
    }
}

#[test]
fn a_row_of_the_mix_without_a_stage_holds_no_change_up_once_the_writer_may_review() {
    for (more, admits) in [(json!({}), false), (on(), true)] {
        let mut rule = stages(more, json!({}));
        rule["path"][0]["stage"].as_array_mut().unwrap().truncate(1);
        let f = Fixture::one_family(json!([rule]));
        assert_eq!(f.select(1, "impl").is_ok(), admits);
    }
}

fn five_accounts(d_workers: usize) -> Fixture {
    let mut f = fixtures();
    f.rules.tasks_in_hand = Some(3);
    for (name, workers) in [("d", d_workers), ("e", 2)] {
        f.rules.accounts.insert(
            name.into(),
            serde_json::from_value(json!({
                "host":name,"user":"user","runtime":"codex","workers":workers
            }))
            .unwrap(),
        );
        f.usage.push(record(name, name, 50., NOW, NOW));
    }
    f.limit("b", 1);
    f.rules.mix[0].models.truncate(1);
    f.rules.mix[1].models[0].accounts = vec!["c".into()];
    f
}

fn add_complex_pair(f: &mut Fixture, writer: &str, reviewer: &str) {
    f.rules.mix.extend([
        Row {
            role: "impl".into(),
            class: Complexity::Complex,
            models: vec![serde_json::from_value(offer("balanced", &[writer])).unwrap()],
        },
        Row {
            role: "review".into(),
            class: Complexity::Complex,
            models: vec![serde_json::from_value(offer("frontier", &[reviewer])).unwrap()],
        },
    ]);
}

fn add_complex_fallback(f: &mut Fixture, writer: &str, preferred: &str, fallback: &str) {
    add_complex_pair(f, writer, preferred);
    f.rules
        .mix
        .last_mut()
        .unwrap()
        .models
        .push(serde_json::from_value(offer("frontier", &[fallback])).unwrap());
}

fn pick_complex(f: &Fixture, issue: u64, role: &str) -> String {
    let worker = task(issue).worker(role);
    f.pool()
        .recommend(&worker, Complexity::Complex, Request::Bind, None)
        .unwrap()
        .binding
        .host
}

fn bind_complex(f: &mut Fixture, issue: u64, role: &str, host: &str, model: &str) {
    f.bound(issue, role, host, model);
    f.snapshot.tasks.get_mut(&task(issue)).unwrap().class = Some(Complexity::Complex);
}

#[test]
fn a_task_waiting_for_an_account_only_holds_work_needing_that_account() {
    for mode in ["spent", "stop", "hold"] {
        let mut f = five_accounts(2);
        add_complex_pair(&mut f, "d", "e");
        f.rules.mix.push(Row {
            role: "review-final".into(),
            class: Complexity::Complex,
            models: vec![serde_json::from_value(offer("final", &["e"])).unwrap()],
        });
        f.bound(1, "impl", "a", "balanced");
        match mode {
            "spent" => f.usage[1].limit_reached = Some("primary".into()),
            "stop" => {
                f.rules.usage_dispatch = serde_json::from_value(json!({"guards":{"b":{
                    "runtime":"codex","profile":"b","model":"final","account":"0123456789ab",
                    "max_age_s":1800,
                    "limits":[{"scope":"all","window":"week","stop_at_pct":85}]
                }}}))
                .unwrap();
                f.usage[1].buckets[0].used_pct = 90.;
            }
            "hold" => f
                .rules
                .dispatch_hold
                .holds
                .push(json!({"covers":{"kind":"account","account":"b"}})),
            _ => unreachable!(),
        }

        // Disjoint accounts (d, e) start even while task 1 waits for b.
        let disjoint = f
            .pool()
            .recommend(
                &task(2).worker("impl"),
                Complexity::Complex,
                Request::Bind,
                None,
            )
            .unwrap();
        assert_eq!(disjoint.binding.host, "d", "{mode}");

        // A task that needs b itself parks with its own reason, not task 1's.
        let overlapping = f
            .pool()
            .recommend(&task(3).worker("impl"), CLASS, Request::Bind, None)
            .unwrap_err();
        let want = if mode == "hold" {
            For::Hold
        } else {
            For::Allowance
        };
        assert_eq!(overlapping.word(), Some(want), "{mode}: {overlapping:?}");
        assert!(
            overlapping.why.contains("demo#3 review-final"),
            "{mode}: {overlapping:?}"
        );
        assert!(
            !overlapping.why.contains("demo#1"),
            "{mode}: {overlapping:?}"
        );
    }
}

#[test]
fn a_task_without_an_open_final_reviewer_does_not_reserve_either_account() {
    let mut f = five_accounts(1);
    f.rules.mix[2].models[0].accounts = vec!["b".into(), "d".into()];
    f.bound(1, "impl", "a", "balanced");
    f.bound(1, "review", "c", "frontier");
    for (idx, account) in [(1, "b"), (3, "d")] {
        spend(&mut f, idx, "final");
        wait_offer(&mut f, 1, "review-final", account, "final");
    }

    let waiting = f
        .pool()
        .recommend(&task(1).worker("review-final"), CLASS, Request::Bind, None)
        .unwrap_err();
    assert_eq!(waiting.word(), Some(For::Allowance), "{waiting:?}");
    assert!(
        waiting.why.starts_with("demo#1 review-final"),
        "{waiting:?}"
    );
    assert!(waiting.why.contains("account spent"), "{waiting:?}");

    // Both accounts still take other models. Task 2 can use them for its
    // implementor and reviewer while task 1 waits for the final model.
    add_complex_pair(&mut f, "b", "d");
    assert_eq!(pick_complex(&f, 2, "impl"), "b");

    // Once b reopens for the final model, task 1 can claim that slot.
    f.usage[1].exhaustion.clear();
    let held = f
        .pool()
        .recommend(
            &task(2).worker("impl"),
            Complexity::Complex,
            Request::Bind,
            None,
        )
        .unwrap_err();
    assert_eq!(held.word(), Some(For::Room), "{held:?}");
    assert!(
        held.why.contains("held for demo#1 review-final"),
        "{held:?}"
    );
}

fn spend(f: &mut Fixture, idx: usize, scope: &str) {
    let raw = json!([{"scope":scope,"resets_at":"20261215T000000Z"}]);
    f.usage[idx].exhaustion = serde_json::from_value(raw).unwrap();
}

fn wait_offer(f: &mut Fixture, issue: u64, role: &str, account: &str, model: &str) {
    f.snapshot
        .waiting_offers
        .entry(task(issue))
        .or_default()
        .entry(role.into())
        .or_default()
        .insert(Offered {
            account: account.into(),
            model: model.into(),
        });
}

#[test]
fn a_subsequent_review_pick_protects_the_older_tasks_claim_after_reset() {
    for reset_before_bind in [false, true] {
        let mut f = five_accounts(2);
        f.bound(1, "impl", "a", "balanced");
        f.bound(1, "review", "c", "frontier");
        spend(&mut f, 1, "final");
        wait_offer(&mut f, 1, "review-final", "b", "final");
        // Task 2 prefers b (usable for frontier) over e for its review.
        add_complex_fallback(&mut f, "d", "b", "e");
        assert_eq!(pick_complex(&f, 2, "impl"), "d", "{reset_before_bind}");
        bind_complex(&mut f, 2, "impl", "d", "balanced");

        // Cover both binding before reset and binding during the reset-to-bind
        // interval while task 1's final review is still unbound.
        if reset_before_bind {
            f.usage[1].exhaustion.clear();
        }
        let expected = if reset_before_bind { "e" } else { "b" };
        assert_eq!(
            pick_complex(&f, 2, "review"),
            expected,
            "{reset_before_bind}"
        );
    }
}

#[test]
fn a_subsequent_review_pick_preserves_a_joint_placement_through_reset() {
    let mut f = five_accounts(1);
    // Task 1 has both stages unbound: fixed review on b and flexible final on
    // b or d (one slot each), with only d spent for final.
    f.rules.mix[1].models[0].accounts = vec!["b".into()];
    f.rules.mix[2].models[0].accounts = vec!["b".into(), "d".into()];
    f.bound(1, "impl", "a", "balanced");
    spend(&mut f, 3, "final");
    wait_offer(&mut f, 1, "review-final", "b", "final");
    wait_offer(&mut f, 1, "review-final", "d", "final");

    // Task 2 starts on c and its review prefers d (on frontier) over free e.
    add_complex_fallback(&mut f, "c", "d", "e");
    assert_eq!(pick_complex(&f, 2, "impl"), "c");
    bind_complex(&mut f, 2, "impl", "c", "balanced");

    // d resets while both of task 1's review stages are still unbound. Task 2
    // must keep task 1's joint (b, d) placement intact and pick e.
    f.usage[3].exhaustion.clear();
    assert_eq!(pick_complex(&f, 2, "review"), "e");
    bind_complex(&mut f, 2, "review", "e", "frontier");

    let first = f.select(1, "review").unwrap();
    assert_eq!(first.host, "b");
    f.bound(1, "review", "b", "frontier");
    let final_review = f.select(1, "review-final").unwrap();
    assert_eq!(final_review.host, "d");
}

#[test]
fn an_unrelated_exhausted_model_does_not_divert_another_tasks_review() {
    let mut f = five_accounts(1);
    f.limit("e", 1);
    // Task 1 waits on b for review-final; its review is usable on e, while an
    // unrelated model on e is exhausted.
    f.rules.mix[1].models[0].accounts = vec!["e".into()];
    f.bound(1, "impl", "a", "balanced");
    spend(&mut f, 1, "final");
    spend(&mut f, 4, "final");
    wait_offer(&mut f, 1, "review-final", "b", "final");

    // Task 2 prefers e (usable for frontier) over c. Because task 1 never
    // waited for e, task 2 takes its preferred e.
    add_complex_fallback(&mut f, "d", "e", "c");
    bind_complex(&mut f, 2, "impl", "d", "balanced");
    assert_eq!(pick_complex(&f, 2, "review"), "e");
}

#[test]
fn a_task_whose_reviews_cannot_fit_together_reserves_no_slots() {
    for (flexible_final, scope) in [(false, "frontier"), (true, "final")] {
        let mut f = five_accounts(1);
        if flexible_final {
            f.rules.mix[1].models[0].accounts = vec!["b".into()];
            f.rules.mix[2].models[0].accounts = vec!["b".into(), "d".into()];
        } else {
            f.rules.mix[1].models[0].accounts = vec!["b".into(), "d".into()];
        }
        f.bound(1, "impl", "a", "balanced");
        spend(&mut f, 3, scope);
        add_complex_pair(&mut f, "b", "e");
        assert_eq!(pick_complex(&f, 2, "impl"), "b");
    }
}

#[test]
fn a_family_blocked_task_does_not_hold_another_stages_account() {
    let mut f = five_accounts(2);
    f.bound(1, "impl", "a", "balanced");
    // Task 1 also wrote with family "two", barring its entire `review` mix,
    // while `review-final` (family "three") still offers b (1 slot).
    f.wrote("two");
    let waiting = f
        .pool()
        .recommend(&task(1).worker("review"), CLASS, Request::Bind, None)
        .unwrap_err();
    assert_eq!(waiting.word(), Some(For::Family), "{waiting:?}");
    assert!(waiting.why.starts_with("demo#1 review"), "{waiting:?}");
    assert!(
        waiting.why.contains("family two wrote the change"),
        "{waiting:?}"
    );

    add_complex_pair(&mut f, "b", "e");
    let pick = f
        .pool()
        .recommend(
            &task(2).worker("impl"),
            Complexity::Complex,
            Request::Bind,
            None,
        )
        .unwrap();
    assert_eq!(pick.binding.host, "b");
}

#[test]
fn a_task_without_an_implementor_cannot_claim_an_account_for_a_future_review() {
    let mut f = five_accounts(1);
    f.bound(1, "review", "c", "frontier");
    f.snapshot.tasks.get_mut(&task(1)).unwrap().control = Some("ctl".into());
    assert!(f.snapshot.in_hand().contains(&task(1)));

    add_complex_pair(&mut f, "b", "e");
    assert_eq!(pick_complex(&f, 2, "impl"), "b");
}

#[test]
fn a_full_account_refusal_names_bound_and_pending_holders() {
    let mut f = five_accounts(2);
    f.limit("a", 1);
    f.bound(1, "impl", "a", "balanced");
    let bound_err = f.select(2, "impl").unwrap_err();
    assert!(
        bound_err.contains("account limit: 1 of 1 workers (held for demo#1 impl)"),
        "{bound_err}"
    );

    let mut f = five_accounts(2);
    f.limit("b", 2);
    f.rules
        .accounts
        .get_mut("a")
        .unwrap()
        .models
        .insert("balanced".into(), Limit { workers: 1 });
    f.snapshot.pending.insert(
        task(1).worker("impl"),
        Binding {
            effort: None,
            number: 1,
            host: "a".into(),
            account: Some("a".into()),
            model: Some("balanced".into()),
        },
    );
    f.snapshot.tasks.entry(task(1)).or_default().class = Some(CLASS);
    let pending_err = f.select(2, "impl").unwrap_err();
    assert!(
        pending_err.contains("model limit for balanced: 1 of 1 workers (held for demo#1 impl)"),
        "{pending_err}"
    );
}

include!("../../../ci/v3-unit.rs");
