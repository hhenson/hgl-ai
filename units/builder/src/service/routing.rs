//! Read-only placement. The kit pins the first decision. At the
//! destination only eligibility matters, even if the load has changed.
use super::*;
use crate::{
    Recipe,
    lane::Peer,
    placement::{BuilderRecord, ChangeSlot, choose_serving, sdk},
};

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

    // A placement recipe is a hint only. The lane still proves the tree
    // and resolves the exact recipe from the checked commit.
    fn plan(&self, b: &Value, without: Option<&str>) -> Result<(Option<Recipe>, bool, sdk::Plan)> {
        let unit = field(b, "unit")?;
        ensure!(crate::recipe::name_ok(unit), "bad unit");
        let dir = self.lane.cfg.root.join("placement");
        let rev = match b["purpose"].as_str() {
            Some("gate") => b["base"].as_str(),
            Some("iterate" | "custom" | "artifact" | "release") => b["head"].as_str(),
            _ => None,
        };
        let mut bound = false;
        let mut path = dir.join(unit);
        if let Some(rev) = rev {
            crate::check_head(rev)?;
            let exact = dir.join(rev).join(unit);
            if exact.is_file() {
                path = exact;
                bound = true;
            }
        }
        let recipe = match std::fs::read_to_string(path) {
            Ok(text) => {
                let recipe = Recipe::parse(&text)?;
                ensure!(
                    recipe.unit.as_deref() == Some(unit) && b["repo"] == recipe.repo,
                    "wrong placement recipe"
                );
                Some(recipe)
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && rev.is_some() => None,
            Err(e) => return Err(e).context("missing installed placement recipe"),
        };
        let job = sdk::Plan {
            trigger: request::trigger(b),
            steps: serde_json::from_value(b["steps"].clone())?,
            measurement: b["measurement"] == true,
            arch: b["arch"].as_str().map(String::from),
            without: without.map(String::from),
        };
        Ok((recipe, bound || rev.is_none(), job))
    }

    pub(super) async fn select(
        &self,
        h: &dyn Hub,
        b: &Value,
        sender: Option<&str>,
        destination: Option<&str>,
    ) -> Result<Option<String>> {
        self.select_plan(h, b, sender, destination, None).await
    }

    async fn select_plan(
        &self,
        h: &dyn Hub,
        b: &Value,
        sender: Option<&str>,
        destination: Option<&str>,
        without: Option<&str>,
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
        if let Some(host) = destination {
            require(host)?;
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
        if rows.is_empty() {
            return Ok(None);
        }
        let (recipe, bound, mut plan) = self.plan(b, without)?;
        // A different commit may add a step/platform or drop an SDK.
        // Use hints to rank candidates, never as proof no host exists.
        let recipe =
            recipe.filter(|recipe| bound || rows.iter().any(|r| sdk::can_serve(recipe, &plan, r)));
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
                self.prefer_packages(b, &mut rows, &saved)?;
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
                    row.change_slots.push(ChangeSlot::of(
                        repo,
                        r["issue"].as_u64().unwrap_or(0),
                        head,
                    ));
                }
            }
        }
        let Some(first) = rows.first() else {
            return Ok(None);
        };
        let change = ChangeSlot::of(
            field(b, "repo")?,
            b["issue"].as_u64().unwrap_or(0),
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
    ) -> Result<()> {
        let head = field(b, "head")?;
        crate::check_head(head)?;
        let path = self
            .lane
            .cfg
            .root
            .join("placement")
            .join(head)
            .join("packages.json");
        let packages: Value = match std::fs::read(path) {
            Ok(data) => serde_json::from_slice(&data)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
            Err(e) => return Err(e.into()),
        };
        // Keep packages together on each platform. With an activated
        // release manifest, require every exact input for a release.
        // Otherwise prefer complete artifacts at this head, then those
        // from earlier landings (unchanged units keep their version).
        let mut scores = HashMap::new();
        for row in rows.iter() {
            let os = row.platform.as_str();
            let arch = row.arch.as_deref().context("missing arch")?;
            let required = packages[format!("{os}-{arch}")].as_object();
            let mut current = BTreeSet::new();
            let mut available = BTreeSet::new();
            for v in saved {
                let Some(unit) = v["unit"].as_str() else {
                    continue;
                };
                if unit == "release" || required.is_some_and(|m| !m.contains_key(unit)) {
                    continue;
                }
                if required.is_none_or(|m| m.get(unit) == Some(&v["version"]))
                    && package_available(saved, v, b, &row.label, os, arch)
                {
                    available.insert(unit);
                    if v["head"] == head {
                        current.insert(unit);
                    }
                } else if b["unit"] != "release"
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
            if b["unit"] == "release" && required.is_some_and(|m| available.len() != m.len()) {
                continue;
            }
            if b["unit"] != "release" && required.is_none() {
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
            return self.select(h, &m.body, Some(&m.env.sender), None).await;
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
            let selected = self
                .select_plan(h, asked_body(asked), None, Some(here), without)
                .await?;
            ensure!(selected.is_some(), "builder no longer eligible");
        }
        Ok(())
    }
}
