//! The immutable admission and terminal receipt of a fixed main.
use super::*;
use futures::{
    FutureExt,
    future::{BoxFuture, Shared},
};

#[derive(Debug, thiserror::Error)]
#[error("main verification pending")]
pub(super) struct Verifying;

pub(super) struct Verification {
    request: Value,
    task: Shared<BoxFuture<'static, Result<String, String>>>,
}

impl Worker {
    // Only verification runs off the serial handler. The kit redelivers the
    // request, and that delivery alone can claim and acknowledge the build.
    fn verified_tip(&self, m: &Message, request: &Value) -> Result<String> {
        let mut checks = self.verifying.lock().unwrap();
        if let Some(check) = checks.get(&m.env.id) {
            ensure!(&check.request == request, IdTaken);
            let result = check.task.clone().now_or_never().context(Verifying)?;
            checks.remove(&m.env.id);
            return result.map_err(anyhow::Error::msg);
        }
        let admin = self.admin.clone();
        let input = m.body.clone();
        let handle = tokio::task::spawn_blocking(move || {
            let only = if input.get("matrix").is_some() {
                None
            } else {
                Some(field(&input, "unit")?)
            };
            let (tip, targets) =
                admin.main_targets(field(&input, "repo")?, field(&input, "head")?, only)?;
            request::check_main_matrix(&input, Some(&targets))?;
            Ok::<_, anyhow::Error>(tip)
        });
        let task = async move {
            handle
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| e.to_string())
        }
        .boxed()
        .shared();
        checks.insert(
            m.env.id.clone(),
            Verification {
                request: request.clone(),
                task,
            },
        );
        Err(Verifying.into())
    }

    pub(super) async fn admit_main(&self, h: &dyn Hub, m: &Message, r: &mut Value) -> Result<()> {
        let b = &m.body;
        let id = field(b, "id")?;
        // Keep the operator's envelope for verification, both claims and replay.
        // A peer may have forwarded a retry of an initially local delivery.
        if m.env.host.is_some() && routing::passed_copy(m)? {
            r["asked"]["request"]["env"]
                .as_object_mut()
                .unwrap()
                .remove("host");
        }
        if let Some(old) = h.doc_get(&key(id)).await? {
            ensure!(old.value["asked"] == r["asked"], IdTaken);
            check_record(&old.value)?;
            return Ok(());
        }
        let tip = self.verified_tip(m, &r["asked"]["request"])?;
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
    normalize(r);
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
        r["total_steps"] = rows.len().into();
        if r["status"] == "pass" {
            r["handoff"] = json!({"run":crate::build::new_build_id(),"test_plan":plan["tests"]});
        } else if !r["reason"].is_string() {
            r["reason"] = "main build failed".into();
        }
    }
    r["steps"] = rows.into();
}

pub(super) fn normalize(r: &mut Value) {
    if r["purpose"] != "main" {
        return;
    }
    // The packer always reports its work as pack. Keep the recipe skip
    // visible even if the host disappears before the archive completes.
    if let Some(name) = r["main_plan"]["archive"].as_str()
        && let Some(at) = r["steps"].as_array().and_then(|rows| {
            rows.iter()
                .position(|row| row["name"] == "pack" && row["status"] != "skipped")
        })
        && let Some(skip) = r["main_plan"]["build"]
            .as_array()
            .and_then(|steps| steps.iter().find(|step| step["name"] == "pack"))
    {
        let name = Value::from(name);
        let skip = skip.clone();
        let rows = r["steps"].as_array_mut().unwrap();
        rows[at]["name"] = name;
        rows.insert(at, skip);
    }
    let terminal = !pending(r);
    for row in r["steps"].as_array_mut().into_iter().flatten() {
        for k in ["selection", "left_for"] {
            row.as_object_mut().unwrap().remove(k);
        }
        if terminal && row["status"] == "running" {
            row["status"] = "stopped".into();
        }
        if matches!(
            row["status"].as_str(),
            Some("skipped" | "stopped" | "not-run")
        ) && row["reason"].as_str().is_none_or(str::is_empty)
        {
            row["reason"] = if !row["trigger_skip"].is_null() {
                "excluded by main trigger"
            } else {
                "build stopped or prerequisite did not pass"
            }
            .into();
        }
    }
}

/// A restart must not combine a request with another checkout or platform.
pub(super) fn check_record(r: &Value) -> Result<()> {
    let ask = &r["asked"]["request"];
    let b = &ask["body"];
    if r["purpose"] != "main" && b["purpose"] != "main" {
        return Ok(());
    }
    let message = Message::decode(&serde_json::to_vec(ask)?, hgl_ai_kit::Place::new("REQ", 1))
        .map_err(anyhow::Error::msg)?;
    request::check(&message)?;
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
    fn queued() -> Value {
        serde_json::from_str(include_str!(
            "../../../../contracts/builder/doc.builder.build.v5.examples/ok/main.json"
        ))
        .unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn main_verification_defers_the_claim_until_redelivery() {
        struct Slow(Mutex<std::sync::mpsc::Receiver<()>>);
        impl Admin for Slow {
            fn main_targets(
                &self,
                _: &str,
                head: &str,
                only: Option<&str>,
            ) -> Result<(String, request::MainTargets)> {
                if only.is_some() {
                    self.0.lock().unwrap().recv()?;
                }
                Ok((
                    head.into(),
                    ["x86_64", "aarch64"]
                        .map(|arch| ("cli".into(), "linux".into(), arch.into()))
                        .into(),
                ))
            }
            fn refresh(&self, _: &str, _: &str) -> Result<()> {
                unreachable!()
            }
            fn remove_place(&self, _: &str, _: &str, _: Option<u64>) -> Result<Value> {
                unreachable!()
            }
        }
        let root = tempfile::tempdir().unwrap();
        let (release, wait) = std::sync::mpsc::channel();
        let worker = super::super::tests::worker(root.path())
            .await
            .with_admin(Arc::new(Slow(Mutex::new(wait))));
        let (memory, _) = hgl_ai_kit::hub::memory::MemoryHub::scripted();
        memory.rights(&crate::rights(true));
        let h: Bus = Arc::new(memory.connect("builder.host-a"));
        let mut r = queued();
        let m = Message::decode(
            &serde_json::to_vec(&r["asked"]["request"]).unwrap(),
            hgl_ai_kit::Place::new("REQ", 1),
        )
        .unwrap();
        assert!(deferred_request(&m));
        let claim = format!(
            "doc.builder.main-ask.{}",
            hgl_ai_kit::hub::key_token(&m.env.id).unwrap()
        );
        let mut incomplete = m.clone();
        incomplete.body["matrix"] =
            json!([{"unit":"cli","platform":"linux","arch":"x86_64","id":m.body["id"]}]);
        request::check(&incomplete).unwrap();
        let pending = worker.request(h.clone(), &incomplete).await.unwrap_err();
        assert!(pending.is::<Verifying>());
        let done = worker.verifying.lock().unwrap()[&m.env.id].task.clone();
        assert!(done.await.unwrap_err().contains("matrix"));
        let refused = worker.request(h.clone(), &incomplete).await.unwrap_err();
        assert!(refused.to_string().contains("matrix"));
        assert!(h.doc_get(&claim).await.unwrap().is_none());
        assert!(
            h.doc_get(&key(field(&m.body, "id").unwrap()))
                .await
                .unwrap()
                .is_none()
        );

        for _ in 0..2 {
            let error = worker.admit_main(h.as_ref(), &m, &mut r).await.unwrap_err();
            assert!(error.is::<Verifying>());
        }
        assert!(h.doc_get(&claim).await.unwrap().is_none());
        let done = worker.verifying.lock().unwrap()[&m.env.id].task.clone();
        release.send(()).unwrap();
        done.await.unwrap();
        let mut deliveries = h.addressed_requests("builder").await.unwrap();
        memory
            .connect("builder.host-b")
            .pass(&m, "host-a")
            .await
            .unwrap();
        let passed = deliveries
            .next()
            .await
            .unwrap()
            .unwrap()
            .message
            .clone()
            .unwrap();
        assert_eq!(passed.env.host.as_deref(), Some("host-a"));
        // The only builder retired while verification was in flight.
        h.doc_create("doc.builder.control.host-a", json!({"state":"retired"}))
            .await
            .unwrap();
        worker.request(h.clone(), &passed).await.unwrap();
        let forwarded = get(h.as_ref(), field(&m.body, "id").unwrap())
            .await
            .unwrap()
            .value;
        assert_eq!(forwarded["asked"], r["asked"]);
        assert_eq!(forwarded["status"], "not-run");
        assert_eq!(forwarded["not_run_cause"], "no-builder");
        assert!(memory.stored().iter().any(|event| {
            event.subject == "evt.builder.not_run" && event.decode().unwrap().env.v == 2
        }));
        assert_eq!(h.doc_get(&claim).await.unwrap().unwrap().value, r["asked"]);
        assert!(worker.verifying.lock().unwrap().is_empty());

        worker.admit_main(h.as_ref(), &m, &mut r).await.unwrap();
        // The same host on the public subject is part of the caller's request.
        let mut addressed = m.clone();
        addressed.env.host = passed.env.host.clone();
        r["asked"]["request"] = addressed.to_json();
        let error = worker
            .admit_main(h.as_ref(), &addressed, &mut r)
            .await
            .unwrap_err();
        assert!(error.is::<IdTaken>());
    }

    #[test]
    fn recovery_checks_the_persisted_main_envelope() {
        check_record(&queued()).unwrap();
        for (key, value) in [
            ("about", json!({"repo":"demo","head":"2".repeat(40)})),
            ("about", json!({"repo":"demo","issue":1})),
            ("seat", json!("seat-a")),
        ] {
            let mut r = queued();
            r["asked"]["request"]["env"][key] = value;
            assert!(check_record(&r).is_err());
        }
    }

    #[test]
    fn failed_archive_keeps_its_reason_and_the_recipe_skip() {
        let mut r = json!({"purpose":"main","status":"fail",
            "main_plan":{"archive":"test-archive","tests":[],"build":[
                {"name":"pack","status":"skipped","reason":"excluded"},
                {"name":"test-archive","status":"planned"}]},
            "steps":[{"name":"pack","status":"fail","reason":"missing binary"}]});
        let mut interrupted = r.clone();
        interrupted["status"] = "running".into();
        interrupted["steps"][0] = json!({"name":"pack","status":"running"});
        normalize(&mut interrupted);
        assert_eq!(interrupted["steps"][1]["name"], "test-archive");
        interrupted["status"] = "not-run".into();
        finish(&mut interrupted);
        assert_eq!(interrupted["steps"][0]["status"], "skipped");
        assert_eq!(interrupted["steps"][1]["status"], "stopped");
        assert_eq!(interrupted["steps"].as_array().unwrap().len(), 2);
        finish(&mut r);
        assert_eq!(r["steps"][0]["status"], "skipped");
        assert_eq!(r["steps"][1]["name"], "test-archive");
        assert_eq!(r["steps"][1]["reason"], "missing binary");
        assert!(r.get("handoff").is_none());
    }

    #[test]
    fn declared_main_coverage_must_match_all_targets() {
        let wire: Value = serde_json::from_str(include_str!(
            "../../../../contracts/builder/req.builder.run.v4.examples/ok/matrix.json"
        ))
        .unwrap();
        let mut body = wire["body"].clone();
        let targets: request::MainTargets = ["x86_64", "aarch64"]
            .map(|arch| ("cli".into(), "linux".into(), arch.into()))
            .into();
        request::check_main_matrix(&body, Some(&targets)).unwrap();
        let mut duplicate = body.clone();
        duplicate["matrix"][1]["id"] = body["id"].clone();
        assert!(request::check_main_matrix(&duplicate, None).is_err());
        let mut extra = body.clone();
        extra["matrix"].as_array_mut().unwrap().push(
            json!({"unit":"kit","platform":"linux","arch":"x86_64","id":"20270101-060000-aa0103"}),
        );
        assert!(request::check_main_matrix(&extra, Some(&targets)).is_err());
        body["matrix"].as_array_mut().unwrap().pop();
        assert!(request::check_main_matrix(&body, Some(&targets)).is_err());
        body.as_object_mut().unwrap().remove("matrix");
        request::check_main_matrix(&body, Some(&targets)).unwrap();
    }

    #[test]
    fn reject_wrong_main_scope_and_identity() {
        for wire in [
            include_str!(
                "../../../../contracts/builder/req.builder.run.v4.examples/reader-bad/matrix-without-own-pair.json"
            ),
            include_str!(
                "../../../../contracts/builder/req.builder.run.v4.examples/reader-bad/matrix-pair-twice.json"
            ),
            include_str!(
                "../../../../contracts/builder/req.builder.run.v4.examples/reader-bad/matrix-own-pair-other-id.json"
            ),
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
