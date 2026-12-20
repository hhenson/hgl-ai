//! Share immutable placement data at activation and startup. Request
//! routing only reads these documents and the local installation.
use super::*;
use std::fs;

fn name(head: &str, unit: &str) -> String {
    format!("doc.builder.placement.{head}.{unit}")
}

fn optional(path: &std::path::Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl Worker {
    pub(super) fn has_package(&self, id: &str) -> bool {
        crate::build::check_build_id(id).is_ok()
            && self.lane.cfg.root.join("artifacts").join(id).is_dir()
    }

    // A pass alone is not evidence that its files survived a restart.
    // Recheck the execution's directory even for an attached artifact.
    pub(super) async fn refresh_presence(&self, h: &dyn Hub, id: &str) -> Result<()> {
        loop {
            let mut d = get(h, id).await?;
            ensure!(d.value["host"] == self.lane.cfg.host, "foreign artifact");
            let present = self.has_package(work(&d.value));
            if d.value["package_present"] == present {
                return Ok(());
            }
            d.value["package_present"] = present.into();
            match h.doc_update(&d.name, d.value, d.revision).await {
                Ok(_) => return Ok(()),
                Err(HubError::Conflict { .. }) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    pub(super) async fn share_placements(&self, h: &dyn Hub, only: Option<&str>) -> Result<()> {
        let root = self.lane.cfg.root.join("placement");
        if !root.is_dir() {
            return Ok(());
        }
        for dir in fs::read_dir(root)? {
            let dir = dir?;
            let head = dir.file_name().to_string_lossy().into_owned();
            if crate::check_head(&head).is_err() || !dir.file_type()?.is_dir() {
                continue;
            }
            for entry in fs::read_dir(dir.path())? {
                let entry = entry?;
                let unit = entry.file_name().to_string_lossy().into_owned();
                if unit == "packages.json"
                    || !crate::recipe::name_ok(&unit)
                    || only.is_some_and(|u| u != unit)
                    || !entry.file_type()?.is_file()
                {
                    continue;
                }
                let key = name(&head, &unit);
                if h.doc_get(&key).await?.is_some() {
                    continue;
                }
                let mut value = json!({"recipe":fs::read_to_string(entry.path())?});
                if unit == "release" {
                    let Some(packages) = optional(&dir.path().join("packages.json"))? else {
                        continue;
                    };
                    value["packages"] = serde_json::from_str(&packages)?;
                }
                match h.doc_create(&key, value).await {
                    Ok(_) | Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
        Ok(())
    }

    pub(super) async fn placement_data(
        &self,
        h: &dyn Hub,
        b: &Value,
    ) -> Result<(Option<crate::Recipe>, Value)> {
        let unit = field(b, "unit")?;
        ensure!(crate::recipe::name_ok(unit), "bad unit");
        let repo = field(b, "repo")?;
        let root = self.lane.cfg.root.join("placement");
        let rev = match b["purpose"].as_str() {
            Some("gate") => b["base"].as_str(),
            Some("iterate" | "custom" | "artifact" | "release") => b["head"].as_str(),
            _ => None,
        };
        let text = if let Some(head) = rev {
            crate::check_head(head)?;
            if let Some(text) = optional(&root.join(head).join(unit))? {
                Some(text)
            } else if let Some(d) = h.doc_get(&name(head, unit)).await? {
                Some(field(&d.value, "recipe")?.to_owned())
            } else if let Some(src) = self.lane.cfg.placement_sources.get(repo) {
                let lane = self.lane.clone();
                let src = src.clone();
                let path = format!("{head}:units/{unit}/recipe.toml");
                // An optional object store can lag a pushed candidate.
                // A missing object cannot rule out this platform or SDK.
                tokio::task::spawn_blocking(move || -> Result<_> {
                    let out = lane
                        .exec
                        .git(&src, &["show", &path])
                        .map_err(|e| anyhow::anyhow!("reading placement recipe: {e:?}"))?;
                    Ok(out.ok.then_some(out.stdout))
                })
                .await??
            } else {
                None
            }
        } else {
            Some(
                fs::read_to_string(root.join(unit))
                    .context("missing installed placement recipe")?,
            )
        };
        let recipe = text.as_deref().map(crate::Recipe::parse).transpose()?;
        if let Some(recipe) = &recipe {
            ensure!(
                recipe.unit.as_deref() == Some(unit) && recipe.repo == repo,
                "wrong placement recipe"
            );
        }
        // The package list follows the requested source, independent of
        // which revision supplies the execution recipe.
        let mut packages = Value::Null;
        if unit == "release" || b["purpose"] == "artifact" {
            let head = field(b, "head")?;
            crate::check_head(head)?;
            if let Some(index) = optional(&root.join(head).join("packages.json"))? {
                packages = serde_json::from_str(&index)?;
            } else if let Some(d) = h.doc_get(&name(head, "release")).await? {
                packages = d.value["packages"].clone();
            } else if unit == "release"
                && let Some(src) = self.lane.cfg.placement_sources.get(repo)
            {
                let lane = self.lane.clone();
                let src = src.clone();
                let head = head.to_owned();
                packages = tokio::task::spawn_blocking(move || lane.package_versions(&src, &head))
                    .await??;
            }
        }
        Ok((recipe, packages))
    }
}
