//! The build record is the reservation. The final CAS publishes the proof and the
//! byte charge together. Reconstruct charges from the hub, including after restart.
use super::*;
use sha2::{Digest, Sha256};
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

async fn pinned(h: &dyn Hub, r: &Value) -> Result<bool> {
    let Some(id) = r["gate"]["run"].as_str() else {
        return Ok(false);
    };
    let Some(doc) = h.doc_get(&format!("doc.tester.run.{id}")).await? else {
        return Ok(true);
    };
    let run = &doc.value;
    Ok(!(run["id"] == id
        && run["build"] == r["id"]
        && run["purpose"] == "gate"
        && run["asked"]["event"]["id"] == r["gate"]["event"]
        && matches!(
            run["status"].as_str(),
            Some("pass" | "fail" | "stopped" | "not-run")
        )))
}

fn size(dir: &Path, hash: &mut Sha256) -> Result<u64> {
    let mut total = 0u64;
    ensure!(dir.symlink_metadata()?.is_dir(), "invalid pack directory");
    let mut entries = fs::read_dir(dir)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    hash.update(entries.len().to_be_bytes());
    for entry in entries {
        let name = entry.file_name();
        let bytes = name.as_encoded_bytes();
        hash.update(bytes.len().to_be_bytes());
        hash.update(bytes);
        let kind = entry.file_type()?;
        let bytes = if kind.is_dir() {
            hash.update([0]);
            size(&entry.path(), hash)?
        } else {
            ensure!(kind.is_file(), "unexpected pack entry");
            hash.update([1]);
            let len = entry.metadata()?.len();
            hash.update(len.to_be_bytes());
            ensure!(
                std::io::copy(&mut fs::File::open(entry.path())?, hash)? == len,
                "pack changed"
            );
            len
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
        self.inherit_release(h, r).await?;
        expire(r, &utc_stamp(h.clock().now()));
        Ok(())
    }

    pub(super) async fn inherit_release(&self, h: &dyn Hub, r: &mut Value) -> Result<()> {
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
        Ok(())
    }

    // Either the child is visible to the releasing host, or its creator
    // can already see the parent's end after creating the child. Updating
    // the child revision fences a concurrent final write on any host.
    pub(super) async fn reconcile_retry(&self, h: &dyn Hub, id: &str) -> Result<()> {
        let _guard = self.pack_changes.lock().await;
        self.reconcile_locked(h, id).await
    }

    async fn reconcile_locked(&self, h: &dyn Hub, id: &str) -> Result<()> {
        loop {
            let Some(mut child) = h.doc_get(&key(id)).await? else {
                return Ok(());
            };
            if !child.value["reservation_parent"].is_string()
                || !child.value["reservation_ended"].is_null()
            {
                return Ok(());
            }
            self.inherit_end(h, &mut child.value).await?;
            if child.value["reservation_ended"].is_null() {
                return Ok(());
            }
            match h.doc_update(&child.name, child.value, child.revision).await {
                Ok(_) => return Ok(()),
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub(super) async fn end_pack(&self, h: &dyn Hub, id: &str, stack: Option<&str>) -> Result<()> {
        let _guard = self.pack_changes.lock().await;
        let keep = loop {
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
            let keep = r["compile_only"]["keep"].clone();
            if !r["reservation_ended"].is_null() {
                break keep;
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
                Ok(_) => break keep,
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        };
        if stack.is_some() {
            // Also finish an interrupted release when the caller repeats it.
            let rows = self.history(h).await?;
            for doc in rows.values() {
                let child = &doc.value;
                if child["reservation_parent"].is_string()
                    && child["compile_only"]["keep"] == keep
                    && child["reservation_ended"].is_null()
                {
                    self.reconcile_locked(h, field(child, "id")?).await?;
                }
            }
        }
        Ok(())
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
        d.value.as_object_mut().unwrap().remove("pack_bytes");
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

    pub(super) async fn verify_pack(&self, h: &dyn Hub, r: &Value) -> Result<(u64, String)> {
        let producer = work(r).to_owned();
        crate::build::check_build_id(&producer)?;
        let dir = self.lane.cfg.root.join("artifacts").join(&producer);
        let inventory = if r["id"] == producer {
            r.clone()
        } else {
            get(h, &producer).await?.value
        };
        tokio::task::spawn_blocking(move || {
            let mut hash = Sha256::new();
            let bytes = size(&dir, &mut hash)?;
            let steps = inventory["steps"]
                .as_array()
                .context("missing pack inventory")?;
            let any_cut = crate::build::check_artifacts_total(&inventory["steps"])?;
            let step_artifacts: Vec<&str> = steps
                .iter()
                .flat_map(|step| step["artifacts"].as_array().into_iter().flatten())
                .map(|item| item.as_str().context("invalid pack inventory"))
                .collect::<Result<Vec<_>>>()?;
            let first_attempt_artifacts: Vec<&str> = steps
                .iter()
                .flat_map(|step| {
                    step.get("first_attempt")
                        .and_then(|f| f.get("artifacts"))
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                })
                .map(|item| item.as_str().context("invalid pack inventory"))
                .collect::<Result<Vec<_>>>()?;
            let dir_fd = crate::log::open_dir(&dir)?;
            let file_inventory = match crate::log::open_file(&dir_fd, Path::new("@artifacts.txt")) {
                Ok(mut file) => Some(crate::log::parse_inventory_file(&mut file)?),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                Err(e) => return Err(e.into()),
            };
            if any_cut {
                ensure!(file_inventory.is_some(), "missing artifact inventory");
            }
            let mut manifest = false;
            let mut check_item = |item: &str, count_manifest: bool| -> Result<()> {
                let relative = item
                    .strip_prefix("artifacts/")
                    .context("invalid pack inventory")?;
                ensure!(
                    relative
                        .split('/')
                        .all(|part| !matches!(part, "" | "." | ".."))
                        && dir.join(relative).is_file(),
                    "missing pack file {relative}"
                );
                if count_manifest {
                    manifest |= relative == "pack/tests.toml";
                }
                Ok(())
            };
            if let Some(paths) = &file_inventory {
                for item in step_artifacts.iter().chain(&first_attempt_artifacts) {
                    ensure!(paths.contains(*item), "missing pack file {item}");
                }
                for item in paths {
                    check_item(item, true)?;
                }
            } else {
                // Pre-upgrade builds did not copy `first_attempt.artifacts` into the pack.
                for item in &step_artifacts {
                    check_item(item, true)?;
                }
            }
            for resource in inventory["resources"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|resource| resource.get("artifact"))
            {
                let item = resource.as_str().context("invalid pack inventory")?;
                check_item(item, false)?;
            }
            ensure!(manifest, "missing test pack");
            if let Some(expected) = inventory["pack_bytes"].as_u64() {
                ensure!(bytes == expected, "changed pack size");
            }
            let digest = hex::encode(hash.finalize());
            if let Some(expected) = inventory["pack_digest"].as_str() {
                ensure!(digest == expected, "changed pack contents");
            }
            Ok((bytes, digest))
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
                && other["proof"] == "compiled"
                && (live(other, &now) || pinned(h, other).await?)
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
        let completed = |name: &str| {
            passed(name)
                || r["gate_plan"]["build"].as_array().is_some_and(|expected| {
                    expected.iter().any(|e| {
                        e["name"] == name
                            && e["status"] == "skipped"
                            && e["trigger_skip"].is_string()
                            && r["steps"].as_array().is_some_and(|steps| {
                                steps.iter().any(|s| {
                                    s["name"] == name
                                        && s["status"] == "skipped"
                                        && s["trigger_skip"] == e["trigger_skip"]
                                        && s["left_for"].is_null()
                                })
                            })
                    })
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
            || r["planned"].as_array().is_some_and(|steps| {
                steps
                    .iter()
                    .any(|name| !name.as_str().is_some_and(completed))
            })
            || !quick.all(|name| name.as_str().is_some_and(passed))
        {
            r["status"] = "fail".into();
            r["reason"] = "incomplete compilation or pack".into();
            return self.save(h, d).await;
        }
        let _guard = deadline::waiting(self.pack_changes.lock()).await;
        let (bytes, digest) = match self.verify_pack(h, &d.value).await {
            Ok(bytes) => bytes,
            Err(error) if error.is::<HubError>() => return Err(error),
            Err(error) => {
                d.value["status"] = "fail".into();
                d.value["reason"] = crate::build::not_run_reason(&error.to_string()).into();
                return self.save(h, d).await;
            }
        };
        if d.value["compile_only"]["keep"].is_object() {
            d.value["pack_digest"] = digest.into();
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

    // Named program requests have no run document. Record a renewable
    // transfer lease on the producer, shared by all aliases. Only the
    // renewal schedule is cached, so a restart cannot lose the lease.
    pub(super) async fn hold_transfer(
        &self,
        h: &dyn Hub,
        pack: &ArtifactPack,
        deadline: hgl_ai_kit::Time,
    ) -> Result<bool> {
        let mut renew = pack.renew_after.lock().await;
        if renew.is_some_and(|at| at > h.clock().now()) {
            return Ok(h.clock().now() < deadline);
        }
        let idle = chrono::Duration::from_std(self.lane.cfg.waits.get().transfer_idle)?;
        while h.clock().now() < deadline {
            let mut d = get(h, &pack.summary.id).await?;
            ensure!(d.value["removed"] != true, "no artifacts");
            let now = h.clock().now();
            if now >= deadline {
                break;
            }
            let until = (now + idle).timestamp_millis();
            if d.value["transfer_until"]
                .as_i64()
                .is_none_or(|end| end < until)
            {
                d.value["transfer_until"] = until.into();
                match h.doc_update(&d.name, d.value, d.revision).await {
                    Ok(_) => {}
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
                // The write itself can outlast the lease. Keep the read
                // guard and renew before handing the artifact to the tester.
                if h.clock().now().timestamp_millis() >= until {
                    continue;
                }
            }
            *renew = Some(now + idle / 2);
            return Ok(h.clock().now() < deadline);
        }
        Ok(false)
    }

    pub(super) async fn protected(&self, h: &dyn Hub, id: &str) -> Result<bool> {
        let rows = self.history(h).await?;
        let mut aliases = BTreeSet::new();
        for doc in rows.values() {
            let r = &doc.value;
            if r["host"] == self.lane.cfg.host
                && r["proof"] == "compiled"
                && (work(r) == id || r["id"] == id)
            {
                // A gate write from before restart can still arrive on any
                // alias. Only a recorded end fences that revision. If the
                // gate won first, the end preserves it and its run pins us.
                if (r["compile_only"]["keep"].is_object() && r["reservation_ended"].is_null())
                    || pinned(h, r).await?
                    || r["transfer_until"]
                        .as_i64()
                        .is_some_and(|end| end > h.clock().now().timestamp_millis())
                {
                    return Ok(true);
                }
                aliases.insert(field(r, "id")?);
            }
        }
        if aliases.is_empty() {
            return Ok(false);
        }
        // The run, including a run on an alias, spans multiple artifact
        // requests and local opens. Its durable row also covers a restart.
        let held = self
            .tester_runs
            .get_or_try_init(|| h.doc_hold("doc.tester.run."))
            .await?;
        let runs = held.newest().await?;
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
        let mut prune = Vec::new();
        for doc in rows.values() {
            let r = &doc.value;
            if r["host"] != self.lane.cfg.host {
                continue;
            }
            // A sender can stop between moving a compile and waking us.
            // Dispatch is idempotent and the job claims the current revision.
            if r["status"] == "queued"
                && r["moved"].is_array()
                && crate::lane::compile::kept_repository(asked_body(&r["asked"]))
                && !self.shutdown.is_cancelled()
            {
                let bus = self.own.lock().unwrap().clone();
                if let Some(bus) = bus {
                    self.dispatch(bus, field(r, "id")?.into());
                }
            }
            if r["reservation_parent"].is_string() && live(r, &now) {
                self.reconcile_retry(h, field(r, "id")?).await?;
            }
            if r["compile_only"]["keep"].is_object()
                && r["reservation_ended"].is_null()
                && !live(r, &now)
            {
                self.end_pack(h, field(r, "id")?, None).await?;
            }
            if r["prune_pending"] == true && !live(r, &now) {
                prune.push(field(r, "id")?);
            }
        }
        // The producer may precede its aliases in the snapshot. Finish
        // their end writes first, then recheck protection under the lock.
        for id in prune {
            self.mark_gone(h, id, false).await?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// hgl-ai#8916, hgl-ai#8918: `verify_pack` reads `@artifacts.txt` for cut records
    /// (finding `pack/tests.toml` past the cut), refuses missing `@artifacts.txt` on a cut
    /// record and invalid `artifacts_total`, and keeps working on old uncut builds.
    #[tokio::test(start_paused = true)]
    async fn verify_pack_uses_complete_inventory_for_cut_records_and_keeps_legacy_fallback() {
        let root = tempfile::tempdir().unwrap();
        let cfg = json!({"host":"build-a","root":root.path(),"tree":"unused","checks":"unused",
            "toolchain":"example","resources":{"concurrency":0}});
        let lane = Lane::new(serde_json::from_value(cfg).unwrap())
            .await
            .unwrap();
        let worker = Worker::new(lane);
        let clock = Arc::new(hgl_ai_kit::clock::ScriptedClock::new(
            hgl_ai_kit::Time::UNIX_EPOCH,
        ));
        let h = hgl_ai_kit::hub::memory::MemoryHub::new(clock).connect("builder.build-a");
        let id = "20270102-104346-20f2be";
        let dir = root.path().join("artifacts").join(id);
        std::fs::create_dir_all(dir.join("pack")).unwrap();
        std::fs::create_dir_all(dir.join("check@first")).unwrap();
        std::fs::write(dir.join("pack/a.json"), b"a").unwrap();
        std::fs::write(dir.join("pack/tests.toml"), b"repo = 'hgl-ai'\n").unwrap();
        std::fs::write(dir.join("check@first/partial"), b"p").unwrap();
        std::fs::write(
            dir.join("@artifacts.txt"),
            "artifacts/check@first/partial\nartifacts/pack/a.json\nartifacts/pack/tests.toml\n",
        )
        .unwrap();

        let cut = json!({
            "id": id,
            "steps": [{
                "name": "pack",
                "status": "pass",
                "artifacts": ["artifacts/pack/a.json"],
                "artifacts_total": 2,
                "first_attempt": {
                    "exit": 1, "reason": null, "wall_ms": 1, "log_bytes": 0,
                    "errors": 1, "warnings": 0,
                    "artifacts": [],
                    "artifacts_total": 1
                }
            }]
        });
        assert!(worker.verify_pack(&h, &cut).await.is_ok());

        // Reject reader-bad artifacts_total (not greater than listed length).
        let bad: Value = serde_json::from_str(include_str!(
            "../../../../contracts/builder/summary.v1.examples/reader-bad/artifacts-total-not-greater.json"
        ))
        .unwrap();
        let mut bad_for_id = bad;
        bad_for_id["id"] = id.into();
        assert!(worker.verify_pack(&h, &bad_for_id).await.is_err());

        // Missing @artifacts.txt on a cut record fails.
        std::fs::remove_file(dir.join("@artifacts.txt")).unwrap();
        assert!(worker.verify_pack(&h, &cut).await.is_err());

        // Old uncut record without @artifacts.txt still passes, even when a flaky
        // first attempt listed artifacts that pre-upgrade packs did not copy.
        std::fs::remove_file(dir.join("check@first/partial")).unwrap();
        let legacy = json!({
            "id": id,
            "steps": [{
                "name": "pack",
                "status": "pass",
                "artifacts": ["artifacts/pack/a.json", "artifacts/pack/tests.toml"],
                "first_attempt": {
                    "exit": 1, "reason": null, "wall_ms": 1, "log_bytes": 0,
                    "errors": 1, "warnings": 0,
                    "artifacts": ["artifacts/check@first/partial"]
                }
            }]
        });
        assert!(worker.verify_pack(&h, &legacy).await.is_ok());
    }
}
