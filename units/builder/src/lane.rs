//! The execution half of v2 service::Lane and execute_job. The caller owns
//! publication. A tree is taken through its command, never a second clone.
use crate::{
    Recipe,
    admit::{Identity, LaneFacts},
    build::{BuildStatus, Platform, Summary},
    driver::{self, Meta, Options},
    exec::{
        Cancel, Executor, Workspace,
        local::Local,
        ssh::{Conn, Dialect, Ssh},
    },
    request,
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};

#[derive(Debug, Clone, Deserialize)]
pub struct Settings {
    pub host: String,
    pub root: PathBuf,
    pub contracts: PathBuf,
    pub tree: PathBuf,
    pub checks: PathBuf,
    pub toolchain: String,
    #[serde(default)]
    pub sccache: Option<PathBuf>,
    #[serde(default)]
    pub rust_default: Option<String>,
    #[serde(default)]
    pub sdk: BTreeMap<String, String>,
    #[serde(default)]
    pub git_urls: BTreeMap<String, String>,
    #[serde(default)]
    pub remote: Option<Remote>,
    #[serde(default)]
    pub resources: crate::config::Builder,
}
#[derive(Debug, Clone, Deserialize)]
pub struct Remote {
    pub alias: String,
    pub root: String,
    pub platform: Platform,
    pub arch: String,
    pub dialect: String,
    pub ssh: PathBuf,
    #[serde(default)]
    pub lan: crate::config::lan::Lan,
}
pub struct Lane {
    pub cfg: Settings,
    pub exec: Arc<dyn Executor>,
    pub arch: String,
    admission: Option<Arc<driver::admission::Host>>,
}

pub fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key].as_str().with_context(|| format!("missing {key}"))
}
fn clean(p: &Path) -> bool {
    !p.is_absolute()
        && p.components().all(|p| {
            matches!(
                p,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
}
pub fn digest(input: &[u8]) -> u64 {
    u64::from_be_bytes(Sha256::digest(input)[..8].try_into().unwrap()) >> 1
}

pub struct Prepared {
    pub ws: Workspace,
    pub meta: Meta,
    pub recipe: Recipe,
    pub opts: Options,
    pub checkout: String,
    pub tree: String,
    pub tree_key: String,
    pub identity: Identity,
    pub version: String,
    pub packed: Value,
}

impl Lane {
    pub async fn new(cfg: Settings) -> Result<Self> {
        ensure!(
            cfg.root.is_absolute() && !cfg.toolchain.is_empty(),
            "builder needs an absolute root and a toolchain fingerprint"
        );
        ensure!(
            regex::Regex::new("^[a-z0-9][a-z0-9-]{0,23}$")?.is_match(&cfg.host),
            "bad host"
        );
        fs::create_dir_all(&cfg.root)?;
        let mut arch = std::env::consts::ARCH.to_owned();
        let mut admission = None;
        let exec: Arc<dyn Executor> = if let Some(remote) = &cfg.remote {
            let dialect = Dialect::parse(&remote.dialect).context("unknown remote shell")?;
            ensure!(
                remote.platform != Platform::Macos,
                "a macOS builder must run locally"
            );
            let conn = Conn::new(
                &cfg.host,
                &remote.alias,
                remote.ssh.clone(),
                &cfg.root,
                dialect,
            )?;
            remote.lan.validate().map_err(anyhow::Error::msg)?;
            let router = Arc::new(crate::exec::route::Router::new(
                remote.lan.clone(),
                remote.ssh.clone(),
            ));
            conn.route_via(router.clone());
            router.connect(&conn).await.map_err(anyhow::Error::msg)?;
            arch = remote.arch.clone();
            Arc::new(
                Ssh::new(
                    remote.platform,
                    dialect,
                    &remote.root,
                    cfg.sdk.clone(),
                    conn,
                )
                .recorded(),
            )
        } else {
            let local = Local::new(cfg.root.clone(), cfg.sdk.clone(), Default::default())
                .cxx_cache_gib(8)
                .rust_default(cfg.rust_default.clone())
                .recorded()?;
            if cfg.resources.concurrency > 0 {
                admission = Some(driver::admission::Host::native(
                    false,
                    #[cfg(target_os = "macos")]
                    crate::exec::record::Records::new(cfg.root.join("records")),
                    64,
                    &cfg.resources,
                    &cfg.root.join("ledger"),
                    &cfg.root.join("logs"),
                )?);
            }
            Arc::new(local)
        };
        Ok(Self {
            cfg,
            exec,
            arch,
            admission,
        })
    }
    pub fn platform(&self) -> String {
        format!(
            "{}-{}",
            self.exec.platform(),
            if self.arch == "aarch64" {
                "arm64"
            } else {
                &self.arch
            }
        )
    }
    pub fn tree(&self, cmd: &str, args: &[&str], input: Option<Value>) -> Result<Value> {
        let (exit, result) = self.tree_command(cmd, args, input)?;
        if exit != Some(0) && cmd == "remove" {
            bail!("{}", field(&result, "error")?);
        }
        ensure!(exit == Some(0), "tree {cmd}: {}", result["code"]);
        Ok(result)
    }
    // At task end another service can have removed the place already.
    pub(crate) fn remove_ended_place(&self, place: &str) -> Result<()> {
        let (exit, result) = self.tree_command("remove", &[place], None)?;
        if exit != Some(0) && !(exit == Some(1) && result["code"] == "gone") {
            bail!("{}", field(&result, "error")?);
        }
        Ok(())
    }
    fn tree_command(
        &self,
        cmd: &str,
        args: &[&str],
        input: Option<Value>,
    ) -> Result<(Option<i32>, Value)> {
        let mut c = Command::new(&self.cfg.tree);
        c.arg(cmd).args(args).arg("--json");
        let request = input
            .map(|v| -> Result<_> {
                let mut file = tempfile::NamedTempFile::new_in(&self.cfg.root)?;
                file.write_all(&serde_json::to_vec(&v)?)?;
                c.arg("--request").arg(file.path());
                Ok(file)
            })
            .transpose()?;
        let out = c.stdin(Stdio::null()).output()?;
        drop(request);
        let result: Value = serde_json::from_slice(&out.stdout).context("unreadable tree reply")?;
        Ok((out.status.code(), result))
    }
    pub(crate) fn git(&self, src: &str, args: &[&str]) -> Result<String> {
        let out = self
            .exec
            .git(src, args)
            .map_err(|e| anyhow::anyhow!("{e:?}"))?;
        ensure!(out.ok, "cannot verify checkout ({})", args[0]);
        Ok(out.stdout.trim_end().into())
    }
    pub fn free(&self, key: &str, id: &str) -> Result<()> {
        let (exit, result) = self.tree_command(
            "free",
            &[],
            Some(json!({"key":key,"user":{"kind":"build","build":id}})),
        )?;
        // On replay another user may have taken the tree already.
        // Our build owes no further release in that case.
        if exit == Some(1) && result["code"] == "in-use" {
            return Ok(());
        }
        if exit != Some(0) {
            bail!("{}", field(&result, "error")?);
        }
        ensure!(
            result["key"] == key && result["freed"].is_boolean(),
            "invalid tree free result"
        );
        Ok(())
    }

    // Recovery also covers a lost make/copy reply. Never give back a
    // different user's tree (including a later user of this same key).
    pub fn free_owned(&self, id: &str) -> Result<()> {
        let rows = self.tree("list", &[], None)?;
        for row in rows.as_array().context("invalid tree list")? {
            if row["host"] == self.cfg.host
                && row["user"]["kind"] == "build"
                && row["user"]["build"] == id
            {
                self.free(field(row, "key")?, id)?;
            }
        }
        Ok(())
    }

    pub fn take(&self, record: &Value) -> Result<(Workspace, String)> {
        let id = field(record, "id")?;
        let repo = field(record, "repo")?;
        let head = field(record, "head").context("a pushed head is required")?;
        let user = json!({"kind":"build","build":id});
        let main = matches!(field(record, "purpose")?, "artifact" | "release");
        let mut expected = format!("{}={repo}", self.cfg.host);
        let mut base_sha = None;
        let result = if main {
            self.tree(
                "make",
                &[],
                Some(json!({"user":user,"kind":"main","repo":repo})),
            )?
        } else {
            let issue = record["issue"].as_u64().context("no task")?;
            expected.push_str(&format!("={issue}"));
            let task = json!({"repo":repo,"issue":issue});
            if let Some(key) = request::asked_body(&record["asked"])["tree"].as_str() {
                let purpose = key
                    .strip_prefix(&format!("{expected}="))
                    .context("wrong task tree")?;
                ensure!(matches!(purpose, "test" | "debug"), "invalid role tree");
                expected = key.to_owned();
                self.tree(
                    "copy",
                    &[],
                    Some(json!({"task":task,"user":user,"purpose":purpose,"at":head})),
                )?
            } else if let Some(base) = record["base"].as_str() {
                crate::check_head(base)?;
                base_sha = Some(base.to_owned());
                let merge = json!({"head":head,"base":base});
                let trees = self.tree("list", &[], None)?;
                if trees
                    .as_array()
                    .context("invalid tree list")?
                    .iter()
                    .any(|t| {
                        t["key"] == expected
                            || t["host"] == self.cfg.host
                                && t["task"] == task
                                && t["kind"] == "task"
                    })
                {
                    expected.push_str("=gate");
                    self.tree(
                        "copy",
                        &[],
                        Some(json!({"task":task,"user":user,"purpose":"gate","merge":merge})),
                    )?
                } else {
                    self.tree("make",&[],Some(json!({"task":task,"user":user,"create":{"kind":"implement","title":""},"merge":merge})))?
                }
            } else {
                self.tree(
                    "make",
                    &[],
                    Some(json!({"task":task,"user":user,"at":head})),
                )?
            }
        };
        ensure!(result["key"] == expected, "tree gave another checkout");
        let reported = Path::new(field(&result, "dir")?);
        ensure!(
            reported.is_absolute() || clean(reported),
            "invalid tree directory"
        );
        let absolute = self.cfg.root.join(reported);
        let dir = absolute.to_str().context("invalid tree path")?;
        let src = format!("{dir}/src");
        if main {
            self.git(&src, &["fetch", "origin", "main"])?;
            self.git(&src, &["merge-base", "--is-ancestor", head, "origin/main"])?;
            self.git(&src, &["checkout", "--detach", head])?;
        }
        if record["purpose"] == "custom"
            && let Some(parent) = record["asked"]["request"]["env"]["about"]["head"].as_str()
        {
            self.git(&src, &["merge-base", "--is-ancestor", parent, head])?;
        }
        let cold =
            request::asked_body(&record["asked"])["cold"] == true || record["replaces"].is_string();
        let build = if cold {
            format!("{dir}/build/{id}")
        } else {
            format!("{dir}/build")
        };
        let tmp = format!("{dir}/tmp/{id}");
        if self.cfg.remote.is_none() {
            fs::create_dir_all(&tmp)?;
            fs::create_dir_all(&build)?;
        }
        Ok((
            Workspace {
                src,
                build,
                tmp,
                job: Some(dir.to_owned()),
                clone: None,
                slot: true,
                base_sha,
            },
            expected,
        ))
    }

    // Contract names need not contain their directory (note.build and
    // build-log are examples). Resolve names and transitive schema imports
    // in this checkout, including each owner's examples and hub grants.
    fn contract_inputs(
        &self,
        src: &str,
        manifest: &toml::Value,
        inputs: &mut BTreeMap<String, String>,
    ) -> Result<()> {
        let files = self.git(
            src,
            &["ls-tree", "-r", "--name-only", "HEAD", "--", "contracts"],
        )?;
        let mut schemas = BTreeMap::new();
        for path in files.lines().filter(|s| s.ends_with(".schema.json")) {
            let Some((dir, file)) = path.rsplit_once('/') else {
                continue;
            };
            ensure!(
                schemas.insert(file, dir).is_none(),
                "ambiguous schema {file}"
            );
        }
        let mut pending: Vec<_> = ["provides", "consumes"]
            .iter()
            .filter_map(|k| manifest.get(*k)?.as_array())
            .flatten()
            .filter_map(toml::Value::as_str)
            .map(|name| format!("{name}.schema.json"))
            .collect();
        let mut paths = std::collections::BTreeSet::from(["contracts/common".to_owned()]);
        let mut visited = std::collections::BTreeSet::new();
        let reference =
            regex::Regex::new(r##""\$ref"\s*:\s*"(?:[^"#]*/)?([^"/#]+\.schema\.json)"##)?;
        while let Some(file) = pending.pop() {
            if !visited.insert(file.clone()) {
                continue;
            }
            let dir = schemas
                .get(file.as_str())
                .with_context(|| format!("unknown contract {file}"))?;
            paths.insert(dir.to_string());
            let schema = self.git(src, &["show", &format!("HEAD:{dir}/{file}")])?;
            pending.extend(reference.captures_iter(&schema).map(|c| c[1].to_owned()));
        }
        for path in paths {
            inputs.insert(
                path.clone(),
                self.git(src, &["ls-tree", "HEAD", "--", &path])?,
            );
        }
        Ok(())
    }

    fn read_recipe(&self, ws: &Workspace, unit: &str, rev: &str) -> Result<Recipe> {
        let text = self.git(
            &ws.src,
            &["show", &format!("{rev}:units/{unit}/recipe.toml")],
        )?;
        let recipe = Recipe::parse(&text)?;
        ensure!(
            recipe.unit.as_deref() == Some(unit),
            "recipe names another unit"
        );
        Ok(recipe)
    }
    pub fn prepare(&self, record: &Value, packed: Value) -> Result<Prepared> {
        let b = request::asked_body(&record["asked"]);
        let head = field(record, "head")?;
        let unit = field(record, "unit")?;
        let id = field(record, "id")?;
        let repo = field(record, "repo")?;
        let purpose = field(record, "purpose")?;
        let (ws, tree_key) = self.take(record)?;
        let work = PathBuf::from(&ws.src);
        let dir = format!("units/{unit}");
        let cold = record["cold"] == true || b["cold"] == true || record["replaces"].is_string();
        let mut meta = Meta {
            slot: Some(if cold {
                crate::build::SlotUse::Cold
            } else {
                crate::build::SlotUse::Warm
            }),
            builder_job: true,
            id: id.into(),
            repo: repo.into(),
            head: Some(head.into()),
            base: record["base"].as_str().map(String::from),
            base_sha: ws.base_sha.clone(),
            host: self.cfg.host.clone(),
            issue: b["issue"].as_u64(),
            requester: b["requester"].as_str().map(String::from),
            ..Default::default()
        };
        let sha = self.git(&ws.src, &["rev-parse", "HEAD"])?;
        let tree = self.git(&ws.src, &["rev-parse", "HEAD^{tree}"])?;
        driver::verify_input(self.exec.as_ref(), &ws, &meta, &sha, &tree)
            .map_err(|_| anyhow::anyhow!("tree failed checkout proof"))?;
        let version = self.git(&ws.src, &["log", "-1", "--format=%H", "HEAD", "--", &dir])?;
        crate::check_head(&version)?;
        if matches!(purpose, "artifact" | "release") {
            meta.base_sha = Some(head.into());
        }
        let main = if let Some(base) = &ws.base_sha {
            base.as_str()
        } else if matches!(purpose, "artifact" | "release") {
            head
        } else {
            "origin/main"
        };
        let landed = self.landed_recipe(&ws.src, unit, main, false)?;
        let mut recipe = if matches!(purpose, "iterate" | "custom") {
            self.read_recipe(&ws, unit, "HEAD")?
        } else {
            landed.clone()
        };
        ensure!(recipe.repo == repo, "wrong recipe repository");
        let recipe_rev = digest(&serde_json::to_vec(&recipe)?);
        meta.recipe_rev = Some(recipe_rev);
        if let Some(rev) = b["recipe_rev"].as_u64() {
            ensure!(rev == recipe_rev, "stale recipe");
        }
        let omissions = self.read_recipe(&ws, unit, "HEAD")?.left_out;
        let platform = self.exec.platform();
        let left_out: Vec<_> = recipe
            .left_out
            .iter()
            .filter(|o| {
                landed.left_out.contains(o)
                    && omissions.contains(o)
                    && (o["platform"].is_null() || o["platform"] == platform.as_str())
                    && (o["arch"].is_null() || o["arch"] == self.arch)
            })
            .collect();
        ensure!(
            !left_out.iter().any(|o| o["what"] == "platform"),
            "platform left out"
        );
        recipe.steps.retain(|s| {
            s.applies(platform)
                && s.arch.as_ref().is_none_or(|a| a.contains(&self.arch))
                && !left_out.iter().any(|o| {
                    s.target.as_deref().is_some_and(|v| o["target"] == v)
                        || s.package.as_deref().is_some_and(|v| o["package"] == v)
                })
        });
        let without = record["without"].as_str();
        let custom = purpose == "custom";
        let names = if custom {
            &b["test"]["steps"]
        } else {
            &b["steps"]
        };
        let only: Option<Vec<String>> = serde_json::from_value(names.clone())?;
        let plan = recipe.plan(platform, only.as_deref())?;
        let selected: Vec<_> = plan.into_iter().map(|s| s.name.clone()).collect();
        ensure!(
            without.is_none_or(|n| selected.iter().any(|s| s == n)),
            "unknown omitted step"
        );
        recipe
            .steps
            .retain(|s| selected.contains(&s.name) && Some(s.name.as_str()) != without);
        for step in &mut recipe.steps {
            ensure!(clean(Path::new(&step.cwd)), "invalid working directory");
            step.cwd = format!("{dir}/{}", step.cwd);
            if let Some(n) = without {
                step.needs.retain(|need| *need != format!("step:{n}"));
            }
            step.paths = None;
        }
        ensure!(!recipe.steps.is_empty(), "no build steps for platform");
        if custom {
            ensure!(
                recipe.steps.iter().all(|s| s
                    .needs
                    .iter()
                    .all(|n| !n.starts_with("step:") || selected.contains(&n[5..].to_string()))),
                "custom build needs the named artifact"
            );
        }
        // Key the unit and every contract it reads by Git object, including
        // examples and rights, and the kit by the commit that last changed it.
        let mut inputs = BTreeMap::new();
        inputs.insert(
            dir.clone(),
            self.git(&ws.src, &["rev-parse", &format!("HEAD:{dir}")])?,
        );
        inputs.insert(
            "kit".into(),
            self.git(&ws.src, &["log", "-1", "--format=%H", "HEAD", "--", "kit"])?,
        );
        let manifest = self.git(&ws.src, &["show", &format!("HEAD:{dir}/unit.toml")])?;
        let manifest: toml::Value = toml::from_str(&manifest)?;
        inputs.insert("recipe".into(), recipe_rev.to_string());
        self.contract_inputs(&ws.src, &manifest, &mut inputs)?;
        let lane = LaneFacts {
            label: self.cfg.host.clone(),
            platform: platform.to_string(),
            arch: self.arch.clone(),
            sdks: self.cfg.sdk.clone(),
            sdk_commits: self.exec.hgraph_inventory().unwrap_or_default(),
            executor: self.exec.kind().into(),
            toolchains: BTreeMap::from([("toolchain".into(), self.cfg.toolchain.clone())]),
            ..Default::default()
        };
        let identity = Identity::of(b, &json!(inputs), &recipe, &lane, without, &packed);
        let log_dir = if meta.issue.is_some() && self.cfg.remote.is_none() {
            work.parent().context("no place")?.join("logs").join(id)
        } else {
            self.cfg.root.join("logs").join(id)
        };
        fs::create_dir_all(&log_dir)?;
        let mut env = driver::build_env(id, &ws);
        if !cold
            && b["measurement"] != true
            && let Some(wrapper) = self.cfg.sccache.clone().or_else(|| {
                self.cfg
                    .remote
                    .is_none()
                    .then(|| crate::exec::local::find_on_path("sccache"))
                    .flatten()
            })
        {
            env.extend(crate::cache::rust::wrapper(
                &wrapper,
                &self.cfg.toolchain,
                &self.platform(),
            ));
        }
        if custom {
            let against = self
                .cfg
                .root
                .join("artifacts")
                .join(field(record, "artifact_source")?);
            ensure!(against.is_dir(), "named build artifacts missing");
            env.push(("HGL_AI_ARTIFACTS".into(), against.display().to_string()));
        }
        if repo == "hgl-ai" {
            let checks = self.cfg.checks.to_str().context("checks path")?;
            ensure!(!checks.contains('\''), "invalid checks path");
            let mut steps = Vec::new();
            for check in ["change", "contracts", "units", "literals"] {
                if check == "change" && matches!(purpose, "artifact" | "release") {
                    continue;
                }
                let base = if matches!(check, "change" | "contracts") {
                    format!(" --base {main}")
                } else {
                    String::new()
                };
                let run = format!("'{checks}' {check}{base}");
                steps.push(serde_json::from_value(
                    json!({"name":format!("checks-{check}"),"run":run}),
                )?);
            }
            steps.append(&mut recipe.steps);
            recipe.steps = steps;
        }
        let opts = Options {
            gate: purpose == "gate",
            cxx_origin: self.cfg.git_urls.get(repo).map(|url| driver::CxxOrigin {
                url: url.clone(),
                active: matches!(purpose, "artifact" | "release"),
            }),
            trigger: request::trigger(b),
            env,
            log_dir,
            git_urls: self.cfg.git_urls.clone(),
            keep_going: b["keep_going"] == true,
            admission: self.admission.as_ref().map(|a| a.build()),
            sdk_authority: if matches!(purpose, "artifact" | "release") {
                driver::SdkAuthority::Current
            } else {
                Default::default()
            },
            ..Default::default()
        };
        Ok(Prepared {
            checkout: sha,
            tree,
            tree_key,
            ws,
            meta,
            recipe,
            opts,
            identity,
            version,
            packed,
        })
    }
    pub fn execute_job(
        &self,
        job: &Prepared,
        cancel: &Cancel,
        progress: &mut dyn FnMut(&Summary),
    ) -> Result<Summary> {
        let driven = driver::drive(
            self.exec.as_ref(),
            &job.ws,
            &job.recipe,
            &job.meta,
            &job.opts,
            cancel,
            progress,
        );
        let mut summary = driven.summary;
        if driven.unreachable {
            bail!("executor lost supervision")
        }
        if summary.status == BuildStatus::Pass {
            let synthetic = !summary.steps.iter().any(|s| s.name == "pack");
            if synthetic {
                let mut start = summary.clone();
                start.steps.push(crate::build::StepSummary::new(
                    "pack",
                    crate::build::StepStatus::Running,
                ));
                progress(&start);
            }
            if let Err(error) = crate::pack::pack(self, job, &mut summary, cancel) {
                let mut row =
                    crate::build::StepSummary::new("pack", crate::build::StepStatus::Fail);
                row.reason = Some(crate::redact::single_line(&error.to_string(), 240));
                if let Some(pack) = summary.steps.iter_mut().find(|s| s.name == "pack") {
                    *pack = row;
                } else {
                    summary.steps.push(row);
                }
                summary.status = BuildStatus::Fail;
                summary.total_steps = Some(summary.steps.len() as u32);
            }
            if synthetic {
                progress(&summary);
            }
        }
        crate::store::write_builder_final(&job.opts.log_dir, &summary, 0)?;
        Ok(summary)
    }
}

impl Lane {
    fn install(&self, dir: &Path, name: &str, data: &[u8]) -> Result<()> {
        fs::create_dir_all(dir)?;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(data)?;
        file.persist(dir.join(name))?;
        Ok(())
    }
    pub fn remember_log(&self, id: &str, path: &Path) -> Result<()> {
        crate::build::check_build_id(id)?;
        self.install(
            &self.cfg.root.join("log-index"),
            id,
            path.to_str().context("invalid log path")?.as_bytes(),
        )
    }
    pub fn log_dir(&self, id: &str) -> Result<PathBuf> {
        crate::build::check_build_id(id)?;
        Ok(fs::read_to_string(self.cfg.root.join("log-index").join(id))
            .context("log unavailable")?
            .into())
    }
    pub fn refresh_recipe(&self, unit: &str) -> Result<()> {
        ensure!(crate::recipe::name_ok(unit), "bad unit");
        let id = crate::build::new_build_id();
        let build = (|| -> Result<()> {
            let result = self.tree(
                "make",
                &[],
                Some(json!({"user":{"kind":"build","build":id},"kind":"main","repo":"hgl-ai"})),
            )?;
            let dir = self.cfg.root.join(field(&result, "dir")?).join("src");
            let src = dir.to_str().context("invalid tree path")?;
            self.git(src, &["fetch", "origin", "main"])?;
            self.landed_recipe(src, unit, "origin/main", true)?;
            Ok(())
        })();
        self.free_owned(&id)?;
        build
    }
    fn landed_recipe(&self, src: &str, unit: &str, rev: &str, refresh: bool) -> Result<Recipe> {
        ensure!(crate::recipe::name_ok(unit), "bad unit");
        let object = self.git(
            src,
            &["rev-parse", &format!("{rev}:units/{unit}/recipe.toml")],
        )?;
        crate::check_head(&object)?;
        let dir = self.cfg.root.join("recipes").join(unit);
        let text = if !refresh && let Ok(text) = fs::read_to_string(dir.join(&object)) {
            text
        } else {
            let text = self.git(src, &["cat-file", "blob", &object])?;
            self.install(&dir, &object, text.as_bytes())?;
            text
        };
        let r = Recipe::parse(&text)?;
        ensure!(r.unit.as_deref() == Some(unit), "recipe names another unit");
        Ok(r)
    }
}
