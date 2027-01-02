//! The record is final before its events. Each send has its own stable
//! message id and acknowledgement, so restart can finish the sequence.
use super::*;
use crate::asker::{self, Asker};
use hgl_ai_kit::hub::Seat;

fn change(r: &Value, asker: Option<&Asker>) -> About {
    let about = lane::about(r).clone();
    let mut a: About = serde_json::from_value(about).unwrap_or_default();
    a.repo = Some(r["repo"].as_str().unwrap_or_default().into());
    // Shared work is on no task: the issue that its build or request names
    // would put the run on that issue (`repo`, `head` and `ask` still match
    // a result to its ask).
    if lane::shared(r) {
        a.issue = None;
    }
    a.head = r["head"].as_str().map(String::from);
    if let Some(asker) = asker {
        a.ask = Some(asker.ask.clone());
    }
    a
}
fn run(r: &Value, event: &str) -> Value {
    let mut v = json!({"run":r["id"],"kind":r["kind"],"event":event});
    if r["kind"] == "custom" && r["purpose"] != "custom" {
        v["kind"] = "named".into()
    }
    if let Some(t) = task(r) {
        v["task"] = t
    }
    if plan::fixed::is(r) {
        for k in plan::fixed::SCOPE.iter().chain(&["build", "ask"]) {
            v[*k] = r[*k].clone();
        }
    }
    v
}
/// The major version of the lifecycle and of a run that did not run.
fn version(r: &Value) -> u32 {
    if plan::fixed::is(r) { 2 } else { 1 }
}
pub(super) async fn started(h: &dyn Hub, r: &Value) -> Result<()> {
    let id = field(r, "id")?;
    let asker = asker::of(r)?;
    let mut v = run(r, "started");
    if let Some(b) = r.get("build") {
        v["build"] = b.clone()
    }
    if let Some(asker) = &asker {
        v["asker"] = json!(asker.seat);
    } else {
        v["by"] = r["asked"]["request"]["env"]["sender"]
            .as_str()
            .unwrap_or(match r["purpose"].as_str() {
                Some("gate" | "artifact") => "lander",
                Some("nightly") => "scheduler",
                Some("release") => "release",
                _ => "operator",
            })
            .into();
    }
    if let Some(steps) = plan::selectors(r)? {
        v["tests"] = json!(steps);
    }
    // A whole recipe can be asked for more than once too.
    if !r["times"].is_null() || !v["tests"].is_null() {
        v["times"] = json!(plan::times(&r["times"])?)
    }
    h.publish(
        Draft::new("evt.tester.run", v)
            .v(version(r))
            .id(format!("run-{id}-s"))
            .about(change(r, asker.as_ref())),
    )
    .await?;
    Ok(())
}
pub(super) fn progress(r: &Value, seq: u64, now: &super::progress::Change) -> Draft {
    let (passed, failed, left) = (now.passed, now.failed, now.left);
    let mut fields = vec![
        json!({"name":"passed","value":passed,"unit":"tests"}),
        json!({"name":"failed","value":failed,"unit":"tests"}),
        json!({"name":"suites_left","value":left,"unit":"suites"}),
    ];
    if let Some(name) = &now.suite {
        fields.push(json!({"name":"suite","value":crate::redact::single_line(name, 200)}))
    }
    let mut v = json!({"work":{"kind":"run","id":r["id"]},"fields":fields});
    if let Some(t) = task(r) {
        v["task"] = t
    }
    let id = match rescue::claim(r).1 {
        0 => format!("run-{}-p{seq}", work(r)),
        generation => format!("run-{}-g{generation}-p{seq}", work(r)),
    };
    Draft::new("evt.tester.progress", v)
        .id(id)
        .about(change(r, asker::of(r).ok().flatten().as_ref()))
}
pub(super) async fn mark(h: &dyn Hub, id: &str, flag: &str) -> Result<()> {
    amend(h, id, |r| {
        let owed = r[flag] != true;
        r[flag] = true.into();
        Ok(owed)
    })
    .await
    .map(drop)
}
pub(super) async fn settle(worker: &Worker, h: &dyn Hub, r: &Value) -> Result<()> {
    if r["published"] == true {
        return Ok(());
    }
    let id = field(r, "id")?;
    // Refuse a record with two answers to who asked before any result is sent.
    let asker = asker::of(r)?;
    let mut body = r.clone();
    for k in [
        "asked",
        "about",
        "claims",
        "night_pending",
        "fingerprint",
        "place_wait",
        "test_plan",
        "kept_gate",
        "version",
        "replacement",
        "replaced",
        "taking",
        "freed",
        "sent_start",
        "starting",
        "gone",
        "closed",
        "opening",
        "ended_by",
        "ending",
        "kept",
        "retry_request",
        "automatic_retry",
        "retry_steps",
        "compacted_failure",
        "ready_rebuild",
        "withheld_gate",
        "flakes",
        "sent_end",
        "sent_verdict",
        "published",
    ] {
        body.as_object_mut().unwrap().remove(k);
    }
    // `asked` goes, and a record can name the seat there alone. A reader matches
    // a result to its ask by both.
    if let Some(asker) = &asker {
        let body = body.as_object_mut().unwrap();
        body.remove("notify");
        body.remove("notify_parts");
        match &asker.seat {
            Seat::Control { name } => body.insert("notify".into(), json!(name)),
            parts => body.insert("notify_parts".into(), json!(parts)),
        };
    }
    let about = change(r, asker.as_ref());
    // The end of a main run follows its verdict. No gate, Ready or replacement bears on it.
    if plan::fixed::is(r) && judged(r) && r["sent_verdict"] != true {
        let verdict = Draft::new("evt.tester.verdict", body.clone())
            .v(3)
            .id(format!("run-{id}-v"))
            .about(about.clone());
        h.publish(verdict).await?;
        mark(h, id, "sent_verdict").await?;
    }
    // A run that did not run ends in evt.tester.not_run alone.
    if judged(r) && r["sent_end"] != true {
        let mut ended = run(r, "ended");
        ended["counts"] = json!({
            "passed":r["tests"]["passed"].as_u64().unwrap_or(0),
            "failed":r["tests"]["failed"].as_u64().unwrap_or(0),
            "skipped":r["tests"]["skipped"].as_u64().unwrap_or(0)
        });
        ended["passed"] = (r["status"] == "pass").into();
        h.publish(
            Draft::new("evt.tester.run", ended)
                .v(version(r))
                .id(format!("run-{id}-e"))
                .about(about.clone()),
        )
        .await?;
        mark(h, id, "sent_end").await?;
    }
    if !judged(r) {
        h.publish(
            Draft::new("evt.tester.not_run", body)
                .v(version(r))
                .id(format!("run-{id}-n"))
                .about(about),
        )
        .await?;
    } else {
        if r["kind"] == "release" && r["sent_verdict"] != true {
            if in_force::withheld(worker, h, r).await? {
                return Ok(());
            }
            let mut verdict = body.clone();
            verdict["word"] = r["status"].clone();
            // v1 has no Ready on a merged tree. A Ready of the head alone keeps v1,
            // as its build event does.
            let merged = r["purpose"] == "ready" && r["base_sha"].is_string();
            h.publish(
                Draft::new("evt.tester.verdict", verdict)
                    .v(if merged { 2 } else { 1 })
                    .id(format!("run-{id}-v"))
                    .about(about.clone()),
            )
            .await?;
            mark(h, id, "sent_verdict").await?;
        }
        if let Some(asker) = &asker {
            if body["status"] == "fail" && worker.owns(r) {
                let lane = worker.lane.clone();
                let run = r.clone();
                let mut enriched = body.clone();
                if let Ok(enriched) = tokio::task::spawn_blocking(move || {
                    lane.attach_failure_logs(&run, &mut enriched);
                    enriched
                })
                .await
                {
                    body = enriched;
                }
            }
            // Again, as the verdict can be from before a stop.
            if in_force::withheld(worker, h, r).await? {
                return Ok(());
            }
            // The events alone tell how a retry follows the earlier runs (hgl-ai#2887).
            if !plan::is_replacement(r) {
                let note = body.as_object_mut().unwrap();
                note.remove("replaces");
                note.remove("retry_of");
            }
            let note = Draft::new("note.test", body)
                .id(format!("test-{id}"))
                .about(about);
            match &asker.seat {
                Seat::Control { name } => h.send_note(name, note).await?,
                parts => h.send_note_to(parts, note).await?,
            };
        }
    }
    mark(h, id, "published").await
}
