//! The original Ready stays in asked.request. Only the eligibility check
//! sees a request narrowed to one candidate's actual platform and CPU.
use super::*;
use hgl_ai_kit::{Answer, State, Time, way::Alive};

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

/// What a choice of a pair is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::service) enum For {
    /// A request. A draining builder is the fallback, as for every other build.
    Ask,
    /// A build that a builder takes on by itself, which a draining one does not.
    Recovery,
    /// The host that has the files of the build. No other one is asked.
    Same,
}

/// The kit's record of where the shared request `kind` `id` went (`kit/README.md`).
fn kit_route(kind: &str, id: &str) -> String {
    format!("doc.builder.request-host.{kind}.{id}")
}

/// The choice for the request `m` that belongs to the kit's choice of a host number `moves`.
fn choice_doc(m: &Message, moves: u64) -> String {
    format!(
        "doc.builder.ready-choice.{}.{}.{moves}",
        m.env.kind, m.env.id
    )
}

/// Whether the asker of `request` named its host. A copy that the kit passed names one too.
pub(in crate::service) async fn pinned(h: &dyn Hub, request: &Value) -> Result<bool> {
    let env = &request["env"];
    if !request["body"]["host"].is_null() {
        return Ok(true);
    }
    let (Some(host), Some(kind), Some(id)) = (
        env["host"].as_str(),
        env["kind"].as_str(),
        env["id"].as_str(),
    ) else {
        return Ok(!env["host"].is_null());
    };
    let route = h.doc_get(&kit_route(kind, id)).await?;
    Ok(!route.is_some_and(|d| d.value["passed"] == true && d.value["host"] == host))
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

/// The start of the builder of `host`, if its sign holds and lists `repo`.
async fn live_owner(h: &dyn Hub, host: &str, repo: &Value, now: Time) -> Result<Option<i64>> {
    let Some(sign) = h.doc_get(&format!("doc.builder.sign.{host}")).await? else {
        return Ok(None);
    };
    let s = &sign.value;
    let holds = s["holds_secs"]
        .as_u64()
        .unwrap_or(0)
        .min(crate::waits::MOST_ALIVE_FOR.as_secs());
    let lives = s["host"] == host
        && s["runs"] == true
        && s["refuses"] != true
        && holds != 0
        && now < sign.created + std::time::Duration::from_secs(holds)
        && s["buildable_repositories"]
            .as_array()
            .is_some_and(|repos| repos.contains(repo));
    Ok(s["owner"].as_i64().filter(|_| lives))
}

/// Whether the tester of `host` lives, by its `alive.v1`. The sign says itself after how many
/// beats it is silent, and three is only the default.
async fn tester_lives(h: &dyn Hub, host: &str, now: Time) -> Result<bool> {
    let name = format!("doc.tester.alive.{host}");
    let Some(sign) = h.doc_get(&name).await? else {
        return Ok(false);
    };
    let Ok(alive) = serde_json::from_value::<Alive>(sign.value.clone()) else {
        return Ok(false);
    };
    let beats = match sign.value.get("silent_after") {
        None => Some(3),
        Some(beats) => beats.as_i64().filter(|n| *n > 0),
    };
    let end = i64::try_from(alive.every_s)
        .ok()
        .filter(|n| *n > 0)
        .zip(beats)
        .and_then(|(every, beats)| every.checked_mul(beats))
        .and_then(chrono::Duration::try_seconds)
        .and_then(|span| sign.created.checked_add_signed(span));
    Ok(alive.unit == "tester"
        // The host as its `up.v1` has it, which stands in the name as a key token.
        && Alive::name("tester", &alive.host).is_ok_and(|own| own == name)
        && end.is_some_and(|end| now <= end))
}

impl Worker {
    /// Whether the coordinator chooses the host for the Ready that `request` asked for,
    /// which `m` brings now or asks for again.
    pub(in crate::service) async fn place_ready(
        &self,
        h: &dyn Hub,
        m: &Message,
        request: &Value,
    ) -> Result<bool> {
        Ok(request["body"]["purpose"] == "ready"
            && m.env.host.is_none()
            && self.lane.cfg.waits.get().ready_placement
            && !pinned(h, request).await?)
    }

    /// The builder and tester pairs that can serve the Ready `b` now.
    async fn candidates(
        &self,
        h: &dyn Hub,
        b: &Value,
        resolved: &Value,
        wanted: For,
    ) -> Result<Vec<Value>> {
        let (rows, _, refusing) = self.inventory(h, &Target::Request(None)).await?;
        let now = alive::hub_now(h, &self.lane.cfg.host).await?;
        let (repo, unit) = (field(b, "repo")?, field(b, "unit")?);
        let checks = repo == crate::unit::HOME;
        // Whether another offered pair has a plan without a reserved name, also where its
        // host is away: a build that the checkout must refuse is no way around that.
        let mut clean = false;
        let mut found = Vec::new();
        for row in &rows {
            let host = &row.label;
            let Some(cpu) = row.arch.as_deref() else {
                continue;
            };
            let os = row.platform.as_str();
            if !allows(b, os, cpu, true) {
                continue;
            }
            // Each host builds by its own copy of the recipe, so that one decides.
            let sign = h.doc_get(&format!("doc.builder.sign.{host}")).await?;
            let Some(epoch) = sign.and_then(|d| d.value["owner"].as_i64()) else {
                continue;
            };
            let Some(installed) = self.installed_on(h, host, epoch, repo, unit).await? else {
                continue;
            };
            let mut narrowed = b.clone();
            narrowed["platform"] = os.into();
            narrowed["arch"] = cpu.into();
            let target = Target::Pair(host, resolved, &installed);
            let plan = self
                .select_plan(h, &narrowed, None, target, None, b["issue"].as_u64())
                .await;
            let plan = match plan {
                Ok(plan) => plan,
                Err(error) if error.is::<HubError>() => return Err(error),
                // Of this host alone, as where it lacks the recipe of a former attempt.
                Err(error) => {
                    tracing::debug!(%host, %error, "no pair for this Ready");
                    continue;
                }
            };
            let runs = matches!(&plan, Placement::Run(chosen) if chosen == host);
            if !runs && !matches!(plan, Placement::Away(..)) {
                continue;
            }
            let reserved = checks
                && self
                    .main_recipe(h, repo, unit, resolved, Some(&installed))
                    .await?
                    .is_some_and(|recipe| takes_reserved(&recipe, row));
            clean |= !reserved;
            if !runs
                || !row.reachable
                || refusing.contains(host)
                || live_owner(h, host, &b["repo"], now).await? != Some(epoch)
                || !tester_lives(h, host, now).await?
            {
                continue;
            }
            if let (Some(build), Some(test)) = (
                counts(h, "builder", host, Some(epoch)).await?,
                counts(h, "tester", host, None).await?,
            ) {
                let pair = json!({"host":host,"platform":os,"build":build,"test":test});
                found.push((row.state == "active", reserved, pair));
            }
        }
        found.retain(|(_, reserved, _)| !(clean && *reserved));
        let active = found.iter().any(|(active, ..)| *active);
        found.retain(|(own, _, pair)| match wanted {
            For::Ask => *own || !active,
            For::Recovery => *own,
            For::Same => pair["host"] == *self.lane.cfg.host,
        });
        Ok(found.into_iter().map(|(.., pair)| pair).collect())
    }

    /// Whether a builder can take on the Ready `b` by itself now.
    pub(in crate::service) async fn has_pair(&self, h: &dyn Hub, b: &Value) -> Result<bool> {
        let pairs = self.candidates(h, b, &Value::Null, For::Recovery).await?;
        Ok(!pairs.is_empty())
    }

    /// Ask the coordinator which pair gets the Ready of `request`. `until`: when the one who
    /// waits for this gives up.
    pub(in crate::service) async fn choose_ready(
        &self,
        h: &dyn Hub,
        request: &Value,
        resolved: &Value,
        wanted: For,
        until: Option<Time>,
    ) -> Result<Value> {
        let b = &request["body"];
        let candidates = self.candidates(h, b, resolved, wanted).await?;
        ensure!(!candidates.is_empty(), NO_PAIR);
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
        let own = h.clock().now() + self.lane.cfg.waits.get().ready_ask;
        let deadline = until.map_or(own, |until| own.min(until));
        let Answer::Reply(m) = h.request(draft, deadline).await? else {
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

    /// The host for the shared request `m`. The kit commits a host by a write of its own
    /// after this, and may ask several builders at once, or again after a stop. So the first
    /// choice saved for one number of the kit's choices is that of all, with its reason. It
    /// is replaced only while its host is no longer eligible.
    pub(super) async fn route_ready(
        &self,
        h: &dyn Hub,
        m: &Message,
        request: &Value,
    ) -> Result<String> {
        let route = h.doc_get(&kit_route(&m.env.kind, &m.env.id)).await?;
        let moves = route.map_or(0, |d| d.value["moves"].as_u64().unwrap_or(0) + 1);
        let name = choice_doc(m, moves);
        loop {
            let saved = h.doc_get(&name).await?;
            if let Some(d) = &saved
                && let Some(host) = d.value["host"].as_str()
                && self
                    .candidates(h, &request["body"], &Value::Null, For::Ask)
                    .await?
                    .iter()
                    .any(|pair| pair["host"] == host)
            {
                return Ok(host.to_owned());
            }
            let choice = self
                .choose_ready(h, request, &Value::Null, For::Ask, m.env.until)
                .await;
            // Without one the request ends here. An earlier choice must not admit it then.
            let value = match &choice {
                Ok(choice) => choice.clone(),
                Err(_) => json!({"refused":true}),
            };
            let wrote = match saved {
                Some(d) => h.doc_update(&name, value, d.revision).await,
                None => h.doc_create(&name, value).await,
            };
            match wrote {
                Ok(_) => return Ok(field(&choice?, "host")?.to_owned()),
                Err(HubError::Conflict { .. }) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// The choice by which the kit gave the request `m` to this builder. It stands, whatever
    /// the switch says by now. `None`: no choice was asked for.
    pub(in crate::service) async fn committed(
        &self,
        h: &dyn Hub,
        m: &Message,
    ) -> Result<Option<Value>> {
        let here = &self.lane.cfg.host;
        let Some(route) = h.doc_get(&kit_route(&m.env.kind, &m.env.id)).await? else {
            return Ok(None);
        };
        let moves = route.value["moves"].as_u64().unwrap_or(0);
        let Some(choice) = h.doc_get(&choice_doc(m, moves)).await? else {
            return Ok(None);
        };
        ensure!(choice.value["refused"] != true, NO_PAIR);
        ensure!(
            route.value["host"] == **here && choice.value["host"] == **here,
            NOT_ELIGIBLE
        );
        Ok(Some(choice.value))
    }

    pub(in crate::service) async fn verify_ready(
        &self,
        h: &dyn Hub,
        b: &Value,
        resolved: &Value,
        wanted: For,
    ) -> Result<()> {
        self.refresh_inputs(h, b).await?;
        let pairs = self.candidates(h, b, resolved, wanted).await?;
        ensure!(
            pairs.iter().any(|r| r["host"] == *self.lane.cfg.host),
            NOT_ELIGIBLE
        );
        Ok(())
    }

    /// Whether `m` asks for the Ready `r` with a committed choice of this builder. Its reason
    /// goes with the build.
    pub(in crate::service) async fn admit_ready(
        &self,
        h: &dyn Hub,
        m: &Message,
        r: &mut Value,
    ) -> Result<bool> {
        let request = &r["asked"]["request"];
        let b = &request["body"];
        if b["purpose"] != "ready" || h.host().is_none() || !b["host"].is_null() {
            return Ok(false);
        }
        let Some(choice) = self.committed(h, m).await? else {
            ensure!(!self.place_ready(h, m, request).await?, NO_PAIR);
            return Ok(false);
        };
        self.verify_ready(h, b, &Value::Null, For::Ask).await?;
        // A kit pass sets env.host on the delivery. It was not a pin on the ask.
        if m.env.kind == "req.builder.run" {
            r["asked"]["request"]["env"]
                .as_object_mut()
                .context("missing Ready envelope")?
                .remove("host");
        }
        r["ready_placement"] = choice["reason"].clone();
        Ok(true)
    }
}
