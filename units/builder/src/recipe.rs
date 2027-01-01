//! Recipes (BUILD-1, BUILD-2): the steps that build and test a repository, as TOML.
//!
//! ```toml
//! repo = "demo"
//! env = { CARGO_TERM_COLOR = "never" }     # every step
//!
//! [[step]]
//! name = "compile"
//! run = "cargo build --workspace --locked --message-format=json"
//! # or per platform: run.default = "...", run.windows = "..."
//! cwd = "."                                 # relative to the checkout
//! env = { RUST_BACKTRACE = "0" }
//! platforms = ["linux", "macos", "windows"] # default: all
//! on = ["main", "release"]                  # optional build trigger selector
//! paths = ["crates/bridge/**", "Cargo.lock"] # optional pull request filter
//! memcap_gb = 64                            # default 32; no cap on a Windows remote
//! address_limit = false                     # sanitizer builds: no per-process address limit
//! macos_debug = true                        # allow debugging within the same macOS step sandbox
//! time = "40m"                              # default 60m
//! parser = "cargo"                          # default lines
//! needs = ["sdk:example", "tool:cmake", "step:build"]
//! artifacts = ["$HGL_AI_BUILD_DIR/ctest.xml"]
//! patterns = { error = ['^ERROR: (?P<message>.*)'], warning = [] }   # parser `lines`
//!
//! # Top level: `inert = ["CHANGELOG.md", "docs/notes/**"]` names files no step reads. With
//! # it (even `inert = []`), a changed path that no step's `paths` and no `inert` pattern
//! # names selects every step (hgl-ai#1742).
//!
//! [[source]]                                # a pinned archive steps read offline
//! name = "date"                             # needs = ["source:date"]
//! url = "https://archive.example/date-3.0.4.tar.gz"
//! sha256 = "56e05531ee8994124eeb498d0e6a5e1c3b9d4fccbecdf555fe266631368fb55f"
//!
//! [[git]]                                   # a pinned fleet repository
//! name = "compiler"                         # needs = ["git:compiler"]
//! repo = "compiler"
//! rev = "d92d91d159c84a02343112bb92c667efd7983e41"
//!
//! [release]                                 # a release cut gates as the nightly (hgl-ai#2441)
//! paths = ["docs/releases"]                 # a change to or under one makes the PR a release cut
//! steps = ["test-full"]                     # nightly steps its passing builds must hold
//!
//! [[generated]]                             # files a step regenerates and checks (hgl-ai#1750)
//! step = "conformance-map"                  # the step that fails when they are stale
//! paths = ["tests/conformance/rule-map.json"] # exact repository-relative files
//! ```

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::build::Platform;
use regex::Regex;
use serde::{Deserialize, Serialize};

/// Expand `$VAR` and `${VAR}` from `env` (others are left as written).
pub fn expand_vars(s: &str, env: &[(String, String)]) -> String {
    expand(s, env, |a, b| a == b)
}

/// As [`expand_vars`], with names that differ only in case as one, as Windows has them.
pub(crate) fn expand_windows_vars(s: &str, env: &[(String, String)]) -> String {
    expand(s, env, str::eq_ignore_ascii_case)
}

fn expand(s: &str, env: &[(String, String)], same: impl Fn(&str, &str) -> bool) -> String {
    let get = |k: &str| {
        env.iter()
            .rev()
            .find(|(n, _)| same(n, k))
            .map(|(_, v)| v.clone())
    };
    let mut out = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('$') {
        out.push_str(&rest[..i]);
        let after = &rest[i + 1..];
        let (name, used) = if let Some(b) = after.strip_prefix('{') {
            match b.find('}') {
                Some(e) => (&b[..e], e + 2),
                None => ("", 0),
            }
        } else {
            let e = after
                .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .unwrap_or(after.len());
            (&after[..e], e)
        };
        match (name.is_empty(), get(name)) {
            (false, Some(v)) => {
                out.push_str(&v);
                rest = &after[used..];
            }
            _ => {
                out.push('$');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RecipeError {
    #[error("recipe: {0}")]
    Parse(String),
    #[error("recipe: {0}")]
    Invalid(String),
    #[error("recipe: no step {0:?} in the recipe")]
    MissingStep(String),
}

impl RecipeError {
    /// It for a build's reason, event or log. The TOML parser quotes the line that it
    /// refuses, with any environment value in it, so of its text only the place is told.
    pub fn told(self) -> Self {
        let Self::Parse(text) = self else { return self };
        let place = text.lines().next().unwrap_or_default();
        Self::Parse(match place.starts_with("TOML parse error at line ") {
            true => place.to_owned(),
            false => "TOML parse error".into(),
        })
    }
}

/// `*` and `?` within one path segment.
pub fn wildcard(pattern: &str, name: &str) -> bool {
    fn go(p: &[u8], n: &[u8]) -> bool {
        match (p.first(), n.first()) {
            (None, None) => true,
            (Some(b'*'), _) => go(&p[1..], n) || (!n.is_empty() && go(p, &n[1..])),
            (Some(b'?'), Some(_)) => go(&p[1..], &n[1..]),
            (Some(a), Some(b)) if a == b => go(&p[1..], &n[1..]),
            _ => false,
        }
    }
    go(pattern.as_bytes(), name.as_bytes())
}

/// The default of `step_artifacts_mib`, in bytes.
pub const ARTIFACT_LIMIT: u64 = 256 << 20;
/// The most artifacts kept of one step.
pub const ARTIFACT_FILES: usize = 100;

pub const DEFAULT_MEMCAP_GB: u64 = 32;
pub const DEFAULT_TIME: &str = "60m";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Recipe {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<serde_json::Value>,
    pub repo: String,
    /// Flag steps above this percentage once the minimum sample is reached.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flakes: Option<FlakePolicy>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Patterns of files no step reads. Present (even empty), the recipe names every path:
    /// a changed path that no step's `paths` and no `inert` pattern matches selects every
    /// step. Absent, a path no step names selects nothing, as before (hgl-ai#1742).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inert: Option<Vec<String>>,
    #[serde(rename = "step")]
    pub steps: Vec<Step>,
    #[serde(default, rename = "resource", skip_serializing_if = "Vec::is_empty")]
    pub resources: Vec<Resource>,
    /// Pinned archives the dependency fetch stages for steps that need them.
    #[serde(default, rename = "source", skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<Source>,
    /// Pinned fleet repositories the builder stages through its checkout transport.
    #[serde(default, rename = "git", skip_serializing_if = "Vec::is_empty")]
    pub git_dependencies: Vec<GitDependency>,
    /// Files the repository generates, each set with the step that checks them.
    #[serde(default, rename = "generated", skip_serializing_if = "Vec::is_empty")]
    pub generated: Vec<Generated>,
    /// A pull request that cuts a release gates on the nightly's steps (hgl-ai#2441).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<Release>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resource {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<String>,
    pub paths: Vec<String>,
    pub run: Run,
    pub platforms: Vec<Platform>,
    pub mode: String,
    pub output: String,
}

pub(crate) fn resource_name(name: &str) -> bool {
    source_name_ok(name) && !name.contains('-')
}

impl Run {
    fn validate(&self) -> Result<(), String> {
        match self {
            Run::One(r) if r.trim().is_empty() => return Err("empty run".into()),
            Run::One(_) => {}
            Run::PerPlatform(m) => {
                if m.is_empty() {
                    return Err("empty run table".into());
                }
                for (k, v) in m {
                    if k != "default" && k.parse::<Platform>().is_err() {
                        return Err(format!(
                            "run.{k}: use a platform (linux, macos, windows) or default"
                        ));
                    }
                    if v.trim().is_empty() {
                        return Err(format!("empty run.{k}"));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn command(&self, p: Platform) -> Option<&str> {
        match self {
            Run::One(s) => Some(s),
            Run::PerPlatform(m) => m.get(p.as_str()).or_else(|| m.get("default")),
        }
        .map(String::as_str)
    }
}

/// What makes a pull request a release cut, and the steps its passing builds must hold.
/// The builder plans such a pull request as the nightly; the land check refuses a
/// passing build of one that lacks any of `steps` on its platform.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Release {
    /// Repository-relative files or directories, no patterns: a change to one, or under
    /// one, makes the pull request a release cut.
    pub paths: Vec<String>,
    /// Steps that must have passed, each for the platforms it applies to.
    pub steps: Vec<String>,
}

impl Release {
    /// Whether a changed path is one of `paths` or under one.
    pub fn covers(&self, path: &str) -> bool {
        self.paths.iter().any(|p| {
            path == p
                || path
                    .strip_prefix(p.as_str())
                    .is_some_and(|rest| rest.starts_with('/'))
        })
    }

    /// The globs of `paths` and of everything under each, for a path comparison.
    pub fn globs(&self) -> Vec<String> {
        self.paths
            .iter()
            .flat_map(|p| [p.clone(), format!("{p}/**")])
            .collect()
    }

    /// Whether `steps`, a build of `platform`, show every required step that runs there
    /// passed. A platform with none of them holds nothing.
    pub fn held(
        &self,
        recipe: &Recipe,
        platform: Platform,
        steps: &[crate::build::StepSummary],
    ) -> bool {
        use crate::build::StepStatus;
        let required = self.steps_on(recipe, platform);
        !required.is_empty()
            && required.iter().all(|n| {
                steps
                    .iter()
                    .any(|s| s.name == *n && s.status == StepStatus::Pass)
            })
    }

    /// The required steps that run on `platform`.
    pub fn steps_on(&self, recipe: &Recipe, platform: Platform) -> Vec<&str> {
        self.steps
            .iter()
            .map(String::as_str)
            .filter(|n| {
                recipe
                    .steps
                    .iter()
                    .any(|s| s.name == *n && s.applies(platform))
            })
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FlakePolicy {
    pub percent: u8,
    pub min_runs: u32,
}

impl Default for FlakePolicy {
    fn default() -> Self {
        Self {
            percent: 5,
            min_runs: 20,
        }
    }
}

/// Generated files and the step that checks they are current (hgl-ai#1750). The gate
/// carries a clean review over a change in these files alone when that step passed on the
/// tree that lands. Declared with the steps, so the two cannot drift: a declaration that
/// names no step is refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Generated {
    pub step: String,
    /// Exact repository-relative file paths, no patterns.
    pub paths: Vec<String>,
}

/// A pinned commit exposed to steps as a local bare repository at `HGL_AI_GIT_<NAME>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDependency {
    pub name: String,
    pub repo: String,
    pub rev: String,
    /// Fill the profiled builder's Cargo download cache from the pinned checkout.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cargo: bool,
}

impl GitDependency {
    pub fn var(&self) -> String {
        git_var(&self.name)
    }
}

pub fn git_var(name: &str) -> String {
    format!("HGL_AI_GIT_{}", name.to_ascii_uppercase().replace('-', "_"))
}

/// A source archive (`[[source]]`, hgl-ai#636): fetched by the builder before the
/// steps, checked against `sha256`, extracted, and given read-only to every step as
/// `HGL_AI_SOURCE_<NAME>` (the directory the archive was extracted into).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Source {
    pub name: String,
    /// `https:` only; redirects must stay on `https:`.
    pub url: String,
    /// The archive's SHA-256, 64 lowercase hex digits.
    pub sha256: String,
}

/// The longest source URL a recipe may give.
pub const SOURCE_URL_MAX: usize = 2048;

impl Source {
    fn validate(&self) -> Result<(), RecipeError> {
        let at = |m: &str| Err(RecipeError::Invalid(format!("source {:?}: {m}", self.name)));
        if !source_name_ok(&self.name) {
            return at("name: use [a-z0-9_-], at most 40");
        }
        let host = self.url.strip_prefix("https://").unwrap_or_default();
        if host.is_empty()
            || host.starts_with('/')
            || self.url.len() > SOURCE_URL_MAX
            || !self.url.bytes().all(|b| b.is_ascii_graphic())
        {
            return at("url: an https: URL of visible ASCII");
        }
        if self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return at("sha256: 64 lowercase hex digits");
        }
        Ok(())
    }
}

pub fn source_name_ok(n: &str) -> bool {
    n.len() <= 40
        && n.starts_with(|c: char| c.is_ascii_lowercase() || c.is_ascii_digit())
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c))
}

// One portable path component. In particular, Windows resolves device names
// even when they appear below an ordinary directory.
pub fn cargo_group_ok(group: &str) -> bool {
    source_name_ok(group)
        && !matches!(group, "con" | "prn" | "aux" | "nul")
        && !matches!(
            group.as_bytes(),
            [b'c', b'o', b'm', b'1'..=b'9'] | [b'l', b'p', b't', b'1'..=b'9']
        )
}

/// Git pathspecs that match every path none of `patterns` matches: the whole tree less
/// each pattern, read as a step's `paths` are (hgl-ai#1742).
pub fn unnamed_pathspecs(patterns: &[String]) -> Vec<String> {
    std::iter::once(":(top)".to_owned())
        .chain(patterns.iter().map(|p| format!(":(exclude,top,glob){p}")))
        .collect()
}

/// The environment variable a staged source is given in: `HGL_AI_SOURCE_<NAME>`.
pub fn source_var(name: &str) -> String {
    format!(
        "HGL_AI_SOURCE_{}",
        name.to_ascii_uppercase().replace('-', "_")
    )
}

/// A step's command: one for every platform, or one per platform with `default` for
/// the others.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Run {
    One(String),
    PerPlatform(BTreeMap<String, String>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "kebab-case")]
pub enum ParserKind {
    Cargo,
    Gcc,
    Clang,
    Msvc,
    Ctest,
    Catch2,
    Junit,
    HglTest,
    #[default]
    Lines,
}

/// The `lines` parser's patterns; named groups `file`, `line`, `col`, `code`, `message`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Patterns {
    #[serde(default)]
    pub error: Vec<String>,
    #[serde(default)]
    pub warning: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StepTrigger {
    Main,
    Release,
    PullRequest,
    Train,
    WorkflowDispatch,
    Nightly,
}

/// Optional ccache archive and namespace. Direct drivers invoke CXX themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CxxCache {
    pub source: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub direct: bool,
}

/// The role of an activated step in a compile-only build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CompileKind {
    Check,
    Build,
    Suites,
    /// A value rejected by build recipe validation.
    #[serde(skip)]
    Invalid,
}

impl<'de> Deserialize<'de> for CompileKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        // Defer validation until the reader knows whether compile is relevant.
        let value = toml::Value::deserialize(deserializer)?;
        Ok(match value.as_str() {
            Some("check") => Self::Check,
            Some("build") => Self::Build,
            Some("suites") => Self::Suites,
            _ => Self::Invalid,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Step {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    pub name: String,
    pub run: Run,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compile: Option<CompileKind>,
    #[serde(default = "dot")]
    pub cwd: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platforms: Option<Vec<Platform>>,
    /// Build triggers on which this step runs (`["main", "release"]`); default: all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on: Option<Vec<StepTrigger>>,
    /// Repository-relative glob patterns for pull request builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memcap_gb: Option<u64>,
    /// Opt in to sharing this checkout with other opted-in steps.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parallel_safe: bool,
    /// Expected memory for each job of this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_per_job_mib: Option<u32>,
    /// Optional working budget for inner jobs, leaving room for other processes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_budget_mib: Option<u32>,
    /// CPU ceiling for the step. The operating system shares the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jobs: Option<u32>,
    /// Older recipes use this spelling and require a memory estimate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_jobs: Option<u32>,
    /// Cargo output group for an audited concurrent recipe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cxx_cache: Option<CxxCache>,
    /// `false` for sanitizer builds (ASan, TSan): no per-process address-space limit
    /// where the cap falls back to one (`hgl-ai cap --no-address-limit`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address_limit: Option<bool>,
    /// Allow a debugger to access processes in the same macOS builder-step sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macos_debug: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<String>,
    #[serde(default)]
    pub parser: ParserKind,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub needs: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub artifacts: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub patterns: Option<Patterns>,
}

fn dot() -> String {
    ".".into()
}

/// What a step needs before it starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Need {
    /// `sdk:NAME`: a prefix configured on the builder (`[builder.sdk]`).
    Sdk(String),
    /// `tool:NAME`: a command on the builder's `PATH`.
    Tool(String),
    /// `step:NAME` (or a bare name): an earlier step that must pass when it runs.
    Step(String),
    /// `source:NAME`: a `[[source]]` of the recipe, staged by the dependency fetch.
    Source(String),
    /// `git:NAME`: a pinned `[[git]]` dependency.
    Git(String),
    Resource(String, String),
}

impl Need {
    pub fn parse(s: &str) -> Result<Need, RecipeError> {
        let ok = |n: &str| {
            !n.is_empty()
                && n.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "_.+-".contains(c))
        };
        let (kind, name) = s.split_once(':').unwrap_or(("step", s));
        if kind == "resource" {
            let (name, mode) = name.split_once('/').unwrap_or((name, "plain"));
            if resource_name(name) && name_ok(mode) {
                return Ok(Need::Resource(name.into(), mode.into()));
            }
        }
        if !ok(name) {
            return Err(RecipeError::Invalid(format!("need {s:?}")));
        }
        match kind {
            "sdk" => Ok(Need::Sdk(name.into())),
            "tool" => Ok(Need::Tool(name.into())),
            "step" => Ok(Need::Step(name.into())),
            "source" => Ok(Need::Source(name.into())),
            "git" => Ok(Need::Git(name.into())),
            _ => Err(RecipeError::Invalid(format!(
                "need {s:?}: use sdk:, tool:, step:, source:, resource: or git:"
            ))),
        }
    }
}

impl std::fmt::Display for Need {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Need::Sdk(n) => write!(f, "sdk:{n}"),
            Need::Tool(n) => write!(f, "tool:{n}"),
            Need::Step(n) => write!(f, "step:{n}"),
            Need::Source(n) => write!(f, "source:{n}"),
            Need::Resource(n, m) => write!(f, "resource:{n}/{m}"),
            Need::Git(n) => write!(f, "git:{n}"),
        }
    }
}

/// The environment variable an SDK's prefix is given in: `HGL_SDK_<NAME>`.
pub fn sdk_var(name: &str) -> String {
    format!(
        "HGL_SDK_{}",
        name.to_ascii_uppercase().replace(['-', '.', '+'], "_")
    )
}

pub(crate) fn unit_ok(s: &str) -> bool {
    s.len() <= 32
        && s.starts_with(|c: char| c.is_ascii_lowercase())
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}
pub(crate) fn arch_ok(s: &str) -> bool {
    matches!(s, "x86_64" | "aarch64")
}
fn target_ok(s: &str) -> bool {
    (1..=80).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"_.-".contains(&c))
}
pub fn name_ok(n: &str) -> bool {
    let mut c = n.chars();
    c.next()
        .is_some_and(|f| f.is_ascii_lowercase() || f.is_ascii_digit())
        && n.len() <= 40
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_.-".contains(c))
}

fn env_name_ok(n: &str) -> bool {
    !n.is_empty()
        && !n.starts_with(|c: char| c.is_ascii_digit())
        && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn path_pattern_ok(pattern: &str) -> bool {
    !pattern.contains(['\\', ':', '[', ']'])
        && !pattern.chars().any(char::is_control)
        && pattern
            .split('/')
            .all(|part| !matches!(part, "" | "." | "..") && (part == "**" || !part.contains("**")))
}

/// A declared generated file is one exact path: no pattern, nothing that leaves the checkout.
fn generated_path_ok(path: &str) -> bool {
    path_pattern_ok(path) && !path.contains(['*', '?', '{', '}', '!'])
}

impl Step {
    /// The step compares against the job's base, so its result is tied to
    /// that base for admission and Ready reuse, whatever the tree.
    pub fn requires_base(&self) -> bool {
        self.env.contains_key("HGL_AI_REQUIRES_BASE")
    }

    /// A strict comparison is skipped when the build has no comparison base.
    /// A `fallback` one still runs its own documented comparison there.
    pub fn skip_without_base(&self) -> bool {
        self.env
            .get("HGL_AI_REQUIRES_BASE")
            .is_some_and(|value| value != "fallback")
    }

    pub fn job_bytes(&self) -> u64 {
        u64::from(self.memory_per_job_mib.unwrap_or(1024)) << 20
    }

    /// Its commands for every platform.
    #[cfg(unix)]
    pub(crate) fn scripts(&self) -> impl Iterator<Item = &str> {
        let (one, more) = match &self.run {
            Run::One(s) => (Some(s), None),
            Run::PerPlatform(m) => (None, Some(m.values())),
        };
        one.into_iter()
            .chain(more.into_iter().flatten())
            .map(String::as_str)
    }

    /// The command on `p`, if the step has one there.
    pub fn run_for(&self, p: Platform) -> Option<&str> {
        self.run.command(p)
    }

    /// Runs on `p`: listed (or no list) and a command for it.
    pub fn on_arch(&self, arch: Option<&str>) -> bool {
        self.arch
            .as_ref()
            .is_none_or(|arches| arch.is_none_or(|a| arches.iter().any(|s| s == a)))
    }

    pub fn applies(&self, p: Platform) -> bool {
        self.platforms.as_ref().is_none_or(|ps| ps.contains(&p)) && self.run_for(p).is_some()
    }

    pub fn memcap_bytes(&self) -> u64 {
        self.memcap_gb.unwrap_or(DEFAULT_MEMCAP_GB) << 30
    }

    pub fn time_limit(&self) -> Duration {
        let t = self.time.as_deref().unwrap_or(DEFAULT_TIME);
        crate::config::parse_duration(t).expect("validated")
    }

    /// Allow one retry in the verdict and admission deadlines. Each execution
    /// still runs under the original cap.
    pub fn budget(&self) -> Duration {
        self.time_limit().saturating_mul(2)
    }

    pub fn needs(&self) -> Vec<Need> {
        self.needs
            .iter()
            .map(|n| Need::parse(n).expect("validated"))
            .collect()
    }
}

impl Recipe {
    /// Fleet repository whose release tags supply the SDK, resolved via the same
    /// transport as the other Git inputs. Only the stored recipe selects it.
    pub fn hgraph_repo(&self) -> Option<&str> {
        self.env.get("HGL_HGRAPH_REPO").map(String::as_str)
    }

    pub fn parse(text: &str) -> Result<Recipe, RecipeError> {
        let r: Recipe = toml::from_str(text).map_err(|e| RecipeError::Parse(e.to_string()))?;
        r.validate()?;
        Ok(r)
    }

    #[cfg(unix)]
    fn without_compile(text: &str) -> Result<Self, RecipeError> {
        let mut recipe: Self =
            toml::from_str(text).map_err(|e| RecipeError::Parse(e.to_string()))?;
        for step in &mut recipe.steps {
            step.compile = None;
        }
        Ok(recipe)
    }

    /// Compile-ahead only uses roles from the activated recipe.
    #[cfg(unix)]
    pub(crate) fn compile_candidate(text: &str) -> Result<Self, RecipeError> {
        let recipe = Self::without_compile(text)?;
        recipe.validate()?;
        Ok(recipe)
    }

    /// Resource needs are resolved by the tester. They introduce no edges
    /// in the builder's joint plan and stay intact in the packed file.
    #[cfg(unix)]
    pub(crate) fn test_plan(text: &str) -> Result<Self, RecipeError> {
        Self::test_steps(text, false)
    }

    #[cfg(unix)]
    pub(crate) fn test_steps(text: &str, allow_empty: bool) -> Result<Self, RecipeError> {
        let mut plan = Self::without_compile(text)?;
        for step in &mut plan.steps {
            let mut names = BTreeSet::new();
            for need in step
                .needs
                .iter()
                .filter_map(|n| n.strip_prefix("resource:"))
            {
                let (name, mode) = need.split_once('/').unwrap_or((need, "plain"));
                if !resource_name(name) || !name_ok(mode) || !names.insert(name) {
                    return Err(RecipeError::Invalid(format!(
                        "invalid or repeated resource need {need}"
                    )));
                }
            }
            step.needs.retain(|n| !n.starts_with("resource:"));
        }
        plan.validate_steps(allow_empty)?;
        Ok(plan)
    }

    pub fn validate(&self) -> Result<(), RecipeError> {
        self.validate_steps(false)
    }

    fn validate_steps(&self, allow_empty: bool) -> Result<(), RecipeError> {
        let bad = |m: String| Err(RecipeError::Invalid(m));
        if self.unit.as_deref().is_some_and(|s| !unit_ok(s)) {
            return bad("invalid unit".into());
        }
        let mut pairs = BTreeSet::new();
        for r in &self.resources {
            if !resource_name(&r.name)
                || !name_ok(&r.mode)
                || !pairs.insert((&r.name, &r.mode))
                || (r.paths.is_empty() && r.git.is_none())
                || r.git
                    .as_ref()
                    .is_some_and(|name| !self.git_dependencies.iter().any(|d| &d.name == name))
                || r.lock.as_ref().is_some_and(|path| {
                    r.git.is_none()
                        || !generated_path_ok(path)
                        || path.rsplit('/').next() != Some("Cargo.lock")
                })
                || !r.paths.iter().all(|p| path_pattern_ok(p))
                || r.platforms.is_empty()
                || r.output.contains(['\\', ':', '\0'])
                || r.output.split('/').any(|p| matches!(p, "" | "." | ".."))
            {
                return bad(format!(
                    "invalid or duplicate resource {}/{}",
                    r.name, r.mode
                ));
            }
            r.run
                .validate()
                .map_err(|e| RecipeError::Invalid(format!("resource {}: {e}", r.name)))?;
        }
        for o in &self.left_out {
            let what = o["what"].as_str().unwrap_or_default();
            if !matches!(what, "platform" | "target" | "package")
                || !o[what].is_string()
                || (matches!(what, "target" | "platform")
                    && (o.get("arch").is_none() || o.get("platform").is_none()))
                || o.get("arch")
                    .is_some_and(|v| !v.as_str().is_some_and(arch_ok))
                || o.get("platform")
                    .is_some_and(|v| !matches!(v.as_str(), Some("linux" | "macos" | "windows")))
                || o.get("target")
                    .is_some_and(|v| !v.as_str().is_some_and(target_ok))
                || o.get("package")
                    .is_some_and(|v| !v.as_str().is_some_and(name_ok))
                || o["by"].as_str().is_some_and(|s| s.chars().count() > 200)
                || o["why"].as_str().is_some_and(|s| s.chars().count() > 2048)
                || o["on"].as_str().is_none_or(|s| s.len() != 10)
                || ["by", "on", "why"]
                    .iter()
                    .any(|k| o[k].as_str().is_none_or(str::is_empty))
                || chrono::NaiveDate::parse_from_str(
                    o["on"].as_str().unwrap_or_default(),
                    "%Y-%m-%d",
                )
                .is_err()
            {
                return bad("invalid left_out decision".into());
            }
        }
        if self.repo.is_empty()
            || !self
                .repo
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
            || self.repo.starts_with('.')
        {
            return bad(format!("repo {:?}", self.repo));
        }
        if !allow_empty && self.steps.is_empty() {
            return bad("no steps".into());
        }
        if self
            .hgraph_repo()
            .is_some_and(|repo| crate::build::check_repo(repo).is_err())
        {
            return bad("HGL_HGRAPH_REPO must name a fleet repository".into());
        }
        if self
            .flakes
            .is_some_and(|f| f.percent > 100 || f.min_runs == 0)
        {
            return bad("flakes requires percent in 0..=100 and min_runs > 0".into());
        }
        let mut vars = BTreeSet::new();
        for src in &self.sources {
            src.validate()?;
            if !vars.insert(source_var(&src.name)) {
                return bad(format!("source {:?} appears twice", src.name));
            }
        }
        for dep in &self.git_dependencies {
            if !source_name_ok(&dep.name) {
                return bad("git dependency name: use [a-z0-9_-], at most 40".into());
            }
            if crate::build::check_repo(&dep.repo).is_err() || crate::check_head(&dep.rev).is_err()
            {
                return bad(format!(
                    "git dependency {:?}: expected a fleet repository name and a full commit SHA",
                    dep.name
                ));
            }
            if !vars.insert(dep.var()) {
                return bad(format!("git dependency {:?} appears twice", dep.name));
            }
        }
        for k in self.env.keys() {
            if !env_name_ok(k) {
                return bad(format!("env name {k:?}"));
            }
        }
        if let Some(inert) = &self.inert
            && !inert.iter().all(|p| path_pattern_ok(p))
        {
            return bad("inert must be repository-relative globs".into());
        }
        if let Some(release) = &self.release {
            let at = |m: &str| RecipeError::Invalid(format!("release: {m}"));
            if release.paths.is_empty() || !release.paths.iter().all(|p| generated_path_ok(p)) {
                return Err(at("paths must be repository-relative files or directories"));
            }
            if release.steps.is_empty() {
                return Err(at("steps must be nonempty"));
            }
            for n in &release.steps {
                let Some(step) = self.steps.iter().find(|s| s.name == *n) else {
                    return Err(at(&format!("step {n:?} is not in the recipe")));
                };
                if step
                    .on
                    .as_deref()
                    .is_some_and(|on| !on.contains(&StepTrigger::Nightly))
                {
                    return Err(at(&format!("step {n:?} does not run in the nightly")));
                }
            }
            // A build of any platform the recipe has steps for may be asked for a verdict,
            // and a release cut plans it as the nightly: it needs release steps to hold,
            // whatever triggers its own steps run on, else none of its passes could show the
            // scope the gate asks for.
            for p in [Platform::Linux, Platform::Macos, Platform::Windows] {
                if self.steps.iter().any(|s| s.applies(p)) && release.steps_on(self, p).is_empty() {
                    return Err(at(&format!(
                        "no release step runs on {}, where the recipe has steps",
                        p.as_str()
                    )));
                }
            }
        }
        let mut seen = BTreeSet::new();
        let mut declared = BTreeSet::new();
        for g in &self.generated {
            let at = |m: &str| RecipeError::Invalid(format!("generated {:?}: {m}", g.step));
            if !self.steps.iter().any(|s| s.name == g.step) {
                return Err(at("names no step of the recipe"));
            }
            if g.paths.is_empty() {
                return Err(at("paths must be nonempty"));
            }
            for p in &g.paths {
                if !generated_path_ok(p) {
                    return Err(at(&format!(
                        "path {p:?}: use an exact repository-relative file"
                    )));
                }
                if !declared.insert(p.as_str()) {
                    return Err(at(&format!("path {p:?} is declared twice")));
                }
            }
        }
        for s in &self.steps {
            let at = |m: &str| RecipeError::Invalid(format!("step {:?}: {m}", s.name));
            if s.compile == Some(CompileKind::Invalid) {
                return Err(at("compile must be check, build or suites"));
            }
            if s.arch
                .as_ref()
                .is_some_and(|a| a.iter().any(|v| !arch_ok(v)))
                || s.target.as_deref().is_some_and(|s| !target_ok(s))
                || s.package.as_deref().is_some_and(|s| !name_ok(s))
            {
                return Err(at("invalid architecture, target or package"));
            }
            if !name_ok(&s.name) {
                return Err(at("name: use [a-z0-9_.-], at most 40"));
            }
            if let Some(cache) = &s.cxx_cache {
                if !self.sources.iter().any(|src| src.name == cache.source) {
                    return Err(at("cxx_cache needs a declared source"));
                }
                if !source_name_ok(&cache.mode) {
                    return Err(at("cxx_cache needs a lowercase mode name"));
                }
                if cache.direct && !s.env.contains_key("CXX") {
                    return Err(at("direct cxx_cache needs a step CXX"));
                }
            }
            if let Some(group) = &s.cargo_group
                && !cargo_group_ok(group)
            {
                return Err(at("cargo_group must be a portable lowercase group name"));
            }
            s.run.validate().map_err(|e| at(&e))?;
            if s.cwd.starts_with('/')
                || s.cwd.contains(':')
                || s.cwd.split(['/', '\\']).any(|p| p == "..")
            {
                return Err(at("cwd must stay inside the checkout"));
            }
            for k in s.env.keys() {
                if !env_name_ok(k) {
                    return Err(at(&format!("env name {k:?}")));
                }
            }
            if let Some(on) = &s.on
                && on.is_empty()
            {
                return Err(at("on must be nonempty"));
            }
            if let Some(paths) = &s.paths
                && (paths.is_empty() || !paths.iter().all(|p| path_pattern_ok(p)))
            {
                return Err(at("paths must be nonempty repository-relative globs"));
            }
            if s.memcap_gb.is_some_and(|gb| gb > u64::MAX >> 30) {
                return Err(at("memcap_gb is too large to express in bytes"));
            }
            if s.memcap_gb == Some(0) {
                return Err(at("memcap_gb must be at least 1"));
            }
            if s.job_budget_mib
                .is_some_and(|mib| (u64::from(mib) << 20) > s.memcap_bytes())
            {
                return Err(at("job_budget_mib exceeds memcap_gb"));
            }
            if s.memory_per_job_mib == Some(0) {
                return Err(at("memory_per_job_mib must be at least 1"));
            }
            if let Some(budget) = s.job_budget_mib
                && s.memory_per_job_mib.is_none_or(|job| budget < job)
            {
                return Err(at(
                    "job_budget_mib requires memory_per_job_mib and must fit one job",
                ));
            }
            if s.jobs.is_some() && s.min_jobs.is_some() {
                return Err(at("jobs cannot accompany min_jobs"));
            }
            if let Some(jobs) = s.jobs.or(s.min_jobs) {
                let budget = s
                    .job_budget_mib
                    .map_or(s.memcap_gb.unwrap_or(DEFAULT_MEMCAP_GB) << 10, u64::from);
                let too_many = s
                    .memory_per_job_mib
                    .is_some_and(|mib| u64::from(mib) * u64::from(jobs) > budget);
                if s.min_jobs.is_some() && (jobs == 0 || s.memory_per_job_mib.is_none() || too_many)
                {
                    return Err(at(
                        "min_jobs must be at least 1, requires memory_per_job_mib and must fit the job budget",
                    ));
                }
                if jobs == 0 || too_many {
                    return Err(at("jobs must be positive and fit the job budget"));
                }
            }
            if let Some(t) = &s.time
                && crate::config::parse_duration(t).is_none_or(|d| d.is_zero())
            {
                return Err(at(&format!("time {t:?}: use 90s, 40m, 2h")));
            }
            let mut resources = BTreeSet::new();
            for n in &s.needs {
                match Need::parse(n)? {
                    Need::Step(dep) if !seen.contains(&dep) => {
                        return Err(at(&format!("needs step {dep}, which is not before it")));
                    }
                    Need::Source(src) if !self.sources.iter().any(|x| x.name == src) => {
                        return Err(at(&format!("needs source {src}, which is not declared")));
                    }
                    Need::Resource(name, mode) => {
                        if !pairs.contains(&(&name, &mode)) || !resources.insert(name.clone()) {
                            return Err(at(&format!("unknown or repeated resource {name}/{mode}")));
                        }
                    }
                    Need::Git(git) if !self.git_dependencies.iter().any(|x| x.name == git) => {
                        return Err(at(&format!(
                            "needs git dependency {git}, which is not declared"
                        )));
                    }
                    _ => {}
                }
            }
            for a in &s.artifacts {
                if a.trim().is_empty()
                    || a.contains(['\'', '"', '`', '\n', ';', '|', '&', '<', '>'])
                    || a.split(['/', '\\']).any(|p| p == "..")
                {
                    return Err(at(&format!("artifact {a:?}")));
                }
            }
            if let Some(p) = &s.patterns {
                for re in p.error.iter().chain(&p.warning) {
                    Regex::new(re).map_err(|e| at(&format!("pattern {re:?}: {e}")))?;
                }
            }
            if !seen.insert(s.name.clone()) {
                return Err(at("appears twice"));
            }
        }
        Ok(())
    }

    /// Every pattern a step's `paths` or the recipe's `inert` list names, from all steps
    /// whatever their platform. `None` when the recipe has no `inert` list: it does not
    /// claim to name every path (hgl-ai#1742).
    pub fn named_patterns(&self) -> Option<Vec<String>> {
        self.inert.as_ref()?;
        Some(self.every_named_pattern())
    }

    /// [`Recipe::named_patterns`] whether or not the recipe has an `inert` list.
    pub fn every_named_pattern(&self) -> Vec<String> {
        self.steps
            .iter()
            .filter_map(|s| s.paths.as_deref())
            .flatten()
            .chain(self.inert.iter().flatten())
            .cloned()
            .collect()
    }

    /// The `git` arguments that list, NUL-separated, each tracked file no step's `paths`
    /// and no `inert` pattern matches (`hgl-ai build recipe check --tracked`).
    pub fn unnamed_files_args(&self) -> Vec<String> {
        // As the planner reads them, whatever GIT_LITERAL_PATHSPECS says.
        ["--no-literal-pathspecs", "ls-files", "-z", "--"]
            .map(String::from)
            .into_iter()
            .chain(unnamed_pathspecs(&self.every_named_pattern()))
            .collect()
    }

    /// The steps that run on `p`, in order; `only` selects some of them by name.
    pub fn plan(&self, p: Platform, only: Option<&[String]>) -> Result<Vec<&Step>, RecipeError> {
        if let Some(only) = only {
            for n in only {
                if !name_ok(n) {
                    return Err(RecipeError::Invalid("invalid requested step name".into()));
                }
                match self.steps.iter().find(|s| &s.name == n) {
                    None => {
                        return Err(RecipeError::MissingStep(n.clone()));
                    }
                    Some(s) if !s.applies(p) => {
                        return Err(RecipeError::Invalid(format!(
                            "step {n:?} does not run on {p}"
                        )));
                    }
                    Some(_) => {}
                }
            }
        }
        Ok(self
            .steps
            .iter()
            .filter(|s| s.applies(p))
            .filter(|s| only.is_none_or(|o| o.contains(&s.name)))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const R: &str = r#"
repo = "demo"
env = { A = "1" }

[[step]]
name = "build"
run = "make"
parser = "gcc"

[[step]]
name = "test"
run.default = "make test"
run.windows = "nmake test"
platforms = ["linux", "windows"]
needs = ["step:build", "sdk:hgraph", "tool:cmake"]
memcap_gb = 32
time = "40m"
"#;

    #[test]
    fn unavailable_step_names_are_bounded_before_reporting() {
        let recipe = Recipe::parse(R).unwrap();
        for name in ["fixture-sensitive\x1b\n".to_owned(), "a".repeat(512)] {
            let err = recipe.plan(Platform::Linux, Some(&[name])).unwrap_err();
            assert_eq!(err.to_string(), "recipe: invalid requested step name");
        }
        let err = recipe
            .plan(Platform::Linux, Some(&["new-step".into()]))
            .unwrap_err();
        assert_eq!(err, RecipeError::MissingStep("new-step".into()));
    }

    #[test]
    fn rejects_invalid_compile_roles() {
        for compile in [r#""""#, r#"["suites"]"#, r#""unknown""#] {
            let text =
                format!("repo='demo'\n[[step]]\nname='build'\nrun='true'\ncompile={compile}\n");
            let error = Recipe::parse(&text).unwrap_err();
            assert!(error.to_string().contains("compile"), "{error}");
            #[cfg(unix)]
            {
                assert_eq!(
                    Recipe::compile_candidate(&text).unwrap().steps[0].compile,
                    None
                );
                assert_eq!(Recipe::test_plan(&text).unwrap().steps[0].compile, None);
            }
        }
    }

    #[test]
    fn parse_and_plan() {
        let r = Recipe::parse(R).unwrap();
        assert_eq!(r.steps[0].parser, ParserKind::Gcc);
        assert_eq!(r.steps[1].parser, ParserKind::Lines);
        assert_eq!(r.steps[1].run_for(Platform::Windows), Some("nmake test"));
        assert_eq!(r.steps[1].run_for(Platform::Linux), Some("make test"));
        assert_eq!(r.steps[1].memcap_bytes(), 32 << 30);
        assert_eq!(r.steps[0].memcap_bytes(), 32 << 30);
        assert_eq!(r.steps[1].time_limit(), Duration::from_secs(2400));
        let names = |v: Vec<&Step>| v.iter().map(|s| s.name.clone()).collect::<Vec<_>>();
        assert_eq!(names(r.plan(Platform::Macos, None).unwrap()), ["build"]);
        assert_eq!(
            names(r.plan(Platform::Linux, None).unwrap()),
            ["build", "test"]
        );
        assert_eq!(
            names(r.plan(Platform::Linux, Some(&["test".into()])).unwrap()),
            ["test"]
        );
        assert!(r.plan(Platform::Linux, Some(&["nope".into()])).is_err());
        assert!(r.plan(Platform::Macos, Some(&["test".into()])).is_err());
        assert_eq!(
            r.steps[1].needs(),
            [
                Need::Step("build".into()),
                Need::Sdk("hgraph".into()),
                Need::Tool("cmake".into())
            ]
        );
        assert_eq!(sdk_var("hgraph-deps"), "HGL_SDK_HGRAPH_DEPS");
    }

    #[test]
    fn rejects() {
        let bad = [
            ("repo = \"x\"\nstep = []\n", "no steps"),
            (
                "repo = \"x\"\n[[step]]\nname = \"A\"\nrun = \"x\"\n",
                "name",
            ),
            (
                "repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\nneeds = [\"b\"]\n",
                "not before",
            ),
            (
                "repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\ncwd = \"../up\"\n",
                "inside",
            ),
            (
                "repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\ntime = \"soon\"\n",
                "time",
            ),
            (
                "repo = \"x\"\n[[step]]\nname = \"a\"\nrun.beos = \"x\"\n",
                "platform",
            ),
            (
                "repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\nparser = \"bogus\"\n",
                "",
            ),
            (
                "repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\npatterns = { error = [\"(\"] }\n",
                "pattern",
            ),
            (
                "repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\nartifacts = [\"a;b\"]\n",
                "artifact",
            ),
            (
                "repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\n[[step]]\nname = \"a\"\nrun = \"y\"\n",
                "twice",
            ),
        ];
        for (text, want) in bad {
            let e = Recipe::parse(text).unwrap_err().to_string();
            assert!(e.contains(want), "{text}: {e}");
        }
    }

    /// hgl-ai#2441: a recipe without `[release]` reads as before and declares no release
    /// gate, so a reader of this schema keeps every recipe already active.
    #[test]
    fn a_recipe_without_a_release_table_declares_no_release_gate() {
        let plain = "repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\n\
                     [[step]]\nname = \"b\"\non = [\"nightly\"]\nrun = \"x\"\n";
        let r = Recipe::parse(plain).unwrap();
        assert_eq!(r.release, None);
        // Nothing of it is written back: the recipe round-trips without the table.
        let text = toml::to_string(&r).unwrap();
        assert!(!text.contains("release"), "{text}");
        assert_eq!(Recipe::parse(&text).unwrap(), r);
        // The shipped recipes are such recipes and still parse.
        for text in [
            include_str!("../tests/fixtures/recipes/hgl-ai.toml"),
            include_str!("../tests/fixtures/recipes/hgl-compiler.toml"),
        ] {
            assert_eq!(Recipe::parse(text).unwrap().release, None);
        }
    }

    /// hgl-ai#2441: a release declaration names real nightly steps and plain paths.
    #[test]
    fn a_release_declaration_names_nightly_steps_and_plain_paths() {
        let steps = "[[step]]\nname = \"full\"\non = [\"nightly\"]\nrun = \"x\"\n\
                     [[step]]\nname = \"quick\"\non = [\"pull-request\"]\nrun = \"x\"\n";
        let ok = Recipe::parse(&format!(
            "repo = \"x\"\n[release]\npaths = [\"docs/releases\"]\nsteps = [\"full\"]\n{steps}"
        ))
        .unwrap();
        let release = ok.release.as_ref().unwrap();
        assert!(release.covers("docs/releases/1.md") && release.covers("docs/releases"));
        assert!(!release.covers("docs/releases-old.md") && !release.covers("docs"));
        assert_eq!(release.globs(), ["docs/releases", "docs/releases/**"]);
        assert_eq!(release.steps_on(&ok, Platform::Linux), ["full"]);
        let step = |n: &str, st| crate::build::StepSummary::new(n, st);
        use crate::build::StepStatus;
        assert!(release.held(&ok, Platform::Linux, &[step("full", StepStatus::Pass)]));
        assert!(!release.held(&ok, Platform::Linux, &[step("full", StepStatus::Skipped)]));
        assert!(!release.held(&ok, Platform::Linux, &[step("quick", StepStatus::Pass)]));
        for (decl, why) in [
            ("paths = []\nsteps = [\"full\"]", "paths"),
            ("paths = [\"docs/**\"]\nsteps = [\"full\"]", "paths"),
            ("paths = [\"../up\"]\nsteps = [\"full\"]", "paths"),
            ("paths = [\"docs\"]\nsteps = []", "steps"),
            (
                "paths = [\"docs\"]\nsteps = [\"gone\"]",
                "not in the recipe",
            ),
            ("paths = [\"docs\"]\nsteps = [\"quick\"]", "nightly"),
        ] {
            let err = Recipe::parse(&format!("repo = \"x\"\n[release]\n{decl}\n{steps}"))
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("release") && err.contains(why),
                "{decl}: {err}"
            );
        }
    }

    /// hgl-ai#2441: every platform the recipe has steps for has a release step to hold, so
    /// that a passing build there can show the scope, whatever triggers its own steps run on.
    #[test]
    fn a_release_declaration_covers_every_platform_the_recipe_has_steps_for() {
        let head = "repo = \"x\"\n[release]\npaths = [\"docs\"]\nsteps = [\"full\"]\n";
        let linux_full = "[[step]]\nname = \"full\"\nplatforms = [\"linux\"]\nrun = \"x\"\n";
        let mac_check = "[[step]]\nname = \"mac-check\"\nplatforms = [\"macos\"]\nrun = \"x\"\n";
        let err = Recipe::parse(&format!("{head}{linux_full}{mac_check}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("release") && err.contains("macos"), "{err}");
        // Steps of a pull request trigger only are no exception: a cut runs the nightly there.
        let pr_only = format!("{mac_check}on = [\"pull-request\"]\n");
        let err = Recipe::parse(&format!("{head}{linux_full}{pr_only}"))
            .unwrap_err()
            .to_string();
        assert!(err.contains("release") && err.contains("macos"), "{err}");
        // Naming a macOS step of the nightly gives that build its release step.
        let both = head.replace("[\"full\"]", "[\"full\", \"mac-check\"]");
        let r = Recipe::parse(&format!("{both}{linux_full}{mac_check}")).unwrap();
        let release = r.release.as_ref().unwrap();
        assert_eq!(release.steps_on(&r, Platform::Macos), ["mac-check"]);
    }

    /// hgl-ai#1750: generated files name a step of the recipe and exact files.
    #[test]
    fn generated_files_name_a_step_and_exact_paths() {
        let step = "[[step]]\nname = \"check\"\nrun = \"x\"\n";
        let ok = format!(
            "repo = \"x\"\n{step}[[generated]]\nstep = \"check\"\npaths = [\"a/map.json\"]\n"
        );
        let r = Recipe::parse(&ok).unwrap();
        assert_eq!(r.generated[0].step, "check");
        assert_eq!(r.generated[0].paths, ["a/map.json"]);
        assert_eq!(Recipe::parse(&toml::to_string(&r).unwrap()).unwrap(), r);
        assert!(
            Recipe::parse(&format!("repo = \"x\"\n{step}"))
                .unwrap()
                .generated
                .is_empty()
        );

        for (decl, want) in [
            ("step = \"nope\"\npaths = [\"a\"]", "names no step"),
            ("step = \"check\"\npaths = []", "nonempty"),
            ("step = \"check\"\npaths = [\"a/**\"]", "exact"),
            ("step = \"check\"\npaths = [\"../a\"]", "exact"),
            ("step = \"check\"\npaths = [\"a/\"]", "exact"),
            ("step = \"check\"\npaths = [\"a\", \"a\"]", "twice"),
        ] {
            let text = format!("repo = \"x\"\n{step}[[generated]]\n{decl}\n");
            let e = Recipe::parse(&text).unwrap_err().to_string();
            assert!(e.contains(want), "{decl}: {e}");
        }
        let twice = format!(
            "repo = \"x\"\n{step}[[generated]]\nstep = \"check\"\npaths = [\"a\"]\n\
             [[generated]]\nstep = \"check\"\npaths = [\"a\"]\n"
        );
        assert!(
            Recipe::parse(&twice)
                .unwrap_err()
                .to_string()
                .contains("twice")
        );
    }

    const SUM: &str = "56e05531ee8994124eeb498d0e6a5e1c3b9d4fccbecdf555fe266631368fb55f";

    fn with_source(name: &str, url: &str, sha256: &str, need: &str) -> String {
        format!(
            "repo = \"x\"\n[[source]]\nname = \"{name}\"\nurl = \"{url}\"\nsha256 = \"{sha256}\"\n\
             [[step]]\nname = \"a\"\nrun = \"x\"\nneeds = [\"source:{need}\"]\n"
        )
    }

    /// hgl-ai#636: a `[[source]]` is pinned by digest, fetched over https: only, and
    /// named by the steps that need it.
    #[test]
    fn sources() {
        let url = "https://archive.example/date-3.0.4.tar.gz";
        let r = Recipe::parse(&with_source("date", url, SUM, "date")).unwrap();
        assert_eq!(r.sources[0].url, url);
        assert_eq!(r.steps[0].needs(), [Need::Source("date".into())]);
        assert_eq!(Need::Source("date".into()).to_string(), "source:date");
        assert_eq!(source_var("catch-2_x"), "HGL_AI_SOURCE_CATCH_2_X");
        // Round trip: stored recipes keep their sources.
        let again: Recipe = toml::from_str(&toml::to_string(&r).unwrap()).unwrap();
        assert_eq!(again, r);
        let bad = [
            (with_source("date", "http://x/a.tgz", SUM, "date"), "url"),
            (with_source("date", "https://", SUM, "date"), "url"),
            (with_source("date", "https:///a.tgz", SUM, "date"), "url"),
            (with_source("date", "https://x/a b.tgz", SUM, "date"), "url"),
            (
                with_source("date", "file:///etc/passwd", SUM, "date"),
                "url",
            ),
            (
                with_source("date", url, &SUM.to_uppercase(), "date"),
                "sha256",
            ),
            (with_source("date", url, &SUM[1..], "date"), "sha256"),
            (with_source("Date", url, SUM, "Date"), "name"),
            (with_source("-date", url, SUM, "-date"), "name"),
            (with_source("date", url, SUM, "time"), "not declared"),
            (
                format!(
                    "repo = \"x\"\n[[source]]\nname = \"a-b\"\nurl = \"{url}\"\nsha256 = \"{SUM}\"\n\
                     [[source]]\nname = \"a_b\"\nurl = \"{url}\"\nsha256 = \"{SUM}\"\n\
                     [[step]]\nname = \"a\"\nrun = \"x\"\n"
                ),
                "twice",
            ),
        ];
        for (text, want) in bad {
            let e = Recipe::parse(&text).unwrap_err().to_string();
            assert!(e.contains(want), "{text}: {e}");
        }
    }

    #[test]
    fn inert_is_optional_validated_and_round_trips() {
        let text = "repo = 'demo'\n[[step]]\nname = 'a'\nrun = 'x'\npaths = ['src/**']\n";
        let plain = Recipe::parse(text).unwrap();
        assert_eq!(plain.inert, None);
        assert_eq!(plain.named_patterns(), None);
        assert!(!toml::to_string(&plain).unwrap().contains("inert"));
        for (inert, count) in [("[]", 1), ("['CHANGELOG.md', 'notes/**']", 3)] {
            let r =
                Recipe::parse(&format!("repo = 'demo'\ninert = {inert}\n{}", &text[14..])).unwrap();
            assert_eq!(r.named_patterns().unwrap().len(), count, "{inert}");
            assert_eq!(Recipe::parse(&toml::to_string(&r).unwrap()).unwrap(), r);
        }
        for bad in [
            "['']",
            "['../x']",
            "['a/./b']",
            "['a\\\\b']",
            "['a:b']",
            "['x**']",
            "['/x']",
        ] {
            let t = format!("repo = 'demo'\ninert = {bad}\n{}", &text[14..]);
            let e = Recipe::parse(&t).unwrap_err().to_string();
            assert!(e.contains("inert"), "{bad}: {e}");
        }
        assert_eq!(
            unnamed_pathspecs(&["a/**".into(), "b".into()]),
            [":(top)", ":(exclude,top,glob)a/**", ":(exclude,top,glob)b"]
        );
    }

    #[test]
    fn memory_cap_must_fit_the_byte_counter() {
        let text = "repo = 'demo'\n[[step]]\nname = 'one'\nrun = 'true'\n";
        let max = u64::MAX >> 30;
        assert!(Recipe::parse(&format!("{text}memcap_gb = {max}")).is_ok());
        assert!(Recipe::parse(&format!("{text}memcap_gb = {}", max + 1)).is_err());
    }

    #[test]
    fn step_parallelism_is_opt_in_and_estimates_must_fund_a_job() {
        let parse = |fields: &str| {
            Recipe::parse(&format!(
                "repo='demo'\n[[step]]\nname='one'\nrun='true'\n{fields}"
            ))
        };
        let legacy = parse("").unwrap();
        assert!(!legacy.steps[0].parallel_safe);
        assert!(!toml::to_string(&legacy).unwrap().contains("parallel_safe"));
        assert!(parse("memory_per_job_mib=0").is_err());
        assert!(parse("job_budget_mib=1").is_err());
        assert!(parse("memory_per_job_mib=1\njob_budget_mib=1025\nmemcap_gb=1").is_err());
        assert!(parse("memory_per_job_mib=2\njob_budget_mib=1").is_err());
        for (fields, ok) in [
            ("jobs=12", true),
            ("jobs=2\nmemory_per_job_mib=512\nmemcap_gb=1", true),
            ("jobs=3\nmemory_per_job_mib=512\nmemcap_gb=1", false),
            ("jobs=4294967296", false),
            ("jobs=0", false),
            ("jobs=4\nmemory_per_job_mib=512\njob_budget_mib=1024", false),
            ("jobs=2\nmin_jobs=2\nmemory_per_job_mib=512", false),
            ("min_jobs=2", false),
            ("min_jobs=0\nmemory_per_job_mib=512", false),
            (
                "min_jobs=4\nmemory_per_job_mib=512\njob_budget_mib=2048",
                true,
            ),
            (
                "min_jobs=5\nmemory_per_job_mib=512\njob_budget_mib=2048",
                false,
            ),
            // Without a job budget the step limit bounds it.
            ("min_jobs=2\nmemory_per_job_mib=512\nmemcap_gb=1", true),
            ("min_jobs=3\nmemory_per_job_mib=512\nmemcap_gb=1", false),
            // Both fit the budget; the second does not fit 32 bits (`step.v1`).
            (
                "min_jobs=4294967295\nmemory_per_job_mib=1\nmemcap_gb=4194304",
                true,
            ),
            (
                "min_jobs=4294967296\nmemory_per_job_mib=1\nmemcap_gb=4194304",
                false,
            ),
        ] {
            assert_eq!(parse(fields).is_ok(), ok, "{fields}");
        }
        let opted = parse("parallel_safe=true\nmemory_per_job_mib=2\njob_budget_mib=2\nmin_jobs=1")
            .unwrap();
        assert_eq!(
            Recipe::parse(&toml::to_string(&opted).unwrap()).unwrap(),
            opted
        );
    }

    #[test]
    fn cargo_group_round_trips_as_an_optional_portable_name() {
        let text = "repo = 'demo'\n[[step]]\nname = 'test'\nrun = 'test'\n";
        let legacy = Recipe::parse(text).unwrap();
        assert!(!toml::to_string(&legacy).unwrap().contains("cargo_group"));
        let parse = |name: &str| Recipe::parse(&format!("{text}cargo_group = '{name}'"));
        let grouped = parse("integration-2").unwrap();
        assert_eq!(
            grouped.steps[0].cargo_group.as_deref(),
            Some("integration-2")
        );
        assert_eq!(
            Recipe::parse(&toml::to_string(&grouped).unwrap()).unwrap(),
            grouped
        );
        for name in [
            "",
            "..",
            "../cargo",
            r"a\b",
            "pkg.",
            "A",
            "nul",
            "com1",
            "lpt9",
            &"a".repeat(41),
        ] {
            assert!(parse(name).unwrap_err().to_string().contains("cargo_group"));
        }
    }

    #[test]
    fn rejects_invalid_path_filters() {
        for paths in [
            r#"[]"#,
            r#"[""]"#,
            r#"["/src/**"]"#,
            r#"["../src/**"]"#,
            r#"["src/**name.rs"]"#,
            r#"["src/[a-z].rs"]"#,
            r#"[" :(exclude)test"]"#,
        ] {
            let text =
                format!("repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\npaths = {paths}\n");
            assert!(
                Recipe::parse(&text)
                    .unwrap_err()
                    .to_string()
                    .contains("paths")
            );
        }
    }

    #[test]
    fn parses_and_validates_step_on_triggers() {
        let r = Recipe::parse(
            r#"
repo = "x"
[[step]]
name = "pkg"
run = "true"
on = ["main", "release"]
"#,
        )
        .unwrap();
        assert_eq!(
            r.steps[0].on.as_deref(),
            Some(&[StepTrigger::Main, StepTrigger::Release][..])
        );
        let roundtrip: Recipe = toml::from_str(&toml::to_string(&r).unwrap()).unwrap();
        assert_eq!(roundtrip, r);

        let empty = Recipe::parse("repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\non = []\n")
            .unwrap_err()
            .to_string();
        assert!(empty.contains("on must be nonempty"), "{empty}");

        let bogus =
            Recipe::parse("repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\non = [\"pr\"]\n")
                .unwrap_err()
                .to_string();
        assert!(bogus.contains("unknown variant"), "{bogus}");
    }
}
