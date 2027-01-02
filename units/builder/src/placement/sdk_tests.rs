use super::sdk::*;
use super::tests::{builder, keys, needs};
use super::*;
use crate::{
    build::{BuildStatus, StepStatus, StepSummary, Summary, Trigger},
    recipe::Recipe,
    request::{
        missing_hgraph_tag, missing_sdk, missing_sdk_local_reason, missing_sdk_reason,
        missing_tag_reason,
    },
};
fn job() -> Plan {
    Plan::default()
}

#[test]
fn an_omission_cannot_enable_a_trigger_excluded_platform() {
    let mut recipe = Recipe::parse(
        "repo='demo'\n[[step]]\nname='publish'\non=['release']\npackage='demo'\nrun='true'\n",
    )
    .unwrap();
    let host = builder("worker", 0, Some(&[]));
    let mut plan = Plan {
        trigger: Trigger::PullRequest {
            base: None,
            full: false,
        },
        without: Some("publish".into()),
        ..Default::default()
    };
    assert!(!runnable(&recipe, &plan, &host));
    plan.without = None;
    recipe
        .left_out
        .push(serde_json::json!({"what":"package","package":"demo"}));
    assert!(!runnable(&recipe, &plan, &host));
    plan.trigger = Trigger::Full;
    assert!(!runnable(&recipe, &plan, &host));
    plan.purpose = "main".into();
    assert!(runnable(&recipe, &plan, &host));
    plan.purpose = Default::default();
    plan.trigger = Trigger::ReleaseTag;
    assert!(runnable(&recipe, &plan, &host));
}
fn queued(host: &str) -> Summary {
    serde_json::from_value(serde_json::json!({"v":1,"id":"20261211-043446-ddf991","repo":"demo","host":host,"platform":"macos","executor":"local","status":"queued","started_at":"20261211T043446Z","steps":[],"log_dir":""})).unwrap()
}
#[test]
fn checkout_tag_miss_retries_only_on_a_matching_peer_or_provisioner() {
    let mut original = builder("original", 0, Some(&["hgraph-sdks", "hgraph-deps"]));
    original.hgraph_sdk_tags = Some(keys(&["1.2.3"]));
    let done = crate::client::summary::not_run(
        queued(&original.label),
        format!("sdk:hgraph-sdks: {}", missing_tag_reason("1.2.4")),
    );
    assert!(done.steps.is_empty());
    assert_eq!(summary_missing_sdks(&done), keys(&["hgraph-sdks"]));
    assert_eq!(
        missing_hgraph_tag(&done.not_run_reason().unwrap()),
        Some("1.2.4")
    );
    assert_eq!(
        missing_hgraph_tag("sdk:hgraph-sdks: read-only SDK cache lacks tag ../x"),
        None
    );
    let mut peer = original.clone();
    peer.label = "other".into();
    let retry = |peer: BuilderRecord| {
        reroute(
            &[original.clone(), peer],
            &recipe(),
            &done,
            Platform::Macos,
            None,
            &needs(&["hgraph-sdks", "hgraph-deps"], &[]),
        )
        .map(|b| b.label)
    };
    assert_eq!(retry(peer.clone()), None);
    peer.hgraph_sdk_tags = None;
    assert_eq!(retry(peer.clone()), None);
    peer.hgraph_sdk_tags = Some(keys(&["1.2.4"]));
    assert_eq!(retry(peer.clone()).as_deref(), Some("other"));
    let mut complete = peer.clone();
    complete.label = "complete".into();
    complete.busy = complete.slots;
    complete.sdks.as_mut().unwrap().insert("runtime".into());
    let selected = reroute(
        &[peer.clone(), complete],
        &recipe(),
        &done,
        Platform::Macos,
        None,
        &needs(&["hgraph-sdks"], &["hgraph-deps", "runtime"]),
    );
    assert_eq!(selected.unwrap().label, "complete");
    peer.hgraph_sdk_tags = Some(keys(&[]));
    peer.provisions = keys(&["hgraph-sdks", "hgraph-deps"]);
    assert_eq!(retry(peer).as_deref(), Some("other"));
}
/// A Core-like recipe: an unconditional step, an SDK step a pull request's path filter
/// selects, a main/release-only SDK step, an SDK step another step depends on, and a
/// Linux-only one.
fn recipe() -> Recipe {
    Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "unit"
run = "true"
[[step]]
name = "compiler"
run = "true"
platforms = ["macos"]
paths = ["src/**"]
needs = ["sdk:hgraph-sdks", "tool:cmake"]
[[step]]
name = "release-pack"
run = "true"
on = ["main", "release"]
needs = ["sdk:signing"]
[[step]]
name = "runtime"
run = "true"
paths = ["runtime/**"]
needs = ["sdk:runtime"]
[[step]]
name = "smoke"
run = "true"
needs = ["step:runtime"]
[[step]]
name = "linux-only"
run = "true"
platforms = ["linux"]
needs = ["sdk:linux-sdk"]
"#,
    )
    .unwrap()
}

#[test]
fn a_measurement_needs_an_explicit_capability_for_placement_and_reoffer() {
    let recipe = Recipe::parse("repo = 'demo'\n[[step]]\nname = 'unit'\nrun = 'true'").unwrap();
    let legacy = builder("legacy", 0, None);
    let mut current = builder("current", 1, None);
    current.measurement_jobs = true;
    let mut j = job();
    assert!(eligible(&recipe, &j, &legacy));
    j.measurement = true;
    assert!(!eligible(&recipe, &j, &legacy));
    assert!(eligible(&recipe, &j, &current));
    assert!(least_loaded(std::slice::from_ref(&legacy), &recipe, &j, None).is_none());
    let lanes = [legacy, current];
    assert_eq!(
        least_loaded(&lanes, &recipe, &j, None).unwrap().label,
        "current"
    );
}

#[test]
fn iteration_picks_least_fraction_loaded_with_a_runnable_plan() {
    let mut j = job();
    j.steps = Some(vec!["unit".into()]);
    let mut linux = builder("a", 1, None);
    linux.platform = Platform::Linux;
    linux.change_slots.push(ChangeSlot::of("demo", 11, ""));
    let mut mac = builder("b", 2, None);
    mac.slots = 12;
    let mut windows = builder("c", 0, None);
    windows.platform = Platform::Windows;
    windows.state = "draining".into();
    let mut lanes = [linux, mac, windows];
    let slot = lanes[0].change_slots[0].clone();
    let pick = |lanes: &[BuilderRecord], j: &Plan| {
        least_loaded(lanes, &recipe(), j, Some(&slot)).map(|b| b.platform)
    };
    assert_eq!(pick(&lanes, &j), Some(Platform::Macos));
    lanes[1].busy = 3;
    assert_eq!(pick(&lanes, &j), Some(Platform::Linux));
    j.steps = Some(vec!["compiler".into()]);
    lanes[1].sdks = Some(keys(&[]));
    assert_eq!(pick(&lanes, &j), None);
    lanes[1].sdks = Some(keys(&["hgraph-sdks"]));
    assert_eq!(pick(&lanes, &j), Some(Platform::Macos));
    lanes[1].missing_toolchains.insert("cmake".into());
    assert_eq!(pick(&lanes, &j), None);
    lanes[1].missing_toolchains.clear();
    lanes[1].takeover_pending = true;
    j.steps = Some(vec!["unit".into()]);
    assert_eq!(pick(&lanes, &j), Some(Platform::Linux));
    j.steps = Some(vec!["linux-only".into()]);
    lanes[0].sdks = Some(keys(&["linux-sdk"]));
    assert_eq!(pick(&lanes, &j), Some(Platform::Linux));
    j.steps = Some(vec!["missing".into()]);
    assert_eq!(pick(&lanes, &j), None);
}

#[test]
fn iteration_prefers_a_ready_lane_before_optional_sdk_coverage() {
    let mut j = job();
    j.trigger = Trigger::PullRequest {
        base: None,
        full: false,
    };
    let mut lanes = [
        builder("all", 4, Some(&["runtime", "hgraph-sdks"])),
        builder("hard", 1, Some(&["runtime"])),
        builder("unknown", 0, None),
    ];
    let pick =
        |lanes: &[BuilderRecord]| least_loaded(lanes, &recipe(), &j, None).map(|b| b.label.clone());
    assert_eq!(pick(&lanes).as_deref(), Some("hard"));
    lanes[0].state = "draining".into();
    assert_eq!(pick(&lanes).as_deref(), Some("hard"));
    lanes[1].sdks = Some(keys(&["hgraph-sdks"]));
    assert_eq!(pick(&lanes).as_deref(), Some("unknown"));
    lanes[0].state = "active".into();
    assert_eq!(pick(&lanes).as_deref(), Some("unknown"));
    assert_eq!(pick(&lanes[1..2]), None);
    lanes[0].busy = 2;
    assert_eq!(pick(&lanes).as_deref(), Some("all"));
}

fn not_run(host: &str, reason: &str) -> Summary {
    let mut s = queued(host);
    s.status = BuildStatus::NotRun;
    let mut st = StepSummary::new("compiler", StepStatus::NotRun);
    st.reason = Some(reason.into());
    s.steps.push(st);
    s
}

/// hgl-ai#1690 hgl-ai#2146: a builder job names its host prefix, a local run says to
/// use a builder, and only the builder-job wording is read as a missing SDK.
#[test]
fn a_missing_sdk_reason_names_its_key() {
    let r = missing_sdk_reason("hgraph-sdks");
    assert_eq!(
        r,
        "needs sdk:hgraph-sdks: set its prefix in [builder.sdk] of this host"
    );
    assert_eq!(missing_sdk(&r), Some("hgraph-sdks"));
    let local = missing_sdk_local_reason("hgraph-sdks");
    assert_eq!(
        local,
        "needs sdk:hgraph-sdks: send the build to a builder (`--platform PLATFORM` or `hgl-ai build gate`)"
    );
    assert_eq!(missing_sdk(&local), None);
    assert_eq!(missing_sdk("needs tool:cmake: not on PATH"), None);
    assert_eq!(missing_sdk("needs sdk:x: something else"), None);
    assert_eq!(missing_sdk("compiler did not run"), None);
}

/// hgl-ai#1690 r25: the keys follow the plan the builder makes. A `main` build needs
/// every step's; a pull request skips main/release-only steps, and the path-filtered
/// steps of a gate or iteration build (and the steps they need) are soft: a docs-only
/// change may skip them, which the sender cannot tell.
#[test]
fn sdk_needs_follow_the_builders_plan() {
    let r = recipe();
    let mut j = job();
    // `main` (no pull request, no base): every macOS step runs.
    assert_eq!(
        sdk_needs(&r, Platform::Macos, &j),
        needs(&["hgraph-sdks", "runtime", "signing"], &[])
    );
    // A pull request build that is no gate filters by path too (hgl-ai#1698):
    // `compiler` is soft; naming the steps makes them all run.
    j.trigger = Trigger::PullRequest {
        base: None,
        full: false,
    };
    assert_eq!(
        sdk_needs(&r, Platform::Macos, &j),
        needs(&["runtime"], &["hgraph-sdks"])
    );
    let mut named = j.clone();
    named.trigger = Trigger::PullRequest {
        base: None,
        full: true,
    };
    named.steps = Some(vec!["compiler".into()]);
    assert_eq!(
        sdk_needs(&r, Platform::Macos, &named),
        needs(&["hgraph-sdks"], &[])
    );
    // A gate build filters by path: `compiler` is soft; `runtime` stays hard because
    // `smoke`, which always runs, needs it.
    assert_eq!(
        sdk_needs(&r, Platform::Macos, &j),
        needs(&["runtime"], &["hgraph-sdks"])
    );
    // A full verdict runs every PR step.
    j.trigger = Trigger::PullRequest {
        base: None,
        full: true,
    };
    assert_eq!(
        sdk_needs(&r, Platform::Macos, &j),
        needs(&["hgraph-sdks", "runtime"], &[])
    );
    assert_eq!(
        sdk_needs(&r, Platform::Linux, &j),
        needs(&["linux-sdk", "runtime"], &[])
    );
    // Named steps: only theirs.
    j.steps = Some(vec!["unit".into()]);
    assert_eq!(sdk_needs(&r, Platform::Macos, &j), SdkNeeds::default());
    // A selection the recipe refuses needs nothing; the builder refuses it.
    j.steps = Some(vec!["linux-only".into()]);
    assert_eq!(sdk_needs(&r, Platform::Macos, &j), SdkNeeds::default());
}

/// hgl-ai#2441: a recipe that declares a release gate places a pull request for the
/// SDK its nightly steps may need as well.
#[test]
fn a_release_declaration_makes_only_what_both_plans_need_hard_for_a_pull_request() {
    let text = |release: &str| {
        format!(
            "repo = \"demo\"\n{release}\
                 [[step]]\nname = \"quick\"\non = [\"pull-request\"]\nrun = \"true\"\nneeds = [\"sdk:pr-sdk\"]\n\
                 [[step]]\nname = \"both\"\nrun = \"true\"\nneeds = [\"sdk:common\"]\n\
                 [[step]]\nname = \"full\"\non = [\"nightly\"]\nrun = \"true\"\nneeds = [\"sdk:nightly-sdk\"]\n"
        )
    };
    let mut j = job();
    j.trigger = Trigger::PullRequest {
        base: None,
        full: false,
    };
    let keys = |l: &[&str]| -> BTreeSet<String> { l.iter().map(|k| k.to_string()).collect() };
    let plain = Recipe::parse(&text("")).unwrap();
    let needs = sdk_needs(&plain, Platform::Linux, &j);
    assert_eq!(needs.hard, keys(&["common", "pr-sdk"]));
    assert!(needs.soft.is_empty());
    let release =
        Recipe::parse(&text("[release]\npaths = [\"docs\"]\nsteps = [\"full\"]\n")).unwrap();
    assert_eq!(sdk_needs(&release, Platform::Linux, &j), needs);
    // With a base the cut can run the nightly instead.
    j.trigger = Trigger::PullRequest {
        base: Some("a".repeat(40)),
        full: false,
    };
    let needs = sdk_needs(&release, Platform::Linux, &j);
    assert_eq!(needs.hard, keys(&["common"]));
    assert_eq!(needs.soft, keys(&["nightly-sdk", "pr-sdk"]));
}

/// A dependency of an always-running step is hard when its own filter is the only
/// reason it might not run.
#[test]
fn a_step_a_running_step_needs_is_required() {
    let mut r = Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "runtime"
run = "true"
paths = ["runtime/**"]
needs = ["sdk:runtime"]
[[step]]
name = "smoke"
run = "true"
paths = ["smoke/**"]
needs = ["step:runtime"]
[[step]]
name = "always"
run = "true"
needs = ["step:smoke"]
"#,
    )
    .unwrap();
    let mut j = job();
    j.trigger = Trigger::PullRequest {
        base: None,
        full: false,
    };
    assert_eq!(sdk_needs(&r, Platform::Macos, &j), needs(&["runtime"], &[]));
    j.without = Some("smoke".into());
    assert_eq!(sdk_needs(&r, Platform::Macos, &j), needs(&["runtime"], &[]));
    j.without = None;
    r.steps[1].package = Some("sample".into());
    r.left_out
        .push(serde_json::json!({"what":"package","package":"sample"}));
    assert_eq!(sdk_needs(&r, Platform::Macos, &j), needs(&["runtime"], &[]));
}
/// A missing-SDK result is retried on another builder that advertises the key; not
/// on the one that failed, nor on one that does not report its keys, and not for
/// another not-run reason.
#[test]
fn a_missing_sdk_result_is_rerouted_to_a_compatible_builder() {
    let stale = builder("worker_a", 0, Some(&["hgraph-sdks"]));
    let worker_b = builder("worker_b", 2, Some(&["hgraph-sdks"]));
    let legacy = builder("legacy", 0, None);
    let done = not_run("worker_a", &missing_sdk_reason("hgraph-sdks"));
    let all = [stale.clone(), worker_b.clone(), legacy.clone()];
    let none = SdkNeeds::default();
    assert_eq!(
        reroute(&all, &recipe(), &done, Platform::Macos, None, &none).map(|b| b.label),
        Some("worker_b".into())
    );
    assert!(
        reroute(
            &[stale.clone(), legacy],
            &recipe(),
            &done,
            Platform::Macos,
            None,
            &none
        )
        .is_none()
    );
    let other = not_run("worker_a", "needs tool:cmake: not on PATH");
    assert!(reroute(&all, &recipe(), &other, Platform::Macos, None, &none).is_none());
    let mut passed = done.clone();
    passed.status = BuildStatus::Pass;
    assert!(reroute(&all, &recipe(), &passed, Platform::Macos, None, &none).is_none());
}

/// hgl-ai#1690 r22: path-gated steps need A, B and C; the build selected A and B and
/// lacked B. The retry needs A and B: not the faster spare with B and C, but the
/// builder with A and B.
#[test]
fn the_retry_needs_every_key_the_build_selected() {
    use crate::build::StepSelection;
    let r = Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "a"
run = "true"
paths = ["a/**"]
needs = ["sdk:a"]
[[step]]
name = "b"
run = "true"
paths = ["b/**"]
needs = ["sdk:b"]
[[step]]
name = "c"
run = "true"
paths = ["c/**"]
needs = ["sdk:c"]
"#,
    )
    .unwrap();
    let mut done = not_run("warm", &missing_sdk_reason("b"));
    done.steps.clear();
    let mut a = StepSummary::new("a", StepStatus::Pass);
    a.selection = Some(StepSelection::Matched);
    let mut b = StepSummary::new("b", StepStatus::NotRun);
    b.selection = Some(StepSelection::Matched);
    b.reason = Some(missing_sdk_reason("b"));
    let mut c = StepSummary::new("c", StepStatus::Skipped);
    c.selection = Some(StepSelection::Unrelated);
    done.steps = vec![a, b, c];
    assert_eq!(summary_sdk_needs(&r, &done), keys(&["a", "b"]));
    let soft = needs(&[], &["a", "b", "c"]);
    let builders = [
        builder("warm", 0, Some(&["a", "c"])),
        builder("spare", 0, Some(&["b", "c"])),
        builder("third", 3, Some(&["a", "b"])),
    ];
    assert_eq!(
        reroute(&builders, &r, &done, Platform::Macos, None, &soft).map(|b| b.label),
        Some("third".into())
    );
    assert_eq!(
        retry_needs(&soft, &summary_sdk_needs(&r, &done)),
        needs(&["a", "b"], &["c"])
    );
}

/// r22: an earlier step's missing tool does not hide a later step's missing SDK.
#[test]
fn every_not_run_step_is_read_for_a_missing_sdk() {
    let mut done = not_run("warm", "needs tool:cmake: not on PATH");
    let mut later = StepSummary::new("later", StepStatus::NotRun);
    later.reason = Some(missing_sdk_reason("hgraph-sdks"));
    done.steps.push(later);
    assert_eq!(
        done.not_run_reason().as_deref(),
        Some("needs tool:cmake: not on PATH")
    );
    assert_eq!(summary_missing_sdks(&done), keys(&["hgraph-sdks"]));
}

/// Builders advertise key names only; older records without them still parse.
#[test]
fn builder_records_carry_sdk_key_names() {
    let b = builder("worker_b", 0, Some(&["hgraph-sdks"]));
    let json = serde_json::to_value(&b).unwrap();
    assert_eq!(json["sdks"], serde_json::json!(["hgraph-sdks"]));
    let legacy = builder("legacy", 0, None);
    let json = serde_json::to_value(&legacy).unwrap();
    assert!(json.get("sdks").is_none());
    let back: BuilderRecord = serde_json::from_value(json).unwrap();
    assert_eq!(back.sdks, None);
}
#[test]
fn explicit_jobs_ignore_paths_and_never_give_a_gate_verdict() {
    let recipe = Recipe::parse(
        r#"
repo = "demo"
[[step]]
name = "integration"
on = ["nightly", "release"]
paths = ["src/**"]
needs = ["sdk:suite"]
run = "true"
[[step]]
name = "unit"
needs = ["sdk:unit"]
run = "true"
"#,
    )
    .unwrap();
    let b = builder("test", 0, None);
    let mut j = job();
    let hard = |j: &Plan| sdk_needs(&recipe, b.platform, j).hard;
    assert_eq!(hard(&j), keys(&["unit"]));
    for trigger in [Trigger::Nightly, Trigger::ReleaseTag] {
        let body = serde_json::json!({"purpose":"iterate","worktree_trigger":trigger});
        j.trigger = crate::request::trigger(&body);
        assert_eq!(hard(&j), keys(&["suite", "unit"]));
        assert_eq!(crate::request::handoff(&body), None);
    }
    let body = serde_json::json!({"purpose":"iterate","issue":42,"steps":["integration"],"worktree_trigger":"manual"});
    j.trigger = crate::request::trigger(&body);
    j.steps = serde_json::from_value(body["steps"].clone()).unwrap();
    assert_eq!(hard(&j), keys(&["suite"]));
    assert_eq!(crate::request::handoff(&body), None);
}

/// hgl-ai#2913: an unbased iteration skips a strict base marker on the lane,
/// so placement requires none of its SDKs. A fallback step still runs.
#[test]
fn an_unbased_iteration_needs_no_sdk_of_a_strict_comparison() {
    let r = Recipe::parse(
        "repo='demo'\n\
         [[step]]\nname='compare'\nrun='true'\nneeds=['sdk:strict']\nenv={HGL_AI_REQUIRES_BASE='1'}\n\
         [[step]]\nname='fallback'\nrun='true'\nneeds=['sdk:loose']\nenv={HGL_AI_REQUIRES_BASE='fallback'}\n",
    )
    .unwrap();
    let mut j = Plan {
        trigger: Trigger::PullRequest {
            base: None,
            full: false,
        },
        unbased: true,
        ..Default::default()
    };
    assert_eq!(sdk_needs(&r, Platform::Linux, &j), needs(&["loose"], &[]));
    j.unbased = false;
    assert_eq!(
        sdk_needs(&r, Platform::Linux, &j),
        needs(&["loose", "strict"], &[])
    );
}

/// hgl-ai#2913: placement skips a strict comparison like the lane. A host
/// where only that step applies runs nothing, and its missing tool does
/// not reject a host that runs the rest.
#[test]
fn an_unbased_iteration_places_by_the_steps_that_run() {
    let r = Recipe::parse(
        "repo='demo'\n\
         [[step]]\nname='compare'\nrun='true'\nneeds=['sdk:strict','tool:cmake']\nplatforms=['linux']\nenv={HGL_AI_REQUIRES_BASE='1'}\n\
         [[step]]\nname='fallback'\nrun='true'\nplatforms=['macos']\nenv={HGL_AI_REQUIRES_BASE='fallback'}\n",
    )
    .unwrap();
    let mut j = Plan {
        trigger: Trigger::PullRequest {
            base: None,
            full: false,
        },
        unbased: true,
        ..Default::default()
    };
    let mut linux = builder("a", 0, Some(&[]));
    linux.platform = Platform::Linux;
    let mac = builder("b", 1, Some(&[]));
    assert_eq!(mac.platform, Platform::Macos);
    let lanes = [linux.clone(), mac];
    // Linux would skip its only step and pass with nothing run.
    assert!(!runnable(&r, &j, &linux));
    assert_eq!(
        least_loaded(&lanes, &r, &j, None).map(|b| b.platform),
        Some(Platform::Macos)
    );
    // With the guard running, Linux runs it (its SDK decides coverage).
    j.unbased = false;
    assert!(runnable(&r, &j, &linux));

    // A mixed plan: the host lacks only the strict step's tool.
    let mixed = Recipe::parse(
        "repo='demo'\n\
         [[step]]\nname='compare'\nrun='true'\nneeds=['tool:cmake']\nenv={HGL_AI_REQUIRES_BASE='1'}\n\
         [[step]]\nname='ordinary'\nrun='true'\n",
    )
    .unwrap();
    let mut lacking = builder("c", 0, Some(&[]));
    lacking.missing_toolchains.insert("cmake".into());
    assert!(!can_serve(&mixed, &j, &lacking));
    j.unbased = true;
    assert!(can_serve(&mixed, &j, &lacking));
    assert_eq!(
        least_loaded(std::slice::from_ref(&lacking), &mixed, &j, None).map(|b| b.label.clone()),
        Some("c".into())
    );
}

#[test]
fn kept_repository_placement_accounts_for_the_possible_release_cut() {
    let recipe = Recipe::parse(
        r#"
repo="demo"
unit="repository"
[[step]]
name="compile"
run="cargo test --no-run --message-format=json"
parser="cargo"
[[step]]
name="night"
run="cargo check"
on=["nightly"]
needs=["sdk:extra","tool:cmake"]
"#,
    )
    .unwrap();
    let mut request = serde_json::json!({"purpose":"gate","unit":"repository","full":true,"compile_only":{"keep":{},"quick_steps":["night"]}});
    let mut selected = recipe.clone();
    assert!(
        crate::lane::compile::select(&mut selected, &request, Platform::Macos, None, false)
            .unwrap()
            .is_none()
    );
    let plan = Plan {
        trigger: crate::request::trigger(&request),
        purpose: "gate".into(),
        ..Default::default()
    };
    let mut no_tool = builder("no-tool", 0, Some(&["extra"]));
    no_tool.missing_toolchains.insert("cmake".into());
    let no_sdk = builder("no-sdk", 0, Some(&[]));
    let capable = builder("capable", 2, Some(&["extra"]));
    assert!(!runnable(&selected, &plan, &no_tool));
    assert!(!can_serve(&selected, &plan, &no_sdk));
    assert!(eligible(&selected, &plan, &capable));

    // Both plans succeed. Only a release cut needs the nightly producer.
    let mut conditional = recipe;
    conditional.steps[1].parser = crate::ParserKind::Cargo;
    request["compile_only"]["quick_steps"] = serde_json::json!([]);
    conditional.steps[1].run = crate::recipe::Run::One("cargo build".into());
    let mut pr_only = no_sdk.clone();
    pr_only.missing_toolchains.insert("cmake".into());
    let choose = |r: &mut Recipe, cut| {
        crate::lane::compile::select(r, &request, Platform::Macos, cut, false).unwrap()
    };
    let mut pr = conditional.clone();
    let night = choose(&mut pr, None).unwrap();
    assert!(eligible(&pr, &plan, &pr_only));
    assert!(!can_serve(&night, &plan, &pr_only));
    assert!(eligible(&night, &plan, &capable));
    for cut in [false, true] {
        let mut exact = conditional.clone();
        assert!(choose(&mut exact, Some(cut)).is_none());
        assert_eq!(can_serve(&exact, &plan, &no_tool), !cut);
        assert_eq!(can_serve(&exact, &plan, &no_sdk), !cut);
        assert!(eligible(&exact, &plan, &capable));
    }

    // On a PR the unreviewed nightly producer is only a skipped row.
    conditional.steps[1].run = crate::recipe::Run::One("unreviewed".into());
    assert!(choose(&mut conditional, None).is_none());
    assert_eq!(conditional.steps.len(), 1);
    assert!(can_serve(&conditional, &plan, &no_sdk));
}
