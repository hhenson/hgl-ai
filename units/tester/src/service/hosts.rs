//! Which tester acts, where the tester of each host has a hub identity of its
//! own (`tester.<host>`). A run belongs to the host in its record. The first
//! create settles initial ownership. A transfer after silence compares the
//! same record revision (see `rescue`). With one identity for the
//! unit there are no peers, and nothing here changes what it does.
use super::*;
use crate::config::Peer;
use std::collections::BTreeMap;

impl Worker {
    pub(super) async fn placed_build(&self, h: &dyn Hub, r: &Value) -> Result<Option<Value>> {
        let Some(build) = self.placement(h, r).await? else {
            return Ok(None);
        };
        self.lane.check_build(&build.name, &build.value)?;
        Ok(Some(build.value))
    }

    /// The build of `r` as it is saved, if `r` is its placed Ready.
    pub(super) async fn placement(&self, h: &dyn Hub, r: &Value) -> Result<Option<Doc>> {
        if !plan::ready_release(r) {
            return Ok(None);
        }
        let name = format!("{}{}", lane::BUILDS, field(r, "build")?);
        let build = h.doc_get(&name).await?;
        Ok(build.filter(|b| plan::placed_ready(r, &b.value)))
    }

    /// Runs are found by the host that they name, so it has to be the one
    /// that the hub proves.
    pub(crate) fn check_identity(&self, h: &dyn Hub) -> Result<()> {
        ensure!(
            h.host().is_none_or(|host| host == self.lane.cfg.host),
            "[tester] host is not the host of the hub identity"
        );
        Ok(())
    }

    pub(super) fn peers(&self, h: &dyn Hub) -> BTreeMap<String, Peer> {
        if h.host().is_none() {
            return BTreeMap::new();
        }
        let mut peers = self.lane.figures().peers;
        peers.remove(&self.lane.cfg.host);
        peers
    }

    pub(super) fn owns(&self, r: &Value) -> bool {
        r["host"] == self.lane.cfg.host
    }

    /// Whether this tester takes an automatic test of `v`: it can run it, or
    /// no tester can and one of them has to say so.
    pub(super) fn claims(&self, h: &dyn Hub, v: &Value) -> bool {
        self.lane.here.runs(v) || !self.peers(h).values().any(|p| p.runs(v))
    }

    pub(super) async fn place(&self, h: &dyn Hub, v: &Value) -> Result<Option<String>> {
        Ok(self.ranked(h, v, 0, None, false).await.into_iter().next())
    }

    /// Include the local tester in the same comparison as eligible peers.
    async fn ranked(
        &self,
        h: &dyn Hub,
        v: &Value,
        required: u64,
        excluded: Option<&str>,
        known_budget: bool,
    ) -> Vec<String> {
        let mut able = self.peers(h);
        able.insert(self.lane.cfg.host.clone(), self.lane.here.clone());
        able.retain(|host, p| p.runs(v) && Some(host.as_str()) != excluded);
        if able.len() <= 1 && required == 0 {
            return able.into_keys().collect();
        }
        let mut saved = None;
        let mut choices = Vec::new();
        for host in able.into_keys() {
            let here = host == self.lane.cfg.host;
            let row = if here {
                None
            } else {
                let name = format!("{}{host}", resources::IN_FORCE);
                h.doc_get(&name).await.ok().flatten().map(|doc| doc.value)
            };
            if required != 0 {
                let report = row.as_ref().and_then(|r| r["in_force"].get("pool_bytes"));
                let fits = if here {
                    self.lane
                        .step_budget()
                        .is_none_or(|bytes| bytes >= required)
                } else {
                    report.map_or(!known_budget, |b| {
                        b.as_u64().is_none_or(|bytes| bytes >= required)
                    })
                };
                if !fits {
                    continue;
                }
            }
            let live = here || self.seen(h, &host).await;
            if known_budget && !live {
                continue;
            }
            let (slots, used) = if here {
                let line = self.line.borrow();
                (line.limit(), line.counts().0 as u64)
            } else {
                let row = row.unwrap_or_default();
                let slots = row["in_force"]["figures"]["slots"].as_u64().unwrap_or(1);
                let used = match row["used"].as_u64() {
                    Some(used) => used,
                    None => {
                        let runs = match &saved {
                            Some(runs) => runs,
                            None => saved.insert(self.history(h).await.unwrap_or_default()),
                        };
                        runs.values()
                            .map(|d| &d.value)
                            .filter(|r| pending(r) && r["host"] == host)
                            .count() as u64
                    }
                };
                (slots, used)
            };
            let load = resources::load(h, &host)
                .await
                .map_or(u64::MAX, f64::to_bits);
            choices.push((!live, used >= slots, load, used, !here, host));
        }
        choices.sort_unstable();
        choices
            .into_iter()
            .map(|(_, _, _, _, _, host)| host)
            .collect()
    }

    /// If every compatible host is too small, keep a queued owner to report
    /// the wait and reconsider placement when budgets change.
    pub(super) async fn run_order(
        &self,
        h: &dyn Hub,
        r: &Value,
        required: u64,
        excluded: Option<&str>,
    ) -> Vec<String> {
        let order = self.ranked(h, r, required, excluded, required != 0).await;
        if order.is_empty() && (required != 0 || excluded.is_some()) {
            return self.ranked(h, r, 0, None, false).await;
        }
        order
    }

    /// Each better-placed tester gets one interval to claim the work itself.
    /// A saved claim ends every wait, even if the owner is still selecting builds.
    pub(super) async fn existing_or_peer_claim(
        &self,
        h: &dyn Hub,
        name: &str,
        platform: &Value,
    ) -> Result<Option<Doc>> {
        let order = self.ranked(h, platform, 0, None, false).await;
        self.claim_in_order(h, name, &order).await
    }

    pub(super) async fn claim_in_order(
        &self,
        h: &dyn Hub,
        name: &str,
        order: &[String],
    ) -> Result<Option<Doc>> {
        if let Some(saved) = h.doc_get(name).await? {
            return Ok(Some(saved));
        }
        let rank = order
            .iter()
            .position(|host| host == &self.lane.cfg.host)
            .unwrap_or(0);
        if rank == 0 {
            return Ok(None);
        }
        let clock = h.clock();
        let end = clock.now() + chrono::Duration::seconds(rank as i64);
        tokio::select! {
            biased;
            saved = visible_run(h, name) => saved.map(Some),
            _ = clock.until(end) => Ok(None),
        }
    }

    /// The host that should act on a request that names none. `None` is this
    /// one, which then answers with what is wrong. It writes nothing.
    pub(super) async fn route(&self, h: &dyn Hub, m: &Message) -> Result<Option<String>> {
        let installed = |r: &Value| {
            let host = r["host"].as_str()?;
            (self.owns(r) || self.peers(h).contains_key(host)).then(|| host.to_owned())
        };
        if m.env.kind == "req.tester.programs" {
            if let Some(saved) = h.doc_get(&programs::key(m)).await? {
                return Ok(installed(&saved.value));
            }
            let id = field(&m.body, "build")?;
            crate::build::check_build_id(id)?;
            if let Some(build) = h.doc_get(&format!("{}{id}", lane::BUILDS)).await? {
                return self.place(h, &build.value).await;
            }
            return Ok(None);
        }
        let id = field(&m.body, "id")?;
        crate::build::check_build_id(id)?;
        match m.env.kind.as_str() {
            "req.tester.run" => {
                if let Some(run) = h.doc_get(&key(id)).await? {
                    return Ok(installed(&run.value));
                }
                if m.body["kind"] == "rehearsal" {
                    return Ok(None);
                }
                let build = self.lane.build(h, field(&m.body, "build")?).await?;
                let required = match plan::request_on_build(h, &self.lane.cfg.host, m, &build) {
                    Ok(r) => self
                        .lane
                        .required_step_budget(h, &r, &build)
                        .await
                        .unwrap_or_default(),
                    Err(_) => 0,
                };
                Ok(self
                    .run_order(h, &build, required, None)
                    .await
                    .into_iter()
                    .next())
            }
            "req.tester.again" => {
                let old = get(h, id).await?.value;
                if let Some(build) = self.repeat_build(h, &old).await? {
                    return Ok(installed(&build));
                }
                let excluded = budget_refusal(&old).and(old["host"].as_str());
                let required = match old["build"].as_str() {
                    Some(id) => match self.lane.build(h, id).await {
                        Ok(build) => self
                            .lane
                            .required_step_budget(h, &old, &build)
                            .await
                            .unwrap_or_default(),
                        Err(_) => 0,
                    },
                    None => 0,
                };
                let required = required.max(budget_refusal(&old).unwrap_or(0));
                if required == 0
                    && excluded.is_none()
                    && let Some(host) = installed(&old)
                    && self.runs_on(h, &host, &old)
                {
                    return Ok(Some(host));
                }
                let order = self.run_order(h, &old, required, excluded).await;
                if let Some(host) = installed(&old)
                    && excluded.is_none()
                    && order.contains(&host)
                {
                    return Ok(Some(host));
                }
                Ok(order.into_iter().next())
            }
            "req.tester.log" => {
                let run = get(h, id).await?.value;
                Ok(installed(&get(h, work(&run)).await?.value))
            }
            _ => Ok(None),
        }
    }

    fn runs_on(&self, h: &dyn Hub, host: &str, v: &Value) -> bool {
        if host == self.lane.cfg.host {
            return self.lane.here.runs(v);
        }
        self.peers(h).get(host).is_some_and(|p| p.runs(v))
    }

    pub(super) async fn retry_budget(
        &self,
        h: &dyn Hub,
        r: &Value,
    ) -> Result<(u64, Option<String>)> {
        if let Some(old) = r["retry_of"].as_str()
            && let Some(doc) = h.doc_get(&key(old)).await?
            && let Some(bytes) = budget_refusal(&doc.value)
        {
            return Ok((bytes, doc.value["host"].as_str().map(str::to_owned)));
        }
        Ok((0, None))
    }

    /// Wait until this host can start the run or a peer can take it.
    pub(super) async fn wait_for_budget(
        &self,
        h: &dyn Hub,
        r: &Value,
        required: u64,
        excluded: Option<&str>,
        placed: bool,
    ) -> Result<bool> {
        let id = field(r, "id")?;
        let here = self.lane.cfg.host.as_str();
        let fits = || {
            excluded != Some(here)
                && self
                    .lane
                    .step_budget()
                    .is_none_or(|bytes| bytes >= required)
        };
        let mut local = self.lane.step_figure_changes();
        if fits() {
            return Ok(true);
        }
        let why = format!("waiting for a tester with a step budget of {required} bytes");
        amend(h, id, |row| {
            ensure!(
                self.current(row) && row["status"] == "queued" && row["closed"] != true,
                "ended"
            );
            if row["reason"] == why {
                return Ok(false);
            }
            line::clear(row);
            row["reason"] = why.clone().into();
            Ok(true)
        })
        .await?;
        let mut peers = if !placed && !self.peers(h).is_empty() {
            Some(h.doc_watch_all(resources::IN_FORCE).await?)
        } else {
            None
        };
        let mut presence = if peers.is_some() {
            Some(h.doc_watch_all("doc.tester.alive.").await?)
        } else {
            None
        };
        loop {
            if fits() {
                return Ok(true);
            }
            if peers.is_some()
                && let Some(host) = self
                    .ranked(h, r, required, excluded, true)
                    .await
                    .into_iter()
                    .next()
            {
                if host == here {
                    return Ok(true);
                }
                let mut doc = get(h, id).await?;
                let row = &mut doc.value;
                if !self.current(row) || row["status"] != "queued" || row["closed"] == true {
                    return Ok(false);
                }
                let previous = json!({
                    "host":here,"revision":doc.revision,"until":utc_stamp(h.clock().now()),
                    "state":"queued"
                });
                rescue::append_claim(row, previous)?;
                row["host"] = host.into();
                line::clear(row);
                match h.doc_update(&doc.name, doc.value, doc.revision).await {
                    Ok(_) => return Ok(false),
                    Err(HubError::Conflict { .. }) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            tokio::select! {
                changed = local.changed() => changed?,
                item = async { presence.as_mut().unwrap().next().await }, if presence.is_some() => {
                    item.context("tester presence watch ended")??;
                }
                item = async { peers.as_mut().unwrap().next().await }, if peers.is_some() => {
                    item.context("tester resources watch ended")??;
                }
            }
        }
    }

    /// A request can name a host that cannot run it, or the settings can
    /// change on its way here. It is then refused: a run that ends as not run
    /// would stand in the way of the one that another tester can make.
    pub(super) fn check_here(&self, h: &dyn Hub, m: &Message, r: &Value) -> Result<()> {
        if h.host().is_none() || self.lane.here.runs(r) {
            return Ok(());
        }
        ensure!(
            m.env.host.is_none() && self.claims(h, r),
            "tester {} does not run {}-{} artifacts",
            self.lane.cfg.host,
            r["platform"].as_str().unwrap_or("unknown"),
            r["arch"].as_str().unwrap_or("unknown")
        );
        Ok(())
    }
}

/// Older testers recorded a budget refusal in the step or run reason.
fn budget_refusal(r: &Value) -> Option<u64> {
    if r["status"] != "not-run" {
        return None;
    }
    std::iter::once(&r["reason"])
        .chain(
            r["steps"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|s| &s["reason"]),
        )
        .filter_map(|reason| {
            let (before, _) = reason
                .as_str()?
                .split_once(" bytes, host step budget is ")?;
            before.rsplit_once("requests ")?.1.parse::<u64>().ok()
        })
        .max()
}
