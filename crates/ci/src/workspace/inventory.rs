//! Audit each recipe invocation separately. Cargo identifies harnesses and their
//! resolved features. Libtest identifies cases, including doctests and ignores.
mod commands;
pub(crate) mod schedule;

use super::Artifact;
use crate::select::child;
use anyhow::{Context, Result, bail, ensure};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    io::{Read, Seek},
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Args)]
pub(crate) struct Options {
    /// Save a discovery snapshot without running tests. Never certifies execution.
    #[arg(long)]
    list_only: bool,
    /// Compare with a full discovery snapshot from the pre-migration checkout.
    #[arg(long)]
    before: Option<PathBuf>,
    /// Archive uncovered legacy cases so the destination must account for them.
    #[arg(long, requires = "list_only", conflicts_with = "before")]
    baseline: bool,
    /// Admit new tests once each. Existing names must still preserve parity.
    #[arg(long, requires = "before")]
    allow_new_tests: bool,
    /// Write the sorted, machine-readable inventory here.
    output: PathBuf,
}

#[derive(Deserialize)]
struct Recipe {
    step: Vec<Step>,
}

#[derive(Deserialize)]
struct Step {
    name: String,
    run: String,
    platforms: Vec<String>,
    on: Option<Vec<String>>,
    paths: Option<Vec<String>>,
    #[serde(default)]
    needs: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq, PartialOrd, Ord)]
struct Case {
    platform: String,
    step: String,
    layout: String,
    profile: String,
    package: String,
    target: String,
    features: Vec<String>,
    name: String,
}

#[derive(Debug, Deserialize, Serialize)]
struct Row {
    #[serde(flatten)]
    case: Case,
    tier: String,
    outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

type Cases = BTreeMap<Case, String>;
type Identity<'a> = (&'a str, &'a str, &'a str, &'a str);

impl Case {
    // The workspace feature build is a census, not a second destination
    // for every unit test compiled into an integration harness.
    fn identity(&self) -> Identity<'_> {
        (&self.platform, &self.package, &self.target, &self.name)
    }

    fn previous(&self) -> Option<Self> {
        if !self.features.iter().any(|s| s == "integration-tests") {
            return None;
        }
        let mut old = self.clone();
        old.features.retain(|s| s != "integration-tests");
        old.step = "test".into();
        Some(old)
    }
}

fn compare(before: &[Row], after: &[Row], allow_new: bool) -> Result<()> {
    ensure!(!before.is_empty(), "empty base inventory");
    let mut pending: BTreeMap<_, _> = before.iter().map(|r| (r.case.clone(), r)).collect();
    ensure!(pending.len() == before.len(), "duplicate base selection");
    let known: BTreeSet<_> = before.iter().map(|r| r.case.identity()).collect();
    let mut additions = BTreeSet::new();
    let mut moved = 0;
    let mut scheduled = 0;
    // First retain the original invocations. A case may already have run
    // in both tiers, in which case the retained fixture covers the move.
    let mut extra = vec![];
    let check = |old: &Row, new: &Row| -> Result<()> {
        ensure!(
            new.outcome != "excluded" || old.outcome == "excluded",
            "new exclusion {:?}",
            new.case
        );
        ensure!(
            old.outcome != "passed" || new.outcome == "passed",
            "lost execution {:?}",
            new.case
        );
        Ok(())
    };
    for row in after {
        if let Some(old) = pending.remove(&row.case) {
            check(old, row)?;
        } else {
            extra.push(row);
        }
    }
    for row in after
        .iter()
        .filter(|r| matches!(r.tier.as_str(), "integration" | "manual"))
    {
        if let Some(key) = row.case.previous()
            && let Some(old) = pending.remove(&key)
        {
            check(old, row)?;
            moved += 1;
            extra.retain(|r| r.case != row.case);
        }
    }
    for row in extra {
        let mut old_key = row.case.clone();
        old_key.step = "unscheduled".into();
        if let Some(old) = pending.remove(&old_key) {
            check(old, row)?;
            scheduled += 1;
            continue;
        }
        ensure!(
            allow_new
                && !known.contains(&row.case.identity())
                && additions.insert(row.case.identity()),
            "unexpected or repeated selection {:?}",
            row.case
        );
    }
    eprintln!(
        "{} base selections, {moved} moved, {scheduled} newly scheduled, {} new tests, {} missing",
        before.len(),
        additions.len(),
        pending.len()
    );
    ensure!(
        pending.is_empty(),
        "missing selection {:?}",
        pending.keys().next()
    );
    Ok(())
}

fn check_tool(name: &str) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let path = env::var_os("PATH").context("missing PATH")?;
    ensure!(
        env::split_paths(&path).any(|p| p
            .join(name)
            .metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)),
        "missing tool {name}"
    );
    Ok(())
}

fn capture(command: &mut Command) -> Result<String> {
    // Cargo writes harness boundaries to stderr, libtest writes cases to stdout.
    let mut log = tempfile::tempfile()?;
    let status = command
        .stdout(log.try_clone()?)
        .stderr(log.try_clone()?)
        .status()
        .with_context(|| format!("start {:?}", command.get_program()))?;
    log.rewind()?;
    let mut text = String::new();
    log.read_to_string(&mut text)?;
    if !status.success() {
        for line in text
            .lines()
            .filter(|line| line.contains("FAILED") || line.starts_with("error"))
            .take(12)
        {
            eprintln!("{line}");
        }
        bail!("{:?} exited with {status}", command.get_program());
    }
    Ok(text)
}

fn insert(cases: &mut Cases, case: Case, outcome: &str) -> Result<()> {
    ensure!(!case.name.is_empty(), "empty test name");
    ensure!(
        cases.insert(case.clone(), outcome.into()).is_none(),
        "duplicate {case:?}"
    );
    Ok(())
}

fn parse(text: &str, template: &Case, list: bool) -> Result<Cases> {
    let mut targets = BTreeMap::new();
    let mut cases = Cases::new();
    let mut harness: Option<Case> = None;
    let mut count = 0;
    let mut summaries = 0;
    let mut complete = false;
    let mut output_of = None;
    for line in text.lines() {
        if line.starts_with("{\"reason\":\"compiler-artifact\"") {
            let a: Artifact = serde_json::from_str(line)?;
            let mut case = template.clone();
            let (path, id) = a.package_id.rsplit_once('#').context("Cargo package ID")?;
            case.package = match id.split_once('@') {
                Some((name, _)) => name,
                None => path.rsplit('/').next().context("package directory")?,
            }
            .into();
            case.features = a.features;
            case.features.sort();
            if a.target.doctest {
                case.target = format!("doc:{}", a.target.name);
                targets.insert(case.target.clone(), case.clone());
            }
            if a.profile.test
                && let Some(path) = a.executable
            {
                case.target = format!("{}:{}", a.target.kind[0], a.target.name);
                if let Ok(relative) = path.strip_prefix(env::current_dir()?) {
                    targets.insert(relative.display().to_string(), case.clone());
                }
                targets.insert(path.display().to_string(), case);
            }
            continue;
        }
        if !list {
            if let Some(name) = line
                .strip_prefix("---- ")
                .and_then(|s| s.strip_suffix(" stdout ----"))
            {
                output_of = Some(name);
            }
            if re!(r"(?i)(?:^|[ :])skipped[:,]").is_match(line) {
                let mut skipped = harness.clone().context("unattributed skip")?;
                skipped.name = output_of.context("missing test name for skip")?.into();
                *cases.get_mut(&skipped).context("skip for unknown test")? = "ignored".to_string();
            }
        }
        let header = line.trim_start();
        let key = if let Some(value) = header.strip_prefix("Running ") {
            Some(
                value
                    .rsplit_once(" (")
                    .context("missing harness path")?
                    .1
                    .trim_end_matches(')')
                    .to_owned(),
            )
        } else {
            header
                .strip_prefix("Doc-tests ")
                .map(|name| format!("doc:{name}"))
        };
        if let Some(key) = key {
            ensure!(
                harness.is_none() || complete,
                "unfinished harness {harness:?}"
            );
            complete = false;
            harness = Some(
                targets
                    .get(&key)
                    .with_context(|| format!("unknown harness {key}"))?
                    .clone(),
            );
            count = 0;
            output_of = None;
            continue;
        }
        let Some(case) = &harness else { continue };
        if !list && re!(r"^running \d+ tests?$").is_match(line) {
            complete = false;
            output_of = None;
            continue;
        }
        let summary = if list {
            re!(r"^(\d+) tests?, 0 benchmarks?$")
                .captures(line)
                .map(|c| c[1].parse::<usize>().unwrap())
        } else {
            re!(r"^test result: ok\. (\d+) passed; 0 failed; (\d+) ignored; 0 measured;")
                .captures(line)
                .map(|c| c[1].parse::<usize>().unwrap() + c[2].parse::<usize>().unwrap())
        };
        if let Some(n) = summary {
            ensure!(n == count, "{case:?}: summary {n}, observed {count}");
            summaries += 1;
            // Rustdoc reports merged examples and compile-fail examples in
            // separate libtest batches under the same Cargo header.
            complete = true;
            count = 0;
            if !case.target.starts_with("doc:") {
                harness = None;
            }
            continue;
        }
        let (name, status) = if list {
            let Some(name) = line.strip_suffix(": test") else {
                continue;
            };
            (name, "listed")
        } else if let Some((name, status)) = line
            .strip_prefix("test ")
            .and_then(|s| s.rsplit_once(" ... "))
        {
            let name = if case.target.starts_with("doc:") {
                name.strip_suffix(" - compile fail").unwrap_or(name)
            } else {
                name.strip_suffix(" - should panic").unwrap_or(name)
            };
            (name, status)
        } else {
            continue;
        };
        insert(
            &mut cases,
            Case {
                name: name.into(),
                ..case.clone()
            },
            status,
        )?;
        count += 1;
        complete = false;
    }
    ensure!(
        complete && summaries > 0,
        "missing libtest summary {harness:?}"
    );
    ensure!(
        !cases.is_empty() || template.step == "ignored",
        "empty test selection"
    );
    Ok(cases)
}

fn exclusion(c: &Case) -> Option<&'static str> {
    let name = c.name.rsplit("::").next()?;
    match (c.package.as_str(), name) {
        (
            "hgl-ai-tree",
            "removal_uses_rootless_podman_for_subordinate_uid_storage"
            | "deep_rename_retries_for_subordinate_parent_or_child",
        ) => Some("native rootless Podman and subordinate UIDs"),
        (
            "hgl-ai-release",
            "coordinator_token_cannot_update_main_or_a_candidate"
            | "one_release_pass_against_the_scratch_repository",
        ) => Some("owner-provisioned release scratch repository"),
        (
            "hgl-ai-gh",
            "live_forgejo_reads_agree_with_git"
            | "live_forgejo_fleet_reads_agree_with_git_and_counts",
        ) => Some("manual Forgejo profile and matching repositories"),
        ("hgl-ai-build", _) if c.platform == "macos" && c.target == "test:takeover" => {
            Some("native builder account outside Seatbelt, automated on Linux")
        }
        ("hgl-ai-build", _)
            if c.target == "lib:hgl_ai_build"
                && c.name
                    == "exec::local::ccache::tests::cross_job_objects_follow_compiler_inputs"
                || c.target == "test:jobs"
                    && c.name == "a_pinned_build_cannot_seed_the_next_active_build" =>
        {
            Some("pinned platform archive in HGL_AI_TEST_CCACHE_ARCHIVE and a C++ compiler")
        }
        (
            "hgl-ai-build",
            "apple_paths_depfiles_and_forced_includes" | "apple_forwarding_and_response_files",
        ) if c.platform == "macos" && c.name.starts_with("exec::local::ccache::tests::") => {
            Some("Apple Clang at /usr/bin/clang++")
        }
        (
            "hgl-ai-build",
            "limit_kills_only_the_over_budget_tree"
            | "sibling_failure_stops_and_drains_the_other_tree"
            | "cleanup_observes_stop_deadline_and_worker_rss"
            | "takeover_recovers_the_profile_after_its_leader_exited",
        ) if c.platform == "macos" && c.name.starts_with("exec::launch::profiles::tests::") => {
            Some("native unconfined macOS builder account")
        }
        ("hgl-ai", _)
            if c.platform == "macos"
                && matches!(
                    c.target.as_str(),
                    "test:forge_reads_live" | "test:forge_restore_gate_live"
                ) =>
        {
            Some("Linux Forgejo rehearsal")
        }
        ("hgl-ai-install", _)
            if c.platform == "macos"
                && matches!(
                    c.target.as_str(),
                    "test:forge_live" | "test:forge_backup_live"
                ) =>
        {
            Some("Linux Forgejo installation and restore drill")
        }
        ("hgl-ai-gh", _)
            if c.platform == "macos"
                && c.name.starts_with("forge::tests::forgejo_live_write::") =>
        {
            Some("Linux Forgejo write rehearsal")
        }
        ("hgl-ai-seats", "codex_profile_live") => Some("manual Codex login and Git"),
        ("hgl-ai-seats", "the_portable_listing_finds_a_group_and_a_lock_holder")
            if c.step != "unscheduled" && !c.step.starts_with("bridge-integration-") =>
        {
            Some("explicit --ignored in bridge-integration")
        }
        (
            "hgl-ai-build",
            "two_uid_acceptance_in_a_rootless_container"
            | "separate_builder_user_fetches_seat_snapshot_read_only",
        ) => Some("manual two-UID Podman namespace"),
        (
            "hgl-ai-build",
            "an_unpinned_checkout_runs_on_the_host_default_copied_into_a_fresh_root"
            | "an_unpinned_checkout_runs_on_the_configured_default_in_a_fresh_root"
            | "a_takeover_during_an_install_provisions_another_root"
            | "a_cut_off_fetch_leaves_its_late_write_in_the_replaced_root"
            | "a_configured_default_serves_without_a_host_default"
            | "a_profiled_lane_that_builds_no_rust_serves"
            | "fetch_profile_contains_hostile_npm_config_and_git_prepare"
            | "profiled_step_reads_only_its_seed",
        ) => Some("native builder account outside Seatbelt"),
        (
            "hgl-ai-cap",
            "fallback_watchdog_kills_a_tree_over_the_cap"
            | "without_the_address_limit_only_the_watchdog_limits",
        ) if c.platform == "macos" => Some("over-cap probes run on Linux"),
        ("hgl-ai-cap", "fallback_limits_one_process") if c.platform == "macos" => {
            Some("macOS does not enforce RLIMIT_AS")
        }
        (
            "hgl-ai-cap",
            "scope_kills_a_command_over_the_cap"
            | "a_cap_inside_a_turn_slice_is_held_to_the_turn_limit"
            | "a_turn_slice_is_named_to_its_command_and_removed"
            | "a_dead_bridges_turn_slice_is_removed",
        ) if c.platform == "macos" => Some("Linux systemd scope"),
        ("hgl-ai", "a_cap_inside_a_turn_is_held_to_the_turn_cap") if c.platform == "macos" => {
            Some("Linux systemd scope")
        }
        ("hgl-ai", "seat_submits_a_recipe_build_under_its_profile") if c.platform == "linux" => {
            Some("macOS Seatbelt")
        }
        _ => None,
    }
}

fn reconcile(expected: Cases, mut actual: Option<Cases>) -> Result<Vec<Row>> {
    let mut rows = vec![];
    for (case, _) in expected {
        let reason = exclusion(&case);
        let outcome = match &mut actual {
            None => "listed",
            Some(results) => {
                let result = results
                    .remove(&case)
                    .with_context(|| format!("missing result {case:?}"))?;
                if result == "deferred" {
                    "deferred"
                } else if result == "ok" {
                    "passed"
                } else if reason.is_some() && result.starts_with("ignored") {
                    "excluded"
                } else {
                    bail!("unexpected result {case:?}: {result}");
                }
            }
        };
        let tier = match case.step.as_str() {
            "test" | "web" | "release-profile-override-integration" => "merge",
            _ => "integration",
        };
        rows.push(Row {
            case,
            tier: tier.into(),
            outcome: outcome.into(),
            reason: reason.filter(|_| outcome == "excluded").map(str::to_owned),
        });
    }
    if let Some(results) = actual {
        ensure!(
            results.is_empty(),
            "unexpected result {:?}",
            results.keys().next()
        );
    }
    Ok(rows)
}

fn cargo_test(line: &str) -> Option<(&str, &str)> {
    let command = re!(r"\bcargo[ \t]+test\b").find(line)?;
    Some((&line[..command.start()], &line[command.end()..]))
}

fn rust_args(line: &str) -> Result<(&str, String)> {
    let (prefix, args) = cargo_test(line).context("cargo test")?;
    ensure!(
        args.starts_with([' ', '\t']),
        "ambiguous cargo test invocation"
    );
    // Match roles-fixtures-integration's shell expansion and four-thread cap.
    let threads = env::var("RUST_TEST_THREADS")
        .ok()
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(4)
        .min(4);
    let args = args
        .replace("$selection_env", "--test selection_env")
        .replace(r#""$threads""#, &threads.to_string());
    Ok((prefix, args))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Execute,
    Inventory,
    Schedule,
}

fn rust(step: &Step, line: &str, mode: Mode) -> Result<Vec<Row>> {
    let (prefix, args) = rust_args(line)?;
    let args: Vec<_> = args
        .split_whitespace()
        .filter(|s| !s.starts_with("--message-format="))
        .collect();
    let layout = if prefix.contains("CARGO_TARGET_DIR=target") {
        "checkout"
    } else if prefix.contains("GIT_CONFIG_SYSTEM=") {
        "safe-directory"
    } else {
        "default"
    };
    let template = Case {
        platform: env::consts::OS.into(),
        step: step.name.clone(),
        layout: layout.into(),
        profile: if args.contains(&"--release") {
            "release"
        } else {
            "test"
        }
        .into(),
        package: String::new(),
        target: String::new(),
        features: vec![],
        name: String::new(),
    };
    let mut config = None;
    if layout == "safe-directory" {
        let file = tempfile::NamedTempFile::new()?;
        fs::write(file.path(), "[safe]\n\tdirectory = *\n")?;
        config = Some(file);
    }
    let execute = |list, ignored| -> Result<Cases> {
        let mut cmd = child("cargo");
        cmd.envs(&step.env).env("CARGO_TERM_COLOR", "never");
        if layout == "checkout" {
            cmd.env("CARGO_TARGET_DIR", "target")
                .env("CARGO_BUILD_BUILD_DIR", "target");
        }
        if let Some(file) = &config {
            cmd.env("GIT_CONFIG_SYSTEM", file.path());
        }
        if cfg!(target_os = "linux") {
            cmd.env("HGL_AI_OOM_TESTS", "1");
        }
        cmd.args(["test", "--message-format=json"]).args(&args);
        if !args.contains(&"--") {
            cmd.arg("--");
        }
        if list {
            cmd.arg("--list");
            if ignored {
                cmd.arg("--ignored");
            }
        } else if !args.contains(&"--show-output") {
            cmd.arg("--show-output");
        }
        let log = capture(&mut cmd)?;
        if ignored {
            let mut ignored = template.clone();
            ignored.step = "ignored".into();
            parse(&log, &ignored, list)
        } else {
            parse(&log, &template, list)
        }
    };
    let mut expected = execute(true, false)?;
    if mode == Mode::Schedule && !args.contains(&"--ignored") {
        let ignored = execute(true, true)?;
        let names: BTreeSet<_> = ignored.keys().map(Case::identity).collect();
        expected.retain(|c, _| !names.contains(&c.identity()));
        ensure!(!expected.is_empty(), "empty runnable test selection");
    }
    check_filters(&step.name, env::consts::OS, &args, &expected)?;
    let mut rows = reconcile(
        expected,
        (mode == Mode::Execute)
            .then(|| execute(false, false))
            .transpose()?,
    )?;
    if mode != Mode::Execute && args.contains(&"--ignored") {
        for r in &mut rows {
            r.outcome = "explicit".into();
        }
    }
    Ok(rows)
}

fn check_filters(step: &str, platform: &str, args: &[&str], expected: &Cases) -> Result<()> {
    for pair in args.windows(2) {
        if matches!(pair[0], "--test" | "--bin") {
            let target = format!("{}:{}", &pair[0][2..], pair[1]);
            ensure!(
                expected.keys().any(|c| c.target == target),
                "empty target {target}"
            );
        }
    }
    let mut value = false;
    for &arg in args {
        if value {
            value = false;
            continue;
        }
        if matches!(arg, "-p" | "--features" | "--test" | "--bin" | "--skip") {
            value = true;
            continue;
        }
        if arg.starts_with('-') {
            continue;
        }
        // The contention case is Linux-only in the shared build-signal invocation.
        if platform == "macos"
            && step == "build-signal-integration"
            && args.windows(2).any(|p| p == ["-p", "hgl-ai"])
            && args.windows(2).any(|p| p == ["--test", "build_cli"])
            && args.contains(&"--exact")
            && args.contains(&"turn_term_preserves_an_earlier_failure")
            && arg == "turn_term_preserves_an_earlier_failure_under_contention"
        {
            continue;
        }
        // The real git and service-socket cases are Linux-only in the shared install fixtures.
        if platform == "macos"
            && step == "process-fixtures-integration"
            && args.windows(2).any(|p| p == ["-p", "hgl-ai-install"])
            && matches!(
                arg,
                "host::deploy::tests::git_refuses_a_redirect"
                    | "service::standby::only_the_configured_uid"
            )
        {
            continue;
        }
        ensure!(
            expected.keys().any(|c| if args.contains(&"--exact") {
                c.name == arg
            } else {
                c.name.contains(arg)
            }),
            "empty filter {arg}"
        );
    }
    Ok(())
}

fn web(list_only: bool) -> Result<Vec<Row>> {
    let root = Path::new("crates/console/web").canonicalize()?;
    let vitest = root.join("node_modules/.bin/vitest");
    let run = |args: &[&str]| -> Result<Vec<u8>> {
        let mut cmd = child(&vitest);
        cmd.current_dir(&root)
            .env_remove("HGL_AI_LIVE_WS")
            .env_remove("HGL_AI_LIVE_SEED")
            .args(args);
        let output = cmd.output()?;
        ensure!(output.status.success(), "vitest {args:?} failed");
        Ok(output.stdout)
    };
    let case = |file: &Value, name: String| -> Result<Case> {
        Ok(Case {
            platform: env::consts::OS.into(),
            step: "web".into(),
            layout: "default".into(),
            profile: "test".into(),
            package: "hgl-ai-console-web".into(),
            target: Path::new(file.as_str().context("web file")?)
                .strip_prefix(&root)?
                .display()
                .to_string(),
            features: vec![],
            name,
        })
    };
    let mut expected = Cases::new();
    let mut viewer = case(
        &Value::String(root.join("src/hub.live.test.ts").display().to_string()),
        "the page against a live hub > watches every source as the viewer, refused nothing".into(),
    )?;
    viewer.step = "install-hub-integration".into();
    viewer.layout = "users_live".into();
    insert(&mut expected, viewer.clone(), "listed")?;
    for item in serde_json::from_slice::<Value>(&run(&["list", "--json"])?)?
        .as_array()
        .context("Vitest list")?
    {
        insert(
            &mut expected,
            case(
                &item["file"],
                item["name"].as_str().context("web name")?.into(),
            )?,
            "listed",
        )?;
    }
    ensure!(expected.len() > 1, "empty web selection");
    let mut actual = Cases::new();
    if !list_only {
        // Vitest writes JSON reports to a file by default. Use a fresh
        // destination so a previous run cannot satisfy this one.
        let report = tempfile::NamedTempFile::new()?;
        run(&[
            "run",
            "--reporter=json",
            &format!("--outputFile={}", report.path().display()),
        ])?;
        let result: Value = serde_json::from_slice(&fs::read(report.path())?)?;
        for file in result["testResults"].as_array().context("web results")? {
            for test in file["assertionResults"]
                .as_array()
                .context("web assertions")?
            {
                let mut path: Vec<String> = serde_json::from_value(test["ancestorTitles"].clone())?;
                path.push(test["title"].as_str().context("title")?.into());
                let key = case(&file["name"], path.join(" > "))?;
                if key.target == "src/hub.live.test.ts" && test["status"] == "skipped" {
                    // The Rust harness checks that this one Vitest case passed.
                    ensure!(key.name == viewer.name, "unexpected live test {key:?}");
                    insert(&mut actual, viewer.clone(), "deferred")?;
                    continue;
                }
                ensure!(
                    test["status"] == "passed",
                    "web test failed or skipped {key:?}"
                );
                insert(&mut actual, key, "ok")?;
            }
        }
    }
    reconcile(expected, (!list_only).then_some(actual))
}

fn workspace(step: &Step, list_only: bool) -> Result<Vec<Row>> {
    step.invocations()?;
    let root = env::current_dir()?;
    let mut build = vec![];
    let discovery = super::discover(&root, true, &mut build)?.context("workspace build failed")?;
    let template = template("test");
    let run = |args: &[&str]| -> Result<Cases> {
        let mut log = build.clone();
        ensure!(
            super::execute(&root, &discovery, args, &mut log)?,
            "workspace harness failed"
        );
        parse(
            std::str::from_utf8(&log)?,
            &template,
            args.contains(&"--list"),
        )
    };
    let expected = run(&["--list"])?;
    reconcile(
        expected,
        (!list_only).then(|| run(&["--show-output"])).transpose()?,
    )
}

fn template(step: &str) -> Case {
    Case {
        platform: env::consts::OS.into(),
        step: step.into(),
        layout: "default".into(),
        profile: "test".into(),
        package: String::new(),
        target: String::new(),
        features: vec![],
        name: String::new(),
    }
}

fn census(integration: bool, ignored: bool) -> Result<Cases> {
    let mut command = super::cargo_tests();
    command.args(["--message-format=json", "--color", "never"]);
    if integration {
        command.args(["--features", "integration-tests"]);
    }
    command.args(["--", "--list"]);
    if ignored {
        command.arg("--ignored");
    }
    parse(
        &capture(&mut command)?,
        &template(if ignored { "ignored" } else { "unscheduled" }),
        true,
    )
}

fn account(rows: &mut Vec<Row>, compiled: Cases, baseline: bool) -> Result<()> {
    let selected: BTreeSet<_> = rows.iter().map(|r| r.case.identity()).collect();
    let mut missing = vec![];
    let mut unscheduled = vec![];
    for (mut case, _) in compiled {
        if selected.contains(&case.identity()) {
            continue;
        }
        let reason = exclusion(&case);
        if reason.is_some() {
            case.step = "manual".into();
        } else if !baseline {
            // Name every miss so one run lists the whole repair.
            unscheduled.push(format!("unscheduled compiled case {case:?}"));
            continue;
        }
        missing.push(Row {
            case,
            tier: if reason.is_some() {
                "manual"
            } else {
                "unscheduled"
            }
            .into(),
            outcome: if reason.is_some() {
                "excluded"
            } else {
                "unscheduled"
            }
            .into(),
            reason: reason.map(str::to_owned),
        });
    }
    if !unscheduled.is_empty() {
        bail!(
            "{} unscheduled compiled cases:\n{}",
            unscheduled.len(),
            unscheduled.join("\n")
        );
    }
    rows.extend(missing);
    Ok(())
}

fn mark_ignored(rows: &mut [Row], ignored: &Cases, integration: bool) -> Result<()> {
    let names: BTreeSet<_> = ignored.keys().map(Case::identity).collect();
    for row in rows.iter_mut().filter(|r| {
        r.outcome == "listed"
            && r.case.features.iter().any(|f| f == "integration-tests") == integration
    }) {
        if names.contains(&row.case.identity()) {
            let why = exclusion(&row.case)
                .with_context(|| format!("unexpected ignore {:?}", row.case))?;
            row.outcome = "excluded".into();
            row.reason = Some(why.into());
        }
    }
    Ok(())
}

/// Steps of the recipe that are not Rust test steps (hgl-ai#2169). The audit
/// stops here: a test command written inside one of them is not read. Every
/// other step of the platform must pass `Step::invocations()`. `web` and `test`
/// are not listed: they keep their own branches.
const NOT_TEST_STEPS: &[&str] = &[
    "test-schedule",
    "clippy",
    "fmt",
    "deployment-literals",
    "structure",
    "test-time",
    "test-sleeps",
    "timer-loops",
    "role-image-sources",
    "package-x86_64-unknown-linux-musl",
    // v3's gate runs `ci/v3-gate.sh` in each v3 package's own directory (hgl-ai#2382).
    "v3",
    "v3-hub",
    "v3-integration",
    "v3-hub-integration",
    "v3-landing-integration",
    "v3-pack",
    "v3-gate-integration",
    "release-run-integration",
];

fn audited(recipe: &str, platform: &str) -> Result<Vec<Step>> {
    let recipe: Recipe = toml::from_str(recipe)?;
    let steps = recipe
        .step
        .into_iter()
        .filter(|s| {
            s.platforms.iter().any(|p| p == platform) && !NOT_TEST_STEPS.contains(&s.name.as_str())
        })
        .collect::<Vec<_>>();
    ensure!(
        steps.iter().any(|s| s.name == "test") && steps.iter().any(|s| s.name == "web"),
        "missing workspace or web step"
    );
    Ok(steps)
}

fn steps() -> Result<Vec<Step>> {
    audited(&fs::read_to_string("recipes/hgl-ai.toml")?, env::consts::OS)
}

pub(crate) fn run(options: Options) -> Result<u8> {
    let mut rows = vec![];
    let mut steps = steps()?;
    for step in &steps {
        for need in &step.needs {
            check_tool(
                need.strip_prefix("tool:")
                    .context("unknown tool requirement")?,
            )?;
        }
    }
    steps.sort_by_key(|s| s.name != "web");
    for step in steps {
        eprintln!("inventory {}", step.name);
        if step.name == "test" {
            rows.extend(workspace(&step, options.list_only)?);
        } else if step.name == "web" {
            if !Path::new("crates/console/web/node_modules").exists() {
                capture(child("npm").current_dir("crates/console/web").args([
                    "ci",
                    "--no-audit",
                    "--no-fund",
                ]))?;
            }
            rows.extend(web(options.list_only)?);
        } else {
            let mode = if options.list_only {
                Mode::Inventory
            } else {
                Mode::Execute
            };
            for line in step.invocations()? {
                rows.extend(rust(&step, line, mode).with_context(|| step.name.clone())?);
            }
        }
    }
    eprintln!("inventory compiled workspace targets");
    if options.list_only {
        for integration in [false, true] {
            mark_ignored(&mut rows, &census(integration, true)?, integration)?;
        }
        for row in &mut rows {
            if row.outcome == "explicit" {
                row.outcome = "listed".into();
            }
        }
    }
    account(&mut rows, census(true, false)?, options.baseline)?;
    let wrapper = rows
        .iter()
        .find(|r| {
            r.case.step == "install-hub-integration"
                && r.case.target == "test:users_live"
                && r.case.name.ends_with("::the_page_watches_as_the_viewer")
        })
        .context("missing viewer harness")?;
    if !options.list_only {
        ensure!(wrapper.outcome == "passed", "viewer did not run");
        for row in &mut rows {
            if row.outcome == "deferred" {
                row.outcome = "passed".into();
            }
        }
    }
    rows.sort_by(|a, b| a.case.cmp(&b.case));
    ensure!(
        rows.windows(2).all(|pair| pair[0].case != pair[1].case),
        "duplicate selection"
    );
    if let Some(before) = options.before {
        compare(
            &serde_json::from_slice::<Vec<Row>>(&fs::read(before)?)?,
            &rows,
            options.allow_new_tests,
        )?;
    }
    fs::write(options.output, serde_json::to_vec_pretty(&rows)?)?;
    eprintln!(
        "{} selections ({})",
        rows.len(),
        if options.list_only {
            "discovery only"
        } else {
            "executed and checked"
        }
    );
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn case() -> Case {
        Case {
            platform: "linux".into(),
            step: "test".into(),
            layout: "default".into(),
            profile: "test".into(),
            package: "demo".into(),
            target: "lib:demo".into(),
            features: vec![],
            name: "works".into(),
        }
    }

    #[test]
    fn the_macos_only_ccache_ignores_are_manual_on_macos() {
        for name in [
            "exec::local::ccache::tests::apple_paths_depfiles_and_forced_includes",
            "exec::local::ccache::tests::apple_forwarding_and_response_files",
            "exec::local::ccache::store::tests::profiled_step_reads_only_its_seed",
        ] {
            let mut c = case();
            c.platform = "macos".into();
            c.package = "hgl-ai-build".into();
            c.target = "lib:hgl_ai_build".into();
            c.features = vec!["integration-tests".into()];
            c.name = name.into();
            assert!(exclusion(&c).is_some(), "{name}");
            if name.contains("::apple_") {
                c.platform = "linux".into();
                assert!(exclusion(&c).is_none(), "{name}");
            }
        }
    }

    #[test]
    fn rejects_empty_filters_truncation_missing_results_and_skips() {
        let header = concat!(
            "{\"reason\":\"compiler-artifact\",\"package_id\":\"path#demo@1\",\"executable\":\"demo-bin\",",
            "\"target\":{\"kind\":[\"lib\"],\"name\":\"demo\",\"src_path\":\"lib.rs\",\"doctest\":true},",
            "\"profile\":{\"test\":true},\"fresh\":false}\n",
            "   Running unittests lib.rs (demo-bin)\n"
        );
        let list = |s: &str| parse(&format!("{header}{s}"), &case(), true);
        assert!(list("0 tests, 0 benchmarks").is_err());
        assert!(list("works: test\n").is_err());
        let expected = list("works: test\n1 test, 0 benchmarks\n   Doc-tests demo\nlib.rs - f (line 1): test\n1 test, 0 benchmarks").unwrap();
        assert_eq!(expected.len(), 2);
        let mixed = list("0 tests, 0 benchmarks\n   Doc-tests demo\na: test\n1 test, 0 benchmarks\nb: test\n1 test, 0 benchmarks").unwrap();
        let summary = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured;";
        let run = format!(
            "{header}test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured;\n   Doc-tests demo\ntest a ... ok\n{summary}\ntest b - compile fail ... ok"
        );
        assert!(parse(&run, &case(), false).is_err());
        let actual = parse(&format!("{run}\n{summary}"), &case(), false).unwrap();
        assert_eq!(reconcile(mixed, Some(actual)).unwrap().len(), 2);
        assert!(reconcile(expected, Some(Cases::new())).is_err());
        for status in ["ok", "ignored", "FAILED"] {
            let result = Cases::from([(case(), status.into())]);
            assert_eq!(
                reconcile(result.clone(), Some(result)).is_ok(),
                status == "ok"
            );
        }
        let panic = parse(
            &format!("{header}test works - should panic ... ok\n{summary}"),
            &case(),
            false,
        )
        .unwrap();
        assert!(panic.contains_key(&case()));
        let report = format!(
            "{header}test works ... ok\n---- works stdout ----\nskipped: missing prerequisite\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out"
        );
        for skip in [
            "skipped: missing prerequisite",
            "fixture: SKIPPED, no PID namespaces",
            "scope path skipped: unavailable",
        ] {
            let results = parse(
                &report.replace("skipped: missing prerequisite", skip),
                &case(),
                false,
            )
            .unwrap();
            assert!(reconcile(results.clone(), Some(results)).is_err());
        }
        let truncated = format!(
            "{header}test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured;\n   Doc-tests demo\ntest a ... ok\n{summary}\nrunning 1 test"
        );
        assert!(parse(&truncated, &case(), false).is_err());
    }

    #[test]
    fn compiled_cases_need_destinations_and_exclusions_need_evidence() {
        let mut manual = case();
        manual.package = "hgl-ai-tree".into();
        manual.name = "tests::deep_rename_retries_for_subordinate_parent_or_child".into();
        let mut rows = vec![];
        let mut other = case();
        other.name = "other".into();
        let compiled = Cases::from([(case(), "listed".into()), (other, "listed".into())]);
        let error = account(&mut rows, compiled.clone(), false)
            .unwrap_err()
            .to_string();
        assert!(
            error.starts_with("2 unscheduled compiled cases:"),
            "{error}"
        );
        for name in ["name: \"works\"", "name: \"other\""] {
            assert!(error.contains(name), "{error}");
        }
        assert!(rows.is_empty());
        account(&mut rows, compiled, true).unwrap();
        assert_eq!(rows[0].outcome, "unscheduled");
        rows.truncate(1);
        let selected = Cases::from([(manual.clone(), "listed".into())]);
        account(&mut rows, selected.clone(), false).unwrap();
        assert_eq!(rows[1].outcome, "excluded");
        assert!(rows[1].reason.is_some());
        let passed =
            reconcile(selected.clone(), Some(Cases::from([(manual, "ok".into())]))).unwrap();
        assert!(passed[0].reason.is_none());
        let mut ignored = reconcile(selected.clone(), None).unwrap();
        mark_ignored(&mut ignored, &selected, false).unwrap();
        assert!(compare(&passed, &ignored, false).is_err());
        assert!(compare(&reconcile(selected, None).unwrap(), &ignored, false).is_err());
    }
    #[test]
    fn parity_rejects_extra_invocations_even_when_new_tests_are_allowed() {
        let before = reconcile(Cases::from([(case(), "listed".into())]), None).unwrap();
        let mut fixture = case();
        fixture.step = "fixture".into();
        fixture.features.push("integration-tests".into());
        let after = reconcile(
            Cases::from([(case(), "listed".into()), (fixture, "listed".into())]),
            None,
        )
        .unwrap();
        assert!(compare(&before, &after, true).is_err());
        let mut new = case();
        new.name = "new".into();
        let after = reconcile(
            Cases::from([(case(), "listed".into()), (new, "listed".into())]),
            None,
        )
        .unwrap();
        assert!(compare(&before, &after, false).is_err());
        assert!(compare(&before, &after, true).is_ok());
    }

    #[test]
    fn moving_a_case_must_preserve_its_harness_and_layout() {
        let rows = |case| reconcile(Cases::from([(case, "listed".into())]), None).unwrap();
        let before = rows(case());
        let mut moved = case();
        moved.step = "fixture-integration".into();
        moved.features.push("integration-tests".into());
        assert!(compare(&before, &rows(moved.clone()), false).is_ok());
        for key in [
            "package", "target", "layout", "platform", "profile", "features",
        ] {
            let mut changed = moved.clone();
            match key {
                "package" => changed.package.push('x'),
                "target" => changed.target.push('x'),
                "layout" => changed.layout.push('x'),
                "platform" => changed.platform.push('x'),
                "profile" => changed.profile.push('x'),
                _ => changed.features.push("extra".into()),
            }
            assert!(compare(&before, &rows(changed), false).is_err());
        }
    }
}
