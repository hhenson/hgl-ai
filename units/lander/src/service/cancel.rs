//! Interrupt work at the host that owns it. The durable stop goes first:
//! after a builder wins the race and publishes a pass, even a tester
//! that has not seen the event yet will find the reason before starting.
use super::*;

#[derive(Default)]
pub(super) struct Work {
    builds: tokio::sync::OnceCell<hub::Held>,
    runs: tokio::sync::OnceCell<hub::Held>,
}

fn pending(r: &Value) -> bool {
    matches!(r["status"].as_str(), Some("queued" | "running"))
}

// A manual fresh or again keeps the original request but has a new ID.
// Never follow reuse back to a producer, which may serve other gates.
fn automatic(b: &Value) -> bool {
    let request = &b["asked"]["request"];
    let env = &request["env"];
    let body = &request["body"];
    env["kind"] == "req.builder.run"
        && b["replaces"].is_null()
        && b["retry_of"].is_null()
        && (b["id"] == body["id"] || b["automatic_retry"] == true)
        && ["repo", "head", "purpose"]
            .iter()
            .all(|k| b[k].is_string() && b[k] == body[k])
        && match b["purpose"].as_str() {
            Some("gate") => env["sender"] == "lander",
            Some("ready") => {
                env["sender"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("bridge."))
                    && env["role"] != "operator"
            }
            _ => false,
        }
}

async fn interrupt(h: &dyn Hub, unit: &str, r: &Value, reason: &str, until: Time) -> Result<()> {
    let id = r["id"].as_str().context("missing work id")?;
    let host = r["host"].as_str().context("missing work host")?;
    let kind = format!("req.{unit}.cancel");
    let body = json!({"id":id,"reason":reason});
    ensure!(
        schema::accepts(&format!("{kind}.v1"), &body),
        "invalid cancellation"
    );
    let request = hub::new_id();
    let draft = Draft::new(kind, body).id(&request).host(host);
    let Answer::Reply(m) = h.request(draft, until).await? else {
        anyhow::bail!("no answer to cancellation of {id}");
    };
    let (_, reply) = Reply::of(&m.body)
        .filter(|(of, _)| of == &request && is_service(&m.env.sender, unit))
        .context("invalid reply to cancellation")?;
    ensure!(
        reply.state != Said::Refused,
        "{unit} refused cancellation of {id}"
    );
    Ok(())
}

impl Work {
    // Read each bucket once, then its changes. A gate failure concerns every
    // target, including builds whose replies were lost before a restart.
    async fn stop(
        &self,
        h: &dyn Hub,
        reason: &str,
        matches: impl Fn(&Value) -> bool,
        wait: chrono::Duration,
    ) -> Result<()> {
        let builds = self
            .builds
            .get_or_try_init(|| h.doc_hold("doc.builder.build."))
            .await?
            .newest()
            .await?;
        let mut stopped = BTreeMap::new();
        for (name, doc) in builds.iter() {
            let b = &doc.value;
            if !(pending(b) || b["status"] == "pass") || !matches(b) || !automatic(b) {
                continue;
            }
            let id = b["id"].as_str().context("missing build id")?;
            ensure!(name == &format!("doc.builder.build.{id}"), "wrong build id");
            let key = format!("doc.lander.cancel.{id}");
            let body = json!({"id":id,"reason":reason});
            ensure!(
                schema::accepts("doc.lander.cancel.v1", &body),
                "invalid stop"
            );
            let why = match h.doc_create(&key, body).await {
                Ok(_) => reason.to_owned(),
                Err(HubError::Conflict { .. }) => {
                    let old = h.doc_get(&key).await?.context("missing stop")?;
                    ensure!(
                        old.value["id"] == id
                            && schema::accepts("doc.lander.cancel.v1", &old.value),
                        "wrong stop"
                    );
                    old.value["reason"].as_str().unwrap().to_owned()
                }
                Err(e) => return Err(e.into()),
            };
            stopped.insert(id, (b, why));
        }
        if stopped.is_empty() {
            return Ok(());
        }
        // A test queued after this snapshot reads its stop at admission.
        let runs = self
            .runs
            .get_or_try_init(|| h.doc_hold("doc.tester.run."))
            .await?
            .newest()
            .await?;
        let until = h.clock().now() + wait;
        let mut requests = Vec::new();
        for (b, why) in stopped.values() {
            if pending(b) {
                requests.push(interrupt(h, "builder", b, why, until));
            }
        }
        for doc in runs.values() {
            let r = &doc.value;
            if pending(r)
                && (r["retry_of"].is_null() || r["automatic_retry"] == true)
                && r["replaces"].is_null()
                && r["asked"]["event"]["kind"] == "evt.builder.built"
                && r["asked"]["event"]["build"] == r["build"]
                && r["asked"]["request"].is_null()
                && let Some((b, why)) = r["build"].as_str().and_then(|id| stopped.get(id))
                && ["repo", "head", "purpose"].iter().all(|k| r[k] == b[k])
            {
                requests.push(interrupt(h, "tester", r, why, until));
            }
        }
        for result in join_all(requests).await {
            result?;
        }
        Ok(())
    }

    pub(super) async fn failed(
        &self,
        h: &dyn Hub,
        gate: &plan::Gate<'_>,
        platform: &str,
        settings: &Settings,
        stacked: bool,
    ) -> Result<bool> {
        if !settings.gate.stop_on_failure {
            return Ok(false);
        }
        let ask = gate.ask;
        let prefix = format!("gate-{}-", plan::ask_tag(ask, gate.after));
        let sibling = |b: &Value| {
            let request = &b["asked"]["request"];
            b["purpose"] == "gate"
                && b["repo"] == ask.repo
                && b["head"] == ask.head
                && request["env"]["about"]["pr"] == ask.pr
                && request["env"]["id"]
                    .as_str()
                    .is_some_and(|id| id.starts_with(&prefix))
                && (!stacked || request["body"]["base"] == gate.staged.main)
        };
        let reason = format!("ended: the gate failed on {platform}");
        self.stop(h, &reason, sibling, seconds(settings.figures.ask_seconds))
            .await?;
        Ok(true)
    }

    pub(super) async fn replaced(
        &self,
        h: &dyn Hub,
        repo: &str,
        pr: u64,
        head: &str,
        facts: &[Message],
        figures: &Figures,
    ) -> Result<()> {
        ensure!(full_head(head), "invalid replacement head");
        // Ready requests usually name only the task. Require evidence that
        // their commit actually belonged to this PR. A worker may already be
        // building the next push, which the forge has yet to announce.
        let mut old = BTreeSet::new();
        let mut tasks = BTreeSet::from([pr]);
        for m in facts {
            if m.env.sender == "forge"
                && m.env.kind == "evt.forge.pr"
                && let Some(a) = &m.env.about
                && a.repo.as_deref() == Some(repo)
                && a.pr == Some(pr)
            {
                tasks.extend(a.issue);
                old.extend(a.head.as_deref().filter(|s| *s != head));
            }
        }
        let earlier = |b: &Value| {
            let about = &b["asked"]["request"]["env"]["about"];
            b["repo"] == repo
                && b["head"] != head
                && match b["purpose"].as_str() {
                    Some("gate") => about["pr"] == pr,
                    Some("ready") => {
                        b["head"].as_str().is_some_and(|s| old.contains(s))
                            && about["pr"].as_u64().map_or_else(
                                || about["issue"].as_u64().is_some_and(|n| tasks.contains(&n)),
                                |n| n == pr,
                            )
                    }
                    _ => false,
                }
        };
        self.stop(
            h,
            &format!("ended: replaced by {head}"),
            earlier,
            seconds(figures.ask_seconds),
        )
        .await
    }
}

#[cfg(test)]
mod tests;
