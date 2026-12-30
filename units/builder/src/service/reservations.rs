//! The build record is the reservation. The final CAS publishes the proof and the
//! byte charge together. Reconstruct charges from the hub, including after restart.
use super::*;
use std::{fs, path::Path};

fn live(r: &Value, now: &str) -> bool {
    r["reservation_ended"].is_null()
        && r["compile_only"]["keep"]["until"]
            .as_str()
            .is_some_and(|until| until > now)
}

fn expire(r: &mut Value, now: &str) {
    if r["reservation_ended"].is_null()
        && let Some(until) = r["compile_only"]["keep"]["until"].as_str()
        && until <= now
    {
        r["reservation_ended"] = json!({"at":until,"reason":"deadline"});
    }
}

fn size(dir: &Path) -> Result<u64> {
    let mut total = 0u64;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let bytes = if kind.is_dir() {
            size(&entry.path())?
        } else {
            ensure!(kind.is_file(), "unexpected pack entry");
            entry.metadata()?.len()
        };
        total = total.checked_add(bytes).context("pack too large")?;
    }
    Ok(total)
}

impl Worker {
    pub(super) fn check_deadline(&self, h: &dyn Hub, r: &Value) -> Result<()> {
        let Some(keep) = r["compile_only"].get("keep") else {
            return Ok(());
        };
        let until = crate::parse_stamp(field(keep, "until")?).context("invalid keep deadline")?;
        let span = (until - h.clock().now())
            .to_std()
            .context("keep deadline already passed")?;
        ensure!(
            !span.is_zero() && span <= self.lane.cfg.waits.get().keep_limit,
            "keep deadline outside the allowed interval"
        );
        Ok(())
    }

    pub(super) async fn release_pack(&self, h: &dyn Hub, m: &Message) -> Result<Reply> {
        ensure!(
            m.env.v == 1
                && m.env.sender == "lander"
                && m.env.host.as_deref() == Some(self.lane.cfg.host.as_str()),
            "release requires the owning builder host"
        );
        let id = field(&m.body, "build")?;
        crate::build::check_build_id(id)?;
        self.end_pack(h, id, Some(field(&m.body, "stack")?)).await?;
        Ok(Reply::done())
    }

    // Re-read after validation and again before charging. The link survives
    // a restart or a replacement submitted by a successor.
    pub(super) async fn inherit_end(&self, h: &dyn Hub, r: &mut Value) -> Result<()> {
        let mut parent = r["reservation_parent"].as_str().map(str::to_owned);
        let mut seen = BTreeSet::new();
        while let Some(id) = parent {
            ensure!(seen.insert(id.clone()), "cyclic reservation retry");
            let old = get(h, &id).await?.value;
            ensure!(
                old["compile_only"]["keep"] == r["compile_only"]["keep"],
                "different reservation"
            );
            if let Some(end) = old.get("reservation_ended") {
                if r["reservation_ended"].is_null() {
                    r["reservation_ended"] = end.clone();
                }
                break;
            }
            parent = old["reservation_parent"].as_str().map(str::to_owned);
        }
        expire(r, &utc_stamp(h.clock().now()));
        Ok(())
    }

    pub(super) async fn end_pack(&self, h: &dyn Hub, id: &str, stack: Option<&str>) -> Result<()> {
        let _guard = self.pack_changes.lock().await;
        loop {
            let Some(mut d) = h.doc_get(&key(id)).await? else {
                // Fence the ID before acknowledging a missing record. A delayed
                // original delivery must never recreate the reservation.
                if let Some(stack) = stack {
                    ensure!(
                        ids::hold(h, id, &json!({"released_stack":stack})).await?,
                        "build ID still in use"
                    );
                }
                return Ok(());
            };
            let r = &mut d.value;
            ensure!(r["host"] == self.lane.cfg.host, "different builder");
            if let Some(stack) = stack {
                ensure!(
                    r["compile_only"]["keep"]["stack"] == stack,
                    "different stack generation"
                );
            }
            if !r["reservation_ended"].is_null() {
                return Ok(());
            }
            let now = utc_stamp(h.clock().now());
            expire(r, &now);
            if r["reservation_ended"].is_null() {
                if stack.is_none() {
                    return Ok(());
                }
                r["reservation_ended"] = json!({"at":now,"reason":"release"});
            }
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => return Ok(()),
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    // An end may race a progress snapshot or final write. Only merge it
    // into a pending build still owned by this attempt.
    pub(super) async fn merge_end(&self, h: &dyn Hub, d: &mut Doc) -> Result<bool> {
        let current = h.doc_get(&d.name).await?.context("lost build record")?;
        let r = &current.value;
        if !pending(r)
            || r["reservation_ended"].is_null()
            || r["owner"] != d.value["owner"]
            || r["asked"] != d.value["asked"]
            || r["moved"] != d.value["moved"]
        {
            return Ok(false);
        }
        self.check_owner(r)?;
        d.value["reservation_ended"] = r["reservation_ended"].clone();
        // Release won the CAS while we were measuring. Retention was the
        // only reason to refuse this otherwise successful compilation.
        if d.value["reservation_failed"] == true {
            d.value
                .as_object_mut()
                .unwrap()
                .remove("reservation_failed");
            d.value.as_object_mut().unwrap().remove("reason");
            d.value["status"] = "pass".into();
            d.value["proof"] = "compiled".into();
        }
        d.revision = current.revision;
        Ok(true)
    }

    async fn verify_pack(&self, h: &dyn Hub, r: &Value) -> Result<u64> {
        let producer = work(r).to_owned();
        crate::build::check_build_id(&producer)?;
        let dir = self.lane.cfg.root.join("artifacts").join(&producer);
        let inventory = if r["id"] == producer {
            r.clone()
        } else {
            get(h, &producer).await?.value
        };
        tokio::task::spawn_blocking(move || {
            let bytes = size(&dir)?;
            let artifacts = inventory["steps"]
                .as_array()
                .context("missing pack inventory")?
                .iter()
                .flat_map(|step| step["artifacts"].as_array().into_iter().flatten());
            let resources = inventory["resources"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|resource| resource.get("artifact"));
            let mut manifest = false;
            for item in artifacts.chain(resources) {
                let relative = item
                    .as_str()
                    .and_then(|s| s.strip_prefix("artifacts/"))
                    .context("invalid pack inventory")?;
                ensure!(
                    relative
                        .split('/')
                        .all(|part| !matches!(part, "" | "." | ".."))
                        && dir.join(relative).is_file(),
                    "missing pack file {relative}"
                );
                manifest |= relative == "pack/tests.toml";
            }
            ensure!(manifest, "missing test pack");
            if let Some(expected) = inventory["pack_bytes"].as_u64() {
                ensure!(bytes == expected, "changed pack size");
            }
            Ok(bytes)
        })
        .await?
    }

    async fn reserve_pack(&self, h: &dyn Hub, r: &mut Value, bytes: u64) -> Result<()> {
        let producer = work(r).to_owned();
        let rows = self.history(h).await?;
        let now = utc_stamp(h.clock().now());
        expire(r, &now);
        if !live(r, &now) {
            return Ok(());
        }
        let mut held = BTreeMap::new();
        for doc in rows.values() {
            let other = &doc.value;
            if other["host"] == self.lane.cfg.host
                && live(other, &now)
                && other["proof"] == "compiled"
            {
                held.insert(
                    work(other),
                    other["pack_bytes"]
                        .as_u64()
                        .context("unknown reserved size")?,
                );
            }
        }
        if !held.contains_key(producer.as_str()) {
            let available = held
                .values()
                .fold(self.lane.cfg.waits.get().kept_bytes, |room, n| {
                    room.saturating_sub(*n)
                });
            ensure!(
                bytes <= available,
                "cannot keep pack: need {bytes} bytes, {available} available"
            );
        }
        r["pack_bytes"] = bytes.into();
        Ok(())
    }

    pub(super) async fn store_result(&self, h: &dyn Hub, d: &mut Doc) -> Result<()> {
        let r = &mut d.value;
        if !r["compile_only"].is_object() || r["status"] != "pass" {
            return self.save(h, d).await;
        }
        let passed = |name: &str| {
            r["steps"].as_array().is_some_and(|rows| {
                rows.iter()
                    .any(|s| s["name"] == name && s["status"] == "pass")
            })
        };
        let mut quick = r["compile_only"]["quick_steps"]
            .as_array()
            .into_iter()
            .flatten();
        if !r["tree"].is_string()
            || !r["base_sha"].is_string()
            || !r["without"].is_null()
            || !passed("pack")
            || r["planned"]
                .as_array()
                .is_some_and(|steps| steps.iter().any(|name| !name.as_str().is_some_and(passed)))
            || !quick.all(|name| name.as_str().is_some_and(passed))
        {
            r["status"] = "fail".into();
            r["reason"] = "incomplete compilation or pack".into();
            return self.save(h, d).await;
        }
        let _guard = self.pack_changes.lock().await;
        let bytes = match self.verify_pack(h, &d.value).await {
            Ok(bytes) => bytes,
            Err(error) if error.is::<HubError>() => return Err(error),
            Err(error) => {
                d.value["status"] = "fail".into();
                d.value["reason"] = crate::build::not_run_reason(&error.to_string()).into();
                return self.save(h, d).await;
            }
        };
        if d.value["compile_only"]["keep"].is_object() {
            self.merge_end(h, d).await?;
            self.inherit_end(h, &mut d.value).await?;
            if d.value["reservation_ended"].is_null()
                && let Err(error) = self.reserve_pack(h, &mut d.value, bytes).await
            {
                if error.is::<HubError>() {
                    return Err(error);
                }
                d.value["status"] = "fail".into();
                d.value["reason"] = crate::build::not_run_reason(&error.to_string()).into();
                d.value["reservation_failed"] = true.into();
                return self.save(h, d).await;
            }
        }
        d.value["proof"] = "compiled".into();
        self.save(h, d).await
    }

    pub(super) async fn protected(&self, h: &dyn Hub, id: &str) -> Result<bool> {
        let rows = self.history(h).await?;
        let now = utc_stamp(h.clock().now());
        let mut aliases = BTreeSet::new();
        for doc in rows.values() {
            let r = &doc.value;
            if r["host"] == self.lane.cfg.host && r["proof"] == "compiled" && work(r) == id {
                if live(r, &now) {
                    return Ok(true);
                }
                aliases.insert(field(r, "id")?);
            }
        }
        if aliases.is_empty() {
            return Ok(false);
        }
        if self
            .transfers
            .lock()
            .unwrap()
            .get(id)
            .is_some_and(|end| *end > h.clock().now())
        {
            return Ok(true);
        }
        // The run, including a run on an alias, spans multiple artifact
        // requests and local opens. Its durable row also covers a restart.
        let runs = h.doc_hold("doc.tester.run.").await?.newest().await?;
        Ok(runs.values().any(|doc| {
            let run = &doc.value;
            pending(run)
                && ["build", "for"].iter().any(|key| {
                    run[*key]
                        .as_str()
                        .is_some_and(|build| aliases.contains(build))
                })
        }))
    }

    pub(super) async fn sweep_packs(&self, h: &dyn Hub) -> Result<()> {
        let rows = self.history(h).await?;
        let now = utc_stamp(h.clock().now());
        for doc in rows.values() {
            let r = &doc.value;
            if r["host"] != self.lane.cfg.host {
                continue;
            }
            if r["compile_only"]["keep"].is_object()
                && r["reservation_ended"].is_null()
                && !live(r, &now)
            {
                self.end_pack(h, field(r, "id")?, None).await?;
            }
            if r["prune_pending"] == true && !live(r, &now) {
                self.mark_gone(h, field(r, "id")?, false).await?;
            }
        }
        Ok(())
    }

    pub(super) async fn follow_packs(&self, h: &dyn Hub) {
        loop {
            if let Err(error) = self.sweep_packs(h).await {
                tracing::warn!(%error,"cannot reconcile kept packs");
            }
            self.lane
                .cfg
                .waits
                .pause(h.clock().as_ref(), |w| w.keep_sweep)
                .await;
        }
    }
}
