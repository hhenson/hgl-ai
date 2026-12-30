//! The build CAS is the only handoff. A request binding also remembers
//! negative decisions when the kit's reply has aged out.
use super::*;
use sha2::{Digest, Sha256};

fn refused(build: &str, kind: &str) -> Reply {
    let reason = match kind {
        "wrong_host" => "Address the builder holding the pack.",
        "not_compiled" => "No matching successful kept compile and published result.",
        "wrong_scope" => "The repository, PR, head or unit differs.",
        "wrong_tree" => "The checkout tree differs.",
        "wrong_base" => "The comparison base differs.",
        "stale_stack" => "This stack generation is different or released.",
        "wrong_platform" => "The platform or processor differs.",
        "pack_expired" => "The pack reservation expired.",
        "pack_missing" => "The producer pack is missing or changed.",
        _ => "The recipes, build results or test plan do not prove the full gate.",
    };
    Reply {
        value: Some(json!({"build":build,"kind":kind})),
        ..Reply::refused(reason)
    }
}

fn accepted(build: &str, run: &str) -> Reply {
    Reply {
        value: Some(json!({"build":build,"id":run})),
        ..Reply::accepted()
    }
}

fn scope_error(r: &Value, m: &Message) -> Option<&'static str> {
    let b = &m.body;
    let ask = &r["asked"]["request"];
    let original = &ask["body"];
    let about = &ask["env"]["about"];
    let keep = &r["compile_only"]["keep"];
    if r["host"].as_str() != m.env.host.as_deref() {
        return Some("wrong_host");
    }
    if r["status"] != "pass"
        || r["proof"] != "compiled"
        || r["purpose"] != "gate"
        || r["id"] != b["build"]
        || !keep.is_object()
        || !r["replaced"].is_null()
        || ask["env"]["sender"] != "lander"
        || ask["env"]["kind"] != "req.builder.run"
        || ask["env"]["v"] != 3
        || original["purpose"] != "gate"
        || !original["steps"].is_null()
        || !r["test_plan"].is_null()
        || !r["tests"].is_null()
        || original["id"] != r["id"] && !r["reservation_parent"].is_string()
        || original["compile_only"] != r["compile_only"]
        || !original["test"].is_null()
        || !r["test"].is_null()
    {
        return Some("not_compiled");
    }
    if *about != json!(m.env.about)
        || !about["pr"].is_u64()
        || original["issue"] != about["pr"]
        || (!r["issue"].is_null() && r["issue"] != about["pr"])
        || r["unit"] != b["unit"]
        || ["repo", "head"].iter().any(|k| r[*k] != about[*k])
        || ["repo", "head", "unit"]
            .iter()
            .any(|k| original[*k] != r[*k])
    {
        return Some("wrong_scope");
    }
    if r["tree"] != b["tree"] {
        return Some("wrong_tree");
    }
    if r["base_sha"] != b["base_sha"] || original["base"] != r["base_sha"] {
        return Some("wrong_base");
    }
    if keep["stack"] != b["stack"] {
        return Some("stale_stack");
    }
    if ["platform", "arch"]
        .iter()
        .any(|k| r[*k] != b[*k] || original[*k] != r[*k])
    {
        return Some("wrong_platform");
    }
    let decoded = Message::decode(ask.to_string().as_bytes(), hgl_ai_kit::Place::new("REQ", 1));
    if !decoded.is_ok_and(|msg| request::check(&msg).is_ok()) {
        return Some("not_compiled");
    }
    None
}

fn rows_match(r: &Value, expected: &Value) -> bool {
    let (Some(rows), Some(plan)) = (r["steps"].as_array(), expected.as_array()) else {
        return false;
    };
    rows.len() == plan.len()
        && plan.iter().zip(rows).all(|(wanted, row)| {
            ["name", "status", "selection", "trigger_skip"]
                .iter()
                .all(|k| wanted[*k] == row[*k])
                && row["left_for"].is_null()
                && row["changed_paths"].is_null()
                && (row["status"] == "pass"
                    || (row["status"] == "skipped"
                        && row["trigger_skip"].is_string()
                        && row["reason"].is_null()))
        })
}

fn matches_plan(r: &Value, b: &Value, text: &str) -> Result<bool> {
    let plan = &r["gate_plan"];
    let job = &r["asked"]["request"]["body"];
    if job["full"] != true
        || !job["worktree_trigger"].is_null()
        || !job["recipe_rev"].is_null() && job["recipe_rev"] != r["recipe_rev"]
        || !r["checked_base"].is_null() && r["checked_base"] != r["base_sha"]
        || !r["without"].is_null()
        || plan["tree"] != r["tree"]
        || plan["base"] != r["base_sha"]
        || plan["recipe_rev"] != r["recipe_rev"]
        || r["recipe_rev"] != b["recipe_rev"]
        || b["test_rev"] != crate::digest(text.as_bytes())
        || !rows_match(r, &plan["build"])
        || r["compile_only"]["quick_steps"]
            .as_array()
            .is_some_and(|quick| {
                quick.iter().any(|name| {
                    name == "compile"
                        || name == "pack"
                        || !r["steps"].as_array().is_some_and(|steps| {
                            steps
                                .iter()
                                .any(|s| s["name"] == *name && s["status"] == "pass")
                        })
                })
            })
        || b["plan"].as_array().is_none_or(Vec::is_empty)
    {
        return Ok(false);
    }
    let tests = crate::Recipe::test_plan(text)?;
    let platform = field(r, "platform")?.parse()?;
    let arch = field(r, "arch")?;
    if r["repo"] != tests.repo || tests.unit.as_ref().is_some_and(|u| r["unit"] != u.as_str()) {
        return Ok(false);
    }
    let steps = tests
        .steps
        .iter()
        .filter(|s| s.applies(platform) && s.on_arch(Some(arch)));
    if r["unit"] == crate::unit::REPOSITORY {
        return Ok(r["compared"] == r["base_sha"]
            && b["plan"] == plan["tests"]
            && steps.map(|s| s.name.as_str()).eq(b["plan"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| row["name"].as_str().unwrap_or_default())));
    }
    let expected: Vec<_> = steps
        .filter(|s| {
            s.on.as_ref()
                .is_none_or(|on| on.iter().any(|t| *t != crate::recipe::StepTrigger::Nightly))
        })
        .map(|s| json!({"name":s.name}))
        .collect();
    Ok(b["plan"] == json!(expected))
}

fn same_request(prior: &Value, m: &Message) -> bool {
    let mut env = prior["env"].clone();
    if let Some(fields) = env.as_object_mut() {
        for field in ["time", "until", "reply"] {
            fields.remove(field);
        }
    }
    env == m.env.fixed() && prior["body"] == m.body
}

impl Worker {
    pub(super) async fn gate(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        if m.env.v != 1 || m.env.sender != "lander" || m.env.reply.is_none() {
            return Ok(Reply::refused("Only the lander may request a full gate."));
        }
        let late = m.env.until.is_none_or(|until| until <= h.clock().now());
        let id = field(&m.body, "build")?;
        crate::build::check_build_id(id)?;
        // A fresh override writes the producer, which may have a different
        // revision from this alias. Hold its lock through the handoff CAS.
        let _marking = self.marking.lock().await;
        let _guard = self.pack_changes.lock().await;
        let locked_at = utc_stamp(h.clock().now());
        let name = format!(
            "doc.builder.gate.{}",
            hex::encode(Sha256::digest(m.env.id.as_bytes()))
        );
        let binding = json!({"env":m.env.fixed(),"body":m.body});
        loop {
            let mut bound = match h.doc_get(&name).await? {
                Some(d) => d,
                None if late => return self.late_gate(h, m, id).await,
                None => match h.doc_create(&name, json!({"request":binding})).await {
                    Ok(_) | Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                },
            };
            if bound.value["request"] != binding {
                return Ok(Reply::refused("Request id already used."));
            }
            if let Some(answer) = bound.value.get("reply") {
                return Ok(serde_json::from_value(answer.clone())?);
            }
            if late {
                return self.late_gate(h, m, id).await;
            }
            let answer = self.admit_gate(h, m, id, &locked_at).await?;
            bound.value["reply"] = json!(answer);
            match h.doc_update(&name, bound.value, bound.revision).await {
                Ok(_) => return Ok(answer),
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    // A lost acknowledgement can leave only the committed gate. A new
    // late envelope cannot use a previous admission for the same scope.
    async fn late_gate(&self, h: &dyn Hub, m: &Message, id: &str) -> Result<Reply> {
        if let Some(d) = h.doc_get(&key(id)).await? {
            let gate = &d.value["gate"];
            if let Some(run) = gate["run"].as_str()
                && gate["request"]["env"]["id"] == m.env.id
                && same_request(&gate["request"], m)
            {
                return Ok(accepted(id, run));
            }
        }
        Ok(Reply::refused("late: received after its until"))
    }

    async fn admit_gate(
        &self,
        h: &dyn Hub,
        m: &Message,
        id: &str,
        locked_at: &str,
    ) -> Result<Reply> {
        let deny = |kind| Ok(refused(id, kind));
        if m.env.host.as_deref() != Some(self.lane.cfg.host.as_str()) {
            return deny("wrong_host");
        }
        loop {
            let Some(mut d) = h.doc_get(&key(id)).await? else {
                return deny("not_compiled");
            };
            let r = &mut d.value;
            let prior = &r["gate"]["request"];
            // A crash after the build CAS may leave only the handoff.
            // Rebinding an id must still compare every fixed field.
            if prior["env"]["id"] == m.env.id && !same_request(prior, m) {
                return Ok(Reply::refused("Request id already used."));
            }
            if let Some(run) = r["gate"]["run"].as_str()
                && [
                    "build",
                    "unit",
                    "tree",
                    "base_sha",
                    "stack",
                    "platform",
                    "arch",
                    "recipe_rev",
                    "test_rev",
                    "plan",
                ]
                .iter()
                .all(|key| prior["body"][*key] == m.body[*key])
                && prior["env"]["about"] == json!(m.env.about)
                && prior["env"]["host"] == self.lane.cfg.host
                && prior["env"]["sender"] == m.env.sender
            {
                return Ok(accepted(id, run));
            }
            if let Some(kind) = scope_error(r, m) {
                return deny(kind);
            }
            if !r["gate"].is_null() {
                return deny("wrong_plan");
            }
            self.inherit_release(h, r).await?;
            if r["reservation_ended"]["reason"] == "release" {
                return deny("stale_stack");
            }
            // The shared pack lock orders admission with release and expiry.
            // Validation and the write may finish after the deadline.
            if !r["reservation_ended"].is_null()
                || locked_at >= field(&r["compile_only"]["keep"], "until")?
            {
                return deny("pack_expired");
            }
            if !r["pack_bytes"].is_u64() {
                return deny("not_compiled");
            }
            if r["removed"] == true {
                return deny("pack_missing");
            }
            let event = format!("result-{id}");
            // Publication precedes its bookkeeping marker. A missing
            // event falls through to notes, which the builder only writes.
            let built = match h.fetch(&event).await {
                Ok(Some(message)) => message,
                Ok(None) => return deny("not_compiled"),
                Err(HubError::Denied { subject, .. }) if subject == "note.>" => {
                    return deny("not_compiled");
                }
                Err(error) => return Err(error.into()),
            };
            if built.env.id != event
                || built.env.kind != "evt.builder.built"
                || built.env.v != 3
                || built.env.sender != h.identity()
                || built.env.about != Some(change(r))
                || [
                    "id",
                    "repo",
                    "unit",
                    "head",
                    "host",
                    "platform",
                    "arch",
                    "tree",
                    "base_sha",
                    "purpose",
                    "status",
                    "proof",
                    "compile_only",
                    "reused",
                ]
                .iter()
                .any(|k| built.body[*k] != r[*k])
            {
                return deny("not_compiled");
            }
            if [
                "recipe_rev",
                "steps",
                "compared",
                "without",
                "test_plan",
                "tests",
                "test",
            ]
            .iter()
            .any(|k| built.body[*k] != r[*k])
            {
                return deny("wrong_plan");
            }
            let producer = work(r).to_owned();
            if producer != id {
                if crate::build::check_build_id(&producer).is_err() {
                    return deny("pack_missing");
                }
                let Some(source) = h.doc_get(&key(&producer)).await? else {
                    return deny("pack_missing");
                };
                let p = &source.value;
                if !p["replaced"].is_null() {
                    return deny("not_compiled");
                }
                if p["tree"] != r["tree"] {
                    return deny("wrong_tree");
                }
                if p["base_sha"] != r["base_sha"] {
                    return deny("wrong_base");
                }
                if p["host"] != r["host"]
                    || r["reused"]["host"] != p["host"]
                    || p["platform"] != r["platform"]
                    || p["arch"] != r["arch"]
                {
                    return deny("wrong_platform");
                }
                if p["id"] != producer
                    || p["status"] != "pass"
                    || p["removed"] == true
                    || p["reused"].is_object()
                {
                    return deny("pack_missing");
                }
                if p["recipe_rev"] != r["recipe_rev"]
                    || !rows_match(p, &r["gate_plan"]["build"])
                    || p["steps"] != r["steps"]
                    || p["compared"] != r["compared"]
                {
                    return deny("wrong_plan");
                }
            }
            match self.verify_pack(h, r).await {
                Ok((size, digest)) if r["pack_bytes"] == size && r["pack_digest"] == digest => {}
                Err(e) if e.is::<HubError>() => return Err(e),
                _ => return deny("pack_missing"),
            }
            let path = self
                .lane
                .cfg
                .root
                .join("artifacts")
                .join(producer)
                .join("pack/tests.toml");
            let Ok(text) = std::fs::read_to_string(path) else {
                return deny("pack_missing");
            };
            if !matches_plan(r, &m.body, &text).unwrap_or(false) {
                return deny("wrong_plan");
            }
            let run = self.gate_run(h, m).await?;
            ensure!(!self.fenced.is_cancelled(), "successor took over");
            // The verified event is the whole publication for a compile.
            // Settle its marker too if the publisher has not yet done so.
            r["published"] = true.into();
            r["gate"] = json!({"request":m.to_json(),"event":event,"run":run});
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => return Ok(accepted(id, &run)),
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    async fn gate_run(&self, h: &dyn Hub, m: &Message) -> Result<String> {
        let rows = self.history(h).await?;
        let stamp = h.clock().now().format("%Y%m%d-%H%M%S").to_string();
        for index in 0.. {
            let hash = crate::digest(format!("{}:gate:{index}", m.env.id).as_bytes());
            let id = format!("{stamp}-{:06x}", hash & 0xffffff);
            if m.body["build"] != id
                && !rows.values().any(|d| d.value["gate"]["run"] == id)
                && h.doc_get(&format!("doc.tester.run.{id}")).await?.is_none()
            {
                // Different hosts can be admitting distinct builds at once.
                let name = format!("doc.builder.gate-run.{id}");
                let owner = json!({"request":m.env.id});
                match h.doc_create(&name, owner.clone()).await {
                    Ok(_) => return Ok(id),
                    Err(HubError::Conflict { .. }) => {
                        if h.doc_get(&name).await?.is_some_and(|d| d.value == owner) {
                            return Ok(id);
                        }
                    }
                    Err(e) => return Err(e.into()),
                }
            }
        }
        unreachable!()
    }
}
