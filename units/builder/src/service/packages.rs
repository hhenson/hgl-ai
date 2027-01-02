use super::*;

pub(super) struct ArtifactPack {
    pub(super) summary: Summary,
    pub(super) inventory: Option<Arc<std::collections::HashSet<String>>>,
    pub(super) compiled: bool,
    pub(super) renew_after: tokio::sync::Mutex<Option<hgl_ai_kit::Time>>,
}

pub(crate) fn release_units<'a>(list: &'a Value, os: &str, arch: &str) -> Result<Vec<&'a str>> {
    let mut seen = BTreeSet::new();
    let mut units = Vec::new();
    for release in list["release"].as_array().context("missing release list")? {
        for platform in release["platform"].as_array().into_iter().flatten() {
            let (name, cpu) = field(platform, "name")?
                .split_once('-')
                .context("bad platform")?;
            let cpu = if cpu == "arm64" { "aarch64" } else { cpu };
            if (name, cpu) != (os, arch) {
                continue;
            }
            for unit in platform["units"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
            {
                if unit != "release" && seen.insert(unit) {
                    ensure!(crate::recipe::unit_ok(unit), "invalid release unit");
                    units.push(unit);
                }
            }
        }
    }
    Ok(units)
}

// The passer can inspect saved records on all hosts. The destination
// additionally checks the actual directory before accepting the input.
pub(super) fn package_available<'a>(
    mut rows: impl Iterator<Item = &'a Value>,
    v: &Value,
    target: &Value,
    host: &str,
    os: &str,
    arch: &str,
) -> bool {
    let usable = |r: &Value| {
        r["repo"] == target["repo"]
            && r["unit"] == v["unit"]
            && r["host"] == host
            && r["platform"] == os
            && r["arch"] == arch
            && r["status"] == "pass"
            && r["without"].is_null()
            && r["replaced"].is_null()
            && r["removed"] != true
    };
    v["purpose"] == "artifact"
        && usable(v)
        && work(v) != target["id"]
        && (v["id"] == work(v) || rows.any(|w| w["id"] == work(v) && usable(w)))
}

impl Worker {
    /// The newest package of `unit` at `version` that is here for the release `r`.
    pub(super) fn package<'a>(
        &self,
        rows: &[&'a Value],
        r: &Value,
        unit: &str,
        version: &str,
    ) -> Option<&'a Value> {
        let (os, arch) = (self.lane.exec.platform(), self.lane.arch.as_str());
        let host = &self.lane.cfg.host;
        rows.iter().copied().rev().find(|v| {
            v["unit"] == unit
                && v["version"] == version
                && package_available(rows.iter().copied(), v, r, host, os.as_str(), arch)
                && self.has_package(work(v))
        })
    }

    pub(super) async fn prepare_packages(
        &self,
        h: &dyn Hub,
        r: &Value,
        mut job: Prepared,
        cancel: &Cancel,
        told: &tokio::sync::mpsc::UnboundedSender<Part>,
    ) -> Result<Prepared> {
        const PART: &str = "prepare: packages of the release";
        let history = loop {
            let _ = told.send(Part::new(PART));
            let read = async {
                self.refresh_inputs(h, r).await?;
                self.history(h).await
            };
            match self.unless_ended(cancel, read).await {
                Err(error) if error.is::<listed::Unlisted>() => {
                    let _ = told.send(Part {
                        phase: PART.into(),
                        waits_for: Some(listed::waits_for(&error)),
                    });
                    let pause = async {
                        self.result_pause(h).await;
                        Ok(())
                    };
                    self.unless_ended(cancel, pause).await?;
                }
                read => break read?,
            }
        };
        let (worker, input) = (self.clone(), r.clone());
        self.blocking(self.writing(r)?, move || {
            worker.resolve_packages(&values(&history), &mut job, &input)?;
            Ok(job)
        })
        .await?
    }

    pub(super) fn resolve_packages(
        &self,
        rows: &[&Value],
        job: &mut Prepared,
        r: &Value,
    ) -> Result<()> {
        let list = self
            .lane
            .git(&job.ws.src, &["show", "HEAD:units/release/release.toml"])?;
        let list: Value = toml::from_str(&list)?;
        let mut packed = Vec::new();
        let mut builds = BTreeSet::new();
        let os = self.lane.exec.platform().as_str();
        let arch = self.lane.arch.as_str();
        for unit in release_units(&list, os, arch)? {
            let version = self.lane.version(&job.ws.src, &crate::unit::dir(unit))?;
            let Some(found) = self.package(rows, r, unit, &version) else {
                let unit = unit.to_owned();
                return Err(MissingInput { unit, version }.into());
            };
            ensure!(
                self.lane
                    .cfg
                    .root
                    .join("artifacts")
                    .join(work(found))
                    .is_dir(),
                "artifact missing"
            );
            ensure!(builds.insert(work(found)), "duplicate release build");
            packed.push(json!({"unit":unit,"version":version,"platform":os,"arch":arch,"build":work(found)}));
        }
        job.packed = Value::Array(packed);
        job.identity.include_packages(&job.packed);
        job.opts
            .env
            .push(("HGL_AI_PACKED".into(), job.packed.to_string()));
        let root = self.lane.cfg.root.join("artifacts");
        let artifacts = self.lane.inputs(&job.ws, &root, builds)?;
        job.opts.env.push(("HGL_AI_ARTIFACTS".into(), artifacts));
        Ok(())
    }

    pub(super) async fn read(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        if m.env.kind == "req.builder.log" {
            let d = get(h, field(&m.body, "id")?).await?;
            of_own_task(m, &d.value)?;
            let owner = get(h, work(&d.value)).await?;
            ensure!(
                owner.value["host"] == self.lane.cfg.host,
                "different builder"
            );
        }
        let local = m.body["local"] == true
            && h.host() == Some(self.lane.cfg.host.as_str())
            && m.env.host.as_deref() == h.host()
            && m.env.sender.strip_prefix("tester.") == h.host();
        self.local_read_until(h, &m.env.kind, &m.body, local, m.env.until)
            .await
    }

    /// What the build `id` packed here. The artifacts of a passed build never change, so
    /// only the first piece of a build asks the hub (hgl-ai#6604). Once they are removed,
    /// the files say so.
    pub(super) async fn pack(&self, h: &dyn Hub, id: &str) -> Result<Arc<ArtifactPack>> {
        if let Some(pack) = self.packs.get(id, self.lane.cfg.waits.get().artifact_cache) {
            return Ok(pack);
        }
        if let Some(reason) = self.owner_away(h, id, true).await? {
            bail!(reason);
        }
        let d = get(h, id).await?;
        let leader = get(h, work(&d.value)).await?;
        ensure!(
            leader.value["host"] == self.lane.cfg.host,
            "different builder"
        );
        ensure!(
            d.value["status"] == "pass" && leader.value["removed"] != true,
            "no artifacts"
        );
        let compiled = leader.value["proof"] == "compiled";
        let summary: Summary = serde_json::from_value(leader.value)?;
        let root = self.lane.cfg.root.clone();
        let owner_id = summary.id.clone();
        let inventory = tokio::task::spawn_blocking(move || {
            crate::log::read_artifact_inventory(&root, &owner_id)
        })
        .await??
        .map(Arc::new);
        let pack = Arc::new(ArtifactPack {
            compiled,
            summary,
            inventory,
            renew_after: Default::default(),
        });
        self.packs
            .put(id, pack.clone(), self.lane.cfg.waits.get().artifact_cache);
        Ok(pack)
    }

    #[cfg(test)]
    pub(super) async fn local_read(
        &self,
        h: &dyn Hub,
        kind: &str,
        b: &Value,
        local: bool,
    ) -> Result<Reply> {
        self.local_read_until(h, kind, b, local, None).await
    }

    pub(super) async fn local_read_until(
        &self,
        h: &dyn Hub,
        kind: &str,
        b: &Value,
        local: bool,
        until: Option<hgl_ai_kit::Time>,
    ) -> Result<Reply> {
        if kind == "req.builder.artifact" {
            let root = self.lane.cfg.root.clone();
            let reader = self.pack_access.clone().read_owned().await;
            let pack = self.pack(h, field(b, "id")?).await?;
            let step = b["step"].as_str().context("no path")?.to_owned();
            let bytes = b["bytes"].as_str().map(str::to_owned);
            let large = b["large"] == true;
            #[cfg(test)]
            let before_read = self
                .lane
                .cfg
                .script
                .as_ref()
                .and_then(|script| script.artifact_read.lock().unwrap().take());
            let transfer = (pack.compiled && bytes.is_some()).then(|| pack.clone());
            let (value, _reader) = tokio::task::spawn_blocking(move || {
                let value = crate::log::artifact_with_inventory(
                    &root,
                    &pack.summary,
                    pack.inventory.as_deref(),
                    &step,
                    bytes.as_deref(),
                    local,
                    large,
                    #[cfg(test)]
                    before_read,
                )?;
                Ok::<_, anyhow::Error>((value, reader))
            })
            .await??;
            // Keep the read guard until the next piece or local open is
            // protected durably, before returning an offer to the tester.
            if let Some(pack) = transfer {
                let clock = h.clock();
                let deadline =
                    until.unwrap_or_else(|| clock.now() + self.lane.cfg.waits.get().reply_kept);
                // Bound even a stalled write or a wait behind another reader.
                // The tester asks for a refused piece again with a new ID.
                let held = tokio::select! {
                    biased;
                    () = clock.until(deadline) => false,
                    result = self.hold_transfer(h, &pack, deadline) => result?,
                };
                if !held {
                    return Ok(Reply::refused(
                        "transfer deadline passed, ask again with a new id",
                    ));
                }
            }
            return Ok(Reply::value(value));
        }
        let d = get(h, field(b, "id")?).await?;
        let leader = get(h, work(&d.value)).await?;
        let id = field(&leader.value, "id")?;
        let step = b["step"].as_str();
        let bytes = b["bytes"].as_str();
        let gone = || -> Result<Reply> {
            let issue = task_issue(&leader.value).context("log unavailable")?;
            Ok(Reply::value(
                json!({"gone":"with-task","task":{"repo":leader.value["repo"],"issue":issue}}),
            ))
        };
        if leader.value["gone"] == true {
            return gone();
        }
        ensure!(
            !step.is_some_and(|s| s.starts_with("artifacts/")),
            "request an artifact separately"
        );
        let lane = self.lane.clone();
        let log_id = id.to_owned();
        let dir = match tokio::task::spawn_blocking(move || lane.log_dir(&log_id)).await? {
            Ok(dir) => dir,
            Err(_) if get(h, id).await?.value["gone"] == true => return gone(),
            Err(e) => return Err(e),
        };
        let id = id.to_owned();
        let host = self.lane.cfg.host.clone();
        let step = step.map(str::to_owned);
        let bytes = bytes.map(str::to_owned);
        let has_task = task_issue(&leader.value).is_some();
        let value = tokio::task::spawn_blocking(move || {
            match crate::log::saved_redacted(&dir, &id, &host, step.as_deref(), bytes.as_deref()) {
                Ok(data) => Ok(Some(json!({"data":STANDARD.encode(data)}))),
                Err(_) if !dir.exists() && has_task => Ok(None),
                Err(e) => Err(anyhow::anyhow!("{e}")),
            }
        })
        .await??;
        match value {
            Some(value) => Ok(Reply::value(value)),
            None => gone(),
        }
    }
}
