//! Read-only placement. The kit pins the first decision. At the
//! destination only eligibility matters, even if the load has changed.
use super::*;
use crate::{
    lane::{Peer, reserved_check},
    placement::{BuilderRecord, ChangeSlot, choose_serving, sdk},
};

enum Target<'a> {
    Request(Option<&'a str>),
    // An election is provisional until the owner commits the submission.
    Claim(&'a str),
}

// A request may have a perfectly good destination even when the
// requested steps or package inputs prevent a run there.
pub(super) enum Placement {
    Run(String),
    MissingInputs(String),
    AwaitingPackages(String),
    InvalidSteps(String, String),
    // Only builders without a sign of life can serve it: the first one, and why.
    Away(Box<BuilderRecord>, String),
    Unsupported,
}

impl Placement {
    pub(super) fn host(self) -> Option<String> {
        match self {
            Self::Run(host)
            | Self::MissingInputs(host)
            | Self::AwaitingPackages(host)
            | Self::InvalidSteps(host, _) => Some(host),
            Self::Away(..) | Self::Unsupported => None,
        }
    }

    fn away(rows: &[BuilderRecord]) -> Self {
        rows.first().map_or(Self::Unsupported, |r| {
            Self::Away(Box::new(r.clone()), alive::reason(rows))
        })
    }
}

/// End `r` as not run, as only `builder` could serve it and it is away.
pub(super) fn away(h: &dyn Hub, r: &mut Value, builder: &BuilderRecord, reason: &str) {
    // Not `no-builder`, which says that the platform has none at all.
    r["platform"] = json!(builder.platform);
    r["arch"] = json!(builder.arch);
    r["away"] = builder.label.clone().into();
    not_run(h, r, reason, None);
}

/// The state that the operator gave the builder of `host`.
pub(super) async fn control(h: &dyn Hub, host: &str) -> Result<String> {
    match h.doc_get(&format!("doc.builder.control.{host}")).await? {
        None => Ok("active".into()),
        Some(d) => Ok(field(&d.value, "state")?.to_owned()),
    }
}

impl Worker {
    pub(super) fn check_identity(&self, h: &dyn Hub) -> Result<()> {
        ensure!(
            match h.host() {
                Some(host) => host == self.lane.cfg.host,
                None => self.lane.cfg.peers.is_empty(),
            },
            "builder inventory does not match hub identity"
        );
        Ok(())
    }

    async fn inventory(&self, h: &dyn Hub) -> Result<Vec<BuilderRecord>> {
        let lane = &self.lane;
        let local = Peer {
            platform: lane.exec.platform(),
            arch: lane.arch.clone(),
            sdks: lane.exec.sdk_names().into_iter().collect(),
            slots: lane.cfg.resources.concurrency,
        };
        let mut builders = Vec::new();
        for (host, peer) in lane.cfg.peers.iter().chain([(&lane.cfg.host, &local)]) {
            if *host == lane.cfg.host && (!lane.available() || self.shutdown.is_cancelled()) {
                continue;
            }
            let state = control(h, host).await?;
            if !matches!(state.as_str(), "active" | "draining") {
                continue;
            }
            let (seen, alive) = if *host == lane.cfg.host {
                (None, true)
            } else {
                alive::seen(h, host).await?
            };
            builders.push(serde_json::from_value(json!({
                "label":host, "platform":peer.platform, "arch":peer.arch, "sdks":peer.sdks,
                "executor":"local", "state":state, "reachable":alive, "measurement_jobs":true,
                "updated_at":seen.map(utc_stamp).unwrap_or_default(),
                "busy":0, "slots":peer.slots.max(1)
            }))?);
        }
        Ok(builders)
    }

    pub(super) async fn select(
        &self,
        h: &dyn Hub,
        b: &Value,
        sender: Option<&str>,
        destination: Option<&str>,
    ) -> Result<Option<String>> {
        Ok(
            match self
                .select_plan(h, b, sender, Target::Request(destination), None, None)
                .await?
            {
                Placement::InvalidSteps(..) => None,
                // A missing package permits a provisional election, but
                // a peer with the complete inputs can still take it over.
                Placement::MissingInputs(_) if destination.is_some() => None,
                other => other.host(),
            },
        )
    }

    pub(super) async fn recheck_claim(
        &self,
        h: &dyn Hub,
        b: &Value,
        owner: Option<&str>,
    ) -> Result<Placement> {
        let target = owner.map_or(Target::Request(None), Target::Claim);
        self.select_plan(h, b, None, target, None, None).await
    }

    async fn select_plan(
        &self,
        h: &dyn Hub,
        b: &Value,
        sender: Option<&str>,
        target: Target<'_>,
        without: Option<&str>,
        task: Option<u64>,
    ) -> Result<Placement> {
        self.check_identity(h)?;
        let mut pin = b["host"].as_str().map(String::from);
        let mut require = |host: &str| -> Result<()> {
            ensure!(
                pin.as_deref().is_none_or(|p| p == host),
                "conflicting build hosts"
            );
            pin = Some(host.to_owned());
            Ok(())
        };
        if let Some(tree) = b["tree"].as_str() {
            require(tree.split_once('=').context("bad tree")?.0)?;
        }
        if let Some(id) = b["for"].as_str() {
            let named = get(h, id).await?;
            let source = get(h, work(&named.value)).await?;
            ensure!(
                named.value["unit"] == b["unit"]
                    && named.value["repo"] == b["repo"]
                    && named.value["status"] == "pass"
                    && source.value["status"] == "pass"
                    && source.value["removed"] != true,
                "no matching artifact"
            );
            require(field(&source.value, "host")?)?;
        }
        if pin.is_none()
            && b["platform"].is_null()
            && b["arch"].is_null()
            && let Some(own) = sender.and_then(|s| s.strip_prefix("bridge."))
            && (own == self.lane.cfg.host || self.lane.cfg.peers.contains_key(own))
        {
            pin = Some(own.into());
        }
        let mut rows = self.inventory(h).await?;
        rows.retain(|r| {
            pin.as_ref().is_none_or(|p| *p == r.label)
                && b["platform"]
                    .as_str()
                    .is_none_or(|p| p == r.platform.as_str())
                && b["arch"]
                    .as_str()
                    .is_none_or(|a| Some(a) == r.arch.as_deref())
        });
        let addressed = |row: &BuilderRecord| match target {
            Target::Request(Some(host)) => row.label == host,
            _ => true,
        };
        let live = |row: &BuilderRecord| row.reachable;
        let Some(destination) = rows.iter().position(|r| live(r) && addressed(r)) else {
            return Ok(if rows.iter().any(live) {
                Placement::Unsupported
            } else {
                Placement::away(&rows)
            });
        };
        let inventory::PlacementData {
            mut recipe,
            packages,
            pending_omissions,
        } = self.placement_data(h, b).await?;
        let trigger = request::trigger(b);
        let steps: Option<Vec<String>> = serde_json::from_value(b["steps"].clone())?;
        let checks = b["repo"] == "hgl-ai";
        let mut generated_checks = Vec::new();
        if let Some(recipe) = &mut recipe {
            // Like Lane::prepare, the unit runs without path filtering.
            for step in &mut recipe.steps {
                step.paths = None;
            }
            if checks {
                for check in crate::lane::generated_checks(field(b, "purpose")?) {
                    let name = format!("checks-{check}");
                    if trigger != crate::build::Trigger::Manual
                        || steps.as_ref().is_none_or(|only| only.contains(&name))
                    {
                        generated_checks.push(name);
                    }
                }
            }
        }
        let mut plan = sdk::Plan {
            generated_checks,
            pending_omissions,
            trigger,
            steps,
            measurement: b["measurement"] == true,
            unbased: crate::lane::compare::unbased_request(b),
            arch: b["arch"].as_str().map(String::from),
            without: without.map(String::from),
        };
        if let Some(recipe) = &recipe {
            if plan.steps.is_some() {
                // Reject the selection only if no candidate matches it.
                // An eligible CPU on another host still takes precedence.
                let errors = rows
                    .iter()
                    .map(|row| {
                        match plan.declared_steps(recipe, row.platform, row.arch.as_deref()) {
                            Err(e) => Some(e.to_string()),
                            Ok(steps) => steps
                                .iter()
                                .find(|s| !s.on_arch(row.arch.as_deref()))
                                .map(|s| format!("step {:?} does not run on this CPU", s.name)),
                        }
                    })
                    .collect::<Option<Vec<_>>>();
                if let Some(errors) = errors {
                    return Ok(Placement::InvalidSteps(
                        rows[destination].label.clone(),
                        errors[destination].clone(),
                    ));
                }
            }
            rows.retain(|r| sdk::can_serve(recipe, &plan, r));
        }
        let (mut rows, gone): (Vec<_>, Vec<_>) = rows.into_iter().partition(live);
        if rows.is_empty() {
            return Ok(Placement::away(&gone));
        }
        // Prefer a conflict-free plan only among eligible hosts. If none
        // is clean, checkout reports the reserved name. A delivery address
        // must not change that choice during admission or retry.
        let conflicts = |row: &BuilderRecord| {
            checks
                && recipe.as_ref().is_some_and(|r| {
                    r.steps.iter().any(|step| {
                        reserved_check(step)
                            && step.applies(row.platform)
                            && step.on_arch(row.arch.as_deref())
                    })
                })
        };
        let all_conflict = rows.iter().all(conflicts);
        rows.retain(|row| addressed(row) && (all_conflict || !conflicts(row)));
        if rows.is_empty() {
            return Ok(Placement::Unsupported);
        }
        // A peer may have seen SDK requirements we haven't fetched yet.
        // Sibling affinity alone cannot undo its election. Releases still
        // need their required inputs checked even without a recipe.
        if let Target::Claim(owner) = target
            && recipe.is_none()
            && b["unit"] != "release"
            && rows.iter().any(|r| r.label == owner)
        {
            return Ok(Placement::Run(owner.to_owned()));
        }
        let mut missing = false;
        // Only a choice among several candidates needs the saved load
        // and slot history. In particular, named validation is local.
        if rows.len() > 1 || b["unit"] == "release" {
            let saved = records(h).await?;
            // A release is packed where its inputs are. Do not start one that
            // must fail while the only builder with all of them is away.
            if b["unit"] == "release" && !gone.is_empty() {
                let mut all: Vec<_> = rows.iter().chain(&gone).cloned().collect();
                if self.prefer_packages(b, &mut all, &saved, &packages)? && !all.iter().any(live) {
                    return Ok(Placement::away(&all));
                }
            }
            if b["unit"] == "release" || b["purpose"] == "artifact" && pin.is_none() {
                missing = !self.prefer_packages(b, &mut rows, &saved, &packages)?;
            }
            // Keep a still-eligible owner with the best package affinity.
            // Load changes alone must not bounce an election between peers.
            if let Target::Claim(owner) = target
                && rows.iter().any(|r| r.label == owner)
            {
                if b["unit"] == "release"
                    && (missing || packages.is_null())
                    && self.awaiting_packages(h, b, &packages, &saved).await?
                {
                    return Ok(Placement::AwaitingPackages(owner.to_owned()));
                }
                return Ok(Placement::Run(owner.to_owned()));
            }
            for r in saved {
                let Some(row) = rows.iter_mut().find(|row| r["host"] == row.label) else {
                    continue;
                };
                if pending(&r) {
                    row.busy = row.busy.saturating_add(1);
                }
                if r["gone"] != true
                    && (pending(&r) || judged(&r))
                    && let (Some(repo), Some(head)) = (r["repo"].as_str(), r["head"].as_str())
                {
                    row.change_slots
                        .push(ChangeSlot::of(repo, task_issue(&r).unwrap_or(0), head));
                }
            }
        }
        let Some(first) = rows.first() else {
            return Ok(Placement::Unsupported);
        };
        let change = ChangeSlot::of(
            field(b, "repo")?,
            task.or_else(|| b["issue"].as_u64()).unwrap_or(0),
            field(b, "head")?,
        );
        let selected = if rows
            .iter()
            .all(|r| r.platform == first.platform && r.arch == first.arch)
        {
            plan.arch.clone_from(&first.arch);
            let needs = recipe
                .as_ref()
                .map(|recipe| sdk::sdk_needs(recipe, first.platform, &plan))
                .unwrap_or_default();
            choose_serving(&rows, first.platform, pin.as_deref(), Some(&change), &needs)
                .ok()
                .flatten()
                .map(|r| r.label)
        } else {
            sdk::ranked(&rows, recipe.as_ref(), &plan, Some(&change)).map(|r| r.label.clone())
        };
        Ok(match selected {
            Some(host) if missing => Placement::MissingInputs(host),
            Some(host) => Placement::Run(host),
            None => Placement::Unsupported,
        })
    }

    fn prefer_packages(
        &self,
        b: &Value,
        rows: &mut Vec<BuilderRecord>,
        saved: &[Value],
        packages: &Value,
    ) -> Result<bool> {
        let head = field(b, "head")?;
        // Keep artifacts together, but never guess a release's inputs
        // from unrelated builds or their relative age.
        let release = b["unit"] == "release";
        let mut scores = HashMap::new();
        for row in rows.iter() {
            let os = row.platform.as_str();
            let arch = row.arch.as_deref().context("missing arch")?;
            let required = packages[format!("{os}-{arch}")].as_object();
            if release && required.is_none() {
                // Checkout resolves a gate whose merge could not be read.
                return Ok(true);
            }
            let mut current = BTreeSet::new();
            let mut available = BTreeSet::new();
            for v in saved {
                let Some(unit) = v["unit"].as_str() else {
                    continue;
                };
                if unit == "release" || required.is_some_and(|m| !m.contains_key(unit)) {
                    continue;
                }
                if required
                    .is_none_or(|m| v["version"].is_string() && m.get(unit) == Some(&v["version"]))
                    && package_available(saved, v, b, &row.label, os, arch)
                    && (if row.label == self.lane.cfg.host {
                        self.has_package(work(v))
                    } else {
                        v["package_present"] == true
                    })
                {
                    available.insert(unit);
                    if v["head"] == head {
                        current.insert(unit);
                    }
                } else if !release
                    && v["purpose"] == "artifact"
                    && pending(v)
                    && v["repo"] == b["repo"]
                    && v["host"] == row.label
                    && v["head"] == head
                    && v["platform"] == os
                    && v["arch"] == arch
                    && v["without"].is_null()
                {
                    current.insert(unit);
                }
            }
            if release {
                if required.is_some_and(|m| available.len() == m.len()) {
                    scores.insert(row.label.clone(), (0, 0));
                }
                continue;
            }
            if required.is_none() {
                // Unrelated historical artifacts must not override the load policy.
                available.clear();
            }
            scores.insert(row.label.clone(), (current.len(), available.len()));
        }
        let Some(best) = scores.values().copied().max() else {
            return Ok(false);
        };
        rows.retain(|r| scores.get(&r.label).copied() == Some(best));
        Ok(true)
    }

    pub(super) async fn route(&self, h: &dyn Hub, m: &Message) -> Result<Option<String>> {
        self.check_identity(h)?;
        let id = field(&m.body, "id")?;
        crate::build::check_build_id(id)?;
        if m.env.kind == "req.builder.run" {
            if let Some(existing) = h.doc_get(&key(id)).await? {
                return Ok(Some(field(&existing.value, "host")?.into()));
            }
            let task = m
                .env
                .about
                .as_ref()
                .and_then(|about| about.issue.or(about.pr));
            return self
                .select_plan(
                    h,
                    &m.body,
                    Some(&m.env.sender),
                    Target::Request(None),
                    None,
                    task,
                )
                .await
                .map(Placement::host);
        }
        if m.env.kind == "req.builder.again" {
            let retry = next_id(m, "again");
            if let Some(existing) = h.doc_get(&key(&retry)).await? {
                return Ok(Some(field(&existing.value, "host")?.into()));
            }
            let old = get(h, id).await?.value;
            if place_retry(&old) {
                let ask = &old["asked"];
                return self
                    .select_plan(
                        h,
                        asked_body(ask),
                        ask["request"]["env"]["sender"].as_str(),
                        Target::Request(None),
                        old["without"].as_str(),
                        task_issue(&old),
                    )
                    .await
                    .map(Placement::host);
            }
        }
        // Its builder cannot answer: refuse it here, with the reason.
        if self.owner_away(h, id).await?.is_some() {
            return Ok(None);
        }
        Ok(Some(saved_host(h, id, true).await?))
    }

    pub(super) async fn admit_request(
        &self,
        h: &dyn Hub,
        m: &Message,
        r: &mut Value,
    ) -> Result<()> {
        let Some(here) = h.host() else { return Ok(()) };
        self.refresh_inputs(h, &m.body).await?;
        let local = self
            .select_plan(
                h,
                &m.body,
                Some(&m.env.sender),
                Target::Request(Some(here)),
                None,
                None,
            )
            .await?;
        if matches!(local, Placement::Run(_)) {
            return Ok(());
        }
        // Do not turn a stale or misaddressed delivery into a durable
        // result if another destination could execute the request.
        let global = self
            .select_plan(
                h,
                &m.body,
                Some(&m.env.sender),
                Target::Request(None),
                None,
                None,
            )
            .await?;
        match (local, global) {
            (Placement::MissingInputs(_), Placement::MissingInputs(_)) => {
                not_run(h, r, MISSING_INPUT, None)
            }
            (Placement::InvalidSteps(_, reason), Placement::InvalidSteps(..)) => {
                not_run(h, r, &reason, Some("invalid-request"))
            }
            (_, Placement::Unsupported) if m.env.host.is_none() => unsupported(h, r),
            (_, Placement::Away(builder, reason)) if m.env.host.is_none() => {
                away(h, r, &builder, &reason)
            }
            _ => bail!("builder no longer eligible"),
        }
        Ok(())
    }

    pub(super) async fn validate_local(
        &self,
        h: &dyn Hub,
        asked: &Value,
        without: Option<&str>,
    ) -> Result<()> {
        if let Some(here) = h.host() {
            self.refresh_inputs(h, asked_body(asked)).await?;
            let selected = self
                .select_plan(
                    h,
                    asked_body(asked),
                    asked["request"]["env"]["sender"].as_str(),
                    Target::Request(Some(here)),
                    without,
                    None,
                )
                .await?;
            match selected {
                Placement::Run(_) => {}
                Placement::Away(_, reason) => bail!(reason),
                _ => bail!("builder no longer eligible"),
            }
        }
        Ok(())
    }
}
