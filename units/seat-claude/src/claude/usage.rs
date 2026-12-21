//! What an account has left: v2's `collect_claude`, `claude_account` and `run_claude`
//! (`crates/usage/src/lib.rs`) and the claude parsers (`claude_login`, `claude_usage`,
//! `claude_reset`, `crates/usage/src/parse.rs`), behind `usage --account NAME`.
//!
//! The claude and the usage outputs are display text, not an API: a line that does not
//! parse is kept as it was, never an error. Probing costs no model turn: slash commands
//! only. No token is read into a kept value: the account fields alone, fingerprinted.
//! The counting of what is left moved with the usage unit (#2398): `usage show`, its
//! table and staleness are not this unit's.

use std::path::Path;
use std::sync::LazyLock;
use std::time::Duration;

use chrono::{DateTime, Utc};
use regex::Regex;
use serde::{Deserialize, Serialize};

use hgl_ai_kit::adaptor::stamp::account_fingerprint;
use hgl_ai_kit::adaptor::unattended;
use hgl_ai_kit::clock::utc_stamp;

/// Source lines kept that did not parse, at most (v2 `MAX_UNPARSED`).
pub const MAX_UNPARSED: usize = 20;
/// Characters of one such line kept (v2 `MAX_UNPARSED_CHARS`).
pub const MAX_UNPARSED_CHARS: usize = 240;

/// v2's `UsageBucket`: one limit of a login.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageBucket {
    pub scope: String,
    pub window: String,
    pub used_pct: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<String>,
}

/// v2's `UsageRecord`, as `collect` returns it, with the login's name (cmd.seat.usage.v1).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UsageRecord {
    pub runtime: &'static str,
    pub account: String,
    pub host: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<String>,
    pub observed_at: String,
    pub collected_at: String,
    pub source_age_s: u64,
    pub buckets: Vec<UsageBucket>,
    pub exhaustion: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_reached: Option<String>,
    pub unparsed: Vec<String>,
    pub login: String,
}

/// Buckets read from a source, and the lines that did not parse.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Parsed {
    pub buckets: Vec<UsageBucket>,
    pub unparsed: Vec<String>,
}

impl Parsed {
    fn keep(&mut self, line: &str) {
        if self.unparsed.len() < MAX_UNPARSED {
            self.unparsed.push(clip(line));
        }
    }

    /// No bucket at all: keep the text itself, so a reader sees what the source said.
    fn keep_all_if_empty(&mut self, text: &str) {
        if self.buckets.is_empty() && self.unparsed.is_empty() {
            for l in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
                self.keep(l);
            }
        }
    }
}

fn clip(line: &str) -> String {
    line.trim().chars().take(MAX_UNPARSED_CHARS).collect()
}

fn pct(s: &str) -> Option<f64> {
    s.trim()
        .trim_end_matches('%')
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|p| p.is_finite())
        .map(|p| p.clamp(0.0, 100.0))
}

/// The account fields of `claude auth status` (JSON); nothing else is read.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeAuth {
    #[serde(default)]
    logged_in: bool,
    org_id: Option<String>,
    email: Option<String>,
    plan_tier: Option<String>,
    subscription_type: Option<String>,
}

/// The login of `claude auth status`: its account id (`orgId/email`) and plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Login {
    pub id: String,
    pub plan: Option<String>,
}

/// `Err` says why there is no login (not signed in, unreadable output).
pub fn claude_login(json: &str) -> Result<Login, String> {
    let a: ClaudeAuth =
        serde_json::from_str(json).map_err(|_| "`claude auth status` is not the JSON expected")?;
    if !a.logged_in {
        return Err("not signed in".into());
    }
    let nonempty = |s: Option<String>| s.filter(|s| !s.trim().is_empty());
    let id = match (nonempty(a.org_id), nonempty(a.email)) {
        (Some(o), Some(e)) => format!("{o}/{e}"),
        (Some(x), None) | (None, Some(x)) => x,
        (None, None) => return Err("`claude auth status` names no orgId or email".into()),
    };
    Ok(Login {
        id,
        plan: nonempty(a.plan_tier).or(nonempty(a.subscription_type)),
    })
}

static CLAUDE_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^Current (?P<what>week|session)(?: \((?P<scope>[^)]*)\))?\s*:\s*(?P<pct>\d+(?:\.\d+)?)\s*% used(?:\s*·\s*day\s+\d+\s+of\s+\d+)?(?:\s*·\s*resets\s+(?P<reset>.+?))?\s*$",
    )
    .unwrap()
});

static CLAUDE_RESET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:(?P<mon>[A-Za-z]{3})[A-Za-z]*\.? (?P<day>\d{1,2}),?\s+(?:at\s+)?)?(?P<h>\d{1,2})(?::(?P<m>\d{2}))?\s*(?P<ap>am|pm|AM|PM)\s*(?:\((?P<tz>[^)]+)\))?$",
    )
    .unwrap()
});

/// `claude -p "/usage"`: one bucket per `Current week|session (...)` line; the usage
/// breakdown after `What's contributing` is ignored.
pub fn claude_usage(text: &str, now: DateTime<Utc>) -> Parsed {
    let mut p = Parsed::default();
    for raw in text.lines() {
        let line = raw.trim();
        if line.starts_with("What's contributing") || line.starts_with("What’s contributing") {
            break;
        }
        if line.is_empty() {
            continue;
        }
        let Some(c) = CLAUDE_LINE.captures(line) else {
            if line.starts_with("Current") || line.contains('%') {
                p.keep(line);
            }
            continue;
        };
        let Some(used_pct) = pct(&c["pct"]) else {
            p.keep(line);
            continue;
        };
        let scope = match c.name("scope").map(|m| m.as_str().trim()) {
            None | Some("all models") | Some("") => "all".to_string(),
            Some(s) => s.to_lowercase(),
        };
        let window = if &c["what"] == "session" {
            "5h"
        } else {
            "week"
        }
        .to_string();
        let resets_at = match c.name("reset") {
            None => None,
            Some(r) => {
                let t = claude_reset(r.as_str(), now);
                if t.is_none() {
                    p.keep(line);
                }
                t.map(utc_stamp)
            }
        };
        p.buckets.push(UsageBucket {
            scope,
            window,
            used_pct,
            resets_at,
        });
    }
    p.keep_all_if_empty(text);
    p
}

/// A claude reset time: `Dec 4, 9:59am (Asia/Dubai)` or `3pm (Asia/Dubai)`, in the zone
/// named (the host's when none is). No year: the first such time from a day before `now`;
/// no date: the next such time after `now`.
pub fn claude_reset(s: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let c = CLAUDE_RESET.captures(s.trim())?;
    let tz = match c.name("tz") {
        Some(z) => jiff::tz::TimeZone::get(z.as_str().trim()).ok()?,
        None => jiff::tz::TimeZone::system(),
    };
    let mut hour: i8 = c["h"].parse().ok()?;
    let minute: i8 = c.name("m").map_or(Some(0), |m| m.as_str().parse().ok())?;
    if !(1..=12).contains(&hour) || !(0..60).contains(&minute) {
        return None;
    }
    let pm = c["ap"].eq_ignore_ascii_case("pm");
    hour = match (hour, pm) {
        (12, false) => 0,
        (12, true) => 12,
        (h, true) => h + 12,
        (h, false) => h,
    };
    let now_j = jiff::Timestamp::from_second(now.timestamp()).ok()?;
    let today = now_j.to_zoned_datetime(tz.clone()).date();
    let at = |d: jiff::civil::Date| -> Option<i64> {
        Some(
            d.at(hour, minute, 0, 0)
                .to_zoned_datetime(tz.clone())
                .ok()?
                .timestamp()
                .as_second(),
        )
    };
    let secs = match (c.name("mon"), c.name("day")) {
        (Some(mon), Some(day)) => {
            let month = month_of(mon.as_str())?;
            let day: i8 = day.as_str().parse().ok()?;
            // The earliest of last, this and next year's that is not over a day past.
            [today.year() - 1, today.year(), today.year() + 1]
                .into_iter()
                .filter_map(|y| at(jiff::civil::Date::new(y, month, day).ok()?))
                .find(|t| *t >= now.timestamp() - 86_400)?
        }
        _ => {
            let t = at(today)?;
            if t >= now.timestamp() {
                t
            } else {
                at(today.tomorrow().ok()?)?
            }
        }
    };
    DateTime::from_timestamp(secs, 0)
}

fn month_of(s: &str) -> Option<i8> {
    const M: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let l = s.to_ascii_lowercase();
    M.iter().position(|m| *m == l).map(|i| i as i8 + 1)
}

/// Why a collection gave no record: v2's `Collected::Skipped` reason, with a code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub why: String,
    pub code: Option<&'static str>,
}

impl Skipped {
    fn new(why: &str) -> Self {
        let code = match why {
            "not signed in" => Some("not-signed-in"),
            "CLI is not installed" => Some("not-installed"),
            _ => None,
        };
        Skipped {
            why: why.into(),
            code,
        }
    }
}

/// Where the sources are: the CLI and the login's directory.
pub struct Sources<'a> {
    pub env: &'a [(std::ffi::OsString, std::ffi::OsString)],
    pub claude: &'a Path,
    pub dir: &'a Path,
    pub timeout: Duration,
}

/// `usage`: the login's record. A login with no saved credentials is not signed in,
/// before any CLI starts.
pub async fn collect(src: &Sources<'_>, host: &str, login: &str) -> Result<UsageRecord, Skipped> {
    if !super::auth::present(src.dir) {
        return Err(Skipped::new("not signed in"));
    }
    let account =
        claude_login(&run_claude(src, &["auth", "status"]).await?).map_err(|e| Skipped::new(&e))?;
    let text = run_claude(src, &["-p", "/usage"]).await?;
    let now = Utc::now();
    let parsed = claude_usage(&text, now);
    Ok(UsageRecord {
        runtime: "claude",
        account: account_fingerprint(&account.id),
        host: host.to_string(),
        plan: account.plan,
        observed_at: utc_stamp(now),
        collected_at: utc_stamp(now),
        source_age_s: 0,
        buckets: parsed.buckets,
        exhaustion: Vec::new(),
        limit_reached: None,
        unparsed: parsed.unparsed,
        login: login.to_string(),
    })
}

/// Run the CLI (stdin closed, in the home directory) under the login and return its
/// standard output. Never relay a CLI diagnostic, which may contain an OAuth URL or
/// credential.
async fn run_claude(src: &Sources<'_>, args: &[&str]) -> Result<String, Skipped> {
    use std::process::Stdio;
    use tokio::io::AsyncReadExt as _;
    const LIMIT: u64 = 128 * 1024;
    let base = unattended::command(src.claude, src.env, super::UNATTENDED)
        .map_err(|_| Skipped::new("cannot prepare CLI"))?;
    let mut cmd = tokio::process::Command::from(base);
    cmd.env(super::VARIABLE, src.dir);
    cmd.args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    if let Some(h) = src
        .env
        .iter()
        .find(|(k, _)| k == "HOME")
        .map(|(_, v)| v)
        .filter(|h| Path::new(h).is_dir())
    {
        cmd.current_dir(h);
    }
    let mut child = cmd.spawn().map_err(|e| {
        Skipped::new(if e.kind() == std::io::ErrorKind::NotFound {
            "CLI is not installed"
        } else {
            "could not start CLI"
        })
    })?;
    let (ok, bytes) = tokio::time::timeout(src.timeout, async {
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .take(LIMIT + 1)
            .read_to_end(&mut bytes)
            .await
            .map_err(|_| Skipped::new("could not read CLI output"))?;
        if bytes.len() as u64 > LIMIT {
            return Err(Skipped::new("CLI output too large"));
        }
        let status = child
            .wait()
            .await
            .map_err(|_| Skipped::new("could not wait for CLI"))?;
        Ok((status.success(), bytes))
    })
    .await
    .map_err(|_| Skipped::new("CLI check timed out"))??;
    if !ok {
        return Err(Skipped::new(if args == ["auth", "status"] {
            "not signed in"
        } else {
            "CLI usage check failed"
        }));
    }
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        std::fs::read_to_string(format!("{}/fixtures/{name}", env!("CARGO_MANIFEST_DIR"))).unwrap()
    }

    fn at(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    fn b(scope: &str, window: &str, used: f64, resets: Option<&str>) -> UsageBucket {
        UsageBucket {
            scope: scope.into(),
            window: window.into(),
            used_pct: used,
            resets_at: resets.map(String::from),
        }
    }

    #[test]
    fn claude_captured() {
        let p = claude_usage(&fixture("claude-usage.txt"), at("2026-11-27T17:58:00Z"));
        // Dec 4, 10am in Asia/Dubai (UTC+4) is 06:00 UTC.
        assert_eq!(
            p.buckets,
            vec![
                b("all", "week", 20.0, Some("20261204T060000Z")),
                b("fable", "week", 2.0, Some("20261204T060000Z")),
            ]
        );
        assert!(p.unparsed.is_empty(), "{:?}", p.unparsed);
    }

    #[test]
    fn claude_all_models_week_with_day_of_week_progress_parses() {
        let p = claude_usage(
            "Current week (all models): 49% used · day 3 of 7 · resets Dec 19, 8am (Asia/Dubai)\n",
            at("2026-12-14T17:52:00Z"),
        );
        // Dec 19, 8am in Asia/Dubai (UTC+4) is 04:00 UTC.
        assert_eq!(
            p.buckets,
            vec![b("all", "week", 49.0, Some("20261219T040000Z"))]
        );
        assert!(p.unparsed.is_empty(), "{:?}", p.unparsed);
    }

    #[test]
    fn claude_session_and_a_line_that_does_not_parse() {
        let p = claude_usage(
            &fixture("claude-usage-session.synthetic.txt"),
            at("2026-11-27T17:58:00Z"),
        );
        // 3pm Dubai today (11:00 UTC) has passed at 17:58 UTC: tomorrow's.
        assert_eq!(
            p.buckets,
            vec![
                b("all", "5h", 35.0, Some("20261128T110000Z")),
                b("all", "week", 20.0, Some("20261204T055900Z")),
                b("fable", "week", 2.0, Some("20261204T060000Z")),
            ]
        );
        assert_eq!(
            p.unparsed,
            vec!["Current week (Opus): nearly there · resets soon"]
        );
    }

    #[test]
    fn claude_resets() {
        let now = at("2026-12-30T12:00:00Z");
        // No year: a date before today is next year's.
        assert_eq!(
            claude_reset("Jan 2, 12am (UTC)", now).map(utc_stamp),
            Some("20270102T000000Z".into())
        );
        assert_eq!(
            claude_reset("Dec 30, 12pm (UTC)", now).map(utc_stamp),
            Some("20261230T120000Z".into())
        );
        assert_eq!(
            claude_reset("1:30pm (Europe/London)", now).map(utc_stamp),
            Some("20261230T133000Z".into())
        );
        // r1 minor 3: on Jan 1, a reset just before midnight is last year's, not next Dec 31.
        assert_eq!(
            claude_reset("Dec 31, 11pm (UTC)", at("2027-01-01T00:30:00Z")).map(utc_stamp),
            Some("20261231T230000Z".into())
        );
        assert_eq!(
            claude_reset("Jan 1, 9am (UTC)", at("2026-12-31T20:00:00Z")).map(utc_stamp),
            Some("20270101T090000Z".into())
        );
        assert_eq!(claude_reset("3pm (Mars/Olympus)", now), None);
        assert_eq!(claude_reset("soon", now), None);
        assert_eq!(claude_reset("13pm (UTC)", now), None);
    }

    #[test]
    fn claude_text_without_buckets_is_kept() {
        let p = claude_usage(
            "Not logged in · Please run /login\n",
            at("2026-11-27T17:58:00Z"),
        );
        assert!(p.buckets.is_empty());
        assert_eq!(p.unparsed, vec!["Not logged in · Please run /login"]);
    }

    #[test]
    fn claude_logins() {
        let l = claude_login(&fixture("claude-auth.json")).unwrap();
        assert_eq!(
            l,
            Login {
                id: "00000000-0000-4000-8000-000000000001/someone@example.com".into(),
                plan: Some("max_20x".into()),
            }
        );
        assert!(claude_login(r#"{"loggedIn": false}"#).is_err());
        assert!(claude_login("not json").is_err());
        assert_eq!(
            claude_login(r#"{"loggedIn": true, "email": "a@b", "subscriptionType": "pro"}"#)
                .unwrap(),
            Login {
                id: "a@b".into(),
                plan: Some("pro".into())
            }
        );
    }

    #[test]
    fn skip_reasons_have_their_codes() {
        assert_eq!(Skipped::new("not signed in").code, Some("not-signed-in"));
        assert_eq!(
            Skipped::new("CLI is not installed").code,
            Some("not-installed")
        );
        assert_eq!(Skipped::new("CLI usage check failed").code, None);
    }
}
