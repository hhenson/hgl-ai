//! The choice alone: a plan and the host reports in, the picks out.
use super::*;
use proof::{Age, Artifact, Cancelled, Entry};

const PLATFORM: &str = "linux-x86_64";
const NOW: &str = "20261218T020000Z";

fn build(unit: &str, version: &str) -> String {
    format!("{unit}-{version}")
}

/// Units whose version `new` is proven. Their version `old` is an older one.
fn plan(units: &[&str]) -> Plan {
    let mut p = Plan::default();
    for unit in units {
        let id = build(unit, "new");
        let artifact = Artifact {
            unit: (*unit).into(),
            version: "new".into(),
            platform: PLATFORM.into(),
            without: Vec::new(),
            passed: true,
            evidence: String::new(),
            seq: 1,
            names: None,
        };
        p.builds.insert(id.clone(), artifact);
        let entry = Entry {
            version: "new".into(),
            builds: Map::from([(PLATFORM.into(), id)]),
            ..Default::default()
        };
        p.release.units.insert((*unit).into(), entry);
        p.wanted.insert((*unit).into(), "new".into());
        let landed = Map::from([("new".into(), vec![PLATFORM.into()])]);
        p.landed.insert((*unit).into(), landed);
        aged(&mut p, unit, "old", Age::Older);
    }
    p
}

fn aged(p: &mut Plan, unit: &str, version: &str, age: Age) {
    let of = (unit.into(), version.into(), build(unit, version));
    p.ages.insert(of, ("new".into(), age));
}

fn host(units: &[(&str, &str)]) -> Host {
    let units = units.iter().map(|(unit, version)| {
        let mut r = Record {
            build: build(unit, version),
            ..Default::default()
        };
        r.installed = Some((*version).into());
        ((*unit).into(), r)
    });
    Host {
        platform: PLATFORM.into(),
        units: units.collect(),
        ..Default::default()
    }
}

fn hosts<const N: usize>(all: [(&str, Host); N]) -> Hosts {
    all.into_iter().map(|(name, h)| (name.into(), h)).collect()
}

fn fleet<'a>(hosts: &'a Hosts, rules: &'a Value) -> Fleet<'a> {
    Fleet {
        hosts,
        rules,
        now: NOW,
        request: None,
    }
}

fn order(pick: &Pick) -> &Candidate {
    match &pick.next {
        Next::Order(candidate) => candidate,
        other => panic!("no order for {}: {other:?}", pick.unit),
    }
}

fn names(picks: &[Pick]) -> Vec<&str> {
    picks.iter().map(|pick| pick.unit.as_str()).collect()
}

fn cancel(p: &mut Plan, unit: &str, order: u64) {
    let cancelled = Cancelled {
        build: build(unit, "new"),
        order,
        reason: format!("{unit} was cancelled"),
    };
    p.cancelled.insert(unit.into(), cancelled);
}

fn override_of(unit: &str) -> Roll {
    Roll {
        unit: unit.into(),
        version: "new".into(),
        force: Some("why".into()),
        builds: Map::from([(PLATFORM.into(), build(unit, "new"))]),
        ..Default::default()
    }
}

#[test]
fn a_started_unit_goes_first_and_the_last_cancelled_one_last() {
    let units = ["a", "b", "c", "d"];
    let mut p = plan(&units);
    cancel(&mut p, "a", 7);
    cancel(&mut p, "b", 5);
    let old = units.map(|unit| (unit, "old"));
    let mut second = old;
    second[3].1 = "new";
    let hosts = hosts([("one", host(&old)), ("two", host(&second))]);
    let picks = next_orders(&p, &fleet(&hosts, &json!({})));
    assert_eq!(names(&picks), ["d", "c", "b", "a"]);
    assert!(picks[0].started && !picks[1].started);
    assert_eq!(picks[3].cancelled.as_deref(), Some("a was cancelled"));
    // One order for each unit, for its first host.
    for pick in &picks {
        let candidate = order(pick);
        assert_eq!(candidate.op.host, "one");
        assert_eq!(candidate.op.prior, "old");
        assert_eq!(candidate.prior_build, build(&pick.unit, "old"));
        assert!(candidate.refused.is_none());
    }
}

#[test]
fn a_unit_that_every_host_has_gets_no_order() {
    let p = plan(&["a"]);
    let hosts = hosts([("one", host(&[("a", "new")]))]);
    let picks = next_orders(&p, &fleet(&hosts, &json!({})));
    assert!(matches!(picks[0].next, Next::Nothing(None)));
    assert_eq!(picks[0].stalled, None);
}

#[test]
fn a_host_that_is_not_idle_is_passed_over_and_named() {
    let p = plan(&["a"]);
    let mut busy = host(&[("a", "old")]);
    busy.blocked = Some("full".into());
    let hosts = hosts([("one", busy), ("two", host(&[("a", "old")]))]);
    let picks = next_orders(&p, &fleet(&hosts, &json!({})));
    assert_eq!(order(&picks[0]).op.host, "two");
    let why = Some("host one not idle: full");
    assert_eq!(picks[0].busy.as_deref(), why);
    assert_eq!(picks[0].stalled.as_deref(), why);
    assert!(picks[0].no_way);
}

#[test]
fn a_host_with_a_newer_version_keeps_it_unless_an_override_names_it() {
    let mut p = plan(&["a"]);
    aged(&mut p, "a", "newer", Age::Newer);
    let hosts = hosts([
        ("one", host(&[("a", "newer")])),
        ("two", host(&[("a", "old")])),
    ]);
    let rules = json!({});
    let ordinary = fleet(&hosts, &rules);
    let picks = next_orders(&p, &ordinary);
    assert_eq!(order(&picks[0]).op.host, "two");
    assert!(picks[0].stays.is_some());
    assert_eq!(picks[0].stalled, picks[0].stays);

    let (id, roll) = ("request".to_owned(), override_of("a"));
    let request = Some((&id, &roll));
    let picks = next_orders(
        &p,
        &Fleet {
            request,
            ..ordinary
        },
    );
    assert_eq!(order(&picks[0]).op.host, "one");
    assert_eq!(picks[0].stays, None);
}

#[test]
fn a_pin_and_an_earlier_failure_refuse_an_order_but_no_override() {
    let p = plan(&["a", "b"]);
    let mut one = host(&[("a", "old"), ("b", "old")]);
    let b = one.units.get_mut("b").unwrap();
    b.failed_builds.insert(build("b", "new"));
    let hosts = hosts([("one", one)]);
    let pinned = json!({"pins": {"a": {"version": "old", "build": null}}});
    let ordinary = fleet(&hosts, &pinned);
    let picks = next_orders(&p, &ordinary);
    let refused = |pick: &Pick| order(pick).refused.as_ref().map(ToString::to_string);
    assert_eq!(refused(&picks[0]).as_deref(), Some("a pinned"));
    assert_eq!(refused(&picks[1]).as_deref(), Some("b-new failed before"));

    for unit in ["a", "b"] {
        let (id, roll) = ("request".to_owned(), override_of(unit));
        let request = Some((&id, &roll));
        let picks = next_orders(
            &p,
            &Fleet {
                request,
                ..ordinary
            },
        );
        // An override is alone.
        assert_eq!(names(&picks), [unit]);
        assert!(refused(&picks[0]).is_none());
        assert_eq!(picks[0].request.as_ref(), Some(&id));
    }
}

#[test]
fn a_pin_that_has_ended_refuses_nothing() {
    let p = plan(&["a"]);
    let hosts = hosts([("one", host(&[("a", "old")]))]);
    let pinned = json!({"pins": {"a": {"version": "old", "until": NOW}}});
    let picks = next_orders(&p, &fleet(&hosts, &pinned));
    assert!(order(&picks[0]).refused.is_none());
}

#[test]
fn a_request_ends_with_the_reason_that_no_host_can_take_it() {
    let p = plan(&["a"]);
    let (id, roll) = ("request".to_owned(), override_of("a"));
    let mut busy = host(&[("a", "old")]);
    busy.blocked = Some("full".into());
    for (host, why) in [
        (busy, "host one not idle: full"),
        (host(&[]), "no host runs a"),
    ] {
        let hosts = hosts([("one", host)]);
        let rules = json!({});
        let fleet = Fleet {
            request: Some((&id, &roll)),
            ..fleet(&hosts, &rules)
        };
        let picks = next_orders(&p, &fleet);
        let Next::Nothing(said) = &picks[0].next else {
            panic!("{:?}", picks[0]);
        };
        assert_eq!(said.as_deref(), Some(why));
    }
}

#[test]
fn a_fault_of_one_unit_leaves_the_order_of_another() {
    let mut p = plan(&["a", "b"]);
    p.builds.remove(&build("b", "new"));
    let hosts = hosts([("one", host(&[("a", "old"), ("b", "old")]))]);
    let picks = next_orders(&p, &fleet(&hosts, &json!({})));
    assert_eq!(order(&picks[0]).op.unit, "a");
    assert!(matches!(picks[1].next, Next::Fault(_)));
}

#[test]
fn a_request_for_another_prior_version_ends_and_one_without_a_landing_waits() {
    let p = plan(&["a"]);
    let hosts = hosts([("one", host(&[("a", "old")]))]);
    let rules = json!({});
    let id = "request".to_owned();
    let refusal = |version: &str, prior: &str| {
        let roll = Roll {
            unit: "a".into(),
            version: version.into(),
            prior: Some(prior.into()),
            ..Default::default()
        };
        let request = Some((&id, &roll));
        let ordinary = fleet(&hosts, &rules);
        Fleet {
            request,
            ..ordinary
        }
        .refusal(&p)
    };
    assert_eq!(refusal("new", "old").unwrap(), None);
    let why = refusal("new", "other").unwrap();
    assert_eq!(why.as_deref(), Some("wrong prior version"));
    let error = refusal("later", "old").unwrap_err().to_string();
    assert_eq!(error, "waiting for landing later");
}

#[test]
fn overrides_go_before_requests_and_one_that_was_put_back_after_the_others() {
    let mut p = plan(&["a"]);
    let ordinary = Roll {
        force: None,
        builds: Map::new(),
        ..override_of("a")
    };
    let back = Roll {
        put_back: 3,
        ..override_of("a")
    };
    p.asks.insert("1".into(), ordinary);
    p.asks.insert("2".into(), back);
    p.asks.insert("3".into(), override_of("a"));
    let turns = |p: &Plan| -> Vec<String> {
        let all = requests(p).into_iter();
        all.map(|(id, _)| id.clone()).collect()
    };
    assert_eq!(turns(&p), ["3", "2", "1"]);
    // Its build is being replaced, so the overrides that pin it have no turn.
    p.retried.insert(build("a", "new"), "again".into());
    assert_eq!(turns(&p), ["1"]);
}

#[test]
fn a_missing_proof_holds_only_hosts_that_can_still_get_the_version() {
    let mut p = plan(&["a"]);
    aged(&mut p, "a", "newer", Age::Newer);
    let rules = json!({});
    let newer = host(&[("a", "newer")]);
    let alone = hosts([("one", newer)]);
    let (why, holds) = fleet(&alone, &rules).unproven(&p, "a", "no tests");
    assert!(!holds && !why.contains("no tests"), "{why}");
    let both = hosts([
        ("one", host(&[("a", "newer")])),
        ("two", host(&[("a", "old")])),
    ]);
    let (why, holds) = fleet(&both, &rules).unproven(&p, "a", "no tests");
    assert!(
        holds && why.starts_with("no tests. On other hosts, "),
        "{why}"
    );
}
