//! `[lander]` of the host file. Each figure has a default. The file is read
//! again at each use: a change needs no restart, and an invalid file keeps the
//! last good one. Health shows what is in force. The hub connection alone is
//! made once.
use crate::git::{GitAuth, GitEndpoint};
use crate::review_judge::Limits;
use anyhow::{Context, Result, ensure};
use chrono::{NaiveTime, Timelike};
use hgl_ai_kit::clock::Time;
use hgl_ai_kit::settings::{HubSettings, expand, load_from};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

mod rules;
use rules::Operating;

/// A Git host. `{repo}` in the URL is the repository's name.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Remote {
    pub url: String,
    /// A private file with the HTTP `Authorization` value.
    pub credential: Option<String>,
}

impl Remote {
    pub fn endpoint(&self, repo: &str) -> Result<GitEndpoint> {
        ensure!(self.url.contains("{repo}"), "a Git URL lacks {{repo}}");
        let mut endpoint = GitEndpoint::unauthenticated(self.url.replace("{repo}", repo));
        if let Some(file) = &self.credential {
            endpoint.auth = GitAuth::HttpAuthHeader(secret(&expand(file)?)?);
        }
        Ok(endpoint)
    }
}

/// Git has the URL on its command line, where every user of the host can read
/// it. Never name the URL in an error.
fn without_secret(url: &str) -> Result<()> {
    let Ok(parsed) = url::Url::parse(&url.replace("{repo}", "repo")) else {
        // `host:path` and a path have no place for a password.
        ensure!(!url.contains("://"), "invalid Git URL");
        return Ok(());
    };
    // `ssh://git@host` names an account and no secret.
    let token = matches!(parsed.scheme(), "http" | "https") && !parsed.username().is_empty();
    ensure!(
        !token && parsed.password().is_none(),
        "a Git URL has a user or a password in it: use `credential`"
    );
    Ok(())
}

/// Never name the value or the file's content in an error.
fn secret(path: &Path) -> Result<String> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)
        .context("cannot read a Git credential")?
        .permissions()
        .mode();
    ensure!(mode & 0o077 == 0, "a Git credential is not private");
    let text = std::fs::read_to_string(path).context("cannot read a Git credential")?;
    let value = text.trim_end_matches(['\r', '\n']);
    ensure!(
        !value.is_empty() && value.bytes().all(|b| b == b' ' || b.is_ascii_graphic()),
        "invalid Git credential"
    );
    Ok(value.into())
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Figures {
    /// How long the dispatch lease outlives a lander that stops.
    pub lease_seconds: u32,
    /// How often an idle lander refreshes the lease within that time.
    pub lease_refreshes: u32,
    /// How often an ask is tried again under a new lease.
    pub lease_retries: u32,
    /// The wait after a push refused by the forge.
    pub refusal_retry_seconds: u32,
    /// The wait after other errors.
    pub retry_seconds: u32,
    /// The longest wait between two looks at an open ask.
    pub recheck_seconds: u32,
    /// Independent pull reads in flight during train formation.
    pub train_reads: u32,
    /// How long stale evidence or a tier shortfall may block a landing before health warns.
    pub not_ready_seconds: u32,
    /// How long a builder has to answer a gate request.
    pub ask_seconds: u32,
    /// Maximum number of repository rounds running together.
    pub repository_rounds: u32,
    /// How many asks have a gate under way at once. 1: only the first in line.
    pub gates_ahead: u32,
    /// Maximum changes in a shared train. Zero pauses admission and drains shared trains.
    pub batch: u32,
    /// Maximum number of repository trains with a gate in flight.
    pub trains: u32,
    /// A root recipe edit can wait behind this many other ready changes.
    pub recipe_min_others: u32,
    /// How many trains may land ahead of that edit.
    pub recipe_max_trains: u32,
    /// How long a landed train gives its remaining members to qualify on the new main.
    pub train_recheck_seconds: u32,
    /// How many extra builds a red train may cost on one `main`. What does not fit is not sent,
    /// and a person is told. 0: a person drops the member.
    pub red_builds: u32,
    /// How many changes a gate may stand on that are to land first. 0: each gate is on
    /// `main` alone.
    pub stack_ahead: u32,
    /// How long the forge has to read a change's risk again, within the lease.
    pub risk_seconds: u32,
    /// How long one Git command has, a push included.
    pub git_seconds: u32,
    /// How long the front waits for an override that merges before it takes other
    /// requests and events. The kit then asks again.
    pub override_wait_seconds: u32,
    /// How long one judgement of such an override can take. Each try has its own.
    pub override_judge_seconds: u32,
    /// How long its answer is kept in memory for the kit to ask again. The time that the
    /// front waits for other overrides does not count.
    pub override_late_seconds: u32,
    /// How many judgement-and-push attempts one `override merge` makes.
    pub override_merge_tries: u32,
    /// The size at which an evidence page or `queue-renew` plan page is full.
    pub page_bytes: usize,
    /// Attempts to save the writer decision marker before deferring recovery.
    pub decision_recovery_tries: usize,
    /// How many pages the evidence head names itself before they move into the index.
    pub evidence_head_pages: usize,
    /// Maximum consecutive EVT places to save together, including the delivery.
    pub evidence_batch: usize,
    /// How many earlier evidence pages stay in memory after a read.
    pub evidence_page_cache: usize,
    /// The most rows or child references in one evidence index document.
    pub evidence_index_rows: usize,
    /// How many evidence index documents stay in memory after a read.
    pub evidence_index_cache: usize,
    /// The most missing ranges that a rebuilt evidence head keeps before merging the oldest.
    pub evidence_missing_ranges: usize,
    /// How many spent requests, fences and drops, of each, one save moves out of the dispatch
    /// document.
    pub dispatch_compact_batch: usize,
    /// Bytes of dropped-part lines kept in the private `queue-renew` plan.
    pub renew_listed_bytes: usize,
    /// Characters kept of one line in the private `queue-renew` plan before cutting.
    pub renew_listed_line_chars: usize,
    /// Characters kept of the forge receiver error in a `queue-renew` diagnostic.
    pub receiver_error_chars: usize,
    /// How many of a repository's first landing attempts are counted.
    pub attempts_counted: u32,
    /// Characters kept of the forge's reason for refusing one of them.
    pub attempts_reason_chars: usize,
    /// The share of them that the hub may refuse before health warns.
    pub attempts_hub_percent: u32,
    /// The age at which `pending` calls an open ask overdue.
    pub overdue_seconds: u32,
    /// How long the command `override` waits for the answer to its request.
    pub override_request_seconds: u32,
    /// How many stage assignments the judge tries on one path of the review
    /// policy. This and the four below have the key, default and range of
    /// `[coordinator.tuning]`.
    pub review_search_limit: usize,
    /// Bytes of a seat, model or other value, or a list of them, in the
    /// judge's text.
    pub review_value_bytes: usize,
    /// Bytes of one reason in the judge's text.
    pub review_reason_bytes: usize,
    /// Bytes of an id quoted from review rows that are refused.
    pub policy_id_bytes: usize,
    /// Bytes of the decoder's error for review rows it cannot read.
    pub policy_error_bytes: usize,
}

impl Default for Figures {
    fn default() -> Self {
        let judge = Limits::default();
        Self {
            lease_seconds: 120,
            lease_refreshes: 3,
            lease_retries: 1,
            retry_seconds: 30,
            refusal_retry_seconds: 3,
            recheck_seconds: 60,
            train_reads: 4,
            not_ready_seconds: 900,
            ask_seconds: 30,
            repository_rounds: 4,
            gates_ahead: 6,
            batch: 16,
            trains: 4,
            recipe_min_others: 4,
            recipe_max_trains: 2,
            train_recheck_seconds: 180,
            red_builds: 24,
            stack_ahead: 0,
            risk_seconds: 60,
            git_seconds: 60,
            override_wait_seconds: 5,
            override_judge_seconds: 60,
            override_late_seconds: 600,
            override_merge_tries: 3,
            page_bytes: 128 << 10,
            decision_recovery_tries: 3,
            evidence_head_pages: 16,
            evidence_batch: 1,
            evidence_page_cache: 32,
            evidence_index_rows: 256,
            evidence_index_cache: 64,
            evidence_missing_ranges: 4096,
            dispatch_compact_batch: 32,
            renew_listed_bytes: 256 << 10,
            renew_listed_line_chars: 1024,
            receiver_error_chars: 100,
            attempts_counted: 20,
            attempts_reason_chars: 200,
            overdue_seconds: 30 * 60,
            override_request_seconds: 300,
            attempts_hub_percent: 10,
            review_search_limit: judge.search,
            review_value_bytes: judge.value_bytes,
            review_reason_bytes: judge.reason_bytes,
            policy_id_bytes: judge.policy_id_bytes,
            policy_error_bytes: judge.policy_error_bytes,
        }
    }
}

/// The most that the counted attempts take of the dispatch document. The queue and
/// the last attempt have the rest.
const ATTEMPTS: usize = hgl_ai_kit::hub::nats::MAX_DOC_BYTES / 2;
/// Bytes of one counted attempt beside its reason: the nonce, and the place in the hub.
const ATTEMPT: usize = 512;
/// Bytes of one character at most, as JSON writes it.
const CHAR: usize = 6;
/// Worst-case bytes of one page ID and one missing range in `doc.lander.evidence`.
const HEAD_PAGE: usize = 64;
const HEAD_RANGE: usize = 48;

impl Figures {
    /// Of `[lander]` in the host file, for one run of a command. It has no last good
    /// value to keep, and a bad figure must not hold up an operator, so it then goes by
    /// the defaults. The error says why.
    pub fn of_command(raw: Option<toml::Value>) -> (Self, Option<String>) {
        let read = || -> Result<Self> {
            let Some(raw) = raw else {
                return Ok(Self::default());
            };
            let figures: Self = raw.try_into()?;
            figures.check()?;
            Ok(figures)
        };
        match read() {
            Ok(figures) => (figures, None),
            Err(e) => {
                let why = crate::redact::redact(&format!("{e:#}"));
                (Self::default(), Some(why))
            }
        }
    }

    pub async fn for_command(self, hub: &dyn hgl_ai_kit::hub::Hub) -> Self {
        let read = async {
            let doc = hub.doc_get(crate::review_policy::PolicyDoc::RULES).await?;
            Operating::read(doc.as_ref().map(|d| &d.value))?.figures(self.clone())
        };
        match read.await {
            Ok(figures) => figures,
            Err(error) => {
                tracing::warn!(%error, "cannot use lander rules, the command uses the file figures");
                self
            }
        }
    }

    fn check(&self) -> Result<()> {
        for (name, value) in [
            ("lease_seconds", self.lease_seconds),
            ("retry_seconds", self.retry_seconds),
            ("refusal_retry_seconds", self.refusal_retry_seconds),
            ("recheck_seconds", self.recheck_seconds),
            ("train_reads", self.train_reads),
            ("not_ready_seconds", self.not_ready_seconds),
            ("ask_seconds", self.ask_seconds),
            ("repository_rounds", self.repository_rounds),
            ("gates_ahead", self.gates_ahead),
            ("risk_seconds", self.risk_seconds),
            ("git_seconds", self.git_seconds),
            ("override_wait_seconds", self.override_wait_seconds),
            ("override_judge_seconds", self.override_judge_seconds),
            ("override_merge_tries", self.override_merge_tries),
            ("overdue_seconds", self.overdue_seconds),
            ("override_request_seconds", self.override_request_seconds),
        ] {
            ensure!(value > 0, "{name} is zero");
        }
        for (name, value) in [
            ("decision_recovery_tries", self.decision_recovery_tries),
            ("evidence_head_pages", self.evidence_head_pages),
            ("evidence_batch", self.evidence_batch),
            ("evidence_missing_ranges", self.evidence_missing_ranges),
            ("dispatch_compact_batch", self.dispatch_compact_batch),
            ("renew_listed_bytes", self.renew_listed_bytes),
            ("receiver_error_chars", self.receiver_error_chars),
        ] {
            ensure!(value > 0, "{name} is zero");
        }
        // The private renewal plan keeps at least the 256 characters of `override-record.v1`.
        ensure!(
            self.renew_listed_line_chars >= 256,
            "renew_listed_line_chars is below 256"
        );
        ensure!(
            (2..=self.lease_seconds.max(2)).contains(&self.lease_refreshes),
            "lease_refreshes is below 2 or above lease_seconds"
        );
        // The hub gives the request again after that, while the front still waits.
        ensure!(
            u64::from(self.override_wait_seconds) < hgl_ai_kit::hub::nats::ACK_WAIT.as_secs(),
            "override_wait_seconds is not below the hub's wait for an acknowledgement"
        );
        // The kit asks again every 30 s.
        ensure!(
            self.override_late_seconds >= 60,
            "override_late_seconds is below 60"
        );
        // The hub's own limit, not a choice of this unit.
        ensure!(
            (1..=hgl_ai_kit::hub::nats::MAX_DOC_BYTES).contains(&self.page_bytes),
            "page_bytes is zero or above a hub document"
        );
        // An index document needs at least two children per internal node to terminate.
        ensure!(
            (2..=2048).contains(&self.evidence_index_rows),
            "evidence_index_rows is not from 2 to 2048"
        );
        // The evidence head keeps its inline page names and missing ranges in one document.
        let head = self
            .evidence_head_pages
            .saturating_mul(HEAD_PAGE)
            .saturating_add(self.evidence_missing_ranges.saturating_mul(HEAD_RANGE));
        ensure!(
            head <= ATTEMPTS,
            "evidence_head_pages with evidence_missing_ranges is above half of a hub document"
        );
        // The dispatch document keeps each attempt with its reason.
        let each = self.attempts_reason_chars.saturating_mul(CHAR);
        let each = each.saturating_add(ATTEMPT);
        ensure!(
            (self.attempts_counted as usize).saturating_mul(each) <= ATTEMPTS,
            "attempts_counted with attempts_reason_chars is above half of a hub document"
        );
        ensure!(
            self.attempts_hub_percent <= 100,
            "attempts_hub_percent is above 100"
        );
        ensure!(
            (1..=10_000_000).contains(&self.review_search_limit),
            "review_search_limit is not from 1 to 10000000"
        );
        for (name, value) in [
            ("review_value_bytes", self.review_value_bytes),
            ("review_reason_bytes", self.review_reason_bytes),
            ("policy_id_bytes", self.policy_id_bytes),
            ("policy_error_bytes", self.policy_error_bytes),
        ] {
            ensure!(
                (16..=16_384).contains(&value),
                "{name} is not from 16 to 16384"
            );
        }
        Ok(())
    }

    pub(crate) fn review(&self) -> Limits {
        Limits {
            search: self.review_search_limit,
            value_bytes: self.review_value_bytes,
            reason_bytes: self.review_reason_bytes,
            policy_id_bytes: self.policy_id_bytes,
            policy_error_bytes: self.policy_error_bytes,
        }
    }

    fn line(&self) -> String {
        format!(
            "lease_seconds {}, lease_refreshes {}, lease_retries {}, retry_seconds {}, \
             refusal_retry_seconds {}, \
             recheck_seconds {}, train_reads {}, not_ready_seconds {}, ask_seconds {}, repository_rounds {}, gates_ahead {}, batch {}, trains {}, red_builds {}, \
             recipe_min_others {}, recipe_max_trains {}, train_recheck_seconds {}, stack_ahead {}, \
             risk_seconds {}, \
             git_seconds {}, override_wait_seconds {}, override_judge_seconds {}, \
             override_late_seconds {}, override_merge_tries {}, page_bytes {}, decision_recovery_tries {}, \
             evidence_head_pages {}, evidence_batch {}, evidence_page_cache {}, evidence_index_rows {}, \
             evidence_index_cache {}, evidence_missing_ranges {}, dispatch_compact_batch {}, \
             renew_listed_bytes {}, renew_listed_line_chars {}, receiver_error_chars {}, \
             attempts_counted {}, attempts_reason_chars {}, \
             attempts_hub_percent {}, overdue_seconds {}, override_request_seconds {}, \
             review_search_limit {}, review_value_bytes {}, review_reason_bytes {}, \
             policy_id_bytes {}, policy_error_bytes {}",
            self.lease_seconds,
            self.lease_refreshes,
            self.lease_retries,
            self.retry_seconds,
            self.refusal_retry_seconds,
            self.recheck_seconds,
            self.train_reads,
            self.not_ready_seconds,
            self.ask_seconds,
            self.repository_rounds,
            self.gates_ahead,
            self.batch,
            self.trains,
            self.red_builds,
            self.recipe_min_others,
            self.recipe_max_trains,
            self.train_recheck_seconds,
            self.stack_ahead,
            self.risk_seconds,
            self.git_seconds,
            self.override_wait_seconds,
            self.override_judge_seconds,
            self.override_late_seconds,
            self.override_merge_tries,
            self.page_bytes,
            self.decision_recovery_tries,
            self.evidence_head_pages,
            self.evidence_batch,
            self.evidence_page_cache,
            self.evidence_index_rows,
            self.evidence_index_cache,
            self.evidence_missing_ranges,
            self.dispatch_compact_batch,
            self.renew_listed_bytes,
            self.renew_listed_line_chars,
            self.receiver_error_chars,
            self.attempts_counted,
            self.attempts_reason_chars,
            self.attempts_hub_percent,
            self.overdue_seconds,
            self.override_request_seconds,
            self.review_search_limit,
            self.review_value_bytes,
            self.review_reason_bytes,
            self.policy_id_bytes,
            self.policy_error_bytes
        )
    }
}

pub fn seconds(n: u32) -> chrono::Duration {
    chrono::Duration::seconds(n.into())
}

/// Minutes since midnight of `HH:MM`. `twenty_four`: allow `24:00` (1440).
fn clock_minutes(s: &str, twenty_four: bool) -> Option<u16> {
    let b = s.as_bytes();
    if b.len() != 5 || b[2] != b':' || !b[..2].iter().chain(&b[3..5]).all(u8::is_ascii_digit) {
        return None;
    }
    let h: u16 = s[..2].parse().ok()?;
    let m: u16 = s[3..5].parse().ok()?;
    if twenty_four && h == 24 && m == 0 {
        return Some(24 * 60);
    }
    (h < 24 && m < 60).then_some(h * 60 + m)
}

/// Start and end, in minutes since midnight, of `HH:MM-HH:MM` (UTC); they differ.
/// `end` may be `24:00`, so `00:00-24:00` allows every hour.
fn parse_hours(s: &str) -> Option<(u16, u16)> {
    let (start, end) = s.split_once('-')?;
    let (start, end) = (clock_minutes(start, false)?, clock_minutes(end, true)?);
    (start != end).then_some((start, end))
}

fn contains_minute(start: u16, end: u16, minute: u16) -> bool {
    if start < end {
        (start..end).contains(&minute)
    } else {
        minute >= start || minute < end
    }
}

/// Limits on wide (`kit/` and `contracts/`) landings: how many may have a gate
/// or land at once, and in which UTC hours new wide gates may begin.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Wide {
    /// How many wide landings may be under way at once. 0 holds new ones while
    /// letting any already begun end.
    pub at_once: u32,
    /// UTC hours `HH:MM-HH:MM` when new wide gates may begin; may wrap midnight.
    /// `00:00-24:00` allows any hour.
    pub hours: String,
}

impl Default for Wide {
    fn default() -> Self {
        Self {
            at_once: 1,
            hours: "00:00-24:00".into(),
        }
    }
}

impl Wide {
    fn check(&self) -> Result<()> {
        ensure!(
            parse_hours(&self.hours).is_some(),
            "wide.hours is not HH:MM-HH:MM"
        );
        Ok(())
    }

    /// Whether `now` (UTC) is within `self.hours`.
    pub fn allows(&self, now: Time) -> bool {
        let Some((start, end)) = parse_hours(&self.hours) else {
            return false;
        };
        let minute = (now.hour() * 60 + now.minute()) as u16;
        contains_minute(start, end, minute)
    }

    /// When `self.hours` next opens after `now`, or `None` if `now` is within it.
    pub fn next_open(&self, now: Time) -> Option<Time> {
        let (start, end) = parse_hours(&self.hours)?;
        let minute = (now.hour() * 60 + now.minute()) as u16;
        if contains_minute(start, end, minute) {
            return None;
        }
        let time = NaiveTime::from_hms_opt(u32::from(start / 60), u32::from(start % 60), 0)?;
        let date = if minute < start {
            now.date_naive()
        } else {
            now.date_naive().succ_opt()?
        };
        Some(date.and_time(time).and_utc())
    }

    fn line(&self) -> String {
        format!("wide.at_once {}, wide.hours {}", self.at_once, self.hours)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(default)]
pub struct Gate {
    pub stop_on_failure: bool,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            stop_on_failure: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecipeWait {
    pub min_others: Option<u32>,
    pub max_trains: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields, default)]
pub(crate) struct CompileAhead {
    /// setting: false | file | rules: fallback for lander.compile_ahead
    pub checks: bool,
    /// setting: 1 | file | rules: fallback for lander.compile_ahead
    pub at_once: usize,
    /// setting: 16 | file | rules: fallback for lander.compile_ahead
    pub length: usize,
    /// setting: 21600 | file | rules: fallback for lander.compile_ahead
    pub keep_seconds: u32,
    /// setting: 3600 | file | rules: fallback for lander.compile_ahead
    pub timeout_seconds: u32,
}

impl CompileAhead {
    /// As the journal keeps it.
    pub(crate) fn entry(&self) -> serde_json::Value {
        serde_json::json!(self)
    }
}

impl Default for CompileAhead {
    fn default() -> Self {
        Self {
            checks: false,
            at_once: 1,
            length: 16,
            keep_seconds: 21600,
            timeout_seconds: 3600,
        }
    }
}

/// What a group of a repository needs before it lands, where no rule says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum GroupProof {
    Full,
    Compile,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Settings {
    /// Read only by the check of landing rules. Each group has its full gate (#8822).
    #[serde(default)]
    pub(crate) group_proof: BTreeMap<String, GroupProof>,
    /// Repository for which the builder generates the built-in `checks-*` steps itself.
    /// setting: none | file | receiver: must match the builder's judge repository
    #[serde(default)]
    pub(crate) judge_repository: Option<String>,
    /// setting: empty | file | rules: fallback for lander.compile_ahead
    #[serde(default)]
    pub(crate) compile_ahead: BTreeMap<String, CompileAhead>,
    #[serde(default)]
    pub write_v5: bool,
    /// Write `landing-attempt.v6` and v7. Only once every reader of them runs.
    /// setting: false | file | rules: fallback for lander.write_scoped
    #[serde(default)]
    pub write_scoped: bool,
    /// Where `write_scoped` also writes `landing-attempt.v9`, for a repository train of
    /// one. Only once every reader of it runs and the receiver lists the repository.
    #[serde(default)]
    pub write_v9_repositories: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub recipe_wait: BTreeMap<String, RecipeWait>,
    /// Opt-in for shared repository trains (sole `repository` target) or unit trains.
    /// Unit trains also require the coordinated Forge receiver setting.
    #[serde(default)]
    pub train_repositories: std::collections::BTreeSet<String>,
    #[serde(default)]
    pub gate: Gate,
    pub hub: HubSettings,
    /// The root-owned landing settings, `file.lander.landing.v1` as TOML.
    pub landing: PathBuf,
    /// `OWNER/{repo}`: the full name of a repository on the forge.
    pub full_name: String,
    pub forge: Remote,
    /// The second host, which holds the staged merge.
    pub mirror: Remote,
    /// The installed `hgl-ai-checks`. Without it no change of the kit or of the
    /// contracts has a gate.
    #[serde(default)]
    pub checks: Option<PathBuf>,
    /// A pull request with one of these labels does not land. In whatever case.
    #[serde(default = "hold_labels")]
    pub hold_labels: Vec<String>,
    /// One with any of these starts no gate, and lands all the same once it is tested. A
    /// label that `hold_labels` has too is a hold.
    #[serde(default)]
    pub wait_labels: Vec<String>,
    #[serde(default)]
    pub wide: Wide,
    #[serde(default)]
    pub figures: Figures,
}

/// v2's `BLOCK_LABELS`, crates/gh/src/land/check.rs.
fn hold_labels() -> Vec<String> {
    ["hold", "freeze"].map(String::from).into()
}

impl Settings {
    fn read(path: &Path) -> Result<Self> {
        let settings: Self = load_from(path, "lander")?;
        settings.wide.check()?;
        for (repo, c) in &settings.compile_ahead {
            ensure!(
                settings.train_repositories.contains(repo)
                    && c.length > 0
                    && (1..=86400).contains(&c.keep_seconds)
                    && c.timeout_seconds > 0,
                "invalid compile_ahead settings for {repo}"
            );
        }
        settings.figures.check()?;
        ensure!(
            settings
                .recipe_wait
                .keys()
                .all(|r| hgl_ai_kit::hub::is_repo(r)),
            "invalid name in recipe_wait"
        );
        ensure!(
            settings
                .group_proof
                .keys()
                .all(|r| hgl_ai_kit::hub::is_repo(r)),
            "invalid name in group_proof"
        );
        ensure!(
            settings
                .judge_repository
                .as_deref()
                .is_none_or(hgl_ai_kit::hub::is_repo),
            "invalid name in judge_repository"
        );
        ensure!(
            settings
                .train_repositories
                .iter()
                .all(|r| hgl_ai_kit::hub::is_repo(r)),
            "invalid name in train_repositories"
        );
        ensure!(
            settings
                .full_name
                .strip_suffix("/{repo}")
                .is_some_and(|owner| !owner.is_empty() && !owner.contains(['/', '{', '}'])),
            "full_name is not OWNER/{{repo}}"
        );
        without_secret(&settings.forge.url).context("forge")?;
        without_secret(&settings.mirror.url).context("mirror")?;
        ensure!(
            settings.checks.as_ref().is_none_or(|p| p.is_absolute()),
            "checks is not an absolute path"
        );
        // An empty list cannot prove no-hold, including for legacy repositories.
        ensure!(
            (settings.write_v5 || !settings.hold_labels.is_empty())
                && settings.hold_labels.iter().all(|l| !l.trim().is_empty()),
            "hold_labels is empty or has an empty label"
        );
        ensure!(
            settings.wait_labels.iter().all(|l| !l.trim().is_empty()),
            "wait_labels has an empty label"
        );
        Ok(settings)
    }

    /// As the forge's evidence writes it.
    pub fn full(&self, repo: &str) -> String {
        self.full_name.replace("{repo}", repo).to_ascii_lowercase()
    }

    pub(crate) fn recipe_limits(&self, repo: &str) -> (usize, u32) {
        let local = self.recipe_wait.get(repo);
        let others = local
            .and_then(|r| r.min_others)
            .unwrap_or(self.figures.recipe_min_others);
        let trains = local
            .and_then(|r| r.max_trains)
            .unwrap_or(self.figures.recipe_max_trains);
        (others as usize, trains)
    }
}

pub struct Live {
    more_rounds: tokio::sync::Notify,
    path: PathBuf,
    state: Mutex<State>,
    refresh: tokio::sync::Mutex<()>,
}

struct State {
    host: Settings,
    effective: Settings,
    rules: Operating,
    file_error: Option<String>,
    rules_error: Option<String>,
}

impl Live {
    /// The first read has no last good value to keep.
    pub fn open(path: &Path) -> Result<Self> {
        let host = Settings::read(path)?;
        Ok(Self {
            path: path.into(),
            more_rounds: Default::default(),
            state: Mutex::new(State {
                effective: host.clone(),
                host,
                rules: Operating::default(),
                file_error: None,
                rules_error: None,
            }),
            refresh: tokio::sync::Mutex::new(()),
        })
    }

    /// Only the first waiter for round admission needs waking.
    pub(crate) async fn more_rounds(&self) {
        self.more_rounds.notified().await;
    }

    fn set_effective(&self, state: &mut State, settings: Settings) {
        if settings.figures.repository_rounds > state.effective.figures.repository_rounds {
            self.more_rounds.notify_one();
        }
        state.effective = settings;
    }

    /// Refresh from the same record used for batch and flow. A failed read or
    /// invalid combination keeps the last good operating rules.
    pub(crate) async fn refresh_rules(
        &self,
        hub: &dyn hgl_ai_kit::hub::Hub,
    ) -> Result<Option<hgl_ai_kit::hub::Doc>> {
        let _refresh = self.refresh.lock().await;
        let read = hub.doc_get(crate::review_policy::PolicyDoc::RULES).await;
        let candidate = match &read {
            Ok(doc) => Operating::read(doc.as_ref().map(|d| &d.value)),
            Err(_) => Err(anyhow::anyhow!("cannot read lander operating rules")),
        };
        let mut state = self.state.lock().expect("settings");
        let result = candidate.and_then(|rules| {
            let file = Settings::read(&self.path);
            let host = file.as_ref().unwrap_or(&state.host);
            let effective = rules.effective(host.clone())?;
            self.set_effective(&mut state, effective);
            if let Ok(host) = file {
                state.host = host;
                state.file_error = None;
            }
            state.rules = rules;
            Ok(())
        });
        state.rules_error = result.as_ref().err().map(|e| format!("{e:#}"));
        read.map_err(Into::into)
    }

    pub fn current(&self) -> Settings {
        self.snapshot(None)
    }

    /// The service's own settings in force without the rules, which are its defaults, and
    /// those with the rules. Both are of one reading of the file.
    pub(crate) fn captured(&self) -> (Settings, Settings) {
        let state = self.refreshed();
        (state.host.clone(), state.effective.clone())
    }

    pub(crate) fn for_repo(&self, repo: &str) -> Settings {
        self.snapshot(Some(repo))
    }

    /// The state after another look at the file.
    fn refreshed(&self) -> std::sync::MutexGuard<'_, State> {
        let mut state = self.state.lock().expect("settings");
        match Settings::read(&self.path).and_then(|host| {
            if host != state.host {
                let effective = state.rules.effective(host.clone())?;
                self.set_effective(&mut state, effective);
                state.host = host;
            }
            Ok(())
        }) {
            Ok(()) => state.file_error = None,
            Err(e) => {
                let why = crate::redact::redact(&format!("{e:#}"));
                if state.file_error.as_ref() != Some(&why) {
                    tracing::warn!(%why, "invalid settings, the last good ones stay in force");
                }
                state.file_error = Some(why);
            }
        }
        state
    }

    fn snapshot(&self, repo: Option<&str>) -> Settings {
        let state = self.refreshed();
        let mut settings = state.effective.clone();
        if let Some(repo) = repo {
            state.rules.apply_repo(&mut settings, repo);
        }
        settings
    }

    pub(crate) fn rules_shown(&self) -> (String, Option<String>) {
        let state = self.state.lock().expect("settings");
        let rows = state.rules.repositories().into_iter().map(|repo| {
            let mut s = state.effective.clone();
            state.rules.apply_repo(&mut s, repo);
            format!(
                "{repo}: {}, gate.stop_on_failure {}, recipe_wait {:?}, hold_labels {:?}, write_version_five {}, train {}, compile_ahead {}",
                s.wide.line(), s.gate.stop_on_failure, s.recipe_limits(repo), s.hold_labels,
                s.write_v5, s.train_repositories.contains(repo),
                s.compile_ahead.get(repo).map_or("off".into(), |c| format!("{c:?}"))
            )
        }).collect::<Vec<_>>();
        let line = if rows.is_empty() {
            "service defaults for repository policy".into()
        } else {
            rows.join(", ")
        };
        (line, state.rules_error.clone())
    }

    /// What is in force, and why the file is not where it differs.
    pub fn shown(&self) -> (String, Option<String>) {
        let settings = self.current();
        let labels = settings.hold_labels.join(", ");
        let line = format!(
            "{}, {}, gate.stop_on_failure {}, train_repositories {:?}, recipe_wait {:?}, compile_ahead {:?}, hold_labels [{labels}]",
            settings.figures.line(),
            settings.wide.line(),
            settings.gate.stop_on_failure,
            settings.train_repositories,
            settings.recipe_wait,
            settings.compile_ahead
        );
        let line = if settings.group_proof.is_empty() {
            line
        } else {
            format!("{line}, group_proof {:?}", settings.group_proof)
        };
        let line = match &settings.judge_repository {
            None => line,
            Some(repo) => format!("{line}, judge_repository {repo}"),
        };
        let line = if settings.wait_labels.is_empty() {
            line
        } else {
            format!("{line}, wait_labels [{}]", settings.wait_labels.join(", "))
        };
        let line = if settings.write_v5 {
            format!("{line}, write_v5 true")
        } else {
            line
        };
        let line = if settings.write_scoped {
            format!("{line}, write_scoped true")
        } else {
            line
        };
        let line = if settings.write_v9_repositories.is_empty() {
            line
        } else {
            let on = &settings.write_v9_repositories;
            format!("{line}, write_v9_repositories {on:?}")
        };
        (
            line,
            self.state.lock().expect("settings").file_error.clone(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "[lander]\nlanding='landing.toml'\nfull_name='Acme/{repo}'\n\
        hub={url='nats://hub',credential='seed'}\n\
        forge={url='https://forge/{repo}.git'}\nmirror={url='https://second/{repo}.git'}\n";

    #[tokio::test]
    async fn operating_rules_change_and_revert_live() -> Result<()> {
        use hgl_ai_kit::hub::{Hub, memory::MemoryHub};
        use serde_json::json;

        let (hub, _) = MemoryHub::scripted();
        let lander = hub.connect("lander");
        let writer = hub.connect("rules");
        let key = crate::review_policy::PolicyDoc::RULES;
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            format!(
                "{FILE}train_repositories=['other']\n[lander.recipe_wait.demo]\nmin_others=7\n[lander.figures]\nreview_search_limit=500\n"
            ),
        )?;
        let live = Live::open(file.path())?;
        live.refresh_rules(&lander).await?;
        assert_eq!(live.for_repo("demo").recipe_limits("demo"), (7, 2));
        assert!(!live.for_repo("demo").train_repositories.contains("demo"));

        assert_eq!(live.current().figures.review().search, 500);
        let saved = writer
            .doc_create(
                key,
                json!({
                    "coordinator": {"review_search_limit": 700}
                }),
            )
            .await?;
        live.refresh_rules(&lander).await?;
        assert_eq!(live.current().figures.review().search, 700);

        let bad = json!({"coordinator": {"review_search_limit": 0}});
        let saved = writer.doc_update(key, bad, saved).await?;
        live.refresh_rules(&lander).await?;
        assert_eq!(live.current().figures.review().search, 700);
        assert!(
            live.rules_shown()
                .1
                .unwrap()
                .contains("review_search_limit")
        );

        // Seed the reader directly. The writer needs the lander responder to
        // accept publishing a train membership change.
        let doc = json!({"lander": {
            "figures": {"ask_seconds": 11, "batch": 0, "overdue_seconds": 20, "review_search_limit": 900},
            "batch": {"demo": 9},
            "wide": {"demo": {"at_once": 0, "hours": "23:00-02:00"}},
            "gate": {"demo": {"stop_on_failure": false}},
            "recipe_wait": {"demo": {"max_trains": 3}},
            "write_version_five": {"demo": true},
            "hold_labels": {"demo": []},
            "train_repositories": {"demo": true, "other": false}
        }});
        let saved = writer.doc_update(key, doc.clone(), saved).await?;
        live.refresh_rules(&lander).await?;
        let demo = live.for_repo("demo");
        assert_eq!(demo.figures.ask_seconds, 11);
        assert_eq!(demo.figures.review().search, 500);
        assert_eq!(demo.figures.batch, 16);
        assert_eq!(demo.recipe_limits("demo"), (7, 3));
        assert_eq!(demo.wide.at_once, 0);
        assert_eq!(demo.wide.hours, "23:00-02:00");
        assert!(!demo.gate.stop_on_failure);
        assert!(demo.write_v5 && demo.hold_labels.is_empty());
        assert!(demo.train_repositories.contains("demo"));
        assert!(!live.for_repo("other").train_repositories.contains("other"));
        assert_eq!(live.for_repo("other").wide, Wide::default());
        assert_eq!(
            Figures::default()
                .for_command(&lander)
                .await
                .overdue_seconds,
            20
        );

        let mut bad = doc;
        bad["lander"]["figures"]["ask_seconds"] = json!(0);
        let saved = writer.doc_update(key, bad, saved).await?;
        live.refresh_rules(&lander).await?;
        assert_eq!(live.for_repo("demo"), demo);
        assert!(live.rules_shown().1.is_some());

        let bad = json!({"lander": {"hold_labels": {"demo": []}}});
        let saved = writer.doc_update(key, bad, saved).await?;
        live.refresh_rules(&lander).await?;
        assert_eq!(live.for_repo("demo"), demo);
        assert!(live.rules_shown().1.unwrap().contains("hold_labels"));

        writer.doc_update(key, json!({}), saved).await?;
        live.refresh_rules(&lander).await?;
        let demo = live.for_repo("demo");
        assert_eq!(demo.wide, Wide::default());
        assert_eq!(
            demo.figures,
            Figures {
                review_search_limit: 500,
                ..Figures::default()
            }
        );
        assert_eq!(demo.recipe_limits("demo"), (7, 2));
        assert!(demo.gate.stop_on_failure && !demo.write_v5);
        assert_eq!(demo.hold_labels, hold_labels());
        assert!(!demo.train_repositories.contains("demo"));
        assert!(demo.train_repositories.contains("other"));
        assert!(live.rules_shown().1.is_none());
        Ok(())
    }

    #[tokio::test]
    async fn compile_ahead_and_scoped_marks_are_live_rules_over_the_file() -> Result<()> {
        use hgl_ai_kit::hub::{Hub, memory::MemoryHub};
        use serde_json::{Value, json};

        let (hub, _) = MemoryHub::scripted();
        let (lander, writer) = (hub.connect("lander"), hub.connect("rules"));
        let key = crate::review_policy::PolicyDoc::RULES;
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            format!(
                "{FILE}write_scoped=true\ntrain_repositories=['demo','other']\n\
                 [lander.compile_ahead.demo]\nat_once=3\n"
            ),
        )?;
        let live = Live::open(file.path())?;
        let mut revision = writer.doc_create(key, json!({})).await?;
        let mut set = async |rules: Value| -> Result<Option<String>> {
            let doc = json!({"lander":rules});
            revision = writer.doc_update(key, doc, revision).await?;
            live.refresh_rules(&lander).await?;
            Ok(live.rules_shown().1)
        };
        let ahead = |repo: &str| live.for_repo(repo).compile_ahead.get(repo).copied();
        let file_entry = CompileAhead {
            at_once: 3,
            ..Default::default()
        };
        assert_eq!((ahead("demo"), ahead("other")), (Some(file_entry), None));

        // `off` goes before the file's entry. A field of a later contract is left out.
        let entry = json!({
            "at_once":0,"length":4,"keep_seconds":60,"timeout_seconds":90,"checks":true,"new":1
        });
        let rules = json!({"write_scoped":false,"compile_ahead":{"demo":"off","other":entry}});
        assert_eq!(set(rules).await?, None);
        assert!(!live.current().write_scoped && !live.for_repo("demo").write_scoped);
        let other = CompileAhead {
            checks: true,
            at_once: 0,
            length: 4,
            keep_seconds: 60,
            timeout_seconds: 90,
        };
        assert_eq!((ahead("demo"), ahead("other")), (None, Some(other)));
        assert!(live.rules_shown().0.contains("compile_ahead off"));
        // The defaults that a check of the rules goes by stay those of the file.
        assert_eq!(live.captured().0.compile_ahead["demo"], file_entry);

        // Without the train an entry cannot work, whoever made it. `off` can.
        let train = json!({"demo":false});
        for bad in [
            json!({"train_repositories":train}),
            json!({"compile_ahead":{"new":entry}}),
        ] {
            assert!(set(bad).await?.unwrap().contains("compile_ahead entry for"));
            assert_eq!(ahead("other"), Some(other));
        }
        let off = json!({"train_repositories":train,"compile_ahead":{"demo":"off"}});
        assert_eq!(set(off).await?, None);

        assert_eq!(set(json!({})).await?, None);
        assert!(live.current().write_scoped);
        assert_eq!((ahead("demo"), ahead("other")), (Some(file_entry), None));
        Ok(())
    }

    #[test]
    fn compile_limits_are_live_and_opt_in() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), FILE)?;
        let live = Live::open(file.path())?;
        assert!(live.current().compile_ahead.is_empty());
        let write = |n, keep| {
            std::fs::write(
                file.path(),
                format!(
                    "{FILE}train_repositories=['demo']\n[lander.compile_ahead.demo]\nat_once={n}\nlength=4\nkeep_seconds={keep}\n"
                ),
            )
        };
        write(3, 86400)?;
        assert_eq!(live.current().compile_ahead["demo"].at_once, 3);
        write(0, 3600)?;
        assert_eq!(live.current().compile_ahead["demo"].at_once, 0);
        write(1, 86401)?;
        assert_eq!(live.current().compile_ahead["demo"].at_once, 0);
        assert!(live.shown().1.is_some());
        Ok(())
    }

    #[test]
    fn recipe_limits_are_live_with_independent_repository_overrides() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), FILE)?;
        let live = Live::open(file.path())?;
        assert_eq!(live.current().recipe_limits("demo"), (4, 2));
        std::fs::write(
            file.path(),
            format!(
                "{FILE}[lander.figures]\nrecipe_min_others=6\nrecipe_max_trains=3\n[lander.recipe_wait.demo]\nmax_trains=0\n"
            ),
        )?;
        assert_eq!(live.current().recipe_limits("demo"), (6, 0));
        assert_eq!(live.current().recipe_limits("other"), (6, 3));
        std::fs::write(
            file.path(),
            format!("{FILE}[lander.recipe_wait.demo]\nmin_others=-1\n"),
        )?;
        assert_eq!(live.current().recipe_limits("demo"), (6, 0));
        assert!(live.shown().1.is_some());
        Ok(())
    }

    #[test]
    fn a_change_is_live_and_a_bad_value_keeps_the_last_good_one() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let write = |tail: &str| std::fs::write(file.path(), format!("{FILE}{tail}"));
        write("")?;
        let live = Live::open(file.path())?;
        assert_eq!(live.current().figures, Figures::default());
        assert!(live.current().gate.stop_on_failure);
        write("[lander.gate]\nstop_on_failure=false\n")?;
        assert!(!live.current().gate.stop_on_failure);
        write("[lander.gate]\nstop_on_failure='false'\n")?;
        let (line, error) = live.shown();
        assert!(line.contains("gate.stop_on_failure false") && error.is_some());
        write("")?;
        assert!(live.current().gate.stop_on_failure);
        write("[lander.figures]\nretry_seconds=7\n")?;
        assert_eq!(live.current().figures.retry_seconds, 7);
        assert_eq!(live.current().figures.refusal_retry_seconds, 3);
        assert_eq!(live.current().figures.batch, 16);
        assert_eq!(live.current().figures.trains, 4);
        assert_eq!(live.current().figures.train_reads, 4);
        assert_eq!(live.current().figures.red_builds, 24);
        assert_eq!(live.current().figures.train_recheck_seconds, 180);
        assert!(live.current().train_repositories.is_empty());
        assert_eq!(live.current().figures.stack_ahead, 0);
        assert!(live.shown().1.is_none());
        write("[lander.figures]\nretry_seconds=7\nbatch=0\ntrain_recheck_seconds=0\n")?;
        assert_eq!(live.current().figures.batch, 0);
        assert_eq!(live.current().figures.train_recheck_seconds, 0);
        let (line, error) = live.shown();
        assert!(line.contains("batch 0") && error.is_none());
        for bad in [
            "retry_seconds=0",
            "refusal_retry_seconds=0",
            "retry_seconds='x'",
            "retry=5",
            "page_bytes=0",
            "risk_seconds=0",
            "repository_rounds=0",
            "gates_ahead=0",
            "train_reads=0",
            "batch=-1",
            "trains=-1",
            "red_builds=-1",
            "stack_ahead=-1",
            "page_bytes=100000000",
            "lease_refreshes=1",
            "override_wait_seconds=0",
            "override_wait_seconds=300",
            "override_judge_seconds=0",
            "override_late_seconds=59",
            "overdue_seconds=0",
            "not_ready_seconds=0",
            "override_request_seconds=0",
            "attempts_counted=100000",
            "attempts_counted=200\nattempts_reason_chars=100000",
        ] {
            write(&format!("[lander.figures]\n{bad}\n"))?;
            assert_eq!(live.current().figures.retry_seconds, 7, "{bad}");
            let (line, why) = live.shown();
            assert!(line.contains("retry_seconds 7"), "{line}");
            assert!(why.is_some(), "{bad}");
        }
        write("[lander.figures]\nretry_seconds=9\nrefusal_retry_seconds=5\n")?;
        assert_eq!(live.current().figures.refusal_retry_seconds, 5);
        assert_eq!(live.current().figures.retry_seconds, 9);
        assert!(live.shown().1.is_none());
        Ok(())
    }

    #[test]
    fn the_figures_that_were_compiled_in_can_be_set() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), FILE)?;
        let live = Live::open(file.path())?;
        let shown = |f: &Figures| {
            (
                f.overdue_seconds,
                f.override_request_seconds,
                f.attempts_counted,
                f.attempts_reason_chars,
            )
        };
        assert_eq!(shown(&live.current().figures), (1800, 300, 20, 200));
        let set = "overdue_seconds=60\noverride_request_seconds=7\n\
            attempts_counted=300\nattempts_reason_chars=100\n";
        std::fs::write(file.path(), format!("{FILE}[lander.figures]\n{set}"))?;
        assert_eq!(shown(&live.current().figures), (60, 7, 300, 100));
        assert!(live.shown().1.is_none());
        // A command has no last good figures, and a bad one does not stop it.
        let of = |text: &str| Figures::of_command(Some(toml::from_str(text).unwrap()));
        assert_eq!(shown(&of(set).0), (60, 7, 300, 100));
        let (figures, why) = of("overdue_seconds=0");
        assert_eq!(figures, Figures::default());
        assert!(why.unwrap().contains("overdue_seconds"));
        assert_eq!(Figures::of_command(None), (Figures::default(), None));
        Ok(())
    }

    #[test]
    fn internal_tuning_figures_have_defaults_and_bounds() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let write = |tail: &str| std::fs::write(file.path(), format!("{FILE}{tail}"));
        write("")?;
        let live = Live::open(file.path())?;
        let d = live.current().figures;
        assert_eq!(d.override_merge_tries, 3);
        assert_eq!(d.decision_recovery_tries, 3);
        assert_eq!(d.evidence_head_pages, 16);
        assert_eq!(d.evidence_batch, 1);
        assert_eq!(d.evidence_page_cache, 32);
        assert_eq!(d.evidence_index_rows, 256);
        assert_eq!(d.evidence_index_cache, 64);
        assert_eq!(d.evidence_missing_ranges, 4096);
        assert_eq!(d.dispatch_compact_batch, 32);
        assert_eq!(d.renew_listed_bytes, 256 << 10);
        assert_eq!(d.renew_listed_line_chars, 1024);
        assert_eq!(d.receiver_error_chars, 100);

        let set = "[lander.figures]\n\
            override_merge_tries=5\n\
            decision_recovery_tries=2\n\
            evidence_head_pages=8\n\
            evidence_batch=32\n\
            evidence_page_cache=0\n\
            evidence_index_rows=2\n\
            evidence_index_cache=0\n\
            evidence_missing_ranges=128\n\
            dispatch_compact_batch=4\n\
            renew_listed_bytes=4096\n\
            renew_listed_line_chars=256\n\
            receiver_error_chars=24\n";
        write(set)?;
        let f = live.current().figures;
        assert_eq!(f.override_merge_tries, 5);
        assert_eq!(f.decision_recovery_tries, 2);
        assert_eq!(f.evidence_head_pages, 8);
        assert_eq!(f.evidence_batch, 32);
        assert_eq!(f.evidence_page_cache, 0);
        assert_eq!(f.evidence_index_rows, 2);
        assert_eq!(f.evidence_index_cache, 0);
        assert_eq!(f.evidence_missing_ranges, 128);
        assert_eq!(f.dispatch_compact_batch, 4);
        assert_eq!(f.renew_listed_bytes, 4096);
        assert_eq!(f.renew_listed_line_chars, 256);
        assert_eq!(f.receiver_error_chars, 24);
        let (line, why) = live.shown();
        assert!(why.is_none(), "{why:?}");
        for expected in [
            "override_merge_tries 5",
            "decision_recovery_tries 2",
            "evidence_head_pages 8",
            "evidence_batch 32",
            "evidence_page_cache 0",
            "evidence_index_rows 2",
            "evidence_index_cache 0",
            "evidence_missing_ranges 128",
            "dispatch_compact_batch 4",
            "renew_listed_bytes 4096",
            "renew_listed_line_chars 256",
            "receiver_error_chars 24",
        ] {
            assert!(line.contains(expected), "{line}");
        }

        write("[lander.figures]\nevidence_index_rows=2048\n")?;
        assert_eq!(live.current().figures.evidence_index_rows, 2048);
        assert!(live.shown().1.is_none());

        for bad in [
            "override_merge_tries=0",
            "decision_recovery_tries=0",
            "evidence_head_pages=0",
            "evidence_batch=0",
            "evidence_page_cache=-1",
            "evidence_index_rows=0",
            "evidence_index_rows=1",
            "evidence_index_rows=2049",
            "evidence_index_cache=-1",
            "evidence_missing_ranges=0",
            "evidence_head_pages=20000",
            "evidence_missing_ranges=20000",
            "dispatch_compact_batch=0",
            "renew_listed_bytes=0",
            "renew_listed_line_chars=0",
            "renew_listed_line_chars=255",
            "receiver_error_chars=0",
        ] {
            write(&format!("[lander.figures]\n{bad}\n"))?;
            assert_eq!(live.current().figures.evidence_index_rows, 2048, "{bad}");
            assert!(live.shown().1.is_some(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn the_search_limit_has_the_coordinators_default_and_range() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let write = |n: &str| {
            let figures = format!("[lander.figures]\nreview_search_limit={n}\n");
            std::fs::write(file.path(), format!("{FILE}{figures}"))
        };
        std::fs::write(file.path(), FILE)?;
        let live = Live::open(file.path())?;
        assert_eq!(live.current().figures.review_search_limit, 100_000);
        for good in [1, 10_000_000, 500] {
            write(&good.to_string())?;
            assert_eq!(live.current().figures.review_search_limit, good);
            assert!(live.shown().1.is_none(), "{good}");
        }
        for bad in ["0", "-1", "10000001", "1.5", "'9'"] {
            write(bad)?;
            assert_eq!(live.current().figures.review_search_limit, 500, "{bad}");
            let (line, why) = live.shown();
            assert!(line.contains("review_search_limit 500"), "{line}");
            assert!(why.is_some(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn the_judges_text_limits_have_the_coordinators_defaults_and_ranges() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), FILE)?;
        let live = Live::open(file.path())?;
        assert_eq!(live.current().figures.review(), Limits::default());
        type Slot = fn(&Limits) -> usize;
        let keys: [(&str, usize, Slot); 4] = [
            ("review_value_bytes", 128, |l| l.value_bytes),
            ("review_reason_bytes", 256, |l| l.reason_bytes),
            ("policy_id_bytes", 80, |l| l.policy_id_bytes),
            ("policy_error_bytes", 512, |l| l.policy_error_bytes),
        ];
        for (key, default, slot) in keys {
            let write = |n: &str| {
                let figures = format!("[lander.figures]\n{key}={n}\n");
                std::fs::write(file.path(), format!("{FILE}{figures}"))
            };
            std::fs::write(file.path(), FILE)?;
            assert_eq!(slot(&live.current().figures.review()), default, "{key}");
            for good in [16, 16_384, 77] {
                write(&good.to_string())?;
                assert_eq!(slot(&live.current().figures.review()), good, "{key}");
                assert!(live.shown().1.is_none(), "{key} {good}");
            }
            for bad in ["15", "16385", "-1", "'99'"] {
                write(bad)?;
                assert_eq!(slot(&live.current().figures.review()), 77, "{key} {bad}");
                let (line, why) = live.shown();
                assert!(line.contains(&format!("{key} 77")), "{line}");
                assert!(why.is_some(), "{key} {bad}");
            }
        }
        Ok(())
    }

    #[test]
    fn scoped_marks_are_written_only_where_the_host_says_so() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), FILE)?;
        let live = Live::open(file.path())?;
        assert!(!live.current().write_scoped);
        assert!(!live.shown().0.contains("write_scoped"));
        std::fs::write(file.path(), format!("{FILE}write_scoped=true\n"))?;
        assert!(live.current().write_scoped);
        assert!(live.shown().0.ends_with(", write_scoped true"));
        // A host that has it on already writes no v9 before it says so.
        assert!(live.current().write_v9_repositories.is_empty());
        std::fs::write(
            file.path(),
            format!("{FILE}write_scoped=true\nwrite_v9_repositories=['demo']\n"),
        )?;
        assert!(live.for_repo("demo").write_v9_repositories.contains("demo"));
        assert!(
            live.shown()
                .0
                .ends_with(", write_v9_repositories {\"demo\"}")
        );
        Ok(())
    }

    #[test]
    fn an_empty_hold_list_requires_flow_mode() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(
            file.path(),
            format!("{FILE}write_v5=true\nhold_labels=[]\n"),
        )?;
        let settings = Settings::read(file.path())?;
        assert!(settings.write_v5 && settings.hold_labels.is_empty());
        Ok(())
    }
    #[test]
    fn the_hold_labels_can_be_renamed_but_not_turned_off() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let write = |labels: &str| std::fs::write(file.path(), format!("{FILE}{labels}"));
        write("")?;
        let live = Live::open(file.path())?;
        assert_eq!(live.current().hold_labels, ["hold", "freeze"]);
        assert!(live.shown().0.ends_with("hold_labels [hold, freeze]"));
        write("hold_labels=['wait']\n")?;
        assert_eq!(live.current().hold_labels, ["wait"]);
        for bad in ["[]", "['']", "['hold',' ']", "'hold'"] {
            write(&format!("hold_labels={bad}\n"))?;
            assert_eq!(live.current().hold_labels, ["wait"], "{bad}");
            assert!(live.shown().1.is_some(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn the_wait_labels_are_live_and_none_by_default() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let write = |labels: &str| std::fs::write(file.path(), format!("{FILE}{labels}"));
        write("")?;
        let live = Live::open(file.path())?;
        assert!(live.current().wait_labels.is_empty());
        write("wait_labels=['later']\n")?;
        assert_eq!(live.for_repo("demo").wait_labels, ["later"]);
        assert_eq!(live.current().hold_labels, hold_labels());
        assert!(live.shown().0.ends_with("wait_labels [later]"));
        write("wait_labels=[' ']\n")?;
        assert_eq!(live.current().wait_labels, ["later"]);
        assert!(live.shown().1.unwrap().contains("wait_labels"));
        Ok(())
    }

    #[test]
    fn the_checks_program_is_named_by_an_absolute_path() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        for (line, good) in [
            ("", true),
            ("checks='/opt/checks'\n", true),
            ("checks='checks'\n", false),
            ("checks=''\n", false),
        ] {
            std::fs::write(file.path(), format!("{FILE}{line}"))?;
            assert_eq!(Settings::read(file.path()).is_ok(), good, "{line}");
        }
        Ok(())
    }

    #[test]
    fn a_url_with_a_secret_in_it_is_refused_without_its_value() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        for (url, good) in [
            ("https://user:hidden@forge/{repo}.git", false),
            ("https://hidden@forge/{repo}.git", false),
            ("HTTP://:hidden@forge/{repo}.git", false),
            ("ssh://git:hidden@forge/{repo}.git", false),
            ("https://user:hidden@/{repo}.git", false),
            ("https://forge:3000/{repo}.git", true),
            ("ssh://git@forge/{repo}.git", true),
            ("git@forge:{repo}.git", true),
            ("/srv/git/{repo}.git", true),
        ] {
            for old in ["https://forge/{repo}.git", "https://second/{repo}.git"] {
                std::fs::write(file.path(), FILE.replace(old, url))?;
                let read = Settings::read(file.path());
                assert_eq!(read.is_ok(), good, "{url}");
                if let Err(e) = read {
                    assert!(!format!("{e:#}").contains("hidden"), "{e:#}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn a_credential_that_others_can_read_is_refused_without_its_value() -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let file = tempfile::NamedTempFile::new()?;
        std::fs::write(file.path(), "token example\n")?;
        let remote = Remote {
            url: "https://forge/{repo}.git".into(),
            credential: Some(file.path().to_str().unwrap().into()),
        };
        let open = std::fs::Permissions::from_mode(0o644);
        std::fs::set_permissions(file.path(), open)?;
        let err = remote.endpoint("demo").err().unwrap().to_string();
        assert_eq!(err, "a Git credential is not private");
        std::fs::set_permissions(file.path(), std::fs::Permissions::from_mode(0o600))?;
        let endpoint = remote.endpoint("demo")?;
        assert_eq!(endpoint.url, "https://forge/demo.git");
        assert!(endpoint.auth == GitAuth::HttpAuthHeader("token example".into()));
        Ok(())
    }

    #[test]
    fn wide_settings_are_live_shown_and_bad_values_keep_last_good() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let write = |tail: &str| std::fs::write(file.path(), format!("{FILE}{tail}"));
        write("")?;
        let live = Live::open(file.path())?;
        assert_eq!(live.current().wide, Wide::default());
        assert_eq!(live.current().wide.at_once, 1);
        assert_eq!(live.current().wide.hours, "00:00-24:00");
        let (line, why) = live.shown();
        assert!(why.is_none());
        assert!(
            line.contains("wide.at_once 1, wide.hours 00:00-24:00"),
            "{line}"
        );

        for (at_once, hours) in [
            (0, "01:00-07:00"),
            (2, "21:00-03:00"),
            (3, "23:00-24:00"),
            (1, "23:00-00:00"),
            (1, "00:00-06:00"),
            (1, "00:00-24:00"),
        ] {
            let text = format!("[lander.wide]\nat_once={at_once}\nhours='{hours}'\n");
            write(&text)?;
            assert_eq!(
                live.current().wide,
                Wide {
                    at_once,
                    hours: hours.into(),
                }
            );
            let (line, why) = live.shown();
            assert!(why.is_none(), "{at_once} {hours}: {why:?}");
            assert!(
                line.contains(&format!("wide.at_once {at_once}, wide.hours {hours}")),
                "{line}"
            );
        }

        write("[lander.wide]\nat_once=2\nhours='01:00-07:00'\n")?;
        assert_eq!(live.current().wide.at_once, 2);
        assert_eq!(live.current().wide.hours, "01:00-07:00");

        for bad in [
            "at_once=-1",
            "at_once='x'",
            "at_once=1.5",
            "hours=''",
            "hours='any'",
            "hours='01:00'",
            "hours='1:00-07:00'",
            "hours='01:00-7:00'",
            "hours='01:00 - 07:00'",
            "hours='01:00-01:00'",
            "hours='00:00-00:00'",
            "hours='24:00-06:00'",
            "hours='24:00-24:00'",
            "hours='01:00-24:01'",
            "hours='25:00-07:00'",
            "hours='01:60-07:00'",
            "hours='01:00-07:60'",
            "hours='+1:00-07:00'",
            "hours='01:00-07:00Z'",
            "hours='01:00-07:00-08:00'",
            "hours=123",
            "extra=1",
        ] {
            write(&format!("[lander.wide]\n{bad}\n"))?;
            assert_eq!(live.current().wide.at_once, 2, "{bad}");
            assert_eq!(live.current().wide.hours, "01:00-07:00", "{bad}");
            let (line, why) = live.shown();
            assert!(
                line.contains("wide.at_once 2, wide.hours 01:00-07:00"),
                "{line}"
            );
            assert!(why.is_some(), "{bad}");
        }

        write("[lander.wide]\nat_once=1\nhours='02:00-06:00'\n")?;
        assert_eq!(live.current().wide.at_once, 1);
        assert_eq!(live.current().wide.hours, "02:00-06:00");
        assert!(live.shown().1.is_none());
        Ok(())
    }

    #[test]
    fn wide_hours_check_membership_and_next_opening() {
        let stamp = |s: &str| hgl_ai_kit::clock::parse_stamp(s).unwrap();
        let wide = |hours: &str| Wide {
            at_once: 1,
            hours: hours.into(),
        };
        let cases: &[(&str, &str, bool, Option<&str>)] = &[
            ("00:00-24:00", "20261218T000000Z", true, None),
            ("00:00-24:00", "20261218T235959Z", true, None),
            (
                "01:00-07:00",
                "20261218T005959Z",
                false,
                Some("20261218T010000Z"),
            ),
            ("01:00-07:00", "20261218T010000Z", true, None),
            ("01:00-07:00", "20261218T065959Z", true, None),
            (
                "01:00-07:00",
                "20261218T070000Z",
                false,
                Some("20261219T010000Z"),
            ),
            (
                "01:00-07:00",
                "20261231T080000Z",
                false,
                Some("20270101T010000Z"),
            ),
            (
                "21:00-03:00",
                "20261218T205959Z",
                false,
                Some("20261218T210000Z"),
            ),
            ("21:00-03:00", "20261218T210000Z", true, None),
            ("21:00-03:00", "20261218T235959Z", true, None),
            ("21:00-03:00", "20261219T000000Z", true, None),
            ("21:00-03:00", "20261219T025959Z", true, None),
            (
                "21:00-03:00",
                "20261219T030000Z",
                false,
                Some("20261219T210000Z"),
            ),
            (
                "23:00-24:00",
                "20261218T225959Z",
                false,
                Some("20261218T230000Z"),
            ),
            ("23:00-24:00", "20261218T230000Z", true, None),
            ("23:00-24:00", "20261218T235959Z", true, None),
            (
                "23:00-24:00",
                "20261219T000000Z",
                false,
                Some("20261219T230000Z"),
            ),
            (
                "23:00-00:00",
                "20261218T225959Z",
                false,
                Some("20261218T230000Z"),
            ),
            ("23:00-00:00", "20261218T230000Z", true, None),
            (
                "23:00-00:00",
                "20261219T000000Z",
                false,
                Some("20261219T230000Z"),
            ),
            ("00:00-06:00", "20261218T000000Z", true, None),
            (
                "00:00-06:00",
                "20261218T060000Z",
                false,
                Some("20261219T000000Z"),
            ),
        ];
        for &(hours, now, allowed, expected_next) in cases {
            let w = wide(hours);
            let t = stamp(now);
            assert_eq!(w.allows(t), allowed, "{hours} at {now}");
            let got = w.next_open(t).map(hgl_ai_kit::clock::utc_stamp);
            assert_eq!(got.as_deref(), expected_next, "{hours} at {now}");
        }
    }

    #[test]
    fn judge_repository_is_validated_and_live() -> Result<()> {
        let file = tempfile::NamedTempFile::new()?;
        let write = |more: &str| std::fs::write(file.path(), format!("{FILE}{more}"));
        write("")?;
        let live = Live::open(file.path())?;
        assert_eq!(live.current().judge_repository, None);
        assert!(!live.shown().0.contains("judge_repository"));
        write("judge_repository='demo'\n")?;
        assert_eq!(live.current().judge_repository.as_deref(), Some("demo"));
        assert!(live.shown().0.contains("judge_repository demo"));
        assert!(live.shown().1.is_none());
        write("judge_repository='bad/repo'\n")?;
        assert_eq!(live.current().judge_repository.as_deref(), Some("demo"));
        assert!(live.shown().1.unwrap().contains("judge_repository"));
        Ok(())
    }
}
