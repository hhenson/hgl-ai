//! v2 /usage collector, bucket parser and Agy login from the newest logs.
use chrono::{DateTime, Utc};
use hgl_ai_kit::{
    adaptor::{stamp::account_fingerprint, unattended},
    clock::utc_stamp,
};
use serde::Serialize;
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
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

/// `agy -p "/usage"`: `<bucket>\t<window> Limit Remaining\t<pct>%\t<reset RFC 3339>`.
/// A reset at the epoch is a window not started. A disabled window is unavailable until
/// the same pool's weekly reset.
pub fn agy_usage(text: &str) -> Parsed {
    let mut p = Parsed::default();
    let mut disabled = Vec::new();
    for raw in text.lines() {
        let line = raw.trim_end();
        if line.trim().is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split('\t').map(str::trim).collect();
        let parsed = match f.as_slice() {
            ["", ..] => None,
            [scope, limit, "disabled"] => agy_window(limit).map(|window| {
                disabled.push(p.buckets.len());
                UsageBucket {
                    scope: agy_scope(scope),
                    window,
                    used_pct: 100.0,
                    resets_at: None,
                }
            }),
            [scope, limit, remaining, reset] => (|| {
                let window = agy_window(limit)?;
                let remaining = pct(remaining)?;
                let reset = DateTime::parse_from_rfc3339(reset)
                    .ok()?
                    .with_timezone(&Utc);
                Some(UsageBucket {
                    scope: agy_scope(scope),
                    window,
                    used_pct: 100.0 - remaining,
                    resets_at: (reset.timestamp() > 0).then(|| utc_stamp(reset)),
                })
            })(),
            _ => None,
        };
        match parsed {
            Some(b) => p.buckets.push(b),
            None => p.keep(line),
        }
    }
    for i in disabled {
        let scope = p.buckets[i].scope.clone();
        p.buckets[i].resets_at = p
            .buckets
            .iter()
            .find(|b| b.scope == scope && b.window == "week")
            .and_then(|b| b.resets_at.clone());
    }
    p.keep_all_if_empty(text);
    p
}

fn agy_window(s: &str) -> Option<String> {
    let window = s.strip_suffix(" Limit Remaining")?;
    if window.is_empty() {
        return None;
    }
    Some(match window {
        "Five Hour" => "5h".to_string(),
        "Weekly" => "week".to_string(),
        w => w.to_lowercase().replace(' ', "-"),
    })
}

fn agy_scope(s: &str) -> String {
    match s {
        "Gemini Models" => "gemini".into(),
        "Claude and GPT models" => "claude+gpt".into(),
        other => other
            .to_lowercase()
            .trim_end_matches(" models")
            .replace(" and ", "+")
            .replace(' ', "-"),
    }
}

/// The signed-in account of an agy log: the last `applyAuthResult: email=<id>` line whose
/// id (up to a comma) is a whole address. Concurrent writers can interleave two log lines, cutting the
/// address short where the other line begins; such a fragment is no account (hgl-ai#1219).
pub fn agy_account(log: &str) -> Option<String> {
    log.lines()
        .filter_map(|l| l.split_once("applyAuthResult: email=").map(|(_, r)| r))
        .filter_map(|r| r.split(',').next().map(str::trim))
        .rfind(|id| is_address(id))
        .map(str::to_string)
}

/// `local@domain.tld`: no space or control character, one `@`, a dot inside the domain.
fn is_address(id: &str) -> bool {
    let Some((local, domain)) = id.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.contains('@')
        && domain.split('.').count() >= 2
        && domain.split('.').all(|label| !label.is_empty())
        && id.chars().all(|c| !c.is_whitespace() && !c.is_control())
}

/// agy logs read, newest first, looking for its sign-in line.
const AGY_LOGS_TRIED: usize = 8;
/// The most of a file read: account files, a rollout, a log.
const MAX_FILE_BYTES: u64 = 64 << 20;

/// agy's structured quota response.
const AGY_USAGE_ARGS: [&str; 4] = ["-p", "/usage", "--output-format", "json"];

/// A structured authentication failure distinguishes a signed-out CLI from a failed probe.
fn agy_signed_in(success: bool, result: &serde_json::Value) -> Option<bool> {
    if success && result["status"] == "SUCCESS" {
        Some(true)
    } else if result["error"]
        .as_str()
        .is_some_and(|s| s.to_ascii_lowercase().contains("authenticat"))
    {
        Some(false)
    } else {
        None
    }
}

fn login_log_dir(home: &Path) -> Result<PathBuf, String> {
    let dir = home.join("log");
    if dir.is_symlink() {
        return Err("unsafe login log directory".into());
    }
    Ok(dir)
}

fn is_login_log(entry: &std::fs::DirEntry) -> bool {
    entry
        .file_name()
        .to_str()
        .is_some_and(|n| n.starts_with("cli-") && n.ends_with(".log"))
}

/// Snapshot existing `cli-*.log` sizes by `(dev, ino)` right before `/usage` so
/// usage attribution only reads account lines written by the current `/usage` call.
fn snapshot_logs(home: &Path) -> Result<std::collections::HashMap<(u64, u64), u64>, String> {
    use std::os::unix::fs::MetadataExt as _;
    let dir = login_log_dir(home)?;
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(std::collections::HashMap::new());
        }
        Err(e) => return Err(format!("agy's logs at {}: {e}", dir.display())),
    };
    let mut sizes = std::collections::HashMap::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("agy's logs at {}: {e}", dir.display()))?;
        if !is_login_log(&entry) {
            continue;
        }
        match std::fs::symlink_metadata(entry.path()) {
            Ok(meta) if meta.is_file() => {
                sizes.insert((meta.dev(), meta.ino()), meta.len());
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("agy's logs at {}: {e}", dir.display())),
        }
    }
    Ok(sizes)
}

fn agy_login_with(
    home: &Path,
    before: &std::collections::HashMap<(u64, u64), u64>,
    max_bytes: u64,
) -> Result<String, String> {
    let dir = login_log_dir(home)?;
    let (logs, failed) = newest_changed(&dir, before)
        .map_err(|e| format!("agy's logs at {}: {e}", dir.display()))?;
    account_in(logs, failed, |log| read_new_tail(log, before, max_bytes))
}

/// The account that the first of `logs` names that names one. `read` gives what a log has
/// gained; `failed` is why an earlier look at one failed.
fn account_in(
    logs: Vec<PathBuf>,
    mut failed: Option<std::io::Error>,
    mut read: impl FnMut(&Path) -> std::io::Result<Option<String>>,
) -> Result<String, String> {
    for log in logs {
        match read(&log) {
            Ok(text) => {
                if let Some(account) = text.as_deref().and_then(agy_account) {
                    return Ok(account);
                }
            }
            // Gone since the scan.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                tracing::warn!("reading a new login log: {e}");
                failed.get_or_insert(e);
            }
        }
    }
    Err(match failed {
        Some(e) => format!("agy's newest logs cannot be read: {e}"),
        None => "agy's newest logs name no signed-in account".to_string(),
    })
}

/// The login logs in `dir` that have grown since `before` or are new, newest first and at
/// most [`AGY_LOGS_TRIED`], by their metadata alone. Beside them, why one of the logs could
/// not be looked at.
fn newest_changed(
    dir: &Path,
    before: &std::collections::HashMap<(u64, u64), u64>,
) -> std::io::Result<(Vec<PathBuf>, Option<std::io::Error>)> {
    use std::{cmp::Reverse, os::unix::fs::MetadataExt as _};
    let mut newest = std::collections::BinaryHeap::new();
    let mut failed = None;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if !is_login_log(&entry) {
            continue;
        }
        let path = entry.path();
        let (meta, modified) = match std::fs::symlink_metadata(&path)
            .and_then(|meta| meta.modified().map(|modified| (meta, modified)))
        {
            Ok(found) => found,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                failed.get_or_insert(e);
                continue;
            }
        };
        let size = before.get(&(meta.dev(), meta.ino())).copied();
        if !meta.is_file() || meta.len() <= size.unwrap_or(0) {
            continue;
        }
        newest.push(Reverse((modified, path)));
        if newest.len() > AGY_LOGS_TRIED {
            newest.pop();
        }
    }
    let newest = newest.into_sorted_vec().into_iter();
    Ok((newest.map(|Reverse((_, path))| path).collect(), failed))
}

/// Read only bytes written since `before`, bounded to at most `max_bytes` from the end.
/// Returns `Ok(None)` when the file has not grown since `before`.
fn read_new_tail(
    p: &Path,
    before: &std::collections::HashMap<(u64, u64), u64>,
    max_bytes: u64,
) -> std::io::Result<Option<String>> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(p)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(std::io::Error::other("log is not a regular file"));
    }
    let len = meta.len();
    let start = match before.get(&(meta.dev(), meta.ino())).copied() {
        Some(prev) if len <= prev => return Ok(None),
        Some(prev) => prev,
        None => 0,
    };
    let available = len - start;
    if available == 0 {
        return Ok(None);
    }
    let mut buf = Vec::new();
    let drop_partial = if available > max_bytes {
        let win_start = len - max_bytes;
        let mut prev_byte = [0u8; 1];
        file.seek(SeekFrom::Start(win_start - 1))?;
        file.read_exact(&mut prev_byte)?;
        file.take(max_bytes).read_to_end(&mut buf)?;
        prev_byte[0] != b'\n'
    } else {
        if start > 0 {
            file.seek(SeekFrom::Start(start))?;
        }
        file.take(max_bytes).read_to_end(&mut buf)?;
        false
    };
    let slice = if drop_partial {
        match buf.iter().position(|&b| b == b'\n') {
            Some(i) => &buf[i + 1..],
            None => &[],
        }
    } else {
        &buf[..]
    };
    Ok(Some(String::from_utf8_lossy(slice).into_owned()))
}

pub fn agy_has_models(ok: bool, stdout: &[u8]) -> bool {
    ok && String::from_utf8_lossy(stdout)
        .lines()
        .map(str::trim)
        .any(|line| !line.is_empty() && !line.starts_with("Fetching"))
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
    pub agy: &'a Path,
    pub dir: &'a Path,
    pub timeout: Duration,
    pub cleanup: hgl_ai_kit::adaptor::child::Cleanup,
}

/// Resolve the active layout before asking for models or usage.
pub async fn collect(cfg: &super::Config, login: &str) -> Result<UsageRecord, Skipped> {
    if super::auth::active(cfg)
        .await
        .map_err(|e| {
            if e.not_installed {
                Skipped::new("CLI is not installed")
            } else {
                Skipped::new(&e.why)
            }
        })?
        .is_none()
    {
        return Err(Skipped::new("not signed in"));
    }
    let dir = cfg.home.join(super::auth::NATIVE);
    let src = &Sources {
        agy: &cfg.program,
        env: &cfg.env,
        dir: &dir,
        timeout: cfg.usage_timeout(),
        cleanup: cfg.cleanup(),
    };
    probe(src).await?;
    let before = snapshot_logs(src.dir).map_err(|why| Skipped::new(&why))?;
    let usage = cli_output(src, &AGY_USAGE_ARGS, src.timeout).await?;
    let result: serde_json::Value = serde_json::from_slice(&usage.stdout)
        .map_err(|_| Skipped::new("agy returned an invalid usage result"))?;
    match agy_signed_in(usage.ok, &result) {
        Some(true) => {}
        Some(false) => return Err(Skipped::new("not signed in")),
        None => return Err(Skipped::new("agy usage check failed")),
    }
    let text = result["response"]
        .as_str()
        .ok_or_else(|| Skipped::new("agy returned no usage table"))?;
    let now = Utc::now();
    let account =
        agy_login_with(src.dir, &before, MAX_FILE_BYTES).map_err(|why| Skipped::new(&why))?;
    let parsed = agy_usage(text);
    Ok(UsageRecord {
        runtime: "agy",
        account: account_fingerprint(&account),
        host: cfg.host.clone(),
        plan: None,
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

/// v2 checks for a usable login without triggering interactive OAuth. Only the CLI's
/// own request to sign in says that the login is signed out: it fails alike where the
/// network is down (#3031).
pub async fn probe(src: &Sources<'_>) -> Result<(), Skipped> {
    let limit = src.timeout.min(Duration::from_secs(20));
    let models = cli_output(src, &["models"], limit).await?;
    if agy_has_models(models.ok, &models.stdout) {
        Ok(())
    } else if !models.ok && asks_to_sign_in(&models.stderr) {
        Err(Skipped::new("not signed in"))
    } else {
        Err(Skipped::new("agy models check failed"))
    }
}

/// `agy models` signed out, or with a saved login that it cannot use (1.6.2, exit 1):
/// `Error: Please sign in to view available models. Launch the CLI ...`.
fn asks_to_sign_in(stderr: &[u8]) -> bool {
    String::from_utf8_lossy(stderr)
        .to_ascii_lowercase()
        .contains("please sign in")
}

/// Run the CLI (stdin closed, in the home directory) under the login and return its
/// output. Never relay a CLI diagnostic, which may contain an OAuth URL or
/// credential.
async fn cli_output(
    src: &Sources<'_>,
    args: &[&str],
    timeout: Duration,
) -> Result<hgl_ai_kit::adaptor::child::Output, Skipped> {
    use hgl_ai_kit::adaptor::child::{Failure, output};
    const LIMIT: usize = 128 * 1024;
    let mut cmd = unattended::command(src.agy, src.env, super::UNATTENDED)
        .map_err(|_| Skipped::new("cannot prepare CLI"))?;
    cmd.args(args).stderr(std::process::Stdio::piped());
    if let Some(h) = src
        .env
        .iter()
        .find(|(k, _)| k == "HOME")
        .map(|(_, v)| v)
        .filter(|h| Path::new(h).is_dir())
    {
        cmd.current_dir(h);
    }
    output(cmd, LIMIT, timeout, src.cleanup).await.map_err(|e| {
        Skipped::new(match e {
            Failure::Start(e) if e.kind() == std::io::ErrorKind::NotFound => "CLI is not installed",
            Failure::Start(_) => "could not start CLI",
            Failure::Read(_) => "could not read CLI output",
            Failure::Wait(_) => "could not wait for CLI",
            Failure::TooLarge => "CLI output too large",
            Failure::TimedOut => "CLI check timed out",
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn b(scope: &str, window: &str, used: f64, resets: Option<&str>) -> UsageBucket {
        UsageBucket {
            scope: scope.into(),
            window: window.into(),
            used_pct: used,
            resets_at: resets.map(String::from),
        }
    }

    #[test]
    fn agy_captured() {
        let p = agy_usage(include_str!("../../fixtures/agy-usage.txt"));
        assert_eq!(
            p.buckets,
            vec![
                b("gemini", "week", 19.0, Some("20261203T135517Z")),
                b("gemini", "5h", 10.0, Some("20261127T195517Z")),
                b("claude+gpt", "week", 10.0, Some("20261204T101428Z")),
                b("claude+gpt", "5h", 100.0, Some("20261204T101428Z")),
            ]
        );
        assert!(p.unparsed.is_empty());
        let p = agy_usage("Gemini Models\tWeekly Limit Remaining\tlots\t2026-12-03T13:55:17Z\nX\n");
        assert!(p.buckets.is_empty());
        assert_eq!(p.unparsed.len(), 2);
        assert_eq!(agy_scope("Other Models"), "other");
        assert_eq!(agy_scope("Kimi Models"), "kimi");
    }

    #[test]
    fn agy_accounts() {
        assert_eq!(
            agy_account(include_str!("../../fixtures/agy-cli.log")).as_deref(),
            Some("someone@example.com")
        );
        let two = "x applyAuthResult: email=a@b.example, authMethod=consumer\ny applyAuthResult: email=c@d.example, authMethod=consumer\n";
        assert_eq!(agy_account(two).as_deref(), Some("c@d.example"));
        assert_eq!(agy_account("no sign-in here\n"), None);
    }

    /// hgl-ai#1219: two writers interleaved their lines, cutting an address short; the
    /// fragment named two accounts that never existed.
    #[test]
    fn agy_account_ignores_interleaved_fragments() {
        let whole = "I1127 server_oauth.go:221] applyAuthResult: email=a@b.example, authMethod=consumer, quotaProject=\n";
        let cut_at_domain = "I1204 01:30:11 server_oauth.go:221] applyAuthResult: email=a@b.I1204 01:30:12 http_helpers.go:816] URL: https://x.example/v1:fetch Trace: 0x8f\n";
        let cut_in_name = "I1205 01:11:01 server_oauth.go:221] applyAuthResult: email=aI1205 01:11:02 http_helpers.go:816] URL: https://x.example Trace: 0xbc\n";
        let no_dot = "x applyAuthResult: email=a@b, authMethod=consumer\n";
        for fragment in [cut_at_domain, cut_in_name, no_dot] {
            // Newest line: a fragment never hides the whole address before it.
            assert_eq!(
                agy_account(&format!("{whole}{fragment}")).as_deref(),
                Some("a@b.example"),
                "{fragment}"
            );
            assert_eq!(agy_account(fragment), None, "{fragment}");
        }
    }

    /// #2816: read a bounded tail of newly written log bytes, keep an exact newline
    /// boundary intact, and never attribute usage to prior-account entries even when
    /// an old log receives a later diagnostic append.
    #[test]
    fn agy_login_reads_bounded_tail_and_ignores_stale_logs() {
        use std::fs;
        use std::io::Write as _;
        let d = tempfile::tempdir().unwrap();
        let log_dir = d.path().join("log");
        fs::create_dir(&log_dir).unwrap();
        let at = |secs: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000 + secs);
        let write_at = |name: &str, body: &str, secs: u64| {
            let mut f = fs::File::create(log_dir.join(name)).unwrap();
            f.write_all(body.as_bytes()).unwrap();
            f.set_modified(at(secs)).unwrap();
        };

        // Account A wrote an auth line at t10, and another log has A's auth line
        // followed by trailing diagnostics.
        let prior = "applyAuthResult: email=prior@a.example, authMethod=consumer\n";
        let shrink_body = format!("{prior}trailing diagnostic\n");
        write_at("cli-old.log", prior, 10);
        write_at("cli-shrink.log", &shrink_body, 15);
        write_at("cli-stale.log", prior, 50);
        write_at("other.log", prior, 60);
        // Snapshot right before `/usage` (after any prior login or `models` probe).
        let before = snapshot_logs(d.path()).unwrap();
        assert_eq!(before.len(), 3);
        write_at("other.log", &format!("{prior}{prior}"), 60);
        // A metadata error while snapshotting fails closed instead of omitting an existing log.
        {
            use std::os::unix::fs::PermissionsExt as _;
            fs::set_permissions(&log_dir, fs::Permissions::from_mode(0o400)).unwrap();
            let snap = snapshot_logs(d.path());
            fs::set_permissions(&log_dir, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(snap.is_err());
        }
        // Appending a diagnostic to A's log, or truncating only the diagnostics from
        // an existing inode, must never attribute usage to A's earlier auth line.
        {
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(log_dir.join("cli-old.log"))
                .unwrap();
            f.write_all(b"I1225 diagnostic line without auth\n")
                .unwrap();
            f.set_modified(at(30)).unwrap();
        }
        {
            let f = fs::OpenOptions::new()
                .write(true)
                .open(log_dir.join("cli-shrink.log"))
                .unwrap();
            f.set_len(prior.len() as u64).unwrap();
            f.set_modified(at(32)).unwrap();
        }
        assert!(agy_login_with(d.path(), &before, 256).is_err());

        // Exact boundary: prefix ending in `\n` followed by exactly `max_bytes` of a
        // complete auth line must preserve that first complete line.
        let exact_line = "applyAuthResult: email=exact@a.example, authMethod=consumer\n";
        let exact_len = exact_line.len() as u64;
        let exact_body = format!("prefix line\n{exact_line}");
        write_at("cli-exact.log", &exact_body, 35);
        let got = agy_login_with(d.path(), &before, exact_len).unwrap();
        assert_eq!(got, "exact@a.example");
        // One byte shorter cuts into the line and drops the partial first line.
        assert!(agy_login_with(d.path(), &before, exact_len - 1).is_err());

        // A large newly written log whose current sign-in appears only in the tail is read.
        let filler = "x".repeat(200);
        let large = format!(
            "applyAuthResult: email=head@a.example, authMethod=consumer\n\
             {filler}\n\
             applyAuthResult: email=tail@a.example, authMethod=consumer\n"
        );
        write_at("cli-large.log", &large, 40);
        let got = agy_login_with(d.path(), &before, 128).unwrap();
        assert_eq!(got, "tail@a.example");

        // Lines before the bounded tail window are not read.
        let head_only =
            format!("applyAuthResult: email=head@a.example, authMethod=consumer\n{filler}\n");
        write_at("cli-large.log", &head_only, 40);
        fs::remove_file(log_dir.join("cli-exact.log")).unwrap();
        assert!(agy_login_with(d.path(), &before, 128).is_err());

        let mut stale = fs::OpenOptions::new()
            .append(true)
            .open(log_dir.join("cli-stale.log"))
            .unwrap();
        stale
            .write_all(b"applyAuthResult: email=current@a.example, authMethod=consumer\n")
            .unwrap();
        stale.set_modified(at(55)).unwrap();
        assert_eq!(
            agy_login_with(d.path(), &before, 128).unwrap(),
            "current@a.example"
        );

        let real_log_dir = d.path().join("real-log");
        fs::rename(&log_dir, &real_log_dir).unwrap();
        std::os::unix::fs::symlink(&real_log_dir, &log_dir).unwrap();
        assert_eq!(
            snapshot_logs(d.path()).unwrap_err(),
            "unsafe login log directory"
        );
        assert_eq!(
            agy_login_with(d.path(), &before, 128).unwrap_err(),
            "unsafe login log directory"
        );
    }

    /// #7900: only the newest logs that changed are opened, and one that cannot be read is
    /// no sign that nobody is signed in.
    #[test]
    fn agy_login_opens_the_newest_changed_logs_and_tells_a_failed_read() {
        use std::fs;
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("log");
        fs::create_dir(&dir).unwrap();
        let path = |name: &str| dir.join(format!("cli-{name}.log"));
        let write = |name: &str, body: &str, secs: u64| {
            fs::write(path(name), body).unwrap();
            let file = fs::File::options().write(true).open(path(name)).unwrap();
            file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        let line = "applyAuthResult: email=now@a.example, authMethod=consumer\n";
        // The newest of all, and it has not changed.
        write("same", line, 900);
        let before = snapshot_logs(d.path()).unwrap();
        let login = || agy_login_with(d.path(), &before, 256);
        let nobody = Err("agy's newest logs name no signed-in account".to_string());
        assert_eq!(login(), nobody);

        write("account", line, 100);
        write("empty", "", 800);
        for n in 1..AGY_LOGS_TRIED as u64 {
            write(&format!("new-{n}"), "diagnostic\n", 100 + n);
        }
        assert_eq!(login().unwrap(), "now@a.example");
        let changed = || {
            let (logs, failed) = newest_changed(&dir, &before).unwrap();
            assert!(failed.is_none());
            logs
        };
        let logs = changed();
        assert_eq!(logs.len(), AGY_LOGS_TRIED);
        assert_eq!((&logs[0], &logs[7]), (&path("new-7"), &path("account")));

        // One more is newer: the limit counts changed logs.
        write("new-8", "diagnostic\n", 108);
        assert_eq!(login(), nobody);

        // A failed read, whatever the one who runs this may read.
        let failing = |kind: std::io::ErrorKind| {
            account_in(changed(), None, |log| {
                if log == path("new-8") {
                    return Err(kind.into());
                }
                read_new_tail(log, &before, 256)
            })
        };
        let denied = std::io::ErrorKind::PermissionDenied;
        let refused = failing(denied).unwrap_err();
        assert!(refused.starts_with("agy's newest logs cannot be read: "));
        // One that went since the scan is no failure.
        assert_eq!(failing(std::io::ErrorKind::NotFound), nobody);
        // Another log that names the account still does.
        write("new-7", line, 107);
        assert_eq!(failing(denied).unwrap(), "now@a.example");
        // A failed look at a log counts as a failed read.
        let refused = account_in(Vec::new(), Some(denied.into()), |_| Ok(None));
        assert!(refused.unwrap_err().contains("cannot be read"));
    }
}
