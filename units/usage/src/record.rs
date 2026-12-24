//! Subscription usage records (v2 `crates/proto/src/usage.rs`), shaped to
//! `doc.usage.account.v1`. No vendor account id, email or token is ever part of a record.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::str::FromStr;

use anyhow::{Result, bail};
use hgl_ai_kit::clock::parse_stamp;
use hgl_ai_kit::hub::{is_host, is_id, is_seat};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Hex digits of SHA-256 kept in an account fingerprint.
pub const ACCOUNT_HEX: usize = 12;
/// Lines of a source's text kept when they do not parse, and their length.
pub const MAX_UNPARSED: usize = 20;
pub const MAX_UNPARSED_CHARS: usize = 240;

/// v2's `Runtime`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Runtime {
    Claude,
    Codex,
    Agy,
    Kimi,
}

impl Runtime {
    pub const ALL: [Self; 4] = [Self::Claude, Self::Codex, Self::Agy, Self::Kimi];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Kimi => "kimi",
        }
    }
}

impl fmt::Display for Runtime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Runtime {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s {
            "claude" => Ok(Self::Claude),
            "codex" => Ok(Self::Codex),
            "agy" => Ok(Self::Agy),
            "kimi" => Ok(Self::Kimi),
            other => bail!("unknown runtime {other:?}"),
        }
    }
}

/// The fingerprint of a runtime's account id: the first [`ACCOUNT_HEX`] hex digits of its
/// SHA-256.
pub fn account_fingerprint(id: &str) -> String {
    let digest = Sha256::digest(id.as_bytes());
    let mut out = String::with_capacity(ACCOUNT_HEX);
    for b in &digest[..ACCOUNT_HEX / 2] {
        write!(&mut out, "{b:02x}").expect("writing hex to String");
    }
    out
}

pub fn check_account(a: &str) -> Result<()> {
    if a.len() == ACCOUNT_HEX
        && a.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        Ok(())
    } else {
        bail!("invalid account fingerprint {a:?}: expected 12 lowercase hex digits")
    }
}

/// Owner-given human labels, without account identifiers or control characters.
pub fn check_label(l: &str) -> Result<()> {
    let ok = !l.is_empty()
        && l.len() <= 32
        && l.starts_with(|c: char| c.is_ascii_alphanumeric())
        && l.chars()
            .all(|c| c.is_ascii_alphanumeric() || "_.-, ".contains(c));
    if ok {
        Ok(())
    } else {
        bail!(
            "invalid usage label {l:?}: up to 32 letters, digits, spaces, commas, dots, underscores or hyphens"
        )
    }
}

pub(crate) fn check_profile(p: &str) -> Result<()> {
    let ok = (1..=23).contains(&p.len())
        && p.starts_with(|c: char| c.is_ascii_lowercase())
        && p.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    if ok {
        Ok(())
    } else {
        bail!("invalid profile {p:?}")
    }
}

pub(crate) fn check_user(u: &str) -> Result<()> {
    let ok = (1..=32).contains(&u.len())
        && u.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && u.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-');
    if ok {
        Ok(())
    } else {
        bail!("invalid user {u:?}")
    }
}

pub fn check_stamp(s: &str) -> Result<()> {
    if parse_stamp(s).is_some() {
        Ok(())
    } else {
        bail!("invalid UTC stamp {s:?}: expected YYYYMMDDTHHMMSSZ")
    }
}

pub fn usage_key(runtime: Runtime, account: &str) -> String {
    format!("{runtime}.{account}")
}

pub fn usage_doc_name(runtime: Runtime, account: &str) -> String {
    format!("doc.usage.account.{}", usage_key(runtime, account))
}

pub fn label_doc_name(account: &str) -> String {
    format!("doc.usage.label.{account}")
}

pub fn forgotten_doc_name(account: &str) -> String {
    format!("doc.usage.forgotten.{account}")
}

pub fn rewrite_doc_name(request_id: &str) -> String {
    format!("doc.usage.rewrite.{request_id}")
}

/// One limit of a login.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageBucket {
    /// `all`, a model, `gemini`, `claude+gpt`.
    pub scope: String,
    /// `5h`, `week`, `month`, or `<minutes>m`.
    pub window: String,
    /// Percent used, 0 to 100; remaining is 100 - used.
    pub used_pct: f64,
    /// When the window resets; absent when the source gives none (a window not started).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

/// Observed exhaustion that still awaits a new window on this account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageExhaustion {
    pub scope: String,
    pub window: String,
    pub observed_at: String,
    pub resets_at: String,
    /// The plan that it was observed under; absent where that reading named none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
}

/// One entry for each window whose reset is after `observed`: the one with the latest
/// reset. Of the same reset the first stands, with the first plan that is known.
pub(crate) fn pending_exhaustion(
    entries: impl IntoIterator<Item = UsageExhaustion>,
    observed: &str,
) -> Vec<UsageExhaustion> {
    let observed = parse_stamp(observed);
    let mut pending = BTreeMap::<(String, String), UsageExhaustion>::new();
    for spent in entries {
        if parse_stamp(&spent.resets_at) <= observed {
            continue;
        }
        let key = (spent.scope.clone(), spent.window.clone());
        match pending.get_mut(&key) {
            Some(held) if held.resets_at > spent.resets_at => {}
            Some(held) if held.resets_at == spent.resets_at => {
                held.plan = held.plan.take().or(spent.plan);
            }
            _ => {
                pending.insert(key, spent);
            }
        }
    }
    pending.into_values().collect()
}

/// Forecast of when a window will be spent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForecastEntry {
    pub scope: String,
    pub window: String,
    pub spent_at: String,
}

/// One window held by an operator `rewrite`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorWindow {
    pub scope: String,
    pub window: String,
    pub until: String,
    pub request: String,
    pub place: u64,
}

/// One `limit_reached` value set aside by an operator `rewrite`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorLimit {
    pub limit: String,
    pub request: String,
    pub place: u64,
}

/// Operator holds active on a `doc.usage.account.<id>` document.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperatorHold {
    pub windows: Vec<OperatorWindow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub limit_reached: Vec<OperatorLimit>,
}

impl OperatorHold {
    /// Retain only set-aside limits whose rewrite still holds at least one window.
    pub fn prune_limits(&mut self) {
        self.limit_reached.retain(|limit| {
            self.windows
                .iter()
                .any(|w| w.request == limit.request && w.place == limit.place)
        });
    }

    pub fn holds(&self, scope: &str, window: &str) -> bool {
        self.windows
            .iter()
            .any(|w| w.scope == scope && w.window == window)
    }

    pub fn limit_set_aside(&self, limit: &str) -> bool {
        self.limit_reached.iter().any(|l| l.limit == limit)
    }
}

/// `doc.usage.account.<runtime>.<account>` (v2's `UsageRecord`, with `forecast`,
/// `operator`, `place`, `login` and `user` from `doc.usage.account.v1`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub runtime: Runtime,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// [`account_fingerprint`] of the runtime's account id.
    pub account: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The reporting host's label.
    pub host: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    /// When the source's numbers were true (UTC `YYYYMMDDTHHMMSSZ`).
    pub observed_at: String,
    /// When the collector ran (UTC `YYYYMMDDTHHMMSSZ`).
    pub collected_at: String,
    /// `collected_at - observed_at`, seconds.
    pub source_age_s: u64,
    pub buckets: Vec<UsageBucket>,
    /// Known reset deadlines surviving a newer observation in the same window.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub exhaustion: Vec<UsageExhaustion>,
    /// The limit the source says was reached, if any (codex `rate_limit_reached_type`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_reached: Option<String>,
    /// Source lines that did not parse, kept as they were (at most [`MAX_UNPARSED`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unparsed: Vec<String>,
    /// The account this login reported later as its current vendor account; a newer
    /// observation of it replaces the record and clears the mark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_by: Option<String>,
    /// When each window is forecast spent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub forecast: Vec<ForecastEntry>,
    /// Windows held by operator `rewrite` overrides and limits set aside by them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<OperatorHold>,
    /// Stream place of the last reading or rewrite folded into this document.
    pub place: u64,
    /// The login name on the host (`evt.bridge.account.v1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    /// The OS user of `host` that the login runs under (`evt.bridge.account.v1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<String>,
}

impl UsageRecord {
    /// A lower later reading cannot reopen a window before its observed reset.
    pub fn inherit_exhaustion(&mut self, previous: Option<&Self>) {
        self.exhaustion.clear();
        let Some(previous) = previous.filter(|previous| {
            previous.account == self.account && previous.runtime == self.runtime
        }) else {
            return;
        };
        let newly_exhausted = previous.buckets.iter().filter_map(|bucket| {
            let reset = bucket
                .resets_at
                .as_ref()
                .filter(|_| bucket.used_pct == 100.0)?;
            Some(UsageExhaustion {
                scope: bucket.scope.clone(),
                window: bucket.window.clone(),
                observed_at: previous.observed_at.clone(),
                resets_at: reset.clone(),
                plan: previous.plan.clone(),
            })
        });
        let entries = previous.exhaustion.iter().cloned().chain(newly_exhausted);
        self.exhaustion = pending_exhaustion(entries, &self.observed_at);
    }

    pub fn key(&self) -> String {
        usage_key(self.runtime, &self.account)
    }

    pub fn doc_name(&self) -> String {
        usage_doc_name(self.runtime, &self.account)
    }

    pub fn validate(&self) -> Result<()> {
        check_account(&self.account)?;
        if !is_host(&self.host) {
            bail!("invalid host {:?}", self.host);
        }
        if let Some(p) = &self.profile {
            check_profile(p)?;
        }
        if let Some(l) = &self.label {
            check_label(l)?;
        }
        if let Some(p) = &self.plan
            && p.is_empty()
        {
            bail!("empty plan");
        }
        if let Some(a) = &self.replaced_by {
            check_account(a)?;
        }
        if let Some(l) = &self.limit_reached
            && l.is_empty()
        {
            bail!("empty limit_reached");
        }
        if let Some(login) = &self.login
            && !is_seat(login)
        {
            bail!("invalid login {login:?}");
        }
        if let Some(user) = &self.user {
            check_user(user)?;
        }
        check_stamp(&self.observed_at)?;
        check_stamp(&self.collected_at)?;
        if self.place == 0 {
            bail!("place must be 1 or more");
        }
        for b in &self.buckets {
            if b.scope.is_empty() {
                bail!("empty bucket scope");
            }
            if !b.used_pct.is_finite() || !(0.0..=100.0).contains(&b.used_pct) {
                bail!("bucket used_pct out of range: {}", b.used_pct);
            }
            if let Some(r) = &b.resets_at {
                check_stamp(r)?;
            }
        }
        for spent in &self.exhaustion {
            if spent.scope.is_empty() {
                bail!("empty exhaustion scope");
            }
            if spent.plan.as_deref() == Some("") {
                bail!("empty exhaustion plan");
            }
            check_stamp(&spent.observed_at)?;
            check_stamp(&spent.resets_at)?;
        }
        for u in &self.unparsed {
            if u.chars().count() > MAX_UNPARSED_CHARS {
                bail!("unparsed line exceeds {MAX_UNPARSED_CHARS} chars");
            }
        }
        for f in &self.forecast {
            if f.scope.is_empty() {
                bail!("empty forecast scope");
            }
            check_stamp(&f.spent_at)?;
        }
        if let Some(op) = &self.operator {
            for w in &op.windows {
                if w.scope.is_empty() {
                    bail!("empty operator window scope");
                }
                check_stamp(&w.until)?;
                if !is_id(&w.request) {
                    bail!("invalid operator window request {:?}", w.request);
                }
                if w.place == 0 {
                    bail!("operator window place must be 1 or more");
                }
            }
            for l in &op.limit_reached {
                if l.limit.is_empty() {
                    bail!("empty operator limit");
                }
                if !is_id(&l.request) {
                    bail!("invalid operator limit request {:?}", l.request);
                }
                if l.place == 0 {
                    bail!("operator limit place must be 1 or more");
                }
            }
        }
        Ok(())
    }
}

/// `doc.usage.label.<account>`. A `None` label marks removal because `Hub` has no delete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageLabel {
    pub label: Option<String>,
    pub set_at: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprints_and_keys() {
        let fp = account_fingerprint("org-1/someone@example.com");
        assert_eq!(fp.len(), ACCOUNT_HEX);
        assert!(check_account(&fp).is_ok());
        assert_eq!(fp, account_fingerprint("org-1/someone@example.com"));
        assert_ne!(fp, account_fingerprint("org-2/someone@example.com"));
        assert_eq!(account_fingerprint(""), "e3b0c44298fc");
        for bad in [
            "",
            "E3B0C44298FC",
            "e3b0c44298f",
            "e3b0c44298fcx",
            "e3b0c4429.fc",
        ] {
            assert!(check_account(bad).is_err(), "{bad}");
        }
        assert_eq!(usage_key(Runtime::Codex, &fp), format!("codex.{fp}"));
        assert_eq!(
            usage_doc_name(Runtime::Codex, &fp),
            format!("doc.usage.account.codex.{fp}")
        );
        assert_eq!(label_doc_name(&fp), format!("doc.usage.label.{fp}"));
    }

    #[test]
    fn labels() {
        for ok in ["max-1", "a", "Team_B.2", "Claude, hub"] {
            assert!(check_label(ok).is_ok(), "{ok}");
        }
        for bad in ["", "-a", "a@b", "a*", &"x".repeat(33)] {
            assert!(check_label(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn record_round_trip() {
        let r = UsageRecord {
            profile: None,
            runtime: Runtime::Agy,
            account: account_fingerprint("x"),
            label: None,
            host: "build-1".into(),
            plan: None,
            observed_at: "20261127T175500Z".into(),
            collected_at: "20261127T175500Z".into(),
            source_age_s: 0,
            buckets: vec![UsageBucket {
                scope: "gemini".into(),
                window: "week".into(),
                used_pct: 19.0,
                resets_at: Some("20261203T135517Z".into()),
            }],
            exhaustion: vec![],
            limit_reached: None,
            unparsed: vec![],
            replaced_by: None,
            forecast: vec![],
            operator: None,
            place: 1,
            login: None,
            user: None,
        };
        r.validate().unwrap();
        let j = serde_json::to_string(&r).unwrap();
        assert!(
            !j.contains("label") && !j.contains("unparsed") && !j.contains("operator"),
            "{j}"
        );
        assert_eq!(serde_json::from_str::<UsageRecord>(&j).unwrap(), r);
        assert_eq!(r.doc_name(), format!("doc.usage.account.agy.{}", r.account));
        let mut bad = r.clone();
        bad.observed_at = "2026-11-27".into();
        assert!(bad.validate().is_err());
    }
}
