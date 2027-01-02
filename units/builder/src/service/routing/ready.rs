//! The original Ready stays in asked.request. Only the eligibility check
//! sees a request narrowed to one candidate's actual platform and CPU.
//! An author's own build goes the same way (`own.rs`).
use super::*;
use crate::service::budget::Budget;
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

/// What a choice of a pair is for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::service) enum For {
    /// A request. A draining pair is the fallback, as for every other build.
    Ask,
    /// A build that a builder takes on by itself, which a draining pair does not.
    Recovery,
    /// The host that has the files of the build. No other one is asked.
    Same,
}

/// The kit's record of where the shared request `kind` `id` went (`kit/README.md`).
fn kit_route(kind: &str, id: &str) -> String {
    format!("doc.builder.request-host.{kind}.{id}")
}

/// Whether the asker of `request` named its host, or a tree there. A copy that the kit passed
/// names a host too.
pub(in crate::service) async fn pinned(h: &dyn Hub, request: &Value) -> Result<bool> {
    let env = &request["env"];
    if !request["body"]["host"].is_null() || request["body"]["tree"].is_string() {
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

/// What `unit` of `host` says of its resources, or null.
async fn resources(h: &dyn Hub, unit: &str, host: &str) -> Result<Value> {
    let d = h.doc_get(&format!("doc.{unit}.resources.{host}")).await?;
    Ok(d.map_or(Value::Null, |d| d.value))
}

/// The places and the queue in the resources `r` of `host`.
fn counts(r: &Value, host: &str, owner: Option<i64>) -> Option<Value> {
    let slots = &r["in_force"]["figures"]["slots"];
    let valid = |v: &Value| v.as_u64().is_some_and(|n| u32::try_from(n).is_ok());
    (r["host"] == host
        && owner.is_none_or(|epoch| r["owner"] == epoch)
        && valid(slots)
        && slots != 0
        && valid(&r["used"])
        && valid(&r["waiting"]))
    .then(|| json!({"slots":slots,"used":r["used"],"waiting":r["waiting"]}))
}

/// The start of the builder of `host`, if its sign holds and lists `repo`.
async fn live_owner(h: &dyn Hub, host: &str, repo: &Value, now: Time) -> Result<Option<i64>> {
    let Some(sign) = h.doc_get(&format!("doc.builder.sign.{host}")).await? else {
        return Ok(None);
    };
    let (s, seen) = (&sign.value, alive::Seen::of(&sign, now));
    let lives = s["host"] == host
        && seen.runs
        && !seen.refuses
        && s["buildable_repositories"]
            .as_array()
            .is_some_and(|repos| repos.contains(repo));
    Ok(s["owner"].as_i64().filter(|_| lives))
}

/// A pair that can serve a build, and what speaks against it.
struct Found {
    active: bool,
    reserved: bool,
    /// It starts no build with steps that an author names.
    shut: bool,
    /// Why it refuses the steps.
    bar: Option<String>,
    pair: Value,
}

/// Keep those that are `good`, if there are any.
fn prefer(found: &mut Vec<Found>, good: impl Fn(&Found) -> bool) {
    if found.iter().any(&good) {
        found.retain(good);
    }
}

/// Whether the Ready `b` is for Windows alone. A tester there cannot read the files of a
/// placed build yet, so no such pair is offered, and this Ready goes its former way.
fn only_windows(b: &Value) -> bool {
    let mut others = b["ready_alternatives"].as_array().into_iter().flatten();
    b["platform"] == "windows" && others.all(|pair| pair["platform"] == "windows")
}

impl Worker {
    /// Whether the Ready or the author's own build that `request` asked for, which `m` brings
    /// now or asks for again, gets the host with room.
    pub(in crate::service) async fn place_ready(
        &self,
        h: &dyn Hub,
        m: &Message,
        request: &Value,
    ) -> Result<bool> {
        let b = &request["body"];
        let ready = b["purpose"] == "ready";
        if !(ready || superseded::author_asks(request))
            || m.env.host.is_some()
            || only_windows(b)
            || !self.lane.cfg.waits.get().ready_placement
            || pinned(h, request).await?
        {
            return Ok(false);
        }
        // An author can build a unit that no host has a recipe of yet, and tests that only the
        // commit has. Such a build goes its former way.
        Ok(ready || self.has_pair(h, request, For::Ask, None).await?)
    }

    /// The builder and tester pairs that can serve the Ready or the author's build of
    /// `request` now. With a `budget` only those whose tester has room for the step that
    /// another one refused.
    pub(in crate::service) async fn candidates(
        &self,
        h: &dyn Hub,
        request: &Value,
        resolved: &Value,
        wanted: For,
        budget: Option<&Budget>,
    ) -> Result<Vec<Value>> {
        let found = self.candidates_or_bar(h, request, resolved, wanted, budget);
        Ok(found.await?.0)
    }

    /// As [`Self::candidates`], and why none of them lets the author name these steps. One
    /// that does comes first, also if it is draining or has no slot for them now: the build
    /// waits there. The others stay for a build that was accepted before.
    pub(in crate::service) async fn candidates_or_bar(
        &self,
        h: &dyn Hub,
        request: &Value,
        resolved: &Value,
        wanted: For,
        budget: Option<&Budget>,
    ) -> Result<(Vec<Value>, Option<String>)> {
        let b = &request["body"];
        // It decides which steps a named one brings along. The author's own host does not come
        // first by it: each look below names a platform.
        let by = By::of(request);
        let (rows, _, refusing) = self.inventory(h, &Target::Request(None)).await?;
        let now = alive::hub_now(h, &self.lane.cfg.host).await?;
        let (repo, unit) = (field(b, "repo")?, field(b, "unit")?);
        let checks = self.lane.cfg.is_judge(repo);
        let tests = match b["purpose"] == "iterate" {
            true => Some(self.tests(h, repo, false).await?),
            false => None,
        };
        let named = match by.author {
            true => Some(self.tests(h, repo, true).await?),
            false => None,
        };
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
            if os == "windows" || !allows(b, os, cpu, true) {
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
                .select_plan(h, &narrowed, by, target, None, b["issue"].as_u64())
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
                || !alive::service_lives(h, "tester", host, now).await?
            {
                continue;
            }
            // One record of the tester answers for its pool, its places and its drain.
            let tester = resources(h, "tester", host).await?;
            if budget.is_some_and(|budget| !budget.fits(&tester, host)) {
                continue;
            }
            let builder = resources(h, "builder", host).await?;
            if let (Some(build), Some(test)) = (
                counts(&builder, host, Some(epoch)),
                counts(&tester, host, None),
            ) {
                let (mut build, mut bar, mut shut) = (build, None, false);
                if let Some(tests) = &tests {
                    let Some(limits) = self.limits_of(h, host, epoch, repo).await? else {
                        continue;
                    };
                    let most = limits.named.filter(|_| named.is_some());
                    // Without a TEST slot it would never start there.
                    if limits.tests == 0 {
                        continue;
                    }
                    build = tests.tighter(host, limits.tests, build);
                    match (&named, most) {
                        (Some(_), Some(0)) => shut = true,
                        (Some(named), Some(most)) => build = named.tighter(host, most, build),
                        _ => {}
                    }
                    bar = own::barred(request, &limits.steps, host);
                }
                let pair = json!({"host":host,"platform":os,"build":build,"test":test});
                let active = row.state == "active" && tester["draining"] != true;
                found.push(Found {
                    active,
                    reserved,
                    shut,
                    bar,
                    pair,
                });
            }
        }
        found.retain(|f| !(clean && f.reserved));
        found.retain(|f| match wanted {
            For::Ask => true,
            For::Recovery => f.active,
            For::Same => f.pair["host"] == *self.lane.cfg.host,
        });
        prefer(&mut found, |f| f.bar.is_none());
        let bar = found.first().and_then(|f| f.bar.clone());
        prefer(&mut found, |f| !f.shut);
        if wanted == For::Ask {
            prefer(&mut found, |f| f.active);
        }
        let pairs = found.into_iter().map(|f| f.pair).collect();
        Ok((pairs, bar))
    }

    /// Whether there is a pair for the build of `request` now.
    pub(in crate::service) async fn has_pair(
        &self,
        h: &dyn Hub,
        request: &Value,
        wanted: For,
        budget: Option<&Budget>,
    ) -> Result<bool> {
        let pairs = self
            .candidates(h, request, &Value::Null, wanted, budget)
            .await?;
        Ok(!pairs.is_empty())
    }

    /// Ask the coordinator which pair gets the build `of`. An author's own goes to a
    /// host that has compiled the change before, if it starts soon there.
    pub(in crate::service) async fn choose_ready(
        &self,
        h: &dyn Hub,
        of: &Value,
        resolved: &Value,
        wanted: For,
        budget: Option<&Budget>,
    ) -> Result<Value> {
        let request = &of["asked"]["request"];
        let b = &request["body"];
        let candidates = self
            .candidates(h, request, resolved, wanted, budget)
            .await?;
        ensure!(!candidates.is_empty(), NO_PAIR);
        if superseded::author_asks(request)
            && let Some(choice) = self.warm(h, of, &candidates).await?
        {
            return Ok(choice);
        }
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
        let deadline = h.clock().now() + self.lane.cfg.waits.get().ready_ask;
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

    pub(in crate::service) async fn verify_ready(
        &self,
        h: &dyn Hub,
        request: &Value,
        resolved: &Value,
        wanted: For,
        budget: Option<&Budget>,
    ) -> Result<()> {
        self.refresh_inputs(h, &request["body"]).await?;
        let pairs = self
            .candidates(h, request, resolved, wanted, budget)
            .await?;
        ensure!(
            pairs.iter().any(|r| r["host"] == *self.lane.cfg.host),
            NOT_ELIGIBLE
        );
        Ok(())
    }
}
