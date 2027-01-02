//! Share immutable placement data at activation and startup. Request
//! routing only reads these documents and the local installation.
use super::*;
use crate::{
    lane::named::{Named, Site},
    placement::{BuilderRecord, sdk},
};
use std::fs;

pub(super) struct PlacementData {
    pub recipe: Option<crate::Recipe>,
    pub packages: Value,
    pub pending_omissions: bool,
    pub release_cut: Option<bool>,
}

fn name(head: &str, unit: &str) -> String {
    format!("doc.builder.placement.{head}.{unit}")
}

/// The recipes installed on one host that have a step for it: the text by repository and
/// unit.
pub(super) type Installed = BTreeMap<String, BTreeMap<String, String>>;

/// Which recipes `host` has installed. Each text is a document of its own by its digest, as
/// most hosts have the same ones.
fn recipes_doc(host: &str) -> String {
    format!("doc.builder.recipes.{host}")
}

fn text_doc(digest: &str) -> String {
    format!("doc.builder.recipe-text.{digest}")
}

/// Tell the peers what is installed on `host`, by the start `owner`.
pub(super) async fn share_installed(
    h: &dyn Hub,
    host: &str,
    owner: i64,
    installed: &Installed,
) -> Result<()> {
    use sha2::{Digest, Sha256};
    let mut listed = json!({});
    for (repo, units) in installed {
        for (unit, text) in units {
            let digest = hex::encode(Sha256::digest(text));
            let name = text_doc(&digest);
            if h.doc_get(&name).await?.is_none() {
                match h.doc_create(&name, json!({"recipe":text})).await {
                    Ok(_) | Err(HubError::Conflict { .. }) => {}
                    Err(e) => return Err(e.into()),
                }
            }
            listed[repo][unit] = digest.into();
        }
    }
    let value = json!({"host":host,"owner":owner,"repositories":listed});
    owner::post_own(h, &recipes_doc(host), owner, value).await
}

fn of_unit(text: &str, repo: &str, unit: &str) -> Option<crate::Recipe> {
    crate::Recipe::parse(text)
        .ok()
        .filter(|r| r.repo == repo && r.unit.as_deref() == Some(unit))
}

fn optional(path: &std::path::Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

impl Lane {
    /// Only current installations count. The directories named by commit hold
    /// snapshots, including recipes that no longer run here.
    pub(super) fn buildable_recipes(&self) -> Result<Installed> {
        let home = crate::unit::HOME;
        let root = self.cfg.installed_recipes(home);
        let mut repos = Installed::new();
        if !root.try_exists()? {
            return Ok(repos);
        }
        let units = self.units_with_step(home)?;
        if !units.is_empty() {
            repos.insert(home.to_owned(), units);
        }
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            if let Some(repo) = name.to_str().and_then(|n| n.strip_prefix("repo="))
                && repo != home
                && hgl_ai_kit::hub::is_repo(repo)
                && entry.file_type()?.is_dir()
            {
                let units = self.units_with_step(repo)?;
                if !units.is_empty() {
                    repos.insert(repo.to_owned(), units);
                }
            }
        }
        Ok(repos)
    }

    fn units_with_step(&self, repo: &str) -> Result<BTreeMap<String, String>> {
        let mut units = BTreeMap::new();
        for entry in fs::read_dir(self.cfg.installed_recipes(repo))? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(unit) = name.to_str().filter(|n| crate::recipe::unit_ok(n)) else {
                continue;
            };
            if !entry.file_type()?.is_file() {
                continue;
            }
            let text = fs::read_to_string(entry.path())?;
            if of_unit(&text, repo, unit).is_some_and(|recipe| {
                recipe.steps.iter().any(|step| {
                    step.applies(self.exec.platform()) && step.on_arch(Some(&self.arch))
                })
            }) {
                units.insert(unit.to_owned(), text);
            }
        }
        Ok(units)
    }
}

/// A role's request that names steps or tests, as the builders of one platform and processor
/// run it: with the steps that [`Named::select`] adds, or why none of them can.
pub(super) struct View {
    platform: crate::build::Platform,
    arch: Option<String>,
    pub(super) chosen: std::result::Result<(crate::Recipe, sdk::Plan), String>,
}

impl View {
    pub(super) fn is_of(&self, row: &BuilderRecord) -> bool {
        self.platform == row.platform && self.arch == row.arch
    }
}

impl Worker {
    /// None for any other request. The added steps need their SDKs and tools too, and a
    /// request that cannot run is refused before a builder takes it. Where the tests cannot
    /// be read here, the checkout decides both, and the plan is provisional.
    pub(super) async fn named_views(
        &self,
        b: &Value,
        sender: Option<&str>,
        recipe: &crate::Recipe,
        plan: &sdk::Plan,
        rows: &[BuilderRecord],
    ) -> Result<Vec<View>> {
        let Some(named) = Named::of(b, sender) else {
            return Ok(Vec::new());
        };
        let (repo, unit, head) = (field(b, "repo")?, field(b, "unit")?, field(b, "head")?);
        crate::check_head(head)?;
        let source = self.lane.cfg.placement_sources.get(repo).cloned();
        let mut views: Vec<View> = Vec::new();
        for row in rows {
            if !views.iter().any(|v| v.is_of(row)) {
                views.push(View {
                    platform: row.platform,
                    arch: row.arch.clone(),
                    chosen: Ok((recipe.clone(), plan.clone())),
                });
            }
        }
        let (lane, repo, unit, head) = (
            self.lane.clone(),
            repo.to_owned(),
            unit.to_owned(),
            head.to_owned(),
        );
        Ok(tokio::task::spawn_blocking(move || {
            let dir = source
                .as_ref()
                .and_then(|src| lane.dir_at(src, &head, &unit).ok().flatten())
                .unwrap_or_else(|| crate::unit::dir(&unit));
            let mut paths = Vec::new();
            if !crate::unit::is_area(&unit) {
                paths.push(crate::unit::path_in(&dir, "tests.toml"));
            }
            if crate::unit::is_area(&unit) || lane.cfg.is_judge(&repo) {
                paths.push(format!("{}/tests.toml", crate::unit::plan(&repo, &unit)));
            }
            let tests = source
                .as_ref()
                .filter(|_| named.has_tests())
                .and_then(|src| {
                    let show = |path| lane.git(src, &["show", &format!("{head}:{path}")]).ok();
                    crate::Recipe::test_plan(&paths.iter().find_map(show)?).ok()
                });
            let tracked = |path: &str| {
                let src = source.as_ref();
                src.is_some_and(|src| lane.tracked_in(src, &head, &dir, path))
            };
            for view in &mut views {
                let Ok((recipe, plan)) = &mut view.chosen else {
                    continue;
                };
                plan.provisional = named.has_tests() && tests.is_none();
                let decisions = recipe.left_out.clone();
                let (platform, arch) = (view.platform, view.arch.as_deref());
                let site = Site {
                    platform,
                    arch,
                    tracked: &tracked,
                    // One that is not known to be approved stays a step of the build.
                    omitted: &|step| {
                        !plan.pending_omissions
                            && crate::lane::omitted(&decisions, step, platform, arch)
                    },
                };
                let chosen = named.select(recipe, &mut plan.steps, tests.as_ref(), &site);
                if let Err(why) = chosen {
                    view.chosen = Err(why.to_string());
                }
            }
            views
        })
        .await?)
    }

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

    // Admission and preparation can repair a stale directory report.
    // The shared placement hook itself must stay read-only.
    pub(super) async fn refresh_inputs(&self, h: &dyn Hub, b: &Value) -> Result<()> {
        if h.host().is_some() && (b["unit"] == "release" || b["purpose"] == "artifact") {
            for doc in self.history(h).await?.values() {
                let row = &doc.value;
                if row["host"] == self.lane.cfg.host
                    && row["repo"] == b["repo"]
                    && row["purpose"] == "artifact"
                    && row["status"] == "pass"
                    && row["removed"] != true
                    && row["package_present"] != self.has_package(work(row))
                {
                    self.refresh_presence(h, field(row, "id")?).await?;
                }
            }
        }
        Ok(())
    }

    pub(super) async fn share_placements(&self, h: &dyn Hub, only: Option<&str>) -> Result<()> {
        let lane = self.lane.clone();
        self.refresh_repositories(h, async move {
            tokio::task::spawn_blocking(move || lane.buildable_recipes()).await?
        })
        .await;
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
                if !crate::recipe::unit_ok(&unit)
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

    async fn exact_recipe(
        &self,
        h: &dyn Hub,
        repo: &str,
        unit: &str,
        head: &str,
    ) -> Result<Option<crate::Recipe>> {
        crate::check_head(head)?;
        let path = self.lane.cfg.root.join("placement").join(head).join(unit);
        let text = if let Some(text) = optional(&path)? {
            Some(text)
        } else if let Some(d) = h.doc_get(&name(head, unit)).await? {
            Some(field(&d.value, "recipe")?.to_owned())
        } else if let Some(src) = self.lane.cfg.placement_sources.get(repo) {
            let lane = self.lane.clone();
            let (src, head) = (src.clone(), head.to_owned());
            // A unit or library that is not on main yet has its reviewed plan there.
            let mut paths = Vec::new();
            if !crate::unit::is_area(unit) {
                for dir in crate::unit::dirs(unit) {
                    paths.push(crate::unit::path_in(&dir, "recipe.toml"));
                }
            }
            if crate::unit::is_area(unit) || self.lane.cfg.is_judge(repo) {
                paths.push(format!("{}/recipe.toml", crate::unit::plan(repo, unit)));
            }
            // The object store is a hint. Only checkout can reject the
            // candidate. Keep errors from activated snapshots and hub reads.
            let candidate = tokio::task::spawn_blocking(move || {
                paths.iter().find_map(|path| {
                    let show = ["show", &format!("{head}:{path}")];
                    let out = lane.exec.git(&src, &show).ok()?;
                    out.ok.then(|| crate::Recipe::parse(&out.stdout).ok())?
                })
            })
            .await?;
            return Ok(candidate.filter(|r| r.unit.as_deref() == Some(unit) && r.repo == repo));
        } else {
            None
        };
        Ok(text.as_deref().map(crate::Recipe::parse).transpose()?)
    }

    pub(super) async fn package_snapshot(&self, h: &dyn Hub, head: &str) -> Result<Option<Value>> {
        crate::check_head(head)?;
        let path = self
            .lane
            .cfg
            .root
            .join("placement")
            .join(head)
            .join("packages.json");
        if let Some(index) = optional(&path)? {
            return Ok(Some(serde_json::from_str(&index)?));
        }
        Ok(h.doc_get(&name(head, "release"))
            .await?
            .map(|d| d.value["packages"].clone()))
    }

    /// The recipe of `unit` that is installed on `host`, by the start `owner` of its builder.
    /// `None`: that host has none with a step for it, or has not said so.
    pub(super) async fn installed_on(
        &self,
        h: &dyn Hub,
        host: &str,
        owner: i64,
        repo: &str,
        unit: &str,
    ) -> Result<Option<crate::Recipe>> {
        if host == self.lane.cfg.host {
            // The directory is read at once: what is removed there builds no more.
            let text = optional(&self.lane.cfg.installed_recipes(repo).join(unit))?;
            return Ok(text.and_then(|text| of_unit(&text, repo, unit)));
        }
        let Some(listed) = h.doc_get(&recipes_doc(host)).await? else {
            return Ok(None);
        };
        if listed.value["host"] != host || listed.value["owner"] != owner {
            return Ok(None);
        }
        let Some(digest) = listed.value["repositories"][repo][unit].as_str() else {
            return Ok(None);
        };
        let text = h.doc_get(&text_doc(digest)).await?;
        Ok(text.and_then(|d| of_unit(d.value["recipe"].as_str()?, repo, unit)))
    }

    /// The recipe of `unit` on main, or at the main that `resolved` names. Without a copy of
    /// that one, the installed recipe does if it has the same revision: `installed`, that of
    /// the host in question, or else the one here.
    pub(super) async fn main_recipe(
        &self,
        h: &dyn Hub,
        repo: &str,
        unit: &str,
        resolved: &Value,
        installed: Option<&crate::Recipe>,
    ) -> Result<Option<crate::Recipe>> {
        if let Some(main) = resolved["main"].as_str()
            && let Some(recipe) = self.exact_recipe(h, repo, unit, main).await?
        {
            return Ok(Some(recipe));
        }
        let recipe = if let Some(recipe) = installed {
            recipe.clone()
        } else {
            let root = self.lane.cfg.installed_recipes(repo);
            let Some(text) = optional(&root.join(unit))? else {
                return Ok(None);
            };
            crate::Recipe::parse(&text)?
        };
        let same = resolved.is_null()
            || resolved["recipe_rev"] == crate::lane::digest(&serde_json::to_vec(&recipe)?);
        Ok(same.then_some(recipe))
    }

    pub(super) async fn placement_data(&self, h: &dyn Hub, b: &Value) -> Result<PlacementData> {
        self.placement_data_at(h, b, &Value::Null, None).await
    }

    /// [`Self::placement_data`] for a build whose former attempt chose `resolved` from main.
    /// `installed`: as for [`Self::main_recipe`], and for a build by the recipe of its commit
    /// what to go by where that one is not known.
    pub(super) async fn placement_data_at(
        &self,
        h: &dyn Hub,
        b: &Value,
        resolved: &Value,
        installed: Option<&crate::Recipe>,
    ) -> Result<PlacementData> {
        let unit = field(b, "unit")?;
        ensure!(crate::recipe::unit_ok(unit), "bad unit");
        let repo = field(b, "repo")?;
        ensure!(hgl_ai_kit::hub::is_repo(repo), "invalid repository");
        let head = field(b, "head")?;
        crate::check_head(head)?;
        let purpose = field(b, "purpose")?;
        let base = b["base"].as_str().filter(|_| purpose == "gate");
        let mut recipe = match purpose {
            "gate" => {
                self.exact_recipe(h, repo, unit, base.context("missing gate base")?)
                    .await?
            }
            "main" => self.exact_recipe(h, repo, unit, head).await?,
            "iterate" | "custom" | "artifact" | "release" => {
                let exact = self.exact_recipe(h, repo, unit, head).await?;
                // The commit's own is often not known here. That of the host in question says
                // at least what the unit has for its platform.
                exact.or_else(|| installed.cloned())
            }
            _ => {
                let main = self.main_recipe(h, repo, unit, resolved, installed).await?;
                Some(main.with_context(|| match resolved["main"].as_str() {
                    Some(main) => format!("no copy here of the recipe of {unit} at {main}"),
                    None => format!(
                        "missing installed placement recipe: `hgl-ai build recipe activate \
                         {unit} --repo {repo} --host {}` installs it",
                        self.lane.cfg.host
                    ),
                })?)
            }
        };
        let source = self.lane.cfg.placement_sources.get(repo);
        let check_omissions = recipe.as_ref().is_some_and(|r| !r.left_out.is_empty());
        let mut packages = Value::Null;
        let mut merged = None;
        let compiling = b["compile_only"].is_object();
        let kept = crate::lane::compile::kept_repository(b);
        let mut release_cut = (kept && base == Some(head)).then_some(false);
        if let Some(base) = base.filter(|base| *base != head)
            && (unit == "release" || check_omissions || kept)
            && let Some(src) = source
        {
            let lane = self.lane.clone();
            let (src, base, head, name) = (
                src.clone(),
                base.to_owned(),
                head.to_owned(),
                unit.to_owned(),
            );
            // A conflict, a bad candidate or a missing object belongs to
            // checkout. Keep routing by the known base and platform.
            match tokio::task::spawn_blocking(move || {
                lane.gate_metadata(&src, &base, &head, &name, kept, compiling)
            })
            .await?
            {
                Ok((candidate, versions, cut)) => {
                    if candidate.unit.as_deref() == Some(unit) && candidate.repo == repo {
                        merged = Some(candidate);
                        packages = versions;
                        release_cut = cut;
                    }
                }
                Err(error) => tracing::debug!(%error, "deferring gate comparison to checkout"),
            }
        }

        let mut pending_omissions = false;
        if let Some(r) = &mut recipe {
            ensure!(
                r.unit.as_deref() == Some(unit) && r.repo == repo,
                "wrong placement recipe"
            );
            // The lane requires the same approval on main and the candidate.
            // A missing copy leaves the decision to checkout. A known
            // disagreement makes the step mandatory here too.
            if check_omissions && !matches!(purpose, "artifact" | "release") {
                let other = match purpose {
                    "iterate" | "custom" => {
                        self.main_recipe(h, repo, unit, resolved, installed).await?
                    }
                    "gate" if base != Some(head) => merged,
                    _ => self.exact_recipe(h, repo, unit, head).await?,
                };
                if let Some(other) = other {
                    r.left_out.retain(|o| {
                        other.unit == r.unit && other.repo == r.repo && other.left_out.contains(o)
                    });
                } else {
                    pending_omissions = true;
                }
            }
        }
        if (unit == "release" || purpose == "artifact") && !base.is_some_and(|base| base != head) {
            if let Some(index) = self.package_snapshot(h, head).await? {
                packages = index;
            } else if let Some(src) = source {
                let lane = self.lane.clone();
                let src = src.clone();
                let head = head.to_owned();
                match tokio::task::spawn_blocking(move || lane.package_versions(&src, &head))
                    .await?
                {
                    Ok(versions) => packages = versions,
                    Err(error) => tracing::debug!(%error, "deferring package lookup to checkout"),
                }
            }
        }
        Ok(PlacementData {
            recipe,
            packages,
            pending_omissions,
            release_cut,
        })
    }
}
