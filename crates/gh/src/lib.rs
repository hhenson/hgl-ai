//! GitHub services and gates for hgl-ai (docs/design.md §2, docs/protocol.md §8).
//!
//! GitHub operations shell out to `gh` (no GitHub library). Commands decide over facts read
//! from GitHub and the bus. The merge gate also reads Git history for receipt carry.
//! Every command has a dry run that reads the facts and prints what it would do.
//!
//! | Module | Command |
//! | --- | --- |
//! | [`coord`] | `gh coord run`: the batched pull request table `HGL_STATE/prs`, `hold`, alerts |
//! | [`backlog`] | `gh coord run`, every 15 min: the claimable queue `HGL_STATE/backlog`, daily `HGL_METRICS` |
//! | `intake` | `gh coord run`, every 15 min: new and reopened issues and PRs for triage |
//! | [`tier`] | `gh tier`: the minimum review tier for an exact pull request head |
//! | [`gate`] | `gh merge-if-clean`: the merge gate |
//! | [`builds`] | the gate builds that write the local build verdicts (BUILD-15) |
//! | [`land`] | `gh land`: the gate in a loop, then `main`, `landed.log`, `landed` notes, pins |
//! | [`land::queue`] | `land pending`: open operator asks, exact-head reconciliation and age |
//! | [`progress`] | `HGL_STATE/landing.<repo>.<pr>`: what a landing has done, so a retry resumes |
//! | [`intent`] | the landing record's states: the only writer of `landing.<repo>.<pr>` |
//! | [`pins`] | `gh pins sync`: the wrapper's submodule pins |
//! | [`precheck`] | `gh precheck`: mechanical checks at an exact head |
//! | [`release`] | `gh release watch`: every workflow run on a commit |
//! | [`tap`] | `gh tap release`, `gh tap formula`: the Homebrew tap |
//! | [`verdict`] | `gh approve`, `gh sendback`: the controller's verdict on an exact head |

pub(crate) mod authors;
pub mod backlog;
pub mod batch;
pub mod bot;
pub mod bot_request;
pub mod builds;
pub mod buildwatch;
pub mod bump;
pub mod candidates;
pub mod coord;
pub mod disk_watch;
pub mod exec;
pub mod forge;
pub mod gate;
pub mod guard;
mod intake;
pub mod intent;
pub mod labels;
pub mod land;
pub mod landing;
pub mod lock;
pub mod merge;
pub mod meter;
pub mod pins;
mod pipeline;
pub mod power;
pub mod precheck;
pub use intent::progress;
pub mod release;
pub mod release_back;
mod repo_config;
pub mod review_record;
pub mod routing;
pub mod state;
pub mod store;
pub mod table;
pub mod tap;
pub mod tasks;
pub mod thread_resolve;
pub mod tier;
pub mod train;
pub mod verdict;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use hgl_ai_config::{
    Config, Pin, ReleaseWatch, RepoGate, ReviewPool, Tap, WorkLabels, parse_duration,
};
use hgl_ai_proto::Seat;
use regex::Regex;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("`gh {args}` failed: {msg}")]
    Command { args: String, msg: String },
    #[error("GitHub API rate limit reached: {0}")]
    RateLimited(String),
    #[error("GraphQL reserve reached during discovery, retry after {}", .0.reset_at)]
    GraphqlReserve(table::RateLimit),
    /// Another landing holds the repository's landing lock: try again later.
    #[error("{0}")]
    Locked(String),
    /// A delegated landing stopped at its gate (CLI exit 3).
    #[error("{0}")]
    LandingStopped(String),
    /// The landing lock expired or was taken while held; the landing stopped.
    #[error("{0}")]
    LeaseLost(String),
    /// `HGL_STATE/hold` holds (ROLE-19): the write named was not made ([`guard::Guard`]).
    #[error("hold until {until}; stopped before {before}")]
    Held { until: String, before: String },
    /// `gh` is missing or not signed in; waiting does not change it.
    #[error("{0}")]
    Auth(String),
    #[error("GitHub response exceeds the size limit")]
    ResponseTooLarge,
    #[error("GitHub resource not found (HTTP 404)")]
    BoundedReadNotFound,
    #[error("unexpected GitHub response from {what}: {msg}")]
    Response { what: String, msg: String },
    #[error("{0}")]
    Invalid(String),
    /// A configured forge provider or operation cannot be satisfied (FORGE-2).
    #[error("forge cannot satisfy {0}")]
    Unsupported(String),
    /// A forge comparison could not be established as complete.
    #[error("forge comparison incomplete: {0}")]
    IncompleteComparison(String),
    /// Classified train failure whose text is static and safe to display (hgl-ai#762).
    #[error("{0}")]
    Train(train::ClassifiedError),
    #[error("cannot verify the landing tier: comparison reached GitHub's 300-file limit")]
    TierComparisonLimit,
    #[error("hgl-ai#{number}: could not write the Ready review tier label")]
    ReadyTierWrite { number: u64, rate_limited: bool },
    #[error(transparent)]
    Bus(#[from] hgl_ai_bus::BusError),
    #[error(transparent)]
    Proto(#[from] hgl_ai_proto::ProtoError),
    #[error(transparent)]
    Config(#[from] hgl_ai_config::ConfigError),
    /// The cause follows in the error chain.
    #[error("{what}")]
    Io {
        what: String,
        source: std::io::Error,
    },
}

pub type Result<T> = std::result::Result<T, Error>;

pub(crate) fn invalid(msg: impl Into<String>) -> Error {
    Error::Invalid(msg.into())
}

// Keep quota and authentication failures actionable without publishing raw diagnostics.
pub(crate) fn redacted_gh_error(context: &'static str) -> impl FnOnce(Error) -> Error {
    move |error| match error {
        e if guard::not_github(&e)
            || matches!(
                e,
                Error::Locked(_) | Error::Unsupported(_) | Error::IncompleteComparison(_)
            ) =>
        {
            e
        }
        Error::RateLimited(_) => Error::RateLimited(context.into()),
        Error::Auth(_) => Error::Auth(context.into()),
        _ => invalid(context),
    }
}

pub(crate) fn io_err(what: impl Into<String>) -> impl FnOnce(std::io::Error) -> Error {
    let what = what.into();
    move |source| Error::Io { what, source }
}

/// First eight characters of a commit, as the protocol's examples show them.
pub fn short(sha: &str) -> &str {
    &sha[..sha.len().min(8)]
}

/// The gate settings of one repository, compiled.
#[derive(Debug, Clone)]
pub struct GateRules {
    /// A clean review receipt from another family is required (ROLE-11).
    pub receipt: bool,
    pub owner_bar: bool,
    pub owner_question_labels: Vec<String>,
    pub global_paths: Vec<String>,
    pub tier3_paths: Vec<String>,
    pub tier3_new_exceptions: Vec<String>,
    pub verdicts_skip_paths: Vec<Regex>,
    /// Resolved for this gate attempt at its exact head and main.
    pub(crate) verdicts_skipped: bool,
    pub verdicts: Vec<String>,
    pub hosted: hgl_ai_config::github::HostedChecks,
    /// Check names that must be present and passed (ROLE-20).
    pub required_checks: Vec<String>,
    pub relax_paths: Vec<Regex>,
    pub relax_required: Vec<String>,
    pub relax_optional: Vec<Regex>,
    pub hygiene_files: Vec<Regex>,
    pub hygiene_lines: Vec<Regex>,
}

impl GateRules {
    pub(crate) fn hosted_advisory_after_builds(&self) -> bool {
        self.hosted == hgl_ai_config::github::HostedChecks::Advisory && !self.verdicts.is_empty()
    }

    pub fn relax_configured(&self) -> bool {
        !self.relax_paths.is_empty()
    }
}

/// What every command needs from the host configuration, checked once.
#[derive(Debug, Clone)]
pub struct Settings {
    /// This host's label: it names the holder of a landing lock.
    pub host: String,
    /// Local installation identity recorded by landing commands for stale recovery.
    pub landing_host_id: Option<String>,
    pub owner: String,
    /// Per-repository resolved working-forge profiles (`#847` contract).
    /// Populated at startup for every configured repository; swapped to `#847`'s
    /// shared resolver once `#847` lands.
    pub resolved_repos: BTreeMap<String, forge::ResolvedRepo>,
    /// Private fleet-default role credential references.
    pub role_credential: forge::RoleCredential,
    /// Optional per-repository private role credential overrides (keyed by lower-case repo).
    pub repo_credentials: BTreeMap<String, forge::RoleCredential>,
    /// The second host's mirror of each repository the forge installed here serves
    /// (`[forge_install.backup] mirror_url`, keyed by lower-case repo): where a landing is
    /// staged before `main` moves, and whose `main` follows the forge's (FORGE-15).
    pub landing_mirrors: BTreeMap<String, String>,
    pub(crate) receipt_carry_url: String,
    clone_url: String,
    pub repos: Vec<String>,
    pub branch_prefix: String,
    pub wrapper: String,
    pub review_bot: String,
    /// Logins whose comments are read as note comments: `github.note_authors` and `owner`.
    pub note_authors: Vec<String>,
    pub controller: Seat,
    pub(crate) screen_intake: bool,
    pub coord_seat: Seat,
    pub coord_interval: Duration,
    pub hold_below: u64,
    /// `github.queue_priority`: repositories first in the backlog's queue.
    pub queue_priority: Vec<String>,
    work_labels: BTreeMap<String, WorkLabels>,
    review_pools: BTreeMap<String, ReviewPool>,
    spec_repos: Vec<String>,
    global_paths: Vec<String>,
    hygiene_files: Vec<Regex>,
    hygiene_lines: Vec<Regex>,
    gates: BTreeMap<String, RepoGate>,
    implementor_pool: hgl_ai_config::ImplementorPool,
    models: BTreeMap<hgl_ai_proto::Family, hgl_ai_config::TierModels>,
    pub pins: Vec<Pin>,
    pub pin_title: String,
    pub pin_branch: String,
    pub release: ReleaseWatch,
    pub release_timeout: Duration,
    pub tap: Tap,
    /// Shared named-profile forge configuration (`[forge]`, #820/#839/#847).
    pub forge: Option<hgl_ai_config::Forge>,
    /// Working-repository forge destinations resolved via `#847` (`Config::resolve_forge_repos`).
    pub forge_repos: BTreeMap<String, hgl_ai_config::ResolvedRepo>,
    /// Independent public release destination resolved via `#847` (`Config::resolve_forge_profile`).
    pub release_profile: Option<hgl_ai_config::ResolvedProfile>,
    /// Release-back settings (`[release]`, #835/#839).
    pub release_config: Option<hgl_ai_config::ReleaseConfig>,
    /// Runtime named in the first line of note bodies the controller sends (PROTO-11).
    pub controller_runtime: String,
    pub data_dir: PathBuf,
    /// First pause before a GitHub read that failed for a reason other than a rate limit or
    /// a missing object is tried again (doubled each time, three tries).
    pub api_retry: Duration,
}

fn regexes(what: &str, v: &[String]) -> Result<Vec<Regex>> {
    v.iter()
        .map(|p| Regex::new(p).map_err(|e| invalid(format!("{what} pattern {p:?}: {e}"))))
        .collect()
}

/// Each repository's credential from its forge profile (hgl-ai#1220): a profile's
/// `[github.profile_tokens]` entry, else, for GitHub, `[github] token_file` (the default
/// credential, which is what a repository without an entry here gets). A Forgejo profile
/// serving a repository without its own token file is refused here, at start, naming the
/// key to add; the GitHub token never goes to it.
fn repo_credentials(
    cfg: &Config,
    forge_repos: &BTreeMap<String, hgl_ai_config::ResolvedRepo>,
    controller: &Seat,
) -> Result<BTreeMap<String, forge::RoleCredential>> {
    let mut out = BTreeMap::new();
    for (repo, resolved) in forge_repos {
        let own = cfg.github.profile_tokens.contains_key(&resolved.profile_id);
        if resolved.provider.is_github() && !own {
            continue;
        }
        let Some(file) = cfg.profile_token_file(resolved) else {
            return Err(invalid(format!(
                "forge profile {id:?} serves {repo} on {provider} and names no token file: add \
                 [github.profile_tokens] {id} = \"<file of mode 0600>\"",
                id = resolved.profile_id,
                provider = resolved.provider.display_name(),
            )));
        };
        out.insert(
            hgl_ai_proto::repo_key(repo),
            forge::RoleCredential {
                role: Some(controller.as_str().to_owned()),
                token_file: Some(PathBuf::from(file)),
                // The merge token is GitHub's; landing on another provider is not here yet.
                landing_token_file: if resolved.provider.is_github() {
                    cfg.github.merge_token_file.as_deref().map(PathBuf::from)
                } else {
                    None
                },
            },
        );
    }
    Ok(out)
}

impl Settings {
    pub fn from_config(cfg: &Config) -> Result<Settings> {
        let g = &cfg.github;
        g.validate_repo_names().map_err(invalid)?;
        if let Some(release) = &cfg.release {
            release.validate().map_err(invalid)?;
        }
        let forge_repos = cfg
            .resolve_forge_repos()
            .map_err(|e| invalid(e.to_string()))?;
        let release_profile = match cfg.release.as_ref().and_then(|r| r.profile.as_deref()) {
            Some(id) => Some(
                cfg.resolve_forge_profile(id)
                    .map_err(|e| invalid(e.to_string()))?,
            ),
            None => None,
        };
        hgl_ai_config::github::validate_gates(&g.gate, &g.spec_repos).map_err(invalid)?;
        let dur = |what: &str, s: &str| {
            parse_duration(s).ok_or_else(|| invalid(format!("{what}: duration {s:?}")))
        };
        if let Some(r) = g.queue_priority.iter().find(|r| !g.repos.contains(r)) {
            return Err(invalid(format!(
                "github.queue_priority: {r:?} is not one of github.repos"
            )));
        }
        for (repo, rules) in &g.gate {
            regexes(
                &format!("github.gate.{repo}.verdicts_skip_paths"),
                &rules.verdicts_skip_paths,
            )?;
            regexes(
                &format!("github.gate.{repo}.relax_paths"),
                &rules.relax_paths,
            )?;
            regexes(
                &format!("github.gate.{repo}.relax_optional"),
                &rules.relax_optional,
            )?;
        }
        let controller_runtime = cfg
            .seat(&g.controller)
            .map(|s| s.binding.runtime.to_string())
            .unwrap_or_else(|| "claude".to_string());
        let controller = cfg.controller()?;
        let coord_seat = Seat::new(g.coord_seat.clone())?;
        if g.repos.iter().any(|repo| g.routes_notes(repo))
            && (coord_seat.is_reserved() || coord_seat == controller)
        {
            return Err(invalid(
                "github.coord_seat must be a separate seat for review routing",
            ));
        }
        for (repo, pool) in &g.review_pools {
            if pool
                .all_seats()
                .any(|seat| seat.is_reserved() || *seat == controller || *seat == coord_seat)
            {
                return Err(invalid(format!(
                    "github.review_pools.{repo}: give reviewer seats"
                )));
            }
        }
        let resolved_repos: BTreeMap<String, forge::ResolvedRepo> = cfg
            .resolve_forge_repos()
            .map_err(|e| invalid(e.to_string()))?
            .into_iter()
            .map(|(repo, resolved)| {
                (
                    hgl_ai_proto::repo_key(&repo),
                    forge::ResolvedRepo::from_config(resolved),
                )
            })
            .collect();
        let repo_credentials = repo_credentials(cfg, &forge_repos, &controller)?;
        let receipt_carry_url = resolved_repos
            .get(&hgl_ai_proto::repo_key(gate::RECEIPT_CARRY_REPO))
            .map(|r| r.clone_url.clone())
            .unwrap_or_else(|| g.clone_url_for(gate::RECEIPT_CARRY_REPO));
        // A forge installation whose configuration does not resolve stages nothing: its
        // landings refuse (FORGE-15) rather than this host's other commands.
        let landing_mirrors: BTreeMap<String, String> = cfg
            .resolve_forge_install()
            .ok()
            .flatten()
            .and_then(|f| {
                let backup = f.backup.clone()?;
                Some(
                    f.repos
                        .iter()
                        .map(|repo| {
                            (
                                hgl_ai_proto::repo_key(repo),
                                backup.mirror_url_for(f.owner(), repo),
                            )
                        })
                        .collect(),
                )
            })
            .unwrap_or_default();
        Ok(Settings {
            host: cfg.host.clone(),
            landing_host_id: None,
            owner: g.owner.clone(),
            resolved_repos,
            role_credential: forge::RoleCredential {
                role: Some(controller.as_str().to_owned()),
                token_file: g.token_file.as_deref().map(PathBuf::from),
                landing_token_file: g.merge_token_file.as_deref().map(PathBuf::from),
            },
            repo_credentials,
            landing_mirrors,
            receipt_carry_url,
            clone_url: g.clone_url.clone(),
            repos: g.repos.clone(),
            branch_prefix: g.branch_prefix.clone(),
            wrapper: g.wrapper.clone(),
            review_bot: g.review_bot.clone(),
            note_authors: g
                .note_authors
                .iter()
                .chain(std::iter::once(&g.owner))
                .cloned()
                .collect(),
            controller,
            screen_intake: g.screen_intake.is_some(),
            coord_seat,
            coord_interval: dur("github.coord_interval", &g.coord_interval)?,
            hold_below: g.hold_below,
            queue_priority: g.queue_priority.clone(),
            work_labels: g.work_labels.clone(),
            review_pools: g.review_pools.clone(),
            spec_repos: g.spec_repos.clone(),
            global_paths: g.global_paths.clone(),
            hygiene_files: regexes("github.hygiene_files", &g.hygiene_files)?,
            hygiene_lines: regexes("github.hygiene_lines", &g.hygiene_lines)?,
            gates: g.gate.clone(),
            implementor_pool: g.implementor_pool.clone(),
            models: cfg.models.clone(),
            pins: g.pins.clone(),
            pin_title: g.pin_title.clone(),
            pin_branch: g.pin_branch.clone(),
            release: g.release.clone(),
            release_timeout: dur("github.release.timeout", &g.release.timeout)?,
            tap: g.tap.clone(),
            forge: cfg.forge.clone(),
            forge_repos,
            release_profile,
            release_config: cfg.release.clone(),
            controller_runtime,
            data_dir: cfg.data_dir()?,
            api_retry: Duration::from_secs(2),
        })
    }

    pub fn work_labels(&self, repo: &str) -> &WorkLabels {
        self.work_labels
            .get(&self.repo_name(repo))
            .unwrap_or(WorkLabels::defaults())
    }

    /// The compiled gate rules of `repo`.
    pub fn gate_rules(&self, repo: &str) -> GateRules {
        let repo = &self.repo_name(repo);
        let r = self.gates.get(repo).cloned().unwrap_or_default();
        let mut global_paths = self.global_paths.clone();
        global_paths.extend(r.global_paths.iter().cloned());
        GateRules {
            receipt: r.review_receipt,
            owner_bar: r.owner_bar,
            owner_question_labels: r.owner_question_labels,
            global_paths,
            tier3_paths: r
                .tier3_paths
                .unwrap_or_else(|| hgl_ai_config::github::default_tier3_paths(repo)),
            tier3_new_exceptions: r.tier3_new_exceptions,
            verdicts_skip_paths: regexes("verdicts_skip_paths", &r.verdicts_skip_paths)
                .unwrap_or_default(),
            verdicts_skipped: false,
            verdicts: r.verdicts.clone(),
            hosted: r.hosted,
            required_checks: r.checks.clone(),
            // Checked in `from_config`.
            relax_paths: regexes("relax_paths", &r.relax_paths).unwrap_or_default(),
            relax_required: r.relax_required.clone(),
            relax_optional: regexes("relax_optional", &r.relax_optional).unwrap_or_default(),
            hygiene_files: self.hygiene_files.clone(),
            hygiene_lines: self.hygiene_lines.clone(),
        }
    }

    /// Whether the coordinator lands `repo`'s pull requests (`[github.gate.<repo>]
    /// coordinator_lands`).
    pub fn coordinator_lands(&self, repo: &str) -> bool {
        self.gates
            .get(&self.repo_name(repo))
            .is_some_and(|g| g.coordinator_lands)
    }

    pub(crate) fn auto_land_block_labels(&self, repo: &str) -> Vec<String> {
        self.gates
            .get(&self.repo_name(repo))
            .cloned()
            .unwrap_or_default()
            .auto_land_block_labels
    }

    /// Whether the train is allowed to operate on this configured repository.
    pub fn train_allowed(&self, repo: &str) -> bool {
        self.repos.iter().any(|r| r == repo) && self.gates.get(repo).is_some_and(|g| g.train)
    }

    fn train_wait_minutes(&self, repo: &str) -> u32 {
        self.gates.get(repo).map_or_else(
            || RepoGate::default().train_wait_minutes,
            |gate| gate.train_wait_minutes,
        )
    }

    /// Resolve `repo` to its working-forge profile (`#847` contract).
    ///
    /// Uses an explicit resolved entry when present, otherwise derives the legacy
    /// `[github]` profile from `owner` and `clone_url`.
    pub fn resolved_repo(&self, repo: &str) -> forge::ResolvedRepo {
        let key = self.repo_name(repo);
        if let Some(resolved) = self.resolved_repos.get(&key) {
            return resolved.clone();
        }
        let clone_url = self
            .clone_url
            .replace("{owner}", &self.owner)
            .replace("{repo}", repo);
        forge::ResolvedRepo::from_legacy_github(&self.owner, repo, &clone_url)
    }

    /// Whether GitHub serves `repo`, so a command on it asks GitHub (hgl-ai#1220).
    pub fn github_serves(&self, repo: &str) -> bool {
        self.resolved_repo(repo).provider.is_github()
    }

    /// The resolved repository owner for `repo`.
    pub fn owner_for(&self, repo: &str) -> &str {
        let key = self.repo_name(repo);
        self.resolved_repos
            .get(&key)
            .map(|r| r.owner.as_str())
            .unwrap_or(&self.owner)
    }

    /// `owner/name`
    pub fn full(&self, repo: &str) -> String {
        format!("{}/{}", self.owner_for(repo), repo)
    }

    pub(crate) fn clone_url_for(&self, repo: &str) -> String {
        let key = self.repo_name(repo);
        if let Some(resolved) = self.resolved_repos.get(&key) {
            return resolved.clone_url.clone();
        }
        self.clone_url
            .replace("{owner}", &self.owner)
            .replace("{repo}", repo)
    }

    /// Configured clone URL template (`{owner}` and `{repo}` placeholders).
    pub fn clone_url_template(&self) -> &str {
        &self.clone_url
    }

    /// Repositories whose merges are followed by a pin update of the wrapper (ROLE-12),
    /// each once (two paths may follow one repository).
    pub fn pin_sources(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for r in self.pins.iter().filter_map(|p| p.repo.as_deref()) {
            if !out.contains(&r) {
                out.push(r);
            }
        }
        out
    }

    /// The second host's mirror of `repo`, where its landings are staged (FORGE-15).
    pub fn landing_mirror(&self, repo: &str) -> Option<&str> {
        self.landing_mirrors
            .get(&self.repo_name(repo))
            .map(String::as_str)
    }

    /// The private role credential reference for `repo`.
    pub fn role_credential_for(&self, repo: &str) -> forge::RoleCredential {
        let key = self.repo_name(repo);
        self.repo_credentials
            .get(&key)
            .cloned()
            .unwrap_or_else(|| self.role_credential.clone())
    }

    /// Whether `repo` has a credential of its own profile (`[github.profile_tokens]`),
    /// rather than the fleet's default (hgl-ai#1220).
    pub(crate) fn has_own_credential(&self, repo: &str) -> bool {
        self.repo_credentials.contains_key(&self.repo_name(repo))
    }

    /// The repository argument as a key for records, locks, pins and gate rules.
    pub fn repo_name(&self, repo: &str) -> String {
        hgl_ai_proto::repo_key(repo)
    }
}

#[cfg(all(test, feature = "integration-tests"))]
mod live_tests;

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;

    /// Settings of a host named `test`, with explicit submodule pins for the pin fixtures.
    pub fn settings() -> Settings {
        let mut cfg = Config::new("test");
        cfg.paths.data_dir = "/nonexistent/hgl-ai-test".into();
        let follow = |path: &str| Pin {
            path: path.into(),
            repo: Some(path.into()),
            from: None,
            submodule: None,
        };
        let via = |path: &str, sub: &str| Pin {
            path: path.into(),
            repo: None,
            from: Some("hgl-compiler".into()),
            submodule: Some(sub.into()),
        };
        cfg.github.pins = vec![
            follow("hgl-compiler"),
            via("hgl_spec", "spec/hgl_spec"),
            via("hgl_core", "spec/hgl_core"),
        ];
        let mut s = Settings::from_config(&cfg).unwrap();
        s.api_retry = Duration::from_millis(5);
        // The fleet account of the fixtures.
        s.note_authors.push("octo".into());
        s
    }

    /// A token file named for each Forgejo profile of `cfg`, as a fleet with one sets
    /// (hgl-ai#1220); the files are not read.
    pub fn name_forgejo_tokens(cfg: &mut Config) {
        let ids: Vec<String> = cfg
            .forge
            .iter()
            .flat_map(|f| &f.profiles)
            .filter(|(_, p)| !p.provider.is_github())
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let file = format!("/nonexistent/{id}.token");
            cfg.github.profile_tokens.insert(id, file);
        }
    }

    pub fn tiered_pr(s: &Settings, head: &str, main: &str, labels: &[&str]) -> serde_json::Value {
        let full = s.full("hgl-ai");
        let mut pr = json("pr-open.json");
        pr["head"]["sha"] = head.into();
        pr["head"]["repo"]["full_name"] = full.clone().into();
        pr["base"]["sha"] = main.into();
        pr["base"]["repo"]["full_name"] = full.into();
        pr["changed_files"] = 1.into();
        pr["labels"] = labels
            .iter()
            .map(|name| serde_json::json!({"name": name}))
            .collect();
        pr
    }

    /// `s` with the review receipt (ROLE-11) turned off for `repos`, as `[github.gate.<repo>]
    /// review_receipt = false` does.
    pub fn without_receipts(mut s: Settings, repos: &[&str]) -> Settings {
        for r in repos {
            s.gates.entry(r.to_string()).or_default().review_receipt = false;
        }
        s
    }

    /// `s` with `coordinator_lands` set to `on` for `repos`.
    pub fn with_coordinator_lands(mut s: Settings, repos: &[&str], on: bool) -> Settings {
        for r in repos {
            s.gates.entry(r.to_string()).or_default().coordinator_lands = on;
        }
        s
    }

    /// The second GitHub profile of the slice 2d tests (#920): its own origin and API.
    pub const PROFILE_WEB: &str = "https://ghe.example";
    pub const PROFILE_API: &str = "https://ghe.example/api/v3";
    /// The Forgejo forge of the slice 2d tests, served by a scripted transport.
    pub const FORGEJO_API: &str = "https://forge.example.test/api/v1";
    /// The credential the profiles of the slice 2d tests resolve for their repositories.
    pub const PROFILE_TOKEN: &str = "profile-writer-token";

    /// A mode-0600 file holding [`PROFILE_TOKEN`], as a repository credential.
    fn profile_credential(s: &mut Settings, repo: &str, dir: &std::path::Path) {
        let path = dir.join(format!("{repo}.token"));
        std::fs::write(&path, format!("{PROFILE_TOKEN}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        s.repo_credentials.insert(
            s.repo_name(repo),
            forge::RoleCredential {
                role: Some("coordinator".into()),
                token_file: Some(path),
                landing_token_file: None,
            },
        );
    }

    /// `repo` on the default GitHub profile with a token of its own profile.
    pub fn with_own_github_token(s: &mut Settings, repo: &str, dir: &std::path::Path) {
        profile_credential(s, repo, dir);
    }

    /// `repo` resolved to a second GitHub profile (another origin, API and credential).
    pub fn on_second_github_profile(s: &mut Settings, repo: &str, dir: &std::path::Path) {
        let owner = s.owner_for(repo).to_owned();
        s.resolved_repos.insert(
            s.repo_name(repo),
            forge::ResolvedRepo::new(
                repo,
                forge::ForgeProvider::Github,
                owner.clone(),
                PROFILE_WEB,
                PROFILE_API,
                format!("{PROFILE_WEB}/{owner}/{repo}.git"),
            ),
        );
        profile_credential(s, repo, dir);
    }

    /// `repo` resolved to Forgejo; [`forge::test_transport::CURRENT`] serves it in tests.
    pub fn on_forgejo(s: &mut Settings, repo: &str, dir: &std::path::Path) {
        let owner = s.owner_for(repo).to_owned();
        let web = FORGEJO_API.trim_end_matches("/api/v1");
        s.resolved_repos.insert(
            s.repo_name(repo),
            forge::ResolvedRepo::new(
                repo,
                forge::ForgeProvider::Forgejo,
                owner.clone(),
                web,
                FORGEJO_API,
                format!("{web}/{owner}/{repo}.git"),
            ),
        );
        profile_credential(s, repo, dir);
    }

    pub fn fixture(name: &str) -> String {
        let p = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name);
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
    }

    pub fn json(name: &str) -> serde_json::Value {
        serde_json::from_str(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }

    pub fn empty_intake(repo_count: usize) -> serde_json::Value {
        use serde_json::json;
        let mut data = json!({
            "rateLimit": { "cost": 1, "remaining": 4900, "resetAt": "2100-01-01T00:00:00Z" }
        });
        for i in 0..repo_count * 2 {
            data[format!("r{i}")] = json!({
                "items": { "pageInfo": { "hasNextPage": false, "endCursor": null }, "nodes": [] }
            });
        }
        json!({ "data": data })
    }

    pub fn intake_node(
        number: u64,
        created: chrono::DateTime<chrono::Utc>,
        updated: chrono::DateTime<chrono::Utc>,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": format!("item-{number}"), "number": number, "title": format!("Item {number}"),
            "createdAt": created, "updatedAt": updated, "author": { "login": "contributor" },
            "assignees": { "totalCount": 0 }, "labels": { "nodes": [] },
            "timelineItems": { "nodes": [] }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn train_requires_explicit_repo_opt_in() {
        let mut s = testutil::settings();
        let repo = "another-repo";
        s.repos.push(repo.into());
        assert!(!s.train_allowed(repo));
        s.gates.entry(repo.into()).or_default().train = true;
        assert!(s.train_allowed(repo));
        s.repos.retain(|r| r != repo);
        assert!(!s.train_allowed(repo));
    }

    #[test]
    fn a_configured_spec_repo_with_owner_bar_can_opt_into_automation() {
        let repo = "another-spec";
        let mut cfg = Config::new("test");
        cfg.github.repos.push(repo.into());
        cfg.github.spec_repos.push(repo.into());
        cfg.github.gate.insert(
            repo.into(),
            RepoGate {
                coordinator_lands: true,
                train: true,
                ..RepoGate::default()
            },
        );
        assert!(cfg.validate().is_err());
        assert!(Settings::from_config(&cfg).is_err());
        cfg.github.gate.get_mut(repo).unwrap().owner_bar = true;
        cfg.validate().unwrap();
        let s = Settings::from_config(&cfg).unwrap();
        assert!(s.coordinator_lands("Another-Spec"));
        assert!(s.train_allowed(repo));
    }

    #[test]
    fn settings_from_defaults() {
        let s = Settings::from_config(&Config::new("test")).unwrap();
        assert_eq!(s.controller.as_str(), "controller");
        assert_eq!(s.coord_interval, Duration::from_secs(300));
        let g = s.gate_rules("hgl-compiler");
        assert!(g.global_paths.iter().any(|p| p == "spec/hgl_spec"));
        assert!(g.global_paths.iter().any(|p| p == ".github/"));
        assert_eq!(g.verdicts, ["linux", "mac", "windows"]);
        assert!(g.relax_configured());
        let other = s.gate_rules("hgl_spec");
        assert!(other.verdicts.is_empty() && !other.relax_configured());
        assert!(g.receipt && other.receipt, "required by default (ROLE-11)");
        assert!(other.tier3_paths.is_empty());
        assert!(
            s.gate_rules("hgl-ai")
                .tier3_paths
                .iter()
                .any(|path| path == "crates/gh/src/land.rs")
        );
        assert!(s.pin_sources().is_empty());
        assert_eq!(short("0123456789abcdef"), "01234567");
    }

    /// A fleet of `alpha` on a Forgejo profile and `beta` on GitHub (hgl-ai#1220).
    fn mixed_fleet(profile_token: Option<&str>) -> Config {
        let mut cfg: Config = toml::from_str(
            r#"
host = "test"
[forge]
default_profile = "github"
[forge.profiles.github]
provider = "github"
owner = "acme"
web_base = "https://github.com"
api_base = "https://api.github.com"
clone_url = "https://github.com/{owner}/{repo}.git"
[forge.profiles.local]
provider = "forgejo"
owner = "acme"
web_base = "https://forge.example.test"
api_base = "https://forge.example.test/api/v1"
clone_url = "https://forge.example.test/{owner}/{repo}.git"
[forge.repos.alpha]
profile = "local"
[github]
repos = ["alpha", "beta"]
branch_prefix = "codex/"
wrapper = "beta"
token_file = "/private/github.token"
merge_token_file = "/private/merge.token"
"#,
        )
        .unwrap();
        cfg.paths.data_dir = "/nonexistent/hgl-ai-test".into();
        if let Some(file) = profile_token {
            cfg.github
                .profile_tokens
                .insert("local".into(), file.into());
        }
        cfg
    }

    #[test]
    fn each_repository_gets_its_profile_credential() {
        let cfg = mixed_fleet(Some("/private/local.token"));
        cfg.validate().unwrap();
        let s = Settings::from_config(&cfg).unwrap();
        let alpha = s.role_credential_for("alpha");
        assert_eq!(
            alpha.token_file.as_deref(),
            Some(std::path::Path::new("/private/local.token"))
        );
        assert_eq!(
            alpha.landing_token_file, None,
            "the merge token is GitHub's"
        );
        let beta = s.role_credential_for("beta");
        assert_eq!(
            beta.token_file.as_deref(),
            Some(std::path::Path::new("/private/github.token"))
        );
        assert_eq!(
            beta.landing_token_file.as_deref(),
            Some(std::path::Path::new("/private/merge.token"))
        );
        assert!(!s.github_serves("alpha") && s.github_serves("beta"));
    }

    #[test]
    fn a_forgejo_profile_without_a_token_file_is_refused_at_start_naming_the_key() {
        let cfg = mixed_fleet(None);
        cfg.validate().unwrap();
        let error = Settings::from_config(&cfg).unwrap_err().to_string();
        assert!(
            error.contains("[github.profile_tokens] local = "),
            "{error}"
        );
        assert!(!error.contains("/private/"), "{error}");
    }

    #[test]
    fn without_a_forge_table_every_repository_keeps_the_github_credential() {
        let mut cfg = Config::new("test");
        cfg.github.token_file = Some("/private/github.token".into());
        let s = Settings::from_config(&cfg).unwrap();
        assert!(s.repo_credentials.is_empty());
        for repo in &s.repos {
            assert!(s.github_serves(repo));
            assert_eq!(s.role_credential_for(repo), s.role_credential);
        }
    }

    #[test]
    fn bad_patterns_fail() {
        let mut cfg = Config::new("test");
        cfg.github.hygiene_lines = vec!["(".into()];
        assert!(Settings::from_config(&cfg).is_err());
        let mut cfg = Config::new("test");
        cfg.github.controller = "Not A Seat".into();
        assert!(Settings::from_config(&cfg).is_err());
        let mut cfg = Config::new("test");
        cfg.github.queue_priority = vec!["not-configured".into()];
        assert!(Settings::from_config(&cfg).is_err());
        cfg.github.queue_priority = vec!["hgl_core".into()];
        assert_eq!(
            Settings::from_config(&cfg).unwrap().queue_priority,
            ["hgl_core"]
        );
    }
}
