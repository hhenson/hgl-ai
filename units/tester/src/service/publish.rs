//! The record is final before its events. Each send has its own stable
//! message id and acknowledgement, so restart can finish the sequence.
use super::*;

fn change(r: &Value) -> About {
    let mut a: About = serde_json::from_value(r["about"].clone()).unwrap_or_default();
    a.repo = Some(r["repo"].as_str().unwrap_or_default().into());
    a.head = r["head"].as_str().map(String::from);
    if a.ask.is_none() {
        a.ask = r["asked"]["event"]["ask"].as_str().map(String::from);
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
    v
}
pub(super) async fn started(h: &dyn Hub, r: &Value) -> Result<()> {
    let id = field(r, "id")?;
    let mut v = run(r, "started");
    if let Some(b) = r.get("build") {
        v["build"] = b.clone()
    }
    if let Some(seat) = r["notify"]
        .as_str()
        .or_else(|| r["asked"]["event"]["notify"].as_str())
    {
        v["asker"] = json!({"kind":"control","name":seat});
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
        v["times"] = json!(r["times"].as_u64().unwrap_or(1))
    }
    h.publish(
        Draft::new("evt.tester.run", v)
            .id(format!("run-{id}-s"))
            .about(change(r)),
    )
    .await?;
    Ok(())
}
pub(super) fn progress(
    r: &Value,
    seq: u64,
    passed: u64,
    failed: u64,
    left: u64,
    suite: Option<&str>,
) -> Draft {
    let mut fields = vec![
        json!({"name":"passed","value":passed,"unit":"tests"}),
        json!({"name":"failed","value":failed,"unit":"tests"}),
        json!({"name":"suites_left","value":left,"unit":"suites"}),
    ];
    if let Some(name) = suite {
        fields.push(json!({"name":"suite","value":crate::redact::single_line(name, 200)}))
    }
    let mut v = json!({"work":{"kind":"run","id":r["id"]},"fields":fields});
    if let Some(t) = task(r) {
        v["task"] = t
    }
    Draft::new("evt.tester.progress", v)
        .id(format!("run-{}-p{seq}", work(r)))
        .about(change(r))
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
pub(super) async fn settle(h: &dyn Hub, r: &Value) -> Result<()> {
    if r["published"] == true {
        return Ok(());
    }
    let id = field(r, "id")?;
    let mut body = r.clone();
    for k in [
        "asked",
        "about",
        "fingerprint",
        "replacement",
        "replaced",
        "taking",
        "tester_owned",
        "apart",
        "freed",
        "sent_start",
        "starting",
        "gone",
        "kept",
        "retry_of",
        "retry_request",
        "flakes",
        "sent_end",
        "sent_verdict",
        "published",
    ] {
        body.as_object_mut().unwrap().remove(k);
    }
    if !plan::is_replacement(r) {
        // Readers take a second result that replaces the same run for a
        // repeat of the first, and would drop this one (hgl-ai#2887).
        body.as_object_mut().unwrap().remove("replaces");
    }
    let about = change(r);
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
                .id(format!("run-{id}-e"))
                .about(about.clone()),
        )
        .await?;
        mark(h, id, "sent_end").await?;
    }
    if !judged(r) {
        h.publish(
            Draft::new("evt.tester.not_run", body)
                .id(format!("run-{id}-n"))
                .about(about),
        )
        .await?;
    } else {
        if r["kind"] == "release" && r["sent_verdict"] != true {
            let mut verdict = body.clone();
            verdict["word"] = r["status"].clone();
            h.publish(
                Draft::new("evt.tester.verdict", verdict)
                    .id(format!("run-{id}-v"))
                    .about(about.clone()),
            )
            .await?;
            mark(h, id, "sent_verdict").await?;
        }
        if let Some(seat) = r["notify"]
            .as_str()
            .or_else(|| r["asked"]["event"]["notify"].as_str())
        {
            ensure!(about.ask.is_some(), "missing note correlation");
            h.send_note(
                seat,
                Draft::new("note.test", body)
                    .id(format!("test-{id}"))
                    .about(about),
            )
            .await?;
        }
    }
    mark(h, id, "published").await
}
