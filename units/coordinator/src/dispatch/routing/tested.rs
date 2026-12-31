//! The record of the passing Ready run, for the review request (#7199). The
//! tester's verdict comes before the Ready that it makes, so its place is in
//! the row when the request goes out. What the request says is read from the
//! verdict and from the builder's document: the author states none of it.
use super::rerun::RUNS;
use super::sendback::encoded;
use super::*;
use crate::{
    events::Tested,
    evt::event_at,
    redact::{bound, single_line},
};
use std::fmt::Write;

/// The bytes of one record as JSON.
const RECORD: usize = 4096;
/// Kept free for the line that counts what is left out.
const TAIL: usize = 128;
/// The skipped steps that are named for one reason.
const NAMES: usize = 12;
/// The runs that a row keeps, of any head.
const KEPT: usize = 4;

/// Keep a passing run. Says whether it is news.
pub(in crate::dispatch) fn keep(runs: &mut Vec<Tested>, run: Tested) -> bool {
    if runs.iter().any(|r| r.run == run.run) {
        return false;
    }
    runs.push(run);
    *runs = crate::evt::in_order(std::mem::take(runs), Tested::at);
    let over = runs.len().saturating_sub(KEPT);
    runs.drain(..over);
    true
}

/// The record of the newest run that passed at this head, or that there is none.
pub(super) async fn record(hub: &dyn Hub, runs: &[Tested], head: &str) -> Result<String> {
    for run in runs.iter().rev().filter(|r| r.head == head) {
        let doc = hub.doc_get(&format!("{RUNS}{}", run.run)).await?;
        let doc = doc.map(|d| d.value).filter(|d| d["id"] == run.run);
        // An operator's `fresh` takes back what the run said.
        if doc.as_ref().is_some_and(|d| d["replaced"].is_object()) {
            continue;
        }
        let event = event_at(hub, run.at()).await?;
        let event = event.filter(|m| m.env.kind == "evt.tester.verdict");
        let said = event.map(|m| m.body).filter(|b| b["id"] == run.run);
        let Some(said) = said.or(doc).filter(|b| b["head"] == head) else {
            continue;
        };
        let id = said["build"].as_str().unwrap_or_default();
        let build = hub.doc_get(&format!("doc.builder.build.{id}")).await?;
        let build = build.map(|d| d.value).filter(|d| d["id"] == id);
        return Ok(render(&said, build.as_ref()));
    }
    Ok("\nThe coordinator has no result of a passing Ready run at this head.\n".into())
}

fn word(v: &Value) -> String {
    single_line(v.as_str().unwrap_or("not stated"), 64)
}

fn time(v: &Value) -> String {
    match v.as_u64() {
        None => "time not stated".into(),
        Some(ms) if ms < 1000 => format!("{ms} ms"),
        Some(ms) if ms < 60_000 => format!("{}.{} s", ms / 1000, ms % 1000 / 100),
        Some(ms) => format!("{} min {} s", ms / 60_000, ms % 60_000 / 1000),
    }
}

fn steps(v: &Value) -> &[Value] {
    v["steps"].as_array().map_or(&[], Vec::as_slice)
}

/// Why a step was skipped.
fn skipped(step: &Value) -> String {
    if step["left_for"] == "train" {
        "left for the gate of the train".into()
    } else if step["trigger_skip"].is_string() {
        format!("by their trigger ({})", word(&step["trigger_skip"]))
    } else if step["selection"] == "unrelated" {
        "by the changed paths".into()
    } else if let Some(why) = step["reason"].as_str() {
        single_line(why, 96)
    } else {
        "no reason stated".into()
    }
}

/// The lines of one producer's steps, each with the number of steps in it. The
/// skipped ones come first, by their reason, so that a cut never hides them all.
fn lines(what: &str, all: &[Value]) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    let mut reasons: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for step in all.iter().filter(|s| s["status"] == "skipped") {
        let names = reasons.entry(skipped(step)).or_default();
        names.push(word(&step["name"]));
    }
    for (why, names) in reasons {
        let mut line = format!("- {what} skipped, {why}: ");
        line += &names[..names.len().min(NAMES)].join(", ");
        if names.len() > NAMES {
            let _ = write!(line, " and {} more", names.len() - NAMES);
        }
        out.push((line + "\n", names.len()));
    }
    for step in all.iter().filter(|s| s["status"] != "skipped") {
        let (name, status) = (word(&step["name"]), word(&step["status"]));
        let mut line = format!("- {what} {name}: {status}, {}", time(&step["wall_ms"]));
        if step["first_attempt"].is_object() {
            line += ", after a first attempt that failed";
        }
        out.push((line + "\n", 1));
    }
    out
}

fn render(run: &Value, build: Option<&Value>) -> String {
    let mut out = String::from(
        "\nThe record of the passing Ready run. The coordinator read it from the results of the \
         tester and the builder, and the author wrote none of it. Do not ask the author for it. \
         Whether it is enough evidence is for you and the repository's rules to say.\n",
    );
    let _ = writeln!(out, "- head {}", word(&run["head"]));
    let of_build = |key: &str| {
        let own = &run[key];
        if own.is_null() {
            build.map_or(&Value::Null, |b| &b[key])
        } else {
            own
        }
    };
    let _ = writeln!(out, "- tree {}", word(of_build("tree")));
    let _ = match run["base_sha"].as_str() {
        Some(base) => writeln!(out, "- base {}: merged onto it", single_line(base, 64)),
        None => writeln!(out, "- base: none, the head alone"),
    };
    let _ = writeln!(
        out,
        "- test run {} on {} ({}/{}): {}, {}",
        word(&run["id"]),
        word(&run["host"]),
        word(&run["platform"]),
        word(&run["arch"]),
        word(&run["status"]),
        time(&run["wall_ms"])
    );
    if run["reused"].is_object() {
        let from = &run["reused"];
        let (id, host) = (word(&from["from"]), word(&from["host"]));
        let _ = writeln!(out, "- it states the work of run {id} on {host}");
    }
    let _ = write!(out, "- build {} on ", word(&run["build"]));
    let _ = match build {
        Some(b) => writeln!(
            out,
            "{}: {}, {}",
            word(&b["host"]),
            word(&b["status"]),
            time(&b["wall_ms"])
        ),
        None => writeln!(
            out,
            "{}: its record is gone, so its steps are not here",
            word(&run["builder"])
        ),
    };
    let count = |key: &str| run["tests"][key].as_u64().unwrap_or(0);
    let _ = writeln!(
        out,
        "- cases of all test steps: {} passed, {} failed, {} skipped. The result has no names of \
         passed cases, and no number for each step",
        count("passed"),
        count("failed"),
        count("skipped")
    );
    let mut all = lines("test step", steps(run));
    all.extend(lines("build step", build.map_or(&[], steps)));
    // The parts above are bounded, one by one, well under this.
    let mut room = (RECORD - TAIL).saturating_sub(encoded(&out));
    let mut left_out = 0;
    for (line, steps) in all {
        let need = encoded(&line);
        if left_out == 0 && need <= room {
            room -= need;
            out += &line;
        } else {
            left_out += steps;
        }
    }
    if left_out > 0 {
        let _ = writeln!(
            out,
            "- and {left_out} more steps, in the records of the run and the build"
        );
    }
    bound(out, RECORD)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run() -> Value {
        let text = include_str!(
            "../../../../../contracts/tester/evt.tester.verdict.v2.examples/ok/ready-merged.json"
        );
        serde_json::from_str::<Value>(text).unwrap()["body"].take()
    }

    #[test]
    fn it_names_what_ran_and_what_was_left_out() {
        let mut run = run();
        run["wall_ms"] = json!(192_400);
        run["steps"] = json!([
            {"name":"unit","status":"pass","wall_ms":12_340},
            {"name":"slow","status":"skipped","trigger_skip":"trigger-mismatch","left_for":"train"},
            {"name":"flaky","status":"pass","wall_ms":80,
                "first_attempt":{"wall_ms":1,"log_bytes":0,"errors":0,"warnings":0,"artifacts":[]}},
        ]);
        let build = json!({"host":"build-a","status":"pass","wall_ms":61_000,"steps":[
            {"name":"docs","status":"skipped","selection":"unrelated"},
            {"name":"clippy","status":"pass","wall_ms":900},
        ]});
        let text = render(&run, Some(&build));
        for line in [
            "- head 4f1c0b9a7e2d5c3b8a6f0e1d2c3b4a5968778695",
            "- tree 2222222222222222222222222222222222222222",
            "- base 1111111111111111111111111111111111111111: merged onto it",
            "- test run 20261220-020200-cd0001 on test-a (linux/x86_64): pass, 3 min 12 s",
            "- build 20261220-020100-ab0001 on build-a: pass, 1 min 1 s",
            "- test step unit: pass, 12.3 s",
            "- test step skipped, left for the gate of the train: slow",
            "- test step flaky: pass, 80 ms, after a first attempt that failed",
            "- build step skipped, by the changed paths: docs",
            "- build step clippy: pass, 900 ms",
        ] {
            assert!(text.lines().any(|l| l == line), "{line}\n{text}");
        }
        assert!(text.contains("1 passed, 0 failed, 0 skipped"));
        assert!(!text.contains("more steps"));
    }

    #[test]
    fn it_is_bounded_and_counts_what_it_leaves_out() {
        let mut run = run();
        let step = |status: &str, n: usize| {
            let name = format!("{n:040}");
            json!({"name":name,"status":status,"wall_ms":1,"reason":"\"".repeat(500)})
        };
        let ran = (0..200).map(|n| step("pass", n));
        run["steps"] = ran.chain((200..300).map(|n| step("skipped", n))).collect();
        let text = render(&run, None);
        assert!(encoded(&text) <= RECORD, "{}", encoded(&text));
        let shown = text.matches(": pass, 1 ms\n").count();
        assert!(shown > 10);
        assert!(text.contains(" and 88 more\n"));
        let rest = format!("- and {} more steps", 200 - shown);
        assert!(text.contains(&rest), "{text}");
        assert!(text.contains("its record is gone"));
    }

    #[test]
    fn a_row_keeps_the_newest_runs_once() {
        let mut runs = Vec::new();
        let run = |n: u64| Tested {
            run: format!("run-{n}"),
            head: "a".repeat(40),
            seq: n,
            origin: None,
        };
        for n in [3, 1, 2, 5, 4] {
            assert!(keep(&mut runs, run(n)));
        }
        assert!(!keep(&mut runs, run(5)));
        let kept: Vec<_> = runs.iter().map(|r| r.seq).collect();
        assert_eq!(kept, [2, 3, 4, 5]);
    }
}
