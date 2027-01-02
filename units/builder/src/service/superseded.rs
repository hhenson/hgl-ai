//! A task has at most one build that its author asks for (hgl-ai#7372). A later ask at another
//! head ends the one before. Both records are on the hub, so each builder finds this out by
//! itself: as a build begins, as it ends, and when a peer has taken the later ask.
//! A packaging build leaves the same way for that of a newer landing (hgl-ai#8362).
use super::*;

fn from_author(env: &Value) -> bool {
    env["role"] == "implementor"
        && (env["sender"].as_str()).is_some_and(|sender| sender.starts_with("bridge."))
}

/// Whether an implementor asked for the `iterate` build `r`.
pub(crate) fn by_author(r: &Value) -> bool {
    r["purpose"] == "iterate" && from_author(&r["asked"]["request"]["env"])
}

/// Whether `request` is an implementor's for an `iterate` build.
pub(super) fn author_asks(request: &Value) -> bool {
    request["body"]["purpose"] == "iterate" && from_author(&request["env"])
}

/// The ID of the first build for the ask of `r`, which each retry keeps in `asked`.
fn asked_id(r: &Value) -> Option<&str> {
    asked_body(&r["asked"])["id"].as_str()
}

/// The place of an ask among the requests, in the hub's order: neither the asker's clock nor
/// the ID says it. A place counts within its hub, which the making of EVT dates.
type Order = (hgl_ai_kit::Time, u64);

fn order(evt: &Value, seq: Option<u64>) -> Option<Order> {
    Some((serde_json::from_value(evt.clone()).ok()?, seq?))
}

/// The place of the first request with this ID, which the kit keeps where any builder could
/// take it (`kit/README.md`): a copy that a peer passed on, and the same one sent again, have
/// places of their own.
async fn first_place(h: &dyn Hub, env: &Value) -> Result<Option<u64>> {
    let (Some(kind), Some(id)) = (env["kind"].as_str(), env["id"].as_str()) else {
        return Ok(None);
    };
    let route = h
        .doc_get(&format!("doc.builder.request-host.{kind}.{id}"))
        .await?;
    Ok(route.and_then(|d| d.value["from"]["seq"].as_u64()))
}

/// The place of the request `m`, by its first delivery.
pub(super) async fn asked_at(h: &dyn Hub, m: &Message) -> Result<u64> {
    let env = json!({"kind":m.env.kind,"id":m.env.id});
    Ok(first_place(h, &env).await?.unwrap_or(m.place.seq))
}

/// The order of the ask of `r`. A record from before builders kept it has the place by the
/// kit's, and the hub by the first build for the ask. `None`: nothing tells, so nothing may
/// be concluded.
async fn order_of(h: &dyn Hub, history: &hgl_ai_kit::HeldDocs, r: &Value) -> Result<Option<Order>> {
    let noted = &r["asked_order"];
    if !noted.is_null() {
        return Ok(order(&noted["evt"], noted["seq"].as_u64()));
    }
    let first = asked_id(r).and_then(|id| history.get(&key(id)));
    let Some(first) = first.filter(|d| d.value["asked"] == r["asked"]) else {
        return Ok(None);
    };
    let place = first_place(h, &r["asked"]["request"]["env"]).await?;
    Ok(order(&first.value["admitted"]["evt"], place))
}

/// Whether the ask of `next`, if it is the later one, takes the place of the ask of `r`.
fn rivals(next: &Value, r: &Value) -> bool {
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
}

pub(super) fn reason(by: &str) -> String {
    format!("ended: replaced by build {by} of a newer head")
}

/// As [`Worker::superseded`], by a `history` that the caller has read, so that a look at many
/// builds reads it once.
pub(super) async fn superseded_in(
    h: &dyn Hub,
    history: &hgl_ai_kit::HeldDocs,
    r: &Value,
) -> Result<Option<String>> {
    if !by_author(r) {
        return Ok(None);
    }
    if let Some(by) = r["superseded_by"].as_str() {
        return Ok(Some(by.to_owned()));
    }
    let Some(own) = order_of(h, history, r).await? else {
        return Ok(None);
    };
    let mut newer = Vec::new();
    for next in history.values().map(|doc| &doc.value) {
        if rivals(next, r)
            && let Some(order) = order_of(h, history, next).await?
            && order > own
        {
            newer.push((order, next));
        }
    }
    newer.sort_by_key(|(order, _)| std::cmp::Reverse(*order));
    for (_, next) in newer {
        // As its writer does: a reservation that is only wanted gives way to the record.
        if ids::keeps(h, next).await? {
            return Ok(asked_id(next).map(str::to_owned));
        }
    }
    Ok(None)
}

impl Worker {
    /// Note in `r`, a build that `m` asks for and that is new here, where the ask stands among
    /// the others.
    pub(super) async fn note_order(&self, h: &dyn Hub, m: &Message, r: &mut Value) -> Result<()> {
        if !by_author(r) {
            return Ok(());
        }
        r["asked_order"] = json!({"evt":r["admitted"]["evt"],"seq":asked_at(h, m).await?});
        Ok(())
    }

    /// The ID of the build that takes the place of `r`: the one that `r` ended for, else the
    /// newest. A row whose ID is another build's is about to go, and replaces nothing.
    pub(super) async fn superseded(&self, h: &dyn Hub, r: &Value) -> Result<Option<String>> {
        if !by_author(r) {
            return Ok(None);
        }
        // What the record says needs no other build, so it holds while they cannot be read.
        if let Some(by) = r["superseded_by"].as_str() {
            return Ok(Some(by.to_owned()));
        }
        superseded_in(h, &self.history(h).await?, r).await
    }

    /// The build that takes the place of `r`, be it an author's or a landing's.
    async fn replaced_by(&self, h: &dyn Hub, r: &Value) -> Result<Option<String>> {
        match self.superseded(h, r).await? {
            Some(by) => Ok(Some(by)),
            None => self.replaced_landing(h, r).await,
        }
    }

    /// The newer landing's build for which the build `r` was stopped, here or by the next
    /// builder of this host. That build can have ended since, so this is not looked up again.
    pub(super) async fn stopped_for(&self, h: &dyn Hub, r: &Value) -> Result<Option<String>> {
        if !landing::only_landed(r) {
            return Ok(None);
        }
        let id = field(r, "id")?;
        let cancel = self.active.lock().unwrap().get(id).cloned();
        let by = cancel.and_then(|cancel| cancel.replaced_by());
        if by.is_some() {
            return Ok(by);
        }
        let wish = h.doc_get(&handover::end_doc(id)).await?;
        Ok(wish.and_then(|d| d.value["by"].as_str().map(str::to_owned)))
    }

    /// Stop the builds of this host that a newer one replaces. Each job writes its own end. A
    /// queued build without a job ends as that begins.
    pub(super) async fn stop_superseded(&self, h: &dyn Hub) -> Result<()> {
        let history = self.history(h).await?;
        let rows = history.values().map(|doc| &doc.value);
        for r in rows.filter(|r| pending(r) && r["host"] == self.lane.cfg.host) {
            let Some(by) = self.replaced_by(h, r).await? else {
                continue;
            };
            let id = field(r, "id")?;
            let landed = landing::only_landed(r);
            let cancel = self.active.lock().unwrap().get(id).cloned();
            if let Some(cancel) = cancel {
                tracing::info!(%id, %by, "a newer build replaces this one");
                match landed {
                    true => cancel.cancel_for(&by),
                    false => cancel.cancel(),
                }
            } else if self.held_beside(id) && !self.end_asked(h, id).await? {
                self.ask_end(h, id, landed.then_some(by.as_str())).await?;
            }
        }
        Ok(())
    }

    /// The build `r` is taken: end what it replaces, here and on the other hosts. The build is
    /// accepted already, so a fault here refuses nothing. The next look finds the same.
    pub(super) async fn end_older(&self, h: &dyn Hub, r: &Value) {
        if !by_author(r) && !landing::only_landed(r) {
            return;
        }
        let ended = async {
            self.stop_superseded(h).await?;
            let history = self.history(h).await?;
            let mut hosts = BTreeSet::new();
            for old in history.values().map(|doc| &doc.value) {
                if pending(old)
                    && old["host"] != self.lane.cfg.host
                    && (rivals(r, old) || landing::rivals(r, old))
                    && self.replaced_by(h, old).await?.is_some()
                {
                    hosts.insert(field(old, "host")?);
                }
            }
            for host in hosts {
                owner::replace(h, &owner::late_doc(host), json!({})).await?;
            }
            anyhow::Ok(())
        };
        if let Err(error) = ended.await {
            tracing::warn!(id = %r["id"], %error, "cannot end an older build yet");
        }
    }
}
