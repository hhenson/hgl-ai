//! Which tester acts, where the tester of each host has a hub identity of its
//! own (`tester.<host>`). A run belongs to the host in its record. The first
//! create of that record settles who that is, so each automatic test has one
//! owner, whoever else was given the same event. With one identity for the
//! unit there are no peers, and nothing here changes what it does.
use super::*;
use crate::config::Peer;
use std::collections::BTreeMap;

impl Worker {
    /// Runs are found by the host that they name, so it has to be the one
    /// that the hub proves.
    pub(super) fn check_identity(&self, h: &dyn Hub) -> Result<()> {
        ensure!(
            h.host().is_none_or(|host| host == self.lane.cfg.host),
            "[tester] host is not the host of the hub identity"
        );
        Ok(())
    }

    fn peers(&self, h: &dyn Hub) -> BTreeMap<String, Peer> {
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

    /// The tester for a new run of `v`. This one is up, so it comes first.
    async fn place(&self, h: &dyn Hub, v: &Value) -> Result<Option<String>> {
        if self.lane.here.runs(v) {
            return Ok(Some(self.lane.cfg.host.clone()));
        }
        let mut able = self.peers(h);
        able.retain(|_, p| p.runs(v));
        let mut able: Vec<String> = able.into_keys().collect();
        if able.len() > 1 {
            let rows = records(h).await?;
            able.sort_by_cached_key(|host| {
                let of = |r: &&Value| pending(r) && r["host"] == **host;
                rows.iter().filter(of).count()
            });
        }
        Ok(able.into_iter().next())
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

    /// Before an override saves or changes anything of the run.
    pub(super) fn check_owner(&self, h: &dyn Hub, r: &Value) -> Result<()> {
        ensure!(
            h.host().is_none() || self.owns(r),
            "run belongs to tester {}, address the override to it",
            r["host"].as_str().unwrap_or("unknown")
        );
        Ok(())
    }
}
