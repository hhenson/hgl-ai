use super::*;

fn add_reviews(f: &mut Fixture, n: u64, class: Complexity, stages: [(&str, &str); 2]) {
    f.bound(n, "impl", "a", "balanced");
    f.snapshot.tasks.get_mut(&task(n)).unwrap().class = Some(class);
    for (role, (model, account)) in ["review", "review-final"].into_iter().zip(stages) {
        f.rules.mix.push(Row {
            role: role.into(),
            class,
            models: vec![serde_json::from_value(offer(model, &[account])).unwrap()],
        });
    }
}

fn cut(f: &mut Fixture, a: usize) {
    f.limit("a", a);
    f.limit("b", 1);
    f.limit("c", 1);
    if f.rules.accounts.contains_key("d") {
        f.limit("d", 1);
    }
    f.usage[1].exhaustion = serde_json::from_value(json!([
        {"scope":"frontier","resets_at":"20261215T000000Z"}
    ]))
    .unwrap();
}

fn four_accounts() -> Fixture {
    let mut f = fixtures();
    f.rules.tasks_in_hand = Some(3);
    f.rules.accounts.insert(
        "d".into(),
        serde_json::from_value(json!({
            "host":"d","user":"user","runtime":"codex","workers":1
        }))
        .unwrap(),
    );
    f.usage.push(record("d", "d", 50., NOW, NOW));
    f
}

fn three_tasks(a_final: &str, b: [&str; 2], c: [&str; 2]) -> Fixture {
    let mut f = four_accounts();
    // Before the cut, every review fits alongside the three authors.
    let demand = ["a", "a", "a", "b", a_final, b[0], b[1], c[0], c[1]];
    for (login, limit) in [("a", 5), ("b", 2), ("c", 1), ("d", 1)] {
        f.limit(
            login,
            demand.iter().filter(|&&s| s == login).count().max(limit),
        );
    }
    f.rules.mix[1].models[0].accounts.push("d".into());
    f.rules.mix[2].models[0].accounts = vec![a_final.into()];
    f.bound(1, "impl", "a", "balanced");
    add_reviews(
        &mut f,
        2,
        Complexity::Complex,
        [("final", b[0]), ("frontier", b[1])],
    );
    add_reviews(
        &mut f,
        3,
        Complexity::Simple,
        [("final", c[0]), ("frontier", c[1])],
    );
    assert_eq!(f.select(1, "review").unwrap().host, "b");
    f.bound(1, "review", "b", "frontier");
    f
}

fn move_reviewer(f: &Fixture) -> Result<Binding, String> {
    f.pool()
        .recommend(&task(1).worker("review"), CLASS, Request::Failover, None)
        .map(|pick| pick.binding)
        .map_err(|refusal| refusal.why)
}

fn handover(f: &mut Fixture, host: &str) {
    let w = task(1).worker("review");
    let next = move_reviewer(f).unwrap();
    assert_eq!(next.host, host);
    let first = &f.snapshot.workers[&w].current;
    f.snapshot
        .seat(json!({"seat":w.parts(),"bindings":[first,next]}))
        .unwrap();
}

fn land(f: &mut Fixture, n: u64, stages: &[(&str, &str)]) {
    for &(role, host) in stages {
        let w = task(n).worker(role);
        let class = f.snapshot.tasks[&task(n)].class.unwrap();
        let pick = f.pool().recommend(&w, class, Request::Bind, None).unwrap();
        assert_eq!(pick.binding.host, host);
        f.snapshot
            .seat(json!({"seat":w.parts(),"bindings":[pick.binding]}))
            .unwrap();
    }
    f.snapshot.tasks.get_mut(&task(n)).unwrap().ended = true;
}

#[test]
fn a_complete_review_pair_beats_two_unrelated_stages() {
    let mut f = three_tasks("a", ["b", "c"], ["a", "d"]);
    cut(&mut f, 3);
    handover(&mut f, "d");
    land(&mut f, 2, &[("review", "b"), ("review-final", "c")]);
    land(&mut f, 1, &[("review-final", "a")]);
    land(&mut f, 3, &[("review", "a"), ("review-final", "d")]);
}

#[test]
fn first_bind_preserves_the_landing_order_after_a_handover() {
    let mut f = fixtures();
    f.rules.tasks_in_hand = Some(3);
    for login in ["a", "b", "c"] {
        f.limit(login, 3);
    }
    // A needs b then a, B needs c then b, C needs only b or c.
    f.rules.mix[1].models = vec![serde_json::from_value(offer("final", &["b"])).unwrap()];
    f.rules.mix[2].models[0].accounts = vec!["a".into()];
    f.bound(1, "impl", "a", "balanced");
    add_reviews(
        &mut f,
        2,
        Complexity::Complex,
        [("frontier", "c"), ("final", "b")],
    );
    f.bound(3, "impl", "c", "balanced");
    f.snapshot.tasks.get_mut(&task(3)).unwrap().class = Some(Complexity::Simple);
    f.rules.mix.push(Row {
        role: "review".into(),
        class: Complexity::Simple,
        models: ["b", "c"]
            .map(|login| serde_json::from_value(offer("frontier", &[login])).unwrap())
            .into(),
    });
    let reviewer = task(3).worker("review");
    let pick = |f: &Fixture, request| {
        f.pool()
            .recommend(&reviewer, Complexity::Simple, request, None)
            .unwrap()
            .binding
    };
    let first = pick(&f, Request::Bind);
    assert_eq!(first.host, "b");
    f.snapshot
        .seat(json!({"seat":reviewer.parts(),"bindings":[first]}))
        .unwrap();
    cut(&mut f, 2);
    f.limit("c", 2);
    let next = pick(&f, Request::Failover);
    assert_eq!(next.host, "c");
    f.snapshot
        .seat(json!({"seat":reviewer.parts(),"bindings":[first,next]}))
        .unwrap();

    // C will release only c. Binding A now would strand B without b.
    let why = f.select(1, "review").unwrap_err();
    assert!(
        why.contains("no landing order") && why.contains("1 of 3"),
        "{why}"
    );
    land(&mut f, 3, &[]);
    assert!(f.select(1, "review").is_err());
    land(&mut f, 2, &[("review", "c"), ("review-final", "b")]);
    land(&mut f, 1, &[("review", "b"), ("review-final", "a")]);
    assert!(f.snapshot.in_hand().is_empty());
}

fn two_finals() -> Fixture {
    let mut f = fixtures();
    f.limit("a", 4);
    f.limit("c", 1);
    f.rules.mix[2].models[0].accounts = vec!["a".into(), "c".into()];
    f.bound(1, "impl", "a", "balanced");
    f.bound(1, "review", "b", "frontier");
    f.bound(2, "review", "a", "frontier");
    add_reviews(
        &mut f,
        2,
        Complexity::Complex,
        [("frontier", "a"), ("final", "b")],
    );
    cut(&mut f, 3);
    f
}

#[test]
fn a_spent_reviewer_can_trade_its_final_slot_for_another_tasks_final() {
    let mut f = two_finals();
    handover(&mut f, "c");
    land(&mut f, 2, &[("review-final", "b")]);
    land(&mut f, 1, &[("review-final", "a")]);
}

#[path = "oracle.rs"]
mod oracle;
use oracle::Case;

const CLASSES: [Complexity; 3] = [CLASS, Complexity::Complex, Complexity::Simple];
const HOSTS: [&str; 4] = ["a", "b", "c", "d"];

fn each_cut(mut check: impl FnMut(Fixture, usize, [&[usize]; 3])) {
    // Only frontier on b is spent. B and C use frontier for their finals.
    let pairs: Vec<_> = (0..4).flat_map(|i| [0, 2, 3].map(|j| [i, j])).collect();
    for (a, host) in HOSTS.into_iter().enumerate() {
        for &b in &pairs {
            for &c in &pairs {
                for free in [0, 1] {
                    let mut f = three_tasks(host, b.map(|i| HOSTS[i]), c.map(|i| HOSTS[i]));
                    cut(&mut f, 3 + free);
                    check(f, free, [&[a], &b, &c]);
                }
            }
        }
    }
}

#[track_caller]
fn check(
    f: &Fixture,
    case: &Case,
    n: usize,
    role: &str,
    request: Request,
    expected: Option<usize>,
) -> bool {
    let worker = task(n as u64 + 1).worker(role);
    let answer = f.pool().recommend(&worker, CLASSES[n], request, None);
    assert_eq!(
        answer.as_ref().ok().map(|pick| pick.binding.host.as_str()),
        expected.map(|i| HOSTS[i]),
        "{case:?}, {worker:?} {request:?}: {answer:?}"
    );
    answer.is_ok()
}

fn due_reviews(f: &Fixture, case: &Case) {
    let mut progress = false;
    for (n, stages) in case.stages.iter().enumerate() {
        let role = match stages.len() {
            2 => "review",
            1 => "review-final",
            // With both stages bound, landing itself is already possible.
            _ => {
                progress = true;
                continue;
            }
        };
        let expected = case.choice(n, None, true, &stages[..1]);
        progress |= check(f, case, n, role, Request::Bind, expected);
    }
    assert!(case.longest().0 != 3 || progress, "stalled: {case:?}");
}

fn check_cut(f: &Fixture, free: usize, stages: [&[usize]; 3], current: usize) {
    let case = Case {
        limits: [3 + free, 1, 1, 1],
        held: [vec![0, current], vec![0], vec![0]],
        stages: stages.map(Vec::from),
    };
    due_reviews(f, &case);
    // frontier on b is spent. After either handover, the current
    // host is familiar and preferred on Rebind.
    let targets = if current == 3 { [3, 2] } else { [2, 3] };
    for request in [Request::Failover, Request::Rebind] {
        let offers = if request == Request::Failover && current != 1 {
            &targets[1..]
        } else {
            &targets[..]
        };
        let expected = case.choice(0, Some(current), false, offers);
        check(f, &case, 0, "review", request, expected);
    }
}

#[test]
fn failover_keeps_a_landing_order_whenever_one_exists() {
    let mut count = 0;
    each_cut(|f, free, stages| {
        check_cut(&f, free, stages, 1);
        count += 1;
    });
    assert_eq!(count, 1152);
}

#[test]
fn first_review_never_takes_the_last_landing_order() {
    each_cut(|mut f, free, stages| {
        let reviewer = task(1).worker("review");
        let first = f.snapshot.workers[&reviewer].current.clone().unwrap();
        for target in [2, 3] {
            let host = HOSTS[target];
            f.snapshot
                .seat(json!({"seat":reviewer.parts(),"bindings":[first,
                {"number":2,"host":host,"account":host,"model":"frontier"}]}))
                .unwrap();
            check_cut(&f, free, stages, target);
        }
    });
}

fn review_11257() -> Fixture {
    let mut f = four_accounts();
    f.rules.mix[1].models[0].accounts = vec!["d".into(), "c".into()];
    f.rules.mix[2].models[0].accounts = vec!["a".into()];
    f.bound(1, "impl", "a", "balanced");
    f.bound(1, "review", "d", "frontier");
    add_reviews(
        &mut f,
        2,
        Complexity::Complex,
        [("frontier", "c"), ("final", "b")],
    );
    f.bound(3, "impl", "b", "balanced");
    f.bound(3, "review", "b", "frontier");
    f.snapshot.tasks.get_mut(&task(3)).unwrap().class = Some(Complexity::Simple);
    f.rules.mix.push(Row {
        role: "review".into(),
        class: Complexity::Simple,
        models: vec![serde_json::from_value(offer("frontier", &["b"])).unwrap()],
    });
    f.usage[3].exhaustion = serde_json::from_value(json!([
        {"scope":"frontier","resets_at":"20261215T000000Z"}
    ]))
    .unwrap();

    for (host, limit) in HOSTS.into_iter().zip([2, 2, 1, 1]) {
        f.limit(host, limit);
    }
    f
}

fn unbind_first(f: &mut Fixture) {
    f.snapshot.workers.remove(&task(1).worker("review"));
    f.rules.mix[1].models[0]
        .accounts
        .retain(|login| login != "d");
}

#[test]
fn review_11257_only_waiting_preserves_the_order_after_the_cut() {
    let mut f = review_11257();
    for c in [1, 2] {
        f.limit("c", c);
        let case = Case {
            limits: [2, 2, c, 1],
            held: [vec![0, 3], vec![0], vec![1, 1]],
            stages: [vec![0], vec![2, 1], vec![]],
        };
        assert_eq!(case.longest(), (3, [2, 1, 0]));
        let expected = case.choice(0, Some(3), false, &[2]);
        assert_eq!(expected, (c == 2).then_some(2));
        check(&f, &case, 0, "review", Request::Failover, expected);
        check(&f, &case, 0, "review", Request::Rebind, expected);
    }
    f.limit("c", 1);
    unbind_first(&mut f);
    assert!(
        f.select(1, "review")
            .unwrap_err()
            .contains("no landing order")
    );
    land(&mut f, 3, &[]);
    land(&mut f, 2, &[("review", "c"), ("review-final", "b")]);
    land(&mut f, 1, &[("review", "c"), ("review-final", "a")]);
}

#[test]
fn review_11257_prefer_three_landings_to_one_when_four_is_impossible() {
    let mut f = review_11257();
    f.rules.tasks_in_hand = Some(4);
    for login in ["e", "f"] {
        f.rules.accounts.insert(
            login.into(),
            serde_json::from_value(json!({
                "host":login, "user":"user", "runtime":"codex", "workers":1
            }))
            .unwrap(),
        );
        f.usage.push(record(login, login, 50., NOW, NOW));
    }
    f.rules.mix[1].models[0].accounts.push("e".into());
    // Task 4 needs another place on f, held by its own author.
    add_reviews(
        &mut f,
        4,
        Complexity::Any,
        [("frontier", "f"), ("final", "e")],
    );
    f.bound(4, "impl", "f", "balanced");
    f.snapshot.tasks.get_mut(&task(4)).unwrap().class = Some(Complexity::Any);
    assert_eq!(move_reviewer(&f).unwrap().host, "e");
    f.rules.mix[1].models[0]
        .accounts
        .retain(|login| login != "e");
    let why = move_reviewer(&f).unwrap_err();
    assert!(
        why.contains("no landing order") && why.contains("1 of 4") && why.contains("account limit"),
        "{why}"
    );
    f.rules.mix[1].models[0].accounts.push("e".into());
    unbind_first(&mut f);
    assert_eq!(f.select(1, "review").unwrap().host, "e");
    f.bound(1, "review", "e", "frontier");
    land(&mut f, 3, &[]);
    land(&mut f, 2, &[("review", "c"), ("review-final", "b")]);
    land(&mut f, 1, &[("review-final", "a")]);
    assert!(f.snapshot.in_hand().contains(&task(4)));
}

#[test]
fn review_11237_rebind_on_class_change_leaves_b_able_to_land_first() {
    let mut three = three_tasks("a", ["b", "c"], ["a", "d"]);
    cut(&mut three, 3);
    for (mut f, target) in [(three, "d"), (two_finals(), "c")] {
        // The new class offers c (and d in the three-task case), never b.
        f.usage[1].exhaustion.clear();
        for row in &mut f.rules.mix[1..=2] {
            row.class = Complexity::Any;
        }
        f.rules.mix[1].models[0].accounts.retain(|a| a != "b");
        let reviewer = task(1).worker("review");
        let next = f
            .pool()
            .recommend(&reviewer, Complexity::Any, Request::Rebind, None)
            .unwrap()
            .binding;
        assert_eq!(next.host, target);
        let first = &f.snapshot.workers[&reviewer].current;
        f.snapshot
            .seat(json!({"seat":reviewer.parts(),"bindings":[first,next]}))
            .unwrap();
        f.snapshot.tasks.get_mut(&task(1)).unwrap().class = Some(Complexity::Any);
        if target == "d" {
            land(&mut f, 2, &[("review", "b"), ("review-final", "c")]);
            land(&mut f, 1, &[("review-final", "a")]);
            land(&mut f, 3, &[("review", "a"), ("review-final", "d")]);
        } else {
            land(&mut f, 2, &[("review-final", "b")]);
            land(&mut f, 1, &[("review-final", "a")]);
        }
    }
}

// Each worker with a choice has a separate offer per account, all of
// one model. This makes the tie order explicit, even on a handover.
const ORDER: [usize; 4] = [2, 3, 1, 0];
const ROLES: [&str; 5] = ["impl", "review", "review-final", "debug", "test"];

fn offer_roles(f: &mut Fixture, class: Complexity, role: usize, accounts: &[usize]) {
    let model = ["balanced", "frontier", "final", "frontier", "frontier"][role];
    f.rules.mix.push(Row {
        class,
        role: ROLES[role].into(),
        models: accounts
            .iter()
            .map(|&i| Offer {
                model: model.into(),
                accounts: vec![HOSTS[i].into()],
                effort: None,
            })
            .collect(),
    });
}

fn check_workers(authors: [usize; 3], unbound: [usize; 3], spare: usize) {
    let mut f = four_accounts();
    f.rules.mix.clear();
    let mut case = Case {
        limits: [0; 4],
        held: authors.map(|a| vec![a]),
        stages: [vec![2, 0], vec![1, 2], vec![0, 3]],
    };
    for (n, class) in CLASSES.into_iter().enumerate() {
        let issue = n as u64 + 1;
        let stages = &mut case.stages[n];
        case.held[n].extend(stages.drain(..2 - unbound[n]));
        for (role, &old) in case.held[n].iter().enumerate() {
            f.bound(
                issue,
                ROLES[role],
                HOSTS[old],
                ["balanced", "frontier", "final"][role],
            );
            offer_roles(&mut f, class, role, &ORDER);
        }
        for (i, account) in stages.iter().enumerate() {
            offer_roles(
                &mut f,
                class,
                i + 3 - unbound[n],
                std::slice::from_ref(account),
            );
        }
        for role in [3, 4] {
            offer_roles(&mut f, class, role, &ORDER);
        }
        // The split-author family also has an open debug and test ask.
        if authors[2] != 0 && n < 2 {
            let role = ROLES[n + 3];
            f.bound(issue, role, "d", "frontier");
            case.held[n].push(3);
            f.snapshot
                .tasks
                .get_mut(&task(issue))
                .unwrap()
                .asks
                .insert(role.into(), ["ask".into()].into());
        }
        f.snapshot.tasks.get_mut(&task(issue)).unwrap().class = Some(class);
    }
    for (i, occupied) in case.occupied().into_iter().enumerate() {
        case.limits[i] = occupied + ((spare >> i) & 1);
        f.limit(HOSTS[i], case.limits[i]);
    }

    due_reviews(&f, &case);
    for (n, held) in case.held.iter().enumerate() {
        let bound = 3 - unbound[n];
        for (role, &old) in held[..bound].iter().enumerate() {
            let other = ORDER.into_iter().filter(|&i| i != old).collect::<Vec<_>>();
            for (request, offers) in [
                (Request::Failover, other.as_slice()),
                (Request::Rebind, &ORDER[..]),
            ] {
                let expected = case.choice(n, Some(old), false, offers);
                check(&f, &case, n, ROLES[role], request, expected);
            }
        }
        for role in ["debug", "test"] {
            if held.len() > bound && role == ROLES[3 + n] {
                let expected = case.choice(n, Some(3), false, &[2, 1, 0]);
                check(&f, &case, n, role, Request::Failover, expected);
            } else {
                let expected = case.choice(n, None, false, &ORDER);
                check(&f, &case, n, role, Request::Bind, expected);
            }
        }
    }
}

#[test]
fn every_due_worker_preserves_the_best_landing_count_and_offer_order() {
    // 2 author layouts × every 0/1/2 unbound stage count per task ×
    // every combination of zero or one spare place per account.
    for authors in [[0, 0, 0], [0, 1, 2]] {
        for pattern in 0..27 {
            let unbound = [pattern % 3, pattern / 3 % 3, pattern / 9];
            for spare in 0..16 {
                check_workers(authors, unbound, spare);
            }
        }
    }
}

#[test]
fn idle_helpers_hold_no_room_until_a_repeat_ask_or_host_change() {
    for role in ["debug", "test"] {
        let mut f = four_accounts();
        f.bound(1, "impl", "a", "balanced");
        f.bound(1, role, "c", "frontier");
        f.limit("b", 1);
        f.limit("c", 1);
        let row = f.rules.mix.iter_mut().find(|r| r.role == role).unwrap();
        row.models[0].accounts.extend(["c".into(), "d".into()]);
        let worker = task(1).worker(role);
        let ask = |f: &Fixture, host| {
            f.pool()
                .recommend(&worker, CLASS, Request::Rebind, Some(host))
        };
        // Both b and c are needed. Reusing c would take the only order,
        // just as a build that requires b would.
        assert!(f.select(1, role).unwrap_err().contains("no landing order"));
        let why = ask(&f, "b").unwrap_err().why;
        assert!(why.contains("no landing order"), "{why}");
        assert_eq!(ask(&f, "d").unwrap().binding.host, "d");
        assert_eq!(f.select(1, "review").unwrap().host, "c");
    }
}

#[test]
fn a_replacement_author_can_share_the_last_final_slot_in_turn() {
    let mut f = four_accounts();
    f.limit("b", 1);
    f.limit("c", 2);
    for n in [1, 2] {
        f.bound(n, "impl", "a", "balanced");
        f.bound(n, "review", "c", "frontier");
    }
    // Neither author may take b. Moving to d leaves each final room
    // in turn, though admission would require both to fit at once.
    f.rules.mix[0].models = ["b", "d"]
        .map(|login| serde_json::from_value(offer("balanced", &[login])).unwrap())
        .into();
    for request in [Request::Failover, Request::Rebind] {
        let answer = f
            .pool()
            .recommend(&task(1).worker("impl"), CLASS, request, None)
            .unwrap();
        assert_eq!(answer.binding.host, "d");
    }
}

#[test]
fn a_runnable_final_does_not_break_an_equal_landing_count_tie() {
    let mut f = fixtures();
    f.limit("a", 3);
    f.limit("b", 1);
    f.rules.mix[1].models = ["b", "c"]
        .map(|login| serde_json::from_value(offer("frontier", &[login])).unwrap())
        .into();
    f.rules.mix[2].models[0].accounts = vec!["a".into()];
    f.bound(1, "impl", "a", "balanced");
    f.bound(2, "review", "c", "frontier");
    add_reviews(
        &mut f,
        2,
        Complexity::Complex,
        [("frontier", "c"), ("final", "b")],
    );
    // c would let task 2 bind its final immediately. Both choices let
    // both tasks land, so the first offer b wins.
    land(&mut f, 1, &[("review", "b"), ("review-final", "a")]);
    land(&mut f, 2, &[("review-final", "b")]);
}
