//! The builder authorizes one run by saving its handoff in the build record.
use super::*;

pub(super) const ONCE: &str =
    "the handoff authorizes only its original run. Another run needs a new kept build";

/// A tester may also read the public run form without private bookkeeping.
pub(super) async fn handed(h: &dyn Hub, r: &Value) -> Result<bool> {
    if r["kept_gate"].is_string() {
        return Ok(true);
    }
    if !lane::landing(r) || r["asked"]["event"]["kind"] != "evt.builder.built" {
        return Ok(false);
    }
    let Some(id) = r["build"].as_str() else {
        return Ok(false);
    };
    let doc = h.doc_get(&format!("{}{id}", lane::BUILDS)).await?;
    Ok(doc.is_some_and(|d| {
        d.value["gate"]["run"] == r["id"] && d.value["gate"]["event"] == r["asked"]["event"]["id"]
    }))
}

pub(super) async fn allow_repeat(h: &dyn Hub, r: &Value) -> Result<()> {
    ensure!(!handed(h, r).await?, ONCE);
    Ok(())
}

impl Worker {
    pub(super) async fn kept_error(
        &self,
        h: &dyn Hub,
        r: &Value,
        s: &Summary,
    ) -> Result<Option<String>> {
        let check = match self.lane.build(h, field(r, "build")?).await {
            Ok(b) => plan::check_result(r, &b, s),
            Err(e) if e.is::<HubError>() => return Err(e),
            Err(e) => Err(e),
        };
        Ok(check.err().map(|e| e.to_string()))
    }

    pub(super) async fn recover_kept(&self, h: &dyn Hub, r: &Value) -> Result<()> {
        let why = match serde_json::from_value::<Summary>(r.clone()) {
            Ok(s) => self.kept_error(h, r, &s).await?,
            Err(_) => Some("unreadable kept gate result".into()),
        };
        if let Some(why) = why {
            amend(h, field(r, "id")?, |current| {
                if !self.current(current)
                    || current["published"] == true
                    || current["sent_verdict"] == true
                {
                    return Ok(false);
                }
                not_run(current, &why, None);
                Ok(true)
            })
            .await?;
        }
        Ok(())
    }

    pub(super) async fn watch_kept(&self, h: &Bus) {
        let follow = async {
            let clock = h.clock();
            loop {
                if let Err(e) = self.kept_once(h.as_ref()).await {
                    tracing::warn!(%e,"reopening kept build watch");
                }
                clock
                    .until(clock.now() + chrono::Duration::seconds(1))
                    .await;
            }
        };
        tokio::select! {
            _ = self.quieted() => {}
            _ = follow => {}
        }
    }

    async fn kept_once(&self, h: &dyn Hub) -> Result<()> {
        // Prefix watches replay current values at open, including after a gap.
        let mut builds = h.doc_watch_all(lane::BUILDS).await?;
        while let Some(next) = builds.next().await {
            let doc = next?;
            if doc.is_deleted() || !doc.value["gate"].is_object() {
                continue;
            }
            if let Err(e) = self.take_kept(h, &doc).await {
                if unreachable(&e) {
                    return Err(e);
                }
                tracing::warn!(build=%doc.name,%e,"invalid kept gate");
            }
        }
        bail!("build watch ended")
    }

    pub(super) async fn take_kept(&self, h: &dyn Hub, d: &Doc) -> Result<()> {
        let b = &d.value;
        if !self.claims(h, b) {
            return Ok(());
        }
        self.lane.check_build(&d.name, b)?;
        let id = field(&b["gate"], "run")?;
        crate::build::check_build_id(id)?;
        if let Some(existing) = self.existing_or_peer_claim(h, &key(id), b).await? {
            // Also reconcile a create whose reply was lost on this host.
            if self.owns(&existing.value)
                && existing.value["status"] == "queued"
                && existing.value["build"] == b["id"]
                && existing.value["kept_gate"].is_string()
            {
                let mut intake = self.intake.lock().await;
                if let Some(t) = task(&existing.value) {
                    intake.finish_create(&t.to_string(), id);
                }
                self.register(&mut intake, id, &existing.value);
            }
            return Ok(());
        }
        let event = h
            .fetch(field(&b["gate"], "event")?)
            .await?
            .context("missing compiled event")?;
        let r = self.kept_run(h, b, &event)?;
        Self::check_submission(&r)?;
        self.note_gate(h, &r).await?;
        self.queue_checked(h, &r, id, false).await?;
        self.drop_replaced(h, &r).await
    }

    pub(super) fn kept_run(&self, h: &dyn Hub, b: &Value, m: &Message) -> Result<Value> {
        let gate = &b["gate"];
        let request = &gate["request"];
        let scope = &request["body"];
        let compile = &b["asked"]["request"];
        let original = &compile["body"];
        let about = &request["env"]["about"];
        let host = field(b, "host")?;
        self.lane.check_compiled_event(m)?;
        ensure!(
            gate["event"] == m.env.id
                && m.env.kind == "evt.builder.built"
                && m.env.v == 3
                && (m.env.sender == "builder" || m.env.sender == format!("builder.{host}"))
                && json!(m.env.about) == *about
                && compile["env"]["about"] == *about
                && about["repo"] == b["repo"]
                && about["head"] == b["head"]
                && about["pr"].is_u64()
                && request["env"]["host"] == b["host"]
                && compile["env"]["sender"] == "lander"
                && compile["env"]["v"] == 3
                && original["full"] == true
                && original["issue"] == about["pr"]
                && original["base"] == b["base_sha"]
                && [
                    "id",
                    "head",
                    "repo",
                    "purpose",
                    "unit",
                    "platform",
                    "arch",
                    "compile_only"
                ]
                .iter()
                .all(|k| original[k] == b[k]),
            "different compile request"
        );
        ensure!(
            b["status"] == "pass"
                && b["purpose"] == "gate"
                && b["proof"] == "compiled"
                && [
                    "id",
                    "head",
                    "repo",
                    "purpose",
                    "unit",
                    "platform",
                    "arch",
                    "compile_only",
                    "status",
                    "proof",
                    "host",
                    "tree",
                    "base_sha",
                    "recipe_rev",
                    "steps",
                    "reused",
                    "compared",
                    "packed"
                ]
                .iter()
                .all(|k| m.body[k] == b[k]),
            "different compiled event"
        );
        ensure!(
            scope["build"] == b["id"]
                && scope["stack"] == b["compile_only"]["keep"]["stack"]
                && ["tree", "base_sha", "unit", "platform", "arch", "recipe_rev"]
                    .iter()
                    .all(|k| scope[k] == b[k])
                && (b["unit"] != "repository" || b["compared"] == b["base_sha"])
                && scope["plan"]
                    .as_array()
                    .is_some_and(|rows| !rows.is_empty()),
            "different gate scope"
        );
        let id = field(gate, "run")?;
        let mut r = plan::event(h, &self.lane.cfg.host, id, m, b)?;
        r["kept_gate"] = plan::gate_stamp(b).into();
        plan::same_plan(&r, b)?;
        Ok(r)
    }
}
