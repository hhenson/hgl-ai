//! Host configuration (`docs/design.md` §3): one `config.toml` per host.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hgl_ai_proto::{Family, Role, Runtime, Seat, Tier};
use serde::{Deserialize, Serialize};

pub mod account_paths;
pub use account_paths::AccountPaths;
pub mod artifact;
pub mod builder;
pub mod console;
pub mod fleet;
pub mod forge;
pub mod forge_install;
pub mod github;
pub mod install;
pub mod lan;
pub mod login;
pub mod network;
pub mod pool_migration;
pub mod release;
pub mod scheduler;
pub mod turns;
mod work_labels;
pub mod work_locks;
pub use work_labels::{WorkLabel, WorkLabels};
mod owner;
pub mod provider;
pub mod screen;
pub mod slack;
pub mod usage;
pub use builder::{Builder, Remote};
pub use console::{
    AppleOAuth, Console, GithubOAuth, GoogleOAuth, Identity, Ids, LinkedEntry, Member, Notify,
    Person, SmtpTls, Unresolved, User,
};
pub use fleet::{Fleet, Preference};
pub use forge::{
    Forge, ForgeLabel, ForgeProfile, ForgeProtection, ForgeProvider, ForgeRepoOverride,
    ForgeRepository, ForgeTeam, ForgeTeamPermission, ForgeWebhook, ResolvedProfile, ResolvedRepo,
};
pub use forge_install::{
    ForgeBackup, ForgeCredential, ForgeDatabase, ForgeInstall, ForgeRole, ForgeServer, ForgeUser,
    InstallTarget, SeatAccess, parse_version,
};
pub use github::{
    FreeWhen, ImplementorPool, Pin, REVIEW_SET_LIMIT, ReleaseWatch, RepoGate, ReviewPool, Tap,
    is_small,
};
pub use owner::{Owner, OwnerTimeZone};
pub use release::{CommitIdentity, ReleaseCheck, ReleaseConfig, ReleaseRepoConfig};
pub use scheduler::{ScheduleEntry, Scheduler};
pub use turns::Turns;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("reading {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("writing {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("parsing {path}: {source}")]
    Parse {
        path: PathBuf,
        source: toml::de::Error,
    },
    #[error("invalid configuration: {0}")]
    Invalid(String),
    #[error("no home directory")]
    NoHome,
}

pub type Result<T> = std::result::Result<T, ConfigError>;

/// Overrides `hub.token_file` for one process: a service that has a hub user of its own.
pub const CREDENTIAL_ENV: &str = "HGL_AI_HUB_CREDENTIAL";

/// Unexpanded process override, shared by the hub clients and local doctor.
pub fn credential_override() -> Option<String> {
    std::env::var_os(CREDENTIAL_ENV)
        .filter(|p| !p.is_empty())
        .map(|p| p.to_string_lossy().into_owned())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Power {
    pub can_sleep: bool,
    /// Hardware can sleep (a laptop), even when fleet policy forbids it.
    pub portable: bool,
    /// Also set on clients sharing a hub host with a separate server user.
    pub main_node: bool,
    pub sleep_grace: String,
}

impl Default for Power {
    fn default() -> Self {
        Self {
            can_sleep: false,
            portable: false,
            main_node: false,
            sleep_grace: "45m".into(),
        }
    }
}

impl Power {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }
    pub fn grace(&self) -> Result<Duration> {
        parse_duration(&self.sleep_grace)
            .filter(|d| !d.is_zero() && i64::try_from(d.as_secs()).is_ok())
            .ok_or_else(|| {
                ConfigError::Invalid("power.sleep_grace must be a positive duration".into())
            })
    }
}

/// The hub host pins the credentials that sign its local daemon heartbeats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HubDeploy {
    pub bridge_key: String,
    pub builder_key: String,
    pub slack: bool,
    pub lander: bool,
}

impl HubDeploy {
    pub fn valid_pins(&self) -> bool {
        [
            (&self.builder_key, nkeys::KeyPairType::User),
            (&self.bridge_key, nkeys::KeyPairType::Service),
        ]
        .into_iter()
        .all(|(public, kind)| {
            nkeys::KeyPair::from_public_key(public)
                .is_ok_and(|key| key.key_pair_type() == kind && key.public_key() == *public)
        })
    }
}

/// The whole file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// A label for this host; never a network name or address.
    pub host: String,
    /// Host agent trust roots, installed locally at bootstrap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_keys: Option<hgl_ai_proto::host::HostKeys>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hub_deploy: Option<HubDeploy>,
    /// Opt in to the attended macOS client and its restricted note intake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub single_user: Option<SingleUser>,
    #[serde(default)]
    pub hub: Hub,
    #[serde(default, skip_serializing_if = "network::Egress::is_default")]
    pub egress: network::Egress,
    #[serde(default)]
    pub paths: Paths,
    #[serde(default)]
    pub limits: Limits,
    #[serde(default, skip_serializing_if = "Power::is_default")]
    pub power: Power,
    #[serde(default, deserialize_with = "deserialize_github")]
    pub github: Github,
    /// Named destinations, repository selection and declarative inventory. Absent retains legacy `[github]`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge: Option<Forge>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<ReleaseConfig>,
    #[serde(default, skip_serializing_if = "Precheck::is_default")]
    pub precheck: Precheck,
    /// The tier models each family may run; deployment values live in
    /// `examples/hgl-host.toml`, never in code (hgl-ai#850).
    #[serde(default)]
    pub models: BTreeMap<Family, TierModels>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profile: BTreeMap<String, Profile>,
    #[serde(default, rename = "seat")]
    pub seats: Vec<SeatConfig>,
    #[serde(default, skip_serializing_if = "screen::Controller::is_default")]
    pub controller: screen::Controller,
    /// Tool-free controller screen, served by `bridge run --seat screen`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen: Option<Screen>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<Server>,
    #[serde(default, skip_serializing_if = "Owner::is_default")]
    pub owner: Owner,
    /// Fleet policy for a headless controller (OWN-7).
    #[serde(default, skip_serializing_if = "Fleet::is_default")]
    pub fleet: Fleet,
    /// Turn capture scope for the console (hgl-ai#728 phase 3).
    #[serde(default, skip_serializing_if = "Turns::is_default")]
    pub turns: Turns,
    /// The owner's console (hub host only; docs/owner.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub console: Option<Console>,
    /// The Slack Q&A adapter (server side only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slack: Option<slack::Slack>,
    /// How this host installs, provisions and checks the internal forge
    /// (docs/install-profiles.md, Forge; design §12). Private to the install: the shared
    /// `[forge]` profiles belong to the resolver (hgl-ai#847).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forge_install: Option<forge_install::ForgeInstall>,
    /// Usage collector origins (PROTO-23); Kimi's are required to collect Kimi.
    #[serde(default)]
    pub usage: usage::Usage,
    /// On a hub host whose server side runs as its own OS user (the client's
    /// configuration): that user, for `server status` and `doctor`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_user: Option<ServerUser>,
    #[serde(default, skip_serializing_if = "Builder::is_default")]
    pub builder: Builder,
    #[serde(default, skip_serializing_if = "Bridge::is_default")]
    pub bridge: Bridge,
    /// Direct LAN paths to peers (hgl-ai#1159); read alone by `hgl-ai lan`.
    #[serde(default, skip_serializing_if = "lan::Lan::is_default")]
    pub lan: lan::Lan,
    /// Configured schedules owned by the scheduler service (hgl-ai#1018).
    #[serde(default, skip_serializing_if = "Scheduler::is_default")]
    pub scheduler: Scheduler,
}

/// One deployment value the configuration file does not set, found by
/// [`Config::missing_deployment_values`] (hgl-ai#942). Reported by `hgl-ai doctor`
/// and `hgl-ai config check` as a check finding, never as a parse failure.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MissingDeployment {
    /// The check name, e.g. `slack api_base` or `usage.kimi`.
    pub name: String,
    /// What is missing and what breaks without it.
    pub detail: String,
    /// How to fix the configuration.
    pub fix: String,
}

/// `[bridge]`: who commits and pushes an implementor's task branch (docs/protocol.md
/// PROTO-28, hgl-ai#497).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Bridge {
    pub work: WorkMode,
    /// The largest file a bridge commit takes, in bytes; a bigger one refuses the commit.
    pub max_file_bytes: u64,
    /// Passing causes a failed run is retried for (hgl-ai#1023, seats.md 6). Nothing
    /// outside this table is retried.
    pub retry: Vec<RetryRule>,
    /// Review-only NKey for the supervised macOS bridge.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review_recipe_credential: Option<String>,
    /// Public user NKeys trusted to assign tasks for review imports.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub review_recipe_assigners: Vec<String>,
}

impl Default for Bridge {
    fn default() -> Self {
        Bridge {
            work: WorkMode::default(),
            max_file_bytes: 5_000_000,
            retry: Vec::new(),
            review_recipe_credential: None,
            review_recipe_assigners: Vec::new(),
        }
    }
}

impl Bridge {
    fn is_default(&self) -> bool {
        self == &Self::default()
    }

    /// The rule for `cause`, if the table writes one.
    pub fn retry_rule(&self, cause: RetryCause) -> Option<&RetryRule> {
        self.retry.iter().find(|rule| rule.cause == cause)
    }
}

/// A passing cause of a failed run that the bridge retries by written rule
/// (hgl-ai#1023, seats.md 6): a network error, a vendor's short rate limit, or a runtime
/// that could not be started this time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RetryCause {
    Network,
    RateLimit,
    Spawn,
}

/// One `[[bridge.retry]]` row: its cause, the retries it allows after the first attempt,
/// and the wait before each.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryRule {
    pub cause: RetryCause,
    /// Retries after the first attempt: 1 to 10.
    pub count: u32,
    /// A duration such as `30s`, `5m`; more than zero, at most 1h.
    pub wait: String,
}

impl RetryRule {
    /// The rule's wait, validated by [`Config::validate`].
    pub fn wait(&self) -> Duration {
        parse_duration(&self.wait).expect("validated")
    }
}

/// `[bridge] work`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkMode {
    /// The agent commits and pushes (the skill's steps); the bridge does neither.
    #[default]
    Agent,
    /// The bridge commits what a turn leaves and pushes it; what the agent did itself is
    /// adopted, so turns on the old skill keep working.
    Assist,
    /// As `assist`, and an agent-made commit is adopted with a warning. The prompt and the
    /// skill that say so come in a later slice of hgl-ai#497.
    Bridge,
}

impl WorkMode {
    /// Whether the bridge commits and pushes.
    pub fn bridge_commits(self) -> bool {
        !matches!(self, WorkMode::Agent)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SingleUser {
    /// Expected GitHub identity for the isolated bot token.
    pub fleet_bot: String,
    /// Fleet sender name to its public user NKey. `screen` uses the screen-role key.
    pub seat_keys: BTreeMap<Seat, String>,
    pub sleep_capable: bool,
}

impl SingleUser {
    /// Keys for signed intake, including the screen's dedicated publisher.
    pub fn signing_keys(&self) -> Result<BTreeMap<Seat, nkeys::KeyPair>> {
        let invalid = || {
            ConfigError::Invalid(
                "expected a permitted sender and its public user NKey in single_user.seat_keys"
                    .into(),
            )
        };
        let mut keys = BTreeMap::new();
        for (sender, public) in &self.seat_keys {
            if sender.is_owner() || sender.is_broadcast() {
                return Err(invalid());
            }
            let key = nkeys::KeyPair::from_public_key(public).map_err(|_| invalid())?;
            if key.key_pair_type() != nkeys::KeyPairType::User {
                return Err(invalid());
            }
            keys.insert(sender.clone(), key);
        }
        Ok(keys)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Precheck {
    /// Named bindings or legacy local seats whose primary bindings judge rules.
    pub models: Vec<Seat>,
    /// Named model bindings shared by the coordinator and the precheck service.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub bindings: BTreeMap<Seat, Binding>,
    /// The bridge worker's own NKey credential. The coordinator leaves this unset.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential_file: Option<String>,
    /// Record judgement evidence without enforcing it. Multiple models always run in shadow.
    pub shadow: bool,
    /// Legacy bot wait setting, accepted for compatibility.
    pub bot_wait: String,
}

impl Default for Precheck {
    fn default() -> Self {
        Self {
            models: Vec::new(),
            bindings: BTreeMap::new(),
            credential_file: None,
            shadow: true,
            bot_wait: "30m".into(),
        }
    }
}

impl Precheck {
    fn is_default(&self) -> bool {
        *self == Self::default()
    }
}

/// The OS user the hub, coordinator and console run as (docs/install.md).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerUser {
    pub name: String,
    /// Its home: the server side's configuration, credentials and data.
    pub home: String,
    /// The console's origin, when the server side runs one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub console_url: Option<String>,
    /// Whether this system install includes the Slack adapter.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub slack: bool,
    /// The OS user this host's client (bridge, agents) runs as, when not the installer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_user: Option<String>,
}

/// Where the hub's services are installed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Units {
    /// `systemd --user` units or launchd agents of the installing user.
    #[default]
    User,
    /// System units (`User=`) or launch daemons (`UserName`) of a server user.
    System,
}

impl Units {
    fn is_user(&self) -> bool {
        *self == Units::User
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hub {
    pub url: String,
    pub token_file: String,
}

impl Default for Hub {
    fn default() -> Self {
        Hub {
            url: format!(
                "nats://{}:{}",
                network::DEFAULTS.server.listen,
                network::DEFAULTS.server.port
            ),
            token_file: AccountPaths::default()
                .config_dir(Path::new("~"))
                .join("hub.token")
                .display()
                .to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Paths {
    pub work_root: String,
    pub data_dir: String,
}

impl Default for Paths {
    fn default() -> Self {
        Paths {
            work_root: account_paths::work_root(Path::new("~"))
                .display()
                .to_string(),
            data_dir: AccountPaths::default()
                .data_dir(Path::new("~"))
                .display()
                .to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Limits {
    /// GiB (2^30 bytes) of one agent turn's command tree.
    pub memcap_gb: u64,
    /// Decimal GB (10^9 bytes) free under `work_root`, as `df -H` shows them; below it no new tree is made.
    pub min_free_gb: u64,
    /// A duration such as `3d`, `12h`, `90m`, `30s`.
    pub stale_after: String,
    pub turn_timeout: String,
    /// When a still running turn publishes a `soft-limit` event (hgl-ai#1572): longer than
    /// zero and shorter than `turn_timeout`. Absent, the turn has only its hard limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_soft_timeout: Option<String>,
    /// How long a seat stays on a fallback binding after a quota refusal before it tries
    /// its primary again (PROTO-17).
    #[serde(default = "default_failover_cooldown")]
    pub failover_cooldown: String,
    /// How often a low or critical disk alert repeats while it holds (hgl-ai#538, PROTO-26).
    #[serde(default = "default_disk_alert_every")]
    pub disk_alert_every: String,
    /// The daily reclaim pass of task trees' build output (hgl-ai#538, PROTO-27): `dry-run`
    /// lists what it would remove, `off` skips it. `on` is not accepted yet: the pass runs
    /// dry first.
    #[serde(default)]
    pub reclaim: Reclaim,
    /// Decimal GB a task tree's `build` directory may use before disk alerts name it and
    /// the idle reclaim pass selects it.
    #[serde(default = "default_target_budget_gb")]
    pub target_budget_gb: u64,
    /// GiB of the host's memory `hgl-ai cap` leaves to the builder and the services before
    /// it starts a command (Linux, hgl-ai#3051); a quarter of it when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_reserve_gib: Option<u32>,
    /// Time between two checks of a waiting `hgl-ai cap`; `2s` when absent. Waiting caps
    /// read these settings again at each check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_recheck: Option<String>,
    /// How often a waiting `hgl-ai cap` says what it waits for; `1m` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_report_every: Option<String>,
    /// How long later caps that fit may pass a waiting one; `5m` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_patience: Option<String>,
    /// How long the last processes of an ended cap may take to exit before its slice is
    /// left to them; `1s` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cap_slice_wait: Option<String>,
    /// Cores' time one agent turn's command tree may use, builds included (Linux,
    /// hgl-ai#3051); no limit when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_cpus: Option<u32>,
}

pub fn default_failover_cooldown() -> String {
    "1h".into()
}

pub fn default_disk_alert_every() -> String {
    "1h".into()
}

pub fn default_target_budget_gb() -> u64 {
    50
}

/// `[limits] reclaim`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Reclaim {
    #[default]
    DryRun,
    On,
    Off,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            memcap_gb: 96,
            min_free_gb: 200,
            stale_after: "3d".into(),
            turn_timeout: "2h".into(),
            turn_soft_timeout: None,
            failover_cooldown: default_failover_cooldown(),
            disk_alert_every: default_disk_alert_every(),
            reclaim: Reclaim::default(),
            target_budget_gb: default_target_budget_gb(),
            cap_reserve_gib: None,
            cap_recheck: None,
            cap_report_every: None,
            cap_patience: None,
            cap_slice_wait: None,
            turn_cpus: None,
        }
    }
}

#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct LegacyGithubPresence {
    owner: bool,
    clone_url: bool,
    web_url: bool,
}

// Presence is deserialization bookkeeping, not a configuration value. Values and their
// resolved behavior are what Config/Github equality compares.
impl PartialEq for LegacyGithubPresence {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}
impl Eq for LegacyGithubPresence {}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Github {
    /// Legacy fleet owner. Omitted values retain compatibility; `[forge]` overrides resolution.
    #[serde(
        default = "default_legacy_owner",
        skip_serializing_if = "String::is_empty"
    )]
    pub owner: String,
    pub repos: Vec<String>,
    pub branch_prefix: String,
    pub wrapper: String,
    // GitHub services and gates (crates/gh); see `github.rs` for each key.
    /// Login of the review bot, without a `[bot]` suffix. An empty string disables it.
    #[serde(
        default = "github::review_bot",
        skip_serializing_if = "github::is_review_bot"
    )]
    pub review_bot: String,
    /// GitHub logins whose pull request comments count as note comments (`Ready`,
    /// `Approved`, `Sent back`, `Blocked`, `Landed`): the fleet's and the controller's
    /// accounts. `owner` always counts; a comment by anyone else is not read as a note.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub note_authors: Vec<String>,
    /// The controller's seat (ROLE-2): it gets the bridge's and the coordinator's alerts
    /// and sends `landed` notes.
    #[serde(
        default = "github::controller",
        skip_serializing_if = "github::is_controller"
    )]
    pub controller: String,
    /// Attach the screen's durable inbox to this controller's note subjects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screen_intake: Option<Seat>,
    /// How long the oldest unread controller note may wait before the coordinator alerts.
    #[serde(
        default = "default_controller_inbox_overdue",
        skip_serializing_if = "is_default_controller_inbox_overdue"
    )]
    pub controller_inbox_overdue: String,
    /// Sender seat of the coordinator's notes.
    #[serde(
        default = "github::coord_seat",
        skip_serializing_if = "github::is_coord_seat"
    )]
    pub coord_seat: String,
    #[serde(
        default = "github::coord_interval",
        skip_serializing_if = "github::is_coord_interval"
    )]
    pub coord_interval: String,
    /// Repositories whose claimable issues the backlog's queue puts first, in this order
    /// (within priority, then within ready); the rest follow.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queue_priority: Vec<String>,
    /// Work label name overrides by repository.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub work_labels: BTreeMap<String, WorkLabels>,
    /// Explicit allowlist and preferences for the read-only worker picker.
    #[serde(default, skip_serializing_if = "ImplementorPool::is_default")]
    pub implementor_pool: ImplementorPool,
    /// GraphQL allowance at or below which the coordinator writes `hold`.
    #[serde(
        default = "github::hold_below",
        skip_serializing_if = "github::is_hold_below"
    )]
    pub hold_below: u64,
    /// Specification repositories whose review notes are handled by the controller.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub spec_repos: Vec<String>,
    /// Reviewer seats by repository. An absent or manual pool leaves routing to the controller.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub review_pools: BTreeMap<String, ReviewPool>,
    /// Path prefixes where a move of `main` brings every pull request up to date first.
    #[serde(
        default = "github::global_paths",
        skip_serializing_if = "github::is_global_paths"
    )]
    pub global_paths: Vec<String>,
    /// Regular expressions over changed file names that block a merge.
    #[serde(
        default = "github::hygiene_files",
        skip_serializing_if = "github::is_hygiene_files"
    )]
    pub hygiene_files: Vec<String>,
    /// Regular expressions over added lines that block a merge.
    #[serde(
        default = "github::hygiene_lines",
        skip_serializing_if = "github::is_hygiene_lines"
    )]
    pub hygiene_lines: Vec<String>,
    #[serde(default = "github::gates")]
    pub gate: BTreeMap<String, RepoGate>,
    /// Submodule pins to automate. Empty by default, so an omitted configuration opens no
    /// pin pull requests.
    #[serde(default = "github::pins")]
    pub pins: Vec<Pin>,
    /// Title and branch (after `branch_prefix`) of a pin pull request; `{sha8}` is replaced.
    #[serde(
        default = "github::pin_title",
        skip_serializing_if = "github::is_pin_title"
    )]
    pub pin_title: String,
    #[serde(default = "github::pin_branch")]
    pub pin_branch: String,
    #[serde(
        default = "github::release",
        skip_serializing_if = "github::is_release"
    )]
    pub release: ReleaseWatch,
    #[serde(default = "github::tap", skip_serializing_if = "github::is_tap")]
    pub tap: Tap,
    /// Legacy clone URL template; `{owner}` and `{repo}` are replaced.
    #[serde(
        default = "default_clone_url",
        skip_serializing_if = "String::is_empty"
    )]
    pub clone_url: String,
    /// Legacy forge web root. Empty when migrated to `[forge]` or when console links are disabled.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub web_url: String,
    /// The coordinator's GitHub token, mode 0600. Use Issues: write for automatic Ready tier
    /// labels and sendbacks. Without this file, use `gh`'s own sign-in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_file: Option<String>,
    /// Private controller or coordinator file, opened only to approve and merge a gated head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_token_file: Option<String>,
    /// The read token file of each forge profile, keyed by `[forge.profiles.<id>]` id,
    /// mode 0600 (`[github.profile_tokens]`, hgl-ai#1220). Kept out of `[forge]`, which
    /// stays free of credentials. A GitHub profile without an entry uses `token_file`; a
    /// Forgejo profile serving a repository needs one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profile_tokens: BTreeMap<String, String>,
    /// Delegate agent-initiated landings to the fixed, separately installed sudo helper.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub landing_via_sudo: bool,
    #[doc(hidden)]
    #[serde(skip)]
    pub legacy_presence: LegacyGithubPresence,
}

pub fn default_clone_url() -> String {
    "https://github.com/{owner}/{repo}.git".into()
}

pub fn default_legacy_owner() -> String {
    "hhenson".into()
}

fn deserialize_github<'de, D>(deserializer: D) -> std::result::Result<Github, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = toml::Value::deserialize(deserializer)?;
    let legacy_presence = LegacyGithubPresence {
        owner: value.get("owner").is_some(),
        clone_url: value.get("clone_url").is_some(),
        web_url: value.get("web_url").is_some(),
    };
    let mut github = Github::deserialize(value).map_err(serde::de::Error::custom)?;
    github.legacy_presence = legacy_presence;
    Ok(github)
}

impl Github {
    /// Repository names in configuration are lower case so each has one storage key.
    pub fn validate_repo_names(&self) -> std::result::Result<(), String> {
        fn check(field: &str, repo: &str) -> std::result::Result<(), String> {
            if repo.chars().any(char::is_uppercase) {
                return Err(format!(
                    "github.{field}: repository names must be lower case"
                ));
            }
            Ok(())
        }
        let tap = &self.tap.repo;
        let publication_only =
            |key: &str| format!("github.{key}: the tap is a publication target only");
        for (field, names) in [
            ("repos", &self.repos),
            ("queue_priority", &self.queue_priority),
            ("spec_repos", &self.spec_repos),
        ] {
            let mut seen = std::collections::BTreeSet::new();
            for repo in names {
                check(field, repo)?;
                if repo == tap {
                    return Err(publication_only(field));
                }
                if !seen.insert(repo) {
                    return Err(format!("github.{field}: duplicate repository name"));
                }
            }
        }
        for (repo, labels) in &self.work_labels {
            check("work_labels", repo)?;
            if !self.repos.contains(repo) {
                return Err(format!("github.work_labels.{repo}: unknown repository"));
            }
            labels
                .validate()
                .map_err(|e| format!("github.work_labels.{repo}: {e}"))?;
        }
        for (repo, pool) in &self.review_pools {
            check("review_pools", repo)?;
            if repo == tap {
                return Err(publication_only(&format!("review_pools.{repo}")));
            }
            if !(1..=github::REVIEW_SET_LIMIT).contains(&pool.review_set_max) {
                return Err(format!(
                    "github.review_pools.{repo}.review_set_max must be 1 to {}",
                    github::REVIEW_SET_LIMIT
                ));
            }
        }
        for repo in self.gate.keys() {
            check("gate", repo)?;
            if repo == tap {
                return Err(publication_only(&format!("gate.{repo}")));
            }
        }
        for repo in self.pins.iter().filter_map(|p| p.repo.as_deref()) {
            check("pins.repo", repo)?;
            if repo == tap {
                return Err(publication_only("pins.repo"));
            }
        }
        for (field, repo) in [
            ("wrapper", &self.wrapper),
            ("release.repo", &self.release.repo),
        ] {
            check(field, repo)?;
            if repo == tap {
                return Err(publication_only(field));
            }
        }
        check("tap.repo", &self.tap.repo)?;
        if let Some(login) = &self.tap.pr_author {
            let name = login.strip_suffix("[bot]").unwrap_or(login);
            if name.is_empty()
                || name.len() > 39
                || name.starts_with('-')
                || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            {
                return Err(
                    "github.tap.pr_author: expected a GitHub login such as app-name[bot]".into(),
                );
            }
        }
        Ok(())
    }

    /// A manual deployment can share a seat. Automatic routing needs its own inbox.
    pub fn coordinator(&self, required: bool) -> Result<Seat> {
        let seat = Seat::new(&self.coord_seat)
            .map_err(|_| ConfigError::Invalid("invalid github.coord_seat".into()))?;
        if required && (seat.is_reserved() || seat.as_str() == self.controller) {
            return Err(ConfigError::Invalid(
                "github.coord_seat must be a separate seat for review routing".into(),
            ));
        }
        Ok(seat)
    }

    /// Coordinator startup and automatic sends must accept the same reviewer seats.
    pub fn routing_coordinator(&self) -> Result<Seat> {
        let coord = self.coordinator(self.repos.iter().any(|repo| self.routes_notes(repo)))?;
        for (repo, pool) in &self.review_pools {
            if pool.all_seats().any(|seat| {
                seat.is_reserved() || seat.as_str() == self.controller || *seat == coord
            }) {
                return Err(ConfigError::Invalid(format!(
                    "github.review_pools.{repo}: give reviewer seats"
                )));
            }
        }
        Ok(coord)
    }

    /// Destination of a typed Ready or ordinary review receipt addressed to the controller.
    pub fn review_destination(&self, repo: &str, controller: &Seat) -> Result<Seat> {
        if self.routes_notes(repo) {
            self.routing_coordinator()
        } else {
            Ok(controller.clone())
        }
    }

    /// Repositories whose ordinary ready and receipt notes go to the coordinator.
    pub fn routes_notes(&self, repo: &str) -> bool {
        let repo = hgl_ai_proto::repo_key(repo);
        self.repos.iter().any(|r| r == &repo)
            && self
                .review_pools
                .get(&repo)
                .is_some_and(|pool| pool.automatic(&repo, &self.spec_repos))
    }

    /// The clone URL of `repo` (`clone_url` with `{owner}` and `{repo}` filled in).
    pub fn clone_url_for(&self, repo: &str) -> String {
        self.clone_url
            .replace("{owner}", &self.owner)
            .replace("{repo}", repo)
    }
}

fn default_controller_inbox_overdue() -> String {
    "20m".into()
}

fn is_default_controller_inbox_overdue(value: &str) -> bool {
    value == "20m"
}

impl Default for Github {
    fn default() -> Self {
        Github {
            owner: default_legacy_owner(),
            repos: ["hgl-compiler", "hgl_spec", "hgl_core", "hgl-project"]
                .map(String::from)
                .to_vec(),
            branch_prefix: "codex/".into(),
            wrapper: "hgl-project".into(),
            review_bot: github::review_bot(),
            note_authors: Vec::new(),
            controller: github::controller(),
            screen_intake: None,
            controller_inbox_overdue: default_controller_inbox_overdue(),
            coord_seat: github::coord_seat(),
            coord_interval: github::coord_interval(),
            queue_priority: Vec::new(),
            work_labels: BTreeMap::new(),
            implementor_pool: ImplementorPool::default(),
            hold_below: github::hold_below(),
            spec_repos: Vec::new(),
            review_pools: BTreeMap::new(),
            global_paths: github::global_paths(),
            hygiene_files: github::hygiene_files(),
            hygiene_lines: github::hygiene_lines(),
            gate: github::gates(),
            pins: github::pins(),
            pin_title: github::pin_title(),
            pin_branch: github::pin_branch(),
            release: github::release(),
            tap: github::tap(),
            clone_url: default_clone_url(),
            web_url: String::new(),
            token_file: None,
            merge_token_file: None,
            profile_tokens: BTreeMap::new(),
            landing_via_sudo: false,
            legacy_presence: LegacyGithubPresence::default(),
        }
    }
}

/// Model slugs of one family, by tier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TierModels {
    pub frontier: String,
    pub balanced: String,
    pub fast: String,
}

impl TierModels {
    pub fn get(&self, t: Tier) -> &str {
        match t {
            Tier::Frontier => &self.frontier,
            Tier::Balanced => &self.balanced,
            Tier::Fast => &self.fast,
        }
    }
}

/// Named model provider used by a seat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Profile {
    pub runtime: Runtime,
    #[serde(default)]
    pub family: Option<Family>,
    #[serde(default)]
    pub env_file: Option<String>,
    #[serde(default)]
    pub config_dir: Option<String>,
    /// A private file holding one `CLAUDE_CODE_OAUTH_TOKEN` for a native-family seat
    /// whose host has no login keychain (a macOS daemon, hgl-ai#1260).
    #[serde(default)]
    pub oauth_token_file: Option<String>,
    /// Weekly all-models usage percentage at which implementor rotation stops
    /// (hgl-ai#2188). Absent: the profile has no rotation limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation_limit: Option<u8>,
}

/// A runtime and model choice: either a pinned `model` or a `family` + `tier`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Binding {
    pub runtime: Runtime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<Family>,
    /// Deprecated on a seat (removed with `role` in hgl-ai#1071, part 4 of hgl-ai#1036):
    /// the seat carries its model, so pin `model` instead of naming a tier. Screen
    /// bindings keep it, and it stays accepted on a seat while hosts upgrade one by one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<Tier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The thinking level (design/components/seats.md): `low`, `medium`, `high`,
    /// `xhigh` or `max` where the runtime takes one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// What a seat's model costs the fleet (design/components/seats.md). Carried on the
/// seat; nothing consumes it yet — routing by cost starts in later parts of hgl-ai#1036.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CostClass {
    /// A scarce model: kept for what only it can do.
    Scarce,
    /// A plentiful model: used first.
    Plentiful,
}

impl CostClass {
    pub const ALL: &'static [CostClass] = &[CostClass::Scarce, CostClass::Plentiful];

    pub fn as_str(self) -> &'static str {
        match self {
            CostClass::Scarce => "scarce",
            CostClass::Plentiful => "plentiful",
        }
    }
}

impl std::fmt::Display for CostClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for CostClass {
    type Err = hgl_ai_proto::ProtoError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s {
            "scarce" => Ok(CostClass::Scarce),
            "plentiful" => Ok(CostClass::Plentiful),
            _ => Err(hgl_ai_proto::ProtoError::Unknown {
                what: "cost class",
                value: s.to_string(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeatConfig {
    pub name: Seat,
    /// Deprecated (removed in hgl-ai#1071, part 4 of hgl-ai#1036): a role bound in the
    /// host's configuration. A seat is not a role (design/components/roles.md); capability
    /// rows on the hub take this over (hgl-ai#1069). Accepted until then.
    pub role: Role,
    #[serde(flatten)]
    pub binding: Binding,
    /// The seat's cost class (design/components/seats.md).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<CostClass>,
    /// What is known about the seat (design/components/seats.md), one line each,
    /// e.g. `careful` or `fast on small tasks`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qualities: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback: Vec<Binding>,
    /// Per-seat memory cap; defaults to `limits.memcap_gb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memcap_gb: Option<u64>,
    /// A controller served by the bridge, a headless turn per batch of notes (OWN-7);
    /// without it a controller is interactive (PROTO-6). Only for role `controller`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub headless: bool,
}

impl SeatConfig {
    pub fn runtimes(&self) -> impl Iterator<Item = Runtime> + '_ {
        std::iter::once(&self.binding)
            .chain(&self.fallback)
            .map(|b| b.runtime)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Screen {
    pub credential_file: String,
    /// The screen's runtime/model bindings; deployment values live in
    /// `examples/hgl-host.toml`, never in code (hgl-ai#850).
    pub bindings: Vec<Binding>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Server {
    pub listen: String,
    pub port: u16,
    pub store_dir: String,
    pub nats_version: String,
    /// Version lock used for pinned installer downloads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_lock: Option<String>,
    /// How clients authenticate. A configuration from before hub users is `token`.
    #[serde(default = "HubAuth::legacy")]
    pub auth: HubAuth,
    /// Where the hub's services are installed.
    #[serde(default, skip_serializing_if = "Units::is_user")]
    pub units: Units,
    /// The loopback WebSocket port the console's page reads the hub through (docs/owner.md
    /// §3), served at `console.websocket_path`; `server install` sets it with the console.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub websocket_port: Option<u16>,
}

/// `users`: a hub user per client with its role's permissions (OWN-5); `token`: one
/// shared token, every client alike (older installs; `doctor` warns).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HubAuth {
    Users,
    Token,
}

impl HubAuth {
    fn legacy() -> Self {
        HubAuth::Token
    }
}

impl Default for Server {
    fn default() -> Self {
        Server {
            listen: network::DEFAULTS.server.listen.clone(),
            port: network::DEFAULTS.server.port,
            store_dir: AccountPaths::default()
                .data_dir(Path::new("~"))
                .join("nats")
                .display()
                .to_string(),
            nats_version: artifact::BUNDLED_LOCK.nats.clone(),
            artifact_lock: None,
            auth: HubAuth::Users,
            units: Units::User,
            websocket_port: None,
        }
    }
}

/// A binding resolved to one model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub runtime: Runtime,
    pub profile: Option<String>,
    pub family: Family,
    pub model: String,
    pub effort: Option<String>,
}

impl From<&Resolved> for hgl_ai_proto::precheck::ModelBinding {
    fn from(binding: &Resolved) -> Self {
        Self {
            runtime: binding.runtime,
            family: binding.family,
            model: binding.model.clone(),
            effort: binding.effort.clone(),
        }
    }
}

/// The family a runtime uses when the binding names none.
pub fn native_family(r: Runtime) -> Family {
    match r {
        Runtime::Claude => Family::Claude,
        Runtime::Codex => Family::Gpt,
        Runtime::Agy => Family::Gemini,
        Runtime::Kimi => Family::Kimi,
    }
}

/// Families a runtime can drive.
pub fn runtime_supports(r: Runtime, f: Family) -> bool {
    match r {
        Runtime::Claude => f == Family::Claude,
        Runtime::Codex => f == Family::Gpt,
        Runtime::Agy => matches!(f, Family::Gemini | Family::Claude | Family::Gpt),
        Runtime::Kimi => f == Family::Kimi,
    }
}

/// Efforts a model slug may already end with (`gemini-4-carbon-high`).
pub const EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// Antigravity names a model with its effort: `SLUG-EFFORT`, unless the slug has one.
pub fn agy_model(model: &str, effort: Option<&str>) -> String {
    match effort {
        Some(e) if !EFFORTS.iter().any(|x| model.ends_with(&format!("-{x}"))) => {
            format!("{model}-{e}")
        }
        _ => model.to_string(),
    }
}

/// Model and effort flags of a runtime (docs/design.md §4), shared by headless turns
/// and interactive sessions so the two never diverge.
pub fn model_args(r: &Resolved) -> Vec<String> {
    let e = r.effort.as_deref();
    let mut a: Vec<String> = match r.runtime {
        Runtime::Claude => vec!["--model".into(), r.model.clone()],
        Runtime::Codex | Runtime::Kimi => vec!["-m".into(), r.model.clone()],
        Runtime::Agy => vec!["--model".into(), agy_model(&r.model, e)],
    };
    if let Some(e) = e {
        match r.runtime {
            Runtime::Codex => a.extend(["-c".into(), format!("model_reasoning_effort={e}")]),
            Runtime::Claude | Runtime::Agy => a.extend(["--effort".into(), e.to_string()]),
            Runtime::Kimi => {}
        }
    }
    a
}

/// Model overrides passed through environment variables instead of command-line flags.
pub fn model_env(r: &Resolved) -> Option<(&'static str, &str)> {
    let effort = r.effort.as_deref()?;
    (r.runtime == Runtime::Kimi).then_some(("KIMI_MODEL_THINKING_EFFORT", effort))
}

/// The Codex permission profile a turn runs under ([`codex_profile`]).
pub const CODEX_PROFILE: &str = "hgl_task";

/// The `-c` overrides that select [`CODEX_PROFILE`]: the whole disk readable, `writable`
/// (the task directory and the clone) writable, and the network on.
///
/// A named profile, not `sandbox_mode = "workspace-write"` with
/// `sandbox_workspace_write.writable_roots`: that legacy policy makes the `.git` of every
/// writable root read-only and, where `.git` is a `gitdir:` pointer (a worktree), its target
/// too. A task's `src/.git` points into the clone's `worktrees/`, so `index.lock` could not
/// be created even with the clone writable (hgl-ai#29, codex-cli 0.172.0). A profile's
/// paths are taken as given. `exec resume` honours it too, also for a session started
/// under the legacy policy. Shared by the bridge's turns and `doctor`'s probe of them.
pub fn codex_profile(writable: &[PathBuf]) -> Vec<String> {
    let mut fs = vec![format!("{}=\"read\"", toml_str(":root"))];
    fs.extend(
        writable
            .iter()
            .map(|p| format!("{}=\"write\"", toml_str(&p.to_string_lossy()))),
    );
    vec![
        format!("default_permissions={}", toml_str(CODEX_PROFILE)),
        format!(
            "permissions.{CODEX_PROFILE}.filesystem={{{}}}",
            fs.join(",")
        ),
        format!("permissions.{CODEX_PROFILE}.network.enabled=true"),
    ]
}

/// A TOML basic string.
fn toml_str(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\t' => o.push_str("\\t"),
            '\r' => o.push_str("\\r"),
            c if c.is_control() => o.push_str(&format!("\\u{:04X}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

impl Config {
    /// `[forge_install]` resolved against the shared forge profiles (hgl-ai#847): the profile it
    /// serves gives the owner and the address, and the repositories are those of `[github] repos`
    /// that resolve to that profile (all of them with no `[forge]`, as the legacy inventory).
    /// `Ok(None)` when this host installs no forge.
    pub fn resolve_forge_install(&self) -> Result<Option<forge_install::ForgeInstall>> {
        let Some(f) = &self.forge_install else {
            return Ok(None);
        };
        if f.repos
            .iter()
            .any(|repo| repo.eq_ignore_ascii_case(&self.github.tap.repo))
        {
            return Err(ConfigError::Invalid(
                "forge_install.repos: the tap is a publication target only".into(),
            ));
        }
        let target = match (&f.profile, &self.forge) {
            (Some(id), Some(_)) => {
                let p = self.resolve_forge_profile(id)?;
                if p.provider != forge::ForgeProvider::Forgejo {
                    return Err(ConfigError::Invalid(format!(
                        "forge_install.profile: {id} is a {} profile; the install makes a Forgejo",
                        p.provider.as_str()
                    )));
                }
                let mut repos = Vec::new();
                let mut clone_urls = std::collections::BTreeMap::new();
                for repo in &self.github.repos {
                    let r = self.resolve_forge_repo(repo)?;
                    if r.profile_id != *id {
                        continue;
                    }
                    if r.owner != p.owner {
                        return Err(ConfigError::Invalid(format!(
                            "forge.repos.{repo}: owner {} differs from profile {id}'s {}; one installation serves one owner",
                            r.owner, p.owner
                        )));
                    }
                    clone_urls.insert(repo.clone(), r.clone_url.clone());
                    repos.push(repo.clone());
                }
                forge_install::InstallTarget {
                    owner: p.owner,
                    web_base: p.web_base,
                    api_base: p.api_base,
                    clone_urls,
                    repos,
                    bounded: true,
                }
            }
            (Some(id), None) => {
                return Err(ConfigError::Invalid(format!(
                    "forge_install.profile {id} needs a [forge] table"
                )));
            }
            (None, Some(_)) => {
                return Err(ConfigError::Invalid(
                    "[forge] is configured: set forge_install.profile to the profile this installation serves".into(),
                ));
            }
            (None, None) => forge_install::InstallTarget {
                owner: self.github.owner.clone(),
                repos: self.github.repos.clone(),
                ..forge_install::InstallTarget::default()
            },
        };
        f.resolve(&target).map(Some).map_err(ConfigError::Invalid)
    }

    /// [`Config::resolve_forge_install`], or `None` when there is none or it does not resolve.
    pub fn forge_install_resolved(&self) -> Option<forge_install::ForgeInstall> {
        self.resolve_forge_install().ok().flatten()
    }

    /// A fresh configuration for `host` with defaults everywhere else.
    pub fn new(host: impl Into<String>) -> Self {
        Config {
            host: host.into(),
            host_keys: None,
            hub_deploy: None,
            single_user: None,
            hub: Hub::default(),
            egress: Default::default(),
            paths: Paths::default(),
            limits: Limits::default(),
            power: Power::default(),
            github: Github::default(),
            forge: None,
            release: None,
            precheck: Precheck::default(),
            models: BTreeMap::new(),
            profile: BTreeMap::new(),
            seats: Vec::new(),
            controller: Default::default(),
            screen: None,
            server: None,
            owner: Owner::default(),
            fleet: Fleet::default(),
            turns: Turns::default(),
            console: None,
            slack: None,
            forge_install: None,
            usage: usage::Usage::default(),
            server_user: None,
            builder: Builder::default(),
            bridge: Bridge::default(),
            lan: lan::Lan::default(),
            scheduler: Scheduler::default(),
        }
    }

    /// The explicit config file, otherwise the account's XDG configuration directory.
    pub fn default_path() -> Result<PathBuf> {
        if let Some(p) = std::env::var_os("HGL_AI_CONFIG") {
            return Ok(PathBuf::from(p));
        }
        Ok(Self::account_config_dir()?.join("config.toml"))
    }

    /// The account directory, independent of --config and HGL_AI_CONFIG.
    pub fn account_config_dir() -> Result<PathBuf> {
        let path = AccountPaths::current().config_dir(&home().unwrap_or_default());
        if !path.is_absolute() {
            return Err(ConfigError::NoHome);
        }
        Ok(path)
    }

    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.into(),
            source,
        })?;
        Self::parse_at(&text, path, &AccountPaths::current())
    }

    /// Resolve omitted sections for the account reading this file. An explicitly stored
    /// path, including an older installation's home-relative path, remains authoritative.
    pub fn parse_at(text: &str, path: &Path, account: &AccountPaths) -> Result<Self> {
        let invalid = |source| ConfigError::Parse {
            path: path.into(),
            source,
        };
        let table: toml::Table = toml::from_str(text).map_err(invalid)?;
        let default_hub = !table.contains_key("hub");
        let default_paths = !table.contains_key("paths");
        let mut cfg: Self = table.try_into().map_err(invalid)?;
        if default_hub {
            cfg.hub.token_file = path.with_file_name("hub.token").display().to_string();
        }
        if default_paths {
            cfg.paths.data_dir = account.data_dir(Path::new("~")).display().to_string();
        }
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validate and serialize, omitting legacy defaults that a named profile replaces.
    pub fn to_toml(&self) -> Result<String> {
        self.validate()?;
        let mut output = self.clone();
        if output.forge.is_some() {
            if !output.github.legacy_presence.owner && output.github.owner == default_legacy_owner()
            {
                output.github.owner.clear();
            }
            if !output.github.legacy_presence.clone_url
                && output.github.clone_url == default_clone_url()
            {
                output.github.clone_url.clear();
            }
        }
        toml::to_string_pretty(&output).map_err(|e| ConfigError::Invalid(e.to_string()))
    }

    /// Write atomically (temporary file, then rename), creating the directory.
    pub fn save(&self, path: &Path) -> Result<()> {
        let text = self.to_toml()?;
        let w = |source| ConfigError::Write {
            path: path.into(),
            source,
        };
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(w)?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text).map_err(w)?;
        std::fs::rename(&tmp, path).map_err(w)
    }

    /// A host that hosts the hub, a server user or the controller, or is configured
    /// as a main node (`power.main_node`).
    pub fn main_node(&self) -> bool {
        self.power.main_node
            || self.server.is_some()
            || self.server_user.is_some()
            || self.seats.iter().any(|s| s.role == Role::Controller)
    }

    pub fn node_policy(&self) -> hgl_ai_proto::NodePolicy {
        hgl_ai_proto::NodePolicy {
            main_node: self.main_node(),
            can_sleep: self.power.can_sleep,
            portable: self.power.portable,
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.controller.validate()?;
        if let Some(deploy) = &self.hub_deploy
            && !deploy.valid_pins()
        {
            return Err(ConfigError::Invalid(
                "hub_deploy requires a builder user NKey and a dedicated bridge service NKey"
                    .into(),
            ));
        }
        if let Some(keys) = &self.host_keys {
            for public in keys.install.iter().chain(&keys.restart) {
                if !public.starts_with('U')
                    || !nkeys::KeyPair::from_public_key(public).is_ok_and(|key| {
                        key.key_pair_type() == nkeys::KeyPairType::User
                            && key.public_key() == *public
                    })
                {
                    return Err(ConfigError::Invalid(
                        "host_keys: expected public user NKeys".into(),
                    ));
                }
            }
            if keys.install.iter().any(|key| keys.restart.contains(key)) {
                return Err(ConfigError::Invalid(
                    "host_keys: install and restart must use separate keys".into(),
                ));
            }
        }
        self.power.grace()?;
        for (i, rule) in self.bridge.retry.iter().enumerate() {
            if !(1..=10).contains(&rule.count) {
                return Err(ConfigError::Invalid(format!(
                    "bridge.retry[{i}].count: 1 to 10 retries"
                )));
            }
            match parse_duration(&rule.wait) {
                Some(wait) if !wait.is_zero() && wait <= Duration::from_secs(3600) => {}
                _ => {
                    return Err(ConfigError::Invalid(format!(
                        "bridge.retry[{i}].wait: a duration above zero and at most 1h"
                    )));
                }
            }
        }
        let mut causes = std::collections::BTreeSet::new();
        for rule in &self.bridge.retry {
            if !causes.insert(rule.cause) {
                return Err(ConfigError::Invalid(
                    "bridge.retry: one rule per cause".into(),
                ));
            }
        }
        if self.node_policy().main_node && self.power.can_sleep {
            return Err(ConfigError::Invalid(
                "main node cannot declare power.can_sleep".into(),
            ));
        }
        let label_ok = !self.host.is_empty()
            && self.host.len() <= 32
            && self
                .host
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
            && !self.host.starts_with('-');
        if !label_ok {
            return Err(ConfigError::Invalid(format!(
                "host label {:?}: use [a-z0-9-], at most 32",
                self.host
            )));
        }
        // The bridge's notes about the host are sent from its label.
        if matches!(
            self.host.as_str(),
            hgl_ai_proto::BROADCAST | hgl_ai_proto::SCREEN
        ) {
            return Err(ConfigError::Invalid(format!(
                "host label `{}` is reserved by the protocol",
                self.host
            )));
        }
        for (name, profile) in &self.profile {
            if name.parse::<Family>().is_err() || !login::supported(profile.runtime) {
                return Err(ConfigError::Invalid(format!(
                    "invalid profile name or runtime: {name}; a profile's runtime is claude or codex (agy: hgl-ai#2453)"
                )));
            }
            if profile.runtime == Runtime::Codex {
                match &profile.config_dir {
                    Some(path)
                        if !path.trim().is_empty()
                            && profile.env_file.is_none()
                            && profile.oauth_token_file.is_none()
                            && profile.family.is_none_or(|f| f == Family::Gpt) => {}
                    _ => {
                        return Err(ConfigError::Invalid(format!(
                            "profile {name}: a codex profile needs config_dir alone (no env_file or oauth_token_file) and family gpt or none"
                        )));
                    }
                }
            }
            match (&profile.env_file, &profile.config_dir, &profile.oauth_token_file) {
                _ if profile.runtime == Runtime::Codex => {}
                (Some(path), None, None) if !path.trim().is_empty() && profile.family.is_some() => {},
                (None, Some(path), None) | (None, None, Some(path)) if !path.trim().is_empty() && profile.family.is_none_or(|f| f == Family::Claude) => {},
                _ => return Err(ConfigError::Invalid("profile requires exactly one valid env_file, config_dir or oauth_token_file and a matching family".into())),
            }
            if profile.rotation_limit.is_some() && profile.config_dir.is_none() {
                return Err(ConfigError::Invalid(format!(
                    "profile {name}.rotation_limit requires a config_dir login profile; use config_dir or remove rotation_limit (env_file and oauth_token_file profiles are not collected for usage)"
                )));
            }
            if profile
                .rotation_limit
                .is_some_and(|p| !(1..=100).contains(&p))
            {
                return Err(ConfigError::Invalid(
                    "profile.rotation_limit must be between 1 and 100".into(),
                ));
            }
        }
        self.fleet.validate().map_err(ConfigError::Invalid)?;
        if let Some(release) = &self.release {
            release.validate().map_err(ConfigError::Invalid)?;
            let tap = &self.github.tap.repo;
            if release.repos.contains_key(tap) {
                return Err(ConfigError::Invalid(format!(
                    "release.repos.{tap}: the tap is a publication target only"
                )));
            }
            for (repo, mapping) in &release.repos {
                if let Some((path, _)) = mapping.pins.iter().find(|(_, target)| *target == tap) {
                    return Err(ConfigError::Invalid(format!(
                        "release.repos.{repo}.pins.{path}: the tap is a publication target only"
                    )));
                }
            }
            if let Some(profile_id) = &release.profile {
                let exists = self
                    .forge
                    .as_ref()
                    .is_some_and(|f| f.profiles.contains_key(profile_id));
                if !exists {
                    return Err(ConfigError::Invalid(format!(
                        "release.profile references unknown forge profile {profile_id:?}"
                    )));
                }
            }
            if let Some(forge) = &self.forge {
                for profile_id in release.credentials.keys() {
                    if !forge.profiles.contains_key(profile_id) {
                        return Err(ConfigError::Invalid(format!(
                            "release.credentials.{profile_id} references unknown forge profile {profile_id:?}"
                        )));
                    }
                }
            }
        }
        self.turns.validate().map_err(ConfigError::Invalid)?;
        self.scheduler.validate()?;
        fleet::check_head(self).map_err(ConfigError::Invalid)?;
        let mut seen = std::collections::BTreeSet::new();
        for s in &self.seats {
            if s.name.is_reserved() {
                return Err(ConfigError::Invalid(format!(
                    "seat name `{}` is reserved by the protocol",
                    s.name
                )));
            }
            if hgl_ai_proto::build::is_build_address(&s.name) {
                return Err(ConfigError::Invalid(format!(
                    "a seat cannot be named `{}`: `builder-*` and `r-*` are builders' and builds' addresses",
                    s.name
                )));
            }
            if s.headless && s.role != Role::Controller {
                return Err(ConfigError::Invalid(format!(
                    "seat {}: `headless` is for a controller; the bridge serves every other seat",
                    s.name
                )));
            }
            if !seen.insert(s.name.clone()) {
                return Err(ConfigError::Invalid(format!(
                    "seat {} appears twice",
                    s.name
                )));
            }
            if s.qualities.len() > fleet::MAX_ROWS {
                return Err(ConfigError::Invalid(format!(
                    "seat {}: at most {} qualities",
                    s.name,
                    fleet::MAX_ROWS
                )));
            }
            for q in &s.qualities {
                if q.trim().is_empty()
                    || q.len() > fleet::MAX_TEXT
                    || q.chars().any(char::is_control)
                {
                    return Err(ConfigError::Invalid(format!(
                        "seat {}: each quality is one line of at most {} bytes",
                        s.name,
                        fleet::MAX_TEXT
                    )));
                }
            }
            for b in std::iter::once(&s.binding).chain(&s.fallback) {
                self.resolve(b)
                    .map_err(|e| ConfigError::Invalid(format!("seat {}: {e}", s.name)))?;
            }
        }
        if let Some(policy) = &self.single_user {
            if policy.sleep_capable && self.main_node() {
                return Err(ConfigError::Invalid(
                    "a hub or controller Mac must stay awake".into(),
                ));
            }
            let bot = &policy.fleet_bot;
            let legacy_owner_selected = self.forge.is_none()
                || self.github.legacy_presence.owner
                || self.github.owner != default_legacy_owner();
            let bot_is_owner = (legacy_owner_selected
                && !self.github.owner.is_empty()
                && bot.eq_ignore_ascii_case(&self.github.owner))
                || self
                    .resolve_forge_repos()?
                    .values()
                    .any(|repo| bot.eq_ignore_ascii_case(&repo.owner));
            if bot.is_empty()
                || bot.len() > 39
                || !bot.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                || bot_is_owner
                || !self
                    .github
                    .note_authors
                    .iter()
                    .any(|s| s.eq_ignore_ascii_case(bot))
            {
                return Err(ConfigError::Invalid(
                    "configure a separate fleet bot in github.note_authors".into(),
                ));
            }
            if self.github.repos.is_empty()
                || self.github.repos.iter().any(|r| {
                    r == "."
                        || r == ".."
                        || r.is_empty()
                        || r.len() > 100
                        || !r
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                })
            {
                return Err(ConfigError::Invalid(
                    "configure a list of bare fleet repository names".into(),
                ));
            }
            policy.signing_keys()?;
            for b in self
                .seats
                .iter()
                .flat_map(|s| std::iter::once(&s.binding).chain(&s.fallback))
                .chain(self.screen.iter().flat_map(|s| &s.bindings))
            {
                if b.runtime == Runtime::Agy
                    && self.resolve(b).map_err(ConfigError::Invalid)?.family != Family::Gemini
                {
                    return Err(ConfigError::Invalid(
                        "single-user agy requires Gemini".into(),
                    ));
                }
            }
        }
        let mut precheck = std::collections::BTreeSet::new();
        for (name, binding) in &self.precheck.bindings {
            if name.is_reserved() || seen.contains(name) {
                return Err(ConfigError::Invalid(format!(
                    "precheck.bindings: {name} is a reserved name or a configured seat"
                )));
            }
            if binding.profile.is_some() {
                return Err(ConfigError::Invalid(
                    "providers are only supported for seats".into(),
                ));
            }
            self.resolve(binding).map_err(ConfigError::Invalid)?;
        }
        for name in &self.precheck.models {
            if self
                .seats
                .iter()
                .any(|s| &s.name == name && s.binding.profile.is_some())
            {
                return Err(ConfigError::Invalid(
                    "provider seats cannot be used for precheck".into(),
                ));
            }
            if !(seen.contains(name) || self.precheck.bindings.contains_key(name))
                || !precheck.insert(name)
            {
                return Err(ConfigError::Invalid(format!(
                    "precheck.models: {name} must name a configured binding or seat once"
                )));
            }
        }
        if self
            .precheck
            .credential_file
            .as_ref()
            .is_some_and(|path| path.trim().is_empty() || self.precheck.models.is_empty())
        {
            return Err(ConfigError::Invalid(
                "precheck needs a credential file and at least one model".into(),
            ));
        }
        self.controller()?;
        if let Some(path) = &self.bridge.review_recipe_credential
            && (path.trim().is_empty()
                || self.bridge.review_recipe_assigners.is_empty()
                || self.bridge.review_recipe_assigners.iter().any(|public| {
                    nkeys::KeyPair::from_public_key(public)
                        .map_or(true, |key| key.key_pair_type() != nkeys::KeyPairType::User)
                }))
        {
            return Err(ConfigError::Invalid(
                "bridge review imports need a credential file and trusted assigner public NKeys"
                    .into(),
            ));
        }
        if self
            .github
            .screen_intake
            .as_ref()
            .is_some_and(|s| !s.is_screen())
        {
            return Err(ConfigError::Invalid(
                "github.screen_intake: expected `screen`".into(),
            ));
        }
        if let Some(screen) = &self.screen {
            if screen.credential_file.trim().is_empty() || screen.bindings.is_empty() {
                return Err(ConfigError::Invalid(
                    "screen needs a credential file and at least one binding".into(),
                ));
            }
            for binding in &screen.bindings {
                if binding.profile.is_some() {
                    return Err(ConfigError::Invalid(
                        "providers are only supported for seats".into(),
                    ));
                }
                self.resolve(binding).map_err(ConfigError::Invalid)?;
            }
        }
        self.github
            .validate_repo_names()
            .map_err(ConfigError::Invalid)?;
        self.validate_forge()?;
        github::validate_pins(&self.github.pins).map_err(ConfigError::Invalid)?;
        github::validate_gates(&self.github.gate, &self.github.spec_repos)
            .map_err(ConfigError::Invalid)?;
        if self.limits.turn_cpus == Some(0) {
            return Err(ConfigError::Invalid(
                "limits.turn_cpus must be at least 1; leave it out for no limit".into(),
            ));
        }
        for (key, value, zero) in [
            ("cap_recheck", &self.limits.cap_recheck, false),
            ("cap_report_every", &self.limits.cap_report_every, false),
            ("cap_patience", &self.limits.cap_patience, true),
            ("cap_slice_wait", &self.limits.cap_slice_wait, true),
        ] {
            let Some(text) = value else { continue };
            if !parse_duration(text).is_some_and(|d| zero || !d.is_zero()) {
                let kind = if zero {
                    "duration"
                } else {
                    "positive duration"
                };
                return Err(ConfigError::Invalid(format!(
                    "limits.{key} {text:?}: expected a {kind}"
                )));
            }
        }
        // The reclaim pass runs dry first (hgl-ai#538): `on` is a later change.
        if self.limits.reclaim == Reclaim::On {
            return Err(ConfigError::Invalid(
                "limits.reclaim: \"on\" is not accepted yet; \"dry-run\" or \"off\" (hgl-ai#538)"
                    .into(),
            ));
        }
        if !parse_duration(&self.github.controller_inbox_overdue).is_some_and(|d| !d.is_zero()) {
            return Err(ConfigError::Invalid(
                "github.controller_inbox_overdue: expected a positive duration".into(),
            ));
        }
        if let Some(c) = &self.console {
            c.validate().map_err(ConfigError::Invalid)?;
        }
        if let Some(s) = &self.slack {
            s.validate().map_err(ConfigError::Invalid)?;
        }
        if let Some(f) = &self.forge_install {
            f.validate().map_err(ConfigError::Invalid)?;
            self.resolve_forge_install()?;
        }
        self.usage.validate().map_err(ConfigError::Invalid)?;
        builder::validate(&self.builder, &self.host).map_err(ConfigError::Invalid)?;
        if self
            .server
            .as_ref()
            .is_some_and(|s| s.port == 0 || s.websocket_port == Some(0))
        {
            return Err(ConfigError::Invalid("server ports must be nonzero".into()));
        }
        self.egress.validate().map_err(ConfigError::Invalid)?;
        self.lan.validate().map_err(ConfigError::Invalid)?;
        for d in [
            &self.limits.stale_after,
            &self.limits.turn_timeout,
            &self.limits.failover_cooldown,
            &self.limits.disk_alert_every,
            &self.precheck.bot_wait,
            &self.github.coord_interval,
            &self.github.release.timeout,
        ] {
            parse_duration(d).ok_or_else(|| ConfigError::Invalid(format!("duration {d:?}")))?;
        }
        if let Some(soft) = &self.limits.turn_soft_timeout {
            let at = parse_duration(soft)
                .ok_or_else(|| ConfigError::Invalid(format!("duration {soft:?}")))?;
            if at.is_zero() || at >= self.turn_timeout() {
                return Err(ConfigError::Invalid(format!(
                    "limits.turn_soft_timeout {soft:?}: longer than zero and shorter than limits.turn_timeout {:?}",
                    self.limits.turn_timeout
                )));
            }
        }
        Ok(())
    }

    /// Deployment values this binary's checks need but the file does not set
    /// (hgl-ai#942). Schema fields stay additive with defaults, so a host can run an
    /// old configuration beside a new binary; `hgl-ai doctor` and
    /// `hgl-ai config check` report each missing value instead of a parse failure.
    pub fn missing_deployment_values(&self) -> Vec<MissingDeployment> {
        let mut out = Vec::new();
        if let Some(slack) = &self.slack
            && slack.api_base.is_none()
        {
            out.push(MissingDeployment {
                name: "slack api_base".into(),
                detail: "missing [slack] api_base: a deployment value the Slack adapter needs"
                    .into(),
                fix: "add `api_base` to [slack] (examples/hgl-host.toml)".into(),
            });
        }
        if self.seat_uses_runtime(Runtime::Kimi) && self.usage.kimi.is_none() {
            out.push(MissingDeployment {
                name: "usage.kimi".into(),
                detail: "a Kimi seat needs [usage.kimi]; without it the bridge reports the seat not signed in and its turns dead-letter"
                    .into(),
                fix: "add [usage.kimi] (managed, default_region and regions) from examples/hgl-host.toml"
                    .into(),
            });
        }
        out
    }

    /// Resolve a binding to one model (docs/design.md §3).
    pub fn resolve(&self, b: &Binding) -> std::result::Result<Resolved, String> {
        let provider = match &b.profile {
            Some(name) => {
                if name.parse::<Family>().is_err() {
                    return Err("invalid provider name".into());
                }
                let p = self
                    .profile
                    .get(name)
                    .ok_or_else(|| "unknown provider".to_string())?;
                if b.runtime != p.runtime {
                    return Err(format!(
                        "profile {name} requires its configured {} runtime",
                        p.runtime
                    ));
                }
                if b.family
                    .is_some_and(|f| f != p.family.unwrap_or(native_family(p.runtime)))
                {
                    return Err("binding family differs from provider".into());
                }
                Some(p)
            }
            None => None,
        };
        let requested_family = provider.and_then(|p| p.family).or(b.family);
        let (family, model) = match (&b.model, requested_family, b.tier) {
            (Some(m), f, None) => {
                // An endpoint provider can map a native-looking alias to a different
                // family; a login profile runs the native CLI and keeps its pin checks.
                let known = if provider.is_some_and(|p| p.env_file.is_some()) {
                    None
                } else if b.runtime == Runtime::Agy {
                    // Resolve the launched slug once. A shared exact match
                    // must not fall back to a different family's base pin.
                    self.pinned_family(&agy_model(m, b.effort.as_deref()))
                } else {
                    self.pinned_family(m)
                };
                if let (Some(requested), Some(actual)) = (f, known)
                    && requested != actual
                {
                    return Err(format!(
                        "pinned model belongs to {actual}, conflicting with family {requested}"
                    ));
                }
                let family = f
                    .or(known)
                    .or_else(|| self.family_of(m))
                    .unwrap_or(native_family(b.runtime));
                (family, m.clone())
            }
            (None, f, Some(t)) => {
                let f = f.unwrap_or(native_family(b.runtime));
                let tm = self
                    .models
                    .get(&f)
                    .ok_or_else(|| format!("no [models.{f}] table"))?;
                (f, tm.get(t).to_string())
            }
            (Some(_), _, Some(_)) => return Err("give `model` or `tier`, not both".into()),
            (None, _, None) => return Err("give `model` or `tier`".into()),
        };
        if provider.is_none_or(|p| p.env_file.is_none()) && !runtime_supports(b.runtime, family) {
            return Err(format!("runtime {} cannot run a {family} model", b.runtime));
        }
        if b.runtime == Runtime::Kimi && b.effort.as_deref().is_some_and(|e| !EFFORTS.contains(&e))
        {
            return Err("Kimi effort must be low, medium, high, xhigh or max".into());
        }
        Ok(Resolved {
            runtime: b.runtime,
            profile: b.profile.clone(),
            family,
            model,
            effort: b.effort.clone(),
        })
    }

    /// Only an unambiguous table entry (possibly with a runtime effort
    /// suffix) can contradict an explicit pin. Prefer an exact match.
    fn pinned_family(&self, slug: &str) -> Option<Family> {
        let base = slug
            .rsplit_once('-')
            .and_then(|(name, effort)| EFFORTS.contains(&effort).then_some(name));
        for name in std::iter::once(slug).chain(base) {
            let mut matches = self.models.iter().filter(|(_, t)| {
                [&t.frontier, &t.balanced, &t.fast]
                    .iter()
                    .any(|m| m.as_str() == name)
            });
            if let Some((family, _)) = matches.next() {
                return matches.next().is_none().then_some(*family);
            }
        }
        None
    }

    /// The family whose `[models]` table names this slug, if any.
    pub fn family_of(&self, slug: &str) -> Option<Family> {
        self.models
            .iter()
            .find(|(_, t)| {
                [&t.frontier, &t.balanced, &t.fast]
                    .iter()
                    .any(|m| slug == m.as_str() || slug.starts_with(&format!("{m}-")))
            })
            .map(|(f, _)| *f)
    }

    /// Seats served by the installed bridge when no explicit seat was requested.
    pub fn default_bridge_seats(&self) -> impl Iterator<Item = &SeatConfig> {
        self.seats
            .iter()
            .filter(|s| s.role != Role::Controller || s.headless)
    }

    pub fn seat(&self, name: &str) -> Option<&SeatConfig> {
        self.seats.iter().find(|s| s.name.as_str() == name)
    }

    /// A local seat can use this runtime as its primary or a fallback.
    pub fn seat_uses_runtime(&self, rt: Runtime) -> bool {
        self.seats
            .iter()
            .any(|s| s.runtimes().any(|runtime| runtime == rt))
    }

    /// The controller's seat, `[github] controller` (default `controller`).
    pub fn controller(&self) -> Result<Seat> {
        let invalid = |why: String| ConfigError::Invalid(format!("github.controller: {why}"));
        let s = Seat::new(self.github.controller.clone()).map_err(|e| invalid(e.to_string()))?;
        if s.is_reserved() {
            return Err(invalid(format!("`{s}` is reserved by the protocol")));
        }
        Ok(s)
    }

    /// Repositories with a landing train: listed, with `[github.gate.<repo>] train = true`
    /// (a specification repository also needs `owner_bar`, checked by `validate`). The same
    /// rule as the train's own `Settings::train_allowed`.
    pub fn train_repos(&self) -> Vec<&str> {
        let g = &self.github;
        g.repos
            .iter()
            .map(String::as_str)
            .filter(|repo| g.gate.get(*repo).is_some_and(|gate| gate.train))
            .collect()
    }

    pub fn precheck_binding(&self, name: &Seat) -> Result<Resolved> {
        let binding = self
            .precheck
            .bindings
            .get(name)
            .or_else(|| self.seat(name.as_str()).map(|seat| &seat.binding))
            .ok_or_else(|| ConfigError::Invalid("unknown precheck model binding".into()))?;
        let binding = self.resolve(binding).map_err(ConfigError::Invalid)?;
        if binding.runtime == Runtime::Kimi {
            return Err(ConfigError::Invalid(format!(
                "precheck.models: {name} uses Kimi, whose print mode enables tools"
            )));
        }
        Ok(binding)
    }

    /// Whose original inbox subjects the shadow screen receives.
    pub fn screen_controller(&self) -> Result<Option<Seat>> {
        self.github
            .screen_intake
            .as_ref()
            .map(|_| self.controller())
            .transpose()
    }

    pub fn controller_inbox_overdue(&self) -> Duration {
        parse_duration(&self.github.controller_inbox_overdue).expect("validated")
    }

    pub fn work_root(&self) -> Result<PathBuf> {
        expand(&self.paths.work_root)
    }
    pub fn data_dir(&self) -> Result<PathBuf> {
        expand(&self.paths.data_dir)
    }
    /// Where worktree snapshot bundles are staged: `[builder] snapshot_dir`, else
    /// `<work_root>/snapshots` (hgl-ai#1926).
    pub fn snapshot_dir(&self) -> Result<PathBuf> {
        match &self.builder.snapshot_dir {
            Some(dir) => Ok(PathBuf::from(dir)),
            None => Ok(self.work_root()?.join("snapshots")),
        }
    }
    /// The hub credential this process connects with: `HGL_AI_HUB_CREDENTIAL` when set (the
    /// coordinator and console services each get their own hub user), else `hub.token_file`.
    pub fn token_file(&self) -> Result<PathBuf> {
        Self::credential_override()?.map_or_else(|| expand(&self.hub.token_file), Ok)
    }

    pub fn credential_override() -> Result<Option<PathBuf>> {
        credential_override().as_deref().map(expand).transpose()
    }
    /// `<data_dir>/console`: the console's passkeys and cookie key.
    pub fn console_dir(&self) -> Result<PathBuf> {
        Ok(self.data_dir()?.join("console"))
    }
    /// `<data_dir>/seats/<seat>.lock`: exclusively `flock`ed by whoever serves the seat,
    /// the bridge or an interactive session, never both.
    pub fn seat_lock_path(&self, seat: &Seat) -> Result<PathBuf> {
        Ok(self.data_dir()?.join("seats").join(format!("{seat}.lock")))
    }
    pub fn stale_after(&self) -> Duration {
        parse_duration(&self.limits.stale_after).expect("validated")
    }
    pub fn turn_timeout(&self) -> Duration {
        parse_duration(&self.limits.turn_timeout).expect("validated")
    }
    pub fn turn_soft_timeout(&self) -> Option<Duration> {
        let soft = self.limits.turn_soft_timeout.as_ref()?;
        Some(parse_duration(soft).expect("validated"))
    }
    pub fn disk_alert_every(&self) -> Duration {
        parse_duration(&self.limits.disk_alert_every).expect("validated")
    }
    pub fn failover_cooldown(&self) -> Duration {
        parse_duration(&self.limits.failover_cooldown).expect("validated")
    }
}

fn home() -> Result<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or(ConfigError::NoHome)
}

/// Expand a leading `~/` (or a lone `~`) to `$HOME`.
pub fn expand(p: &str) -> Result<PathBuf> {
    if p == "~" {
        return home();
    }
    match p.strip_prefix("~/") {
        Some(rest) => Ok(home()?.join(rest)),
        None => Ok(PathBuf::from(p)),
    }
}

/// `30s`, `90m`, `2h`, `3d`; a bare number is seconds.
pub fn parse_duration(s: &str) -> Option<Duration> {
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
    Some(Duration::from_secs(n.checked_mul(mult)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deploy_requires_two_distinct_public_daemon_keys() {
        let mut cfg = Config::new("lab");
        let builder = nkeys::KeyPair::new_user();
        cfg.hub_deploy = Some(HubDeploy {
            builder_key: builder.public_key(),
            bridge_key: nkeys::KeyPair::new_service().public_key(),
            lander: false,
            slack: false,
        });
        cfg.validate().unwrap();
        for bad in [
            nkeys::KeyPair::new_user().public_key(),
            builder.public_key(),
            builder.seed().unwrap(),
            nkeys::KeyPair::new_account().public_key(),
            String::new(),
        ] {
            cfg.hub_deploy.as_mut().unwrap().bridge_key = bad;
            assert!(
                cfg.validate()
                    .unwrap_err()
                    .to_string()
                    .contains("hub_deploy")
            );
        }
    }

    #[test]
    fn host_keys_must_be_public_user_keys_on_only_one_list() {
        let mut cfg = Config::new("alpha");
        let user = nkeys::KeyPair::new_user();
        let valid = hgl_ai_proto::host::HostKeys {
            install: vec![user.public_key()],
            restart: vec![nkeys::KeyPair::new_user().public_key()],
        };
        cfg.host_keys = Some(valid.clone());
        cfg.validate().unwrap();
        for bad in [
            "Ubroken".into(),
            user.seed().unwrap(),
            nkeys::KeyPair::new_account().public_key(),
        ] {
            for install in [false, true] {
                let mut keys = valid.clone();
                if install {
                    keys.install.push(bad.clone());
                } else {
                    keys.restart.push(bad.clone());
                }
                cfg.host_keys = Some(keys);
                let error = cfg.validate().unwrap_err().to_string();
                assert!(error.contains("host_keys") && !error.contains(&bad));
            }
        }
        cfg.host_keys = Some(valid);
        cfg.host_keys
            .as_mut()
            .unwrap()
            .restart
            .push(user.public_key());
        assert!(
            cfg.validate()
                .unwrap_err()
                .to_string()
                .contains("separate keys")
        );
    }

    const SAMPLE: &str = r#"
host = "build-1"

[hub]
url = "nats://hub:4222"
token_file = "~/.config/hgl-ai/hub.token"

[models.claude]
frontier = "claude-test-frontier"
balanced = "claude-test-balanced"
fast = "claude-test-fast"

[models.gpt]
frontier = "gpt-test-frontier"
balanced = "gpt-test-balanced"
fast = "gpt-test-fast"

[models.gemini]
frontier = "gemini-test-frontier"
balanced = "gemini-test-balanced"
fast = "gemini-test-fast"

[models.kimi]
frontier = "kimi-test/frontier"
balanced = "kimi-test/balanced"
fast = "kimi-test/fast"

[[seat]]
name = "w1"
role = "implementor"
runtime = "codex"
tier = "frontier"
effort = "high"
fallback = [{ runtime = "agy", family = "claude", tier = "frontier" }]

[[seat]]
name = "r1"
role = "reviewer"
runtime = "agy"
model = "claude-test-frontier-high"
"#;

    /// hgl-ai#1023 (R2, seats.md 6): the only retries are the written passing causes,
    /// each with its count and wait.
    #[test]
    fn bridge_retry_rules_are_written_per_cause_and_bounded() {
        let cfg: Config = toml::from_str(
            r#"
host = "build-1"
[[bridge.retry]]
cause = "network"
count = 2
wait = "30s"
[[bridge.retry]]
cause = "rate-limit"
count = 1
wait = "5m"
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        let network = cfg.bridge.retry_rule(RetryCause::Network).unwrap();
        assert_eq!(
            (network.count, network.wait()),
            (2, Duration::from_secs(30))
        );
        let rate = cfg.bridge.retry_rule(RetryCause::RateLimit).unwrap();
        assert_eq!((rate.count, rate.wait()), (1, Duration::from_secs(300)));
        assert!(cfg.bridge.retry_rule(RetryCause::Spawn).is_none());

        for (cause, count, wait) in [
            ("network", 0, "30s"),
            ("network", 11, "30s"),
            ("network", 1, "0s"),
            ("network", 1, "2h"),
            ("network", 1, "soon"),
            ("crash", 1, "30s"),
        ] {
            let text = format!(
                "host = \"build-1\"\n[[bridge.retry]]\ncause = \"{cause}\"\ncount = {count}\nwait = \"{wait}\"\n"
            );
            let parsed: std::result::Result<Config, _> = toml::from_str(&text);
            let ok = parsed.is_ok_and(|c| c.validate().is_ok());
            assert!(!ok, "{cause} {count} {wait}");
        }
        let duplicate: Config = toml::from_str(
            r#"
host = "build-1"
[[bridge.retry]]
cause = "network"
count = 1
wait = "30s"
[[bridge.retry]]
cause = "network"
count = 2
wait = "60s"
"#,
        )
        .unwrap();
        assert!(duplicate.validate().is_err(), "one rule per cause");
    }

    #[test]
    fn native_model_pins_must_match_their_known_family() {
        let mut c: Config = toml::from_str(SAMPLE).unwrap();
        let mut pin = c.seats[1].binding.clone();
        pin.family = Some(Family::Gemini);
        for model in ["claude-test-frontier", "claude-test-frontier-high"] {
            pin.model = Some(model.into());
            assert!(c.resolve(&pin).is_err());
            c.seats[0].fallback[0] = pin.clone();
            assert!(c.validate().is_err());
        }
        pin.model = Some("claude-test-frontier-experimental".into());
        assert_eq!(c.resolve(&pin).unwrap().family, Family::Gemini);

        // Exact names win over shorter prefixes. A name shared by two
        // tables leaves attribution to the explicit family.
        pin.model = Some("claude-test-frontier-high".into());
        c.models.get_mut(&Family::Gemini).unwrap().fast = pin.model.clone().unwrap();
        assert_eq!(c.resolve(&pin).unwrap().family, Family::Gemini);
        pin.family = Some(Family::Claude);
        assert!(c.resolve(&pin).is_err());
        c.models.get_mut(&Family::Claude).unwrap().fast = pin.model.clone().unwrap();
        assert_eq!(c.resolve(&pin).unwrap().family, Family::Claude);
    }

    #[test]
    fn shared_agy_launch_slug_keeps_explicit_family_in_both_spellings() {
        let mut c: Config = toml::from_str(SAMPLE).unwrap();
        c.models.get_mut(&Family::Claude).unwrap().fast = "example".into();
        for family in [Family::Gemini, Family::Gpt] {
            c.models.get_mut(&family).unwrap().fast = "example-high".into();
        }
        let mut pin = c.seats[1].binding.clone();
        pin.family = Some(Family::Gemini);
        for (slug, effort) in [("example-high", None), ("example", Some("high"))] {
            pin.model = Some(slug.into());
            pin.effort = effort.map(String::from);
            let resolved = c.resolve(&pin).unwrap();
            assert_eq!(resolved.family, Family::Gemini);
            assert_eq!(&model_args(&resolved)[..2], ["--model", "example-high"]);
        }
    }

    #[test]
    fn provider_binding_uses_profile_family() {
        let cfg: Config = toml::from_str(
            r#"
host = "test"
[models.claude]
frontier = "deepseek-flash[1m]"
balanced = "other"
fast = "fast"
[profile.deepseek]
runtime = "claude"
family = "deepseek"
env_file = "~/provider.env"
[[seat]]
name = "w1"
role = "implementor"
runtime = "claude"
profile = "deepseek"
model = "deepseek-flash[1m]"
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        let binding = &cfg.seats[0].binding;
        let resolved = cfg.resolve(binding).unwrap();
        assert_eq!(resolved.family.as_str(), "deepseek");
        assert_eq!(model_args(&resolved), ["--model", "deepseek-flash[1m]"]);
        assert_eq!(resolved.profile.as_deref(), Some("deepseek"));
        let mut mismatched = binding.clone();
        mismatched.family = Some(Family::Claude);
        assert!(cfg.resolve(&mismatched).is_err());
        mismatched.profile = Some("unknown".into());
        assert!(cfg.resolve(&mismatched).is_err());
    }

    #[test]
    fn unused_profiles_are_validated() {
        for profile in [
            "runtime = \"claude\"",
            "runtime = \"claude\"\nconfig_dir = \"/state\"\nfamily = \"gpt\"",
            "runtime = \"claude\"\nconfig_dir = \"/state\"\nenv_file = \"/env\"",
            "runtime = \"claude\"\noauth_token_file = \"/t\"\nconfig_dir = \"/state\"",
            "runtime = \"claude\"\noauth_token_file = \"/t\"\nenv_file = \"/env\"\nfamily = \"vendor\"",
            "runtime = \"claude\"\noauth_token_file = \"/t\"\nfamily = \"gpt\"",
            "runtime = \"claude\"\noauth_token_file = \" \"",
            "runtime = \"codex\"\nenv_file = \"/env\"\nfamily = \"vendor\"",
            "runtime = \"codex\"\nconfig_dir = \"/state\"\nfamily = \"claude\"",
            "runtime = \"codex\"\nconfig_dir = \"/state\"\noauth_token_file = \"/t\"",
            "runtime = \"codex\"\nconfig_dir = \" \"",
            "runtime = \"agy\"\nconfig_dir = \"/state\"",
            "runtime = \"kimi\"\nconfig_dir = \"/state\"",
        ] {
            let cfg: Config =
                toml::from_str(&format!("host = \"test\"\n[profile.example]\n{profile}\n"))
                    .unwrap();
            assert!(cfg.validate().is_err());
        }
    }

    #[test]
    fn codex_login_profile_binds_only_codex_seats() {
        let cfg: Config = toml::from_str(
            r#"
host = "test"
[profile.codex-b]
runtime = "codex"
config_dir = "~/.config/hgl-ai/logins/codex-b"
rotation_limit = 90
[[seat]]
name = "w1"
role = "implementor"
runtime = "codex"
profile = "codex-b"
model = "gpt-test"
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        let binding = &cfg.seats[0].binding;
        let resolved = cfg.resolve(binding).unwrap();
        assert_eq!(resolved.runtime, Runtime::Codex);
        assert_eq!(resolved.family, Family::Gpt);
        assert_eq!(resolved.profile.as_deref(), Some("codex-b"));
        let mut claude = binding.clone();
        claude.runtime = Runtime::Claude;
        assert!(cfg.resolve(&claude).is_err());
        let mut family = binding.clone();
        family.family = Some(Family::Claude);
        assert!(cfg.resolve(&family).is_err());
        // A login profile keeps the native pin checks: a model known only as Claude
        // is refused, with or without `family = "gpt"` on the profile.
        let mut pinned = cfg.clone();
        pinned.models.insert(
            Family::Claude,
            TierModels {
                frontier: "claude-only-pin".into(),
                balanced: "claude-only-balanced".into(),
                fast: "claude-only-fast".into(),
            },
        );
        let mut claude_pin = binding.clone();
        claude_pin.model = Some("claude-only-pin".into());
        assert!(pinned.resolve(&claude_pin).is_err());
        pinned.profile.get_mut("codex-b").unwrap().family = Some(Family::Gpt);
        assert!(pinned.resolve(&claude_pin).is_err());
        let mut native = claude_pin.clone();
        native.profile = None;
        assert!(pinned.resolve(&native).is_err());
    }

    #[test]
    fn profile_rotation_limit_is_optional_validated_and_round_trips() {
        let cfg: Config = toml::from_str(
            "host = \"test\"\n[profile.claude-e-hn]\nruntime = \"claude\"\nconfig_dir = \"/state\"\nrotation_limit = 85\n",
        )
        .unwrap();
        cfg.validate().unwrap();
        assert_eq!(cfg.profile["claude-e-hn"].rotation_limit, Some(85));
        assert!(cfg.to_toml().unwrap().contains("rotation_limit = 85"));
        for bad in [0, 101] {
            let cfg: Config = toml::from_str(&format!(
                "host = \"test\"\n[profile.example]\nruntime = \"claude\"\nconfig_dir = \"/state\"\nrotation_limit = {bad}\n"
            ))
            .unwrap();
            assert!(cfg.validate().is_err(), "{bad}");
        }
        let none: Config = toml::from_str(
            "host = \"test\"\n[profile.example]\nruntime = \"claude\"\nconfig_dir = \"/state\"\n",
        )
        .unwrap();
        none.validate().unwrap();
        assert_eq!(none.profile["example"].rotation_limit, None);
        assert!(!none.to_toml().unwrap().contains("rotation_limit"));
    }

    #[test]
    fn rotation_limit_requires_a_collected_config_dir_login() {
        for (kind, fields) in [
            ("oauth", "oauth_token_file = \"/state/token\"\n"),
            ("env", "family = \"vendor\"\nenv_file = \"/state/env\"\n"),
        ] {
            let cfg: Config = toml::from_str(&format!(
                "host = \"test\"\n[profile.example]\nruntime = \"claude\"\n{fields}rotation_limit = 85\n"
            ))
            .unwrap();
            let err = cfg.validate().unwrap_err().to_string();
            assert!(
                err.contains("rotation_limit") && err.contains("config_dir"),
                "{kind}: {err}"
            );
        }
        let cfg: Config = toml::from_str(
            "host = \"test\"\n[profile.example]\nruntime = \"claude\"\nconfig_dir = \"/state\"\nrotation_limit = 85\n",
        )
        .unwrap();
        cfg.validate().unwrap();
    }

    #[test]
    fn parse_and_resolve() {
        let c: Config = toml::from_str(SAMPLE).unwrap();
        c.validate().unwrap();
        assert_eq!(c.paths, Paths::default());
        let w1 = c.seat("w1").unwrap();
        let r = c.resolve(&w1.binding).unwrap();
        assert_eq!(
            (r.family, r.model.as_str()),
            (Family::Gpt, "gpt-test-frontier")
        );
        let f = c.resolve(&w1.fallback[0]).unwrap();
        assert_eq!(
            (f.runtime, f.family, f.model.as_str()),
            (Runtime::Agy, Family::Claude, "claude-test-frontier")
        );
        let r1 = c.resolve(&c.seat("r1").unwrap().binding).unwrap();
        assert_eq!(
            r1.family,
            Family::Claude,
            "slug with an effort suffix maps to its family"
        );
    }

    /// The seat shapes of the fleet's live configuration (linux192, 2026-12-05): every
    /// runtime, provider-backed and plain, with tier fallbacks and a headless controller.
    /// Acceptance of hgl-ai#1068: the fleet's real configuration parses, and the same
    /// seats written in the new fields bind the same models.
    const FLEET_SEATS: &str = r#"
[models.claude]
frontier = "claude-opus-5-5"
balanced = "claude-sonnet-5-5"
fast = "claude-haiku-5-5"
[models.gpt]
frontier = "gpt-6.2-astra"
balanced = "gpt-6.2-sol"
fast = "gpt-6-luna"
[models.gemini]
frontier = "gemini-4-neon"
balanced = "gemini-4-hydrogen"
fast = "gemini-3.8-flash"
[models.kimi]
frontier = "kimi-code/k3.1-pro"
balanced = "kimi-code/k3"
fast = "kimi-code/kimi-for-coding"

[profile.claude-hh-ggl]
runtime = "claude"
config_dir = "~/.config/hgl-ai/logins/claude-hh-ggl"
[profile.deepseek]
runtime = "claude"
family = "deepseek"
env_file = "~/.config/hgl-ai/providers/deepseek.env"
[profile.deepseek-pro]
runtime = "claude"
family = "deepseek"
env_file = "~/.config/hgl-ai/providers/deepseek-pro.env"
[profile.qwen-local]
runtime = "claude"
family = "qwen-local"
env_file = "~/.config/hgl-ai/providers/qwen-local.env"

[[seat]]
name = "r1"
role = "reviewer"
runtime = "agy"
model = "gemini-4-carbon"
effort = "high"

[[seat.fallback]]
runtime = "agy"
family = "gemini"
tier = "frontier"
effort = "xhigh"

[[seat]]
name = "triage"
role = "triage"
runtime = "claude"
profile = "claude-hh-ggl"
model = "claude-sonnet-5-5"
effort = "high"

[[seat]]
name = "r13"
role = "reviewer"
runtime = "kimi"
model = "kimi-code/kimi-for-coding"
effort = "high"

[[seat]]
name = "r15"
role = "reviewer"
runtime = "claude"
profile = "deepseek"
family = "deepseek"
model = "deepseek-flash[1m]"

[[seat]]
name = "w16"
role = "implementor"
runtime = "claude"
profile = "deepseek-pro"
family = "deepseek"
model = "deepseek-v4-pro"

[[seat]]
name = "w32"
role = "implementor"
runtime = "claude"
profile = "qwen-local"
family = "qwen-local"
model = "Qwen3.8-Flash-Next-oQ4e-mtp"

[[seat]]
name = "controller"
role = "controller"
runtime = "claude"
profile = "claude-hh-ggl"
model = "claude-opus-5-5"
effort = "medium"
headless = true

[[seat.fallback]]
runtime = "agy"
family = "gemini"
tier = "frontier"
"#;

    /// The same seats rewritten in the new fields (hgl-ai#1068): each carries its cost
    /// class and qualities; the deprecated `role` and the fallbacks' `tier` stay accepted.
    fn fleet_seats_new_fields() -> String {
        let mut new = String::from("host = \"linux192\"\n");
        for line in FLEET_SEATS.lines() {
            new.push_str(line);
            new.push('\n');
            if let Some(name) = line.strip_prefix("name = ") {
                let cost = if name == "\"w16\"" {
                    "scarce"
                } else {
                    "plentiful"
                };
                let quality = if name == "\"controller\"" {
                    "careful"
                } else {
                    "fast on small tasks"
                };
                new.push_str(&format!("cost = \"{cost}\"\nqualities = [\"{quality}\"]\n"));
            }
        }
        new
    }

    #[test]
    fn the_fleet_seat_table_parses_in_both_shapes_and_binds_the_same_models() {
        let old: Config = toml::from_str(&format!("host = \"linux192\"\n{FLEET_SEATS}")).unwrap();
        old.validate().unwrap();
        let new: Config = toml::from_str(&fleet_seats_new_fields()).unwrap();
        new.validate().unwrap();
        assert_eq!(old.seats.len(), 7);
        assert_eq!(new.seats.len(), old.seats.len());
        for s in &old.seats {
            let old_resolved = old.resolve(&s.binding).unwrap();
            let new_seat = new.seat(s.name.as_str()).unwrap();
            let new_resolved = new.resolve(&new_seat.binding).unwrap();
            assert_eq!(
                new_resolved, old_resolved,
                "seat {} binds the same model in both shapes",
                s.name
            );
            assert_eq!(new_seat.fallback.len(), s.fallback.len());
            for (a, b) in new_seat.fallback.iter().zip(&s.fallback) {
                assert_eq!(new.resolve(a).unwrap(), old.resolve(b).unwrap());
            }
            assert_eq!(s.cost, None, "the old shape carries no cost");
            assert!(s.qualities.is_empty(), "the old shape carries no qualities");
            assert_eq!(
                new_seat.cost.unwrap(),
                if s.name.as_str() == "w16" {
                    CostClass::Scarce
                } else {
                    CostClass::Plentiful
                },
                "{}",
                s.name
            );
            assert_eq!(
                new_seat.qualities,
                if s.name.as_str() == "controller" {
                    ["careful".to_string()]
                } else {
                    ["fast on small tasks".to_string()]
                },
                "{}",
                s.name
            );
        }
        let back: Config = toml::from_str(&toml::to_string(&new).unwrap()).unwrap();
        assert_eq!(back.seats, new.seats);
    }

    #[test]
    fn a_seat_in_the_new_fields_binds_the_same_model_as_tier() {
        let c: Config = toml::from_str(
            "host = \"h\"\n[models.claude]\nfrontier = \"claude-opus-5-5\"\n\
             balanced = \"claude-sonnet-5-5\"\nfast = \"claude-haiku-5-5\"\n",
        )
        .unwrap();
        let tier_seat = SeatConfig {
            name: Seat::new("t1").unwrap(),
            role: Role::Reviewer,
            binding: Binding {
                profile: None,
                runtime: Runtime::Claude,
                family: Some(Family::Claude),
                tier: Some(Tier::Balanced),
                model: None,
                effort: Some("high".into()),
            },
            cost: None,
            qualities: Vec::new(),
            fallback: Vec::new(),
            memcap_gb: None,
            headless: false,
        };
        // The same seat written in the new fields: the model pinned, cost and
        // qualities carried. The binding resolves to the same model.
        let model_seat = SeatConfig {
            name: Seat::new("t1").unwrap(),
            role: Role::Reviewer,
            binding: Binding {
                profile: None,
                runtime: Runtime::Claude,
                family: Some(Family::Claude),
                tier: None,
                model: Some("claude-sonnet-5-5".into()),
                effort: Some("high".into()),
            },
            cost: Some(CostClass::Plentiful),
            qualities: vec!["careful".into()],
            fallback: Vec::new(),
            memcap_gb: None,
            headless: false,
        };
        assert_eq!(
            c.resolve(&tier_seat.binding).unwrap(),
            c.resolve(&model_seat.binding).unwrap()
        );
    }

    #[test]
    fn seat_cost_and_qualities_round_trip_and_validate() {
        let old: Config = toml::from_str(
            r#"
host = "h"
[[seat]]
name = "w1"
role = "implementor"
runtime = "codex"
model = "gpt-6.2-sol"
"#,
        )
        .unwrap();
        assert_eq!(old.seats[0].cost, None);
        assert!(old.seats[0].qualities.is_empty());
        for (cost, qualities) in [
            ("", ""),
            ("cost = \"plentiful\"", ""),
            (
                "cost = \"scarce\"",
                "qualities = [\"careful\", \"fast on small tasks\"]",
            ),
        ] {
            let text = format!(
                "host = \"h\"\n[[seat]]\nname = \"w1\"\nrole = \"implementor\"\nruntime = \"codex\"\nmodel = \"gpt-6.2-sol\"\n{cost}\n{qualities}\n"
            );
            let c: Config = toml::from_str(&text).unwrap();
            c.validate().unwrap();
            let back: Config = toml::from_str(&toml::to_string(&c).unwrap()).unwrap();
            assert_eq!(back.seats, c.seats, "{text}");
        }
        let long = format!("qualities = [\"{}\"]", "x".repeat(fleet::MAX_TEXT + 1));
        let many = format!(
            "qualities = [{}]",
            vec!["\"q\""; fleet::MAX_ROWS + 1].join(", ")
        );
        let bad_qualities = [
            "qualities = [\"\"]",
            "qualities = [\"  \"]",
            "qualities = [\"a\\nb\"]",
            long.as_str(),
            many.as_str(),
        ];
        for bad in bad_qualities {
            let text = format!(
                "host = \"h\"\n[[seat]]\nname = \"w1\"\nrole = \"implementor\"\nruntime = \"codex\"\nmodel = \"gpt-6.2-sol\"\n{bad}\n"
            );
            let c: Config = toml::from_str(&text).unwrap();
            assert!(c.validate().is_err(), "accepted {text:?}");
        }
        let unknown_cost = "host = \"h\"\n[[seat]]\nname = \"w1\"\nrole = \"implementor\"\nruntime = \"codex\"\nmodel = \"gpt-6.2-sol\"\ncost = \"free\"\n";
        assert!(toml::from_str::<Config>(unknown_cost).is_err());
    }

    #[test]
    fn rejects_bad_bindings() {
        let mut c = Config::new("h");
        let b = |runtime, family, tier: Option<Tier>, model: Option<&str>| Binding {
            profile: None,
            runtime,
            family,
            tier,
            model: model.map(String::from),
            effort: None,
        };
        assert!(
            c.resolve(&b(
                Runtime::Codex,
                Some(Family::Claude),
                Some(Tier::Fast),
                None
            ))
            .is_err()
        );
        assert!(
            c.resolve(&b(Runtime::Claude, None, Some(Tier::Fast), Some("x")))
                .is_err()
        );
        assert!(c.resolve(&b(Runtime::Claude, None, None, None)).is_err());
        c.host = "Bad Host".into();
        assert!(c.validate().is_err());
        // The broadcast address is no host label: the bridge's host notes come from it.
        assert!(Config::new("all").validate().is_err());
        assert!(Config::new("lab1").validate().is_ok());
    }

    #[test]
    fn the_failover_cool_down() {
        let c = Config::new("h");
        assert_eq!(c.failover_cooldown(), Duration::from_secs(3600));
        // A `[limits]` table written before the key existed still loads.
        let t = "host = \"h\"\n[limits]\nmemcap_gb = 8\nmin_free_gb = 10\nstale_after = \"3d\"\nturn_timeout = \"2h\"\n";
        let c: Config = toml::from_str(t).unwrap();
        assert_eq!(c.limits.failover_cooldown, "1h");
        let mut bad = Config::new("h");
        bad.limits.failover_cooldown = "soon".into();
        assert!(bad.validate().is_err());
    }

    /// hgl-ai#1572: no soft limit unless written, and a written one is inside the hard one.
    #[test]
    fn the_soft_turn_limit() {
        assert_eq!(Config::new("h").turn_soft_timeout(), None);
        // A `[limits]` table written before the key existed keeps its hard limit alone.
        let t = "host = \"h\"\n[limits]\nmemcap_gb = 8\nmin_free_gb = 10\nstale_after = \"3d\"\nturn_timeout = \"3h\"\n";
        let old: Config = toml::from_str(t).unwrap();
        assert_eq!(old.turn_soft_timeout(), None);
        assert_eq!(old.turn_timeout(), Duration::from_secs(3 * 3600));
        assert!(!toml::to_string(&old).unwrap().contains("turn_soft_timeout"));

        let set: Config = toml::from_str(&format!("{t}turn_soft_timeout = \"90m\"\n")).unwrap();
        assert_eq!(set.turn_soft_timeout(), Some(Duration::from_secs(90 * 60)));
        assert_eq!(set.turn_timeout(), Duration::from_secs(3 * 3600));

        let mut c = Config::new("h");
        c.limits.turn_soft_timeout = Some("7199s".into());
        c.validate().unwrap();
        for bad in ["0", "0m", "2h", "3h", "soon"] {
            c.limits.turn_soft_timeout = Some(bad.into());
            let e = c.validate().unwrap_err().to_string();
            assert!(e.contains(bad), "{bad}: {e}");
        }
    }

    /// hgl-ai#3051: absent, the reserve is the cap's to choose from the host's memory.
    #[test]
    fn the_cap_reserve_is_optional() {
        let c = Config::new("h");
        assert_eq!(c.limits.cap_reserve_gib, None);
        let text = toml::to_string(&c).unwrap();
        assert!(!text.contains("cap_reserve_gib"));
        let set = text.replace("[limits]\n", "[limits]\ncap_reserve_gib = 48\n");
        let set: Config = toml::from_str(&set).unwrap();
        assert_eq!(set.limits.cap_reserve_gib, Some(48));
    }

    #[test]
    fn the_waits_of_caps_are_optional_durations() {
        let text = toml::to_string(&Config::new("h")).unwrap();
        assert!(!text.contains("\ncap_"));
        let set = |key: &str, value: &str| {
            let line = format!("[limits]\n{key} = \"{value}\"\n");
            toml::from_str::<Config>(&text.replace("[limits]\n", &line)).unwrap()
        };
        let keys = [
            "cap_recheck",
            "cap_report_every",
            "cap_patience",
            "cap_slice_wait",
        ];
        for (key, zero) in keys.into_iter().zip([false, false, true, true]) {
            set(key, "7s").validate().unwrap();
            assert_eq!(set(key, "0s").validate().is_ok(), zero, "{key}");
            let e = set(key, "soon").validate().unwrap_err().to_string();
            assert!(e.contains(&format!("limits.{key} \"soon\"")), "{e}");
        }
    }

    /// hgl-ai#3051: absent, a turn has no CPU limit; a limit of nothing is refused.
    #[test]
    fn the_turn_cpu_limit_is_optional_and_not_zero() {
        let c = Config::new("h");
        assert_eq!(c.limits.turn_cpus, None);
        let text = toml::to_string(&c).unwrap();
        assert!(!text.contains("turn_cpus"));
        let set = |n| {
            let text = text.replace("[limits]\n", &format!("[limits]\nturn_cpus = {n}\n"));
            toml::from_str::<Config>(&text).unwrap()
        };
        set(4).validate().unwrap();
        assert_eq!(set(4).limits.turn_cpus, Some(4));
        let e = set(0).validate().unwrap_err().to_string();
        assert!(e.contains("limits.turn_cpus must be at least 1"), "{e}");
    }

    /// hgl-ai#538: the reclaim pass is a dry run by default, and `on` is not accepted yet.
    #[test]
    fn reclaim_runs_dry_first() {
        let c = Config::new("h");
        assert_eq!(c.limits.reclaim, Reclaim::DryRun);
        assert_eq!(c.limits.target_budget_gb, 50);
        let t = "host = \"h\"\n[limits]\nmemcap_gb = 8\nmin_free_gb = 10\nstale_after = \"3d\"\nturn_timeout = \"2h\"\nreclaim = \"off\"\n";
        let c: Config = toml::from_str(t).unwrap();
        assert_eq!(c.limits.reclaim, Reclaim::Off);
        let mut on = Config::new("h");
        on.limits.reclaim = Reclaim::On;
        let e = on.validate().unwrap_err().to_string();
        assert!(e.contains("limits.reclaim"), "{e}");
    }

    #[test]
    fn power_grace_and_main_node_configuration() {
        let mut c = Config::new("worker");
        assert_eq!(c.power.grace().unwrap(), Duration::from_secs(45 * 60));
        c.power.can_sleep = true;
        c.validate().unwrap();
        c.server = Some(Server::default());
        assert!(c.validate().unwrap_err().to_string().contains("main node"));
        c.server = None;
        c.power.sleep_grace = "0s".into();
        assert!(c.validate().is_err());
    }

    #[test]
    fn the_controller_seat() {
        let mut c = Config::new("h");
        assert_eq!(
            c.controller().unwrap().as_str(),
            "controller",
            "the default"
        );
        let base = "host = \"h\"\n[github]\nowner = \"o\"\nrepos = []\nbranch_prefix = \"codex/\"\nwrapper = \"w\"\n";
        let loaded: Config = toml::from_str(base).unwrap();
        assert_eq!(loaded.controller().unwrap().as_str(), "controller");
        let explicit: Config = toml::from_str(&format!("{base}controller = \"claude\"\n")).unwrap();
        assert_eq!(explicit.controller().unwrap().as_str(), "claude");
        c.github.controller = "boss".into();
        assert_eq!(c.controller().unwrap().as_str(), "boss");
        assert!(c.validate().is_ok());
        for bad in ["all", "owner", "console", "screen", "Not A Seat"] {
            c.github.controller = bad.into();
            assert!(c.validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn headless_is_for_a_controller() {
        let t = "host = \"h\"\n[models.gpt]\nfrontier = \"gpt-test-frontier\"\nbalanced = \"gpt-test-balanced\"\nfast = \"gpt-test-fast\"\n[[seat]]\nname = \"w1\"\nrole = \"implementor\"\nruntime = \"codex\"\ntier = \"fast\"\nheadless = true\n";
        let c: Config = toml::from_str(t).unwrap();
        assert!(c.validate().is_err());
        let c: Config = toml::from_str(&t.replace("implementor", "controller")).unwrap();
        c.validate().unwrap();
        assert!(c.seats[0].headless);
    }

    #[test]
    fn reserved_host_labels() {
        for label in ["all", "screen"] {
            let error = Config::new(label).validate().unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains(&format!("host label `{label}` is reserved"))
            );
        }
    }

    #[test]
    fn reserved_seat_names() {
        for name in [
            "all",
            "owner",
            "console",
            "screen",
            "builder-lab1",
            "r-20261127-083000-3fa9c1",
        ] {
            let t = format!(
                "host = \"h\"\n[[seat]]\nname = \"{name}\"\nrole = \"reviewer\"\nruntime = \"codex\"\ntier = \"fast\"\n"
            );
            let c: Config = toml::from_str(&t).unwrap();
            assert!(c.validate().is_err(), "{name}");
        }
    }

    #[test]
    fn hub_auth_defaults() {
        let old = "host = \"h\"\n[server]\nlisten = \"127.0.0.1\"\nport = 4222\nstore_dir = \"s\"\nnats_version = \"2.15.3\"\n";
        let c: Config = toml::from_str(old).unwrap();
        assert_eq!(
            c.server.unwrap().auth,
            HubAuth::Token,
            "an older hub keeps its token"
        );
        assert_eq!(
            Server::default().auth,
            HubAuth::Users,
            "a new hub has users"
        );
    }

    #[test]
    fn unknown_fields_fail() {
        assert!(toml::from_str::<Config>("host = \"h\"\nbogus = 1\n").is_err());
    }

    #[test]
    fn save_load_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x/config.toml");
        let c: Config = toml::from_str(SAMPLE).unwrap();
        c.save(&p).unwrap();
        assert_eq!(Config::load(&p).unwrap(), c);
    }

    #[test]
    fn clone_url_legacy_default_and_template() {
        let g: Github = toml::from_str(
            "owner = \"hhenson\"\nrepos = []\nbranch_prefix = \"codex/\"\nwrapper = \"w\"\n",
        )
        .unwrap();
        assert_eq!(
            g.clone_url_for("hgl_spec"),
            "https://github.com/hhenson/hgl_spec.git"
        );
        let g = Github {
            clone_url: "/srv/git/{repo}.git".into(),
            ..Github::default()
        };
        assert_eq!(g.clone_url_for("x"), "/srv/git/x.git");
    }

    #[test]
    fn web_url_is_absent_unless_configured() {
        let g: Github = toml::from_str(
            "owner = \"acme\"\nrepos = []\nbranch_prefix = \"codex/\"\nwrapper = \"w\"\n",
        )
        .unwrap();
        assert_eq!(g.web_url, "");
        let g: Github = toml::from_str(
            "owner = \"acme\"\nrepos = []\nbranch_prefix = \"codex/\"\nwrapper = \"w\"\nweb_url = \"https://forge.invalid/root\"\n",
        )
        .unwrap();
        assert_eq!(g.web_url, "https://forge.invalid/root");
    }

    #[test]
    fn mixed_case_repository_names_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = Config::new("test");
        cfg.save(&path).unwrap();
        let original = std::fs::read_to_string(&path).unwrap();
        cfg.github.wrapper = "Wrapper".into();
        assert!(cfg.save(&path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
        std::fs::write(&path, toml::to_string(&cfg).unwrap()).unwrap();
        assert!(matches!(Config::load(&path), Err(ConfigError::Invalid(_))));

        let cases: &[fn(&mut Github)] = &[
            |g| g.repos.push("Alpha".into()),
            |g| g.queue_priority.push("Alpha".into()),
            |g| g.spec_repos.push("Alpha".into()),
            |g| {
                g.review_pools.insert(
                    "Alpha".into(),
                    ReviewPool {
                        manual: true,
                        ..Default::default()
                    },
                );
            },
            |g| {
                g.gate.entry("Alpha".into()).or_default();
            },
            |g| {
                g.pins.push(Pin {
                    path: "a".into(),
                    repo: Some("Alpha".into()),
                    from: None,
                    submodule: None,
                });
            },
            |g| g.release.repo = "Alpha".into(),
            |g| g.tap.repo = "Alpha".into(),
        ];
        for change in cases {
            let mut cfg = Config::new("test");
            change(&mut cfg.github);
            assert!(
                cfg.validate()
                    .unwrap_err()
                    .to_string()
                    .contains("lower case")
            );
        }
    }

    #[test]
    fn a_review_set_holds_one_to_sixteen_members() {
        for (max, ok) in [(0, false), (1, true), (5, true), (16, true), (17, false)] {
            let mut cfg = Config::new("test");
            cfg.github.review_pools.insert(
                "alpha".into(),
                ReviewPool {
                    review_set_max: max,
                    ..Default::default()
                },
            );
            match cfg.validate() {
                Ok(()) => assert!(ok, "{max}"),
                Err(e) => {
                    assert!(!ok, "{max}: {e}");
                    assert!(e.to_string().contains("review_set_max"), "{e}");
                }
            }
        }
    }

    #[test]
    fn precheck_bot_wait_is_validated() {
        let mut cfg = Config::new("test");
        cfg.precheck.bot_wait = "0s".into();
        cfg.validate().unwrap();
        cfg.precheck.bot_wait = "bad".into();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("3d"), Some(Duration::from_secs(259200)));
        assert_eq!(parse_duration("90m"), Some(Duration::from_secs(5400)));
        assert_eq!(parse_duration("45"), Some(Duration::from_secs(45)));
        assert_eq!(parse_duration("2w"), None);
        assert_eq!(parse_duration(""), None);
    }

    #[test]
    fn github_service_keys() {
        // Defaults fill in, and migration-sensitive defaults survive a save.
        let c: Config = toml::from_str("host = \"h\"\n").unwrap();
        assert_eq!(c.github, Github::default());
        assert_eq!(c.controller_inbox_overdue(), Duration::from_secs(20 * 60));
        assert_eq!(c.github.review_bot, "chatgpt-codex-connector");
        assert_eq!(c.github.gate["hgl-compiler"].verdicts.len(), 3);
        assert!(c.github.pins.is_empty());
        let text = toml::to_string_pretty(&c).unwrap();
        assert!(
            !text.contains("review_bot") && text.contains("pins"),
            "{text}"
        );

        let t = r#"
host = "h"
[github]
owner = "o"
repos = ["a", "w"]
branch_prefix = "codex/"
wrapper = "w"
review_bot = "some-bot"
gate = { a = { verdicts = ["linux"] } }
pins = [{ path = "a", repo = "a" }, { path = "s", from = "a", submodule = "spec/s" }]
[github.tap]
repo = "tap"
formula = "f"
bottle_tag = "arm64_tahoe"
anchor = "x"
"#;
        let c: Config = toml::from_str(t).unwrap();
        c.validate().unwrap();
        assert_eq!(c.github.review_bot, "some-bot");
        assert_eq!(c.github.pins[1].submodule.as_deref(), Some("spec/s"));
        assert_eq!(c.github.release, ReleaseWatch::default());
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        c.save(&p).unwrap();
        assert_eq!(Config::load(&p).unwrap(), c);

        // FORGE-12 (#837): the tap App's bot login opens the release workflow's tap PR.
        assert_eq!(c.github.tap.pr_author_or("owner"), "owner");
        let mut app = c.clone();
        app.github.tap.pr_author = Some("hgl-tap[bot]".into());
        app.validate().unwrap();
        assert_eq!(app.github.tap.pr_author_or("owner"), "hgl-tap[bot]");
        for login in ["", "[bot]", "two words[bot]", "-x"] {
            app.github.tap.pr_author = Some(login.into());
            assert!(app.validate().is_err(), "{login:?}");
        }

        let mut bad = c.clone();
        bad.github.pins[1].from = Some("s".into());
        assert!(bad.validate().is_err(), "from must name a pin with a repo");
        bad.github.pins[1] = Pin {
            path: "s".into(),
            repo: Some("x".into()),
            from: Some("a".into()),
            submodule: None,
        };
        assert!(bad.validate().is_err());
        let unknown = "host = \"h\"\n[github]\nowner=\"o\"\nrepos=[]\nbranch_prefix=\"\"\nwrapper=\"w\"\nbogus=1\n";
        assert!(toml::from_str::<Config>(unknown).is_err());
    }

    #[test]
    fn gpt_review_waiver_requires_batch_support_even_with_batch_landing() {
        let mut cfg = Config::new("test");
        let repo = "alpha".to_owned();
        cfg.github.gate.insert(
            repo.clone(),
            toml::from_str("gpt_review_waiver = false").unwrap(),
        );
        cfg.validate().unwrap();
        for landing in [false, true] {
            let gate = cfg.github.gate.get_mut(&repo).unwrap();
            gate.gpt_review_waiver = true;
            gate.batch_landing = landing;
            let error = cfg.validate().unwrap_err().to_string();
            assert!(
                error.contains("github.gate.alpha.gpt_review_waiver")
                    && error.contains("batch review"),
                "{error}"
            );
        }
    }

    #[test]
    fn hgl_example_preserves_fleet_defaults_and_enables_spec_owner_bar() {
        let text = format!(
            "host = \"example\"\n{}",
            include_str!("../../../examples/hgl-github.toml")
        );
        let cfg: Config = toml::from_str(&text).unwrap();
        cfg.validate().unwrap();
        let mut expected = Github {
            repos: [
                "hgl-compiler",
                "hgl_spec",
                "hgl_core",
                "hgl-project",
                "hgraph",
                "hgraph_spec",
                "hgl-ai",
                "hgl-runtime",
                "hgl_std",
                "hgl_jetbrains_plugin",
            ]
            .map(String::from)
            .to_vec(),
            spec_repos: vec!["hgl_spec".into(), "hgl_core".into()],
            ..Github::default()
        };
        expected.gate.get_mut("hgl-ai").unwrap().tier3_paths =
            Some(github::default_tier3_paths("hgl-ai"));
        assert!(cfg.github.gate.values().all(|g| !g.gpt_review_waiver));
        for spec in &expected.spec_repos {
            expected.gate.get_mut(spec).unwrap().owner_bar = true;
        }
        expected.gate.get_mut("hgl_core").unwrap().signoff_paths =
            vec!["spec/".into(), "hgl/".into()];
        assert_eq!(cfg.github, expected);
        let saved = toml::to_string(&cfg).unwrap();
        let reloaded: Config = toml::from_str(&saved).unwrap();
        assert_eq!(reloaded.github, cfg.github);
        assert!(
            saved.contains("pin_branch")
                && saved.contains("pins = []")
                && saved.contains("tier3_paths")
        );
    }

    #[test]
    fn hgl_host_example_carries_models_screen_slack_and_kimi_origins() {
        let text = format!(
            "host = \"example\"\n{}",
            include_str!("../../../examples/hgl-host.toml")
        );
        let cfg: Config = toml::from_str(&text).unwrap();
        cfg.validate().unwrap();
        let tier = Binding {
            profile: None,
            runtime: Runtime::Claude,
            family: None,
            tier: Some(Tier::Frontier),
            model: None,
            effort: None,
        };
        assert_eq!(cfg.resolve(&tier).unwrap().model, "claude-opus-5-5");
        let screen = cfg.screen.as_ref().unwrap();
        assert_eq!(screen.bindings.len(), 2);
        assert_eq!(screen.bindings[0].model.as_deref(), Some("gpt-6.1-terra"));
        let slack = cfg.slack.as_ref().unwrap();
        assert_eq!(slack.api_base.as_deref(), Some("https://slack.com/api"));
        assert_eq!(slack.permalink_origins, [".slack.com"]);
        let kimi = cfg.usage.kimi.as_ref().unwrap();
        assert_eq!(kimi.managed, "managed:kimi-code");
        assert_eq!(
            kimi.origin(Some("https://api.kimi.com/coding/v1"), None)
                .unwrap(),
            "https://api.kimi.com/coding/v1"
        );
        assert_eq!(
            kimi.origin(None, Some("https://auth.kimi.ai")).unwrap(),
            "https://api.kimi.ai/coding/v1"
        );
    }

    #[test]
    fn another_fleet_selects_its_own_models_screen_bindings_and_origins() {
        let text = r#"
host = "fleet-b"
[models.claude]
frontier = "b-frontier"
balanced = "b-balanced"
fast = "b-fast"
[models.kimi]
frontier = "kimi-b/frontier"
balanced = "kimi-b/balanced"
fast = "kimi-b/fast"
[screen]
credential_file = "unused"
bindings = [
  { runtime = "codex", model = "b-screen-model" },
  { runtime = "kimi", tier = "frontier" },
]
[slack]
team = "TB"
channel = "CB"
user = "UB"
handle = "B Owner"
api_base = "https://api.example.test/slack"
permalink_origins = ["fleet-a.example.test", "fleet-b.example.test"]
[usage.kimi]
managed = "managed:kimi-b"
default_region = "b"
[[usage.kimi.regions]]
name = "b"
base = "https://api.kimi-b.example.test/coding/v1"
"#;
        let cfg: Config = toml::from_str(text).unwrap();
        cfg.validate().unwrap();
        let tier = Binding {
            profile: None,
            runtime: Runtime::Claude,
            family: None,
            tier: Some(Tier::Balanced),
            model: None,
            effort: None,
        };
        assert_eq!(cfg.resolve(&tier).unwrap().model, "b-balanced");
        let screen = cfg.screen.as_ref().unwrap();
        assert_eq!(screen.bindings[0].model.as_deref(), Some("b-screen-model"));
        let kimi_binding = Binding {
            profile: None,
            runtime: Runtime::Kimi,
            family: None,
            tier: Some(Tier::Frontier),
            model: None,
            effort: None,
        };
        assert_eq!(cfg.resolve(&kimi_binding).unwrap().model, "kimi-b/frontier");
        let kimi = cfg.usage.kimi.as_ref().unwrap();
        assert_eq!(
            kimi.origin(Some("https://api.kimi-b.example.test/coding/v1"), None)
                .unwrap(),
            "https://api.kimi-b.example.test/coding/v1"
        );
        assert!(
            kimi.origin(Some("https://api.kimi.com/coding/v1"), None)
                .is_err()
        );
        let slack = cfg.slack.as_ref().unwrap();
        for link in [
            "https://fleet-a.example.test/archives/CB/p1",
            "https://fleet-b.example.test/archives/CB/p2",
        ] {
            assert!(slack::valid_permalink(link, &slack.permalink_origins));
        }
        assert!(!slack::valid_permalink(
            "https://qa.example.test/archives/CB/p1",
            &slack.permalink_origins
        ));
    }

    #[test]
    fn missing_deployment_values_are_findings_not_parse_failures() {
        // hgl-ai#942: a pre-#850 `[slack]` (no api_base, no permalink_origins)
        // and a Kimi seat without `[usage.kimi]` keep parsing; each gap is a
        // finding doctor / `config check` report.
        let cfg: Config = toml::from_str(
            r#"
host = "hub"
[models.kimi]
frontier = "kimi/f"
balanced = "kimi/b"
fast = "kimi/s"
[slack]
team = "TQA"
channel = "CQA"
user = "UOWNER"
handle = "Owner"
[[seat]]
name = "r1"
role = "reviewer"
runtime = "kimi"
tier = "frontier"
"#,
        )
        .unwrap();
        cfg.validate().unwrap();
        let missing = cfg.missing_deployment_values();
        let names: Vec<&str> = missing.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["slack api_base", "usage.kimi"]);
        assert!(missing[0].detail.contains("[slack] api_base"));
        assert!(missing[0].fix.contains("api_base"));
        assert!(missing[1].detail.contains("[usage.kimi]"));
        assert!(missing[1].fix.contains("[usage.kimi]"));
        // Filling the deployment values clears the findings.
        let full: Config = toml::from_str(
            r#"
host = "hub"
[models.kimi]
frontier = "kimi/f"
balanced = "kimi/b"
fast = "kimi/s"
[slack]
team = "TQA"
channel = "CQA"
user = "UOWNER"
handle = "Owner"
api_base = "https://api.example.test"
permalink_origins = [".example.test"]
[usage.kimi]
managed = "managed:kimi-code"
default_region = "mainland"
[[usage.kimi.regions]]
name = "mainland"
base = "https://api.kimi.example.test/coding/v1"
[[seat]]
name = "r1"
role = "reviewer"
runtime = "kimi"
tier = "frontier"
"#,
        )
        .unwrap();
        full.validate().unwrap();
        assert!(full.missing_deployment_values().is_empty());
    }
}
