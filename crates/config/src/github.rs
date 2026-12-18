//! Settings of the GitHub services and gates (`crates/gh`), under `[github]`.
//! Every key has a default, so a configuration file names only what it changes.
//! The defaults reproduce the rules of the HGL workspace the services were written for.

use std::collections::BTreeMap;

use hgl_ai_proto::Seat;
use serde::{Deserialize, Serialize};

/// Legacy release settings remain readable for deployment audits. ROLE-26
/// always holds the seat until the task ends.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FreeWhen {
    Ready,
    Clean,
    #[default]
    Closed,
}

fn free_when<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<FreeWhen, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Setting {
        When(FreeWhen),
        Legacy(bool),
    }
    Ok(match Setting::deserialize(deserializer)? {
        Setting::When(value) => value,
        Setting::Legacy(true) => FreeWhen::Closed,
        Setting::Legacy(false) => FreeWhen::Ready,
    })
}

/// Seats considered by the read-only implementation assignment picker and the
/// coordinator's idle-seat alert.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ImplementorPool {
    pub seats: Vec<Seat>,
    /// Seats excluded from implementation dispatch: the picker never recommends them,
    /// and the coordinator raises no idle-seat alert for them.
    pub exclude: Vec<Seat>,
    /// A seat is free below this many active tasks. Zero disables recommendations.
    pub max_active: usize,
    /// Read count_in_review for one transition release. Write only free_when.
    #[serde(alias = "count_in_review", deserialize_with = "free_when")]
    pub free_when: FreeWhen,
    pub prefer_balanced: bool,
    /// Additional model slugs treated as balanced or frontier by the picker.
    pub balanced_models: Vec<String>,
    pub frontier_models: Vec<String>,
}

impl Default for ImplementorPool {
    fn default() -> Self {
        Self {
            seats: Vec::new(),
            exclude: Vec::new(),
            max_active: 1,
            free_when: FreeWhen::Closed,
            prefer_balanced: false,
            balanced_models: Vec::new(),
            frontier_models: Vec::new(),
        }
    }
}

impl ImplementorPool {
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The reviewer pool for one repository: `[github.review_pools.<repo>]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReviewPool {
    /// Fallback when the routed tier has no configured list.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seats: Vec<Seat>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier1: Option<Vec<Seat>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier2: Option<Vec<Seat>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier3: Option<Vec<Seat>>,
    /// The controller handles all review routing for this repository.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub manual: bool,
    /// Minutes a review set waits from its first Ready before it is sent (hgl-ai#1769).
    /// 0 sends each Ready at once.
    #[serde(
        default = "default_review_window_minutes",
        skip_serializing_if = "is_default_review_window_minutes"
    )]
    pub review_window_minutes: u32,
    /// Members that make a review set full: it is sent then, before its window ends.
    #[serde(
        default = "default_review_set_max",
        skip_serializing_if = "is_default_review_set_max"
    )]
    pub review_set_max: u32,
}

/// Most members a review set may hold, whatever `review_set_max` says.
pub const REVIEW_SET_LIMIT: u32 = 16;

fn default_review_window_minutes() -> u32 {
    10
}

fn is_default_review_window_minutes(value: &u32) -> bool {
    *value == default_review_window_minutes()
}

fn default_review_set_max() -> u32 {
    5
}

fn is_default_review_set_max(value: &u32) -> bool {
    *value == default_review_set_max()
}

impl Default for ReviewPool {
    fn default() -> Self {
        ReviewPool {
            seats: Vec::new(),
            tier1: None,
            tier2: None,
            tier3: None,
            manual: false,
            review_window_minutes: default_review_window_minutes(),
            review_set_max: default_review_set_max(),
        }
    }
}

impl ReviewPool {
    pub fn has_tiers(&self) -> bool {
        self.tier1.is_some() || self.tier2.is_some() || self.tier3.is_some()
    }

    pub fn seats_for(&self, tier: u8) -> &[Seat] {
        match tier {
            1 => self.tier1.as_deref(),
            2 => self.tier2.as_deref(),
            3 => self.tier3.as_deref(),
            _ => return &[],
        }
        .unwrap_or(&self.seats)
    }

    pub fn all_seats(&self) -> impl Iterator<Item = &Seat> {
        self.seats.iter().chain(
            [&self.tier1, &self.tier2, &self.tier3]
                .into_iter()
                .flatten()
                .flatten(),
        )
    }

    pub fn hand_routed(repo: &str, spec_repos: &[String]) -> bool {
        matches!(repo, "hgl_spec" | "hgl_core") || spec_repos.iter().any(|spec| spec == repo)
    }

    pub fn automatic(&self, repo: &str, spec_repos: &[String]) -> bool {
        !Self::hand_routed(repo, spec_repos) && !self.manual && self.all_seats().next().is_some()
    }
}

/// How hosted GitHub checks affect the landing gate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HostedChecks {
    #[default]
    Required,
    Advisory,
}

impl HostedChecks {
    fn is_required(&self) -> bool {
        *self == Self::Required
    }
}

/// Gate settings of one repository: `[github.gate.<repo>]`. A repository not listed has
/// the defaults ([`RepoGate::default`]): a review receipt is required.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoGate {
    /// Require the review receipts in docs/roles.md ROLE-11 (PROTO-19). Default `true`.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub review_receipt: bool,
    /// Public reviewer keys for hubs without authenticated sender intake.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub reviewer_keys: BTreeMap<String, String>,
    /// Reserved for GPT waivers. Enabling requires the batch review implementation.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gpt_review_waiver: bool,
    /// ROLE-11 trial (hgl-ai#1794 E). Require a fresh review on overlap when disabled.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub carry_same_patch: bool,
    /// Hold ready pull requests for a landing batch. Clean heads land singly by default.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub batch_landing: bool,
    /// Require architect sign-off and no open owner question. Defaults to `false`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub owner_bar: bool,
    /// Path prefixes that make a pull request need the architect's sign-off under
    /// `owner_bar` (owner ruling 2026-12-11, hgl-ai#1751): one that changes a file under a
    /// prefix, by its old or its new name, against its merge base with `main`. Empty: every
    /// pull request needs it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub signoff_paths: Vec<String>,
    /// Labels that mark an open owner question for this repository.
    #[serde(
        default = "default_owner_question_labels",
        skip_serializing_if = "is_default_owner_question_labels"
    )]
    pub owner_question_labels: Vec<String>,
    /// Path prefixes added to `github.global_paths` for this repository.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub global_paths: Vec<String>,
    /// Path prefixes that require tier 3. Omission uses the repository's built-in list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier3_paths: Option<Vec<String>>,
    /// Exact paths cleared from hgl-ai's tier 3 rule for new files in sensitive crates.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tier3_new_exceptions: Vec<String>,
    /// Skip local verdicts when every changed path matches one of these regexes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verdicts_skip_paths: Vec<String>,
    /// Names of the local build verdicts a merge needs for the head on the present `main`
    /// under the current recipe, each a platform (`mac` for macOS): state keys
    /// `verdict.<repo>.<pr>.<name>.<pair>`, value `<head> <main> pass|fail ...`
    /// (docs/build.md BUILD-15).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verdicts: Vec<String>,
    /// The coordinator asks for the `verdicts` builds when a Ready arrives, beside the
    /// review (docs/build.md BUILD-15, hgl-ai#1741). Default `true`; `false` leaves them to
    /// the landing and to `build gate`.
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub at_ready: bool,
    /// Project the clean receipt queue and ask for its gate builds (BUILD-15).
    #[serde(default = "yes", skip_serializing_if = "is_yes")]
    pub ahead: bool,
    /// Advisory checks are reported once all configured local build verdicts pass.
    #[serde(default, skip_serializing_if = "HostedChecks::is_required")]
    pub hosted: HostedChecks,
    /// The checks a merge needs (docs/roles.md ROLE-20): check-run names or commit-status
    /// contexts, each present at the head and passed. Every other check present must pass
    /// as well; with none listed and none present, a mergeable pull request merges.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub checks: Vec<String>,
    /// Regular expressions over changed paths. A pull request that changes only such paths
    /// does not wait for the `relax_optional` checks once every `relax_required` check passed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relax_paths: Vec<String>,
    /// Check names that must have succeeded for the relaxation.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relax_required: Vec<String>,
    /// Regular expressions over check names that may still run but must not have failed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub relax_optional: Vec<String>,
    /// The coordinator lands this repository's pull requests itself once every gate passes,
    /// in Ready order (docs/work.md WORK-6). Default `false`: the controller lands them.
    /// Repositories in `github.spec_repos` require `owner_bar = true` to opt in.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub coordinator_lands: bool,
    /// Let the lander service handle Land asks for this repository.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lander_serves: bool,
    /// Labels that prevent the coordinator from landing a pull request.
    #[serde(
        default = "default_auto_land_block_labels",
        skip_serializing_if = "is_default_auto_land_block_labels"
    )]
    pub auto_land_block_labels: Vec<String>,
    /// Enable the landing train for this repository; the coordinator integration is separate.
    /// Repositories in `github.spec_repos` require `owner_bar = true` to opt in.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub train: bool,
    /// How many minutes the front waits for a merge-only Ready before yielding.
    #[serde(
        default = "default_train_wait_minutes",
        skip_serializing_if = "is_default_train_wait_minutes"
    )]
    pub train_wait_minutes: u32,
    /// A pull request whose diff at its head has this many changed lines or fewer
    /// (additions plus deletions, every file) is small: it goes to review at Ready and
    /// joins no review set (hgl-ai#1784). 0: none is small.
    #[serde(
        default = "default_small_lines",
        skip_serializing_if = "is_default_small_lines"
    )]
    pub small_lines: u64,
}

fn default_small_lines() -> u64 {
    40
}

fn is_default_small_lines(value: &u64) -> bool {
    *value == default_small_lines()
}

/// Whether a diff of `additions` and `deletions` lines is small under `limit` (hgl-ai#1784):
/// the one place that decides it. A `limit` of 0 makes nothing small.
pub fn is_small(additions: u64, deletions: u64, limit: u64) -> bool {
    limit > 0 && additions.saturating_add(deletions) <= limit
}

fn default_train_wait_minutes() -> u32 {
    20
}

fn is_default_train_wait_minutes(value: &u32) -> bool {
    *value == default_train_wait_minutes()
}

fn yes() -> bool {
    true
}

fn is_yes(v: &bool) -> bool {
    *v
}

fn default_owner_question_labels() -> Vec<String> {
    vec!["needs-owner".into()]
}

fn is_default_owner_question_labels(labels: &[String]) -> bool {
    labels == ["needs-owner"]
}

fn default_auto_land_block_labels() -> Vec<String> {
    ["risk-high", "hold", "needs-native-check"]
        .map(String::from)
        .to_vec()
}

fn is_default_auto_land_block_labels(labels: &[String]) -> bool {
    labels == default_auto_land_block_labels()
}

impl Default for RepoGate {
    fn default() -> Self {
        RepoGate {
            review_receipt: true,
            reviewer_keys: BTreeMap::new(),
            gpt_review_waiver: false,
            carry_same_patch: true,
            owner_bar: false,
            batch_landing: false,
            signoff_paths: Vec::new(),
            owner_question_labels: default_owner_question_labels(),
            global_paths: Vec::new(),
            tier3_paths: None,
            tier3_new_exceptions: Vec::new(),
            verdicts_skip_paths: Vec::new(),
            verdicts: Vec::new(),
            at_ready: true,
            ahead: true,
            hosted: HostedChecks::Required,
            checks: Vec::new(),
            relax_paths: Vec::new(),
            relax_required: Vec::new(),
            relax_optional: Vec::new(),
            coordinator_lands: false,
            lander_serves: false,
            auto_land_block_labels: default_auto_land_block_labels(),
            train: false,
            train_wait_minutes: default_train_wait_minutes(),
            small_lines: default_small_lines(),
        }
    }
}

/// One submodule pin of the wrapper repository: `[[github.pins]]`. Give `repo` (follow that
/// repository's `main`) or `from` and `submodule` (the commit that submodule path holds in the
/// commit another pin is raised to).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Pin {
    /// Submodule path in the wrapper.
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The `path` of another pin that has a `repo`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from: Option<String>,
    /// Submodule path inside `from`'s repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submodule: Option<String>,
}

/// `[github.release]`: what `gh release watch` waits for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseWatch {
    pub repo: String,
    /// Workflow run event to watch.
    pub event: String,
    /// Workflow names that must each have a run on the commit before it counts as finished.
    pub workflows: Vec<String>,
    /// Workflow names whose jobs are listed.
    pub list_jobs: Vec<String>,
    pub timeout: String,
}

impl Default for ReleaseWatch {
    fn default() -> Self {
        ReleaseWatch {
            repo: "hgl-compiler".into(),
            event: "push".into(),
            workflows: vec!["CI".into(), "Release bundles".into()],
            list_jobs: vec!["Release bundles".into()],
            timeout: "110m".into(),
        }
    }
}

/// `[github.tap]`: Homebrew publication and formula verification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tap {
    pub repo: String,
    /// Formula that gets the bottle stanza (`Formula/<formula>.rb`).
    pub formula: String,
    pub bottle_tag: String,
    /// The formula text the stanza is placed after; it must occur exactly once.
    pub anchor: String,
    /// The login that opens a release workflow's tap pull request: the bot login of the App
    /// installed on the tap alone (FORGE-12), such as `<app-slug>[bot]`. Unset, the tap's
    /// owner, as with the former owner token.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr_author: Option<String>,
    /// Fleet App installation token restricted to this tap (reads and PR branch updates).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_token_file: Option<String>,
    /// Release App installation token restricted to this tap (conditional main push).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub push_token_file: Option<String>,
}

impl Tap {
    /// The login a release workflow's tap pull request must be opened by.
    pub fn pr_author_or<'a>(&'a self, owner: &'a str) -> &'a str {
        self.pr_author.as_deref().unwrap_or(owner)
    }
}

impl Default for Tap {
    fn default() -> Self {
        Tap {
            repo: "homebrew-hgraph".into(),
            formula: "hgl".into(),
            bottle_tag: "arm64_tahoe".into(),
            anchor: "  license \"MIT\"\n\n".into(),
            pr_author: None,
            api_token_file: None,
            push_token_file: None,
        }
    }
}

macro_rules! default_fns {
    ($($name:ident, $is:ident: $t:ty = $e:expr;)+) => {
        $(
            pub fn $name() -> $t { $e }
            pub fn $is(v: &$t) -> bool { *v == $name() }
        )+
    };
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

pub fn default_tier3_paths(repo: &str) -> Vec<String> {
    if repo != "hgl-ai" {
        return Vec::new();
    }
    strings(&[
        "crates/gh/src/gate.rs",
        "crates/gh/src/land.rs",
        "crates/gh/src/merge.rs",
        "crates/gh/src/lock.rs",
        "crates/gh/src/verdict.rs",
        "crates/gh/src/coord.rs",
        "crates/gh/src/state.rs",
        "crates/gh/src/store.rs",
        "crates/gh/src/pins.rs",
        "crates/release/src/release.rs",
        "crates/release/src/tap.rs",
        "crates/console/src/auth.rs",
        "crates/console/src/jwt.rs",
        "crates/console/src/api.rs",
        "crates/owner/",
        "crates/install/src/token.rs",
        "crates/install/src/users.rs",
        "crates/install/src/users/",
        "crates/install/src/nats.rs",
        "crates/install/src/hub.rs",
        "crates/bus/src/cred.rs",
        "crates/bridge/src/lock.rs",
        "crates/bridge/src/holder.rs",
        "crates/bridge/src/cleanup.rs",
        "crates/roles/src/cleanup.rs",
        "crates/config/src/github.rs",
        "crates/proto/",
        ".github/CODEOWNERS",
        ".github/workflows/release.yml",
        "packaging/",
    ])
}

/// Recorded pre-move origins of relocated repository paths (docs/design.md §13, CRATE-6).
///
/// A fleet's configured `tier3_paths` replaces the built-in list and may still name a
/// path's origin from before a move or split; the classifier matches `tier3_paths`
/// against every recorded origin as well.
pub fn recorded_path_origins(path: &str) -> Vec<&'static str> {
    let mut origins = Vec::new();
    let mut pending = vec![path];
    while let Some(current) = pending.pop() {
        for (dest, origin) in include_str!("tier3-origins.tsv")
            .lines()
            .filter(|line| !line.starts_with('#'))
            .filter_map(|line| line.split_once('\t'))
        {
            if dest == current && origin != path && !origins.contains(&origin) {
                origins.push(origin);
                pending.push(origin);
            }
        }
    }
    origins
}

/// A path in a sensitive hgl-ai crate stays tier 3 until it is explicitly cleared.
///
/// `crates/forge/` and `crates/release/` take files from `crates/gh` (docs/design.md §13,
/// CRATE-6) and are listed before any move, so a build that classifies without the move's
/// baseline reads every moved path as tier 3.
pub fn unlisted_sensitive_path(path: &str) -> bool {
    const SENSITIVE_CRATES: &[&str] = &[
        "crates/gh/",
        "crates/forge/",
        "crates/release/",
        "crates/console/",
        "crates/owner/",
        "crates/install/",
        "crates/bus/",
        "crates/bridge/",
        "crates/roles/",
        "crates/seats/",
        "crates/watchers/",
        "crates/proto/",
        "crates/config/",
    ];
    SENSITIVE_CRATES
        .iter()
        .any(|prefix| path.starts_with(prefix))
        && !include_str!("tier3-baseline.txt")
            .lines()
            .any(|known| known == path)
}

default_fns! {
    review_bot, is_review_bot: String = "chatgpt-codex-connector".into();
    controller, is_controller: String = "controller".into();
    coord_seat, is_coord_seat: String = "coord".into();
    coord_interval, is_coord_interval: String = "5m".into();
    hold_below, is_hold_below: u64 = 100;
    global_paths, is_global_paths: Vec<String> = strings(&[".github/", "Cargo.toml", "Cargo.lock"]);
    hygiene_files, is_hygiene_files: Vec<String> = strings(&[
        r"(^|/)__pycache__/", r"\.pyc$", r"(^|/)target/", r"\.keep/", r"\.orig$", r"\.rej$", r"(^|/)\.venv", r"\.log$",
    ]);
    // Written so that the patterns do not match their own text.
    hygiene_lines, is_hygiene_lines: Vec<String> = strings(&["/home/[a-z]", "/tmp/claude[-]", "/Users/[A-Za-z]"]);
    gates, is_gates: BTreeMap<String, RepoGate> = default_gates();
    pins, is_pins: Vec<Pin> = Vec::new();
    pin_title, is_pin_title: String = "Pin the compiler at {sha8}".into();
    pin_branch, is_pin_branch: String = "pins-compiler-{sha8}".into();
    release, is_release: ReleaseWatch = ReleaseWatch::default();
    tap, is_tap: Tap = Tap::default();
}

fn default_gates() -> BTreeMap<String, RepoGate> {
    let compiler = RepoGate {
        review_receipt: true,
        global_paths: strings(&["spec/hgl_spec", "spec/hgl_core"]),
        verdicts: strings(&["linux", "mac", "windows"]),
        // The `relax_optional` tests are left out, or the relaxation could never apply;
        // they are judged whenever they run.
        checks: strings(&[
            "lint",
            "test (ubuntu-latest)",
            "cpp (plain, runtime and core)",
            "cpp (plain, sdk)",
            "cpp (sanitize, runtime and core)",
            "cpp (sanitize, sdk)",
        ]),
        relax_paths: strings(&[
            r"^runtime/cpp/",
            r"^crates/hgl_cpp/",
            r"^crates/hgl_cli/src/cpp",
            r"^crates/hgl_cli/tests/cpp",
            r"^docs/",
            r"^scripts/provision-hgraph-sdk\.sh$",
        ]),
        relax_required: strings(&[
            "lint",
            "test (ubuntu-latest)",
            "cpp (plain, runtime and core)",
            "cpp (plain, sdk)",
            "cpp (sanitize, runtime and core)",
            "cpp (sanitize, sdk)",
        ]),
        relax_optional: strings(&[r"^test \((macos|windows)-latest\)$"]),
        ..RepoGate::default()
    };
    let docs_and_workflows = strings(&[r"^docs/", r"\.md$", r"^\.github/workflows/"]);
    let checks = |c: &[&str]| RepoGate {
        checks: strings(c),
        ..RepoGate::default()
    };
    BTreeMap::from([
        ("hgl-compiler".to_string(), compiler),
        (
            "hgl-ai".to_string(),
            RepoGate {
                checks: strings(&["lint", "test (ubuntu-latest)"]),
                verdicts_skip_paths: docs_and_workflows.clone(),
                relax_paths: docs_and_workflows,
                relax_required: strings(&["lint", "test (ubuntu-latest)", "web"]),
                verdicts: strings(&["macos"]),
                hosted: HostedChecks::Advisory,
                train: true,
                ..RepoGate::default()
            },
        ),
        (
            "hgl-project".to_string(),
            checks(&["docs/readthedocs.org:hgl-project"]),
        ),
        ("hgl_spec".to_string(), RepoGate::default()),
        ("hgl_core".to_string(), RepoGate::default()),
        ("hgl_std".to_string(), RepoGate::default()),
        // Judge the hosted runs on the head while hgraph's builders are being provisioned.
        ("hgraph".to_string(), RepoGate::default()),
        ("hgl-runtime".to_string(), RepoGate::default()),
    ])
}

/// Require the owner bar before enabling coordinator or train landing for a spec repo.
pub fn validate_gates(
    gates: &BTreeMap<String, RepoGate>,
    spec_repos: &[String],
) -> Result<(), String> {
    if let Some((repo, _)) = gates.iter().find(|(_, gate)| gate.train_wait_minutes == 0) {
        return Err(format!(
            "github.gate.{repo}.train_wait_minutes must be positive"
        ));
    }
    for (repo, gate) in gates {
        if gate.lander_serves && (gate.train || gate.coordinator_lands) {
            return Err(format!(
                "github.gate.{repo}: lander_serves conflicts with train and coordinator_lands"
            ));
        }
        // hgl-ai#2062 part 2 must account for every waived landing before opt-in.
        let mut public_keys = std::collections::BTreeSet::new();
        for (seat, key) in &gate.reviewer_keys {
            if Seat::new(seat).is_err()
                || !public_keys.insert(key)
                || !nkeys::KeyPair::from_public_key(key)
                    .is_ok_and(|k| k.key_pair_type() == nkeys::KeyPairType::User)
            {
                return Err(format!(
                    "github.gate.{repo}.reviewer_keys requires a distinct public user NKey per reviewer"
                ));
            }
        }
        if gate.gpt_review_waiver {
            return Err(format!(
                "github.gate.{repo}.gpt_review_waiver requires batch review support, unavailable in this binary"
            ));
        }
        if !gate.signoff_paths.is_empty() && !gate.owner_bar {
            return Err(format!(
                "github.gate.{repo}.signoff_paths needs owner_bar = true"
            ));
        }
        if gate.signoff_paths.iter().any(|p| p.trim().is_empty()) {
            return Err(format!(
                "github.gate.{repo}.signoff_paths: a prefix is empty; it would match every file"
            ));
        }
    }
    match gates.iter().find(|(repo, gate)| {
        (gate.coordinator_lands || gate.train || gate.lander_serves)
            && !gate.owner_bar
            && spec_repos
                .iter()
                .any(|spec| spec.eq_ignore_ascii_case(repo))
    }) {
        Some((repo, _)) => Err(format!(
            "github.gate.{repo}: coordinator_lands, train and lander_serves require owner_bar = true for specification repositories"
        )),
        None => Ok(()),
    }
}

/// Check the GitHub service settings that the schema alone cannot.
pub fn validate_pins(pins: &[Pin]) -> Result<(), String> {
    for p in pins {
        match (&p.repo, &p.from, &p.submodule) {
            (Some(_), None, None) => {}
            (None, Some(f), Some(_)) => {
                let src = pins.iter().find(|q| &q.path == f);
                if !src.is_some_and(|q| q.repo.is_some()) {
                    return Err(format!(
                        "pin {}: `from = {f:?}` must name a pin that has a `repo`",
                        p.path
                    ));
                }
            }
            _ => {
                return Err(format!(
                    "pin {}: give `repo`, or `from` and `submodule`",
                    p.path
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn reviewer_keys_bind_unique_public_users_to_seats() {
        let mut gates =
            std::collections::BTreeMap::from([("alpha".to_string(), super::RepoGate::default())]);
        let key = nkeys::KeyPair::new_user().public_key();
        gates
            .get_mut("alpha")
            .unwrap()
            .reviewer_keys
            .insert("r1".into(), key.clone());
        assert!(super::validate_gates(&gates, &[]).is_ok());
        for invalid in [
            key,
            "bad".to_string(),
            nkeys::KeyPair::new_account().public_key(),
        ] {
            gates
                .get_mut("alpha")
                .unwrap()
                .reviewer_keys
                .insert("r2".into(), invalid);
            assert!(super::validate_gates(&gates, &[]).is_err());
        }
    }

    use super::*;

    /// hgl-ai#1741: the gate's builds start at Ready unless a repository says otherwise,
    /// and the default is not written back out.
    #[test]
    fn gate_builds_start_at_ready_unless_turned_off() {
        let on: RepoGate = toml::from_str("verdicts = [\"linux\"]").unwrap();
        assert!(on.ahead && RepoGate::default().ahead);
        assert!(!toml::to_string(&on).unwrap().contains("ahead"));
        let disabled: RepoGate = toml::from_str("ahead = false").unwrap();
        assert!(!disabled.ahead && disabled.at_ready);
        assert!(on.at_ready && RepoGate::default().at_ready);
        assert!(!toml::to_string(&on).unwrap().contains("at_ready"));
        let off: RepoGate = toml::from_str("at_ready = false").unwrap();
        assert!(!off.at_ready);
        assert!(toml::to_string(&off).unwrap().contains("at_ready = false"));
    }

    #[test]
    fn host_disk_keeps_both_bridge_path_origins_and_the_sensitive_fallback() {
        let path = "crates/watchers/src/host_disk.rs";
        assert!(unlisted_sensitive_path(path));
        let origins = recorded_path_origins(path);
        assert!(origins.contains(&"crates/bridge/src/service.rs"));
        assert!(origins.contains(&"crates/bridge/src/disk_alert.rs"));
    }

    #[test]
    fn the_crates_split_from_gh_are_sensitive_before_any_move() {
        for path in [
            "crates/forge/src/lib.rs",
            "crates/forge/src/github.rs",
            "crates/release/src/bump.rs",
            "crates/gh/src/forge/github.rs",
        ] {
            assert!(unlisted_sensitive_path(path), "{path}");
        }
        assert!(!unlisted_sensitive_path("crates/forger/src/lib.rs"));
        assert!(!unlisted_sensitive_path("crates/gh/Cargo.toml"));
    }

    #[test]
    fn train_wait_minutes_defaults_and_must_be_positive() {
        let mut gate: RepoGate = toml::from_str("train = true").unwrap();
        assert_eq!(gate.train_wait_minutes, 20);
        gate = toml::from_str("train_wait_minutes = 5").unwrap();
        assert_eq!(gate.train_wait_minutes, 5);
        let mut gates = BTreeMap::from([("alpha".into(), gate)]);
        assert!(validate_gates(&gates, &[]).is_ok());
        gates.get_mut("alpha").unwrap().train_wait_minutes = 0;
        assert!(validate_gates(&gates, &[]).is_err());
    }

    #[test]
    fn implementor_pool_load_settings_default_and_round_trip() {
        let old: ImplementorPool = toml::from_str(r#"seats = ["w1"]"#).unwrap();
        assert_eq!(old.max_active, 1);
        assert_eq!(old.free_when, FreeWhen::Closed);
        let ready: ImplementorPool = toml::from_str("count_in_review = false").unwrap();
        assert_eq!(ready.free_when, FreeWhen::Ready);
        assert!(
            toml::to_string(&ready)
                .unwrap()
                .contains("free_when = \"ready\"")
        );
        assert!(
            toml::from_str::<ImplementorPool>("count_in_review = false\nfree_when = \"closed\"")
                .is_err()
        );
        let explicit: ImplementorPool =
            toml::from_str("max_active = 3\ncount_in_review = true").unwrap();
        assert_eq!(explicit.max_active, 3);
        assert_eq!(explicit.free_when, FreeWhen::Closed);
        assert_eq!(
            toml::from_str::<ImplementorPool>(&toml::to_string(&explicit).unwrap()).unwrap(),
            explicit
        );
    }

    #[test]
    fn reviewer_pool_tier_overrides_round_trip_and_fall_back_only_when_omitted() {
        for config in [
            r#"seats = ["r1"]"#,
            r#"tier2 = ["r2"]"#,
            r#"seats = ["r1"]
tier2 = ["r2"]
tier3 = []"#,
        ] {
            let pool: ReviewPool = toml::from_str(config).unwrap();
            assert!(pool.automatic("alpha", &[]));
            assert!(!pool.automatic("hgl_spec", &[]));
            assert_eq!(pool.seats_for(1), pool.seats);
            if pool.has_tiers() {
                assert_eq!(pool.seats_for(2), [Seat::new("r2").unwrap()]);
                assert!(pool.seats_for(3).is_empty());
            } else {
                assert_eq!(pool.seats_for(3), pool.seats);
            }
            assert_eq!(
                toml::from_str::<ReviewPool>(&toml::to_string(&pool).unwrap()).unwrap(),
                pool
            );
        }
    }

    #[test]
    fn review_set_settings_default_round_trip_and_zero_sends_at_once() {
        let pool: ReviewPool = toml::from_str(r#"seats = ["r1"]"#).unwrap();
        assert_eq!(pool.review_window_minutes, 10);
        assert_eq!(pool.review_set_max, 5);
        assert_eq!(
            pool,
            ReviewPool {
                seats: pool.seats.clone(),
                ..Default::default()
            }
        );
        assert!(!toml::to_string(&pool).unwrap().contains("review_"));
        let set: ReviewPool =
            toml::from_str("seats = [\"r1\"]\nreview_window_minutes = 0\nreview_set_max = 3")
                .unwrap();
        assert_eq!((set.review_window_minutes, set.review_set_max), (0, 3));
        assert_eq!(
            toml::from_str::<ReviewPool>(&toml::to_string(&set).unwrap()).unwrap(),
            set
        );
    }

    #[test]
    fn a_small_change_has_forty_lines_or_fewer_and_zero_makes_none_small() {
        let gate = RepoGate::default();
        assert_eq!(gate.small_lines, 40);
        assert!(!toml::to_string(&gate).unwrap().contains("small_lines"));
        assert!(is_small(30, 10, gate.small_lines));
        assert!(!is_small(30, 11, gate.small_lines));
        assert!(is_small(0, 0, 1));
        assert!(!is_small(0, 0, 0), "0 means no pull request is small");
        assert!(!is_small(u64::MAX, u64::MAX, 40));
        let off: RepoGate = toml::from_str("small_lines = 0").unwrap();
        assert_eq!(off.small_lines, 0);
        assert_eq!(toml::to_string(&off).unwrap().trim(), "small_lines = 0");
    }

    #[test]
    fn required_checks_of_the_fleet() {
        let g: RepoGate = toml::from_str("checks = [\"lint\"]").unwrap();
        assert_eq!(g.checks, ["lint"]);
        assert!(RepoGate::default().checks.is_empty());
        let all = gates();
        let of = |r: &str| all.get(r).map(|g| g.checks.clone()).unwrap_or_default();
        assert_eq!(of("hgl-ai"), ["lint", "test (ubuntu-latest)"]);
        assert_eq!(all["hgl-ai"].verdicts, ["macos"]);
        assert_eq!(all["hgl-ai"].hosted, HostedChecks::Advisory);
        assert!(
            all.iter()
                .all(|(repo, g)| repo == "hgl-ai" || g.hosted == HostedChecks::Required)
        );
        assert!(all["hgl-ai"].train);
        assert_eq!(of("hgl-project"), ["docs/readthedocs.org:hgl-project"]);
        assert!(!all.contains_key(&Tap::default().repo));
        for repo in ["hgl_spec", "hgl_core", "hgl_std", "hgl-runtime", "hgraph"] {
            let rules = &all[repo];
            assert!(rules.review_receipt, "{repo}");
            assert!(rules.checks.is_empty(), "{repo}");
            assert!(rules.verdicts.is_empty(), "{repo}");
            assert_eq!(rules.hosted, HostedChecks::Required, "{repo}");
        }
        let compiler = of("hgl-compiler");
        assert_eq!(
            compiler,
            [
                "lint",
                "test (ubuntu-latest)",
                "cpp (plain, runtime and core)",
                "cpp (plain, sdk)",
                "cpp (sanitize, runtime and core)",
                "cpp (sanitize, sdk)",
            ]
        );
        assert_eq!(all["hgl-compiler"].relax_required, compiler);
        // The relaxation's optional checks are not required, or it could never apply.
        for o in ["test (macos-latest)", "test (windows-latest)"] {
            assert!(!compiler.iter().any(|c| c == o), "{o}");
        }
    }

    #[test]
    fn hosted_checks_policy_defaults_to_required_and_round_trips() {
        for (input, policy, output) in [
            ("", HostedChecks::Required, ""),
            (r#"hosted = "required""#, HostedChecks::Required, ""),
            (
                r#"hosted = "advisory""#,
                HostedChecks::Advisory,
                r#"hosted = "advisory""#,
            ),
        ] {
            let gate: RepoGate = toml::from_str(input).unwrap();
            assert_eq!(gate.hosted, policy);
            assert_eq!(toml::to_string(&gate).unwrap().trim(), output);
        }
        assert!(toml::from_str::<RepoGate>(r#"hosted = "off""#).is_err());
    }

    #[test]
    fn a_review_receipt_is_required_unless_turned_off() {
        assert!(RepoGate::default().review_receipt);
        assert!(gates().values().all(|g| g.review_receipt));
        let g: RepoGate = toml::from_str("verdicts = [\"linux\"]").unwrap();
        assert!(
            g.review_receipt,
            "an entry that does not name it keeps the default"
        );
        let off: RepoGate = toml::from_str("review_receipt = false").unwrap();
        assert!(!off.review_receipt);
        assert_eq!(
            toml::to_string(&off).unwrap().trim(),
            "review_receipt = false"
        );
        assert!(toml::to_string(&g).unwrap().contains("verdicts"));
        assert!(!toml::to_string(&g).unwrap().contains("review_receipt"));
    }

    #[test]
    fn owner_bar_and_question_labels_round_trip() {
        let default = RepoGate::default();
        assert!(!default.owner_bar);
        assert_eq!(default.owner_question_labels, ["needs-owner"]);
        assert_eq!(toml::from_str::<RepoGate>("").unwrap(), default);
        assert_eq!(toml::to_string(&default).unwrap(), "");

        for (input, labels) in [
            ("owner_bar = true\n", vec!["needs-owner"]),
            (
                "owner_bar = true\nowner_question_labels = [\"owner-decision\", \"ask-owner\"]\n",
                vec!["owner-decision", "ask-owner"],
            ),
            ("owner_bar = true\nowner_question_labels = []\n", vec![]),
        ] {
            let gate: RepoGate = toml::from_str(input).unwrap();
            assert!(gate.owner_bar);
            assert_eq!(gate.owner_question_labels, labels);
            assert_eq!(toml::to_string(&gate).unwrap(), input);
        }
    }

    #[test]
    fn batch_landing_is_opt_in() {
        assert!(!RepoGate::default().batch_landing);
        let on: RepoGate = toml::from_str("batch_landing = true").unwrap();
        assert!(on.batch_landing);
        assert_eq!(toml::to_string(&on).unwrap().trim(), "batch_landing = true");
    }

    #[test]
    fn signoff_paths_round_trip_and_need_the_owner_bar() {
        let input = "owner_bar = true\nsignoff_paths = [\"spec/\", \"hgl/\"]\n";
        let gate: RepoGate = toml::from_str(input).unwrap();
        assert_eq!(gate.signoff_paths, ["spec/", "hgl/"]);
        assert_eq!(toml::to_string(&gate).unwrap(), input);
        let mut gates = BTreeMap::from([("hgl_core".to_string(), gate)]);
        validate_gates(&gates, &[]).unwrap();
        gates.get_mut("hgl_core").unwrap().owner_bar = false;
        let error = validate_gates(&gates, &[]).unwrap_err();
        assert!(error.contains("signoff_paths needs owner_bar"), "{error}");
        let gate = gates.get_mut("hgl_core").unwrap();
        gate.owner_bar = true;
        gate.signoff_paths.push(" ".into());
        assert!(validate_gates(&gates, &[]).unwrap_err().contains("empty"));
    }

    #[test]
    fn automatic_landing_block_labels_have_configurable_defaults() {
        let default: RepoGate = toml::from_str("").unwrap();
        assert_eq!(
            default.auto_land_block_labels,
            ["risk-high", "hold", "needs-native-check"]
        );
        let custom: RepoGate =
            toml::from_str("auto_land_block_labels = [\"manual-only\"]").unwrap();
        assert_eq!(custom.auto_land_block_labels, ["manual-only"]);
    }

    #[test]
    fn coordinator_landing_is_opt_in() {
        assert!(!RepoGate::default().coordinator_lands);
        let g: RepoGate = toml::from_str("checks = [\"lint\"]").unwrap();
        assert!(
            !g.coordinator_lands,
            "an entry that does not name it is off"
        );
        assert!(!toml::to_string(&g).unwrap().contains("coordinator_lands"));
        let on: RepoGate = toml::from_str("coordinator_lands = true").unwrap();
        assert!(on.coordinator_lands);
        assert_eq!(
            toml::to_string(&on).unwrap().trim(),
            "coordinator_lands = true"
        );
        // No built-in entry opts in: only explicit configuration does.
        let all = gates();
        assert!(all.values().all(|g| !g.coordinator_lands), "{all:?}");
    }

    #[test]
    fn train_is_opt_in_per_repository() {
        assert!(!RepoGate::default().train);
        let g: RepoGate = toml::from_str("train = true").unwrap();
        assert!(g.train);
        assert_eq!(toml::to_string(&g).unwrap().trim(), "train = true");
        assert!(
            gates()
                .iter()
                .all(|(repo, gate)| gate.train == (repo == "hgl-ai"))
        );
    }

    #[test]
    fn lander_is_opt_in_and_exclusive() {
        assert!(gates().values().all(|g| !g.lander_serves));
        for other in ["", "train = true", "coordinator_lands = true"] {
            let gate = toml::from_str(&format!("lander_serves = true\n{other}")).unwrap();
            let result = validate_gates(&BTreeMap::from([("demo".into(), gate)]), &[]);
            assert_eq!(result.is_ok(), other.is_empty());
        }
    }

    #[test]
    fn spec_repo_landing_options_require_owner_bar() {
        let spec_repos = ["another-spec".into()];
        validate_gates(&gates(), &spec_repos).unwrap();
        for (coordinator_lands, train, lander_serves) in [
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (false, false, true),
        ] {
            let mut entries = BTreeMap::from([(
                "another-spec".into(),
                RepoGate {
                    coordinator_lands,
                    train,
                    lander_serves,
                    ..RepoGate::default()
                },
            )]);
            validate_gates(&entries, &[]).unwrap();
            let error = validate_gates(&entries, &spec_repos).unwrap_err();
            assert!(error.contains("github.gate.another-spec"), "{error}");
            assert!(error.contains("owner_bar = true"), "{error}");
            entries.get_mut("another-spec").unwrap().owner_bar = true;
            validate_gates(&entries, &spec_repos).unwrap();
        }
    }
}
