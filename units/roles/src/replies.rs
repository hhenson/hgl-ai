//! A build, test or helper reply against the wait that the bridge matched it to
//! (`notes[].matched`, hgl-ai#2664). The bridge proves it from the hub's records. The role
//! has no hub, and checks what the request itself shows before a wait ends or Ready is made.
use crate::job::matches;
use anyhow::{Result, anyhow, bail, ensure};
use hgl_ai_kit::testing::layout::Layout;
use serde_json::Value;

/// The identities of the builder and the tester in this release's contracts.
fn layout() -> Result<Layout> {
    let files = [
        ("common", include_str!("../../../contracts/common/hub.toml")),
        (
            "builder",
            include_str!("../../../contracts/builder/hub.toml"),
        ),
        ("tester", include_str!("../../../contracts/tester/hub.toml")),
    ]
    .map(|(name, text)| (name.to_owned(), text.to_owned()));
    Layout::from_files(&files).map_err(anyhow::Error::msg)
}

/// The service that sends a result of this kind.
fn service(kind: &str) -> Option<&'static str> {
    match kind {
        "note.build" => Some("builder"),
        "note.test" => Some("tester"),
        _ => None,
    }
}

/// A result comes from its service, and from the host that it states where each host has
/// an identity of its own. That a build did not run is told by any builder, as its own can be
/// gone. The bridge has the record, which says whether that is so.
fn sent(layout: &Layout, unit: &str, note: &Value) -> Result<()> {
    let sender = note["env"]["sender"].as_str().unwrap_or_default();
    ensure!(
        layout.account_of(sender).as_deref() == Some(unit),
        "a result from another sender than the {unit}"
    );
    let own = layout.units.iter().find(|u| u.unit == unit);
    if let Some(own) = own.filter(|u| u.per_host) {
        let host = sender
            .strip_prefix(own.identity.as_deref().unwrap_or_default())
            .and_then(|rest| rest.strip_prefix('.'));
        let by_any = note["env"]["kind"] == "note.build" && note["env"]["v"] == 2;
        ensure!(
            host.is_some_and(|host| !host.is_empty())
                && (by_any || note["body"]["host"].as_str() == host),
            "a result of another host than its sender's"
        );
    }
    Ok(())
}

enum MatchKind<'a> {
    Build,
    Test,
    Helper(&'a str),
    Question,
}

impl<'a> MatchKind<'a> {
    fn read(wait: &'a Value) -> Result<Self> {
        ensure!(
            wait["id"].as_str().is_some_and(crate::job::id),
            "invalid match id"
        );
        let kind = &wait["kind"];
        let matched = match kind.as_str() {
            Some("build") => Self::Build,
            Some("test") => Self::Test,
            Some(of @ ("debug" | "tests")) => Self::Helper(of),
            Some("question") => Self::Question,
            _ => bail!("unknown match kind {kind}"),
        };
        ensure!(
            matches!(matched, Self::Build | Self::Test) || wait.get("result").is_none(),
            "result is not allowed for match kind {kind}"
        );
        Ok(matched)
    }
}

/// Check match fields common to all turn requests before choosing a turn parser.
pub fn check_matches(request: &Value) -> Result<()> {
    if let Some(notes) = request["notes"].as_array() {
        for (index, item) in notes.iter().enumerate() {
            if let Some(wait) = item.get("matched").filter(|wait| !wait.is_null()) {
                MatchKind::read(wait).map_err(|why| anyhow!("notes[{index}].matched: {why}"))?;
            }
        }
    }
    Ok(())
}

/// Check one delivery to `seat`, which waits for `asked`. Without a match it ends no wait.
pub fn check(
    seat: &Value,
    asked: Option<&Value>,
    note: &Value,
    wait: Option<&Value>,
) -> Result<()> {
    let kind = note["env"]["kind"].as_str().unwrap_or_default();
    if service(kind).is_none() && wait.is_none() {
        return Ok(());
    }
    check_in(&layout()?, seat, asked, note, wait)
}

fn check_in(
    layout: &Layout,
    seat: &Value,
    asked: Option<&Value>,
    note: &Value,
    wait: Option<&Value>,
) -> Result<()> {
    let (env, body) = (&note["env"], &note["body"]);
    let kind = env["kind"].as_str().unwrap_or_default();
    if let Some(unit) = service(kind) {
        sent(layout, unit, note)?;
        ensure!(
            env["about"]["repo"] == seat["repo"]
                && env["about"]["issue"] == seat["issue"]
                && body["repo"] == seat["repo"],
            "foreign {kind}"
        );
    }
    let Some(wait) = wait else { return Ok(()) };
    let matched = MatchKind::read(wait)?;
    let id = &wait["id"];
    ensure!(
        *id == env["about"]["ask"],
        "the reply answers another ask than its match"
    );
    let to = match (env.get("to"), env.get("to_parts")) {
        (None, Some(parts)) => parts == seat,
        // An ask from before the control seat had topics.
        (Some(name), None) => seat["kind"] != "worker" && *name == seat["name"],
        _ => false,
    };
    ensure!(to, "the reply is addressed to another seat");
    // In the later versions of a report no helper speaks: the bridge says that none came,
    // or the coordinator that none starts.
    let no_helper = kind == "note.report" && (env["v"] == 2 || env["v"] == 3);
    // Version 2 of a result says that there is none, and why.
    let no_result = service(kind).is_some() && env["v"] == 2;
    ensure!(
        no_helper || no_result || env["v"] == 1,
        "a reply of an unknown version"
    );
    ensure!(
        asked.is_none_or(|a| a.as_array().is_some_and(|ids| ids.contains(id))),
        "the handoff does not list the ask that the reply answers"
    );
    match (matched, kind) {
        (MatchKind::Build, _) if no_result => not_run(seat, wait, body, kind == "note.test"),
        (_, _) if no_result => bail!("only a wait for a build ends without a result"),
        (MatchKind::Build, "note.build" | "note.test") => built(wait, body, kind == "note.test"),
        (MatchKind::Test, "note.test") => {
            ensure!(body["kind"] == "custom", "a direct test has a custom reply");
            ensure!(
                wait["ref"] == body["id"],
                "the run no longer answers this ask"
            );
            scope(wait, body)
        }
        (MatchKind::Helper(of), "note.report") if no_helper => no_report(of, wait, note),
        (MatchKind::Helper(of), "note.report") => helped(of, wait, note),
        _ => bail!("{kind} does not answer this ask"),
    }
}

fn built(wait: &Value, body: &Value, tested: bool) -> Result<()> {
    ensure!(
        wait["head"].is_string() && wait["purpose"].is_string(),
        "the build ask has no head or purpose: end the wait and ask again"
    );
    ensure!(
        wait["ref"] == body[if tested { "build" } else { "id" }],
        "the build no longer answers this ask"
    );
    let ends = match wait["purpose"].as_str() {
        Some("ready") => Some("release"),
        Some("custom") => Some("custom"),
        _ => None,
    };
    if tested {
        ensure!(
            ends.is_none_or(|kind| body["kind"] == kind),
            "the ask needs another kind of test"
        );
    } else {
        ensure!(
            ends.is_none() || body["status"] == "fail",
            "a build alone does not end this ask"
        );
    }
    if tested && body["kind"] == "release" && body["status"] == "pass" {
        let count = |key: &str| body["tests"][key].as_u64();
        ensure!(
            count("failed") == Some(0) && count("passed").is_some() && count("skipped").is_some(),
            "a release pass without a clean test count"
        );
        ensure!(
            body["steps"].as_array().is_some_and(|steps| steps
                .iter()
                .all(|s| matches!(s["status"].as_str(), Some("pass" | "skipped")))),
            "a release pass with a step that did not pass"
        );
    }
    scope(wait, body)
}

/// The word that an implementor's own build, or the tests planned with it, did not run
/// (note.build.v2, note.test.v2, hgl-ai#7373). It is no pass and no failure.
fn not_run(seat: &Value, wait: &Value, body: &Value, tested: bool) -> Result<()> {
    ensure!(
        seat["kind"] == "worker" && seat["role"] == "impl",
        "only an implementor is told that its build did not run"
    );
    ensure!(
        wait["purpose"] == "iterate" && body["purpose"] == "iterate",
        "a build that did not run ends no wait but that for an author's own build"
    );
    ensure!(
        wait["head"].is_string() && wait["ref"].is_string(),
        "the build ask has no head or build: end the wait and ask again"
    );
    ensure!(
        wait["ref"] == body[if tested { "build" } else { "id" }],
        "the build no longer answers this ask"
    );
    ensure!(
        body["status"] == "not-run" && (!tested || body["kind"] == "custom"),
        "the word is not of a build or named tests that did not run"
    );
    ensure!(
        body["reason"].as_str().is_some_and(|why| !why.is_empty()),
        "the word does not say why nothing ran"
    );
    same_work(wait, body, true)
}

/// The result is of what was asked for. Only a pass must state its head.
fn scope(wait: &Value, body: &Value) -> Result<()> {
    let pass = body["status"] == "pass";
    ensure!(pass || body["status"] == "fail", "a reply without a result");
    same_work(wait, body, pass)
}

/// The platform, head and purpose are those of the ask. `headed`: the head must be stated.
fn same_work(wait: &Value, body: &Value, headed: bool) -> Result<()> {
    if let Some(pairs) = wait.get("ready_alternatives") {
        let same = |pair: &Value| {
            ["platform", "arch"]
                .iter()
                .all(|key| pair[key].is_string() && pair[key] == body[key])
        };
        ensure!(
            wait["kind"] == "build"
                && wait["purpose"] == "ready"
                && wait["host"].is_null()
                && wait["platform"].is_string()
                && wait["arch"].is_string()
                && pairs
                    .as_array()
                    .is_some_and(|others| same(wait) || others.iter().any(same)),
            "the result is outside the Ready platform and architecture pairs"
        );
    } else {
        for key in ["platform", "arch"] {
            ensure!(
                wait.get(key).is_none_or(|want| body.get(key) == Some(want)),
                "the result has another {key} than the ask"
            );
        }
    }
    for (key, stated) in [("head", headed), ("purpose", false)] {
        let (want, got) = (wait.get(key), body.get(key));
        ensure!(
            want.is_none() || got == want || (got.is_none() && !stated),
            "the result has another {key} than the ask"
        );
    }
    Ok(())
}

fn from_bridge(env: &Value) -> bool {
    env["sender"]
        .as_str()
        .is_some_and(|s| matches(s, r"^bridge\.[a-z0-9][a-z0-9-]{0,31}$"))
}

/// The bridge's word that no report came in time (note.report.v2, hgl-ai#4217), or the
/// coordinator's that it refuses the ask (note.report.v3, hgl-ai#4338). No helper speaks,
/// and the work need not be stated.
fn no_report(of: &str, wait: &Value, note: &Value) -> Result<()> {
    let (env, body) = (&note["env"], &note["body"]);
    let own = if env["v"] == 3 {
        env["sender"] == "coordinator"
    } else {
        from_bridge(env)
    };
    let has = |key: &str| env.get(key).is_some();
    ensure!(
        own && !has("role") && !has("seat") && !has("seat_parts"),
        "the word that no report comes is not its sender's own"
    );
    ensure!(
        body["of"] == of && body["ask"] == wait["id"],
        "the word is of another ask"
    );
    for field in ["build", "run"] {
        let asked = wait["ref_kind"].as_str().unwrap_or("build") == field;
        ensure!(
            body.get(field)
                .is_none_or(|work| asked && *work == wait["ref"]),
            "the word is not of the work that was asked about"
        );
    }
    Ok(())
}

fn helped(of: &str, wait: &Value, note: &Value) -> Result<()> {
    let (env, body) = (&note["env"], &note["body"]);
    let role = if of == "debug" {
        "debugger"
    } else {
        "test-writer"
    };
    ensure!(
        env["role"] == role && from_bridge(env),
        "the report is not from the helper that was asked"
    );
    ensure!(
        body["of"] == of && body["ask"] == wait["id"],
        "the report is of another ask"
    );
    let field = match (of, wait["ref_kind"].as_str()) {
        ("tests", None | Some("build")) | ("debug", Some("build")) => "build",
        ("debug", Some("run")) => "run",
        _ => bail!("the ask does not name a build or a run"),
    };
    let other = if field == "build" { "run" } else { "build" };
    ensure!(
        wait["ref"].is_string() && body[field] == wait["ref"] && body.get(other).is_none(),
        "the report is not of the {field} that was asked about"
    );
    Ok(())
}

/// Whether a checked reply is the one that makes Ready.
pub fn ready(note: &Value, wait: Option<&Value>) -> bool {
    wait.is_some_and(|w| w["kind"] == "build" && w["purpose"] == "ready")
        && note["env"]["kind"] == "note.test"
        && note["body"]["kind"] == "release"
        && note["body"]["purpose"] == "ready"
        && note["body"]["status"] == "pass"
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// An example has the sender of a unit with one identity, or of one with an identity for
    /// each host. The tree's own rows say which it is (hgl-ai#2680).
    fn check(
        seat: &Value,
        asked: Option<&Value>,
        note: &Value,
        wait: Option<&Value>,
    ) -> Result<()> {
        let sender = note["env"]["sender"].as_str().unwrap_or_default();
        check_in(&identities(sender.contains('.')), seat, asked, note, wait)
    }

    #[test]
    fn the_trees_rows_name_both_services() {
        let layout = layout().unwrap();
        for unit in ["builder", "tester"] {
            let own = layout.units.iter().find(|u| u.unit == unit).unwrap();
            assert_eq!(own.identity.as_deref(), Some(unit));
        }
    }

    fn identities(per_host: bool) -> Layout {
        let unit = |name: &str| {
            (
                name.to_owned(),
                format!("unit = \"{name}\"\nidentity = \"{name}\"\nper_host = {per_host}\n"),
            )
        };
        let common = "operator = \"operator\"\nstream = []\n".to_owned();
        Layout::from_files(&[("common".into(), common), unit("builder"), unit("tester")]).unwrap()
    }

    /// The seat, the outstanding ids and the delivery of an example's request.
    fn request(name: &str) -> (Value, Value, Value, Value) {
        let mut r = crate::job::example(name);
        let seat = match r["topic"].get("seat") {
            Some(topic) => topic.clone(),
            None => r["seat"].clone(),
        };
        let asked = r["handoff"]["record"]["role"]["asked"].take();
        let item = &mut r["notes"][0];
        (seat, asked, item["note"].take(), item["matched"].take())
    }

    #[test]
    fn a_turn_refuses_misplaced_results_before_selecting_a_parser() {
        let wait = &crate::job::example("matched-debug-report")["notes"][0]["matched"];
        let result =
            &crate::job::example("matched-release-result")["notes"][0]["matched"]["result"];
        for name in ["matched-debug-report", "landed-distil"] {
            let mut turn = crate::job::example(name);
            assert!(crate::parse_turn(&turn).is_ok(), "{name}");
            turn["notes"][0]["matched"] = wait.clone();
            turn["notes"][0]["matched"]["result"] = result.clone();
            for kind in ["debug", "tests", "question"] {
                turn["notes"][0]["matched"]["kind"] = kind.into();
                assert_eq!(
                    crate::parse_turn(&turn).err().unwrap().to_string(),
                    format!("notes[0].matched: result is not allowed for match kind \"{kind}\""),
                    "{name}"
                );
            }
        }
    }

    #[test]
    fn ready_pairs_on_a_rebuilt_release() {
        for name in [
            "matched-ready-rebuilt",
            "refused-ready-mixed-pair",
            "refused-ready-replaced",
        ] {
            let example =
                crate::job::contract(&format!("roles/cmd.roles.turn.v3.examples/ok/{name}.json"));
            let request = &example["request"];
            let item = &request["notes"][0];
            let got = super::check(
                &request["seat"],
                Some(&request["handoff"]["record"]["role"]["asked"]),
                &item["note"],
                Some(&item["matched"]),
            );
            assert_eq!(got.is_ok(), name.starts_with("matched-"), "{name}: {got:?}");
        }
    }

    #[test]
    fn every_matched_example_ends_its_wait_and_every_refused_one_does_not() {
        let dir = "roles/cmd.roles.turn.v3.examples/ok/";
        let mut seen = [0, 0];
        let mut not_run = 0;
        let names = crate::inputs::CONTRACTS.keys();
        for name in names.filter_map(|name| name.strip_prefix(dir)?.strip_suffix(".json")) {
            let refused = name.starts_with("refused-");
            let unrun = name.starts_with("not-run-");
            if !refused && !unrun && !name.starts_with("matched-") {
                continue;
            }
            not_run += usize::from(unrun);
            let (seat, asked, note, wait) = request(name);
            let got = check(&seat, Some(&asked), &note, Some(&wait));
            assert_eq!(got.is_err(), refused, "{name}: {got:?}");
            seen[usize::from(refused)] += 1;
        }
        assert!(seen[0] >= 10 && seen[1] >= 10, "{seen:?}");
        assert!(not_run >= 2, "{not_run}");
    }

    /// hgl-ai#8307: the word that the author's own build, or its tests, did not run.
    #[test]
    fn a_build_that_did_not_run_ends_the_wait_of_its_author_alone() {
        for (name, work) in [
            ("not-run-iterate-build", "id"),
            ("not-run-iterate-tests", "build"),
        ] {
            let (seat, asked, note, wait) = request(name);
            let ok = |seat: &Value, note: &Value, wait: &Value| {
                check(seat, Some(&asked), note, Some(wait)).is_ok()
            };
            assert!(ok(&seat, &note, &wait), "{name}");
            assert!(!ready(&note, Some(&wait)), "{name}");
            let mut planned = note.clone();
            planned["body"]["test"] = json!({"steps":["unit"]});
            assert!(ok(&seat, &planned, &wait), "{name}");
            for (part, key, value) in [
                ("env", "v", json!(1)),
                ("env", "v", json!(3)),
                ("env", "sender", json!("coordinator")),
                (
                    "env",
                    "about",
                    json!({"repo":"demo","issue":7,"ask":"another"}),
                ),
                ("body", work, json!("20261220-020100-ab9999")),
                ("body", "status", json!("pass")),
                ("body", "status", json!("fail")),
                ("body", "status", json!("stopped")),
                ("body", "reason", Value::Null),
                ("body", "reason", json!("")),
                ("body", "purpose", json!("ready")),
                ("body", "purpose", Value::Null),
                ("body", "head", json!("a".repeat(40))),
                ("body", "head", Value::Null),
                ("body", "platform", json!("macos")),
                ("body", "arch", json!("aarch64")),
            ] {
                let mut bad = note.clone();
                bad[part][key] = value;
                assert!(!ok(&seat, &bad, &wait), "{name}: {part}.{key}");
            }
            for (key, value) in [
                ("kind", json!("test")),
                ("kind", json!("debug")),
                ("purpose", json!("ready")),
                ("purpose", json!("custom")),
                ("ref", json!("20261220-020100-ab9999")),
                ("head", Value::Null),
            ] {
                let mut other = wait.clone();
                other[key] = value;
                assert!(!ok(&seat, &note, &other), "{name}: {key}");
            }
            // Another role that asked for a build goes on waiting.
            let mut other = seat.clone();
            other["role"] = json!("debugger");
            let mut to_other = note.clone();
            to_other["env"]["to_parts"] = other.clone();
            assert!(!ok(&other, &to_other, &wait), "{name}");
        }
        let (seat, asked, mut note, wait) = request("not-run-iterate-tests");
        note["body"]["kind"] = json!("release");
        assert!(check(&seat, Some(&asked), &note, Some(&wait)).is_err());
    }

    #[test]
    fn a_result_comes_from_its_service_on_the_host_that_it_states() {
        for (name, unit, other) in [
            ("matched-release-linux", "tester", "builder"),
            ("matched-build-failure", "builder", "tester"),
        ] {
            let (seat, asked, note, wait) = request(name);
            let host = note["body"]["host"].as_str().unwrap().to_owned();
            let own = format!("{unit}.{host}");
            for (per_host, sender, good) in [
                (false, unit.to_owned(), true),
                (false, own.clone(), false),
                (true, own.clone(), true),
                (true, unit.to_owned(), false),
                (true, format!("{unit}.host-z"), false),
                (true, format!("{own}.x"), false),
                (true, format!("{unit}."), false),
                (true, format!("{unit}x.{host}"), false),
                (true, format!("{other}.{host}"), false),
                (false, other.to_owned(), false),
                (false, format!("bridge.{host}"), false),
            ] {
                let mut note = note.clone();
                note["env"]["sender"] = json!(sender);
                for wait in [Some(&wait), None] {
                    let layout = identities(per_host);
                    let got = check_in(&layout, &seat, Some(&asked), &note, wait);
                    assert_eq!(got.is_ok(), good, "{per_host} {sender}: {got:?}");
                }
            }
        }
    }

    /// hgl-ai#8629, hgl-ai#8667: a peer ends the build of a builder that is gone.
    #[test]
    fn any_builder_tells_that_a_build_did_not_run() {
        for (name, unit, other, good) in [
            ("not-run-iterate-build", "builder", "tester", true),
            ("not-run-iterate-tests", "tester", "builder", false),
            ("matched-build-failure", "builder", "tester", false),
            ("matched-release-linux", "tester", "builder", false),
        ] {
            let (seat, asked, mut note, wait) = request(name);
            for (per_host, sender, good) in [
                (true, format!("{unit}.host-z"), good),
                (true, unit.to_owned(), false),
                (true, format!("{unit}."), false),
                (true, format!("{unit}.host-z.x"), false),
                (true, format!("{other}.host-z"), false),
                (true, "bridge.host-z".to_owned(), false),
                (false, format!("{unit}.host-z"), false),
                (false, unit.to_owned(), true),
            ] {
                note["env"]["sender"] = json!(sender);
                for wait in [Some(&wait), None] {
                    let layout = identities(per_host);
                    let got = check_in(&layout, &seat, Some(&asked), &note, wait);
                    assert_eq!(
                        got.is_ok(),
                        good,
                        "{name} {per_host} {sender} matched={}: {got:?}",
                        wait.is_some()
                    );
                }
            }
        }
    }

    /// hgl-ai#4217: the request of a turn that the bridge's word starts.
    #[test]
    fn the_bridges_word_that_no_report_came_ends_the_wait() {
        for (name, example) in [
            ("matched-debug-report", "debug"),
            ("matched-tests-report", "tests"),
        ] {
            let mut turn = crate::job::example(name);
            let item = &mut turn["notes"][0];
            let (wait, helper) = (item["matched"].clone(), item["note"].clone());
            let mut word =
                crate::job::contract(&format!("roles/note.report.v2.examples/ok/{example}.json"));
            word["env"]["about"] = helper["env"]["about"].clone();
            word["env"]["to_parts"] = helper["env"]["to_parts"].clone();
            let work = if helper["body"].get("run").is_some() {
                "run"
            } else {
                "build"
            };
            word["body"]["ask"] = wait["id"].clone();
            word["body"][work] = wait["ref"].clone();
            item["note"] = word.clone();
            let job = crate::job::Job::parse(&turn).unwrap();
            assert!(job.waits().is_empty() && !job.takes_main(""), "{name}");

            let seat = turn["seat"].clone();
            let ok = |note: &Value, wait: &Value| check(&seat, None, note, Some(wait)).is_ok();
            let mut unknown = word.clone();
            unknown["body"].as_object_mut().unwrap().remove(work);
            assert!(ok(&unknown, &wait), "{name}");
            for (part, key, value) in [
                ("env", "v", json!(1)),
                ("env", "v", json!(3)),
                ("env", "sender", json!("coordinator")),
                ("env", "role", helper["env"]["role"].clone()),
                ("env", "seat_parts", helper["env"]["seat_parts"].clone()),
                ("body", "of", json!("review")),
                ("body", "ask", json!("another")),
                ("body", work, json!("20261220-020100-ab9999")),
                ("body", "build", json!("20261220-020100-ab9999")),
                ("body", "run", json!("20261220-020100-ab9999")),
            ] {
                let mut bad = word.clone();
                bad[part][key] = value;
                assert!(!ok(&bad, &wait), "{name}: {part}.{key}");
            }
            // It ends no wait for a build or a test run, and a report stays version 1.
            for kind in ["build", "test"] {
                let mut other = wait.clone();
                other["kind"] = json!(kind);
                assert!(!ok(&word, &other), "{name}: {kind}");
            }
            let mut report = helper;
            assert!(ok(&report, &wait), "{name}");
            report["env"]["v"] = json!(2);
            assert!(!ok(&report, &wait), "{name}");
        }
    }

    /// hgl-ai#4338: the request of a turn that the coordinator's refusal starts.
    #[test]
    fn the_coordinators_refusal_of_an_ask_ends_the_wait() {
        for (name, example) in [
            ("matched-debug-report", "debug"),
            ("matched-tests-report", "tests"),
        ] {
            let mut turn = crate::job::example(name);
            let item = &mut turn["notes"][0];
            let (wait, helper) = (item["matched"].clone(), item["note"].clone());
            let mut word =
                crate::job::contract(&format!("roles/note.report.v3.examples/ok/{example}.json"));
            word["env"]["about"] = helper["env"]["about"].clone();
            word["env"]["to_parts"] = helper["env"]["to_parts"].clone();
            word["body"]["ask"] = wait["id"].clone();
            let work = wait["ref_kind"].as_str().unwrap_or("build");
            word["body"][work] = wait["ref"].clone();
            item["note"] = word.clone();
            // The handoff lists the ask, and the turn that goes on waits for it no longer.
            let job = crate::job::Job::parse(&turn).unwrap();
            assert_eq!(job.asked(), [wait["id"].clone()], "{name}");
            assert!(job.waits().is_empty() && !job.takes_main(""), "{name}");

            let seat = turn["seat"].clone();
            let ok = |note: &Value, wait: &Value| check(&seat, None, note, Some(wait)).is_ok();
            assert!(ok(&word, &wait), "{name}");
            let mut unstated = word.clone();
            unstated["body"].as_object_mut().unwrap().remove(work);
            assert!(ok(&unstated, &wait), "{name}");
            for (part, key, value) in [
                ("env", "v", json!(1)),
                ("env", "v", json!(2)),
                ("env", "v", json!(4)),
                ("env", "sender", json!("bridge.host-a")),
                ("env", "sender", json!("coordinator.host-a")),
                ("env", "sender", json!("builder")),
                ("env", "role", helper["env"]["role"].clone()),
                ("env", "seat_parts", helper["env"]["seat_parts"].clone()),
                ("env", "to_parts", helper["env"]["seat_parts"].clone()),
                ("env", "about", json!({"ask":"another"})),
                ("body", "of", json!("review")),
                ("body", "ask", json!("another")),
                ("body", "build", json!("20261220-020100-ab9999")),
                ("body", "run", json!("20261220-020100-ab9999")),
            ] {
                let mut bad = word.clone();
                bad[part][key] = value;
                assert!(!ok(&bad, &wait), "{name}: {part}.{key}");
            }
            for kind in ["build", "test"] {
                let mut other = wait.clone();
                other["kind"] = json!(kind);
                assert!(!ok(&word, &other), "{name}: {kind}");
            }
        }
    }

    #[test]
    fn a_ready_reply_is_the_release_test_of_exactly_what_was_asked() {
        let (seat, asked, note, wait) = request("matched-release-linux");
        let ok = |note: &Value, wait: &Value| check(&seat, Some(&asked), note, Some(wait)).is_ok();
        assert!(ok(&note, &wait) && ready(&note, Some(&wait)));
        assert!(!ready(&note, None));
        let head = "a".repeat(40);
        for status in ["pass", "fail"] {
            for (part, key, value) in [
                ("env", "v", json!(2)),
                ("body", "build", json!("20261220-020100-ab0009")),
                ("body", "kind", json!("custom")),
                ("body", "head", json!(head)),
                ("body", "purpose", json!("gate")),
                ("body", "platform", Value::Null),
                ("body", "arch", json!("aarch64")),
                ("body", "status", json!("not-run")),
                ("body", "repo", json!("other")),
            ] {
                let mut bad = note.clone();
                bad["body"]["status"] = json!(status);
                assert!(ok(&bad, &wait));
                bad[part][key] = value;
                assert!(!ok(&bad, &wait), "{status} {key}");
            }
            for (key, value) in [
                ("id", json!("20261220-020100-ab0000")),
                ("kind", json!("tests")),
                ("ref", Value::Null),
                ("head", json!(head)),
            ] {
                let mut other = wait.clone();
                other[key] = value;
                let mut note = note.clone();
                note["body"]["status"] = json!(status);
                assert!(!ok(&note, &other), "{status} {key}");
            }
        }
        // The build alone is no test.
        let (seat, asked, mut built, wait) = request("matched-build-failure");
        assert!(!ready(&built, Some(&wait)));
        built["body"]["status"] = json!("pass");
        assert!(check(&seat, Some(&asked), &built, Some(&wait)).is_err());
    }
}
