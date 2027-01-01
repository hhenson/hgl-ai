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
use hgl_ai_kit::hub::is_id;
use std::fmt::Write;

/// The bytes of one record as JSON.
const RECORD: usize = 4096;
/// Kept free for the line that counts what is left out.
const TAIL: usize = 128;
/// The skipped steps that are named for one reason.
const NAMES: usize = 12;
/// The runs that a row keeps, of any head.
const KEPT: usize = 8;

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

/// The run that made a Ready, with the build that it tested where that is stated.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pointer<'a> {
    run: &'a str,
    build: Option<&'a str>,
}

/// The run that made this Ready (`stamp_ready` in units/roles/src/note_send.rs).
/// It is a pointer alone: what counts is the tester's own verdict on it.
///
/// Roles states it in `tested`, whatever the rule needs by now: the pass can be of
/// an earlier wait. Only an override sets that aside.
fn named(ready: &Message) -> Option<Pointer<'_>> {
    if ready.body.get("override").is_some() {
        return None;
    }
    let Some(tested) = ready.body.get("tested") else {
        let run = written(ready)?;
        return Some(Pointer { run, build: None });
    };
    let id = |key: &str| tested[key].as_str().filter(|id| is_id(id));
    Some(Pointer {
        run: id("run")?,
        build: Some(id("build")?),
    })
}

/// The run in the text of a Ready from before `tested`, under the author's words.
///
/// Where the bridge may have added none, the text can be the author's to its
/// end, and what looks like the bridge's part may be a quote: a Ready by a rule
/// that does not wait for `tested-alone`, or of another role.
fn written(ready: &Message) -> Option<&str> {
    let waits = ready.body.get("rule").is_none_or(|rule| {
        let needs = rule["needs"].as_array();
        needs.is_some_and(|needs| needs.iter().any(|need| need == "tested-alone"))
    });
    if !waits || ready.env.role.as_deref() != Some("implementor") {
        return None;
    }
    let text = ready.body["text"].as_str()?;
    let (_, added) = text.rsplit_once("\n\nThe bridge added this result")?;
    let run = added.lines().find_map(|l| l.strip_prefix("Test run "))?;
    run.split(' ').next().filter(|id| is_id(id))
}

/// What a review request says of the Ready at this EVT place: the author's words,
/// then the record. On the heap, as `boxed_routed` in `routing.rs`.
pub(super) fn words<'a>(
    hub: &'a dyn Hub,
    runs: &'a [Tested],
    ready: At,
    head: &'a str,
    tuning: &'a Tuning,
) -> BoxFuture<'a, Result<String>> {
    Box::pin(async move {
        let words = dispute::words(hub, ready, head, tuning).await?;
        Ok(words + &record(hub, runs, ready, head).await?)
    })
}

fn lost_run(run: &str) -> String {
    let run = single_line(run, 64);
    format!(
        "\nThe Ready names the test run {run}. The coordinator has no result of it that counts.\n"
    )
}

/// The record of the run that this Ready names, else of the newest one that
/// passed at its head before it, which then is said.
async fn record(hub: &dyn Hub, runs: &[Tested], ready: At, head: &str) -> Result<String> {
    let said = dispute::ready(hub, ready, head).await?;
    let named = said.as_ref().and_then(named);
    let before = |r: &&Tested| r.head == head && !r.at().newer(&ready);
    let (own, others): (Vec<_>, Vec<_>) = runs
        .iter()
        .rev()
        .filter(before)
        .partition(|r| named.is_some_and(|named| r.run == named.run));
    let mut lost = String::new();
    if let Some(named) = named {
        for own in own {
            if let Some((run, build)) = Box::pin(in_force(hub, own)).await?
                && named.build.is_none_or(|id| run["build"] == id)
            {
                return Ok(render("", &run, build.as_ref(), true));
            }
        }
        lost = lost_run(named.run);
    }
    for other in others {
        if let Some((run, build)) = Box::pin(in_force(hub, other)).await? {
            return Ok(render(&lost, &run, build.as_ref(), false));
        }
    }
    Ok(lost + "\nThe coordinator has no result of a passing Ready run at this head.\n")
}

async fn read(hub: &dyn Hub, prefix: &str, id: &Value) -> Result<Option<Value>> {
    let Some(id) = id.as_str().filter(|id| is_id(id)) else {
        return Ok(None);
    };
    let doc = hub.doc_get(&format!("{prefix}{id}")).await?;
    Ok(doc.map(|d| d.value).filter(|d| d["id"] == id))
}

const BUILDS: &str = "doc.builder.build.";

/// Whether a run at this head passed and still counts, however old it is: one of
/// the row, or one that an ask in `admitted` names, whose verdict may not be in the
/// row yet. The bridge's snapshot is of the admission, so the tester's record has
/// to say that one now.
///
/// The tester can fence another retry than the one that passed, before the builder
/// links the new build. That voids each result of the build, which is of one ask
/// alone. The rule is the bridge's (`fenced` in units/bridge/src/replies.rs).
pub(super) async fn passed_at(
    hub: &dyn Hub,
    runs: &[Tested],
    admitted: &[&Value],
    head: &str,
    sets: &crate::dispatch::held::Sets,
) -> Result<bool> {
    let mut passed = Vec::new();
    for run in runs.iter().filter(|run| run.head == head) {
        passed.extend(Box::pin(in_force(hub, run)).await?.map(|(said, _)| said));
    }
    for ask in admitted {
        let run = read(hub, RUNS, &ask["result"]["test"]["id"]).await?;
        if let Some(run) = run
            && run["purpose"] == "ready"
            && run["status"] == "pass"
            && !taken_back(&run)
            && Box::pin(stands(hub, &run, head)).await?.is_some()
        {
            passed.push(run);
        }
    }
    let builds: BTreeSet<_> = passed.iter().filter_map(|r| r["build"].as_str()).collect();
    let Some(oldest) = builds.first() else {
        return Ok(false);
    };
    let (runs, _) = sets.runs.newest(hub).await?;
    Ok(builds.iter().any(|build| !runs.fenced(build, oldest)))
}

/// Whether this build and the one whose work it states stand. A fence replaces
/// that for its own ask alone: what another ask made from it stands. The rule is
/// the tester's (`source_replaced` in units/tester/src/lane.rs), also that a
/// record which has gone says nothing.
async fn build_stands(hub: &dyn Hub, build: Option<&Value>) -> Result<bool> {
    let Some(build) = build else {
        return Ok(true);
    };
    if !build["replaced"].is_null() {
        return Ok(false);
    }
    let Some(maker) = read(hub, BUILDS, &build["reused"]["from"]).await? else {
        return Ok(true);
    };
    let link = &maker["replaced"];
    let fence = link["ready_run"].is_string() && link["override"].is_null();
    let ask = |b: &Value| {
        let request = &b["asked"]["request"];
        [&request["env"]["id"], &request["body"]["id"]].map(Value::clone)
    };
    Ok(link.is_null() || fence && ask(build) != ask(&maker))
}

/// An operator's `fresh` takes back what the run said, and a fence too.
fn taken_back(run: &Value) -> bool {
    !run["replaced"].is_null() || run["ready_rebuild"] == true
}

/// The verdict on this run with the build that it tested, unless its work or what
/// it reuses is replaced, or the two are not of one change.
async fn in_force(hub: &dyn Hub, run: &Tested) -> Result<Option<(Value, Option<Value>)>> {
    let doc = read(hub, RUNS, &json!(run.run)).await?;
    if doc.as_ref().is_some_and(taken_back) {
        return Ok(None);
    }
    let event = event_at(hub, run.at()).await?;
    let event = event.filter(|m| m.env.kind == "evt.tester.verdict");
    let said = event.map(|m| m.body).filter(|b| b["id"] == run.run);
    let Some(said) = said.or(doc) else {
        return Ok(None);
    };
    let build = stands(hub, &said, &run.head).await?;
    Ok(build.map(|build| (said, build)))
}

/// The build that this run tested, if it is on record, where what the run says of
/// this head still stands. None where it does not.
async fn stands(hub: &dyn Hub, said: &Value, head: &str) -> Result<Option<Option<Value>>> {
    let build = read(hub, BUILDS, &said["build"]).await?;
    if said["head"] != head
        || build.as_ref().is_some_and(|b| !pair(said, b))
        || !build_stands(hub, build.as_ref()).await?
    {
        return Ok(None);
    }
    if let Some(leader) = read(hub, RUNS, &said["reused"]["from"]).await? {
        let build = read(hub, BUILDS, &leader["build"]).await?;
        if !leader["replaced"].is_null() || !build_stands(hub, build.as_ref()).await? {
            return Ok(None);
        }
    }
    Ok(Some(build))
}

/// Whether the run tested this very build (`evt.tester.verdict.v2`). The first
/// version, of a head alone, need not state the tree.
fn pair(run: &Value, build: &Value) -> bool {
    let tree = run["tree"].is_null() && run["base_sha"].is_null();
    ["repo", "head", "base_sha"]
        .iter()
        .all(|k| run[*k] == build[*k])
        && (tree || run["tree"] == build["tree"])
        && build["status"] == "pass"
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

/// `named`: the Ready names this run.
fn render(before: &str, run: &Value, build: Option<&Value>, named: bool) -> String {
    let which = if named {
        "The record of the passing Ready run that the Ready names."
    } else {
        "The record of an earlier passing Ready run at this head. The Ready names no such run, so \
         nothing shows that it rests on this one."
    };
    let mut out = format!(
        "{before}\n{which} The coordinator read it from the results of the tester and the builder, and the \
         author wrote none of it. Do not ask the author for it. Whether it is enough evidence is \
         for you and the repository's rules to say.\n",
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
    let reused = |out: &mut String, what: &str, from: &Value| {
        if from.is_object() {
            let (id, host) = (word(&from["from"]), word(&from["host"]));
            let _ = writeln!(out, "- it states the work of {what} {id} on {host}");
        }
    };
    reused(&mut out, "test run", &run["reused"]);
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
    reused(
        &mut out,
        "build",
        build.map_or(&Value::Null, |b| &b["reused"]),
    );
    let count = |key: &str| match run["tests"][key].as_u64() {
        Some(n) => format!("{n} {key}"),
        None => format!("{key} not stated"),
    };
    let _ = writeln!(
        out,
        "- cases of all test steps: {}, {}, {}. The result has no names of passed cases, and no \
         number for each step",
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
        let build = json!({"host":"build-a","status":"pass","wall_ms":61_000,
            "reused":{"from":"20261220-010000-ab0009","host":"build-b","how":"pass"},"steps":[
            {"name":"docs","status":"skipped","selection":"unrelated"},
            {"name":"clippy","status":"pass","wall_ms":900},
        ]});
        let text = render("", &run, Some(&build), true);
        for line in [
            "- head 4f1c0b9a7e2d5c3b8a6f0e1d2c3b4a5968778695",
            "- tree 2222222222222222222222222222222222222222",
            "- base 1111111111111111111111111111111111111111: merged onto it",
            "- test run 20261220-020200-cd0001 on test-a (linux/x86_64): pass, 3 min 12 s",
            "- build 20261220-020100-ab0001 on build-a: pass, 1 min 1 s",
            "- it states the work of build 20261220-010000-ab0009 on build-b",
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
        let lost = lost_run(&"9".repeat(64));
        for before in ["", &lost] {
            let text = render(before, &run, None, false);
            assert!(text.starts_with(before), "{text}");
            assert!(encoded(&text) <= RECORD, "{}", encoded(&text));
            let shown = text.matches(": pass, 1 ms\n").count();
            assert!(shown > 10);
            assert!(text.contains(" and 88 more\n"));
            let rest = format!("- and {} more steps", 200 - shown);
            assert!(text.contains(&rest), "{text}");
            assert!(text.contains("its record is gone"));
        }
        run.as_object_mut().unwrap().remove("tests");
        let text = render("", &run, None, false);
        assert!(text.contains("passed not stated, failed not stated, skipped not stated"));
    }

    #[test]
    fn only_a_ready_that_a_pass_made_names_its_run() {
        const RUN: &str = "20261220-020200-ab0001";
        let text = include_str!(
            "../../../../../contracts/roles/evt.roles.ready.v1.examples/ok/first-issue-branch.json"
        );
        let mut ready = Message::decode(text.as_bytes(), Place::new("EVT", 1)).unwrap();
        fn named(ready: &Message) -> Option<&str> {
            super::named(ready).map(|named| named.run)
        }
        assert_eq!(named(&ready), None);
        let added = "The bridge added this result after the author's text above.";
        let text = format!("Ready\n\n{added}\n\nTest run {RUN} (pass) on linux/x86_64.");
        ready.body["text"] = json!(text);
        assert_eq!(named(&ready), Some(RUN));
        let role = ready.env.role.take();
        assert_eq!(named(&ready), None);
        for other in ["designer", "pin-updater"] {
            ready.env.role = Some(other.into());
            assert_eq!(named(&ready), None, "{other}");
        }
        ready.env.role = role;
        for (needs, by_pass) in [
            (json!([]), false),
            (json!(["other"]), false),
            (json!(["other", "tested-alone"]), true),
        ] {
            ready.body["rule"] = json!({"id":"compiler","rev":812,"needs":needs});
            assert_eq!(named(&ready).is_some(), by_pass, "{needs}");
        }
        ready.body["override"] = json!("request-1");
        assert_eq!(named(&ready), None);
    }

    #[test]
    fn a_stated_run_counts_by_any_rule_and_goes_before_the_text() {
        const RUN: &str = "20261220-020200-ab0001";
        const BUILD: &str = "20261220-020100-ab0002";
        let text = include_str!(
            "../../../../../contracts/roles/evt.roles.ready.v1.examples/ok/first-issue-branch.json"
        );
        let mut ready = Message::decode(text.as_bytes(), Place::new("EVT", 1)).unwrap();
        let other = "Test run 20261220-030200-ab0003 (pass) on linux/x86_64.";
        let text = format!("Ready\n\nThe bridge added this result.\n\n{other}");
        ready.body["text"] = json!(text);
        ready.body["tested"] = json!({"run":RUN,"build":BUILD});
        let stated = Some(Pointer {
            run: RUN,
            build: Some(BUILD),
        });
        assert_eq!(named(&ready), stated);
        for needs in [json!([]), json!(["other"]), json!(["tested-alone"])] {
            ready.body["rule"] = json!({"id":"compiler","rev":812,"needs":needs});
            assert_eq!(named(&ready), stated, "{needs}");
        }
        ready.body["override"] = json!("request-1");
        assert_eq!(named(&ready), None);
        ready.body.as_object_mut().unwrap().remove("override");
        // One that cannot be read is no reason to take the text's.
        ready.body["tested"] = json!({"run":RUN});
        assert_eq!(named(&ready), None);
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
        for n in [3, 1, 2, 5, 4, 7, 6, 9, 8] {
            assert!(keep(&mut runs, run(n)));
        }
        assert!(!keep(&mut runs, run(9)));
        let kept: Vec<_> = runs.iter().map(|r| r.seq).collect();
        assert_eq!(kept, (2..=9).collect::<Vec<_>>());
    }
}
