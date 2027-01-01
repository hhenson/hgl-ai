//! Where the time of a build or of a test run went, from its record alone (hgl-ai#8243).
//! `speed` and `change` split it the same way: each moment from the ask to the end counts
//! once. It is compiled while a step that compiles runs, ran while only other steps run,
//! and waited while none does: in the queue, at the checkout, at the step pool, at the
//! clean-up.
use super::{LOOKUPS, quantiles};
use crate::{build::check_repo, service::records};
use anyhow::Result;
use futures::{StreamExt, TryStreamExt, stream};
use hgl_ai_kit::{Hub, HubError, clock::parse_stamp, command::Usage};
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

const RUNS: &str = "doc.tester.run.";
pub(super) const CHANGE: &str = "change REPO#N";

/// The parts of a time. Each is absent where the record does not say it.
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
}

/// Whether the step compiled: its Cargo artifacts were not all fresh, or it called a C++
/// compiler. One that compiles and then tests is one step of the record, and compiles.
fn compiles(step: &Value) -> bool {
    let calls = |kind: &str| step["cxx_cache"][kind].as_u64().unwrap_or(0);
    matches!(step["cache"].as_str(), Some("miss" | "partial"))
        || calls("hits") + calls("misses") + calls("uncacheable") > 0
}

/// The steps that this build or run executed itself: none where it has another's result,
/// and no row that a retry took over from an earlier run.
fn executed(row: &Value) -> impl Iterator<Item = &Value> {
    let steps = row["steps"].as_array().filter(|_| row["reused"].is_null());
    steps.into_iter().flatten().filter(|step| {
        step["carried_from"].is_null() && step["wall_ms"].as_u64().is_some_and(|ms| ms > 0)
    })
}

/// How much time the spans cover. Steps run side by side.
fn covered(mut spans: Vec<(u64, u64)>) -> u64 {
    spans.sort_unstable();
    let (mut sum, mut until) = (0, 0);
    for (from, to) in spans {
        sum += to.saturating_sub(from.max(until));
        until = until.max(to);
    }
    sum
}

/// From the ask, whose time begins the ID, to the end.
fn total(row: &Value) -> Option<u64> {
    let id = row["id"].as_str()?;
    let asked = format!("{}T{}Z", id.get(..8)?, id.get(9..15)?);
    let ended = parse_stamp(row["ended_at"].as_str()?)?;
    u64::try_from((ended - parse_stamp(&asked)?).num_milliseconds()).ok()
}

pub(super) fn split(row: &Value) -> Split {
    let total_ms = total(row);
    // Until the end the steps of the record are not all of them.
    if row["ended_at"].is_null() {
        return Split::default();
    }
    let spans: Option<Vec<_>> = executed(row)
        .map(|step| {
            let from = step["start_offset_ms"].as_u64()?;
            Some((compiles(step), (from, from + step["wall_ms"].as_u64()?)))
        })
        .collect();
    // Without the place of each step, what ran side by side would count twice.
    let Some(spans) = spans else {
        return Split {
            total_ms,
            ..Split::default()
        };
    };
    let all = covered(spans.iter().map(|(_, span)| *span).collect());
    let compiling = spans.iter().filter(|(compiles, _)| *compiles);
    let compiled = covered(compiling.map(|(_, span)| *span).collect());
    Split {
        total_ms,
        // The stamps have whole seconds.
        waited_ms: total_ms.map(|total| total.saturating_sub(all)),
        compiled_ms: Some(compiled),
        ran_ms: Some(all - compiled),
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
fn numbers(row: &Value) -> impl Iterator<Item = u64> + '_ {
    let about = |by: &str| row["asked"][by]["env"]["about"].clone();
    let about = [about("request"), about("event")];
    let about = about
        .into_iter()
        .flat_map(|a| [a["issue"].as_u64(), a["pr"].as_u64()]);
    let own = [row["issue"].as_u64(), row["landing"].as_u64()];
    own.into_iter().chain(about).flatten()
}

/// The records of test runs, as [`records`] gives those of the builds.
async fn runs(h: &dyn Hub) -> Result<Vec<Value>> {
    match h.doc_hold(RUNS).await {
        Ok(held) => {
            let docs = held.newest().await?;
            return Ok(docs.values().map(|doc| doc.value.clone()).collect());
        }
        // The relay of a turn gives one document at a time.
        Err(HubError::Invalid(_)) => {}
        Err(e) => return Err(e.into()),
    }
    let names = h.doc_keys(RUNS).await?;
    let docs: Vec<_> = stream::iter(names)
        .map(|name| async move { h.doc_get(&name).await })
        .buffered(LOOKUPS)
        .try_collect()
        .await?;
    Ok(docs.into_iter().flatten().map(|doc| doc.value).collect())
}

/// What the report says of one build or run.
fn told(row: &Value) -> Value {
    let steps: Vec<_> = executed(row)
        .map(|step| {
            let did = if compiles(step) { "compiled" } else { "ran" };
            let mut told = json!({"name":step["name"],"status":step["status"],"did":did,
                "wall_ms":step["wall_ms"]});
            for (key, from) in [("cpu_ms", "cpu_ms"), ("waited_ms", "admission_wait_ms")] {
                if !step[from].is_null() {
                    told[key] = step[from].clone();
                }
            }
            told
        })
        .collect();
    let mut told = json!(split(row));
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
    told["steps"] = steps.into();
    told
}

/// Each build of the change `repo`#`number`, with the test runs of it, the oldest first.
pub(super) async fn change(h: &dyn Hub, repo: &str, number: u64) -> Result<Value> {
    let mut builds = records(h).await?;
    builds.retain(|row| row["repo"] == repo);
    // A gate names the pull request, and a role's build the task. One that names both
    // ties them.
    let tied = builds
        .iter()
        .filter(|row| numbers(row).any(|n| n == number));
    let mut names: BTreeSet<u64> = tied.flat_map(numbers).collect();
    names.insert(number);
    builds.retain(|row| numbers(row).any(|n| names.contains(&n)));
    builds.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let mut runs = match builds.is_empty() {
        true => Vec::new(),
        false => runs(h).await?,
    };
    // The night's run takes the newest build, whosever it is.
    runs.retain(|run| run["purpose"] != "nightly");
    runs.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
    let (mut sum, mut rows) = ([0u64; 4], Vec::new());
    let mut add = |row: &Value| {
        let split = split(row);
        let parts = [
            split.total_ms,
            split.waited_ms,
            split.compiled_ms,
            split.ran_ms,
        ];
        for (sum, part) in sum.iter_mut().zip(parts) {
            *sum += part.unwrap_or(0);
        }
    };
    for build in &builds {
        add(build);
        let of: Vec<_> = runs
            .iter()
            .filter(|run| run["build"] == build["id"])
            .map(|run| {
                add(run);
                told(run)
            })
            .collect();
        let mut row = told(build);
        row["runs"] = of.into();
        rows.push(row);
    }
    let [total, waited, compiled, ran] = sum;
    Ok(json!({"repo":repo,"change":number,"builds":rows,
        "sum":{"total_ms":total,"waited_ms":waited,"compiled_ms":compiled,"ran_ms":ran}}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(steps: Value) -> Value {
        json!({"id":"20261218-160000-7a6b5c","ended_at":"20261218T160100Z","steps":steps})
    }

    #[test]
    fn steps_side_by_side_count_once_and_the_rest_was_waited() {
        let steps = json!([
            {"name":"fmt","wall_ms":4000,"start_offset_ms":0},
            {"name":"clippy","wall_ms":10_000,"start_offset_ms":2000,"cache":"miss"},
            {"name":"cxx","wall_ms":10_000,"start_offset_ms":8000,
                "cxx_cache":{"hits":3,"misses":0,"uncacheable":0}},
            {"name":"fresh","wall_ms":1000,"start_offset_ms":20_000,"cache":"hit"},
            {"name":"left","status":"skipped"}
        ]);
        let want = Split {
            total_ms: Some(60_000),
            waited_ms: Some(41_000),
            compiled_ms: Some(16_000),
            ran_ms: Some(3000),
        };
        assert_eq!(split(&row(steps)), want);
    }

    #[test]
    fn a_record_that_lacks_a_time_gives_no_figure_for_it() {
        let whole = Some(60_000);
        let unplaced = split(&row(json!([{"name":"a","wall_ms":5}])));
        assert_eq!((unplaced.total_ms, unplaced.waited_ms), (whole, None));
        assert_eq!((unplaced.compiled_ms, unplaced.ran_ms), (None, None));

        let steps = json!([{"name":"a","wall_ms":5,"start_offset_ms":0,"cache":"miss"}]);
        let mut running = row(steps.clone());
        running["ended_at"] = Value::Null;
        assert_eq!(split(&running), Split::default());

        // Another build's steps are no work of this one.
        let mut reused = row(steps);
        reused["reused"] = json!({"from":"20261218-150000-7a6b5c"});
        let reused = split(&reused);
        assert_eq!((reused.waited_ms, reused.compiled_ms), (whole, Some(0)));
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
