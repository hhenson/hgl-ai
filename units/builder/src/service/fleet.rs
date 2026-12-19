//! The kit delivers a request to the unit. Only the selected host touches
//! its tree. The queue is the set of queued build records. A wake revision
//! carries no work, so a restart can reclaim it without a second inbox.
use super::*;
use hgl_ai_kit::clock::parse_stamp;
use std::collections::BTreeSet;

const LANES: &str = "doc.builder.lane.";
const LEASE: chrono::Duration = chrono::Duration::seconds(90);

async fn replace(h: &dyn Hub, name: &str, v: Value) -> Result<u64> {
    loop {
        let wrote = match h.doc_get(name).await? {
            Some(d) => h.doc_update(name, v.clone(), d.revision).await,
            None => h.doc_create(name, v.clone()).await,
        };
        match wrote {
            Ok(rev) => return Ok(rev.0),
            Err(HubError::Conflict { .. }) => continue,
            Err(e) => return Err(e.into()),
        }
    }
}

fn wake_key(host: &str) -> String {
    format!("doc.builder.wake.{host}")
}

impl Worker {
    fn describe(&self, h: &dyn Hub) -> Value {
        json!({"host":self.lane.cfg.host,"platform":self.lane.exec.platform(),"arch":self.lane.arch,
            "executor":self.lane.exec.kind(),"slots":self.lane.cfg.resources.concurrency.max(1),
            "until":utc_stamp(h.clock().now()+LEASE)})
    }
    pub async fn start(&self, h: Bus) -> Result<tokio::task::JoinHandle<Result<()>>> {
        let host = &self.lane.cfg.host;
        let owner = format!("doc.builder.owner.{host}");
        let generation = replace(
            h.as_ref(),
            &owner,
            json!({"started":utc_stamp(h.clock().now())}),
        )
        .await?;
        let lane = self.lane.clone();
        tokio::task::spawn_blocking(move || {
            lane.exec
                .set_owner(1, generation)
                .and_then(|()| lane.exec.take_over(&Cancel::default()))
                .map_err(|e| anyhow::anyhow!("cannot take over: {e:?}"))
        })
        .await??;
        let mut wake = h.doc_watch(&wake_key(host)).await?;
        let mut ownership = h.doc_watch(&owner).await?;
        self.reconcile_runs(h.clone()).await?;
        let name = format!("{LANES}{host}");
        replace(h.as_ref(), &name, self.describe(h.as_ref())).await?;
        let worker = self.clone();
        Ok(tokio::spawn(async move {
            let clock = h.clock();
            let mut refresh = clock.now() + LEASE / 3;
            loop {
                tokio::select! {
                    changed=ownership.next()=>{
                        if changed.context("lost ownership")??.revision.0!=generation{
                            for c in worker.active.lock().unwrap().values(){c.cancel();}
                            bail!("successor took over")
                        }
                    }
                    _=clock.until(refresh)=>{
                        replace(h.as_ref(),&name,worker.describe(h.as_ref())).await?;
                        refresh=clock.now()+LEASE/3;
                    }
                    change=wake.next()=>{
                        let d=change.context("lane disconnected")??;
                        if let Some(id)=d.value["id"].as_str(){
                            let r=get(h.as_ref(),id).await?;
                            if r.value["status"]=="queued"&&r.value["host"]==worker.lane.cfg.host{worker.dispatch(h.clone(),id.into());}
                        }else if let Some(call)=d.value["call"].as_str(){
                            let worker=worker.clone();
                            let h=h.clone();
                            let call=call.to_owned();
                            tokio::spawn(async move{
                                if let Err(e)=worker.respond(h.as_ref(),&call).await{tracing::warn!(%e,"private request incomplete");}
                            });
                        }
                    }
                }
            }
        }))
    }
    pub async fn withdraw(&self, h: &dyn Hub) -> Result<()> {
        replace(h, &format!("{LANES}{}", self.lane.cfg.host), Value::Null).await?;
        Ok(())
    }

    // v2 choose_serving. Prefer the working tree for a gate, then
    // capacity and relative load. A role defaults to its bridge host.
    pub(super) async fn choose_serving(&self, h: &dyn Hub, r: &mut Value) -> Result<bool> {
        let b = asked_body(&r["asked"]);
        let rows = records(h).await?;
        let origin = r["asked"]["request"]["env"]["sender"]
            .as_str()
            .and_then(|s| s.strip_prefix("bridge."));
        let custom = if let Some(id) = r["for"].as_str() {
            let named = get(h, id).await?;
            let source = get(h, work(&named.value)).await?;
            ensure!(
                named.value["unit"] == r["unit"]
                    && named.value["repo"] == r["repo"]
                    && named.value["status"] == "pass"
                    && source.value["removed"] != true,
                "no matching artifact"
            );
            Some(source.value)
        } else {
            None
        };
        let explicit = b["host"].as_str().or_else(|| {
            if custom.is_none() && b["platform"].is_null() {
                origin
            } else {
                None
            }
        });
        let platform = custom.as_ref().unwrap_or(b);
        let mut candidates = vec![self.describe(h)];
        for key in h.doc_keys(LANES).await? {
            if let Some(d) = h.doc_get(&key).await?
                && d.value["host"] != self.lane.cfg.host
                && d.value["until"]
                    .as_str()
                    .and_then(parse_stamp)
                    .is_some_and(|t| t > h.clock().now())
            {
                candidates.push(d.value);
            }
        }
        let mut ranked = Vec::new();
        for lane in candidates {
            let host = field(&lane, "host")?;
            if explicit.is_some_and(|s| s != host)
                || ["arch", "platform"]
                    .iter()
                    .any(|k| !platform[k].is_null() && platform[k] != lane[k])
            {
                continue;
            }
            if h.doc_get(&format!("doc.builder.control.{host}"))
                .await?
                .is_some_and(|d| d.value["state"] != "active")
            {
                continue;
            }
            let mine = rows.iter().filter(|v| v["host"] == host);
            let holds = mine
                .clone()
                .any(|v| v["repo"] == r["repo"] && v["issue"] == r["issue"] && v["gone"] != true);
            let busy = mine.filter(|v| pending(v)).count() as u64;
            let slots = lane["slots"].as_u64().unwrap_or(1).max(1);
            let preferred = custom.as_ref().is_some_and(|s| s["host"] == host)
                || r["purpose"] == "gate" && holds;
            ranked.push((
                (
                    !preferred,
                    busy >= slots,
                    !holds,
                    busy * 1000 / slots,
                    host.to_owned(),
                ),
                lane,
            ));
        }
        let Some((_, lane)) = ranked.into_iter().min_by_key(|(score, _)| score.clone()) else {
            return Ok(false);
        };
        if let Some(source) = custom {
            r["artifact_source"] = source["id"].clone();
            if lane["host"] != source["host"] {
                r["cold"] = true.into();
            }
        }
        for k in ["host", "platform", "arch", "executor"] {
            r[k] = lane[k].clone();
        }
        Ok(true)
    }

    pub(super) async fn wake(&self, h: Bus, r: &Value) -> Result<()> {
        let id = field(r, "id")?;
        let host = field(r, "host")?;
        if host == self.lane.cfg.host {
            self.dispatch(h, id.into());
        } else {
            replace(h.as_ref(), &wake_key(host), json!({"id":id})).await?;
        }
        Ok(())
    }

    // Bounded, private transfers. A waiter subscribes before waking the
    // owner, and clears the reply immediately after reading it.
    pub(super) async fn call(&self, h: &dyn Hub, host: &str, body: Value) -> Result<Value> {
        let name = format!("doc.builder.transfer.{}", crate::build::new_build_id());
        let clock = h.clock();
        let until = clock.now() + chrono::Duration::minutes(2);
        h.doc_create(
            &name,
            json!({"host":host,"ask":body,"until":utc_stamp(until)}),
        )
        .await?;
        let mut changes = h.doc_watch(&name).await?;
        replace(h, &wake_key(host), json!({"call":name})).await?;
        loop {
            let d = tokio::select! {
                d=changes.next()=>d.context("host disconnected")??,
                _=clock.until(until)=>bail!("builder did not answer")
            };
            if d.value["ask"].is_object() {
                continue;
            }
            h.doc_update(&name, Value::Null, d.revision).await?;
            if let Some(e) = d.value["error"].as_str() {
                bail!("{e}")
            }
            return Ok(d.value["value"].clone());
        }
    }
    async fn respond(&self, h: &dyn Hub, name: &str) -> Result<()> {
        ensure!(
            name.starts_with("doc.builder.transfer."),
            "unknown transfer"
        );
        let Some(d) = h.doc_get(name).await? else {
            return Ok(());
        };
        if d.value["host"] != self.lane.cfg.host
            || !d.value["until"]
                .as_str()
                .and_then(parse_stamp)
                .is_some_and(|until| until > h.clock().now())
        {
            return Ok(());
        }
        let b = &d.value["ask"];
        let result: Result<Value> = async {
            match field(b, "kind")? {
                "end" => {
                    self.end(h, field(b, "id")?).await?;
                    Ok(Value::Null)
                }
                "remove" => {
                    self.remove(h, field(b, "repo")?, b["issue"].as_u64().context("task")?)
                        .await?;
                    Ok(Value::Null)
                }
                kind @ ("req.builder.artifact" | "req.builder.log") => self
                    .local_read(h, kind, &b["body"])
                    .await?
                    .value
                    .context("no data"),
                _ => bail!("invalid transfer"),
            }
        }
        .await;
        let value = match result {
            Ok(value) => json!({"value":value}),
            Err(e) => json!({"error":e.to_string()}),
        };
        h.doc_update(name, value, d.revision).await?;
        Ok(())
    }
    pub(super) async fn remove_everywhere(
        &self,
        h: &dyn Hub,
        repo: &str,
        issue: u64,
    ) -> Result<()> {
        let rows = records(h).await?;
        let hosts: BTreeSet<_> = rows
            .iter()
            .filter(|v| v["repo"] == repo && v["issue"] == issue && v["gone"] != true)
            .filter_map(|v| v["host"].as_str())
            .collect();
        for host in hosts {
            if host == self.lane.cfg.host {
                self.remove(h, repo, issue).await?;
            } else {
                self.call(h, host, json!({"kind":"remove","repo":repo,"issue":issue}))
                    .await?;
            }
        }
        Ok(())
    }
}

impl Worker {
    /// Fetch exactly the files named by the original build. A received
    /// build is invisible until its last range and mode are in place.
    pub(super) async fn materialize(&self, h: &dyn Hub, id: &str) -> Result<bool> {
        use std::{io::Write, os::unix::fs::PermissionsExt};
        let d = get(h, id).await?;
        let r = &d.value;
        ensure!(
            r["status"] == "pass" && r["removed"] != true,
            "no retained artifact"
        );
        let root = self.lane.cfg.root.join("artifacts");
        let dir = root.join(id);
        if dir.is_dir() {
            return Ok(false);
        }
        let host = field(r, "host")?;
        ensure!(host != self.lane.cfg.host, "artifact missing on owner");
        std::fs::create_dir_all(&root)?;
        let stage = tempfile::tempdir_in(&root)?;
        let files = r["steps"]
            .as_array()
            .context("missing steps")?
            .iter()
            .flat_map(|step| step["artifacts"].as_array().into_iter().flatten())
            .filter_map(Value::as_str);
        for file in files {
            let relative = file
                .strip_prefix("artifacts/")
                .context("bad artifact name")?;
            ensure!(
                relative.split('/').all(|s| !matches!(s, "" | "." | "..")),
                "invalid path"
            );
            let dest = stage.path().join(relative);
            std::fs::create_dir_all(dest.parent().unwrap())?;
            let mut out = std::fs::File::create_new(dest)?;
            let mut start = 0;
            loop {
                let range = format!("{}-{}", start, start + crate::log::MAX);
                let part=self.call(h,host,json!({"kind":"req.builder.artifact","body":{"id":id,"step":file,"bytes":range}})).await?;
                let size = part["size"].as_u64().context("no size")?;
                let bytes = STANDARD.decode(field(&part, "data")?)?;
                ensure!(
                    size >= start && bytes.len() as u64 == (size - start).min(crate::log::MAX),
                    "short artifact"
                );
                out.write_all(&bytes)?;
                start += bytes.len() as u64;
                if start == size {
                    let mode = part["mode"].as_u64().context("missing mode")? as u32;
                    out.set_permissions(std::fs::Permissions::from_mode(mode & 0o777))?;
                    break;
                }
            }
        }
        if let Err(e) = std::fs::rename(stage.path(), &dir)
            && !dir.is_dir()
        {
            return Err(e.into());
        }
        Ok(true)
    }
}
