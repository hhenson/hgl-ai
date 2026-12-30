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
        self.watch_until_quiet(h, "kept builds", || self.kept_once(h.as_ref()))
            .await;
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
            if self.owns(&existing.value)
                && existing.value["status"] == "not-run"
                && existing.value["published"] != true
                && existing.value["build"] == b["id"]
                && existing.value["asked"]["event"]["id"] == b["gate"]["event"]
            {
                return self.complete(h, id).await;
            }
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
        self.check_lineage(h, b).await?;
        let event_id = field(&b["gate"], "event")?;
        let event = retry_unreachable(h, id, || async {
            match h.fetch(event_id).await {
                // A tester writes notes but cannot read them. After an event
                // miss the kit refuses the fallback lookup in the note stream.
                Err(HubError::Denied { subject, .. }) if subject == "note.>" => Ok(None),
                result => Ok(result?),
            }
        })
        .await?;
        let Some(event) = event else {
            // Create the terminal record in one write. Even a restart between
            // this claim and publication must never see runnable work.
            let about = serde_json::from_value(b["gate"]["request"]["env"]["about"].clone())?;
            let mut r = self.admitted_run(h, b, &about)?;
            not_run(&mut r, "compiled event is no longer available", None);
            r["ended_at"] = utc_stamp(h.clock().now()).into();
            Self::check_submission(&r)?;
            match h.doc_create(&key(id), r).await {
                Ok(_) => return self.complete(h, id).await,
                Err(HubError::Conflict { .. }) => return Ok(()),
                Err(e) => return Err(e.into()),
            }
        };
        let r = self.kept_run(h, b, &event)?;
        Self::check_submission(&r)?;
        self.note_gate(h, &r).await?;
        self.queue_checked(h, &r, id, false).await?;
        self.drop_replaced(h, &r).await
    }

    // A retry changes the executing build ID but inherits the first request.
    // Only a chain of records for that same reservation can bridge the IDs.
    async fn check_lineage(&self, h: &dyn Hub, b: &Value) -> Result<()> {
        let original = field(&b["asked"]["request"]["body"], "id")?;
        let mut id = field(b, "id")?.to_owned();
        let mut parent = b["reservation_parent"].clone();
        let mut seen = BTreeSet::new();
        while !parent.is_null() {
            ensure!(
                seen.insert(id) && !seen.contains(original),
                "cyclic or extended compile lineage"
            );
            id = parent
                .as_str()
                .context("invalid reservation parent")?
                .to_owned();
            crate::build::check_build_id(&id)?;
            let name = format!("{}{id}", lane::BUILDS);
            let old = h
                .doc_get(&name)
                .await?
                .context("missing reservation parent")?
                .value;
            self.lane.check_build(&name, &old)?;
            ensure!(
                old["asked"]["request"] == b["asked"]["request"]
                    && old["compile_only"] == b["compile_only"],
                "different reservation parent"
            );
            parent = old["reservation_parent"].clone();
        }
        ensure!(id == original, "different original compile");
        Ok(())
    }

    pub(super) fn kept_run(&self, h: &dyn Hub, b: &Value, m: &Message) -> Result<Value> {
        let gate = &b["gate"];
        let host = field(b, "host")?;
        self.lane.check_compiled_event(m)?;
        let about = m
            .env
            .about
            .as_ref()
            .context("missing compiled event scope")?;
        let expected = &gate["request"]["env"]["about"];
        let mut correlated = expected.clone();
        correlated["ask"] = b["asked"]["request"]["env"]["id"].clone();
        let actual = json!(about);
        ensure!(
            gate["event"] == m.env.id
                && m.env.kind == "evt.builder.built"
                && m.env.v == 3
                && (m.env.sender == "builder" || m.env.sender == format!("builder.{host}"))
                && (actual == *expected || actual == correlated)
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
        self.admitted_run(h, b, about)
    }

    fn admitted_run(&self, h: &dyn Hub, b: &Value, event_about: &About) -> Result<Value> {
        let gate = &b["gate"];
        let request = &gate["request"];
        let scope = &request["body"];
        let compile = &b["asked"]["request"];
        let original = &compile["body"];
        let about = &request["env"]["about"];
        ensure!(
            compile["env"]["about"] == *about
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
                && scope["build"] == b["id"]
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
        let mut r = plan::from_event(
            h,
            &self.lane.cfg.host,
            id,
            "evt.builder.built",
            field(gate, "event")?,
            Some(event_about),
            b,
        )?;
        r["kept_gate"] = plan::gate_stamp(b).into();
        plan::same_plan(&r, b)?;
        Ok(r)
    }
}
