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
        if !plan::ready_release(r) {
            return Ok(None);
        }
        let name = format!("{}{}", lane::BUILDS, field(r, "build")?);
        let Some(build) = h.doc_get(&name).await? else {
            return Ok(None);
        };
        if !plan::placed_ready(r, &build.value) {
            return Ok(None);
        }
        self.lane.check_build(&name, &build.value)?;
        Ok(Some(build.value))
    }

    /// The fence belongs to the original ask and build. A retry has
    /// another run id, and a borrower of the pack has another build.
    pub(super) async fn fenced(&self, h: &dyn Hub, r: &Value) -> Result<bool> {
        if !plan::ready_release(r) {
            return Ok(false);
        }
        let ask = &r["asked"]["event"]["ask"];
        Ok(self.history(h).await?.values().any(|d| {
            let other = &d.value;
            other["ready_rebuild"] == true
                && other["build"] == r["build"]
                && other["asked"]["event"]["ask"] == *ask
        }))
    }

    pub(super) async fn check_repeat(&self, h: &dyn Hub, r: &Value) -> Result<()> {
        ensure!(r["ready_rebuild"] != true, "Ready fenced for rebuild");
        if let Some(build) = self.placed_build(h, r).await? {
            ensure!(!self.fenced(h, r).await?, "Ready fenced for rebuild");
            self.lane.check_placement(r, &build)?;
            self.lane.in_force(h, &build).await?;
        }
        Ok(())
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
        Ok(self.ranked(h, v).await.into_iter().next())
    }

    /// Include the local tester in the same comparison as eligible peers.
    async fn ranked(&self, h: &dyn Hub, v: &Value) -> Vec<String> {
        let mut able = self.peers(h);
        able.insert(self.lane.cfg.host.clone(), self.lane.here.clone());
        able.retain(|_, p| p.runs(v));
        if able.len() <= 1 {
            return able.into_keys().collect();
        }
        let mut saved = None;
        let mut choices = Vec::new();
        for host in able.into_keys() {
            let here = host == self.lane.cfg.host;
            let live = here || self.seen(h, &host).await;
            let (slots, used) = if here {
                let line = self.line.borrow();
                (line.limit(), line.counts().0 as u64)
            } else {
                let name = format!("{}{host}", resources::IN_FORCE);
                let row = h
                    .doc_get(&name)
                    .await
                    .ok()
                    .flatten()
                    .map(|doc| doc.value)
                    .unwrap_or_default();
                let slots = row["in_force"]["figures"]["slots"].as_u64().unwrap_or(1);
                let used = match row["used"].as_u64() {
                    Some(used) => used,
                    None => {
                        let runs = match &saved {
                            Some(runs) => runs,
                            None => saved.insert(records(h).await.unwrap_or_default()),
                        };
                        runs.iter()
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

    /// Each better-placed tester gets one interval to claim the work itself.
    /// A saved claim ends every wait, even if the owner is still selecting builds.
    pub(super) async fn existing_or_peer_claim(
        &self,
        h: &dyn Hub,
        name: &str,
        platform: &Value,
    ) -> Result<Option<Doc>> {
        if let Some(saved) = h.doc_get(name).await? {
            return Ok(Some(saved));
        }
        let order = self.ranked(h, platform).await;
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
                self.place(h, &build).await
            }
            "req.tester.again" => {
                let old = get(h, id).await?.value;
                if old["ready_rebuild"] == true {
                    return Ok(None);
                }
                if let Some(build) = self.placed_build(h, &old).await? {
                    return Ok(installed(&build));
                }
                match installed(&old) {
                    Some(host) if self.runs_on(h, &host, &old) => Ok(Some(host)),
                    // No tester could run it then, or its tester is gone.
                    _ => self.place(h, &old).await,
                }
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
