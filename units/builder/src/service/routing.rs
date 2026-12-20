//! Read-only placement. The kit pins the first decision. At the
//! destination only eligibility matters, even if the load has changed.
use super::*;
use crate::{
    lane::Peer,
    placement::{BuilderRecord, ChangeSlot, choose_serving, sdk},
};

enum Target<'a> {
    Request(Option<&'a str>),
    // An election is provisional until the owner commits the submission.
    Claim(&'a str),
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
            let control = h.doc_get(&format!("doc.builder.control.{host}")).await?;
            let state = match &control {
                None => "active",
                Some(d) => field(&d.value, "state")?,
            };
            if !matches!(state, "active" | "draining") {
                continue;
            }
            builders.push(serde_json::from_value(json!({
                "label":host, "platform":peer.platform, "arch":peer.arch, "sdks":peer.sdks,
                "executor":"local", "state":state, "reachable":true, "measurement_jobs":true,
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
        self.select_plan(h, b, sender, Target::Request(destination), None, None)
            .await
    }

    pub(super) async fn recheck_claim(
        &self,
        h: &dyn Hub,
        b: &Value,
        owner: &str,
    ) -> Result<Option<String>> {
        self.select_plan(h, b, None, Target::Claim(owner), None, None)
            .await
    }

    async fn select_plan(
        &self,
        h: &dyn Hub,
        b: &Value,
        sender: Option<&str>,
        target: Target<'_>,
        without: Option<&str>,
        task: Option<u64>,
    ) -> Result<Option<String>> {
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
            !matches!(target, Target::Request(Some(host)) if r.label != host)
                && pin.as_ref().is_none_or(|p| *p == r.label)
                && b["platform"]
                    .as_str()
                    .is_none_or(|p| p == r.platform.as_str())
                && b["arch"]
                    .as_str()
                    .is_none_or(|a| Some(a) == r.arch.as_deref())
        });
        if rows.is_empty() {
            return Ok(None);
        }
        let inventory::PlacementData {
            mut recipe,
            packages,
            pending_omissions,
        } = self.placement_data(h, b).await?;
        let trigger = request::trigger(b);
        let mut steps: Option<Vec<String>> = serde_json::from_value(b["steps"].clone())?;
        let generated_checks = b["repo"] == "hgl-ai";
        if let Some(recipe) = &mut recipe {
            // Like Lane::prepare, the unit runs without path filtering.
            for step in &mut recipe.steps {
                step.paths = None;
            }
            if generated_checks {
                crate::lane::add_checks(recipe, field(b, "purpose")?, "HEAD", "checks")?;
                if let Some(only) = &mut steps
                    && trigger != crate::build::Trigger::Manual
                {
                    only.extend(
                        recipe
                            .steps
                            .iter()
                            .filter(|s| s.name.starts_with("checks-"))
                            .map(|s| s.name.clone()),
                    );
                }
            }
        }
        let mut plan = sdk::Plan {
            generated_checks,
            pending_omissions,
            trigger,
            steps,
            measurement: b["measurement"] == true,
            arch: b["arch"].as_str().map(String::from),
            without: without.map(String::from),
        };
        if let Some(recipe) = &recipe {
            rows.retain(|r| sdk::can_serve(recipe, &plan, r));
        }
        if rows.is_empty() {
            return Ok(None);
        }
        // Only a choice among several candidates needs the saved load
        // and slot history. In particular, named validation is local.
        if rows.len() > 1 || b["unit"] == "release" {
            let saved = records(h).await?;
            if b["unit"] == "release" || b["purpose"] == "artifact" && pin.is_none() {
                self.prefer_packages(b, &mut rows, &saved, &packages)?;
            }
            // Keep a still-eligible owner with the best package affinity.
            // Load changes alone must not bounce an election between peers.
            if let Target::Claim(owner) = target
                && rows.iter().any(|r| r.label == owner)
            {
                return Ok(Some(owner.to_owned()));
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
            return Ok(None);
        };
        let change = ChangeSlot::of(
            field(b, "repo")?,
            task.or_else(|| b["issue"].as_u64()).unwrap_or(0),
            field(b, "head")?,
        );
        if rows
            .iter()
            .all(|r| r.platform == first.platform && r.arch == first.arch)
        {
            plan.arch.clone_from(&first.arch);
            let needs = recipe
                .as_ref()
                .map(|recipe| sdk::sdk_needs(recipe, first.platform, &plan))
                .unwrap_or_default();
            return Ok(choose_serving(
                &rows,
                first.platform,
                pin.as_deref(),
                Some(&change),
                &needs,
            )
            .ok()
            .flatten()
            .map(|r| r.label));
        }
        Ok(sdk::ranked(&rows, recipe.as_ref(), &plan, Some(&change)).map(|r| r.label.clone()))
    }

    fn prefer_packages(
        &self,
        b: &Value,
        rows: &mut Vec<BuilderRecord>,
        saved: &[Value],
        packages: &Value,
    ) -> Result<()> {
        let head = field(b, "head")?;
        // Keep artifacts together, but never guess a release's inputs
        // from unrelated builds or their relative age.
        let release = b["unit"] == "release";
        let mut scores = HashMap::new();
        for row in rows.iter() {
            let os = row.platform.as_str();
            let arch = row.arch.as_deref().context("missing arch")?;
            let required = packages[format!("{os}-{arch}")].as_object();
            ensure!(
                !release || required.is_some(),
                "missing release inputs for {head}, activate release or configure placement_sources"
            );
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
        let best = scores.values().copied().max();
        rows.retain(|r| best.is_some() && scores.get(&r.label).copied() == best);
        Ok(())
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
                .await;
        }
        Ok(Some(saved_host(h, id, true).await?))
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
                    None,
                    Target::Request(Some(here)),
                    without,
                    None,
                )
                .await?;
            ensure!(selected.is_some(), "builder no longer eligible");
        }
        Ok(())
    }
}
