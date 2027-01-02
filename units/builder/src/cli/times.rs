//! Where the time of a build or of a test run went, from its record alone (hgl-ai#8243).
//! `speed` and `change` split it the same way: each moment from the ask to the end counts
//! once, under the first of these that holds: a step that compiled runs, one runs of which
//! the record does not tell, one that did not compile runs, or no step runs (waited: the
//! queue, the checkout, the step pool, the clean-up).
use super::quantiles;
use crate::{
    build::check_repo,
    service::{documents, records},
};
use anyhow::Result;
use hgl_ai_kit::{Hub, clock::parse_stamp, command::Usage, hub::key_token};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

const RUNS: &str = "doc.tester.run.";
const PULLS: &str = "doc.state.pr.";
pub(super) const CHANGE: &str = "change REPO#N";

/// The parts of a time. Each is absent where the record does not establish it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize)]
pub(super) struct Split {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub total_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub waited_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compiled_ms: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ran_ms: Option<u64>,
    /// Steps ran, and the record does not tell whether they compiled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unknown_ms: Option<u64>,
}

/// What the record tells of a step that was launched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Did {
    Compiled,
    Ran,
    Unknown,
}
impl Did {
    fn of(step: &Value, row: &Value) -> Self {
        let calls = |kind: &str| step["cxx_cache"][kind].as_u64().unwrap_or(0);
        let compiled =
            matches!(step["cache"].as_str(), Some("miss" | "partial")) || calls("misses") > 0;
        // A hit may have run the preprocessor, or nothing. An uncacheable call may have
        // compiled, linked, or found no compiler.
        let perhaps = calls("hits") + calls("uncacheable") > 0;
        // Only a step that passed has its counts: a failed one may have tested.
        let counts = step["test_counts"].as_array();
        let counted = counts.map(|c| c.iter().filter_map(Value::as_u64).sum::<u64>());
        // A test run has the programs from its build.
        let tested = row["build"].is_string() || counted > Some(0);
        match (compiled, tested) {
            (true, false) if counted == Some(0) => Self::Compiled,
            // One wall time for both, or perhaps for both.
            (true, _) => Self::Unknown,
            (false, _) if perhaps => Self::Unknown,
            (false, true) => Self::Ran,
            (false, false) if step["cache"] == "hit" => Self::Ran,
            (false, false) => Self::Unknown,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Compiled => "compiled",
            Self::Ran => "ran",
            Self::Unknown => "unknown",
        }
    }
}

/// The rows of the steps of this build or run: none where it has another's result.
fn steps(row: &Value) -> impl Iterator<Item = &Value> {
    let steps = row["steps"].as_array().filter(|_| row["reused"].is_null());
    steps.into_iter().flatten()
}

/// Whether this build or run launched the step. A retry of a run takes rows over from the
/// one before, and their figures are of that one.
fn launched(step: &Value) -> bool {
    step["carried_from"].is_null()
        && (step["start_offset_ms"].is_u64() || step["wall_ms"].as_u64().unwrap_or(0) > 0)
}

/// Whether the record lost times that it had: the tester leaves them out of a record that is
/// too large for a message, and then the rows too. Else each row has a `wall_ms`, also that
/// of a step that never began.
fn shortened(row: &Value) -> bool {
    let lost = |step: &Value| {
        step["wall_ms"].is_null() && step["carried_from"].is_null() && step["status"] != "skipped"
    };
    !row["compacted_failure"].is_null() || steps(row).any(lost)
}

/// From when to when the step ran, if its record tells. That of several attempts has the
/// start of the first and the sum of their times, and not the gaps between.
fn span(step: &Value, row: &Value) -> Option<(u64, u64)> {
    let reason = step["reason"].as_str().unwrap_or_default();
    let again = row["times"].as_u64().unwrap_or(1) > 1
        || !step["first_attempt"].is_null()
        // A second attempt that was cut off has no more than these.
        || !step["limit"].is_null()
        || reason.contains("the retry ")
        || reason.contains("the repeat ");
    let from = step["start_offset_ms"].as_u64().filter(|_| !again)?;
    Some((from, from + step["wall_ms"].as_u64()?))
}

/// How much time the spans cover. Steps run side by side.
fn covered(spans: impl Iterator<Item = (u64, u64)>) -> u64 {
    let mut spans: Vec<_> = spans.collect();
    spans.sort_unstable();
    let (mut sum, mut until) = (0, 0);
    for (from, to) in spans {
        sum += to.saturating_sub(from.max(until));
        until = until.max(to);
    }
    sum
}

/// From the ask to the end, in whole seconds as the stamps are.
fn total(row: &Value) -> Option<u64> {
    let id = row["id"].as_str()?;
    let request = &row["asked"]["request"];
    // One that is done again keeps the first request, and has an ID of its own time.
    let own = request["body"]["id"] == id;
    let asked = request["env"]["time"].as_str().filter(|_| own);
    let asked = asked.and_then(parse_stamp).or_else(|| {
        let stamp = format!("{}T{}Z", id.get(..8)?, id.get(9..15)?);
        parse_stamp(&stamp)
    })?;
    let ended = parse_stamp(row["ended_at"].as_str()?)?;
    u64::try_from((ended - asked).num_milliseconds()).ok()
}

pub(super) fn split(row: &Value) -> Split {
    // Until the end the steps of the record are not all of them.
    if row["ended_at"].is_null() {
        return Split::default();
    }
    let total_ms = total(row);
    let whole = Split {
        total_ms,
        ..Split::default()
    };
    if shortened(row) {
        return whole;
    }
    let spans: Option<Vec<_>> = steps(row)
        .filter(|step| launched(step))
        .map(|step| Some((Did::of(step, row), span(step, row)?)))
        .collect();
    let Some(spans) = spans else {
        return whole;
    };
    let of = |kinds: &[Did]| {
        let of = spans.iter().filter(|(did, _)| kinds.contains(did));
        covered(of.map(|(_, span)| *span))
    };
    let compiled = of(&[Did::Compiled]);
    let told = of(&[Did::Compiled, Did::Unknown]);
    let all = of(&[Did::Compiled, Did::Unknown, Did::Ran]);
    // Two stamps of whole seconds can lack up to one. More than that is no rounding.
    let total_ms = match total_ms {
        Some(total) if all >= total + 1000 => return whole,
        total => total.map(|total| total.max(all)),
    };
    Split {
        total_ms,
        waited_ms: total_ms.map(|total| total - all),
        compiled_ms: Some(compiled),
        ran_ms: Some(all - told),
        unknown_ms: Some(told - compiled),
    }
}

/// One part of the time over the builds of a group whose records say it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub(super) struct Part {
    pub count: usize,
    pub median_ms: f64,
    pub p90_ms: u64,
}
impl Part {
    pub fn of(times: impl Iterator<Item = Option<u64>>) -> Option<Self> {
        let mut times: Vec<_> = times.flatten().collect();
        let (median_ms, p90_ms, _) = quantiles(&mut times)?;
        Some(Self {
            count: times.len(),
            median_ms,
            p90_ms,
        })
    }
}

/// The repository and the number of a change.
pub(super) fn parse(args: &[String]) -> Result<(String, u64), Usage> {
    let [change] = args else {
        return Err(Usage(CHANGE.into()));
    };
    let parts = change.rsplit_once('#').and_then(|(repo, number)| {
        check_repo(repo).ok()?;
        Some((repo.to_owned(), number.parse().ok().filter(|n| *n > 0)?))
    });
    parts.ok_or_else(|| Usage(format!("{change}: expected REPO#N; {CHANGE}")))
}

/// The task and the pull request that the build `row` names.
fn numbers(row: &Value) -> Vec<u64> {
    let mut numbers: Vec<_> = [&row["issue"], &row["landing"]].into();
    for by in ["request", "event"] {
        let about = &row["asked"][by]["env"]["about"];
        numbers.extend([&about["issue"], &about["pr"]]);
    }
    numbers.into_iter().filter_map(Value::as_u64).collect()
}

/// `number`, and each task and pull request that is the same change: the record of a pull
/// request names its task, and a gate can name both.
async fn same_change(
    h: &dyn Hub,
    repo: &str,
    number: u64,
    builds: &[Value],
) -> Result<BTreeSet<u64>> {
    let token = key_token(repo).map_err(anyhow::Error::msg)?;
    let pulls = documents(h, &format!("{PULLS}{token}.")).await?;
    let pulls = pulls
        .iter()
        .filter(|pull| pull["task"]["repo"] == repo)
        .map(|pull| [&pull["number"], &pull["task"]["issue"]])
        .map(|ends| ends.into_iter().filter_map(Value::as_u64).collect());
    let links: Vec<Vec<u64>> = pulls.chain(builds.iter().map(numbers)).collect();
    let mut names = BTreeSet::from([number]);
    loop {
        let before = names.len();
        for link in &links {
            if link.iter().any(|n| names.contains(n)) {
                names.extend(link);
            }
        }
        if names.len() == before {
            return Ok(names);
        }
    }
}

/// What the report says of one step.
fn told_step(step: &Value, row: &Value) -> Value {
    let mut told = json!({"name":step["name"],"status":step["status"]});
    let figures = [
        ("waited_ms", "admission_wait_ms"),
        ("wall_ms", "wall_ms"),
        ("cpu_ms", "cpu_ms"),
    ];
    let known = match () {
        () if !step["carried_from"].is_null() => {
            told["carried_from"] = step["carried_from"].clone();
            0
        }
        () if launched(step) => {
            told["did"] = Did::of(step, row).as_str().into();
            3
        }
        // It can have waited and never begun.
        () => 1,
    };
    for (key, from) in &figures[..known] {
        if !step[from].is_null() {
            told[*key] = step[from].clone();
        }
    }
    told
}

/// What the report says of one build or run.
fn told(row: &Value, split: Split) -> Value {
    let mut told = json!(split);
    for key in [
        "id", "unit", "purpose", "platform", "arch", "host", "status", "ended_at",
    ] {
        if !row[key].is_null() {
            told[key] = row[key].clone();
        }
    }
    match row["reused"]["from"].as_str() {
        Some(from) => told["reused"] = from.into(),
        // The tree of a reused result was the other build's.
        None => {
            for (key, from) in [("tree", "slot"), ("tree_reason", "slot_reason")] {
                if !row[from].is_null() {
                    told[key] = row[from].clone();
                }
            }
        }
    }
    told["steps"] = steps(row).map(|step| told_step(step, row)).collect();
    told
}

/// The sum of one part over the builds and runs whose records tell it, and their number.
fn sum(splits: &[Split], of: fn(&Split) -> Option<u64>) -> Value {
    let known: Vec<_> = splits.iter().filter_map(of).collect();
    match known.len() {
        0 => json!({"count":0}),
        count => json!({"count":count,"ms":known.iter().sum::<u64>()}),
    }
}

/// Each build of the change `repo`#`number`, with the test runs of it, the oldest first.
pub(super) async fn change(h: &dyn Hub, repo: &str, number: u64) -> Result<Value> {
    let mut builds = records(h).await?;
    builds.retain(|row| row["repo"] == repo);
    let names = same_change(h, repo, number, &builds).await?;
    builds.retain(|row| numbers(row).iter().any(|n| names.contains(n)));
    builds.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let mut runs = match builds.is_empty() {
        true => Vec::new(),
        false => documents(h, RUNS).await?,
    };
    // The night's run takes the newest build, whosever it is.
    runs.retain(|run| run["purpose"] != "nightly");
    runs.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let (mut splits, mut rows) = (Vec::new(), Vec::new());
    let mut tell = |row: &Value| {
        let split = split(row);
        splits.push(split);
        told(row, split)
    };
    for build in &builds {
        let mut row = tell(build);
        let of = runs.iter().filter(|run| run["build"] == build["id"]);
        row["runs"] = of.map(&mut tell).collect();
        rows.push(row);
    }
    Ok(json!({"repo":repo,"change":number,"builds":rows,"sum":{
        "count":splits.len(),
        "total":sum(&splits, |s| s.total_ms),
        "waited":sum(&splits, |s| s.waited_ms),
        "compiled":sum(&splits, |s| s.compiled_ms),
        "ran":sum(&splits, |s| s.ran_ms),
        "unknown":sum(&splits, |s| s.unknown_ms),
    }}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(steps: Value) -> Value {
        json!({"id":"20261218-160000-7a6b5c","ended_at":"20261218T160100Z","steps":steps})
    }

    /// Total, waited, compiled, ran and unknown.
    fn parts(row: &Value) -> [Option<u64>; 5] {
        let s = split(row);
        [
            s.total_ms,
            s.waited_ms,
            s.compiled_ms,
            s.ran_ms,
            s.unknown_ms,
        ]
    }
    const WHOLE: [Option<u64>; 5] = [Some(60_000), None, None, None, None];

    #[test]
    fn steps_side_by_side_count_once_and_the_rest_was_waited() {
        let steps = json!([
            {"name":"fmt","wall_ms":4000,"start_offset_ms":0},
            {"name":"clippy","wall_ms":10_000,"start_offset_ms":2000,"cache":"miss",
                "test_counts":[0,0,0]},
            {"name":"cxx","wall_ms":6000,"start_offset_ms":8000,
                "cxx_cache":{"hits":3,"misses":1,"uncacheable":0},"test_counts":[0,0,0]},
            {"name":"fresh","wall_ms":1000,"start_offset_ms":20_000,"cache":"hit"},
            {"name":"left","status":"skipped"}
        ]);
        let want = [60_000, 45_000, 12_000, 1000, 2000].map(Some);
        assert_eq!(parts(&row(steps)), want);
    }

    #[test]
    fn a_step_is_what_its_record_shows() {
        let build = json!({});
        let run = json!({"build":"20261218-160000-7a6b5c"});
        let none = [0, 0, 0];
        let cxx = |hits: u64, misses: u64, uncacheable: u64| {
            let calls = json!({"hits":hits,"misses":misses,"uncacheable":uncacheable});
            json!({"cxx_cache":calls,"test_counts":none})
        };
        for (of, step, want) in [
            (
                &build,
                json!({"cache":"partial","test_counts":none}),
                Did::Compiled,
            ),
            (&build, cxx(3, 1, 1), Did::Compiled),
            (&build, cxx(3, 0, 0), Did::Unknown),
            // Such as a link, or a compiler that was not found.
            (&build, cxx(0, 0, 1), Did::Unknown),
            // It failed: whether it came to its tests is not in its row.
            (
                &build,
                json!({"cache":"miss","status":"fail"}),
                Did::Unknown,
            ),
            (&build, json!({"cache":"hit"}), Did::Ran),
            (&build, json!({"test_counts":[2, 0, 0]}), Did::Ran),
            (&build, json!({"test_counts":[0, 0, 0]}), Did::Unknown),
            (
                &build,
                json!({"cache":"miss","test_counts":[2, 0, 0]}),
                Did::Unknown,
            ),
            (&run, json!({}), Did::Ran),
            (&run, json!({"cache":"miss"}), Did::Unknown),
        ] {
            assert_eq!(Did::of(&step, of), want, "{step}");
        }
    }

    #[test]
    fn a_record_that_lacks_a_time_gives_no_figure_for_it() {
        assert_eq!(parts(&row(json!([{"name":"a","wall_ms":5}]))), WHOLE);

        let steps = json!([{"name":"a","wall_ms":5,"start_offset_ms":0,"cache":"miss"}]);
        let mut running = row(steps.clone());
        running["ended_at"] = Value::Null;
        assert_eq!(split(&running), Split::default());

        // Another build's steps are no work of this one.
        let mut reused = row(steps);
        reused["reused"] = json!({"from":"20261218-150000-7a6b5c"});
        assert_eq!(parts(&reused), [60_000, 60_000, 0, 0, 0].map(Some));
    }

    /// hgl-ai#8446: the tester shortens a record that is too large for a message.
    #[test]
    fn a_shortened_record_keeps_its_total_and_gives_no_split() {
        let run = |steps: Value| {
            let mut run = row(steps);
            run["build"] = "20261218-150000-7a6b5c".into();
            run
        };
        let long = json!({"name":"unit","status":"pass","wall_ms":55_000,"start_offset_ms":0});
        assert_eq!(
            parts(&run(json!([long]))),
            [60_000, 5000, 0, 55_000, 0].map(Some)
        );
        for status in ["pass", "fail", "stopped", "not-run"] {
            let short = json!({"name":"unit","status":status,"jobs":4});
            assert_eq!(parts(&run(json!([short]))), WHOLE, "{status}");
            assert_eq!(parts(&run(json!([long, short]))), WHOLE, "{status}");
        }
        // These did nothing in this run, with or without their times.
        let idle = json!([long, {"name":"a","status":"skipped"},
            {"name":"b","status":"pass","carried_from":"20261218-150000-7a6b5c"}]);
        assert_eq!(parts(&run(idle)), [60_000, 5000, 0, 55_000, 0].map(Some));
        // Too large even so: it has lost its rows.
        let mut bare = run(json!([]));
        bare["compacted_failure"] = false.into();
        assert_eq!(parts(&bare), WHOLE);
    }

    #[test]
    fn several_attempts_of_a_step_have_no_place() {
        for (key, value) in [
            ("first_attempt", json!({"wall_ms":2})),
            ("limit", json!("time")),
            ("reason", json!("exit 1; the retry was stopped")),
        ] {
            let mut step = json!({"name":"a","wall_ms":5,"start_offset_ms":0,"cache":"miss"});
            step[key] = value;
            assert_eq!(parts(&row(json!([step]))), WHOLE, "{key}");
        }
        let mut run = row(json!([{"name":"a","wall_ms":5,"start_offset_ms":0}]));
        run["times"] = 3.into();
        assert_eq!(parts(&run), WHOLE);
    }

    #[test]
    fn the_time_begins_with_the_ask_of_this_very_build() {
        let mut row = row(json!([]));
        row["asked"]["request"] =
            json!({"env":{"time":"20261218T155955Z"},"body":{"id":row["id"]}});
        assert_eq!(split(&row).total_ms, Some(65_000));
        // Built again: the request is the former build's.
        row["asked"]["request"]["body"]["id"] = "20261218-150000-7a6b5c".into();
        assert_eq!(split(&row).total_ms, Some(60_000));
    }

    #[test]
    fn whole_seconds_give_way_to_a_measured_step() {
        let mut row = row(json!([{"name":"a","wall_ms":400,"start_offset_ms":0,"cache":"hit"}]));
        row["ended_at"] = "20261218T160000Z".into();
        assert_eq!(parts(&row), [400, 0, 0, 400, 0].map(Some));
        row["steps"][0]["wall_ms"] = 1000.into();
        assert_eq!(parts(&row), [Some(0), None, None, None, None]);
    }

    #[test]
    fn each_step_is_told_with_what_it_has() {
        let build = json!({});
        for (step, want) in [
            (
                json!({"name":"a","status":"skipped","wall_ms":0,"admission_wait_ms":70}),
                json!({"name":"a","status":"skipped","waited_ms":70}),
            ),
            (
                json!({"name":"a","status":"pass","wall_ms":0,"start_offset_ms":9}),
                json!({"name":"a","status":"pass","wall_ms":0,"did":"unknown"}),
            ),
            (
                json!({"name":"a","status":"pass","wall_ms":8,"carried_from":"b"}),
                json!({"name":"a","status":"pass","carried_from":"b"}),
            ),
        ] {
            assert_eq!(told_step(&step, &build), want);
        }
    }

    #[test]
    fn a_change_is_a_repository_and_a_number() {
        let parse = |args: &[&str]| parse(&args.iter().map(|a| a.to_string()).collect::<Vec<_>>());
        assert_eq!(parse(&["demo#7"]).unwrap(), ("demo".into(), 7));
        for bad in [
            &[][..],
            &["demo"],
            &["demo#"],
            &["demo#0"],
            &["#7"],
            &["a/b#7"],
            &["demo#7", "demo#8"],
        ] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
    }
}
