use super::*;
use crate::build::{BuildStatus, Platform, Tests};
use hgl_ai_kit::clock::utc_stamp;
const HEAD: &str = "1111111111111111111111111111111111111111";

fn recipe() -> crate::Recipe {
    crate::Recipe::parse("repo='demo'\nunit='demo'\n[[step]]\nname='compile'\nrun='true'\n")
        .unwrap()
}

fn job(id: &str) -> Value {
    json!({"id":id,"repo":"demo","unit":"demo","purpose":"ready","issue":7})
}

#[test]
fn an_iterate_with_only_tester_steps_cannot_supply_a_gate() {
    let mut gate = job("gate");
    gate["purpose"] = "gate".into();
    let mut test = gate.clone();
    test["purpose"] = "iterate".into();
    test["test"] = json!({"steps":["unit"]});
    let key = |b: &Value| {
        Identity::of(
            b,
            &json!({"tree":HEAD}),
            &recipe(),
            &facts(),
            None,
            &Value::Null,
        )
        .key()
    };
    assert_ne!(key(&test), key(&gate));
}

#[test]
fn the_identity_holds_what_the_result_depends_on() {
    let j = job("a");
    let inputs = json!({"unit":"tree","contracts":"schema","kit":"commit","recipe":5});
    let key = |body: &Value, input: &Value, l: &LaneFacts, omitted: Option<&str>| {
        Identity::of(body, input, &recipe(), l, omitted, &Value::Null).key()
    };
    let base = key(&j, &inputs, &facts(), None);
    // Even naming every build step cannot supply the train's gate (#6137).
    let mut test = j.clone();
    test["purpose"] = "iterate".into();
    test["steps"] = json!(["compile"]);
    assert_ne!(key(&test, &inputs, &facts(), None), base);
    for purpose in ["ready", "gate", "artifact"] {
        let mut same = job("zzz");
        same["issue"] = 42.into();
        same["notify"] = "seat-b".into();
        same["purpose"] = purpose.into();
        assert_eq!(key(&same, &inputs, &facts(), None), base);
    }
    for field in ["unit", "contracts", "kit", "recipe"] {
        let mut changed = inputs.clone();
        changed[field] = "other".into();
        assert_ne!(key(&j, &changed, &facts(), None), base);
    }
    assert_ne!(key(&j, &inputs, &facts(), Some("compile")), base);
    let package = |build: &str| {
        let mut identity = Identity::of(&j, &inputs, &recipe(), &facts(), None, &Value::Null);
        identity.include_packages(&json!([{"unit":"demo","build":build}]));
        identity.key()
    };
    assert_ne!(package("a"), package("b"));
    for f in [
        |l: &mut LaneFacts| l.platform = "macos".into(),
        |l: &mut LaneFacts| l.arch = "aarch64".into(),
        |l: &mut LaneFacts| l.executor = "ssh".into(),
        |l: &mut LaneFacts| l.image_digest = Some("sha256:x".into()),
        |l: &mut LaneFacts| {
            l.toolchains.insert("rustc".into(), "1.93.0".into());
        },
    ] {
        let mut l = facts();
        f(&mut l);
        assert_ne!(key(&j, &inputs, &l, None), base);
    }
}
fn facts() -> LaneFacts {
    LaneFacts {
        label: "lab1".into(),
        sdks: BTreeMap::new(),
        sdk_commits: BTreeMap::new(),
        platform: "linux".into(),
        arch: "x86_64".into(),
        executor: "local".into(),
        image_digest: None,
        toolchains: [("rustc".to_string(), "1.92.0".to_string())].into(),
    }
}
pub(crate) fn summary(id: &str, host: &str, status: BuildStatus, ended: DateTime<Utc>) -> Summary {
    Summary {
        v: 1,
        id: id.into(),
        repo: "demo".into(),
        head: Some(HEAD.into()),
        source_head: None,
        checkout_sha: Some(HEAD.into()),
        tree: Some("3".repeat(40)),
        base: None,
        base_sha: None,
        dirty: false,
        host: host.into(),
        platform: Platform::Linux,
        executor: "local".into(),
        proxy: None,
        requester: Some("w1".into()),
        issue: Some(7),
        builder_job: true,
        slot: None,
        slot_reason: None,
        worktree: false,
        reused: None,
        reoffered_from: None,
        queued_ms: None,
        queue_position: None,
        status,
        reason: None,
        not_run_cause: None,
        recipe_rev: Some(5),
        started_at: utc_stamp(ended - chrono::Duration::minutes(20)),
        ended_at: Some(utc_stamp(ended)),
        wall_ms: 1_200_000,
        log_dir: format!("logs/{id}"),
        resources: Vec::new(),
        steps: Vec::new(),
        total_steps: Some(2),
        errors: Vec::new(),
        errors_total: 0,
        tests: Tests::default(),
        warnings_total: 0,
        warnings: BTreeMap::new(),
        cxx_cache_unsaved: None,
        admission: None,
    }
}
#[test]
fn an_answer_carries_the_leaders_result_under_its_own_id() {
    let now = DateTime::parse_from_rfc3339("2026-12-11T10:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut leader = summary("a", "lab1", BuildStatus::Fail, now);
    leader.errors_total = 3;
    leader.slot = Some(crate::build::SlotUse::Warm);
    let mut own = summary("b", "lab2", BuildStatus::Running, now);
    own.requester = Some("w9".into());
    own.issue = Some(9);
    own.ended_at = None;
    own.started_at = utc_stamp(now - chrono::Duration::seconds(30));
    let s = answer(own, &leader, ReuseKind::Attached, now);
    assert_eq!((s.id.as_str(), s.host.as_str()), ("b", "lab2"));
    assert_eq!((s.requester.as_deref(), s.issue), (Some("w9"), Some(9)));
    assert_eq!((s.status, s.errors_total), (BuildStatus::Fail, 3));
    assert_eq!(s.wall_ms, 30_000, "its own time, not the leader's");
    assert_eq!(
        s.reused,
        Some(Reused {
            from: "a".into(),
            host: "lab1".into(),
            how: ReuseKind::Attached
        })
    );
}
#[test]
fn every_identity_stays_on_its_lane() {
    let j = job("a");
    let lane = |label: &str, sdks: &[(&str, &str)]| {
        let mut l = LaneFacts {
            label: label.into(),
            sdks: sdks
                .iter()
                .map(|(n, p)| (n.to_string(), p.to_string()))
                .collect(),
            ..facts()
        };
        // The value a lane's probe records for a recipe tool it found on PATH.
        l.toolchains.insert("ninja".into(), "on PATH".into());
        l
    };
    let of = |l: &LaneFacts| Identity::of(&j, &json!(5), &recipe(), l, None, &Value::Null).key();
    assert_ne!(of(&lane("lab1", &[])), of(&lane("lab2", &[])));
    assert_eq!(of(&lane("lab1", &[])), of(&lane("lab1", &[])));
    let sdk = [("hgraph-sdks", "sdk-prefix")];
    let mut changed = lane("lab1", &sdk);
    changed.sdk_commits.insert("1.2.3".into(), "a".repeat(40));
    let before = of(&changed);
    changed.sdk_commits.insert("1.2.3".into(), "b".repeat(40));
    assert_ne!(before, of(&changed));
    assert_ne!(of(&lane("lab1", &sdk)), of(&lane("lab2", &[])));
    assert_ne!(of(&lane("lab1", &sdk)), of(&lane("lab2", &sdk)));
    // A remote lane that does not know its architecture is its own lane too.
    let remote = |label: &str| LaneFacts {
        arch: String::new(),
        ..lane(label, &[])
    };
    assert_ne!(of(&remote("lane-a")), of(&remote("lane-b")));
    assert_eq!(of(&remote("lane-a")), of(&remote("lane-a")));
}

#[test]
fn an_author_answered_by_a_gate_keeps_no_base() {
    let at = DateTime::parse_from_rfc3339("2026-12-18T05:48:10Z")
        .unwrap()
        .with_timezone(&Utc);
    let mut full = summary("g", "host-a", BuildStatus::Pass, at);
    full.base = Some("main".into());
    full.base_sha = Some("2".repeat(40));
    let own = summary("a", "host-a", BuildStatus::Running, at);
    let s = answer(own, &full, ReuseKind::Pass, at);
    assert_eq!((s.base.as_deref(), s.base_sha.as_deref()), (None, None));
    assert_eq!(s.reused.as_ref().unwrap().from, "g");
    assert_eq!(s.status, BuildStatus::Pass);
}
