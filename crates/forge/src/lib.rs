//! The forge port, HTTP and paging layer, and GitHub and Forgejo providers (docs/design.md §12–§13).

pub mod exec;
pub mod forge;
pub mod guard;
pub mod meter;
mod review_publishers;
pub use review_publishers::ReviewPublishers;

pub use forge::{Forge, ForgeProvider, ForgeWrite, ResolvedRepo, RoleCredential, http};

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use hgl_ai_config::{
    Config, Pin, ReleaseWatch, RepoGate, ReviewPool, Tap, WorkLabels, parse_duration,
};
use hgl_ai_proto::Seat;
use regex::Regex;

/// Repository whose gate carries review receipts across rebases.
pub const RECEIPT_CARRY_REPO: &str = "hgl-ai";

/// Classified, safe train failure (hgl-ai#762). Every text field is a static string so
/// untrusted GitHub bodies, branch names, URLs, or Git stderr can never be echoed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedError {
    pub op: &'static str,
    pub pr: Option<u64>,
    pub reason: &'static str,
}

impl ClassifiedError {
    pub const fn for_pr(op: &'static str, pr: u64, reason: &'static str) -> Self {
        Self {
            op,
            pr: Some(pr),
            reason,
        }
    }
}

impl std::fmt::Display for ClassifiedError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.pr {
            Some(pr) => write!(f, "{} of #{pr} refused: {}", self.op, self.reason),
            None => write!(f, "{} refused: {}", self.op, self.reason),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("`gh {args}` failed: {msg}")]
    Command {
        args: String,
        msg: String,
        /// Response status, with the CLI diagnostic as a fallback for headerless runs.
        http_status: Option<u16>,
    },
    #[error("GitHub API rate limit reached: {0}")]
    RateLimited(String),
    #[error("GraphQL reserve reached during discovery, retry after {}", .0.reset_at)]
    GraphqlReserve(forge::RateLimit),
    /// Another landing holds the repository's landing lock: try again later.
    #[error("{0}")]
    Locked(String),
    /// A delegated landing stopped at its gate (CLI exit 3).
    #[error("{0}")]
    LandingStopped(String),
    /// The forge moved main, but still owes the mirror or acknowledgement.
    #[error("{0}")]
    LandingIncomplete(String),
    /// Both mains advanced, but the pull request acquired a new, unreviewed head.
    #[error("{0}")]
    LandingHeadMoved(String),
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
    #[error("only the thread's opener, the owner or the controller may resolve this thread")]
    ThreadForbidden,
    /// The authorized conversation or a conditional finding write is stale.
    #[error("finding changed during {0}; read the thread again")]
    FindingChanged(&'static str),
    #[error("thread reply outcome indeterminate, the disposition may have been posted")]
    ThreadReplyIndeterminate,
    #[error("thread reply acknowledged, subsequent verification failed: {0}")]
    ThreadReplyAcknowledged(#[source] Box<Error>),
    /// The pull request moved after a thread write. The write was made; the check is not atomic.
    #[error("{operation} was written, but the pull request head moved to {head}")]
    ThreadWriteHeadMoved {
        operation: &'static str,
        head: String,
    },
    /// A forge comparison could not be established as complete.
    #[error("forge comparison incomplete: {0}")]
    IncompleteComparison(String),
    /// Classified train failure whose text is static and safe to display (hgl-ai#762).
    #[error("{0}")]
    Train(ClassifiedError),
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

impl Error {
    /// Preserve a known write even if a later read or conditional update fails.
    pub fn after_thread_reply(self) -> Self {
        match self {
            Self::ThreadWriteHeadMoved { .. } | Self::ThreadReplyAcknowledged(_) => self,
            other => Self::ThreadReplyAcknowledged(Box::new(other)),
        }
    }
}

pub fn invalid(msg: impl Into<String>) -> Error {
    Error::Invalid(msg.into())
}

// Keep quota and authentication failures actionable without publishing raw diagnostics.
pub fn redacted_gh_error(context: &'static str) -> impl FnOnce(Error) -> Error {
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

pub fn io_err(what: impl Into<String>) -> impl FnOnce(std::io::Error) -> Error {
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
    pub carry_same_patch: bool,
    pub owner_bar: bool,
    /// Under `owner_bar`, the path prefixes whose change needs the sign-off; empty: every
    /// change ([`hgl_ai_config::github::RepoGate::signoff_paths`]).
    pub signoff_paths: Vec<String>,
    pub owner_question_labels: Vec<String>,
    pub global_paths: Vec<String>,
    pub tier3_paths: Vec<String>,
    pub tier3_new_exceptions: Vec<String>,
    pub verdicts_skip_paths: Vec<Regex>,
    /// Resolved for this gate attempt at its exact head and main.
    pub verdicts_skipped: bool,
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
    pub fn hosted_advisory_after_builds(&self) -> bool {
        self.hosted == hgl_ai_config::github::HostedChecks::Advisory && !self.verdicts.is_empty()
    }

    pub fn relax_configured(&self) -> bool {
        !self.relax_paths.is_empty()
    }
}

/// What every command needs from the host configuration, checked once.
#[derive(Debug, Clone)]
pub struct Settings {
    pub review_publishers: std::sync::Arc<ReviewPublishers>,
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
    pub receipt_carry_url: String,
    pub clone_url: String,
    pub repos: Vec<String>,
    pub branch_prefix: String,
    pub wrapper: String,
    pub review_bot: String,
    /// Logins whose comments are read as note comments: `github.note_authors` and `owner`.
    pub note_authors: Vec<String>,
    pub controller: Seat,
    pub screen_intake: bool,
    pub coord_seat: Seat,
    pub coord_interval: Duration,
    pub hold_below: u64,
    /// `github.queue_priority`: repositories first in the backlog's queue.
    pub queue_priority: Vec<String>,
    pub work_labels: BTreeMap<String, WorkLabels>,
    pub review_pools: BTreeMap<String, ReviewPool>,
    pub spec_repos: Vec<String>,
    pub global_paths: Vec<String>,
    pub hygiene_files: Vec<Regex>,
    pub hygiene_lines: Vec<Regex>,
    pub gates: BTreeMap<String, RepoGate>,
    pub preferences: Vec<hgl_ai_config::fleet::Preference>,
    pub nightly_repos: std::collections::BTreeSet<String>,
    pub open_pr_caps: BTreeMap<String, u32>,
    pub feature_intake: bool,
    pub idle_intake_minutes: std::num::NonZeroU32,
    pub intake_seats: BTreeMap<String, std::collections::BTreeSet<Seat>>,
    pub implementor_pool: hgl_ai_config::ImplementorPool,
    /// Weekly all-models usage limit per profile (`[profile.<name>] rotation_limit`,
    /// hgl-ai#2188): implementor seats on that profile leave rotation at or over it.
    pub rotation_limits: BTreeMap<String, u8>,
    /// Primary profile configured for each local seat, used when a live seat record
    /// omits its profile.
    pub seat_profiles: BTreeMap<Seat, String>,
    pub models: BTreeMap<hgl_ai_proto::Family, hgl_ai_config::TierModels>,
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
                // The merge token is GitHub's. The delegated helper binds the
                // Forgejo lander's credential only after authorizing the target.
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
        Self::load(cfg, Some(cfg.github.routing_coordinator()?))
    }

    /// Task checkout and standing-comment reads do not route notes. Keep their
    /// forge configuration usable independently of the typed Ready destination.
    pub fn for_task_reads(cfg: &Config) -> Result<Settings> {
        Self::load(cfg, None)
    }

    fn load(cfg: &Config, coordinator: Option<Seat>) -> Result<Settings> {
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
        let review_pools = if coordinator.is_some() {
            g.review_pools.clone()
        } else {
            BTreeMap::new()
        };
        let coord_seat = coordinator.unwrap_or_else(|| controller.clone());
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
            .get(&hgl_ai_proto::repo_key(RECEIPT_CARRY_REPO))
            .map(|r| r.clone_url.clone())
            .unwrap_or_else(|| g.clone_url_for(RECEIPT_CARRY_REPO));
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
            review_publishers: std::sync::Arc::new(ReviewPublishers::new(cfg)),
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
            review_pools,
            spec_repos: g.spec_repos.clone(),
            global_paths: g.global_paths.clone(),
            hygiene_files: regexes("github.hygiene_files", &g.hygiene_files)?,
            hygiene_lines: regexes("github.hygiene_lines", &g.hygiene_lines)?,
            gates: g.gate.clone(),
            preferences: cfg.fleet.prefer.clone(),
            nightly_repos: cfg.fleet.nightly_repos.clone(),
            open_pr_caps: cfg.fleet.open_prs.clone(),
            feature_intake: cfg.fleet.feature_intake,
            idle_intake_minutes: cfg.fleet.idle_intake_minutes,
            intake_seats: cfg.fleet.intake_seats.clone(),
            implementor_pool: g.implementor_pool.clone(),
            rotation_limits: cfg
                .profile
                .iter()
                .filter_map(|(name, profile)| {
                    profile.rotation_limit.map(|limit| (name.clone(), limit))
                })
                .collect(),
            seat_profiles: cfg
                .seats
                .iter()
                .filter(|seat| seat.role == hgl_ai_proto::Role::Implementor)
                .filter_map(|seat| {
                    seat.binding
                        .profile
                        .as_ref()
                        .map(|profile| (seat.name.clone(), profile.clone()))
                })
                .collect(),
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

    /// Manual deployments may have no separate coordinator inbox.
    pub fn review_coordinator(&self) -> Option<&Seat> {
        (self.coord_seat != self.controller && !self.coord_seat.is_reserved())
            .then_some(&self.coord_seat)
    }

    pub fn is_review_inbox(&self, recipient: &Seat) -> bool {
        recipient == &self.controller || Some(recipient) == self.review_coordinator()
    }

    /// Review history spans both destinations across changes in routing and sender pools.
    pub fn review_inboxes(&self) -> Vec<Seat> {
        let mut seats = vec![self.controller.clone()];
        if let Some(coord) = self.review_coordinator() {
            seats.push(coord.clone());
        }
        seats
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
            carry_same_patch: r.carry_same_patch,
            owner_bar: r.owner_bar,
            signoff_paths: r.signoff_paths,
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

    /// Whether the coordinator asks for `repo`'s gate builds at a Ready (`[github.gate.<repo>]
    /// at_ready`, default on).
    pub fn gate_at_ready(&self, repo: &str) -> bool {
        self.gates
            .get(&self.repo_name(repo))
            .is_none_or(|g| g.at_ready)
    }

    /// Project a clean queue only where the gate asks for local builds.
    pub fn gate_ahead(&self, repo: &str) -> bool {
        self.gates
            .get(&self.repo_name(repo))
            .is_some_and(|g| g.ahead && !g.verdicts.is_empty())
    }

    /// Whether the coordinator lands `repo`'s pull requests (`[github.gate.<repo>]
    /// coordinator_lands`).
    pub fn coordinator_lands(&self, repo: &str) -> bool {
        self.gates
            .get(&self.repo_name(repo))
            .is_some_and(|g| g.coordinator_lands)
    }

    pub fn auto_land_block_labels(&self, repo: &str) -> Vec<String> {
        self.gates
            .get(&self.repo_name(repo))
            .cloned()
            .unwrap_or_default()
            .auto_land_block_labels
    }

    /// Reject explicit working-repository overrides before any hub or forge access.
    pub fn ensure_not_tap(&self, repo: &str) -> Result<()> {
        if repo.eq_ignore_ascii_case(&self.tap.repo) {
            return Err(invalid("the tap is a publication target only"));
        }
        Ok(())
    }

    /// Whether the train is allowed to operate on this configured repository.
    pub fn train_allowed(&self, repo: &str) -> bool {
        self.repos.iter().any(|r| r == repo) && self.gates.get(repo).is_some_and(|g| g.train)
    }

    /// Whether a second ready pull request calls for a landing batch.
    pub fn batch_landing(&self, repo: &str) -> bool {
        self.gates
            .get(&self.repo_name(repo))
            .is_some_and(|gate| gate.batch_landing)
    }

    /// `[github.gate.<repo>] small_lines`: the largest diff, in changed lines, that is small
    /// (default 40; 0 means none is). Pass it to [`hgl_ai_config::github::is_small`].
    pub fn small_lines(&self, repo: &str) -> u64 {
        self.gates
            .get(&self.repo_name(repo))
            .map_or_else(|| RepoGate::default().small_lines, |gate| gate.small_lines)
    }

    pub fn train_wait_minutes(&self, repo: &str) -> u32 {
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

    /// Whether GitHub serves any configured repository: where none is, nothing asks GitHub
    /// (hgl-ai#1738).
    pub fn github_serves_any(&self) -> bool {
        self.repos.iter().any(|repo| self.github_serves(repo))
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

    pub fn clone_url_for(&self, repo: &str) -> String {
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

    /// All repositories the service can land, including indirect pin landings.
    /// Never extend an opt-in to the wrapper implicitly. The operator takes no lease.
    pub fn lander_repos(&self) -> Result<Vec<&str>> {
        let mut served = Vec::new();
        for repo in &self.repos {
            if let Some(gate) = self.gates.get(repo).filter(|g| g.lander_serves) {
                if gate.train || gate.coordinator_lands {
                    return Err(invalid(format!("competing landing runner for {repo}")));
                }
                served.push(repo.as_str());
            }
        }
        if !served.contains(&self.wrapper.as_str())
            && let Some(source) = self.pin_sources().into_iter().find(|r| served.contains(r))
        {
            return Err(invalid(format!(
                "pin source {source} requires exclusive landing service for wrapper {}",
                self.wrapper
            )));
        }
        Ok(served)
    }

    /// The second host's mirror of `repo`, where its landings are staged (FORGE-15).
    pub fn landing_mirror(&self, repo: &str) -> Option<&str> {
        self.landing_mirrors
            .get(&self.repo_name(repo))
            .map(String::as_str)
    }

    /// Identify the exact staging URL without publishing it in hub state.
    pub fn landing_mirror_digest(&self, repo: &str) -> Option<String> {
        use sha2::{Digest, Sha256};
        self.landing_mirror(repo)
            .map(|url| hex::encode(Sha256::digest(url.as_bytes())))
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
    pub fn has_own_credential(&self, repo: &str) -> bool {
        self.repo_credentials.contains_key(&self.repo_name(repo))
    }

    /// The repository argument as a key for records, locks, pins and gate rules.
    pub fn repo_name(&self, repo: &str) -> String {
        hgl_ai_proto::repo_key(repo)
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    use super::*;

    pub const FORGEJO_API: &str = "https://forge.example.test/api/v1";
    pub const PROFILE_TOKEN: &str = "profile-writer-token";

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
        s.note_authors.push("octo".into());
        s
    }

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
            .join("../gh/tests/fixtures")
            .join(name);
        std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
    }

    pub fn json(name: &str) -> serde_json::Value {
        serde_json::from_str(&fixture(name)).unwrap_or_else(|e| panic!("{name}: {e}"))
    }
}
