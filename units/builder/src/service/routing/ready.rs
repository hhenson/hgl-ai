//! The original Ready stays in asked.request. Only the eligibility check
//! sees a request narrowed to one candidate's actual platform and CPU.
use super::*;
use hgl_ai_kit::{Answer, State, Time};

pub(in crate::service) fn allows(b: &Value, os: &str, cpu: &str, placed: bool) -> bool {
    let exact = |p: &Value| p["platform"] == os && p["arch"] == cpu;
    if placed && let Some(others) = b.get("ready_alternatives") {
        return b["purpose"] == "ready"
            && b["host"].is_null()
            && b["unit"] != "repository"
            && b["platform"].is_string()
            && b["arch"].is_string()
            && others
                .as_array()
                .is_some_and(|pairs| exact(b) || pairs.iter().any(exact));
    }
    b["platform"].as_str().is_none_or(|p| p == os) && b["arch"].as_str().is_none_or(|a| a == cpu)
}

fn route_key(m: &Message, host: &str) -> String {
    format!("doc.builder.ready-route.{host}.{}.{}", m.env.kind, m.env.id)
}

async fn counts(h: &dyn Hub, unit: &str, host: &str, owner: Option<i64>) -> Result<Option<Value>> {
    let Some(d) = h.doc_get(&format!("doc.{unit}.resources.{host}")).await? else {
        return Ok(None);
    };
    let r = d.value;
    let slots = &r["in_force"]["figures"]["slots"];
    let valid = |v: &Value| v.as_u64().is_some_and(|n| u32::try_from(n).is_ok());
    Ok((r["host"] == host
        && owner.is_none_or(|epoch| r["owner"] == epoch)
        && valid(slots)
        && slots != 0
        && valid(&r["used"])
        && valid(&r["waiting"]))
    .then(|| json!({"slots":slots,"used":r["used"],"waiting":r["waiting"]})))
}

async fn live_owner(h: &dyn Hub, host: &str, repo: &Value, now: Time) -> Result<Option<i64>> {
    let Some(sign) = h.doc_get(&format!("doc.builder.sign.{host}")).await? else {
        return Ok(None);
    };
    let s = &sign.value;
    let holds = s["holds_secs"]
        .as_u64()
        .unwrap_or(0)
        .min(crate::waits::MOST_ALIVE_FOR.as_secs());
    if s["host"] != host
        || s["runs"] != true
        || s["refuses"] == true
        || holds == 0
        || now >= sign.created + std::time::Duration::from_secs(holds)
        || !s["buildable_repositories"]
            .as_array()
            .is_some_and(|repos| repos.contains(repo))
    {
        return Ok(None);
    }
    let Some(tester) = h.doc_get(&format!("doc.tester.alive.{host}")).await? else {
        return Ok(None);
    };
    // alive.v1 holds for three beats from the hub write.
    let end = tester.value["every_s"]
        .as_i64()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(3))
        .and_then(chrono::Duration::try_seconds)
        .and_then(|span| tester.created.checked_add_signed(span));
    Ok(s["owner"]
        .as_i64()
        .filter(|_| end.is_some_and(|end| now <= end)))
}

impl Worker {
    pub(in crate::service) fn place_ready(&self, m: &Message, b: &Value) -> bool {
        b["purpose"] == "ready"
            && b["host"].is_null()
            && m.env.host.is_none()
            && self.lane.cfg.waits.get().ready_placement
    }

    async fn candidates(
        &self,
        h: &dyn Hub,
        b: &Value,
        resolved: &Value,
        only: Option<&str>,
    ) -> Result<Vec<Value>> {
        let (rows, _, refusing) = self.inventory(h, &Target::Request(only)).await?;
        let now = alive::hub_now(h, &self.lane.cfg.host).await?;
        let mut candidates = Vec::new();
        for row in rows {
            let host = &row.label;
            let Some(cpu) = row.arch.as_deref() else {
                continue;
            };
            let os = row.platform.as_str();
            if only.is_some_and(|here| here != host)
                || !row.reachable
                || refusing.contains(host)
                || !allows(b, os, cpu, true)
            {
                continue;
            }
            let Some(owner) = live_owner(h, host, &b["repo"], now).await? else {
                continue;
            };
            let mut narrowed = b.clone();
            narrowed["platform"] = os.into();
            narrowed["arch"] = cpu.into();
            let target = Target::Moved(Some(host), resolved);
            let plan = self
                .select_plan(h, &narrowed, None, target, None, b["issue"].as_u64())
                .await?;
            if !matches!(plan,Placement::Run(ref chosen) if chosen==host) {
                continue;
            }
            if let (Some(build), Some(test)) = (
                counts(h, "builder", host, Some(owner)).await?,
                counts(h, "tester", host, None).await?,
            ) {
                candidates.push(json!({"host":host,"platform":os,"build":build,"test":test}));
            }
        }
        Ok(candidates)
    }

    pub(in crate::service) async fn choose_ready(
        &self,
        h: &dyn Hub,
        request: &Value,
        resolved: &Value,
    ) -> Result<Value> {
        let b = &request["body"];
        let candidates = self.candidates(h, b, resolved, None).await?;
        ensure!(
            !candidates.is_empty(),
            "no eligible Ready builder and tester"
        );
        let mut body = json!({"candidates":candidates});
        if let Some(author) = request["env"]["sender"]
            .as_str()
            .and_then(|s| s.strip_prefix("bridge."))
        {
            body["author"] = author.into();
        }
        if b["platform"].is_string() && b["ready_alternatives"].as_array().is_none_or(Vec::is_empty)
        {
            body["platform"] = b["platform"].clone();
        }
        let about = About {
            repo: Some(field(b, "repo")?.into()),
            issue: b["issue"].as_u64(),
            head: Some(field(b, "head")?.into()),
            ..Default::default()
        };
        let draft = Draft::new("req.coordinator.ready-placement", body).about(about);
        let Answer::Reply(m) = h
            .request(draft, h.clock().now() + chrono::Duration::seconds(30))
            .await?
        else {
            bail!("no answer for Ready placement")
        };
        let (_, reply) = Reply::of(&m.body).context("invalid Ready placement reply")?;
        ensure!(
            m.env.sender == "coordinator" && reply.state == State::Done,
            "Ready placement refused"
        );
        let choice = reply.value.context("missing Ready choice")?;
        let reason = field(&choice, "reason")?;
        ensure!(
            !reason.trim().is_empty()
                && reason.chars().count() <= 512
                && candidates.iter().any(|r| r["host"] == choice["host"]),
            "invalid Ready choice"
        );
        Ok(choice)
    }

    // The kit journals the destination and may ask again if it goes away
    // before delivery. Keep the explanation with each eligible destination.
    pub(super) async fn route_ready(
        &self,
        h: &dyn Hub,
        m: &Message,
        request: &Value,
    ) -> Result<String> {
        let choice = self.choose_ready(h, request, &Value::Null).await?;
        let host = field(&choice, "host")?.to_owned();
        owner::replace(h, &route_key(m, &host), choice).await?;
        Ok(host)
    }

    pub(in crate::service) async fn verify_ready(
        &self,
        h: &dyn Hub,
        b: &Value,
        resolved: &Value,
    ) -> Result<()> {
        self.refresh_inputs(h, b).await?;
        ensure!(
            !self
                .candidates(h, b, resolved, Some(&self.lane.cfg.host))
                .await?
                .is_empty(),
            NOT_ELIGIBLE
        );
        Ok(())
    }

    pub(in crate::service) async fn admit_ready(
        &self,
        h: &dyn Hub,
        m: &Message,
        r: &mut Value,
    ) -> Result<bool> {
        let b = asked_body(&r["asked"]);
        if b["purpose"] != "ready" || h.host().is_none() || !b["host"].is_null() {
            return Ok(false);
        }
        let Some(saved) = h.doc_get(&route_key(m, &self.lane.cfg.host)).await? else {
            ensure!(!self.place_ready(m, b), "no eligible Ready placement");
            return Ok(false);
        };
        ensure!(saved.value["host"] == self.lane.cfg.host, NOT_ELIGIBLE);
        self.verify_ready(h, b, &Value::Null).await?;
        // A kit pass sets env.host on the delivery. It was not a pin on the ask.
        if m.env.kind == "req.builder.run" {
            r["asked"]["request"]["env"]
                .as_object_mut()
                .context("missing Ready envelope")?
                .remove("host");
        }
        r["ready_placement"] = saved.value["reason"].clone();
        Ok(true)
    }
}
