//! What a refused task waits for, as a word (#3886).
use super::*;

/// The implementor's refusal.
pub(super) fn refused(f: &Fixture) -> Refusal {
    f.pool()
        .recommend(&task(1).worker("impl"), CLASS, Request::Bind, None)
        .unwrap_err()
}

#[track_caller]
fn says(f: &Fixture, word: For) {
    let refusal = refused(f);
    assert_eq!(refusal.word(), Some(word), "{refusal:?}");
}

/// The implementor alone, on these accounts. No review is due.
pub(super) fn alone(accounts: &[&str]) -> Fixture {
    let mut f = fixtures();
    f.rules.mix =
        vec![serde_json::from_value(row("impl", json!([offer("balanced", accounts)]))).unwrap()];
    f
}

/// The implementor on `a`. The first review can go to `b` or `c`, and the
/// last to `b` alone.
fn reviewed() -> Fixture {
    let mut f = fixtures();
    f.rules.mix[0].models.truncate(1);
    f
}

impl Fixture {
    /// Another task's worker has the one place of the account.
    pub(super) fn full(&mut self, login: &str) {
        let issue = 90 + u64::from(login.as_bytes()[0]);
        self.bound(issue, "review", login, "balanced");
        self.limit(login, 1);
    }
    /// A control seat has it, which no end of a task frees.
    pub(super) fn seated(&mut self, login: &str) {
        self.rules.seat.push(Control {
            name: format!("ctl-{login}"),
            account: Some(login.into()),
            model: Some("balanced".into()),
            ..Default::default()
        });
        self.limit(login, 1);
    }
    pub(super) fn model_limit(&mut self, login: &str, workers: usize) {
        let account = self.rules.accounts.get_mut(login).unwrap();
        account.models.insert("balanced".into(), Limit { workers });
    }
    pub(super) fn hold(&mut self, covers: Value) {
        self.rules
            .dispatch_hold
            .holds
            .push(json!({"covers":covers}));
    }
    pub(super) fn hold_account(&mut self, login: &str) {
        self.hold(json!({"kind":"account","account":login}));
    }
    pub(super) fn spend(&mut self, login: &str) {
        let own = |r: &&mut UsageRecord| r.login.as_deref() == Some(login);
        self.usage.iter_mut().find(own).unwrap().limit_reached = Some("primary".into());
    }
}

#[test]
fn each_refusal_of_an_account_has_its_word() {
    type Edit = fn(&mut Fixture);
    let cases: [(&str, Edit, Cause, For); 14] = [
        ("account limit", |f| f.full("a"), Cause::Full, For::Room),
        (
            "model limit",
            |f| {
                f.full("a");
                f.limit("a", 2);
                f.model_limit("a", 1);
            },
            Cause::Full,
            For::Room,
        ),
        // No place will ever come free there.
        ("account limit", |f| f.limit("a", 0), Cause::Off, For::Owner),
        (
            "model limit",
            |f| f.model_limit("a", 0),
            Cause::Off,
            For::Owner,
        ),
        (
            "dispatch hold",
            |f| f.hold_account("a"),
            Cause::Hold,
            For::Hold,
        ),
        (
            "account spent",
            |f| f.spend("a"),
            Cause::Spent,
            For::Allowance,
        ),
        (
            "rotation limit",
            |f| {
                f.rotation();
                f.usage[0].buckets[0].used_pct = 90.;
            },
            Cause::Stop,
            For::Allowance,
        ),
        (
            "account reserved",
            |f| {
                f.rules.usage_dispatch = serde_json::from_value(json!({"guards":{},
                    "reservations":[{"runtime":"codex","account":"0123456789ab","since":NOW}]}))
                .unwrap();
            },
            Cause::Reserved,
            For::Allowance,
        ),
        (
            "no collected usage",
            |f| f.usage.clear(),
            Cause::Unread,
            For::Allowance,
        ),
        (
            "stale",
            |f| f.usage[0].collected_at = "20261214T190000Z".into(),
            Cause::Unread,
            For::Allowance,
        ),
        (
            "unknown account",
            |f| drop(f.rules.accounts.remove("a")),
            Cause::Wrong,
            For::Owner,
        ),
        ("no mix", |f| f.rules.mix.clear(), Cause::Wrong, For::Owner),
        (
            "unknown family",
            |f| {
                f.rules = reviewed().rules;
                f.rules.models.remove("balanced");
            },
            Cause::Wrong,
            For::Owner,
        ),
        // Two causes on one account: both must end.
        (
            "account spent and account limit: 1 of 1 workers",
            |f| {
                f.full("a");
                f.spend("a");
            },
            Cause::Spent,
            For::Allowance,
        ),
    ];
    for (text, edit, cause, word) in cases {
        let mut f = alone(&["a"]);
        assert!(f.select(1, "impl").is_ok());
        edit(&mut f);
        let refusal = refused(&f);
        assert!(refusal.why.contains(text), "{text}: {refusal:?}");
        assert_eq!(refusal.cause, Some(cause), "{refusal:?}");
        assert_eq!(refusal.word(), Some(word), "{refusal:?}");
    }
}

#[test]
fn of_two_accounts_the_one_that_comes_back_first_counts() {
    type Edit = fn(&mut Fixture, &str);
    let full: Edit = |f, login| f.full(login);
    let off: Edit = |f, login| f.limit(login, 0);
    let spent: Edit = |f, login| f.spend(login);
    let held: Edit = |f, login| f.hold_account(login);
    let unknown: Edit = |f, login| drop(f.rules.accounts.remove(login));
    for (one, other, word) in [
        (full, spent, For::Room),
        (full, held, For::Room),
        (full, unknown, For::Room),
        (spent, held, For::Allowance),
        (held, off, For::Hold),
        (off, unknown, For::Owner),
    ] {
        for (a, b) in [(one, other), (other, one)] {
            let mut f = alone(&["a", "b"]);
            a(&mut f, "a");
            b(&mut f, "b");
            says(&f, word);
        }
    }
}

#[test]
fn a_full_count_is_a_wait_for_room_and_never_hides_what_is_wrong() {
    let mut f = alone(&["a"]);
    f.rules.fleet.open_prs.insert("demo".into(), 1);
    f.snapshot.pulls.insert("demo".into(), [100].into());
    says(&f, For::Room);

    let mut f = alone(&["a"]);
    f.bound(2, "impl", "b", "balanced");
    f.rules.tasks_in_hand = Some(1);
    assert_eq!(refused(&f).why, "tasks in hand: 1 of 1 (demo#2)");
    says(&f, For::Room);
    f.rules.mix.clear();
    let refusal = refused(&f);
    assert!(refusal.why.contains("tasks in hand"), "{refusal:?}");
    assert!(refusal.why.contains("no mix"), "{refusal:?}");
    says(&f, For::Owner);

    for (limit, word) in [(None, For::Owner), (Some(0), For::Pause)] {
        let mut f = alone(&["a"]);
        f.rules.tasks_in_hand = limit;
        says(&f, word);
    }
}

#[test]
fn a_review_without_a_place_has_the_word_of_its_own_cause() {
    type Edit = fn(&mut Fixture);
    let cases: [(Edit, For); 5] = [
        (|f| f.full("b"), For::Room),
        (|f| f.spend("b"), For::Allowance),
        (|f| f.hold_account("b"), For::Hold),
        (|f| f.limit("b", 0), For::Owner),
        // The first review waits for a place, and the last for an allowance.
        (
            |f| {
                f.full("c");
                f.rules.mix[1].models[0].accounts = vec!["c".into()];
                f.spend("b");
            },
            For::Allowance,
        ),
    ];
    for (edit, word) in cases {
        let mut f = reviewed();
        assert!(f.select(1, "impl").is_ok());
        edit(&mut f);
        let refusal = refused(&f);
        assert!(refusal.why.contains("independent family"), "{refusal:?}");
        assert_eq!(refusal.word(), Some(word), "{refusal:?}");
    }
}

#[test]
fn a_family_is_the_cause_only_where_no_other_one_has_an_account() {
    let mut f = reviewed();
    for model in f.rules.models.values_mut() {
        model.family = "one".into();
    }
    says(&f, For::Family);

    // The reviewer's own pick, once the change is written.
    let review = |f: &Fixture| {
        f.pool()
            .recommend(&task(1).worker("review"), CLASS, Request::Bind, None)
            .unwrap_err()
    };
    f.wrote("one");
    assert_eq!(review(&f).word(), Some(For::Family));
    // One account of another family, which is full.
    f.rules.models.get_mut("final").unwrap().family = "three".into();
    f.rules.mix[1]
        .models
        .push(serde_json::from_value(offer("final", &["c"])).unwrap());
    f.full("c");
    assert_eq!(review(&f).word(), Some(For::Room));
    // It is there, so `b` of the writer's family is no cause beside it.
    f.limit("c", 0);
    assert_eq!(review(&f).word(), Some(For::Owner));
    f.rules.accounts.remove("c");
    assert_eq!(review(&f).word(), Some(For::Family));
}

#[test]
fn a_barred_account_does_not_hide_the_limit_of_an_independent_one() {
    let mut f = reviewed();
    f.rules.mix[1]
        .models
        .push(serde_json::from_value(offer("balanced", &["a"])).unwrap());
    assert!(f.select(1, "impl").is_ok());
    f.limit("b", 0);
    f.limit("c", 0);
    f.rules.mix[2].models[0].accounts = vec!["d".into()];
    f.rules.accounts.insert(
        "d".into(),
        serde_json::from_value(json!({"host":"d","user":"user","runtime":"codex"})).unwrap(),
    );
    f.usage.push(record("d", "d", 50., NOW, NOW));
    says(&f, For::Owner);
    f.limit("c", 2);
    assert!(f.select(1, "impl").is_ok());
}

#[test]
fn a_limit_that_no_end_of_a_task_can_free_is_the_owners() {
    let mut f = alone(&["a"]);
    f.seated("a");
    says(&f, For::Owner);
    f.limit("a", 2);
    f.model_limit("a", 1);
    says(&f, For::Owner);

    // Both reviews have only `b`, which has one place.
    let mut f = reviewed();
    f.rules.mix[1].models[0].accounts = vec!["b".into()];
    f.limit("b", 1);
    says(&f, For::Owner);
    // With two it is enough, and another task's worker there is a wait.
    f.limit("b", 2);
    assert!(f.select(1, "impl").is_ok());
    f.bound(9, "review", "b", "frontier");
    says(&f, For::Room);
}

/// The task holds that place until it ends itself.
#[test]
fn a_place_that_the_tasks_own_reviewer_holds_is_the_owners() {
    for (issue, word) in [(1, For::Owner), (9, For::Room)] {
        let mut f = reviewed();
        f.limit("b", 1);
        f.bound(issue, "review", "b", "frontier");
        let last = task(1).worker("review-final");
        let refusal = f
            .pool()
            .recommend(&last, CLASS, Request::Bind, None)
            .unwrap_err();
        assert_eq!(refusal.word(), Some(word), "{refusal:?}");
    }
}

/// The last review has `b` and `d`. The first one fits on `c`, but has to be on
/// `b` here, and would take its one place from the last.
#[test]
fn a_place_that_the_pick_takes_from_the_tasks_last_review_is_no_wait() {
    type Edit = fn(&mut Fixture);
    let cases: [(Edit, For); 3] = [
        (|f| f.limit("d", 0), For::Owner),
        (|f| f.hold_account("d"), For::Hold),
        // Another task's worker there ends.
        (|f| f.full("d"), For::Room),
    ];
    for (edit, word) in cases {
        let mut f = reviewed();
        f.rules.accounts.insert(
            "d".into(),
            serde_json::from_value(json!({"host":"d","user":"user","runtime":"codex"})).unwrap(),
        );
        f.usage.push(record("d", "d", 50., NOW, NOW));
        f.rules.mix[2].models[0].accounts.push("d".into());
        f.bound(1, "impl", "a", "balanced");
        f.limit("b", 1);
        let pick = |f: &Fixture| {
            let first = task(1).worker("review");
            f.pool().recommend(&first, CLASS, Request::Bind, Some("b"))
        };
        assert_eq!(pick(&f).unwrap().binding.host, "b");
        edit(&mut f);
        let refusal = pick(&f).unwrap_err();
        assert_eq!(refusal.word(), Some(word), "{refusal:?}");
    }
}

#[test]
fn an_author_that_waits_for_a_place_does_not_hide_a_review_that_has_none() {
    let mut f = reviewed();
    f.full("a");
    says(&f, For::Room);
    f.limit("b", 0);
    says(&f, For::Owner);
}

#[test]
fn an_account_that_is_out_of_the_choice_is_no_cause() {
    let w = task(1).worker("review");
    let mut f = fixtures();
    f.bound(1, "review", "b", "frontier");
    let ask = |f: &Fixture, request, host| {
        f.pool()
            .recommend(&w, CLASS, request, host)
            .unwrap_err()
            .word()
    };
    // `b` is on another host than the one required.
    f.spend("c");
    assert_eq!(ask(&f, Request::Rebind, Some("c")), Some(For::Allowance));
    // `b` ran out itself, whatever else stands against it.
    f.hold_account("b");
    assert_eq!(ask(&f, Request::Failover, None), Some(For::Allowance));
    f.rules.mix[1].models[0].accounts = vec!["b".into()];
    assert_eq!(ask(&f, Request::Rebind, Some("c")), None);
    assert_eq!(ask(&f, Request::Failover, None), None);
}

#[test]
fn a_task_that_waits_for_nothing_has_no_word() {
    let mut f = alone(&["a"]);
    let pick = f.select(1, "impl").unwrap();
    f.snapshot.pending.insert(task(1).worker("impl"), pick);
    assert_eq!(
        refused(&f),
        Refusal {
            why: "binding pending".into(),
            cause: None
        }
    );
    f.snapshot.pending.clear();
    f.bound(1, "impl", "a", "balanced");
    assert_eq!(refused(&f).word(), None);
    f.snapshot.tasks.get_mut(&task(1)).unwrap().ended = true;
    assert_eq!(
        refused(&f),
        Refusal {
            why: "task ended".into(),
            cause: None
        }
    );
}

#[test]
fn a_pin_waits_for_a_hold_only_where_the_hold_rules_the_hosts_out() {
    let pin = |f: &Fixture| {
        f.pool()
            .recommend(&task(1).worker("pin"), CLASS, Request::Bind, None)
            .unwrap_err()
            .word()
    };
    let mut f = fixtures();
    f.hold(json!({"kind":"fleet"}));
    assert_eq!(pin(&f), Some(For::Hold));
    f.rules.accounts.clear();
    assert_eq!(pin(&f), Some(For::Owner));
}

#[test]
fn a_full_and_spent_final_reviewer_names_the_allowance_first() {
    let mut f = reviewed();
    f.bound(1, "impl", "a", "balanced");
    f.full("b");
    f.spend("b");
    let why = f
        .pool()
        .recommend(&task(1).worker("review-final"), CLASS, Request::Bind, None)
        .unwrap_err();
    assert_eq!(why.word(), Some(For::Allowance), "{why:?}");
    assert!(
        why.why
            .starts_with("demo#1 review-final Standard: b: account spent and account limit"),
        "{why:?}"
    );
}
