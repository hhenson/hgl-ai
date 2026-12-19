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
    assert_eq!(
        f.select(1, "review").unwrap_err(),
        "would leave no order in which all tasks can land"
    );
    land(&mut f, 3, &[]);
    assert!(f.select(1, "review").is_err());
    land(&mut f, 2, &[("review", "c"), ("review-final", "b")]);
    land(&mut f, 1, &[("review", "b"), ("review-final", "a")]);
    assert!(f.snapshot.in_hand().is_empty());
}

#[test]
fn a_spent_reviewer_can_trade_its_final_slot_for_another_tasks_final() {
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
    handover(&mut f, "c");
    land(&mut f, 2, &[("review-final", "b")]);
    land(&mut f, 1, &[("review-final", "a")]);
}

// Independent oracle: charge existing workers up front. Each task needs
// all remaining stages together, then releases all its workers on landing.
fn landing_order(
    mut free: [usize; 4],
    held: [Vec<usize>; 3],
    stages: [&[usize]; 3],
) -> Option<[usize; 3]> {
    for &account in held.iter().flatten() {
        free[account] = free[account].checked_sub(1)?;
    }
    [
        [0, 1, 2],
        [0, 2, 1],
        [1, 0, 2],
        [1, 2, 0],
        [2, 0, 1],
        [2, 1, 0],
    ]
    .into_iter()
    .find(|order| {
        let mut free = free;
        for &n in order {
            let mut room = free;
            for &account in stages[n] {
                if room[account] == 0 {
                    return false;
                }
                room[account] -= 1;
            }
            for &account in &held[n] {
                free[account] += 1;
            }
        }
        true
    })
}

fn can_finish(
    target: usize,
    free_a: usize,
    mut stages: [&[usize]; 3],
    bound: Option<usize>,
) -> bool {
    let mut held = [vec![0, target], vec![0], vec![0]];
    if let Some(task) = bound {
        held[task].push(stages[task][0]);
        stages[task] = &stages[task][1..];
    }
    landing_order([3 + free_a, 1, 1, 1], held, stages).is_some()
}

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
fn check_failover(f: &Fixture, targets: &[(usize, bool)], context: std::fmt::Arguments<'_>) {
    let pick = move_reviewer(f).map(|binding| binding.host);
    if targets.iter().any(|&(_, safe)| safe) {
        assert!(
            targets
                .iter()
                .any(|&(i, safe)| safe && pick.as_deref() == Ok(HOSTS[i])),
            "{context}, targets={targets:?}, pick={pick:?}"
        );
    }
}

#[test]
fn failover_keeps_a_landing_order_whenever_one_exists() {
    each_cut(|f, free, stages| {
        check_failover(
            &f,
            &[2, 3].map(|i| (i, can_finish(i, free, stages, None))),
            format_args!("stages={stages:?}, free={free}"),
        );
    });
}

#[test]
fn review_11257_only_waiting_preserves_the_order_after_the_cut() {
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

    // Accounts a..d are 0..3. Only task 3 can release b for task 2.
    let order = |c, reviewer| {
        landing_order(
            [2, 2, c, 1],
            [vec![0, reviewer], vec![0], vec![1, 1]],
            [&[0], &[2, 1], &[]],
        )
    };
    assert_eq!(order(1, 3), Some([2, 1, 0]));
    assert_eq!(order(1, 2), None);
    // d is spent. Waiting is outside C2's candidate set (#2567).
    // With one extra slot on c the same fixture exercises C2 positively.
    for c in [1, 2] {
        for (host, limit) in HOSTS.into_iter().zip([2, 2, c, 1]) {
            f.limit(host, limit);
        }
        let safe = order(c, 2).is_some();
        assert_eq!(safe, c == 2);
        check_failover(&f, &[(2, safe)], format_args!("review 11257, c={c}"));
    }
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
            let before = can_finish(target, free, stages, None);
            for (n, class) in [(1, Complexity::Complex), (2, Complexity::Simple)] {
                let w = task(n as u64 + 1).worker("review");
                let answer = f.pool().recommend(&w, class, Request::Bind, None);
                if before && !can_finish(target, free, stages, Some(n)) {
                    assert!(
                        answer.is_err(),
                        "stages={stages:?}, free={free}, host={host}, worker={w:?}, answer={answer:?}"
                    );
                }
            }
        }
    });
}
