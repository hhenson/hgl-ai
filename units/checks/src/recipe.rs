//! A unit's `recipe.toml` and `tests.toml`: the form of each, so that each unit has a build
//! recipe and a test recipe of the right form (`checks units`, rules `recipe` and `tests`).
//!
//! Copied from v2's `crates/build-client/src/recipe.rs` at the commit named in README.md:
//! `Recipe`, `Step`, `Run`, `Need`, `Source`, `GitDependency`, `Generated`, `RecipeError`
//! and `Recipe::validate`, with the same checks. Changed: `Platform`, `check_repo`,
//! `check_head` and `parse_duration` are copied here (this unit links no crate of v2);
//! the fields that `contracts/builder/file.builder.recipe.v1` and `step.v1` add are
//! `unit`, `left_out`, and a step's `arch`, `target` and `package`; `release` (hgl-ai#2441)
//! is v2's, with its checks, and `Step::applies` is carried (private) for them;
//! a step takes an exact `jobs` count or the older `min_jobs` spelling with an estimate.
//! Both readers accept the `train` step trigger from `step.v2`.
//! Both readers accept the optional `compile` role from `step.v1`.
//! Both readers accept `resource:NAME` and `resource:NAME/MODE` needs from `step.v3`
//! and `file.tester.tests.v3`.
//! `tests.toml` is read as `file.tester.tests.v2`: the same, with `unit` and none of
//! `inert`, `source`, `git`, `generated`, `release` and `left_out`. Not carried: what
//! plans or runs a build (`plan`, `time_limit`, `budget`, `memcap_bytes`,
//! `job_bytes`, `named_patterns`, `unnamed_files_args`, `hgraph_repo`'s use by the
//! builder): checks never builds a unit.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use regex::Regex;
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Eq)]
pub enum RecipeError {
    Parse(String),
    Invalid(String),
}

impl fmt::Display for RecipeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(m) | Self::Invalid(m) => write!(f, "recipe: {m}"),
        }
    }
}

impl std::error::Error for RecipeError {}

/// v2's `Platform` (`hgl_ai_proto::build`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Linux,
    Macos,
    Windows,
}

impl FromStr for Platform {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        match s {
            "linux" => Ok(Self::Linux),
            "macos" => Ok(Self::Macos),
            "windows" => Ok(Self::Windows),
            _ => Err(()),
        }
    }
}

/// Added by `step.v1`: the processors a step runs on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Arch {
    #[serde(rename = "x86_64")]
    X86_64,
    #[serde(rename = "aarch64")]
    Aarch64,
}

/// v2's `check_repo` (`hgl_ai_proto::build`).
fn check_repo(repo: &str) -> bool {
    !repo.is_empty()
        && repo.len() <= 100
        && !repo.starts_with('.')
        && repo
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

/// v2's `check_head` (`hgl_ai_proto`): a full commit id.
fn check_head(h: &str) -> bool {
    h.len() == 40
        && h.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// v2's `parse_duration` (`hgl_ai_config`), in seconds: a number with no unit or with
/// `s`, `m`, `h` or `d`.
fn parse_duration(s: &str) -> Option<u64> {
    let s = s.trim();
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let n: u64 = num.parse().ok()?;
    let mult = match unit {
        "" | "s" => 1,
        "m" => 60,
        "h" => 3600,
        "d" => 86400,
        _ => return None,
    };
    n.checked_mul(mult)
}

pub const DEFAULT_MEMCAP_GB: u64 = 32;

pub(crate) const INTEGRATION_LINT: &str =
    "cargo clippy --test 'integration*' --all-features --locked -- -D warnings";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct IntegrationPack {
    targets: Vec<String>,
    #[serde(default)]
    prepare: bool,
    #[serde(default)]
    needs: Vec<String>,
}

impl IntegrationPack {
    fn steps(self) -> Result<toml::Value, RecipeError> {
        let mut seen = BTreeSet::new();
        let mut tests = String::new();
        for name in &self.targets {
            if !integration_target(name) || !seen.insert(name) {
                return Err(RecipeError::Invalid(format!(
                    "bad or repeated integration target {name:?}"
                )));
            }
            tests.push_str(" --test ");
            tests.push_str(name);
        }
        if tests.is_empty() {
            return Err(RecipeError::Invalid("no integration targets".into()));
        }
        let prepare = if self.prepare { "sh pack.sh && " } else { "" };
        let mut needs = vec!["step:clippy".to_owned()];
        needs.extend(self.needs);
        let pack = format!(
            "{prepare}cargo test --locked --features integration --no-run --message-format=json{tests}"
        );
        let run = format!("cargo test --locked --features integration --no-fail-fast{tests}");
        let steps = toml::toml! {
            [[step]]
            name = "clippy"
            run = (INTEGRATION_LINT)
            needs = ["tool:cargo"]
            time = "30m"
            [[step]]
            name = "pack"
            parser = "cargo"
            run = (pack)
            needs = (needs)
            time = "30m"
            [[step]]
            name = "integration"
            run = (run)
            needs = ["step:pack"]
            time = "60m"
        };
        Ok(steps["step"].clone())
    }
}

pub(crate) fn integration_target(name: &str) -> bool {
    (name == "integration" || name.starts_with("integration_") || name.starts_with("integration-"))
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Recipe {
    pub repo: String,
    /// Added (`file.builder.recipe.v1`): the unit, which its directory names too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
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
    /// Pinned archives the dependency fetch stages for steps that need them.
    #[serde(default, rename = "source", skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<Source>,
    /// Pinned fleet repositories the builder stages through its checkout transport.
    #[serde(default, rename = "git", skip_serializing_if = "Vec::is_empty")]
    pub git_dependencies: Vec<GitDependency>,
    /// Files the repository generates, each set with the step that checks them.
    #[serde(default, rename = "generated", skip_serializing_if = "Vec::is_empty")]
    pub generated: Vec<Generated>,
    /// What v2 added for hgl-ai#2441: a change to one of its paths is a release cut, gated
    /// on the nightly's steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<Release>,
    /// Added (`file.builder.recipe.v1`): each platform, release target or package left
    /// out, with who decided, when and why.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_out: Vec<LeftOut>,
}

/// v2's `Release` (hgl-ai#2441): what makes a pull request a release cut, and the steps
/// its passing builds must hold. Only the form is checked here; the builder plans it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Release {
    /// Repository-relative files or directories, no patterns.
    pub paths: Vec<String>,
    /// Steps that must have passed, each for the platforms it applies to.
    pub steps: Vec<String>,
}

/// One entry of `left_out` (`file.builder.recipe.v1`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LeftOut {
    pub what: LeftWhat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<Platform>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<Arch>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    pub by: String,
    pub on: String,
    pub why: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LeftWhat {
    Platform,
    Target,
    Package,
}

fn target_ok(t: &str) -> bool {
    (1..=80).contains(&t.len())
        && t.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
}

fn package_ok(p: &str) -> bool {
    name_ok(p) && !p.contains('\0')
}

fn unit_ok(n: &str) -> bool {
    n.len() <= 32
        && n.starts_with(|c: char| c.is_ascii_lowercase())
        && n.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn date_ok(d: &str) -> bool {
    let b = d.as_bytes();
    b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        })
}

impl LeftOut {
    fn validate(&self) -> Result<(), RecipeError> {
        let at = |m: &str| RecipeError::Invalid(format!("left_out: {m}"));
        let need = |has: bool, field: &str| {
            if has {
                Ok(())
            } else {
                Err(at(&format!("{:?} needs {field}", self.what)))
            }
        };
        match self.what {
            LeftWhat::Platform => {
                need(self.platform.is_some(), "platform")?;
                need(self.arch.is_some(), "arch")?;
            }
            LeftWhat::Target => {
                need(self.platform.is_some(), "platform")?;
                need(self.arch.is_some(), "arch")?;
                need(self.target.is_some(), "target")?;
            }
            LeftWhat::Package => need(self.package.is_some(), "package")?,
        }
        if self.target.as_deref().is_some_and(|t| !target_ok(t)) {
            return Err(at("target: use [A-Za-z0-9_.-], at most 80"));
        }
        if self.package.as_deref().is_some_and(|p| !package_ok(p)) {
            return Err(at("package: use [a-z0-9_.-], at most 40"));
        }
        if self.by.is_empty() || self.by.len() > 200 {
            return Err(at("by: 1 to 200 characters"));
        }
        if !date_ok(&self.on) {
            return Err(at("on: a date, YYYY-MM-DD"));
        }
        if self.why.is_empty() || self.why.len() > 2048 {
            return Err(at("why: 1 to 2048 characters"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
pub struct Generated {
    pub step: String,
    /// Exact repository-relative file paths, no patterns.
    pub paths: Vec<String>,
}

/// A pinned commit exposed to steps as a local bare repository at `HGL_AI_GIT_<NAME>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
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
#[serde(deny_unknown_fields)]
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
    WorkflowDispatch,
    Nightly,
    Train,
}

/// Optional ccache archive and namespace. Direct drivers invoke CXX themselves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CxxCache {
    pub source: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub direct: bool,
}

/// The compile-ahead role declared by a recipe step.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CompileKind {
    Check,
    Build,
    Suites,
}

impl<'de> Deserialize<'de> for CompileKind {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let role = String::deserialize(deserializer)?;
        match role.as_str() {
            "check" => Ok(Self::Check),
            "build" => Ok(Self::Build),
            "suites" => Ok(Self::Suites),
            _ => Err(serde::de::Error::unknown_variant(
                &role,
                &["check", "build", "suites"],
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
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
    /// Added (`step.v1`): the processors it runs on; all where absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arch: Option<Vec<Arch>>,
    /// Added (`step.v1`): the compiler target the step builds, where a release target.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Added (`step.v1`): a pack step of the release unit, the package it makes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    /// Repository-relative glob patterns for pull request builds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paths: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memcap_gb: Option<u64>,
    /// Opt in to sharing this checkout with other opted-in steps.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub parallel_safe: bool,
    /// Expected memory per processor reserved for this step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_per_job_mib: Option<u32>,
    /// Optional working budget for inner jobs, leaving room for other processes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_budget_mib: Option<u32>,
    /// Exact number of processors to reserve until the step ends.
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
    /// The step may use named Unix sockets below its `TMPDIR` (Linux,
    /// `hgl-ai cap --sockets`). Without it a step has none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub sockets: bool,
    /// The step may open a pseudo-terminal (Linux, `hgl-ai cap --terminal`).
    /// Without it a step there has none.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub terminal: bool,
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
    /// `resource:NAME` or `resource:NAME/MODE`: a repository-built resource, optionally
    /// restricted to one mode.
    Resource(String, Option<String>),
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
            return parse_resource_need(s, name);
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
                "need {s:?}: use sdk:, tool:, step:, source:, git: or resource:"
            ))),
        }
    }
}

fn parse_resource_need(s: &str, body: &str) -> Result<Need, RecipeError> {
    let (name, mode) = match body.split_once('/') {
        Some((name, mode)) => (name, Some(mode)),
        None => (body, None),
    };
    let valid_name = name_ok(name) && !name.contains(['.', '-']);
    if !valid_name || mode.is_some_and(|m| !name_ok(m)) {
        return Err(RecipeError::Invalid(format!("need {s:?}")));
    }
    Ok(Need::Resource(name.into(), mode.map(str::to_owned)))
}

impl std::fmt::Display for Need {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Need::Sdk(n) => write!(f, "sdk:{n}"),
            Need::Tool(n) => write!(f, "tool:{n}"),
            Need::Step(n) => write!(f, "step:{n}"),
            Need::Source(n) => write!(f, "source:{n}"),
            Need::Git(n) => write!(f, "git:{n}"),
            Need::Resource(n, None) => write!(f, "resource:{n}"),
            Need::Resource(n, Some(m)) => write!(f, "resource:{n}/{m}"),
        }
    }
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
    /// The command on `p`, if the step has one there (v2's `run_for`).
    fn run_for(&self, p: Platform) -> Option<&str> {
        let name = match p {
            Platform::Linux => "linux",
            Platform::Macos => "macos",
            Platform::Windows => "windows",
        };
        match &self.run {
            Run::One(run) => Some(run),
            Run::PerPlatform(m) => m.get(name).or_else(|| m.get("default")),
        }
        .map(String::as_str)
    }

    /// Runs on `p`: listed (or no list) and a command for it (v2's `applies`).
    fn applies(&self, p: Platform) -> bool {
        self.platforms.as_ref().is_none_or(|ps| ps.contains(&p)) && self.run_for(p).is_some()
    }

    /// The command that a builder of `p` and `arch` runs, if the step runs there.
    pub fn run_on(&self, p: Platform, arch: Arch) -> Option<&str> {
        let here = self.applies(p) && self.arch.as_ref().is_none_or(|a| a.contains(&arch));
        here.then(|| self.run_for(p)).flatten()
    }

    pub fn needs(&self) -> Vec<Need> {
        self.needs
            .iter()
            .map(|n| Need::parse(n).expect("validated"))
            .collect()
    }
}

impl Recipe {
    /// Fleet repository whose release tags supply the SDK.
    pub fn hgraph_repo(&self) -> Option<&str> {
        self.env.get("HGL_HGRAPH_REPO").map(String::as_str)
    }

    /// A `tests.toml`, read as `file.tester.tests.v2`: a recipe with a `unit`, and none of
    /// the fields that name what a checkout and a build read (`inert`, `source`, `git`,
    /// `generated`), what gates a release (`release`) or `left_out`: the tester compiles
    /// nothing and cuts no release.
    pub fn parse_tests(text: &str) -> Result<Recipe, RecipeError> {
        let r = Self::parse(text)?;
        let refused = [
            ("inert", r.inert.is_some()),
            ("source", !r.sources.is_empty()),
            ("git", !r.git_dependencies.is_empty()),
            ("generated", !r.generated.is_empty()),
            ("release", r.release.is_some()),
            ("left_out", !r.left_out.is_empty()),
        ];
        if let Some((field, _)) = refused.iter().find(|(_, set)| *set) {
            return Err(RecipeError::Invalid(format!(
                "{field} is not a field of a tests recipe"
            )));
        }
        Ok(r)
    }

    /// Both the checkout runner and the unit judge use the same expansion.
    /// The landing rehearsal has explicit steps instead of Cargo test targets.
    pub fn parse_integration(text: &str) -> Result<Recipe, RecipeError> {
        let parse = |e: toml::de::Error| RecipeError::Parse(e.to_string());
        let mut table = toml::from_str::<toml::Table>(text).map_err(parse)?;
        if let Some(pack) = table.remove("pack") {
            let pack: IntegrationPack = pack.try_into().map_err(parse)?;
            if table.insert("step".into(), pack.steps()?).is_some() {
                return Err(RecipeError::Invalid("choose pack or explicit steps".into()));
            }
        }
        let recipe: Self = table.try_into().map_err(parse)?;
        recipe.validate()?;
        if !recipe.env.is_empty()
            || recipe.steps.iter().any(|step| {
                matches!(step.name.as_str(), "pack" | "integration")
                    && (!step.env.is_empty()
                        || step.cwd != "."
                        || step.target.is_some()
                        || step.package.is_some())
            })
        {
            return Err(RecipeError::Invalid(
                "integration pack and run must use the unit directory and inherited environment"
                    .into(),
            ));
        }
        Ok(recipe)
    }

    pub fn parse(text: &str) -> Result<Recipe, RecipeError> {
        let r: Recipe = toml::from_str(text).map_err(|e| RecipeError::Parse(e.to_string()))?;
        r.validate()?;
        Ok(r)
    }

    /// v2's checks of `[release]`: plain paths, nightly steps of the recipe, and a release
    /// step on every platform the recipe has steps for.
    fn validate_release(&self, release: &Release) -> Result<(), RecipeError> {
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
        for (p, name) in [
            (Platform::Linux, "linux"),
            (Platform::Macos, "macos"),
            (Platform::Windows, "windows"),
        ] {
            let held = release
                .steps
                .iter()
                .any(|n| self.steps.iter().any(|s| s.name == *n && s.applies(p)));
            if self.steps.iter().any(|s| s.applies(p)) && !held {
                return Err(at(&format!(
                    "no release step runs on {name}, where the recipe has steps"
                )));
            }
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), RecipeError> {
        let bad = |m: String| Err(RecipeError::Invalid(m));
        if self.repo.is_empty()
            || !self
                .repo
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
            || self.repo.starts_with('.')
        {
            return bad(format!("repo {:?}", self.repo));
        }
        if self.unit.as_deref().is_some_and(|u| !unit_ok(u)) {
            return bad(format!("unit {:?}", self.unit.as_deref().unwrap_or("")));
        }
        for left in &self.left_out {
            left.validate()?;
        }
        if self.steps.is_empty() {
            return bad("no steps".into());
        }
        if self.hgraph_repo().is_some_and(|repo| !check_repo(repo)) {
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
            if !check_repo(&dep.repo) || !check_head(&dep.rev) {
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
            self.validate_release(release)?;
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
            match &s.run {
                Run::One(r) if r.trim().is_empty() => return Err(at("empty run")),
                Run::One(_) => {}
                Run::PerPlatform(m) => {
                    if m.is_empty() {
                        return Err(at("empty run table"));
                    }
                    for (k, v) in m {
                        if k != "default" && k.parse::<Platform>().is_err() {
                            return Err(at(&format!(
                                "run.{k}: use a platform (linux, macos, windows) or default"
                            )));
                        }
                        if v.trim().is_empty() {
                            return Err(at(&format!("empty run.{k}")));
                        }
                    }
                }
            }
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
            // An empty list names no system, so the step would never run.
            if s.platforms.as_ref().is_some_and(Vec::is_empty) {
                return Err(at("platforms must be nonempty"));
            }
            if s.arch.as_ref().is_some_and(Vec::is_empty) {
                return Err(at("arch must be nonempty"));
            }
            if s.target.as_deref().is_some_and(|t| !target_ok(t)) {
                return Err(at("target: use [A-Za-z0-9_.-], at most 80"));
            }
            if s.package.as_deref().is_some_and(|p| !package_ok(p)) {
                return Err(at("package: use [a-z0-9_.-], at most 40"));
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
            if s.job_budget_mib.is_some_and(|mib| {
                (u64::from(mib) << 20) > s.memcap_gb.unwrap_or(DEFAULT_MEMCAP_GB) << 30
            }) {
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
                && parse_duration(t).is_none_or(|d| d == 0)
            {
                return Err(at(&format!("time {t:?}: use 90s, 40m, 2h")));
            }
            let mut resources = BTreeMap::new();
            for n in &s.needs {
                match Need::parse(n)? {
                    Need::Step(dep) if !seen.contains(&dep) => {
                        return Err(at(&format!("needs step {dep}, which is not before it")));
                    }
                    Need::Source(src) if !self.sources.iter().any(|x| x.name == src) => {
                        return Err(at(&format!("needs source {src}, which is not declared")));
                    }
                    Need::Git(git) if !self.git_dependencies.iter().any(|x| x.name == git) => {
                        return Err(at(&format!(
                            "needs git dependency {git}, which is not declared"
                        )));
                    }
                    Need::Resource(name, mode) => {
                        if let Some(prev) = resources.insert(name.clone(), mode.clone())
                            && prev != mode
                        {
                            return Err(at(&format!("conflicting modes for resource:{name}")));
                        }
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
}

#[cfg(test)]
mod tests {
    use super::*;

    const COMPILE_RECIPE: &str = "repo = 'demo'\n[[step]]\nname = 'build'\nrun = 'make'\n";

    #[test]
    fn parse_optional_compile_role() {
        let recipe = Recipe::parse(COMPILE_RECIPE).unwrap();
        assert_eq!(recipe.steps[0].compile, None);

        for (role, kind) in [
            ("check", CompileKind::Check),
            ("build", CompileKind::Build),
            ("suites", CompileKind::Suites),
        ] {
            let recipe = Recipe::parse(&format!("{COMPILE_RECIPE}compile = '{role}'")).unwrap();
            assert_eq!(recipe.steps[0].compile, Some(kind));
        }
    }

    #[test]
    fn refuse_invalid_compile_roles_and_unknown_step_fields() {
        for field in [
            "compile = ''",
            "compile = 'unknown'",
            "compile = ['check']",
            "compile = { check = {} }",
            "unknown = 'check'",
        ] {
            assert!(
                matches!(
                    Recipe::parse(&format!("{COMPILE_RECIPE}{field}")),
                    Err(RecipeError::Parse(_))
                ),
                "{field}"
            );
        }
    }

    #[test]
    fn integration_recipe_expands_the_same_targets_for_pack_and_run() {
        let text = r#"
            repo = "hgl-ai"
            unit = "install"
            [pack]
            targets = ["integration", "integration_packed"]
            prepare = true
            needs = ["tool:jq", "tool:tar"]
        "#;
        let plan = Recipe::parse_integration(text).unwrap();
        let [lint, pack, run] = plan.steps.as_slice() else {
            panic!("expected three steps")
        };
        assert_eq!(lint.run, Run::One(INTEGRATION_LINT.into()));
        assert_eq!(pack.needs, ["step:clippy", "tool:jq", "tool:tar"]);
        assert_eq!(run.needs, ["step:pack"]);
        for step in [pack, run] {
            let Run::One(cmd) = &step.run else { panic!() };
            assert!(cmd.ends_with("--test integration --test integration_packed"));
            assert_eq!(cmd.starts_with("sh pack.sh && "), step.name == "pack");
            assert_eq!(cmd.contains("--no-run"), step.name == "pack");
        }
        for bad in [
            "ordinary",
            "integration;false",
            "integration",
            "integration_$(tool)",
        ] {
            assert!(Recipe::parse_integration(&text.replace("integration_packed", bad)).is_err());
        }
    }

    #[test]
    fn integration_recipe_cannot_override_the_gate_runner_or_directory() {
        let env = "env = { CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER = 'true' }";
        for name in ["pack", "integration"] {
            let text = format!("repo='demo'\n[[step]]\nname='{name}'\nrun='cargo test'\n");
            assert!(Recipe::parse_integration(&text).is_ok());
            for invalid in [
                format!("{env}\n{text}"),
                format!("{text}{env}"),
                format!("{text}cwd='other'"),
                format!("{text}package='other'"),
                format!("{text}target='other'"),
            ] {
                assert!(Recipe::parse_integration(&invalid).is_err(), "{invalid}");
            }
        }
    }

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
    fn parse_a_recipe() {
        let r = Recipe::parse(R).unwrap();
        assert_eq!(r.steps[0].parser, ParserKind::Gcc);
        assert_eq!(r.steps[1].parser, ParserKind::Lines);
        assert_eq!(
            r.steps[1].platforms,
            Some(vec![Platform::Linux, Platform::Windows])
        );
        assert_eq!(r.steps[1].memcap_gb, Some(32));
        assert_eq!(r.steps[1].time.as_deref(), Some("40m"));
        assert!(!r.steps[1].sockets);
        let asks = "repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\nsockets = true\n";
        assert!(Recipe::parse(asks).unwrap().steps[0].sockets);
        assert!(!r.steps[1].terminal);
        let asks = asks.replace("sockets", "terminal");
        let asks = Recipe::parse(&asks).unwrap();
        assert!(asks.steps[0].terminal && !asks.steps[0].sockets);
        assert_eq!(
            r.steps[1].needs(),
            [
                Need::Step("build".into()),
                Need::Sdk("hgraph".into()),
                Need::Tool("cmake".into())
            ]
        );
        assert_eq!(parse_duration("40m"), Some(2400));
    }

    /// hgl-ai#2441: `[release]` reads as v2 reads it, its mistakes are refused, and any
    /// other unknown table still is.
    #[test]
    fn a_release_declaration_is_read_and_checked_as_v2_does() {
        let base = "repo = \"x\"\n[release]\npaths = [\"docs/releases\"]\nsteps = [\"full\"]\n\
                    [[step]]\nname = \"quick\"\nrun = \"x\"\non = [\"pull-request\"]\n\
                    [[step]]\nname = \"full\"\nrun = \"x\"\non = [\"nightly\", \"release\"]\n";
        let r = Recipe::parse(base).unwrap();
        assert_eq!(r.release.as_ref().unwrap().paths, ["docs/releases"]);
        let text = toml::to_string(&r).unwrap();
        assert_eq!(Recipe::parse(&text).unwrap(), r);
        // Where `full` runs on linux alone, a macOS step has no release step beside it.
        let mac = format!(
            "{}platforms = [\"linux\"]\n[[step]]\nname = \"mac\"\nrun = \"x\"\nplatforms = [\"macos\"]\n",
            base
        );
        let bad = [
            (base.replace("docs/releases", "docs/*"), "paths"),
            (base.replace("steps = [\"full\"]", "steps = []"), "nonempty"),
            (
                base.replace("steps = [\"full\"]", "steps = [\"gone\"]"),
                "not in the recipe",
            ),
            (
                base.replace("steps = [\"full\"]", "steps = [\"quick\"]"),
                "nightly",
            ),
            (mac, "no release step runs on macos"),
            (base.replace("[release]", "[nonsense]"), "unknown field"),
        ];
        for (text, why) in bad {
            // `parse` itself refuses each: it reads, then validates.
            let err = Recipe::parse(&text).unwrap_err().to_string();
            assert!(err.contains(why), "{why}: {err}");
        }
        // A tests recipe is no release cut, whatever else it says.
        let err = Recipe::parse_tests(base).unwrap_err().to_string();
        assert!(
            err.contains("release is not a field of a tests recipe"),
            "{err}"
        );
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
            (
                format!(
                    "repo = \"x\"\n[[source]]\nname = \"a\"\nurl = \"{url}\"\nsha256 = \"{SUM}\"\nstrip = 1\n\
                     [[step]]\nname = \"a\"\nrun = \"x\"\n"
                ),
                "unknown field",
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
        assert!(!toml::to_string(&plain).unwrap().contains("inert"));
        for (inert, count) in [("[]", 0), ("['CHANGELOG.md', 'notes/**']", 2)] {
            let r =
                Recipe::parse(&format!("repo = 'demo'\ninert = {inert}\n{}", &text[14..])).unwrap();
            assert_eq!(r.inert.as_ref().map(Vec::len), Some(count), "{inert}");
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

        for list in ["on", "platforms", "arch"] {
            let empty = Recipe::parse(&format!(
                "repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\n{list} = []\n"
            ))
            .unwrap_err()
            .to_string();
            assert!(
                empty.contains(&format!("{list} must be nonempty")),
                "{empty}"
            );
        }

        let bogus =
            Recipe::parse("repo = \"x\"\n[[step]]\nname = \"a\"\nrun = \"x\"\non = [\"pr\"]\n")
                .unwrap_err()
                .to_string();
        assert!(bogus.contains("unknown variant"), "{bogus}");
    }

    #[test]
    fn parses_train_trigger_in_build_and_test_recipes() {
        // TOML versions of the builder and tester contracts' step-for-the-train examples.
        let build = r#"
repo = "hgl-compiler"
unit = "repository"
[[step]]
name = "compile"
run = "sh ci/build.sh"
[[step]]
name = "compile-sanitize"
run = "sh ci/build.sh --sanitize"
needs = ["step:compile"]
on = ["train"]
"#;
        let tests = r#"
repo = "hgl-compiler"
unit = "repository"
[[step]]
name = "sdk-plain"
run = "tests/sdk"
[[step]]
name = "sdk-sanitize"
run = "tests/sdk --sanitize"
platforms = ["linux"]
on = ["train", "nightly"]
paths = ["src/**"]
memcap_gb = 15
time = "60m"
"#;
        type Reader = fn(&str) -> Result<Recipe, RecipeError>;
        let readers: [(Reader, &str, &[StepTrigger]); 2] = [
            (Recipe::parse, build, &[StepTrigger::Train]),
            (
                Recipe::parse_tests,
                tests,
                &[StepTrigger::Train, StepTrigger::Nightly],
            ),
        ];
        for (parse, text, triggers) in readers {
            let recipe = parse(text).unwrap();
            assert_eq!(recipe.steps[0].on, None);
            assert_eq!(recipe.steps[1].on.as_deref(), Some(triggers));
            assert_eq!(parse(&toml::to_string(&recipe).unwrap()).unwrap(), recipe);

            let train_only = text.replace("\"train\", \"nightly\"", "\"train\"");
            let train = parse(&train_only).unwrap();
            assert_eq!(
                train.steps[1].on.as_deref(),
                Some(&[StepTrigger::Train][..])
            );
            let pr = parse(&train_only.replace("\"train\"", "\"pull-request\"")).unwrap();
            assert_eq!(
                pr.steps[1].on.as_deref(),
                Some(&[StepTrigger::PullRequest][..])
            );
            let error = parse(&train_only.replace("\"train\"", "\"trian\"")).unwrap_err();
            assert!(error.to_string().contains("unknown variant"), "{error}");
        }
    }

    fn left_out(fields: &str) -> Result<Recipe, RecipeError> {
        Recipe::parse(&format!(
            "repo = 'x'\nunit = 'tree'\n[[step]]\nname = 'a'\nrun = 'x'\narch = ['x86_64']\n\
             [[left_out]]\nby = 'owner'\non = '2026-12-18'\nwhy = 'none yet'\n{fields}"
        ))
    }

    #[test]
    fn what_a_unit_adds_to_a_recipe_is_read_and_checked() {
        let r = left_out("what = 'platform'\nplatform = 'linux'\narch = 'aarch64'\n").unwrap();
        assert_eq!(r.unit.as_deref(), Some("tree"));
        assert_eq!(r.left_out[0].what, LeftWhat::Platform);
        assert_eq!(r.steps[0].arch, Some(vec![Arch::X86_64]));
        assert_eq!(Recipe::parse(&toml::to_string(&r).unwrap()).unwrap(), r);
        for (fields, want) in [
            ("what = 'platform'\nplatform = 'linux'\n", "needs arch"),
            (
                "what = 'target'\nplatform = 'linux'\narch = 'x86_64'\n",
                "needs target",
            ),
            ("what = 'package'\n", "needs package"),
            ("what = 'package'\npackage = 'Zip'\n", "package"),
            ("what = 'other'\n", "unknown variant"),
        ] {
            let e = left_out(fields).unwrap_err().to_string();
            assert!(e.contains(want), "{fields}: {e}");
        }
        let step = "[[step]]\nname = 'a'\nrun = 'x'\n";
        for (head, want) in [
            ("repo = 'x'\nunit = 'Tree'\n", "unit"),
            ("repo = 'x'\n", ""),
        ] {
            let r = Recipe::parse(&format!("{head}{step}"));
            assert_eq!(r.is_err(), !want.is_empty(), "{head}");
        }
        for bad in [
            "arch = []",
            "arch = ['arm']",
            "target = 'a b'",
            "package = 'A'",
        ] {
            let t = format!("repo = 'x'\n[[step]]\nname = 'a'\nrun = 'x'\n{bad}\n");
            assert!(Recipe::parse(&t).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_tests_recipe_names_nothing_a_build_reads() {
        let step = "[[step]]\nname = 'a'\nrun = 'tests/unit'\n";
        assert!(Recipe::parse_tests(&format!("repo = 'x'\nunit = 'tree'\n{step}")).is_ok());
        let jobs = format!("repo = 'x'\n{step}memory_per_job_mib = 512\nmin_jobs = 8\n");
        let kept = Recipe::parse_tests(&jobs).unwrap();
        assert_eq!(kept.steps[0].min_jobs, Some(8));
        let fixed = format!("repo = 'x'\n{step}jobs = 12\n");
        assert_eq!(Recipe::parse_tests(&fixed).unwrap().steps[0].jobs, Some(12));
        for extra in [
            "inert = []\n",
            "[[left_out]]\nwhat = 'package'\npackage = 'z'\nby = 'o'\non = '2026-12-18'\nwhy = 'w'\n",
        ] {
            let head = if extra.starts_with('[') { "" } else { extra };
            let tail = if extra.starts_with('[') { extra } else { "" };
            let e = Recipe::parse_tests(&format!("repo = 'x'\n{head}{step}{tail}"))
                .unwrap_err()
                .to_string();
            assert!(e.contains("not a field of a tests recipe"), "{extra}: {e}");
        }
    }

    #[test]
    fn resource_needs_accept_both_forms_and_refuse_malformed_modes() {
        for (raw, expected) in [
            ("resource:compiler", Need::Resource("compiler".into(), None)),
            (
                "resource:compiler/plain",
                Need::Resource("compiler".into(), Some("plain".into())),
            ),
            (
                "resource:tool_1/opt-2.3",
                Need::Resource("tool_1".into(), Some("opt-2.3".into())),
            ),
        ] {
            let need = Need::parse(raw).unwrap();
            assert_eq!(need, expected);
            assert_eq!(need.to_string(), raw);
        }
        let long = format!("resource:{}", "a".repeat(41));
        let long_mode = format!("resource:a/{}", "b".repeat(41));
        for invalid in [
            "resource:",
            "resource:compiler/",
            "resource:/plain",
            "resource:Compiler",
            "resource:a-b",
            "resource:a.b",
            "resource:compiler/Plain",
            "resource:compiler/a/b",
            "resource:compiler/-bad",
            "resource:compiler/.bad",
            long.as_str(),
            long_mode.as_str(),
        ] {
            assert!(Need::parse(invalid).is_err(), "{invalid}");
        }
        let ok = "repo = 'demo'\n[[step]]\nname = 'a'\nrun = 'x'\n\
                  needs = ['resource:compiler', 'resource:sdk/plain']\n";
        assert!(Recipe::parse(ok).is_ok());
        assert!(Recipe::parse_tests(ok).is_ok());
        for conflict in [
            "['resource:compiler/plain', 'resource:compiler/debug']",
            "['resource:compiler', 'resource:compiler/plain']",
        ] {
            let text =
                format!("repo = 'demo'\n[[step]]\nname = 'a'\nrun = 'x'\nneeds = {conflict}\n");
            assert!(Recipe::parse(&text).is_err(), "{conflict}");
            assert!(Recipe::parse_tests(&text).is_err(), "{conflict}");
        }
    }
}
