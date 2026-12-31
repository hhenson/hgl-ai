//! A task has at most one build that its author asks for (hgl-ai#7372). A later ask at another
//! head ends the one before. Both records are on the hub, so each builder finds this out by
//! itself: as a build begins, as it ends, and when a peer has taken the later ask.
use super::*;

/// Whether an implementor asked for the `iterate` build `r`.
fn by_author(r: &Value) -> bool {
    let env = &r["asked"]["request"]["env"];
    r["purpose"] == "iterate"
        && env["role"] == "implementor"
        && (env["sender"].as_str()).is_some_and(|sender| sender.starts_with("bridge."))
}

/// The ID of the first build for the ask of `r`, which each retry keeps in `asked`.
fn asked_id(r: &Value) -> Option<&str> {
    asked_body(&r["asked"])["id"].as_str()
}

/// The place of the first ask among the requests, in the hub's order: neither the asker's clock
/// nor the ID says it. A place counts within its hub, which the making of EVT dates. `None`:
/// the record is from before builders kept this, so each ask that has an order is newer.
fn order(r: &Value) -> Option<(hgl_ai_kit::Time, u64)> {
    let order = &r["asked_order"];
    let evt = serde_json::from_value(order["evt"].clone()).ok()?;
    Some((evt, order["seq"].as_u64()?))
}

/// Whether the ask of `next` takes the place of the ask of `r`.
fn replaces(next: &Value, r: &Value) -> bool {
    let life = |r: &Value| asked_body(&r["asked"])["life"].clone();
    by_author(next)
        && by_author(r)
        // It is to outlast a new head, by its contract.
        && asked_body(&r["asked"])["measurement"] != true
        // The operator's `fresh` is a start of its own.
        && r["replaces"].is_null()
        && task_issue(r).is_some()
        && task_issue(next) == task_issue(r)
        && next["repo"] == r["repo"]
        && life(next) == life(r)
        && next["head"] != r["head"]
        && order(next) > order(r)
}

pub(super) fn reason(by: &str) -> String {
    format!("ended: replaced by build {by} of a newer head")
}

impl Worker {
    /// Note in `r`, a build that `m` asks for and that is new here, where the ask stands among
    /// the others. A copy that a peer passed on has a place of its own, and so has the same
    /// request sent again. The kit keeps that of the first one (`kit/README.md`).
    pub(super) async fn note_order(&self, h: &dyn Hub, m: &Message, r: &mut Value) -> Result<()> {
        if !by_author(r) {
            return Ok(());
        }
        let route = format!("doc.builder.request-host.{}.{}", m.env.kind, m.env.id);
        let route = h.doc_get(&route).await?;
        let first = route.and_then(|d| d.value["from"]["seq"].as_u64());
        r["asked_order"] = json!({"evt":r["admitted"]["evt"],"seq":first.unwrap_or(m.place.seq)});
        Ok(())
    }

    /// The ID of the build that takes the place of `r`: the one that `r` ended for, else the
    /// newest. A row whose ID is another build's is about to go, and replaces nothing.
    pub(super) async fn superseded(&self, h: &dyn Hub, r: &Value) -> Result<Option<String>> {
        if !by_author(r) {
            return Ok(None);
        }
        if let Some(by) = r["superseded_by"].as_str() {
            return Ok(Some(by.to_owned()));
        }
        let history = self.history(h).await?;
        let rows = history.values().map(|doc| &doc.value);
        let mut newer: Vec<_> = rows.filter(|next| replaces(next, r)).collect();
        newer.sort_by_key(|next| std::cmp::Reverse(order(next)));
        for next in newer {
            if ids::is_own(h, next).await? {
                return Ok(asked_id(next).map(str::to_owned));
            }
        }
        Ok(None)
    }

    /// Stop the builds of this host that a newer one replaces. Each job writes its own end. A
    /// queued build without a job ends as that begins.
    pub(super) async fn stop_superseded(&self, h: &dyn Hub) -> Result<()> {
        let history = self.history(h).await?;
        let rows = history.values().map(|doc| &doc.value);
        for r in rows.filter(|r| pending(r) && r["host"] == self.lane.cfg.host) {
            let Some(by) = self.superseded(h, r).await? else {
                continue;
            };
            let id = field(r, "id")?;
            let cancel = self.active.lock().unwrap().get(id).cloned();
            if let Some(cancel) = cancel {
                tracing::info!(%id, %by, "a newer build of the task replaces this one");
                cancel.cancel();
            } else if self.held_beside(id) && !self.end_asked(h, id).await? {
                self.ask_end(h, id).await?;
            }
        }
        Ok(())
    }

    /// The build `r` is taken: end what it replaces, here and on the other hosts. The build is
    /// accepted already, so a fault here refuses nothing. The next look finds the same.
    pub(super) async fn end_older(&self, h: &dyn Hub, r: &Value) {
        if !by_author(r) {
            return;
        }
        let ended = async {
            self.stop_superseded(h).await?;
            let history = self.history(h).await?;
            // Asked again, only the record has the place of the first ask.
            let Some(r) = history.get(&key(field(r, "id")?)).map(|doc| &doc.value) else {
                return Ok(());
            };
            let older = history.values().map(|doc| &doc.value);
            let hosts: BTreeSet<_> = older
                .filter(|old| pending(old) && replaces(r, old))
                .filter_map(|old| old["host"].as_str())
                .filter(|host| *host != self.lane.cfg.host)
                .collect();
            for host in hosts {
                owner::replace(h, &owner::late_doc(host), json!({})).await?;
            }
            anyhow::Ok(())
        };
        if let Err(error) = ended.await {
            tracing::warn!(id = %r["id"], %error, "cannot end an older build of the task yet");
        }
    }
}
