//! The immutable admission and terminal receipt of a fixed main.
use super::*;

impl Worker {
    pub(super) async fn admit_main(&self, h: &dyn Hub, m: &Message, r: &mut Value) -> Result<()> {
        let b = &m.body;
        let id = field(b, "id")?;
        if let Some(old) = h.doc_get(&key(id)).await? {
            ensure!(old.value["asked"] == r["asked"], IdTaken);
            check_record(&old.value)?;
            return Ok(());
        }
        let lane = self.admin.clone();
        let input = b.clone();
        let tip = tokio::task::spawn_blocking(move || {
            lane.main_tip(
                field(&input, "repo")?,
                field(&input, "unit")?,
                field(&input, "head")?,
                (field(&input, "platform")?, field(&input, "arch")?),
            )
        })
        .await??;
        for k in ["platform", "arch", "batch"] {
            r[k] = b[k].clone();
        }
        r["main_head"] = tip.into();
        r["ask"] = m.env.id.clone().into();
        // The build record is claimed by submit. Bind the other unique key first,
        // so a lost response can only be recovered by the original request.
        let claim = format!(
            "doc.builder.main-ask.{}",
            hgl_ai_kit::hub::key_token(&m.env.id).map_err(anyhow::Error::msg)?
        );
        match h.doc_create(&claim, r["asked"].clone()).await {
            Ok(_) => (),
            Err(HubError::Conflict { .. }) => {
                ensure!(
                    h.doc_get(&claim)
                        .await?
                        .is_some_and(|d| d.value == r["asked"]),
                    IdTaken
                );
            }
            Err(e) => return Err(e.into()),
        }
        Ok(())
    }
}

pub(super) fn finish(r: &mut Value) {
    if r["purpose"] != "main" {
        return;
    }
    for k in [
        "proof",
        "reused",
        "test",
        "tests",
        "worktree",
        "worktree_trigger",
        "base",
        "base_sha",
        "issue",
        "compared",
        "notify",
        "notify_parts",
        "for",
        "without",
        "task",
        "compile_only",
        "handoff",
    ] {
        r.as_object_mut().unwrap().remove(k);
    }
    let plan = r
        .as_object_mut()
        .unwrap()
        .remove("main_plan")
        .unwrap_or_default();
    let mut rows = r["steps"].take().as_array().cloned().unwrap_or_default();
    if judged(r) {
        let mut ordered = Vec::new();
        let mut incomplete = !plan["tests"].is_array() || !plan["build"].is_array();
        for step in plan["build"].as_array().into_iter().flatten() {
            let actual = rows
                .iter()
                .position(|s| s["name"] == step["name"])
                .map(|at| rows.remove(at));
            if step["status"] == "skipped" {
                if step["name"] == "pack"
                    && let Some(pack) = actual.as_ref()
                {
                    let mut skipped = step.clone();
                    if let Some(files) = pack.get("artifacts") {
                        skipped["artifacts"] = files.clone();
                    }
                    incomplete |= pack["status"] != "pass";
                    ordered.push(skipped);
                    continue;
                }
                incomplete |= actual.is_some_and(|s| s["status"] != "skipped");
                ordered.push(step.clone());
            } else {
                let row = actual.unwrap_or_else(|| {
                    json!({"name":step["name"],"status":"not-run",
                    "reason":"earlier build step did not complete"})
                });
                incomplete |= row["status"] != "pass";
                ordered.push(row);
            }
        }
        if r["status"] == "pass" && (incomplete || !rows.is_empty()) {
            r["status"] = "fail".into();
            r["reason"] = "incomplete main build plan".into();
        }
        rows = ordered;
        if r["status"] == "pass" {
            r["handoff"] = json!({"run":crate::build::new_build_id(),"test_plan":plan["tests"]});
        } else if !r["reason"].is_string() {
            r["reason"] = "main build failed".into();
        }
    }
    for row in &mut rows {
        for k in ["selection", "left_for"] {
            row.as_object_mut().unwrap().remove(k);
        }
        if row["status"] == "running" {
            row["status"] = "stopped".into();
        }
        if matches!(
            row["status"].as_str(),
            Some("skipped" | "stopped" | "not-run")
        ) && !row["reason"].is_string()
        {
            row["reason"] = "build stopped or prerequisite did not pass".into();
        }
    }
    r["steps"] = rows.into();
}

/// A restart must not combine a request with another checkout or platform.
pub(super) fn check_record(r: &Value) -> Result<()> {
    let ask = &r["asked"]["request"];
    let b = &ask["body"];
    if r["purpose"] != "main" && b["purpose"] != "main" {
        return Ok(());
    }
    ensure!(
        ask["env"]["sender"] == "operator"
            && ask["env"]["v"] == 4
            && ask["env"]["kind"] == "req.builder.run"
            && ask["env"]["id"] == r["ask"]
            && [
                "id", "purpose", "batch", "unit", "repo", "head", "platform", "arch"
            ]
            .iter()
            .all(|k| r[*k].is_string() && r[*k] == b[*k])
            && (r["checkout_sha"].is_null() || r["checkout_sha"] == r["head"]),
        "inconsistent main build"
    );
    crate::check_head(field(r, "main_head")?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reject_wrong_main_scope_and_identity() {
        for wire in [
            include_str!(
                "../../../../contracts/builder/req.builder.run.v4.examples/reader-bad/issue-in-envelope.json"
            ),
            include_str!(
                "../../../../contracts/builder/req.builder.run.v4.examples/reader-bad/non-operator.json"
            ),
        ] {
            let m = Message::decode(wire.as_bytes(), hgl_ai_kit::Place::new("REQ", 1)).unwrap();
            assert!(request::check(&m).is_err());
        }
        let r:Value=serde_json::from_str(include_str!("../../../../contracts/builder/doc.builder.build.v5.examples/reader-bad/request-head-mismatch.json")).unwrap();
        assert!(check_record(&r).is_err());
    }
    #[test]
    fn incomplete_steps_never_offer_a_test_run() {
        for status in ["pass", "fail", "not-run"] {
            let mut r = json!({"status":status,"purpose":"main","main_plan":{"build":[{"name":"first","status":"planned"},{"name":"second","status":"planned"}],"tests":[]},"steps":[{"name":"first","status":"running"}]});
            finish(&mut r);
            assert_ne!(r["status"], "pass");
            assert!(r.get("handoff").is_none());
            assert_eq!(r["steps"][0]["status"], "stopped");
            if status != "not-run" {
                assert_eq!(r["steps"][1]["status"], "not-run");
            }
        }
    }
}
