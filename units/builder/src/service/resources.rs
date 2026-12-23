//! The figures of the step admission rules, changed while the builder runs (hgl-ai#3128).
//! The owner's channels and the operator set one with
//! `hgl-ai rules set builder.<figure>.<host> VALUE --reason TEXT`. Every process of the
//! lane follows the document, a draining one too, so waiting steps see it at once.
use super::*;
use crate::driver::figures;
use hgl_ai_kit::hub::{Revision, Revisions};

const RULES: &str = "doc.rules.rules";
/// By host: the figures in force, and what was refused.
pub(crate) const IN_FORCE: &str = "doc.builder.resources.";

type Applied = std::result::Result<Vec<String>, String>;

struct Following {
    worker: Worker,
    /// The set in force: its figures and its pool, with when and by which revision of the
    /// rules document it came. A lane without a step pool has the artifact limit alone.
    good: Value,
    refused: Value,
    unknown: Vec<String>,
    written: Option<Value>,
}

/// A watch of the rules document and the revision that is applied already. The hub's
/// revisions start again when it is built anew, so they only compare within one watch.
type Watch = (Revisions, Option<Revision>);

impl Worker {
    /// Take the figures that the rules document has now, then each change to them, until
    /// the task is ended. A hub that does not answer leaves the figures as they are.
    pub async fn follow_resources(&self, h: Bus) -> tokio::task::JoinHandle<()> {
        let mut following = Following {
            worker: self.clone(),
            good: Value::Null,
            refused: Value::Null,
            unknown: Vec::new(),
            written: None,
        };
        let mut watch = following.open(h.as_ref()).await;
        tokio::spawn(async move {
            loop {
                let error = match watch {
                    Ok(watch) => following.follow(h.as_ref(), watch).await,
                    Err(error) => error,
                };
                tracing::warn!(%error, "following the step figures needs retry");
                following.pause(h.as_ref()).await;
                watch = following.open(h.as_ref()).await;
            }
        })
    }
}

impl Following {
    /// Watch the document and take it as it is now. The watch is there first: one that
    /// begins without a document may begin after a first one that is written meanwhile.
    async fn open(&mut self, h: &dyn Hub) -> Result<Watch> {
        let changes = h.doc_watch(RULES).await;
        let now = h.doc_get(RULES).await?;
        self.take(h, now.as_ref()).await?;
        Ok((changes?, now.map(|d| d.revision)))
    }

    /// Take each change until the watch ends, which is why it returns. A write of the row
    /// that failed is tried again meanwhile, and stops no change.
    async fn follow(&mut self, h: &dyn Hub, (mut changes, applied): Watch) -> anyhow::Error {
        let mut waits = self.worker.lane.cfg.waits.changes();
        loop {
            tokio::select! {
                doc = changes.next() => {
                    let doc = match doc {
                        Some(Ok(doc)) => doc,
                        Some(Err(error)) => return error.into(),
                        None => return anyhow::anyhow!("the watch of {RULES} ended"),
                    };
                    // The watch begins with a value that may be older than the one taken.
                    // Revision 0 says that the document is gone.
                    let old = doc.revision.0 != 0 && applied.is_some_and(|a| doc.revision < a);
                    if !old && let Err(error) = self.take(h, Some(&doc)).await {
                        return error;
                    }
                }
                Ok(()) = waits.changed() => self.show(h).await,
                () = self.pause(h), if self.written.as_ref() != Some(&self.row()) => {
                    self.show(h).await;
                }
            }
        }
    }

    async fn pause(&self, h: &dyn Hub) {
        let waits = &self.worker.lane.cfg.waits;
        waits.pause(h.clock().as_ref(), |w| w.rules_retry).await;
    }

    async fn take(&mut self, h: &dyn Hub, doc: Option<&Doc>) -> Result<()> {
        // A document that is gone reads as null.
        let doc = doc.filter(|d| !d.value.is_null());
        let revision = doc.map(|d| d.revision.0);
        let section = match doc.map(|d| &d.value) {
            Some(Value::Object(rules)) => rules.get("builder").cloned().unwrap_or_default(),
            other => other.cloned().unwrap_or_default(),
        };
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
        let (figures, pool_bytes) = now;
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
        self.unknown = applied.unwrap_or_default();
        self.show(h).await;
        Ok(())
    }

    fn row(&self) -> Value {
        let cfg = &self.worker.lane.cfg;
        let retry = cfg.waits.get().rules_retry.as_secs();
        json!({"host":cfg.host,"in_force":self.good,"refused":self.refused,
            "unknown":self.unknown,"retry":format!("{retry}s")})
    }

    /// Write the row when it changed, so other changes to the rules write nothing.
    async fn show(&mut self, h: &dyn Hub) {
        let row = self.row();
        if self.written.as_ref() == Some(&row) {
            return;
        }
        let name = format!("{IN_FORCE}{}", self.worker.lane.cfg.host);
        match owner::replace(h, &name, row.clone()).await {
            Ok(_) => self.written = Some(row),
            Err(error) => tracing::warn!(%error, "showing the step figures needs retry"),
        }
    }

    /// Apply the section: the names there that this version does not know, or why the
    /// last good set stays. And what is in force then, with the bytes of the step pool.
    async fn apply(&self, section: Value) -> Result<(Applied, (Value, Option<u64>))> {
        let lane = self.worker.lane.clone();
        // The pool's ledger is on disk.
        Ok(tokio::task::spawn_blocking(move || {
            let pool = lane.pool();
            let applied = figures::live(&lane.cfg.resources, &section, &lane.cfg.host).and_then(
                |(cfg, unknown)| {
                    let artifacts = figures::artifacts(&cfg)?;
                    pool.map_or(Ok(()), |pool| pool.adjust(&cfg))?;
                    lane.artifact_limit.set(artifacts);
                    Ok(unknown)
                },
            );
            let now = match pool {
                Some(pool) => {
                    let (figures, bytes) = pool.figures();
                    (figures, Some(bytes))
                }
                None => {
                    let mib = figures::artifacts_mib(lane.artifact_limit.get());
                    (json!({"step_artifacts_mib":mib}), None)
                }
            };
            (applied, now)
        })
        .await?)
    }
}
