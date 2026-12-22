//! The figures of the step admission rules, changed while the builder runs (hgl-ai#3128).
//! The owner's channels and the operator set one with
//! `hgl-ai rules set builder.<figure>.<host> VALUE --reason TEXT`. Every process of the
//! lane follows the document, a draining one too, so waiting steps see it at once.
use super::*;
use crate::driver::figures;

const RULES: &str = "doc.rules.rules";
/// By host: the figures in force, and what was refused.
pub(crate) const IN_FORCE: &str = "doc.builder.resources.";

type Applied = std::result::Result<Vec<String>, String>;

struct Following {
    worker: Worker,
    /// The set in force: its figures and its pool, with when and by which revision of the
    /// rules document it came. Null on a lane without a step pool.
    good: Value,
    refused: Value,
    written: Option<Value>,
}

impl Worker {
    /// Take the figures that the rules document has now, then each change to them, until
    /// the task is ended. A hub that does not answer leaves the figures as they are.
    pub async fn follow_resources(&self, h: Bus) -> tokio::task::JoinHandle<()> {
        let mut following = Following {
            worker: self.clone(),
            good: Value::Null,
            refused: Value::Null,
            written: None,
        };
        let first = h.doc_get(RULES).await;
        let now = first.as_ref().ok().and_then(Option::as_ref);
        if let Err(error) = following.take(h.as_ref(), now).await {
            tracing::warn!(%error, "cannot record the step figures in force");
        }
        tokio::spawn(async move {
            let clock = h.clock();
            loop {
                if let Err(error) = following.watch(h.as_ref()).await {
                    tracing::warn!(%error, "following the step figures needs retry");
                }
                clock
                    .until(clock.now() + chrono::Duration::seconds(30))
                    .await;
            }
        })
    }
}

impl Following {
    async fn watch(&mut self, h: &dyn Hub) -> Result<()> {
        // The current value comes first.
        let mut changes = h.doc_watch(RULES).await?;
        while let Some(doc) = changes.next().await {
            self.take(h, Some(&doc?)).await?;
        }
        bail!("the watch of {RULES} ended")
    }

    async fn take(&mut self, h: &dyn Hub, doc: Option<&Doc>) -> Result<()> {
        let host = &self.worker.lane.cfg.host;
        let revision = doc.map(|d| d.revision.0);
        let section = doc.map_or(Value::Null, |d| d.value["builder"].clone());
        let (applied, now) = self.apply(section).await?;
        let error = applied.as_ref().err();
        match error {
            None => self.refused = Value::Null,
            Some(error) if self.refused["error"] != *error => {
                tracing::warn!(
                    revision,
                    "step figures refused, the last good set stays: {error}"
                );
                self.refused = json!({"rules_revision":revision,"error":error});
            }
            Some(_) => {}
        }
        if let Some((figures, pool_bytes)) = now {
            let before = &self.good["figures"];
            if *before != figures {
                for (name, value) in figures.as_object().into_iter().flatten() {
                    if !before.is_null() && before[name] != *value {
                        tracing::info!(revision, "{name}: {} -> {value}", before[name]);
                    }
                }
                self.good = json!({"figures":figures,"pool_bytes":pool_bytes,
                    "since":utc_stamp(h.clock().now()),
                    "rules_revision":revision.filter(|_| error.is_none())});
            }
        }
        let unknown = applied.unwrap_or_default();
        let row = json!({"host":host,"in_force":self.good,"refused":self.refused,
            "unknown":unknown});
        // Written when it changes, so other changes to the rules write nothing.
        if self.written.as_ref() != Some(&row) {
            owner::replace(h, &format!("{IN_FORCE}{host}"), row.clone()).await?;
            self.written = Some(row);
        }
        Ok(())
    }

    /// Apply the section: the names there that this version does not know, or why the
    /// last good set stays. And what is in force then, on a lane with a step pool.
    async fn apply(&self, section: Value) -> Result<(Applied, Option<(Value, u64)>)> {
        let lane = self.worker.lane.clone();
        // The pool's ledger is on disk.
        Ok(tokio::task::spawn_blocking(move || {
            let Some(pool) = lane.pool() else {
                return (Ok(Vec::new()), None);
            };
            let applied = figures::live(&lane.cfg.resources, &section, &lane.cfg.host)
                .and_then(|(cfg, unknown)| pool.adjust(&cfg).map(|()| unknown));
            (applied, Some(pool.figures()))
        })
        .await?)
    }
}
