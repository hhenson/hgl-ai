//! Typed client for `hgl-ai cap` (`cmd.cap.run.v2` and `cmd.cap.run.v3`).
//!
//! [`command`] starts a `cap` invocation from an [`Ask`]; the caller adds its
//! sandbox flags, `--` and the command to run. [`read_line`] parses one
//! structured JSON line from `cap`'s stderr (`soft`, `waiting` or `result`).

use serde_json::{Map, Value};
use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

/// Default admission priority (`--rank`) when none is passed to `cap`.
pub const DEFAULT_RANK: u8 = 128;

/// What a caller asks `cap` for on one run (`cmd.cap.run.v3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ask {
    /// Hard memory limit of the command tree, in bytes (`SIZE`).
    pub limit: u64,
    /// Expected held memory, in bytes (`--expect SIZE`); `None` lets `cap`
    /// default to `count_percent` of `limit`.
    pub expect: Option<u64>,
    /// Admission priority (`--rank N`, `0..=255`, lower first). [`DEFAULT_RANK`]
    /// is omitted so an unranked ask without `expect` also runs on v2 `cap`.
    pub rank: u8,
    /// Hard time limit (`--time DUR`); `None` for no time limit.
    pub time: Option<Duration>,
}

impl Ask {
    /// A memory cap with default rank, no explicit expectation and no time limit.
    pub fn new(limit: u64) -> Self {
        Self {
            limit,
            expect: None,
            rank: DEFAULT_RANK,
            time: None,
        }
    }
}

/// Start a `cap` command for `ask`. The caller adds sandbox flags, `--` and the
/// command to run.
///
/// When `program`'s file name is `hgl-ai`, the `cap` subcommand is inserted
/// before `SIZE`; otherwise `program` is invoked directly.
pub fn command(program: &OsStr, ask: &Ask) -> Command {
    let mut cmd = Command::new(program);
    if Path::new(program).file_name() == Some(OsStr::new("hgl-ai")) {
        cmd.arg("cap");
    }
    cmd.arg(format!("{}B", ask.limit));
    if let Some(expect) = ask.expect {
        cmd.arg("--expect").arg(format!("{expect}B"));
    }
    if ask.rank != DEFAULT_RANK {
        cmd.arg("--rank").arg(ask.rank.to_string());
    }
    if let Some(time) = ask.time {
        let secs = time
            .as_secs()
            .saturating_add(u64::from(time.subsec_nanos() > 0))
            .max(1);
        cmd.arg("--time").arg(format!("{secs}s"));
    }
    cmd
}

/// One structured JSON line written by `cap` on stderr (`cmd.cap.run.v2` or `v3`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Line {
    Soft(Soft),
    Waiting(Waiting),
    Result(Outcome),
}

/// Which soft limit a [`Soft`] line reports.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SoftLimit {
    Memory,
    Time,
}

/// One `{"cap":"soft", ...}` line on stderr.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Soft {
    /// Which soft limit was passed (`memory` or `time`).
    pub limit: SoftLimit,
    /// The limit as given on the command line (for example `6G` or `20m`).
    pub soft: String,
    /// Optional hard time deadline in whole milliseconds on the launching host's
    /// monotonic clock (only on `time` lines).
    pub hard_at_ms: Option<u64>,
    /// Optional human-readable line (`hgl-ai cap: ...`).
    pub text: Option<String>,
}

/// Why `cap` is waiting for host admission (`cmd.cap.run.v3`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Why {
    Total,
    Available,
    Line,
    Check,
}

/// One `{"cap":"waiting", ...}` line on stderr (`cmd.cap.run.v3`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Waiting {
    pub why: Why,
    pub ask: u64,
    pub counted: u64,
    pub total: u64,
    pub available: u64,
    pub ahead: u32,
    pub waited_ms: u64,
    pub text: Option<String>,
}

/// How `cap` enforced its memory limit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Scope,
    Rlimit,
}

/// One `{"cap":"result", ...}` line on stderr (`cmd.cap.run.v2` or `v3`).
///
/// For v2 lines (which omit `admitted` and `waited_ms`), `admitted` is `true`
/// and `waited_ms` is `0`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub status: i32,
    pub command_status: Option<i32>,
    pub admitted: bool,
    pub waited_ms: u64,
    pub method: Option<Method>,
    pub memory_limit: bool,
    pub time_limit: bool,
    pub stopped: bool,
    pub killed: Option<bool>,
    pub oom_kills: Option<u64>,
    pub local_oom: Option<bool>,
    pub scope_kills_reported: Option<bool>,
    pub peak_bytes: Option<u64>,
    pub held_peak_bytes: Option<u64>,
    pub mem_bytes: Option<u64>,
    pub started: Option<bool>,
    pub forwarded: Option<bool>,
    pub text: Option<String>,
}

/// Parse one stderr line from `cap` (`cmd.cap.run.v2` or `cmd.cap.run.v3`).
///
/// Returns `None` for non-JSON lines, plain-text diagnostics, unknown record
/// kinds, or records that break the contract's schema or reader checks.
pub fn read_line(line: &str) -> Option<Line> {
    let value: Value = serde_json::from_str(line).ok()?;
    let obj = value.as_object()?;
    match req_str(obj, "cap")? {
        "soft" => read_soft(obj).map(Line::Soft),
        "waiting" => read_waiting(obj).map(Line::Waiting),
        "result" => read_result(obj).map(Line::Result),
        _ => None,
    }
}

fn read_soft(obj: &Map<String, Value>) -> Option<Soft> {
    let limit = match req_str(obj, "limit")? {
        "memory" => SoftLimit::Memory,
        "time" => SoftLimit::Time,
        _ => return None,
    };
    let soft = req_str(obj, "soft")?;
    let hard_at_ms = match limit {
        SoftLimit::Memory => {
            parse_size(soft)?;
            None
        }
        SoftLimit::Time => {
            crate::settings::parse_duration(soft)?;
            opt_u64(obj, "hard_at_ms")?
        }
    };
    Some(Soft {
        limit,
        soft: soft.to_owned(),
        hard_at_ms,
        text: opt_nonempty_str(obj, "text")?,
    })
}

fn read_waiting(obj: &Map<String, Value>) -> Option<Waiting> {
    let why = match req_str(obj, "why")? {
        "total" => Why::Total,
        "available" => Why::Available,
        "line" => Why::Line,
        "check" => Why::Check,
        _ => return None,
    };
    Some(Waiting {
        why,
        ask: req_u64(obj, "ask")?,
        counted: req_u64(obj, "counted")?,
        total: req_u64(obj, "total")?,
        available: req_u64(obj, "available")?,
        ahead: req_u32(obj, "ahead")?,
        waited_ms: req_u64(obj, "waited_ms")?,
        text: opt_nonempty_str(obj, "text")?,
    })
}

fn read_result(obj: &Map<String, Value>) -> Option<Outcome> {
    let status = req_i32(obj, "status")?;
    if !(0..=255).contains(&status) {
        return None;
    }
    let memory_limit = req_bool(obj, "memory_limit")?;
    let time_limit = req_bool(obj, "time_limit")?;
    let stopped = req_bool(obj, "stopped")?;

    // v3 carries both `admitted` and `waited_ms` (and optionally `held_peak_bytes`);
    // v2 carries none of the three. A partial mix is invalid.
    let (admitted, waited_ms, held_peak_bytes) = match (
        obj.get("admitted"),
        obj.get("waited_ms"),
        obj.get("held_peak_bytes"),
    ) {
        (Some(a), Some(w), h) => (
            a.as_bool()?,
            w.as_u64()?,
            match h {
                None => None,
                Some(v) => Some(v.as_u64()?),
            },
        ),
        (None, None, None) => (true, 0, None),
        _ => return None,
    };

    let command_status = if admitted {
        let cs = req_i32(obj, "command_status")?;
        if memory_limit || time_limit || stopped {
            if !matches!(status, 137 | 143) {
                return None;
            }
        } else if status != cs {
            return None;
        }
        Some(cs)
    } else {
        if status != 125
            || memory_limit
            || time_limit
            || stopped
            || obj.contains_key("command_status")
        {
            return None;
        }
        None
    };

    let method = match obj.get("method") {
        None => None,
        Some(v) => Some(match v.as_str()? {
            "scope" => Method::Scope,
            "rlimit" => Method::Rlimit,
            _ => return None,
        }),
    };

    Some(Outcome {
        status,
        command_status,
        admitted,
        waited_ms,
        method,
        memory_limit,
        time_limit,
        stopped,
        killed: opt_bool(obj, "killed")?,
        oom_kills: opt_u64(obj, "oom_kills")?,
        local_oom: opt_bool(obj, "local_oom")?,
        scope_kills_reported: opt_bool(obj, "scope_kills_reported")?,
        peak_bytes: opt_u64(obj, "peak_bytes")?,
        held_peak_bytes,
        mem_bytes: opt_u64(obj, "mem_bytes")?,
        started: opt_bool(obj, "started")?,
        forwarded: opt_bool(obj, "forwarded")?,
        text: opt_nonempty_str(obj, "text")?,
    })
}

/// Parse a `SIZE` value as `cmd.cap.run` defines it (powers of 1024, unit required,
/// non-zero, within `u64`).
fn parse_size(s: &str) -> Option<u64> {
    let t = s.trim();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let shift: u32 = match unit.to_ascii_uppercase().as_str() {
        "B" => 0,
        "K" | "KB" | "KIB" => 10,
        "M" | "MB" | "MIB" => 20,
        "G" | "GB" | "GIB" => 30,
        "T" | "TB" | "TIB" => 40,
        "P" | "PB" | "PIB" => 50,
        _ => return None,
    };
    let (int, frac) = match num.split_once('.') {
        Some((int, frac)) => {
            if frac.contains('.') || (int.is_empty() && frac.is_empty()) {
                return None;
            }
            (int, frac)
        }
        None => {
            if num.is_empty() {
                return None;
            }
            (num, "")
        }
    };
    let whole: u64 = if int.is_empty() { 0 } else { int.parse().ok()? };
    let mut bytes = whole.checked_shl(shift).filter(|b| b >> shift == whole)?;
    let mut part = 0u64;
    let unit = 1u64 << shift;
    for &b in frac.as_bytes().iter().rev() {
        let digit = u64::from(b.checked_sub(b'0').filter(|&d| d < 10)?);
        part = (digit * unit + part) / 10;
    }
    bytes = bytes.checked_add(part)?;
    (bytes > 0).then_some(bytes)
}

fn req_str<'a>(obj: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    obj.get(key)?.as_str()
}

fn opt_nonempty_str(obj: &Map<String, Value>, key: &str) -> Option<Option<String>> {
    match obj.get(key) {
        None => Some(None),
        Some(v) => Some(Some(v.as_str().filter(|s| !s.is_empty())?.to_owned())),
    }
}

fn req_bool(obj: &Map<String, Value>, key: &str) -> Option<bool> {
    obj.get(key)?.as_bool()
}

fn opt_bool(obj: &Map<String, Value>, key: &str) -> Option<Option<bool>> {
    match obj.get(key) {
        None => Some(None),
        Some(v) => Some(Some(v.as_bool()?)),
    }
}

fn req_u64(obj: &Map<String, Value>, key: &str) -> Option<u64> {
    obj.get(key)?.as_u64()
}

fn opt_u64(obj: &Map<String, Value>, key: &str) -> Option<Option<u64>> {
    match obj.get(key) {
        None => Some(None),
        Some(v) => Some(Some(v.as_u64()?)),
    }
}

fn req_u32(obj: &Map<String, Value>, key: &str) -> Option<u32> {
    u32::try_from(obj.get(key)?.as_u64()?).ok()
}

fn req_i32(obj: &Map<String, Value>, key: &str) -> Option<i32> {
    i32::try_from(obj.get(key)?.as_i64()?).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::contract_fixtures::CONTRACTS;

    const GIB: u64 = 1 << 30;

    fn args(cmd: &Command) -> Vec<&str> {
        cmd.get_args().map(|a| a.to_str().unwrap()).collect()
    }

    #[test]
    fn command_adds_cap_subcommand_only_for_hgl_ai() {
        let ask = Ask::new(8 * GIB);
        for (prog, prefix) in [
            ("hgl-ai", &["cap"][..]),
            ("/usr/local/bin/hgl-ai", &["cap"][..]),
            ("cap", &[][..]),
            ("/opt/bin/cap", &[][..]),
        ] {
            let cmd = command(OsStr::new(prog), &ask);
            assert_eq!(cmd.get_program(), OsStr::new(prog));
            let mut expected = prefix.to_vec();
            expected.push("8589934592B");
            assert_eq!(args(&cmd), expected, "{prog}");
        }
    }

    #[test]
    fn command_formats_expect_rank_and_time() {
        let ask = Ask {
            limit: 16 * GIB,
            expect: Some(6 * GIB),
            rank: 20,
            time: Some(Duration::from_secs(1800)),
        };
        let cmd = command(OsStr::new("hgl-ai"), &ask);
        assert_eq!(
            args(&cmd),
            [
                "cap",
                "17179869184B",
                "--expect",
                "6442450944B",
                "--rank",
                "20",
                "--time",
                "1800s",
            ]
        );
        // Default rank is omitted; non-default ranks 0 and 255 are kept.
        for (rank, expected) in [
            (0u8, vec!["1024B", "--rank", "0"]),
            (DEFAULT_RANK, vec!["1024B"]),
            (255u8, vec!["1024B", "--rank", "255"]),
        ] {
            let cmd = command(
                OsStr::new("cap"),
                &Ask {
                    limit: 1024,
                    expect: None,
                    rank,
                    time: None,
                },
            );
            assert_eq!(args(&cmd), expected);
        }
        // Sub-second durations round up to whole seconds, never 0s.
        for (time, expected) in [
            (Duration::ZERO, "1s"),
            (Duration::from_millis(1), "1s"),
            (Duration::from_secs(1), "1s"),
            (Duration::from_millis(1001), "2s"),
            (Duration::from_secs(90), "90s"),
        ] {
            let cmd = command(
                OsStr::new("cap"),
                &Ask {
                    time: Some(time),
                    ..Ask::new(1024)
                },
            );
            assert_eq!(args(&cmd), ["1024B", "--time", expected]);
        }
    }

    fn examples(prefix: &str) -> Vec<(&str, Value)> {
        let mut out: Vec<_> = CONTRACTS
            .iter()
            .filter(|(path, _)| path.starts_with(prefix) && path.ends_with(".json"))
            .map(|(path, text)| (path.as_str(), serde_json::from_str(text).unwrap()))
            .collect();
        out.sort_by_key(|(path, _)| *path);
        out
    }

    /// Check one full `cmd.cap.run` example through `read_line` plus the run-level
    /// exit / result / error contract rules.
    fn run_valid(example: &Value) -> bool {
        let Some(exit) = example["exit"].as_i64().and_then(|e| i32::try_from(e).ok()) else {
            return false;
        };
        if !(0..=255).contains(&exit) {
            return false;
        }
        let Some(lines) = example["lines"].as_array() else {
            return false;
        };
        for entry in lines {
            let text = serde_json::to_string(entry).unwrap();
            if !matches!(read_line(&text), Some(Line::Soft(_) | Line::Waiting(_))) {
                return false;
            }
        }
        let result = example.get("result").filter(|v| !v.is_null());
        let error = example.get("error").filter(|v| !v.is_null());
        match (result, error) {
            (Some(r), None) => {
                let text = serde_json::to_string(r).unwrap();
                matches!(read_line(&text), Some(Line::Result(o)) if o.status == exit)
            }
            (None, Some(e)) => {
                let Some(s) = e.as_str().filter(|s| !s.is_empty()) else {
                    return false;
                };
                matches!(exit, 1 | 2 | 125 | 126 | 127) && read_line(s).is_none()
            }
            _ => false,
        }
    }

    fn verify_ok_fields(path: &str, v3: bool, example: &Value) {
        for entry in example["lines"].as_array().unwrap() {
            let raw = serde_json::to_string(entry).unwrap();
            let parsed = read_line(&raw).unwrap_or_else(|| panic!("{path}: refused {raw}"));
            match (entry["cap"].as_str(), parsed) {
                (Some("soft"), Line::Soft(s)) => {
                    let expected_limit = match entry["limit"].as_str() {
                        Some("memory") => SoftLimit::Memory,
                        Some("time") => SoftLimit::Time,
                        other => panic!("{path}: unexpected limit {other:?}"),
                    };
                    assert_eq!(s.limit, expected_limit, "{path}");
                    assert_eq!(s.soft, entry["soft"].as_str().unwrap(), "{path}");
                    assert_eq!(
                        s.hard_at_ms,
                        entry.get("hard_at_ms").and_then(Value::as_u64),
                        "{path}"
                    );
                    assert_eq!(
                        s.text.as_deref(),
                        entry.get("text").and_then(Value::as_str),
                        "{path}"
                    );
                }
                (Some("waiting"), Line::Waiting(w)) => {
                    let expected_why = match entry["why"].as_str() {
                        Some("total") => Why::Total,
                        Some("available") => Why::Available,
                        Some("line") => Why::Line,
                        Some("check") => Why::Check,
                        other => panic!("{path}: unexpected why {other:?}"),
                    };
                    assert_eq!(w.why, expected_why, "{path}");
                    assert_eq!(w.ask, entry["ask"].as_u64().unwrap(), "{path}");
                    assert_eq!(w.counted, entry["counted"].as_u64().unwrap(), "{path}");
                    assert_eq!(w.total, entry["total"].as_u64().unwrap(), "{path}");
                    assert_eq!(w.available, entry["available"].as_u64().unwrap(), "{path}");
                    assert_eq!(
                        w.ahead,
                        u32::try_from(entry["ahead"].as_u64().unwrap()).unwrap(),
                        "{path}"
                    );
                    assert_eq!(w.waited_ms, entry["waited_ms"].as_u64().unwrap(), "{path}");
                    assert_eq!(
                        w.text.as_deref(),
                        entry.get("text").and_then(Value::as_str),
                        "{path}"
                    );
                }
                other => panic!("{path}: unexpected line {other:?}"),
            }
        }
        if let Some(r) = example.get("result") {
            let raw = serde_json::to_string(r).unwrap();
            let Some(Line::Result(o)) = read_line(&raw) else {
                panic!("{path}: refused result {raw}");
            };
            assert_eq!(o.status, r["status"].as_i64().unwrap() as i32, "{path}");
            assert_eq!(
                o.command_status,
                r.get("command_status")
                    .and_then(Value::as_i64)
                    .map(|n| n as i32),
                "{path}"
            );
            if v3 {
                assert_eq!(o.admitted, r["admitted"].as_bool().unwrap(), "{path}");
                assert_eq!(o.waited_ms, r["waited_ms"].as_u64().unwrap(), "{path}");
                assert_eq!(
                    o.held_peak_bytes,
                    r.get("held_peak_bytes").and_then(Value::as_u64),
                    "{path}"
                );
            } else {
                assert!(o.admitted, "{path}");
                assert_eq!(o.waited_ms, 0, "{path}");
                assert_eq!(o.held_peak_bytes, None, "{path}");
            }
            let expected_method = r.get("method").and_then(Value::as_str).map(|m| match m {
                "scope" => Method::Scope,
                "rlimit" => Method::Rlimit,
                other => panic!("{path}: unexpected method {other}"),
            });
            assert_eq!(o.method, expected_method, "{path}");
            assert_eq!(
                o.memory_limit,
                r["memory_limit"].as_bool().unwrap(),
                "{path}"
            );
            assert_eq!(o.time_limit, r["time_limit"].as_bool().unwrap(), "{path}");
            assert_eq!(o.stopped, r["stopped"].as_bool().unwrap(), "{path}");
            assert_eq!(o.killed, r.get("killed").and_then(Value::as_bool), "{path}");
            assert_eq!(
                o.oom_kills,
                r.get("oom_kills").and_then(Value::as_u64),
                "{path}"
            );
            assert_eq!(
                o.local_oom,
                r.get("local_oom").and_then(Value::as_bool),
                "{path}"
            );
            assert_eq!(
                o.scope_kills_reported,
                r.get("scope_kills_reported").and_then(Value::as_bool),
                "{path}"
            );
            assert_eq!(
                o.peak_bytes,
                r.get("peak_bytes").and_then(Value::as_u64),
                "{path}"
            );
            assert_eq!(
                o.mem_bytes,
                r.get("mem_bytes").and_then(Value::as_u64),
                "{path}"
            );
            assert_eq!(
                o.started,
                r.get("started").and_then(Value::as_bool),
                "{path}"
            );
            assert_eq!(
                o.forwarded,
                r.get("forwarded").and_then(Value::as_bool),
                "{path}"
            );
            assert_eq!(
                o.text.as_deref(),
                r.get("text").and_then(Value::as_str),
                "{path}"
            );
        }
    }

    #[test]
    fn every_ok_example_of_v2_and_v3_reads_cleanly() {
        for (prefix, v3) in [
            ("cap/cmd.cap.run.v2.examples/ok/", false),
            ("cap/cmd.cap.run.v3.examples/ok/", true),
        ] {
            let list = examples(prefix);
            assert!(!list.is_empty(), "missing examples under {prefix}");
            for (path, example) in list {
                assert!(run_valid(&example), "{path} was rejected");
                verify_ok_fields(path, v3, &example);
            }
        }
    }

    #[test]
    fn every_bad_example_of_v2_and_v3_is_rejected() {
        // Examples whose sole fault is the run envelope (`exit`, missing result/error,
        // or having both result and error) rather than an individual stderr JSON line.
        const RUN_LEVEL: &[&str] = &[
            "exit-0-with-memory-limit.json",
            "exit-out-of-range.json",
            "no-result.json",
            "not-admitted-without-error.json",
            "not-admitted-without-error-or-result.json",
            "not-admitted-with-result.json",
            "result-and-error.json",
        ];

        for prefix in [
            "cap/cmd.cap.run.v2.examples/bad/",
            "cap/cmd.cap.run.v3.examples/bad/",
        ] {
            let list = examples(prefix);
            assert!(!list.is_empty(), "missing examples under {prefix}");
            let mut line_rejected = 0usize;
            for (path, example) in list {
                assert!(!run_valid(&example), "{path} was accepted");
                let file = path.rsplit('/').next().unwrap();
                let bad_line = example["lines"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|entry| read_line(&serde_json::to_string(entry).unwrap()).is_none());
                let bad_result = example
                    .get("result")
                    .is_some_and(|r| read_line(&serde_json::to_string(r).unwrap()).is_none());
                if RUN_LEVEL.contains(&file) {
                    assert!(
                        !bad_line && !bad_result,
                        "{path} is listed as run-level only, yet read_line rejected a line"
                    );
                } else {
                    assert!(
                        bad_line || bad_result,
                        "{path} should be rejected directly by read_line"
                    );
                    line_rejected += 1;
                }
            }
            assert!(line_rejected > 0, "{prefix}");
        }
    }

    #[test]
    fn read_line_rejects_non_records_and_malformed_fields() {
        for bad in [
            "",
            "hgl-ai cap: nosuch: command not found",
            "null",
            "[]",
            "123",
            r#"{"line":"result"}"#,
            r#"{"cap":"unknown"}"#,
            // Status / command_status mismatch without a limit or stop.
            r#"{"cap":"result","status":0,"command_status":1,"memory_limit":false,"time_limit":false,"stopped":false}"#,
            // Out-of-range status.
            r#"{"cap":"result","status":256,"command_status":256,"memory_limit":false,"time_limit":false,"stopped":false}"#,
            r#"{"cap":"result","status":-1,"command_status":-1,"memory_limit":false,"time_limit":false,"stopped":false}"#,
            // Float where integer is required.
            r#"{"cap":"result","status":0.0,"command_status":0,"memory_limit":false,"time_limit":false,"stopped":false}"#,
            r#"{"cap":"result","status":0,"command_status":0,"admitted":true,"waited_ms":0.0,"memory_limit":false,"time_limit":false,"stopped":false}"#,
            // v3-only held_peak_bytes without admitted/waited_ms.
            r#"{"cap":"result","status":0,"command_status":0,"memory_limit":false,"time_limit":false,"stopped":false,"held_peak_bytes":1024}"#,
            // Explicit null on non-nullable optional fields (including command_status when !admitted).
            r#"{"cap":"result","status":125,"command_status":null,"admitted":false,"waited_ms":0,"memory_limit":false,"time_limit":false,"stopped":false}"#,
            r#"{"cap":"result","status":0,"command_status":0,"memory_limit":false,"time_limit":false,"stopped":false,"peak_bytes":null}"#,
            r#"{"cap":"result","status":0,"command_status":0,"memory_limit":false,"time_limit":false,"stopped":false,"text":null}"#,
            r#"{"cap":"result","status":0,"command_status":0,"memory_limit":false,"time_limit":false,"stopped":false,"text":""}"#,
            r#"{"cap":"result","status":0,"command_status":0,"memory_limit":false,"time_limit":false,"stopped":false,"method":"cgroup"}"#,
            r#"{"cap":"soft","limit":"time","soft":"1s","hard_at_ms":null}"#,
            // Invalid SIZE or DUR on soft lines.
            r#"{"cap":"soft","limit":"memory","soft":"0G"}"#,
            r#"{"cap":"soft","limit":"memory","soft":".G"}"#,
            r#"{"cap":"soft","limit":"memory","soft":"1..2G"}"#,
            r#"{"cap":"soft","limit":"memory","soft":"6Ki"}"#,
            r#"{"cap":"soft","limit":"memory","soft":"16384P"}"#,
            r#"{"cap":"soft","limit":"time","soft":"20M"}"#,
            r#"{"cap":"soft","limit":"time","soft":"1.5s"}"#,
            r#"{"cap":"soft","limit":"time","soft":"-5s"}"#,
            // Empty text on waiting line.
            r#"{"cap":"waiting","why":"total","ask":1,"counted":1,"total":1,"available":0,"ahead":0,"waited_ms":0,"text":""}"#,
        ] {
            assert_eq!(read_line(bad), None, "accepted: {bad}");
        }
    }

    #[test]
    fn read_line_accepts_forward_fields_trailing_newline_and_limit_override_status() {
        // Limit hit may override a different command_status (e.g. command exited 0 right at limit).
        let line = concat!(
            r#"{"cap":"result","status":137,"command_status":0,"admitted":true,"waited_ms":12,"#,
            r#""memory_limit":true,"time_limit":false,"stopped":false,"future_field":"ok"}"#,
            "\n"
        );
        let Some(Line::Result(o)) = read_line(line) else {
            panic!("expected result");
        };
        assert_eq!(o.status, 137);
        assert_eq!(o.command_status, Some(0));
        assert!(o.memory_limit);
        assert_eq!(o.waited_ms, 12);

        // Fractional / spaced SIZE and bare-seconds DUR on soft lines.
        for soft in [
            ".5kiB",
            "1.G",
            " 48gb ",
            "1.0000000000000000000000000000000000000000G",
            "0.302231454903657293676544P",
            "0.00000000000000088817841970012523233890533447265625P",
        ] {
            let raw =
                serde_json::json!({"cap": "soft", "limit": "memory", "soft": soft}).to_string();
            assert!(matches!(read_line(&raw), Some(Line::Soft(_))), "{soft}");
        }
        assert_eq!(
            parse_size("0.302231454903657293676544P"),
            Some(340_282_366_920_938)
        );
        assert_eq!(
            parse_size("0.00000000000000088817841970012523233890533447265625P"),
            Some(1)
        );
        assert_eq!(
            parse_size("0.00000000000000088817841970012523233890533447265624P"),
            None
        );
        for dur in ["240", "0s", " 3m ", "1d"] {
            let raw = serde_json::json!({"cap": "soft", "limit": "time", "soft": dur}).to_string();
            assert!(matches!(read_line(&raw), Some(Line::Soft(_))), "{dur}");
        }
    }
}
