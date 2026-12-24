//! Ways past the work of a tester that will not come back (hgl-ai#4311). Only its owner
//! ends a run or runs it, so that without this such a run would wait for good, and with
//! it each run that waits for its result.
use super::*;
use hgl_ai_kit::{Alive, Time};

/// `alive.v1`: a service is silent once its sign is older than so many of its beats.
const BEATS: i64 = 3;

impl Worker {
    /// The hub's time now, from a write of this tester.
    async fn hub_now(&self, h: &dyn Hub) -> Result<Time> {
        let name = format!("doc.tester.mark.{}", self.lane.cfg.host);
        loop {
            let written = match h.doc_get(&name).await? {
                None => h.doc_create(&name, json!({})).await,
                Some(d) => h.doc_update(&name, json!({}), d.revision).await,
            };
            match written {
                Ok(_) => return Ok(h.doc_get(&name).await?.context("lost own mark")?.created),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Whether the kit's sign of life of the tester of `host` still holds.
    async fn answers(&self, h: &dyn Hub, host: &str) -> Result<bool> {
        let name = Alive::name("tester", host).map_err(anyhow::Error::msg)?;
        let Some(d) = h.doc_get(&name).await? else {
            return Ok(false);
        };
        let beat = d.value["every_s"].as_u64().unwrap_or(0).min(3600) as i64;
        let holds = chrono::Duration::seconds(beat * BEATS);
        Ok(self.hub_now(h).await? <= d.created + holds)
    }

    /// Before an override saves or changes anything of the run `r`. True: its own tester
    /// will not come back, and this one acts for it. That is so once no setting here names
    /// that tester and it gives no sign of life.
    pub(super) async fn acts_for(&self, h: &dyn Hub, r: &Value, way: &str) -> Result<bool> {
        if self.owns(r) {
            return Ok(false);
        }
        let host = r["host"].as_str().unwrap_or("unknown");
        let named = self.peers(h).contains_key(host);
        if !named && !self.answers(h, host).await? {
            return Ok(true);
        }
        // With one identity for all, whoever has the request does it.
        if h.host().is_none() && way == "fresh" {
            return Ok(false);
        }
        let here = &self.lane.cfg.host;
        let first = match named {
            true => format!("take it out of [tester.peers] on {here}, then"),
            false => "it still gives signs of life: once they stop,".into(),
        };
        bail!(
            "run belongs to tester {host}, address the override to it. If it will not come \
             back: {first} send a new one with --host {here}"
        )
    }

    /// The run that an override names. `end` finds one too that `fresh` promised in the
    /// record of the run that it replaces, if its tester was gone before it queued it.
    pub(super) async fn named(&self, h: &dyn Hub, id: &str, way: &str) -> Result<Doc> {
        crate::build::check_build_id(id)?;
        if let Some(doc) = h.doc_get(&key(id)).await? {
            return Ok(doc);
        }
        if way == "end" {
            let mut rows = records(h).await?.into_iter();
            if let Some(old) = rows.find(|r| r["replacement"]["id"] == id) {
                let run = &old["replacement"];
                ensure!(
                    self.acts_for(h, run, way).await?,
                    "this tester queues run {id} itself: end it then"
                );
                match h.doc_create(&key(id), run.clone()).await {
                    Ok(_) | Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        get(h, id).await
    }

    /// `end` of a run whose tester will not come back.
    pub(super) async fn end_of_gone(&self, h: &dyn Hub, id: &str) -> Result<Doc> {
        let d = amend(h, id, |r| {
            if !pending(r) {
                return Ok(false);
            }
            line::clear(r);
            let host = r["host"].as_str().unwrap_or("unknown");
            let why = format!("ended: tester {host} will not come back");
            not_run(r, &why, Some("ended"));
            r["ended_at"] = utc_stamp(h.clock().now()).into();
            Ok(true)
        })
        .await?;
        if judged(&d.value) {
            return Ok(d);
        }
        announce(h, d.value).await?;
        get(h, id).await
    }
}
