//! `doc.coordinator.accounts` says what the picker does (#3904).
use super::cause::{alone, refused};
use super::*;

const SOON: &str = "20261214T200000Z";
const LATER: &str = "20261218T060000Z";
const PAST: &str = "20261214T170000Z";

type Edit = fn(&mut Fixture);

impl Fixture {
    fn state(&self, login: &str) -> Value {
        json!(self.pool().accounts())[login].clone()
    }
    fn model(&self, login: &str, model: &str) -> Value {
        self.state(login)["models"][model].clone()
    }
    /// A hold with its reason, and its end if it has one.
    fn held(&mut self, covers: Value, reason: &str, until: Option<&str>) {
        let mut hold = json!({"covers":covers,"reason":reason});
        if let Some(until) = until {
            hold["until"] = json!(until);
        }
        self.rules.dispatch_hold.holds.push(hold);
    }
    /// The first window of `a` is used so far, and resets then.
    fn week(&mut self, used: f64, resets: Option<&str>) {
        let week = &mut self.usage[0].buckets[0];
        week.used_pct = used;
        week.resets_at = resets.map(Into::into);
    }
    /// A window of `a` that is spent until then.
    fn exhausted(&mut self, scope: &str, until: &str) {
        let spent = json!({"scope":scope,"window":"5h","resets_at":until});
        let spent = serde_json::from_value(spent).unwrap();
        self.usage[0].exhaustion.push(spent);
    }
    fn reserve(&mut self, since: &str, until: Option<&str>) {
        self.rules.usage_dispatch = serde_json::from_value(json!({"guards":{},
            "reservations":[{"runtime":"codex","account":"0123456789ab",
                "since":since,"until":until}]}))
        .unwrap();
    }
}

/// An account of the fleet: any task.
fn on(kind: &str, name: &str) -> Value {
    json!({"kind":kind, kind:name})
}

#[track_caller]
fn states(state: &Value, cause: &str, until: Option<&str>) {
    assert_eq!(state["open"], false, "{state}");
    assert_eq!(state["cause"], cause, "{state}");
    assert_eq!(state["until"], json!(until), "{state}");
}

#[test]
fn each_cause_is_the_pickers_own() {
    let cases: [(Edit, &str, Option<&str>, &str); 12] = [
        (
            |f| f.full("a"),
            "full",
            None,
            "account limit: 1 of 1 workers",
        ),
        (
            |f| {
                f.full("a");
                f.limit("a", 2);
                f.model_limit("a", 1);
            },
            "full",
            None,
            "model limit for balanced: 1 of 1 workers",
        ),
        (
            |f| {
                f.rotation();
                f.week(90., Some(LATER));
            },
            "stop",
            Some(LATER),
            "all week is 90% used (rotation limit 85%)",
        ),
        (
            |f| f.week(100., Some(LATER)),
            "spent",
            Some(LATER),
            "account spent",
        ),
        (
            |f| f.exhausted("balanced", SOON),
            "spent",
            Some(SOON),
            "account spent",
        ),
        (|f| f.spend("a"), "spent", None, "account spent"),
        (
            |f| f.reserve(PAST, Some(SOON)),
            "reserved",
            Some(SOON),
            "account reserved",
        ),
        (|f| f.usage.clear(), "unread", None, "no collected usage"),
        (
            |f| {
                f.rotation();
                f.usage[0].observed_at = "20261214T172959Z".into();
            },
            "unread",
            None,
            "usage reading is stale",
        ),
        (
            |f| f.held(on("account", "a"), "disk check", Some(SOON)),
            "hold",
            Some(SOON),
            "disk check",
        ),
        (
            |f| f.limit("a", 0),
            "off",
            None,
            "account limit: 0 of 0 workers",
        ),
        // A control seat has the one place, which no end of a task frees.
        (
            |f| f.seated("a"),
            "off",
            None,
            "account limit: 1 of 1 workers",
        ),
    ];
    for (edit, cause, until, detail) in cases {
        let mut f = alone(&["a"]);
        assert!(f.select(1, "impl").is_ok());
        let state = f.state("a");
        assert_eq!(state["open"], true, "{state}");
        assert_eq!(state["models"]["balanced"]["open"], true);
        assert_eq!(state.get("cause"), None);
        edit(&mut f);
        let refusal = refused(&f);
        assert_eq!(json!(refusal.cause), cause, "{refusal:?}");
        for state in [f.state("a"), f.model("a", "balanced")] {
            states(&state, cause, until);
            assert_eq!(state["detail"], detail, "{state}");
        }
    }
}

#[test]
fn an_account_that_the_mix_does_not_offer_is_off() {
    let mut f = alone(&["a"]);
    f.rules.mix.clear();
    assert!(f.select(1, "impl").is_err());
    let state = f.state("a");
    states(&state, "off", None);
    assert_eq!(state["models"], json!({}));
    assert_eq!(state["usage"], "codex.0123456789ab");
    // Neither does the picker take a model without a family.
    let mut f = alone(&["a"]);
    f.rules.models.remove("balanced");
    assert!(f.select(1, "impl").is_err());
    states(&f.state("a"), "off", None);
}

#[test]
fn of_several_causes_the_one_that_ends_last_counts() {
    let cases: [(Edit, &str, Option<&str>); 7] = [
        // The later word ends first.
        (
            |f| {
                f.rotation();
                f.week(90., Some(LATER));
                f.exhausted("balanced", SOON);
            },
            "stop",
            Some(LATER),
        ),
        (
            |f| {
                f.exhausted("balanced", SOON);
                f.held(on("account", "a"), "x", Some(LATER));
            },
            "hold",
            Some(LATER),
        ),
        // One of two holds has no end, whichever comes first.
        (
            |f| {
                f.held(on("account", "a"), "x", Some(SOON));
                f.held(on("host", "a"), "y", None);
            },
            "hold",
            None,
        ),
        (
            |f| {
                f.held(on("host", "a"), "y", None);
                f.held(on("account", "a"), "x", Some(SOON));
            },
            "hold",
            None,
        ),
        // A place comes free before a hold ends.
        (
            |f| {
                f.full("a");
                f.held(json!({"kind":"fleet"}), "x", Some(SOON));
            },
            "hold",
            Some(SOON),
        ),
        // A reset that has passed waits for a reading, and is no promise.
        (|f| f.week(100., Some(PAST)), "spent", None),
        // The vendor's limit is the window that the reading shows as spent.
        (
            |f| {
                f.spend("a");
                f.week(100., Some(LATER));
            },
            "spent",
            Some(LATER),
        ),
    ];
    for (edit, cause, until) in cases {
        let mut f = alone(&["a"]);
        edit(&mut f);
        assert!(f.select(1, "impl").is_err());
        states(&f.model("a", "balanced"), cause, until);
        states(&f.state("a"), cause, until);
    }
}

#[test]
fn the_window_is_that_of_the_cause_and_the_stops_are_always_there() {
    let mut f = alone(&["a"]);
    f.rotation();
    f.week(50., Some(LATER));
    let stops = json!([{"scope":"all","window":"week","stop_at_pct":85.0}]);
    let open = f.model("a", "balanced");
    assert_eq!(open["open"], true);
    assert_eq!(open["stops"], stops);
    assert_eq!(open.get("stop_at_pct"), None);

    f.week(90., Some(LATER));
    for state in [f.model("a", "balanced"), f.state("a")] {
        assert_eq!(state["scope"], "all");
        assert_eq!(state["window"], "week");
        assert_eq!(state["stop_at_pct"], 85.0);
    }
    f.held(on("account", "a"), "x", None);
    let state = f.model("a", "balanced");
    states(&state, "hold", None);
    assert_eq!(state.get("window"), None);
    assert_eq!(state["stops"], stops);

    // Of two guards for one window, the lowest figure.
    let guard = |stop| {
        json!({"runtime":"codex","profile":"a","model":"balanced","account":"0123456789ab",
            "max_age_s":1800,"limits":[{"scope":"all","window":"week","stop_at_pct":stop}]})
    };
    f.rules.usage_dispatch =
        serde_json::from_value(json!({"guards":{"x":guard(70),"y":guard(60)}})).unwrap();
    assert_eq!(f.model("a", "balanced")["stops"][0]["stop_at_pct"], 60.0);
    assert_eq!(f.model("a", "balanced")["stops"][1], Value::Null);
}

fn guard(model: &str, scope: &str, stop: u8) -> Value {
    json!({"runtime":"codex","profile":"a","model":model,"account":"0123456789ab",
        "max_age_s":1800,"limits":[{"scope":scope,"window":"week","stop_at_pct":stop}]})
}

fn guards(all: Value) -> Policy {
    serde_json::from_value(json!({ "guards": all })).unwrap()
}

#[test]
fn a_stop_of_the_whole_account_stops_every_model_of_it() {
    let mut f = two_models();
    f.rules.usage_dispatch = guards(json!({"a":guard("balanced", "all", 22)}));
    f.week(21., Some(LATER));
    assert!(f.select(1, "impl").is_ok());
    f.week(22., Some(LATER));
    let why = f.select(1, "impl").unwrap_err();
    assert!(
        why.contains("all week is 22% used (rotation limit 22%)"),
        "{why}"
    );
    states(&f.state("a"), "stop", Some(LATER));
    for model in ["balanced", "frontier"] {
        let state = f.model("a", model);
        states(&state, "stop", Some(LATER));
        assert_eq!(state["stops"][0]["stop_at_pct"], 22.0, "{model}");
    }

    // A narrow limit beside it keeps to the guard's own model.
    let mut both = guard("balanced", "all", 22);
    let narrow = json!({"scope":"balanced","window":"week","stop_at_pct":50});
    both["limits"].as_array_mut().unwrap().push(narrow);
    f.rules.usage_dispatch = guards(json!({"a":both}));
    f.usage[0].buckets.push(Bucket {
        scope: "balanced".into(),
        window: "week".into(),
        used_pct: 50.,
        resets_at: Some(LATER.into()),
    });
    for model in ["balanced", "frontier"] {
        states(&f.model("a", model), "stop", Some(LATER));
    }
    f.week(21., Some(LATER));
    let state = f.model("a", "balanced");
    states(&state, "stop", Some(LATER));
    assert_eq!(state["scope"], "balanced");
    let state = f.model("a", "frontier");
    assert_eq!(state["open"], true);
    let all = json!([{"scope":"all","window":"week","stop_at_pct":22.0}]);
    assert_eq!(state["stops"], all);
    f.usage[0].buckets.pop();
    f.week(22., Some(LATER));

    // One guard for each model, as the rules had to be: the lowest stop counts.
    f.rules.usage_dispatch = guards(json!({"a":guard("balanced", "all", 22),
        "b":guard("frontier", "all", 50)}));
    states(&f.model("a", "frontier"), "stop", Some(LATER));
    f.week(21., Some(LATER));
    assert!(f.select(1, "impl").is_ok());

    // Above both stops the lowest is the one stated, whichever guard is first.
    f.week(60., Some(LATER));
    for (first, second) in [(22, 50), (50, 22)] {
        f.rules.usage_dispatch = guards(json!({"a":guard("balanced", "all", first),
            "b":guard("frontier", "all", second)}));
        let why = f.select(1, "impl").unwrap_err();
        assert!(why.contains("rotation limit 22%"), "{why}");
        assert!(!why.contains("50%"), "{why}");
        for model in ["balanced", "frontier"] {
            let state = f.model("a", model);
            states(&state, "stop", Some(LATER));
            assert_eq!(state["stop_at_pct"], 22.0, "{model}");
            assert_eq!(state["stops"][0]["stop_at_pct"], 22.0, "{model}");
        }
    }
    f.week(21., Some(LATER));

    // A model with no guard of its own takes the age of the account's.
    f.rules.usage_dispatch = guards(json!({"a":guard("balanced", "all", 22)}));
    let mut pool = f.pool();
    pool.now += chrono::Duration::seconds(1801);
    let state = json!(pool.accounts())["a"]["models"]["frontier"].clone();
    assert_eq!(state["detail"], "usage reading is stale");
}

#[test]
fn a_guard_that_rejects_the_reading_as_stale_has_no_stop_in_force() {
    let mut f = two_models();
    let aged = |model: &str, stop, age: u64| {
        let mut guard = guard(model, "all", stop);
        guard["max_age_s"] = json!(age);
        guard
    };
    let read = |f: &Fixture, model: &str| {
        let mut pool = f.pool();
        pool.now += chrono::Duration::seconds(120);
        let why = pool
            .recommend(&task(1).worker("impl"), CLASS, Request::Bind, None)
            .map(|p| p.binding.model)
            .map_err(|refusal| refusal.why);
        (json!(pool.accounts())["a"]["models"][model].clone(), why)
    };
    // The reading is 120 s old. The guard at 22% takes 60 s.
    for old_first in [false, true] {
        let (old, young) = (aged("balanced", 22, 60), aged("balanced", 50, 1800));
        let (a, b) = if old_first {
            (old, young)
        } else {
            (young, old)
        };
        f.rules.usage_dispatch = guards(json!({"a":a,"b":b}));
        f.week(30., Some(LATER));
        let (state, why) = read(&f, "balanced");
        assert_eq!(state["detail"], "usage reading is stale");
        // What is configured stays listed.
        assert_eq!(state["stops"][0]["stop_at_pct"], 22.0);
        let why = why.unwrap_err();
        assert!(why.contains("usage reading is stale"), "{why}");
        assert!(!why.contains("rotation limit"), "{why}");
    }

    // Another model's guard has no stop on a reading that the own guard rejects,
    // and has one on a reading that this accepts.
    f.week(60., Some(LATER));
    for (own, detail) in [
        (60, "usage reading is stale"),
        (1800, "all week is 60% used (rotation limit 22%)"),
    ] {
        f.rules.usage_dispatch = guards(json!({"a":aged("balanced", 22, 60),
            "b":aged("frontier", 90, own)}));
        assert_eq!(read(&f, "frontier").0["detail"], detail);
    }
}

/// `a` offers two models.
fn two_models() -> Fixture {
    let mut f = alone(&["a"]);
    f.rules.mix[0]
        .models
        .push(serde_json::from_value(offer("frontier", &["a"])).unwrap());
    f
}

#[test]
fn one_open_model_opens_the_account_and_else_the_first_to_work_again_counts() {
    let mut f = two_models();
    f.rules.usage_dispatch = guards(json!({"a":guard("balanced", "balanced", 85)}));
    f.usage[0].buckets.push(Bucket {
        scope: "balanced".into(),
        window: "week".into(),
        used_pct: 90.,
        resets_at: Some(LATER.into()),
    });
    // A limit of a narrower scope keeps to its model.
    assert_eq!(f.select(1, "impl").unwrap().model.unwrap(), "frontier");
    let state = f.state("a");
    assert_eq!(state["open"], true);
    assert_eq!(state.get("cause"), None);
    states(&state["models"]["balanced"], "stop", Some(LATER));
    assert_eq!(state["models"]["frontier"]["open"], true);

    // `spent` comes after `stop` in the table, and ends first.
    f.exhausted("frontier", SOON);
    assert!(f.select(1, "impl").is_err());
    let state = f.state("a");
    states(&state, "spent", Some(SOON));
    assert_eq!(state["scope"], "frontier");
    assert_eq!(state.get("stop_at_pct"), None);
}

#[test]
fn a_hold_on_a_role_counts_only_where_each_role_has_one() {
    let mut f = alone(&["a"]);
    f.rules
        .mix
        .push(serde_json::from_value(row("review", json!([offer("balanced", &["a"])]))).unwrap());
    f.held(on("role", "review"), "the last", None);
    assert_eq!(f.state("a")["open"], true);
    f.held(on("role", "impl"), "the first", Some(SOON));
    for role in ["impl", "review"] {
        assert!(f.select(1, role).is_err());
    }
    states(&f.state("a"), "hold", Some(SOON));
    assert_eq!(f.state("a")["detail"], "the first");

    // One on a task is of no account.
    let mut f = alone(&["a"]);
    f.held(json!({"kind":"task","task":task(1)}), "x", None);
    assert!(f.select(1, "impl").is_err());
    assert_eq!(f.state("a")["open"], true);
}

#[test]
fn the_places_are_those_that_the_limits_compare() {
    let mut f = alone(&["a"]);
    f.bound(7, "impl", "a", "balanced");
    f.bound(8, "review", "a", "frontier");
    // A helper without an open ask has no place.
    f.bound(7, "debug", "a", "balanced");
    f.limit("a", 3);
    f.model_limit("a", 2);
    let state = f.state("a");
    assert_eq!((&state["workers"], &state["limit"]), (&json!(2), &json!(3)));
    let model = &state["models"]["balanced"];
    assert_eq!((&model["workers"], &model["limit"]), (&json!(1), &json!(2)));
    f.snapshot.tasks.get_mut(&task(8)).unwrap().ended = true;
    assert_eq!(f.state("a")["workers"], 1);
}
