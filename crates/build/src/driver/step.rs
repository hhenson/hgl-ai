//! Preparation, execution and parsing of an individual recipe step.
use std::collections::BTreeMap;
use std::path::PathBuf;

use super::{Options, read_log};
use crate::exec::local::ccache;
use crate::exec::{Cancel, Executor, HostError, StepSpec, Workspace, expand_vars};
use crate::parse::{self, Parsed, Reports};
use crate::recipe::{Need, Recipe, Step, sdk_var};
use crate::selection::{CHANGED_ALL_ENV, CHANGED_ENV, Offer};
use hgl_ai_proto::build::{StepStatus, StepSummary};

pub(super) struct StepContext<'a> {
    pub cxx_tools: BTreeMap<String, crate::exec::CxxTools>,
    pub started: std::time::Instant,
    pub selected_sdk: Option<(String, String)>,
    pub exec: &'a dyn Executor,
    pub ws: &'a Workspace,
    pub build_stop: &'a Cancel,
    pub recipe: &'a Recipe,
    pub opts: &'a Options,
    pub build_env: Vec<(String, String)>,
    pub mirrors: BTreeMap<String, String>,
    /// Changed paths, and how many, for the steps of an iteration build that ask for
    /// them (hgl-ai#1698), by plan index.
    pub changed: BTreeMap<usize, Offer>,
    pub cargo_root: String,
    pub scratch_root: String,
}

pub(super) struct Completion {
    pub summary: StepSummary,
    pub parsed: Parsed,
    pub unreachable: bool,
}

impl StepContext<'_> {
    pub fn log(&self, step: &Step) -> PathBuf {
        self.opts.log_dir.join(format!("{}.log", step.name))
    }

    /// The first `tool:` need the executor cannot use here, as the step's reason.
    pub fn blocked(&self, step: &Step, cancel: &Cancel) -> Option<String> {
        step.needs().iter().find_map(|need| match need {
            Need::Tool(t) => self
                .exec
                .tool_blocked(t, &self.log(step), cancel)
                .map(|why| format!("needs {need}: {why}")),
            _ => None,
        })
    }

    pub fn prepare(&self, index: usize, step: &Step) -> Result<StepSpec, HostError> {
        let exec = self.exec;
        if step
            .needs
            .iter()
            .any(|n| matches!(n.as_str(), "sdk:hgraph-sdks" | "sdk:hgraph-deps"))
            && let Some((tag, commit)) = &self.selected_sdk
            && exec.hgraph_inventory().as_ref().and_then(|m| m.get(tag)) != Some(commit)
        {
            return Err(HostError::Failed(format!(
                "SDK {tag} is no longer marked at {commit}"
            )));
        }
        if step
            .cargo_group
            .as_deref()
            .is_some_and(|g| !crate::recipe::cargo_group_ok(g))
        {
            return Err(HostError::Failed("invalid Cargo output group".into()));
        }
        let outputs = super::cargo_outputs(&self.cargo_root, step.cargo_group.as_deref());
        let scratch = crate::exec::step_tmp(&self.scratch_root, index);
        let mut paths = Vec::from(outputs);
        paths.push(("TMPDIR".into(), scratch.clone()));
        if exec.platform() == hgl_ai_proto::build::Platform::Windows {
            paths.extend([
                ("TEMP".into(), scratch.clone()),
                ("TMP".into(), scratch.clone()),
            ]);
        }
        let reserved = |key: &str| paths.iter().any(|(k, _)| key.eq_ignore_ascii_case(k));
        let mut env = self.build_env.clone();
        env.retain(|(key, _)| !reserved(key));
        env.extend_from_slice(&paths);
        for n in exec.sdk_names() {
            if let Some(p) = exec.sdk(&n) {
                env.push((sdk_var(&n), p));
            }
        }
        for need in step.needs() {
            match &need {
                Need::Step(_) => {} // The coordinator checks planned prerequisites.
                Need::Sdk(n) => match exec.sdk(n) {
                    Some(p) => env.push((sdk_var(n), p)),
                    None => {
                        return Err(HostError::Failed(crate::request::missing_sdk_reason(n)));
                    }
                },
                Need::Source(n) => {
                    let var = crate::recipe::source_var(n);
                    if !env.iter().any(|(k, _)| *k == var) {
                        return Err(HostError::Failed(format!(
                            "needs {need}: this builder does not stage sources"
                        )));
                    }
                }
                Need::Git(n) => {
                    let var = crate::recipe::git_var(n);
                    if let Some(path) = self.mirrors.get(&var) {
                        env.push((var, path.clone()));
                    }
                }
                Need::Tool(t) => match exec.has_tool(t) {
                    Ok(true) => {}
                    Ok(false) => {
                        return Err(HostError::Failed(format!("needs {need}: not on PATH")));
                    }
                    Err(e @ HostError::Unreachable(_)) => return Err(e),
                    Err(HostError::Failed(e)) => {
                        return Err(HostError::Failed(format!("needs {need}: {e}")));
                    }
                },
            }
        }
        for (k, v) in self.recipe.env.iter().chain(&step.env) {
            if reserved(k) {
                continue;
            }
            let v = expand_vars(v, &env);
            env.push((k.clone(), v));
        }
        // Only the driver says which paths changed; a recipe or caller value is dropped.
        // Without an offer both are set empty, never left out: every executor overlays the
        // step's environment on what it inherits, so an empty value also hides one the
        // builder process itself holds, and the step runs its whole suite (r23).
        env.retain(|(k, _)| {
            !k.eq_ignore_ascii_case(CHANGED_ENV) && !k.eq_ignore_ascii_case(CHANGED_ALL_ENV)
        });
        let (under, all) = self
            .changed
            .get(&index)
            .map_or((String::new(), String::new()), |o| {
                (o.under.clone(), o.all.clone())
            });
        env.push((CHANGED_ENV.into(), under));
        env.push((CHANGED_ALL_ENV.into(), all));
        // Keep the recipe on the selected release even if an earlier step
        // edits the checkout or a cached compiler's copy of HGRAPH_TAG.
        if let Some((tag, _)) = &self.selected_sdk {
            env.retain(|(key, _)| key != "HGL_AI_HGRAPH_TAG");
            env.push(("HGL_AI_HGRAPH_TAG".into(), tag.clone()));
        }
        if self.opts.admission.is_none() {
            super::capacity::unpooled(step, exec.kind() == "local", &mut env);
        }
        let mut script = step
            .run_for(exec.platform())
            .expect("planned steps run here")
            .to_owned();
        if let Some(config) = &step.cxx_cache {
            let tools = self.cxx_tools.get(&config.source);
            if tools.is_some() && exec.platform() == hgl_ai_proto::build::Platform::Macos {
                script.insert_str(0, ccache::APPLE_COMPILER);
            }
            ccache::configure(
                config,
                tools,
                self.ws,
                &self.recipe.repo,
                &scratch,
                &mut env,
            );
        }
        Ok(StepSpec {
            slice: Default::default(),
            limit_slice: self
                .opts
                .admission
                .as_ref()
                .is_some_and(|a| a.host.allows_slices),
            track_profile: self
                .opts
                .admission
                .as_ref()
                .is_some_and(|a| a.host.profiles),
            scratch: Some(scratch),
            cargo: self.opts.cargo.clone(),
            name: step.name.clone(),
            script,
            cwd: step.cwd.clone(),
            env,
            mem_bytes: step.memcap_bytes(),
            time: step.time_limit(),
            address_limit: step.address_limit.unwrap_or(true),
            macos_debug: step.macos_debug.unwrap_or(false),
        })
    }

    pub fn execute(
        &self,
        step: &Step,
        spec: StepSpec,
        mut st: StepSummary,
        cancel: &Cancel,
    ) -> Completion {
        let exec = self.exec;
        let ws = self.ws;
        let log_dir = &self.opts.log_dir;
        let log = self.log(step);
        let cancel = &cancel.for_worker(self.build_stop);
        let r = exec.run_step(ws, &spec, &log, cancel);
        st.start_offset_ms = r
            .launched
            .map(|t| t.saturating_duration_since(self.started).as_millis() as u64);
        if r.unreachable {
            st.status = StepStatus::Stopped;
            st.reason = if spec.track_profile {
                r.error
            } else {
                Some("the remote dropped".into())
            };
            return Completion {
                summary: st,
                parsed: Parsed::default(),
                unreachable: true,
            };
        }
        st.exit = r.exit;
        st.wall_ms = r.wall.as_millis() as u64;
        st.cpu_ms = r.cpu.map(|d| d.as_millis() as u64);
        st.peak_bytes = r.peak;
        st.cap_bytes = r.cap;
        st.limit = r.limit.map(String::from);
        st.log_bytes = std::fs::metadata(&log).map(|m| m.len()).unwrap_or(0);
        st.status = if r.stopped {
            StepStatus::Stopped
        } else if matches!(
            r.error.as_deref(),
            Some(crate::store::CARGO_CACHE_MISS | hgl_ai_proto::build::HOST_OOM)
        ) {
            StepStatus::NotRun
        } else if r.error.is_none() && r.exit == Some(0) && r.limit.is_none() {
            StepStatus::Pass
        } else {
            StepStatus::Fail
        };
        st.reason = match (&r.error, r.limit) {
            (Some(e), _) => Some(e.clone()),
            (None, Some("memory")) => Some(format!(
                "reached its {} memory cap",
                hgl_ai_cap::format_size(spec.mem_bytes)
            )),
            (None, Some(_)) => Some(format!(
                "reached its {} time limit",
                hgl_ai_cap::format_duration(spec.time)
            )),
            _ => None,
        };
        // Artifacts, then the parse (which may read XML reports among them).
        let mut reports: Vec<(String, Vec<u8>)> = Vec::new();
        if !step.artifacts.is_empty() {
            let dest = log_dir.join("artifacts").join(&step.name);
            for p in exec.collect(ws, &step.cwd, &step.artifacts, &spec.env, &dest, cancel) {
                let rel = p
                    .strip_prefix(log_dir)
                    .map(|r| r.display().to_string())
                    .unwrap_or_else(|_| p.display().to_string());
                if rel.ends_with(".xml") {
                    reports.push((rel.clone(), read_log(&p)));
                }
                st.artifacts.push(rel);
            }
        }
        let bytes = read_log(&log);
        let parsed = parse::parse(
            step.parser,
            &bytes,
            step.patterns.as_ref(),
            &Reports {
                files: reports
                    .iter()
                    .map(|(n, b)| (n.clone(), b.as_slice()))
                    .collect(),
            },
        );
        st.cache = parsed.cache.map(String::from);
        if let Some(config) = &step.cxx_cache
            && self.cxx_tools.contains_key(&config.source)
            && let Some(scratch) = &spec.scratch
        {
            st.cxx_cache = ccache::stats(ws, scratch);
        }
        Completion {
            summary: st,
            parsed,
            unreachable: false,
        }
    }
}
