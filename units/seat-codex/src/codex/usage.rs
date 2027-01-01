//! Codex usage: the current limits, asked of the CLI. Where it gives none, v2's
//! reading of the rollouts (crates/usage/src/{lib,parse}.rs), at their own older time.
//! The login's sessions tree now includes each binding's CODEX_HOME and its dated
//! rollouts, and those of ended tasks until their time is up (hgl-ai#4125).
use chrono::{DateTime, Utc};
use hgl_ai_kit::{adaptor::stamp::account_fingerprint, clock::utc_stamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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
    pub exhaustion: Vec<Value>,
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
}

fn clip(line: &str) -> String {
    line.trim().chars().take(MAX_UNPARSED_CHARS).collect()
}

/// Codex rollouts read at most, newest first, for the account's newest rate limits.
const ROLLOUTS_TRIED: usize = 200;
/// A rollout last written this long before the newest observation found cannot hold a
/// newer one: the search stops there.
const ROLLOUT_MTIME_SLACK_S: i64 = 300;
/// The tail of a rollout read first; doubled, up to [`MAX_FILE_BYTES`], while it holds no
/// rate limits.
const ROLLOUT_TAIL_BYTES: u64 = 8 << 20;
/// The most of a rollout's first line (its `session_meta`, naming the account) read.
const ROLLOUT_HEAD_BYTES: u64 = 1 << 20;
/// The most of a file read: account files, a rollout, a log.
const MAX_FILE_BYTES: u64 = 64 << 20;

/// What the login has left. An account that has had no turn, or none since its limit
/// was reset, has no rollout that says so: the CLI is asked first (#3019).
pub async fn collect(cfg: &super::Config, home: &Path, login: &str) -> Result<UsageRecord, String> {
    let answer = super::app_server::rate_limits(cfg, home).await;
    record(answer, home, &cfg.host, login, Utc::now())
}

/// The record of the CLI's `answer`, which came at `now`, else of the newest rollout.
fn record(
    answer: Result<Value, String>,
    home: &Path,
    host: &str,
    login: &str,
    now: DateTime<Utc>,
) -> Result<UsageRecord, String> {
    let bytes = super::auth::read(&home.join("auth.json"))
        .map_err(|e| format!("reading auth.json: {e}"))?;
    let id = codex_account(&String::from_utf8_lossy(&bytes))?;
    let limits = match answer.and_then(|a| current_limits(&a, &id, now)) {
        Ok(limits) => limits,
        Err(why) => {
            tracing::warn!(%why, "no current Codex limits; reading the last turn's");
            codex_limits(&home.join("sessions"), &id).map_err(|e| format!("{why}; {e}"))?
        }
    };
    let observed_at = limits.observed_at;
    let collected_at = now.max(observed_at);
    Ok(UsageRecord {
        runtime: super::RUNTIME,
        login: login.into(),
        account: account_fingerprint(&id),
        host: host.into(),
        plan: limits.plan,
        observed_at: utc_stamp(observed_at),
        collected_at: utc_stamp(collected_at),
        source_age_s: u64::try_from((collected_at - observed_at).num_seconds()).unwrap_or(0),
        buckets: limits.parsed.buckets,
        exhaustion: vec![],
        limit_reached: limits.limit_reached,
        unparsed: limits.parsed.unparsed,
    })
}

/// The result of `account/rateLimits/read`, in the words of a rollout's `rate_limits`.
fn current_limits(v: &Value, id: &str, now: DateTime<Utc>) -> Result<CodexLimits, String> {
    if v["accountId"].as_str().is_some_and(|a| a != id) {
        return Err("the CLI gave another account's limits".into());
    }
    let rl = &v["rateLimits"];
    if !rl.is_object() {
        return Err("the CLI's answer has no limits".into());
    }
    let window = |w: &Value| match w {
        Value::Null => Value::Null,
        w => json!({
            "used_percent": w["usedPercent"],
            "window_minutes": w["windowDurationMins"],
            "resets_at": w["resetsAt"],
        }),
    };
    let rl = json!({
        "limit_name": rl["limitName"],
        "plan_type": rl["planType"],
        "rate_limit_reached_type": rl["rateLimitReachedType"],
        "primary": window(&rl["primary"]),
        "secondary": window(&rl["secondary"]),
    });
    Ok(parse_limits(&rl, now))
}

/// The account's newest rate limits: the latest `observed_at` over the recently written
/// rollouts not of another account (several seats may share a Codex sessions directory).
fn codex_limits(sessions: &Path, id: &str) -> Result<CodexLimits, String> {
    codex_limits_in(sessions, id, ROLLOUT_TAIL_BYTES)
}

fn codex_limits_in(sessions: &Path, id: &str, tail: u64) -> Result<CodexLimits, String> {
    let files = newest_rollouts(sessions, ROLLOUTS_TRIED)
        .map_err(|e| format!("codex sessions at {}: {e}", sessions.display()))?;
    let mut best: Option<CodexLimits> = None;
    for (written, p) in &files {
        if let Some(b) = &best {
            let written = DateTime::<Utc>::from(*written);
            if (b.observed_at - written).num_seconds() > ROLLOUT_MTIME_SLACK_S {
                break;
            }
        }
        let Ok(r) = read_rollout(p, tail) else {
            continue;
        };
        if r.account_id.as_deref().is_some_and(|a| a != id) {
            continue;
        }
        if let Some(l) = r.limits
            && best.as_ref().is_none_or(|b| l.observed_at > b.observed_at)
        {
            best = Some(l);
        }
    }
    best.ok_or_else(|| "no recent Codex turn of this account recorded rate limits".into())
}

/// A rollout's account (its first line) and last rate limits (its tail, read further back
/// while it holds none): a long session is never read from the front only.
fn read_rollout(p: &Path, tail: u64) -> std::io::Result<Rollout> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut f = super::session::open_regular(p)?;
    let len = f.metadata()?.len();
    let meta = super::session::header(&mut f, ROLLOUT_HEAD_BYTES)?;
    let account_id = match meta.get("creator_account_id") {
        None | Some(Value::Null) => None,
        Some(Value::String(id)) if !id.trim().is_empty() => Some(id.clone()),
        _ => return Err(std::io::Error::other("invalid rollout account")),
    };
    let mut want = tail.max(1);
    loop {
        let start = len.saturating_sub(want);
        f.seek(SeekFrom::Start(start))?;
        let mut buf = Vec::new();
        (&mut f).take(want).read_to_end(&mut buf)?;
        let text = String::from_utf8_lossy(&buf);
        // A tail starting inside a line drops that partial line.
        let text = if start == 0 {
            &text[..]
        } else {
            text.split_once('\n').map_or("", |(_, rest)| rest)
        };
        let r = codex_rollout(text);
        if r.limits.is_some() || start == 0 || want >= MAX_FILE_BYTES {
            return Ok(Rollout {
                account_id: account_id.or(r.account_id),
                limits: r.limits,
            });
        }
        want = (want * 2).min(MAX_FILE_BYTES);
    }
}

/// The newest `most` rollouts under `dir` (symbolic links not followed), newest first, with
/// each one's modification time; of one time, the last path first. Not what `forget` still
/// copies: it is in the binding too, or was cut off, and its time can be that of the copy.
/// Nor is there a rollout among the forgotten marks, or in a binding but in its `sessions`.
fn newest_rollouts(dir: &Path, most: usize) -> std::io::Result<Vec<(SystemTime, PathBuf)>> {
    // The oldest of them is on top.
    let mut newest = BinaryHeap::new();
    let mut todo = vec![(dir.to_path_buf(), false)];
    if !dir.symlink_metadata()?.is_dir() {
        return Err(std::io::Error::other("invalid sessions directory"));
    }
    std::fs::read_dir(dir)?;
    while let Some((d, binding)) = todo.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        let top = d == dir;
        for e in rd.flatten() {
            let Ok(t) = e.file_type() else { continue };
            let name = e.file_name();
            let Some(name) = name.to_str() else { continue };
            if t.is_dir() {
                let skip = if top {
                    matches!(name, super::session::ENDING | ".forgotten")
                } else {
                    binding && name != "sessions"
                };
                if !skip {
                    todo.push((e.path(), top && super::auth::is_binding_key(name)));
                }
            } else if t.is_file() && name.starts_with("rollout-") && name.ends_with(".jsonl") {
                newest.push(Reverse((mtime(&e.path()), e.path())));
                if newest.len() > most {
                    newest.pop();
                }
            }
        }
    }
    let newest = newest.into_sorted_vec();
    Ok(newest.into_iter().map(|Reverse(file)| file).collect())
}

fn mtime(p: &Path) -> SystemTime {
    std::fs::metadata(p)
        .and_then(|m| m.modified())
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

/// A window name: `5h`, `week`, or `<minutes>m`.
pub fn window_of_minutes(m: u64) -> String {
    match m {
        300 => "5h".into(),
        10080 => "week".into(),
        _ => format!("{m}m"),
    }
}

/// The one field of the Codex login file read: `tokens.account_id`. Every other field,
/// the tokens among them, is skipped by the parser and never kept.
#[derive(Deserialize)]
struct CodexAuth {
    tokens: Option<CodexTokens>,
}

#[derive(Deserialize)]
struct CodexTokens {
    account_id: Option<String>,
}

pub fn codex_account(json: &str) -> Result<String, String> {
    let a: CodexAuth = serde_json::from_str(json).map_err(|_| "codex auth.json does not parse")?;
    a.tokens
        .and_then(|t| t.account_id)
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(|| {
            "codex is not signed in with a ChatGPT account (no tokens.account_id)".into()
        })
}

/// The newest `rate_limits` of a Codex rollout.
#[derive(Debug, Clone, PartialEq)]
pub struct CodexLimits {
    /// The event's own time.
    pub observed_at: DateTime<Utc>,
    pub plan: Option<String>,
    pub limit_reached: Option<String>,
    pub parsed: Parsed,
}

/// What a rollout says about the account: its `session_meta`'s `creator_account_id`, if
/// any, and its last `rate_limits`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Rollout {
    pub account_id: Option<String>,
    pub limits: Option<CodexLimits>,
}

pub fn codex_rollout(text: &str) -> Rollout {
    let mut out = Rollout::default();
    for line in text.lines() {
        if out.account_id.is_none() && line.contains("\"session_meta\"") {
            if let Ok(v) = serde_json::from_str::<Value>(line)
                && v["type"] == "session_meta"
            {
                out.account_id = v["payload"]["creator_account_id"]
                    .as_str()
                    .map(String::from);
            }
            continue;
        }
        if !line.contains("\"rate_limits\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let rl = &v["payload"]["rate_limits"];
        if !rl.is_object() {
            continue;
        }
        let Some(at) = v["timestamp"]
            .as_str()
            .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        else {
            continue;
        };
        out.limits = Some(parse_limits(rl, at.with_timezone(&Utc)));
    }
    out
}

fn parse_limits(rl: &Value, observed_at: DateTime<Utc>) -> CodexLimits {
    let mut parsed = Parsed::default();
    let scope = rl["limit_name"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map_or_else(|| "all".to_string(), str::to_lowercase);
    for which in ["primary", "secondary"] {
        let w = &rl[which];
        if w.is_null() {
            continue;
        }
        let bucket = (|| {
            Some(UsageBucket {
                scope: scope.clone(),
                window: window_of_minutes(w["window_minutes"].as_u64()?),
                used_pct: w["used_percent"].as_f64()?.clamp(0.0, 100.0),
                resets_at: w["resets_at"]
                    .as_i64()
                    .filter(|s| (1..=253_402_300_799).contains(s))
                    .and_then(|s| DateTime::from_timestamp(s, 0))
                    .map(utc_stamp),
            })
        })();
        match bucket {
            Some(b) => parsed.buckets.push(b),
            None => parsed.keep(&format!("{which}: {w}")),
        }
    }
    CodexLimits {
        observed_at,
        plan: rl["plan_type"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from),
        limit_reached: rl["rate_limit_reached_type"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(String::from),
        parsed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    const AUTH: &str = include_str!("../../fixtures/codex-auth.synthetic.json");
    const ROLLOUT: &str = include_str!("../../fixtures/codex-rollout.jsonl");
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
    fn unasked() -> Result<Value, String> {
        Err("not asked".into())
    }

    #[test]
    fn the_clis_answer_is_a_reading_at_its_own_time() {
        let now = at("2026-12-22T08:00:00Z");
        let answer = json!({"accountId": "acct-1", "rateLimits": {
            "limitId": "codex", "limitName": null, "planType": "pro",
            "rateLimitReachedType": "rate_limit_reached",
            "primary": {"usedPercent": 3, "windowDurationMins": 300, "resetsAt": 1796300000},
            "secondary": {"usedPercent": 12, "windowDurationMins": null},
        }});
        let l = current_limits(&answer, "acct-1", now).unwrap();
        assert_eq!(l.observed_at, now);
        assert_eq!(l.plan.as_deref(), Some("pro"));
        assert_eq!(l.limit_reached.as_deref(), Some("rate_limit_reached"));
        assert_eq!(
            l.parsed.buckets,
            vec![b("all", "5h", 3.0, Some("20261203T121320Z"))]
        );
        assert_eq!(l.parsed.unparsed.len(), 1);
        assert!(current_limits(&answer, "acct-2", now).is_err());
        assert!(current_limits(&json!({}), "acct-1", now).is_err());
    }

    #[test]
    fn codex_captured() {
        let r = codex_rollout(ROLLOUT);
        assert_eq!(r.account_id.as_deref(), Some("acct-fixture-0001"));
        let l = r.limits.unwrap();
        assert_eq!(l.observed_at, at("2026-11-27T17:16:50.582Z"));
        assert_eq!(l.plan.as_deref(), Some("promax"));
        assert_eq!(l.limit_reached, None);
        assert_eq!(
            l.parsed.buckets,
            vec![b("all", "week", 7.0, Some("20261204T061705Z"))]
        );
        assert!(l.parsed.unparsed.is_empty());
    }

    #[test]
    fn codex_both_windows_and_odd_ones() {
        let line = r#"{"timestamp":"2026-11-27T10:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"primary":{"used_percent":41.5,"window_minutes":300,"resets_at":1796300000},"secondary":{"used_percent":12,"window_minutes":10080,"resets_at":0},"plan_type":"pro","rate_limit_reached_type":"primary"}}}
{"timestamp":"2026-11-27T11:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":null}}
{"timestamp":"2026-11-27T12:00:00Z","type":"event_msg","payload":{"type":"token_count","rate_limits":{"limit_name":"Spark","primary":{"used_percent":3}}}}"#;
        let l = codex_rollout(line).limits.unwrap();
        assert_eq!(l.observed_at, at("2026-11-27T12:00:00Z"));
        assert!(l.parsed.buckets.is_empty());
        assert_eq!(l.parsed.unparsed, vec![r#"primary: {"used_percent":3}"#]);
        let first = line.lines().next().unwrap();
        let l = codex_rollout(first).limits.unwrap();
        assert_eq!(
            l.parsed.buckets,
            vec![
                b("all", "5h", 41.5, Some("20261203T121320Z")),
                b("all", "week", 12.0, None),
            ]
        );
        assert_eq!(l.limit_reached.as_deref(), Some("primary"));
        assert_eq!(codex_rollout("{}\nnot json\n"), Rollout::default());
    }

    #[test]
    fn codex_accounts_read_only_the_id() {
        assert_eq!(codex_account(AUTH).unwrap(), "acct-fixture-0001");
        assert!(codex_account(r#"{"OPENAI_API_KEY":"sk-x","tokens":null}"#).is_err());
        assert!(codex_account("").is_err());
    }
    fn rate_line(at: &str, used: f64) -> String {
        format!(
            r#"{{"timestamp":"{at}","type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":{used},"window_minutes":10080,"resets_at":1796365025}},"plan_type":"pro"}}}}}}"#
        )
    }

    fn meta_line(account: &str) -> String {
        format!(
            r#"{{"timestamp":"2026-11-27T09:00:00Z","type":"session_meta","payload":{{"creator_account_id":"{account}"}}}}"#
        )
    }

    fn rollout(dir: &Path, name: &str, lines: &[String], mtime: &str) -> PathBuf {
        let p = dir.join(name);
        std::fs::write(&p, lines.join("\n") + "\n").unwrap();
        let t: SystemTime = DateTime::parse_from_rfc3339(mtime).unwrap().into();
        std::fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(t)
            .unwrap();
        p
    }

    /// r1 finding 3a: another seat's rollout, written later but holding older rate limits, does
    /// not hide the newest observation of the account.
    #[test]
    fn codex_takes_the_newest_observation_not_the_newest_file() {
        let dir = tempfile::tempdir().unwrap();
        let s = dir.path();
        rollout(
            s,
            "rollout-a.jsonl",
            &[
                meta_line("acct-1"),
                rate_line("2026-11-27T18:01:00Z", 30.0),
                r#"{"timestamp":"2026-11-27T18:19:00Z","type":"response_item","payload":{}}"#
                    .into(),
            ],
            "2026-11-27T18:20:00Z",
        );
        rollout(
            s,
            "rollout-b.jsonl",
            &[meta_line("acct-1"), rate_line("2026-11-27T18:14:00Z", 88.0)],
            "2026-11-27T18:14:01Z",
        );
        // Of another account: newer still, never taken.
        rollout(
            s,
            "rollout-c.jsonl",
            &[meta_line("acct-2"), rate_line("2026-11-27T18:16:00Z", 1.0)],
            "2026-11-27T18:16:01Z",
        );
        let l = codex_limits(s, "acct-1").unwrap();
        assert_eq!(utc_stamp(l.observed_at), "20261127T181400Z");
        assert_eq!(l.parsed.buckets[0].used_pct, 88.0);
    }

    /// hgl-ai#4125: the rollouts of ended tasks count as they did before, by their time.
    #[test]
    fn an_ended_tasks_rollout_gives_the_newest_limits_or_hides_none() {
        use crate::codex::session;
        let d = tempfile::tempdir().unwrap();
        let login = d.path();
        let end = at("2026-12-01T00:00:00Z");
        let turn = |number: u64, used: f64, time: &str| {
            let b = json!({"seat": {"kind": "worker", "role": "impl", "repo": "demo",
                                    "issue": 12}, "number": number});
            let b = hgl_ai_kit::adaptor::binding::Binding::from_value(&b).unwrap();
            let day = session::prepare(login, &b)
                .unwrap()
                .join("sessions/2026/11/27");
            std::fs::create_dir_all(&day).unwrap();
            let meta = meta_line("acct-1").replace(
                r#""payload":{"#,
                &format!(r#""payload":{{"id":"s{number}","#),
            );
            let name = format!("rollout-2026-11-27T09-00-00-s{number}.jsonl");
            rollout(&day, &name, &[meta, rate_line(time, used)], time);
            b
        };
        let used = || {
            let l = codex_limits(&login.join("sessions"), "acct-1").unwrap();
            l.parsed.buckets[0].used_pct
        };
        turn(1, 30.0, "2026-11-27T10:00:00Z");
        let newest = turn(2, 40.0, "2026-11-27T12:00:00Z");
        assert!(session::forget(login, &newest, true, end).unwrap());
        assert!(
            !session::prepare(login, &newest)
                .unwrap()
                .join("sessions")
                .exists()
        );
        assert_eq!(used(), 40.0);
        // A `forget` that was cut off left more files than are read, all newer.
        let left = login.join("sessions/.ending/worker.impl.demo.12.9.x");
        std::fs::create_dir_all(&left).unwrap();
        for n in 0..=ROLLOUTS_TRIED {
            let name = format!("rollout-2026-11-27T09-00-00-c{n}.jsonl");
            rollout(&left, &name, &[meta_line("acct-1")], "2026-11-30T00:00:00Z");
        }
        assert_eq!(used(), 40.0);
        turn(3, 50.0, "2026-11-27T14:00:00Z");
        assert_eq!(used(), 50.0);
    }

    /// hgl-ai#7496: only the newest are held, in the order of a sort of all of them, and only
    /// directories that can have a rollout are read.
    #[test]
    fn the_newest_rollouts_are_found_where_rollouts_are() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        let put = |dir: &str, name: &str, time: &str| {
            let dir = root.join(dir);
            std::fs::create_dir_all(&dir).unwrap();
            rollout(&dir, &format!("rollout-{name}.jsonl"), &[], time)
        };
        let (old, tie, new) = (
            "2026-11-27T10:00:00Z",
            "2026-11-27T11:00:00Z",
            "2026-11-27T12:00:00Z",
        );
        let key = "worker.impl.demo.12.1";
        let day = format!("{key}/sessions/2026/11/27");
        let ended = format!(".ended/{key}.20261201T000000000Z");
        let want = [
            put(&ended, "a", new),
            put(&day, "c", tie),
            put(&day, "b", tie),
            put("2026/11/27", "d", tie),
            put(&day, "e", old),
        ];
        for other in [
            ".forgotten".into(),
            ".ending/x".into(),
            format!("{key}/captures"),
        ] {
            put(&other, "z", "2026-11-28T00:00:00Z");
        }
        for most in 0..=want.len() + 1 {
            let found = newest_rollouts(root, most).unwrap();
            let found: Vec<_> = found.into_iter().map(|(_, path)| path).collect();
            assert_eq!(found, want[..most.min(want.len())], "{most}");
        }
    }

    #[test]
    fn unreadable_headers_cannot_claim_limits_from_the_tail() {
        let dir = tempfile::tempdir().unwrap();
        let check = |head: String| {
            rollout(
                dir.path(),
                "rollout-header.jsonl",
                &[
                    head,
                    " ".repeat(8192),
                    rate_line("2026-11-27T18:30:00Z", 92.0),
                ],
                "2026-11-27T18:31:00Z",
            );
            codex_limits_in(dir.path(), "acct-1", 4096)
        };
        let foreign =
            meta_line("acct-2").replace("acct-2", &"x".repeat(ROLLOUT_HEAD_BYTES as usize));
        assert!(check(foreign).is_err());
        assert!(check("truncated".into()).is_err());
        assert!(check(meta_line("acct-2").replace(r#""acct-2""#, "{}")).is_err());
        assert!(check(r#"{"type":"session_meta","payload":{}}"#.into()).is_ok());
    }

    /// r1 finding 3b: a rollout longer than the bytes read gives its tail's rate limits, and its
    /// head still names the account.
    #[test]
    fn codex_reads_a_long_rollouts_tail() {
        let dir = tempfile::tempdir().unwrap();
        let s = dir.path();
        let filler = format!(
            r#"{{"timestamp":"2026-11-27T12:00:00Z","type":"response_item","payload":{{"text":"{}"}}}}"#,
            "x".repeat(1000)
        );
        let mut lines = vec![meta_line("acct-1"), rate_line("2026-11-27T10:01:00Z", 5.0)];
        lines.extend(std::iter::repeat_n(filler.clone(), 200));
        lines.push(rate_line("2026-11-27T18:30:00Z", 92.0));
        lines.extend(std::iter::repeat_n(filler, 10));
        rollout(s, "rollout-long.jsonl", &lines, "2026-11-27T18:31:00Z");
        let l = codex_limits_in(s, "acct-1", 4096).unwrap();
        assert_eq!(utc_stamp(l.observed_at), "20261127T183000Z");
        assert_eq!(l.parsed.buckets[0].used_pct, 92.0);
        assert!(
            codex_limits_in(s, "acct-2", 4096).is_err(),
            "the head's account is read"
        );
        // The last rate limits further back than the first tail read: found by reading more.
        let mut lines = vec![meta_line("acct-1"), rate_line("2026-11-27T10:02:00Z", 6.0)];
        lines.extend(std::iter::repeat_n(
            format!(
                r#"{{"timestamp":"2026-11-27T12:00:00Z","payload":"{}"}}"#,
                "y".repeat(1000)
            ),
            20,
        ));
        rollout(s, "rollout-long.jsonl", &lines, "2026-11-27T18:31:00Z");
        let l = codex_limits_in(s, "acct-1", 4096).unwrap();
        assert_eq!(utc_stamp(l.observed_at), "20261127T100200Z");
    }

    #[test]
    fn a_codex_login_profile_is_its_own_login() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        for login in [&a, &b] {
            std::fs::create_dir_all(login.join("sessions/binding/sessions/2026/11/27")).unwrap();
        }
        let get = |p: &Path| {
            record(
                unasked(),
                p,
                "build-1",
                "example",
                at("2026-11-28T00:00:00Z"),
            )
        };
        std::fs::write(a.join("auth.json"), AUTH).unwrap();
        std::fs::write(
            a.join("sessions/binding/sessions/2026/11/27/rollout-a.jsonl"),
            ROLLOUT,
        )
        .unwrap();
        assert!(get(&a).is_ok());
        assert!(get(&b).is_err());
        std::fs::rename(a.join("auth.json"), b.join("auth.json")).unwrap();
        assert!(get(&a).is_err() && get(&b).is_err());
        std::fs::write(b.join("sessions/rollout-b.jsonl"), ROLLOUT).unwrap();
        let x = get(&b).unwrap();
        assert_eq!(x.runtime, "codex");
        assert_eq!(x.account, account_fingerprint("acct-fixture-0001"));
        assert_eq!(x.observed_at, "20261127T171650Z");
        assert!(x.source_age_s > 0);
        assert_eq!(
            x.buckets,
            vec![UsageBucket {
                scope: "all".into(),
                window: "week".into(),
                used_pct: 7.0,
                resets_at: Some("20261204T061705Z".into()),
            }]
        );
    }
    #[test]
    fn a_failing_source_skips_its_runtime_only() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path();
        std::fs::create_dir(p.join("sessions")).unwrap();
        std::fs::write(p.join("auth.json"), AUTH).unwrap();
        std::fs::write(
            p.join("sessions/rollout-other.jsonl"),
            ROLLOUT.replace("acct-fixture-0001", "acct-other"),
        )
        .unwrap();
        assert!(record(unasked(), p, "h", "a", at("2026-11-28T00:00:00Z")).is_err());
        std::fs::write(p.join("sessions/rollout-mine.jsonl"), ROLLOUT).unwrap();
        assert_eq!(
            record(unasked(), p, "h", "a", at("2026-11-28T00:00:00Z"))
                .unwrap()
                .observed_at,
            "20261127T171650Z"
        );
        std::fs::remove_file(p.join("auth.json")).unwrap();
        assert!(record(unasked(), p, "h", "a", at("2026-11-28T00:00:00Z")).is_err());
    }
}
