//! The local v2 tree commands, plus admission and release.
use crate::{
    place::{Place, User},
    release::Ask,
    *,
};
use hgl_ai_kit::{
    command::{Command, Ctx, Done, Usage, WithValue},
    settings,
    way::{self, Check},
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::ffi::{OsStr, OsString};
use std::path::Path;

pub struct Tree;

const HEALTH_USAGE: &str = "usage: tree health [--json]";
const HEALTH_DETAIL_MAX_BYTES: usize = 512;
const HEALTH_MAX_LOCK_FINDINGS: usize = 64;
const HEALTH_SAMPLE_FINDINGS: usize = 5;
const HEALTH_MAX_GIT_DEPTH: usize = 32;

/// Check raw CLI arguments for `health` usage errors (extra arguments or `--request`)
/// before `hgl_ai_kit::command::parse` reads and decodes any request payload, so
/// malformed JSON or an open stdin still returns `Usage` (exit 2) without blocking.
pub fn health_usage_error(args: &[String]) -> Option<Usage> {
    let (words, has_request) = tree_words(args);
    let rest = match words.as_slice() {
        ["tree", "health", rest @ ..] | ["health", rest @ ..] => rest,
        _ => return None,
    };
    if let Some(extra) = rest.first() {
        let msg = format!("unexpected argument {extra:?}; {HEALTH_USAGE}");
        return Some(Usage(msg));
    }
    if has_request {
        let msg = format!("health takes no --request; {HEALTH_USAGE}");
        return Some(Usage(msg));
    }
    None
}

fn tree_words(args: &[String]) -> (Vec<&str>, bool) {
    let mut words = Vec::new();
    let mut has_request = false;
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(f, v)| (f, Some(v)));
        match flag {
            "--json" if inline.is_none() => {}
            "--host-file" => {
                if inline.is_none() {
                    it.next();
                }
            }
            "--request" => {
                has_request = true;
                if inline.is_none() {
                    it.next();
                }
            }
            _ => words.push(arg.as_str()),
        }
    }
    (words, has_request)
}

pub fn is_verify_head(args: &[String]) -> bool {
    matches!(tree_words(args).0.as_slice(), ["tree", "verify-head", ..])
}

fn verify_error(code: &str, error: impl std::fmt::Display) -> anyhow::Error {
    let message = single_line(&error.to_string(), 1024);
    WithValue::new(
        anyhow::anyhow!("{message}"),
        json!({"code": code, "error": message}),
    )
    .into()
}

/// Validate health arguments before reading input and report verify-head request errors as JSON.
pub fn run_args(
    args: &[String],
    parse: impl FnOnce(&[String], &mut dyn std::io::Read) -> anyhow::Result<Ctx>,
    stdin: &mut dyn std::io::Read,
    out: &mut dyn std::io::Write,
    err: &mut dyn std::io::Write,
) -> i32 {
    let parsed = match health_usage_error(args) {
        Some(usage) => Err(usage.into()),
        None => parse(args, stdin).map_err(|error| {
            if is_verify_head(args) && !error.is::<Usage>() {
                verify_error("bad-request", error)
            } else {
                error
            }
        }),
    };
    hgl_ai_kit::command::run_parsed(&Tree, args, parsed, stdin, out, err)
}

const LIST_USAGE: &str = "usage: tree list [--local] [--stale] [--repo REPO] [--seat SEAT] \
                          [--kind task|review|test|debug|gate|main] [--limit N] [--no-size] \
                          [--json]";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListKind {
    Task,
    Review,
    Test,
    Debug,
    Gate,
    Main,
}

impl ListKind {
    fn parse(s: &str) -> Option<Self> {
        match s {
            "task" => Some(Self::Task),
            "review" => Some(Self::Review),
            "test" => Some(Self::Test),
            "debug" => Some(Self::Debug),
            "gate" => Some(Self::Gate),
            "main" => Some(Self::Main),
            _ => None,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ListFilter<'a> {
    pub repo: Option<&'a str>,
    pub seat: Option<&'a str>,
    pub kind: Option<ListKind>,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ListAsk<'a> {
    pub stale: bool,
    pub filter: ListFilter<'a>,
    pub limit: Option<usize>,
    pub no_size: bool,
}

fn list_usage(detail: impl std::fmt::Display) -> Usage {
    Usage(format!("{detail}; {LIST_USAGE}"))
}

fn parse_limit(value: &str) -> std::result::Result<usize, Usage> {
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(list_usage("--limit requires a positive integer"));
    }
    value
        .parse::<usize>()
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| list_usage("--limit requires a positive integer"))
}

fn next_flag_value<'a>(
    flag: &str,
    inline: Option<&'a str>,
    iter: &mut std::slice::Iter<'_, &'a str>,
) -> std::result::Result<&'a str, Usage> {
    if let Some(value) = inline {
        if value.is_empty() {
            return Err(list_usage(format!("{flag} needs a value")));
        }
        return Ok(value);
    }
    match iter.next().copied() {
        Some(value) if !value.is_empty() && !value.starts_with('-') => Ok(value),
        _ => Err(list_usage(format!("{flag} needs a value"))),
    }
}

fn valid_written_seat(s: &str) -> bool {
    let Some((left, issue)) = s.rsplit_once('#') else {
        return false;
    };
    if place::number(issue).is_err() {
        return false;
    }
    left.match_indices('-').any(|(i, _)| {
        let head = &left[..i];
        let repo = &left[i + 1..];
        (place::worker_role(head) || valid_name(head, true)) && check_task_repo(repo).is_ok()
    })
}

fn valid_seat_key(seat: &str) -> bool {
    match hgl_ai_kit::Seat::from_key(seat) {
        Ok(hgl_ai_kit::Seat::Worker { repo, .. } | hgl_ai_kit::Seat::Topic { repo, .. }) => {
            check_task_repo(&repo).is_ok()
        }
        Ok(hgl_ai_kit::Seat::Control { .. }) => true,
        Err(_) => false,
    }
}

fn valid_seat_filter(seat: &str) -> bool {
    !seat.starts_with('-')
        && (valid_name(seat, true) || valid_seat_key(seat) || valid_written_seat(seat))
}

impl<'a> ListAsk<'a> {
    /// Parse the words after `tree list`.
    pub fn read(args: &[&'a str]) -> std::result::Result<Self, Usage> {
        let mut ask = Self::default();
        let mut local = false;
        let mut iter = args.iter();
        while let Some(&arg) = iter.next() {
            if !arg.starts_with('-') {
                return Err(list_usage(format!("unexpected argument {arg:?}")));
            }
            let (flag, inline) = arg
                .split_once('=')
                .map_or((arg, None), |(f, v)| (f, Some(v)));
            match flag {
                "--local" => {
                    if inline.is_some() {
                        return Err(list_usage("--local takes no value"));
                    }
                    if local {
                        return Err(list_usage("duplicate --local"));
                    }
                    local = true;
                }
                "--stale" => {
                    if inline.is_some() {
                        return Err(list_usage("--stale takes no value"));
                    }
                    if ask.stale {
                        return Err(list_usage("duplicate --stale"));
                    }
                    ask.stale = true;
                }
                "--no-size" => {
                    if inline.is_some() {
                        return Err(list_usage("--no-size takes no value"));
                    }
                    if ask.no_size {
                        return Err(list_usage("duplicate --no-size"));
                    }
                    ask.no_size = true;
                }
                "--repo" => {
                    if ask.filter.repo.is_some() {
                        return Err(list_usage("duplicate --repo"));
                    }
                    let value = next_flag_value(flag, inline, &mut iter)?;
                    if check_task_repo(value).is_err() {
                        return Err(list_usage(format!("invalid --repo {value:?}")));
                    }
                    ask.filter.repo = Some(value);
                }
                "--seat" => {
                    if ask.filter.seat.is_some() {
                        return Err(list_usage("duplicate --seat"));
                    }
                    let value = next_flag_value(flag, inline, &mut iter)?;
                    if !valid_seat_filter(value) {
                        return Err(list_usage(format!("invalid --seat {value:?}")));
                    }
                    ask.filter.seat = Some(value);
                }
                "--kind" => {
                    if ask.filter.kind.is_some() {
                        return Err(list_usage("duplicate --kind"));
                    }
                    let value = next_flag_value(flag, inline, &mut iter)?;
                    let Some(kind) = ListKind::parse(value) else {
                        return Err(list_usage(format!("invalid --kind {value:?}")));
                    };
                    ask.filter.kind = Some(kind);
                }
                "--limit" => {
                    if ask.limit.is_some() {
                        return Err(list_usage("duplicate --limit"));
                    }
                    let value = next_flag_value(flag, inline, &mut iter)?;
                    ask.limit = Some(parse_limit(value)?);
                }
                _ => return Err(list_usage(format!("unknown option {flag:?}"))),
            }
        }
        Ok(ask)
    }
}

#[derive(Deserialize)]
struct Settings {
    host: String,
    work_root: String,
    #[serde(flatten)]
    remote: Remote,
    stale_after: Option<String>,
}

impl Settings {
    fn trees(&self) -> anyhow::Result<Trees> {
        anyhow::ensure!(
            valid_name(&self.host, false) && self.remote.clone_url.contains("{repo}"),
            "invalid tree host or clone_url"
        );
        Ok(Trees::with(
            Layout::new(settings::expand(&self.work_root)?)?,
            &self.host,
            &self.remote,
            Git::default(),
        ))
    }
}

#[derive(Deserialize)]
struct VerifyHead {
    repo: String,
    head: String,
}

fn verify_head(ctx: &Ctx) -> anyhow::Result<Done> {
    let request: VerifyHead = ctx
        .request
        .as_ref()
        .ok_or_else(|| verify_error("bad-request", "verify-head requires a request"))
        .and_then(|value| place::parse(value).map_err(|e| verify_error("bad-request", e)))?;
    check_task_repo(&request.repo).map_err(|e| verify_error("bad-request", e))?;
    check_head(&request.head).map_err(|e| verify_error("bad-request", e))?;
    let trees = ctx
        .host_file()
        .and_then(|path| settings::load_from::<Settings>(&path, "tree").map_err(Into::into))
        .and_then(|config| config.trees())
        .map_err(|e| verify_error("not-clean", e))?;
    trees
        .verify_head(&request.repo, &request.head)
        .map_err(|e| {
            let code = match &e {
                TreeError::Refused(code, _) => *code,
                _ => "not-clean",
            };
            verify_error(code, e)
        })?;
    let value = json!({"repo": request.repo, "head": request.head});
    let text = value.to_string();
    Ok(Done::new(value, text))
}

impl Command for Tree {
    fn unit(&self) -> &str {
        "tree"
    }
    fn version(&self) -> &str {
        env!("CARGO_PKG_VERSION")
    }
    fn checks(&self, ctx: &Ctx) -> Vec<Check> {
        self.checks_with(ctx, probe_default_git, &probe_git_lock)
    }
    fn words(&self, id: &str) -> Vec<String> {
        id.split('.').skip(1).take(2).map(str::to_owned).collect()
    }
    fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
        self.run_with_clock(ctx, chrono::Utc::now)
    }
}

impl Tree {
    fn checks_with(
        &self,
        ctx: &Ctx,
        git_probe: impl FnOnce(Option<&OsStr>) -> std::result::Result<String, String>,
        lock_probe: &dyn Fn(&Path) -> GitLockState,
    ) -> Vec<Check> {
        let (settings_check, work_root) = check_settings(ctx);
        let mut checks = vec![settings_check];
        let mut scan_locks = false;
        if let Some(root) = &work_root {
            let (root_check, readable_dir) = check_work_root(root);
            checks.push(root_check);
            scan_locks = readable_dir;
        }
        checks.push(check_git(ctx, git_probe));
        if let Some(root) = &work_root
            && scan_locks
        {
            checks.push(check_locks(root, lock_probe));
        }
        checks
    }

    fn run_health_with(
        &self,
        ctx: &Ctx,
        args: &[&str],
        git_probe: impl FnOnce(Option<&OsStr>) -> std::result::Result<String, String>,
        lock_probe: &dyn Fn(&Path) -> GitLockState,
    ) -> anyhow::Result<Done> {
        if let Some(arg) = args.first() {
            return Err(Usage(format!("unexpected argument {arg:?}; {HEALTH_USAGE}")).into());
        }
        if ctx.request.is_some() {
            return Err(Usage(format!("health takes no --request; {HEALTH_USAGE}")).into());
        }
        let checks = self.checks_with(ctx, git_probe, lock_probe);
        let value = way::health(self.unit(), self.version(), &checks);
        let lines: Vec<String> = checks.iter().map(Check::line).collect();
        let joined = lines.join("\n");
        let text = format!("{} {}\n{joined}", self.unit(), self.version());
        if way::any_fail(&checks) {
            return Err(WithValue::new(anyhow::anyhow!("a check failed"), value)
                .text(text)
                .into());
        }
        Ok(Done::new(value, text))
    }

    fn run_with_clock(
        &self,
        ctx: &Ctx,
        clock: impl FnOnce() -> chrono::DateTime<chrono::Utc>,
    ) -> anyhow::Result<Done> {
        let words: Vec<_> = ctx.args.iter().map(String::as_str).collect();
        let usage = || {
            Usage(
                "usage: tree make|copy|free|remove|reopen|set-branch [arguments] --json, \
                 tree list [--local] [--stale] [--repo REPO] [--seat SEAT] \
                 [--kind task|review|test|debug|gate|main] [--limit N] [--no-size] [--json], \
                 tree health [--json], \
                 tree verify-head --request FILE --json, \
                 or tree override release KEY --at ID --reason TEXT --json"
                    .into(),
            )
        };
        let ["tree", cmd, args @ ..] = words.as_slice() else {
            return Err(usage().into());
        };
        if *cmd == "health" {
            return self.run_health_with(ctx, args, probe_default_git, &probe_git_lock);
        }
        if *cmd == "verify-head" && args.is_empty() {
            return verify_head(ctx);
        }
        let legacy_remove = |args: &[&str]| {
            matches!(
                args,
                [a, b, c] | [a, b, c, "--review"]
                    if ![a, b, c].iter().any(|w| w.starts_with("--"))
            )
        };
        let list_ask = match *cmd {
            "list" => Some(ListAsk::read(args)?),
            "free" | "make" | "copy" if args.is_empty() => None,
            "remove" if crate::retire::RemoveAsk::read(args).is_some() || legacy_remove(args) => {
                None
            }
            "set-branch"
                if (args.len() == 2 && !args[0].starts_with("--") && ctx.request.is_none())
                    || (args.is_empty() && ctx.request.is_some()) =>
            {
                None
            }
            "reopen" if crate::reopen::ReopenAsk::read(args).is_some() && ctx.request.is_none() => {
                None
            }
            "override" if Ask::read(args).is_some() => None,
            _ => return Err(usage().into()),
        };
        let config: Settings = settings::load_from(&ctx.host_file()?, "tree")?;
        let trees = config.trees()?;
        let request = ctx.request.as_ref().unwrap_or(&Value::Null);
        let result = match (*cmd, args) {
            ("list", _) => {
                let ask = list_ask.expect("list arguments parsed");
                let after = settings::parse_duration(config.stale_after.as_deref().unwrap_or("3d"))
                    .ok_or_else(|| anyhow::anyhow!("invalid stale_after"))?;
                let stale = ask.stale.then_some(after);
                let filter = ask.filter;
                trees.rows_with_clock(clock, stale, filter, ask.limit, ask.no_size, tree_sizes)
            }
            ("make" | "copy", _) => trees.take(request, *cmd == "copy"),
            ("free", _) => trees.free(request),
            ("set-branch", [key, branch]) => trees.change_branch(key, branch, None),
            ("set-branch", []) => trees.change_branch_request(request),
            ("reopen", args) => {
                let ask = crate::reopen::ReopenAsk::read(args).ok_or_else(usage)?;
                trees.reopen_asked(&ask)
            }
            ("override", args) => trees.release(&Ask::read(args).ok_or_else(usage)?),
            ("remove", args) => {
                if let Some(ask) = crate::retire::RemoveAsk::read(args) {
                    trees.remove_asked(&ask)
                } else if let [seat, repo, issue, ..] = args {
                    trees.legacy_remove(seat, repo, issue, args.len() == 4)
                } else {
                    return Err(usage().into());
                }
            }
            _ => return Err(usage().into()),
        };
        match result {
            Ok(value) => {
                let text = if *cmd == "list" {
                    render_list_table(&value)
                } else {
                    value.to_string()
                };
                Ok(Done::new(value, text))
            }
            Err(e) => {
                let (e, way) = match e {
                    TreeError::Stalled(e, way) => (*e, Some(way)),
                    e => (e, None),
                };
                let code = match &e {
                    TreeError::Refused(c, _) => *c,
                    TreeError::InUse(..) => "in-use",
                    TreeError::Gone(..) => "gone",
                    TreeError::BranchBlocked(_) | TreeError::RefreshBlocked { .. } => "not-clean",
                    TreeError::Invalid(_) => "bad-request",
                    _ => "tree",
                };
                let mut message = single_line(&e.to_string(), 1024);
                if let Some(way) = way {
                    message = format!("{message}. {way}");
                }
                let mut value = match e {
                    TreeError::Gone(_, receipt) => *receipt,
                    TreeError::InUse(_, holder) if matches!(*cmd, "free" | "set-branch") => {
                        json!({"holder": *holder})
                    }
                    _ => json!({}),
                };
                value["code"] = code.into();
                value["error"] = message.as_str().into();
                Err(WithValue::new(anyhow::anyhow!("{message}"), value).into())
            }
        }
    }
}

const CELL_MAX_BYTES: usize = 384;
const PATH_MAX_BYTES: usize = 512;

fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = KIB * 1024.0;
    const GIB: f64 = MIB * 1024.0;
    const TIB: f64 = GIB * 1024.0;
    let f = bytes as f64;
    if f >= TIB {
        format!("{:.1}TiB", f / TIB)
    } else if f >= GIB {
        format!("{:.1}GiB", f / GIB)
    } else if f >= MIB {
        format!("{:.1}MiB", f / MIB)
    } else if f >= KIB {
        format!("{:.1}KiB", f / KIB)
    } else {
        format!("{bytes}B")
    }
}

fn clean_cell(s: &str, max_bytes: usize) -> String {
    let cleaned = single_line(s, max_bytes);
    if cleaned.is_empty() {
        "-".to_owned()
    } else {
        cleaned
    }
}

fn clean_path(s: &str) -> String {
    let cleaned = hgl_ai_kit::redact::cut(
        hgl_ai_kit::redact::escape(&hgl_ai_kit::redact::credentials(s)),
        PATH_MAX_BYTES,
    );
    if cleaned.is_empty() {
        "-".to_owned()
    } else {
        cleaned
    }
}

fn clean_detail(s: &str) -> String {
    hgl_ai_kit::redact::cut(
        hgl_ai_kit::redact::escape(&hgl_ai_kit::redact::credentials(s)),
        HEALTH_DETAIL_MAX_BYTES,
    )
}

fn check_settings(ctx: &Ctx) -> (Check, Option<PathBuf>) {
    let path = match ctx.host_file() {
        Ok(path) => path,
        Err(e) => {
            return (
                Check::fail(
                    "settings",
                    clean_detail(&format!("{e:#}")),
                    "set HGL_AI_HOST_FILE, XDG_CONFIG_HOME or HOME, or pass --host-file",
                ),
                None,
            );
        }
    };
    let shown_host = clean_path(&path.display().to_string());
    let config: Settings = match settings::load_from(&path, "tree") {
        Ok(cfg) => cfg,
        Err(e) => {
            return (
                Check::fail(
                    "settings",
                    clean_detail(&e.to_string()),
                    "configure [tree] in the host file",
                ),
                None,
            );
        }
    };
    if !valid_name(&config.host, false) {
        return (
            Check::fail(
                "settings",
                format!("[tree] of {shown_host}: invalid `host`"),
                "set [tree] host to a lowercase host name (1-32 chars, letters/digits/hyphens)",
            ),
            None,
        );
    }
    let work_root = match settings::expand(&config.work_root) {
        Ok(root) if root.is_absolute() => root,
        Ok(_) => {
            return (
                Check::fail(
                    "settings",
                    format!("[tree] of {shown_host}: `work_root` must be an absolute path"),
                    "set [tree] work_root to an absolute path in the host file",
                ),
                None,
            );
        }
        Err(e) => {
            return (
                Check::fail(
                    "settings",
                    clean_detail(&format!("[tree] of {shown_host}: `work_root`: {e}")),
                    "set HOME or use an absolute [tree] work_root path",
                ),
                None,
            );
        }
    };
    if !config.remote.clone_url.contains("{repo}")
        || config.remote.clone_url.chars().any(char::is_control)
    {
        return (
            Check::fail(
                "settings",
                format!("[tree] of {shown_host}: invalid `clone_url` (must include {{repo}})"),
                "set [tree] clone_url with a {repo} placeholder in the host file",
            ),
            None,
        );
    }
    // Reserve space for the longest supported issue number (19 digits, place::number)
    // and slug (slug::SLUG_MAX) under check_branch's 255-byte limit.
    const MAX_ISSUE_NUMBER: u64 = 9_999_999_999_999_999_999;
    if !config.remote.branch_prefix.is_empty() {
        let max_slug = "a".repeat(slug::SLUG_MAX);
        let sample = slug::branch_name(&config.remote.branch_prefix, MAX_ISSUE_NUMBER, &max_slug);
        if check_branch(&sample).is_err() {
            return (
                Check::fail(
                    "settings",
                    format!("[tree] of {shown_host}: invalid `branch_prefix`"),
                    "set [tree] branch_prefix to a valid Git branch prefix",
                ),
                None,
            );
        }
    }
    let stale_raw = config.stale_after.as_deref().unwrap_or("3d");
    if settings::parse_duration(stale_raw).is_none() {
        return (
            Check::fail(
                "settings",
                format!("[tree] of {shown_host}: invalid `stale_after` duration"),
                "set [tree] stale_after to a duration such as 3d, 12h or 30m",
            ),
            None,
        );
    }
    let mut detail = format!(
        "host={}, work_root={}, stale_after={}",
        config.host,
        clean_path(&work_root.display().to_string()),
        clean_detail(stale_raw.trim())
    );
    if !config.remote.branch_prefix.is_empty() {
        detail.push_str(&format!(
            ", branch_prefix={}",
            clean_detail(&config.remote.branch_prefix)
        ));
    }
    detail.push_str(&format!(" ({shown_host})"));
    (Check::ok("settings", detail), Some(work_root))
}

fn check_work_root(work_root: &Path) -> (Check, bool) {
    // Strip trailing slashes and redundant `.` components so symlink_metadata inspects
    // the final component itself instead of following a directory symlink.
    let target_path: PathBuf = work_root.components().collect();
    let shown = clean_path(&work_root.display().to_string());
    let lmeta = match std::fs::symlink_metadata(&target_path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (
                Check::fail(
                    "work-root",
                    format!("{shown} does not exist"),
                    "create work_root or update [tree] work_root in the host file",
                ),
                false,
            );
        }
        Err(e) => {
            return (
                Check::fail(
                    "work-root",
                    clean_detail(&format!("cannot inspect {shown}: {e}")),
                    "check parent directory permissions for work_root",
                ),
                false,
            );
        }
    };

    let target_shown = if lmeta.file_type().is_symlink() {
        match std::fs::metadata(&target_path) {
            Ok(meta) if meta.is_dir() => {
                let target = target_path
                    .canonicalize()
                    .or_else(|_| std::fs::read_link(&target_path))
                    .map(|p| clean_path(&p.display().to_string()))
                    .unwrap_or_else(|_| "unknown".to_owned());
                Some(target)
            }
            Ok(_) => {
                return (
                    Check::fail(
                        "work-root",
                        format!("{shown} is a symlink to a non-directory"),
                        "point [tree] work_root at a real directory",
                    ),
                    false,
                );
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return (
                    Check::fail(
                        "work-root",
                        format!("{shown} is a dangling symlink"),
                        "point [tree] work_root at an existing directory",
                    ),
                    false,
                );
            }
            Err(e) => {
                return (
                    Check::fail(
                        "work-root",
                        clean_detail(&format!("cannot resolve symlink {shown}: {e}")),
                        "point [tree] work_root at a real directory",
                    ),
                    false,
                );
            }
        }
    } else if !lmeta.is_dir() {
        return (
            Check::fail(
                "work-root",
                format!("{shown} is not a directory"),
                "set [tree] work_root to a directory",
            ),
            false,
        );
    } else {
        None
    };

    if let Err(e) = rustix::fs::access(
        &target_path,
        rustix::fs::Access::READ_OK | rustix::fs::Access::EXEC_OK,
    ) {
        return (
            Check::fail(
                "work-root",
                clean_detail(&format!("{shown} is not readable/traversable: {e}")),
                "grant read, write, and execute permissions on work_root",
            ),
            false,
        );
    }
    if let Err(e) = rustix::fs::access(&target_path, rustix::fs::Access::WRITE_OK) {
        let label = match target_shown {
            Some(target) => format!("{shown} (symlink to {target}) is not writable: {e}"),
            None => format!("{shown} is not writable: {e}"),
        };
        let detail = clean_detail(&label);
        let fix = "grant write permission on work_root";
        return (Check::fail("work-root", detail, fix), true);
    }

    match target_shown {
        Some(target) => (
            Check::warn(
                "work-root",
                format!("{shown} is a symlink to {target}"),
                "set [tree] work_root directly to the canonical directory",
            ),
            true,
        ),
        None => (
            Check::ok("work-root", format!("{shown} (writable directory)")),
            true,
        ),
    }
}

fn probe_default_git(path: Option<&OsStr>) -> std::result::Result<String, String> {
    probe_git(&Git::default(), path)
}

fn probe_git(git: &Git, env_path: Option<&OsStr>) -> std::result::Result<String, String> {
    let vars: Vec<(&str, &OsStr)> = env_path.map(|p| ("PATH", p)).into_iter().collect();
    match git.output_env(Path::new("/"), ["--version"], &vars) {
        Ok(out) if out.ok => {
            let line = out.stdout.lines().next().unwrap_or("").trim();
            if line.is_empty() {
                Ok("git available".to_owned())
            } else {
                Ok(clean_detail(line))
            }
        }
        Ok(out) => {
            let stderr = clean_detail(out.stderr.trim());
            let code = out
                .code
                .map_or_else(|| "signal".to_owned(), |c| format!("exit {c}"));
            if stderr.is_empty() {
                Err(format!("git --version failed ({code})"))
            } else {
                Err(format!("git --version failed ({code}): {stderr}"))
            }
        }
        Err(TreeError::Io { source, .. }) => Err(format!("cannot run git: {source}")),
        Err(other) => Err(format!("cannot run git: {other}")),
    }
}

fn check_git(
    ctx: &Ctx,
    git_probe: impl FnOnce(Option<&OsStr>) -> std::result::Result<String, String>,
) -> Check {
    let env_path = ctx.env.get(OsStr::new("PATH")).map(OsString::as_os_str);
    let fix = "install git and ensure it is on PATH";
    match git_probe(env_path) {
        Ok(version) => Check::ok("git", clean_detail(&version)),
        Err(why) => Check::fail("git", clean_detail(&why), fix),
    }
}

/// Status of a Git `.lock` file inspected read-only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GitLockState {
    /// A live process currently holds the lock file open.
    Held,
    /// No live process was found holding the lock file open.
    Stale,
    /// Open-file ownership could not be determined reliably.
    Unknown,
}

#[cfg(any(target_os = "linux", test))]
fn is_vanished(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::NotFound || err.raw_os_error() == Some(libc::ESRCH)
}

#[cfg(any(target_os = "linux", test))]
fn proc_mount_unrestricted(mountinfo: &str) -> bool {
    let mut found = None;
    for line in mountinfo.lines() {
        let Some((left, right)) = line.split_once(" - ") else {
            continue;
        };
        let left_fields: Vec<&str> = left.split_whitespace().collect();
        let right_fields: Vec<&str> = right.split_whitespace().collect();
        if left_fields.len() < 6 || right_fields.len() < 3 {
            continue;
        }
        if left_fields[4] == "/proc" && right_fields[0] == "proc" {
            found = Some((left_fields[5], right_fields[2]));
        }
    }
    let Some((mount_opts, super_opts)) = found else {
        return false;
    };
    for opt in mount_opts.split(',').chain(super_opts.split(',')) {
        if let Some(val) = opt.strip_prefix("hidepid=")
            && !matches!(val, "0" | "off")
        {
            return false;
        }
    }
    true
}

#[cfg(any(target_os = "linux", test))]
type ProcFdRead = std::io::Result<(Vec<PathBuf>, bool)>;

#[cfg(any(target_os = "linux", test))]
fn proc_workers_may_hold_fds(process: &Path) -> bool {
    // An exited group leader can expose an empty fd directory while its workers
    // still have files open. The thread count remains available in status.
    // The process name can contain bytes that are invalid UTF-8.
    match std::fs::read(process.join("status")) {
        Ok(status) => {
            status
                .split(|byte| *byte == b'\n')
                .find_map(|line| line.strip_prefix(b"Threads:"))
                .and_then(|count| std::str::from_utf8(count.trim_ascii()).ok())
                .and_then(|count| count.parse::<u32>().ok())
                != Some(1)
        }
        Err(error) if is_vanished(&error) => {
            !std::fs::metadata(process).is_err_and(|error| is_vanished(&error))
        }
        Err(_) => true,
    }
}

#[cfg(any(target_os = "linux", test))]
fn scan_proc_lock(
    proc_root: &Path,
    target_id: (u64, u64),
    own_pid: u32,
    full_visibility: bool,
    read_fds: impl Fn(&Path) -> ProcFdRead,
    stat_fd: impl Fn(&Path) -> std::io::Result<(u64, u64)>,
) -> GitLockState {
    let Ok(procs) = std::fs::read_dir(proc_root) else {
        return GitLockState::Unknown;
    };
    let mut incomplete = !full_visibility;
    let mut saw_own = false;
    for entry in procs {
        let Ok(entry) = entry else {
            incomplete = true;
            continue;
        };
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.parse::<u32>().ok()) else {
            continue;
        };
        if pid == own_pid {
            saw_own = true;
        }
        let process = entry.path();
        let (fds, partial_err) = match read_fds(&process.join("fd")) {
            Ok(res) => res,
            Err(e) if is_vanished(&e) => {
                incomplete |= proc_workers_may_hold_fds(&process);
                continue;
            }
            Err(_) => {
                incomplete = true;
                continue;
            }
        };
        if partial_err {
            incomplete = true;
        }
        let mut fd_view_lost = fds.is_empty();
        for fd in fds {
            match stat_fd(&fd) {
                Ok(id) if id == target_id => return GitLockState::Held,
                Ok(_) => {}
                Err(e) if is_vanished(&e) => fd_view_lost = true,
                Err(_) => incomplete = true,
            }
        }
        if fd_view_lost {
            incomplete |= proc_workers_may_hold_fds(&process);
        }
    }
    if incomplete || !saw_own {
        GitLockState::Unknown
    } else {
        GitLockState::Stale
    }
}

#[cfg(target_os = "linux")]
pub(super) fn probe_linux_git_lock(meta: &std::fs::Metadata) -> GitLockState {
    use std::os::unix::fs::MetadataExt as _;
    const HOST_PIDS: &str = "pid:[4026531836]";
    let ns = std::fs::read_link("/proc/self/ns/pid");
    let in_host_pid_ns = ns.is_ok_and(|n| n.as_os_str() == HOST_PIDS);
    let mount_ok = std::fs::read_to_string("/proc/self/mountinfo")
        .is_ok_and(|text| proc_mount_unrestricted(&text));
    let full_visibility = in_host_pid_ns && mount_ok;
    let own_pid = std::process::id();
    let id = (meta.dev(), meta.ino());
    let read_fds = |dir: &Path| -> ProcFdRead {
        let mut out = Vec::new();
        let mut partial_err = false;
        for entry in std::fs::read_dir(dir)? {
            match entry {
                Ok(e) => out.push(e.path()),
                Err(e) if is_vanished(&e) => {}
                Err(_) => partial_err = true,
            }
        }
        Ok((out, partial_err))
    };
    let stat_fd = |fd: &Path| -> std::io::Result<(u64, u64)> {
        let m = std::fs::metadata(fd)?;
        Ok((m.dev(), m.ino()))
    };
    let proc = Path::new("/proc");
    scan_proc_lock(proc, id, own_pid, full_visibility, read_fds, stat_fd)
}

/// Inspect whether some running process has `path` open, without modifying it.
fn probe_git_lock(path: &Path) -> GitLockState {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return GitLockState::Unknown;
    };
    if !meta.is_file() {
        return GitLockState::Unknown;
    }
    #[cfg(target_os = "linux")]
    {
        probe_linux_git_lock(&meta)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = meta;
        let run = |program: &str| {
            std::process::Command::new(program)
                .arg("-t")
                .arg("--")
                .arg(path)
                .stdin(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .output()
        };
        let output = {
            #[cfg(target_os = "macos")]
            {
                run("/usr/sbin/lsof").or_else(|_| run("lsof"))
            }
            #[cfg(not(target_os = "macos"))]
            {
                run("lsof")
            }
        };
        match output {
            Ok(out) => {
                if !String::from_utf8_lossy(&out.stdout).trim().is_empty() {
                    GitLockState::Held
                } else if out.status.success()
                    || (out.status.code() == Some(1) && out.stderr.is_empty())
                {
                    GitLockState::Stale
                } else {
                    GitLockState::Unknown
                }
            }
            Err(_) => GitLockState::Unknown,
        }
    }
}

#[derive(Default)]
struct LockFindings {
    items: Vec<String>,
    truncated: bool,
    held_git_locks: usize,
    needs_verify: bool,
}

impl LockFindings {
    fn push(&mut self, item: String) {
        if self.items.len() < HEALTH_MAX_LOCK_FINDINGS {
            self.items.push(item);
        } else {
            self.truncated = true;
        }
    }

    fn full(&self) -> bool {
        self.truncated
    }

    fn record_git_lock(
        &mut self,
        path: &Path,
        rel: String,
        lock_probe: &dyn Fn(&Path) -> GitLockState,
    ) {
        match lock_probe(path) {
            GitLockState::Held => self.held_git_locks += 1,
            GitLockState::Stale => self.push(format!("{rel} (stale)")),
            GitLockState::Unknown => {
                self.needs_verify = true;
                self.push(format!("{rel} (status unknown)"));
            }
        }
    }

    fn record_unexpected_lock(&mut self, rel: String, ty: std::fs::FileType) {
        self.needs_verify = true;
        let kind = if ty.is_symlink() {
            "unexpected symlink"
        } else if ty.is_dir() {
            "unexpected directory"
        } else {
            "unexpected file type"
        };
        self.push(format!("{rel} ({kind})"));
    }
}

fn is_temp_artifact(name: &str) -> bool {
    name.starts_with(".tmp")
        || name.starts_with(".left-")
        || name.starts_with(".retired-")
        || name.starts_with(".retired.")
        || name.starts_with(".hgl-ai-removing-")
        || name.starts_with(".removal.unread-")
}

fn parse_turn_lock_companion(name: &str) -> Option<(String, bool)> {
    let lower = name.to_ascii_lowercase();
    let (rest, is_lock) = if let Some(rest) = lower.strip_suffix(".lock") {
        (rest, true)
    } else {
        (lower.strip_suffix(".owner")?, false)
    };
    let hash = rest.strip_prefix("turn-")?;
    if hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        Some((hash.to_owned(), is_lock))
    } else {
        None
    }
}

fn is_valid_clone_lock_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".lock") else {
        return false;
    };
    if let Some(reserved) = name.strip_prefix('.') {
        let Some(repo) = reserved.strip_suffix(".lock") else {
            return false;
        };
        return crate::work_locks::is_turn_lock(reserved) && check_task_repo(repo).is_ok();
    }
    !crate::work_locks::is_turn_lock(name) && check_task_repo(stem).is_ok()
}

fn same_regular_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let (Ok(ma), Ok(mb)) = (std::fs::symlink_metadata(a), std::fs::symlink_metadata(b)) else {
        return false;
    };
    ma.is_file() && mb.is_file() && ma.dev() == mb.dev() && ma.ino() == mb.ino()
}

fn scan_git_dir(
    dir: &Path,
    rel_prefix: &str,
    depth: usize,
    in_refs: bool,
    lock_probe: &dyn Fn(&Path) -> GitLockState,
    findings: &mut LockFindings,
) {
    if findings.full() {
        return;
    }
    if depth > HEALTH_MAX_GIT_DEPTH {
        findings.needs_verify = true;
        findings.push(format!("scan depth limit reached: {rel_prefix}"));
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        findings.needs_verify = true;
        findings.push(format!("unreadable: {rel_prefix}"));
        return;
    };
    for entry in rd {
        if findings.full() {
            break;
        }
        let Ok(entry) = entry else {
            findings.needs_verify = true;
            findings.push(format!("unreadable: {rel_prefix}"));
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel = format!("{rel_prefix}/{name_str}");
        let Ok(ty) = entry.file_type() else {
            findings.needs_verify = true;
            findings.push(format!("unreadable: {rel}"));
            continue;
        };
        if is_temp_artifact(&name_str) {
            findings.push(rel);
            continue;
        }
        if name_str.ends_with(".lock") {
            if ty.is_file() {
                findings.record_git_lock(&entry.path(), rel, lock_probe);
            } else {
                findings.record_unexpected_lock(rel, ty);
            }
            continue;
        }
        if !ty.is_dir() {
            continue;
        }
        let path = entry.path();
        let next = depth + 1;
        if in_refs {
            scan_git_dir(&path, &rel, next, true, lock_probe, findings);
        } else {
            match name_str.as_ref() {
                "refs" => scan_git_dir(&path, &rel, next, true, lock_probe, findings),
                "worktrees" => scan_worktrees_dir(&path, &rel, next, lock_probe, findings),
                "modules" => scan_modules_dir(&path, &rel, next, lock_probe, findings),
                _ => {}
            }
        }
    }
}

fn scan_worktrees_dir(
    dir: &Path,
    rel_prefix: &str,
    depth: usize,
    lock_probe: &dyn Fn(&Path) -> GitLockState,
    findings: &mut LockFindings,
) {
    if findings.full() {
        return;
    }
    if depth > HEALTH_MAX_GIT_DEPTH {
        findings.needs_verify = true;
        findings.push(format!("scan depth limit reached: {rel_prefix}"));
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        findings.needs_verify = true;
        findings.push(format!("unreadable: {rel_prefix}"));
        return;
    };
    for entry in rd {
        if findings.full() {
            break;
        }
        let Ok(entry) = entry else {
            findings.needs_verify = true;
            findings.push(format!("unreadable: {rel_prefix}"));
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel = format!("{rel_prefix}/{name_str}");
        let Ok(ty) = entry.file_type() else {
            findings.needs_verify = true;
            findings.push(format!("unreadable: {rel}"));
            continue;
        };
        if is_temp_artifact(&name_str) {
            findings.push(rel);
        } else if !ty.is_dir() && name_str.ends_with(".lock") {
            if ty.is_file() {
                findings.record_git_lock(&entry.path(), rel, lock_probe);
            } else {
                findings.record_unexpected_lock(rel, ty);
            }
        } else if ty.is_dir() {
            let path = entry.path();
            scan_git_dir(&path, &rel, depth + 1, false, lock_probe, findings);
        }
    }
}

fn scan_modules_dir(
    dir: &Path,
    rel_prefix: &str,
    depth: usize,
    lock_probe: &dyn Fn(&Path) -> GitLockState,
    findings: &mut LockFindings,
) {
    if findings.full() {
        return;
    }
    if depth > HEALTH_MAX_GIT_DEPTH {
        findings.needs_verify = true;
        findings.push(format!("scan depth limit reached: {rel_prefix}"));
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        findings.needs_verify = true;
        findings.push(format!("unreadable: {rel_prefix}"));
        return;
    };
    for entry in rd {
        if findings.full() {
            break;
        }
        let Ok(entry) = entry else {
            findings.needs_verify = true;
            findings.push(format!("unreadable: {rel_prefix}"));
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel = format!("{rel_prefix}/{name_str}");
        let Ok(ty) = entry.file_type() else {
            findings.needs_verify = true;
            findings.push(format!("unreadable: {rel}"));
            continue;
        };
        if is_temp_artifact(&name_str) {
            findings.push(rel);
            continue;
        }
        if !ty.is_dir() && name_str.ends_with(".lock") {
            if ty.is_file() {
                findings.record_git_lock(&entry.path(), rel, lock_probe);
            } else {
                findings.record_unexpected_lock(rel, ty);
            }
            continue;
        }
        if !ty.is_dir() {
            continue;
        }
        let path = entry.path();
        let head = path.join("HEAD");
        if head.symlink_metadata().is_ok_and(|m| m.is_file()) {
            scan_git_dir(&path, &rel, depth + 1, false, lock_probe, findings);
        } else if !matches!(
            name_str.as_ref(),
            "objects" | "logs" | "hooks" | "info" | "branches"
        ) {
            scan_modules_dir(&path, &rel, depth + 1, lock_probe, findings);
        }
    }
}

fn scan_locks_dir(dir: &Path, findings: &mut LockFindings) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        findings.needs_verify = true;
        findings.push("unreadable: clones/.locks".to_owned());
        return;
    };
    for entry in rd {
        if findings.full() {
            break;
        }
        let Ok(entry) = entry else {
            findings.needs_verify = true;
            findings.push("unreadable: clones/.locks".to_owned());
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel = format!("clones/.locks/{name_str}");
        let Ok(ty) = entry.file_type() else {
            findings.needs_verify = true;
            findings.push(format!("unreadable: {rel}"));
            continue;
        };
        if !ty.is_file() || is_temp_artifact(&name_str) {
            findings.push(rel);
            continue;
        }
        if let Some((hash, is_lock)) = parse_turn_lock_companion(&name_str) {
            let (self_ext, peer_ext) = if is_lock {
                ("lock", "owner")
            } else {
                ("owner", "lock")
            };
            let canonical_self = format!("turn-{hash}.{self_ext}");
            let canonical_peer = format!("turn-{hash}.{peer_ext}");
            let self_path = dir.join(&canonical_self);
            let peer_path = dir.join(&canonical_peer);
            let path = entry.path();
            let same = name_str == canonical_self || same_regular_file(&path, &self_path);
            if !same {
                findings.push(rel);
            } else if !peer_path.symlink_metadata().is_ok_and(|m| m.is_file()) {
                findings.push(format!("{rel} (missing .{peer_ext} companion)"));
            }
        } else if !is_valid_clone_lock_name(&name_str) {
            findings.push(rel);
        }
    }
}

fn scan_tree_tmp_dir(dir: &Path, rel_prefix: &str, findings: &mut LockFindings) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        findings.push(format!("unreadable: {rel_prefix}"));
        return;
    };
    for entry in rd {
        if findings.full() {
            break;
        }
        let Ok(entry) = entry else {
            findings.push(format!("unreadable: {rel_prefix}"));
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel = format!("{rel_prefix}/{name_str}");
        let Ok(ty) = entry.file_type() else {
            findings.push(format!("unreadable: {rel}"));
            continue;
        };
        if is_temp_artifact(&name_str) || (!ty.is_dir() && name_str.ends_with(".lock")) {
            findings.push(rel);
        }
    }
}

fn scan_tree_dir(
    dir: &Path,
    rel_prefix: &str,
    lock_probe: &dyn Fn(&Path) -> GitLockState,
    findings: &mut LockFindings,
) {
    if findings.full() {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        findings.push(format!("unreadable: {rel_prefix}"));
        return;
    };
    for entry in rd {
        if findings.full() {
            break;
        }
        let Ok(entry) = entry else {
            findings.push(format!("unreadable: {rel_prefix}"));
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel = format!("{rel_prefix}/{name_str}");
        let Ok(ty) = entry.file_type() else {
            findings.push(format!("unreadable: {rel}"));
            continue;
        };
        if is_temp_artifact(&name_str) || (!ty.is_dir() && name_str.ends_with(".lock")) {
            findings.push(rel);
        } else if name_str == "tmp" {
            if ty.is_dir() {
                scan_tree_tmp_dir(&entry.path(), &rel, findings);
            } else {
                findings.push(format!("{rel} (not a real directory)"));
            }
        } else if name_str == "src" {
            if ty.is_dir() {
                let dot_git = entry.path().join(".git");
                if dot_git.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                    let git_rel = format!("{rel}/.git");
                    scan_git_dir(&dot_git, &git_rel, 0, false, lock_probe, findings);
                }
            } else if ty.is_symlink() {
                findings.push(format!("{rel} (symlink)"));
            }
        }
    }
}

fn scan_place_dir(
    dir: &Path,
    rel_prefix: &str,
    lock_probe: &dyn Fn(&Path) -> GitLockState,
    findings: &mut LockFindings,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        findings.push(format!("unreadable: {rel_prefix}"));
        return;
    };
    for entry in rd {
        if findings.full() {
            break;
        }
        let Ok(entry) = entry else {
            findings.push(format!("unreadable: {rel_prefix}"));
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel = format!("{rel_prefix}/{name_str}");
        let Ok(ty) = entry.file_type() else {
            findings.push(format!("unreadable: {rel}"));
            continue;
        };
        if is_temp_artifact(&name_str) {
            findings.push(rel);
        } else if !name_str.starts_with('.') && name_str != "released" && ty.is_dir() {
            scan_tree_dir(&entry.path(), &rel, lock_probe, findings);
        } else if !ty.is_dir() && name_str.ends_with(".lock") {
            findings.push(rel);
        }
    }
}

fn scan_tasks_dir(
    dir: &Path,
    lock_probe: &dyn Fn(&Path) -> GitLockState,
    findings: &mut LockFindings,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        findings.push("unreadable: .tasks".to_owned());
        return;
    };
    for entry in rd {
        if findings.full() {
            break;
        }
        let Ok(entry) = entry else {
            findings.push("unreadable: .tasks".to_owned());
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel = format!(".tasks/{name_str}");
        let Ok(ty) = entry.file_type() else {
            findings.push(format!("unreadable: {rel}"));
            continue;
        };
        if is_temp_artifact(&name_str) {
            findings.push(rel);
        } else if !name_str.starts_with('.') && ty.is_dir() {
            scan_place_dir(&entry.path(), &rel, lock_probe, findings);
        } else if !ty.is_dir() && name_str.ends_with(".lock") {
            findings.push(rel);
        }
    }
}

fn scan_main_dir(
    dir: &Path,
    lock_probe: &dyn Fn(&Path) -> GitLockState,
    findings: &mut LockFindings,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        findings.push("unreadable: .main".to_owned());
        return;
    };
    for entry in rd {
        if findings.full() {
            break;
        }
        let Ok(entry) = entry else {
            findings.push("unreadable: .main".to_owned());
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel = format!(".main/{name_str}");
        let Ok(ty) = entry.file_type() else {
            findings.push(format!("unreadable: {rel}"));
            continue;
        };
        if is_temp_artifact(&name_str) || name_str.starts_with(".removed-") {
            findings.push(rel);
        } else if !name_str.starts_with('.') && ty.is_dir() {
            scan_tree_dir(&entry.path(), &rel, lock_probe, findings);
        } else if !ty.is_dir() && name_str.ends_with(".lock") {
            findings.push(rel);
        }
    }
}

fn scan_clones_dir(
    dir: &Path,
    lock_probe: &dyn Fn(&Path) -> GitLockState,
    findings: &mut LockFindings,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        findings.push("unreadable: clones".to_owned());
        return;
    };
    for entry in rd {
        if findings.full() {
            break;
        }
        let Ok(entry) = entry else {
            findings.push("unreadable: clones".to_owned());
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel = format!("clones/{name_str}");
        let Ok(ty) = entry.file_type() else {
            findings.push(format!("unreadable: {rel}"));
            continue;
        };
        if name_str == ".locks" {
            if ty.is_dir() {
                scan_locks_dir(&entry.path(), findings);
            } else {
                findings.push("clones/.locks (not a real directory)".to_owned());
            }
        } else if is_temp_artifact(&name_str) {
            findings.push(rel);
        } else if !name_str.starts_with('.') && ty.is_dir() {
            scan_git_dir(&entry.path(), &rel, 0, false, lock_probe, findings);
        } else if !ty.is_dir() && name_str.ends_with(".lock") {
            findings.push(rel);
        }
    }
}

fn scan_salvage_dir(dir: &Path, findings: &mut LockFindings) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        findings.push("unreadable: salvage".to_owned());
        return;
    };
    for entry in rd {
        if findings.full() {
            break;
        }
        let Ok(entry) = entry else {
            findings.push("unreadable: salvage".to_owned());
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel = format!("salvage/{name_str}");
        let Ok(ty) = entry.file_type() else {
            findings.push(format!("unreadable: {rel}"));
            continue;
        };
        if is_temp_artifact(&name_str) || (!ty.is_dir() && name_str.ends_with(".lock")) {
            findings.push(rel);
        }
    }
}

fn scan_legacy_seat_dir(
    dir: &Path,
    seat: &str,
    lock_probe: &dyn Fn(&Path) -> GitLockState,
    findings: &mut LockFindings,
) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        findings.push(format!("unreadable: {seat}"));
        return;
    };
    for entry in rd {
        if findings.full() {
            break;
        }
        let Ok(entry) = entry else {
            findings.push(format!("unreadable: {seat}"));
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let rel = format!("{seat}/{name_str}");
        let Ok(ty) = entry.file_type() else {
            findings.push(format!("unreadable: {rel}"));
            continue;
        };
        if is_temp_artifact(&name_str) {
            findings.push(rel);
        } else if !name_str.starts_with('.') && name_str != layout::INBOX && ty.is_dir() {
            scan_tree_dir(&entry.path(), &rel, lock_probe, findings);
        } else if !ty.is_dir() && name_str.ends_with(".lock") {
            findings.push(rel);
        }
    }
}

fn check_locks(work_root: &Path, lock_probe: &dyn Fn(&Path) -> GitLockState) -> Check {
    let mut findings = LockFindings::default();
    let Ok(rd) = std::fs::read_dir(work_root) else {
        let shown = clean_path(&work_root.display().to_string());
        let fix = "check permissions on work_root";
        return Check::warn("locks", format!("cannot scan {shown}"), fix);
    };
    for entry in rd {
        if findings.full() {
            break;
        }
        let Ok(entry) = entry else {
            findings.push("unreadable entry in work_root".to_owned());
            continue;
        };
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let Ok(ty) = entry.file_type() else {
            findings.push(format!("unreadable: {name_str}"));
            continue;
        };
        if is_temp_artifact(&name_str) || (!ty.is_dir() && name_str.ends_with(".lock")) {
            findings.push(name_str.into_owned());
            continue;
        }
        match name_str.as_ref() {
            ".tasks" => {
                if ty.is_dir() {
                    scan_tasks_dir(&entry.path(), lock_probe, &mut findings);
                } else {
                    findings.push(".tasks (not a real directory)".to_owned());
                }
            }
            ".main" => {
                if ty.is_dir() {
                    scan_main_dir(&entry.path(), lock_probe, &mut findings);
                } else {
                    findings.push(".main (not a real directory)".to_owned());
                }
            }
            layout::CLONES => {
                if ty.is_dir() {
                    scan_clones_dir(&entry.path(), lock_probe, &mut findings);
                } else {
                    findings.push("clones (not a real directory)".to_owned());
                }
            }
            layout::SALVAGE => {
                if ty.is_dir() {
                    scan_salvage_dir(&entry.path(), &mut findings);
                }
            }
            layout::SNAPSHOTS => {}
            _ if !name_str.starts_with('.') && ty.is_dir() => {
                scan_legacy_seat_dir(&entry.path(), &name_str, lock_probe, &mut findings);
            }
            _ => {}
        }
    }
    let held_note = match findings.held_git_locks {
        0 => None,
        1 => Some("1 active git lock held".to_owned()),
        n => Some(format!("{n} active git locks held")),
    };
    if findings.items.is_empty() {
        let detail = match held_note {
            Some(note) => format!("no stale locks or temporary directories ({note})"),
            None => "no stale locks or temporary directories".to_owned(),
        };
        return Check::ok("locks", detail);
    }
    findings.items.sort();
    let sample: Vec<String> = findings
        .items
        .iter()
        .take(HEALTH_SAMPLE_FINDINGS)
        .map(|item| clean_path(item))
        .collect();
    let extra = findings.items.len().saturating_sub(sample.len());
    let mut detail = if findings.truncated {
        format!(
            "{HEALTH_MAX_LOCK_FINDINGS}+ lock/workspace findings: {}, and more",
            sample.join(", ")
        )
    } else if extra > 0 {
        format!(
            "{} lock/workspace findings: {}, and {extra} more",
            findings.items.len(),
            sample.join(", ")
        )
    } else {
        let noun = if findings.items.len() == 1 {
            "finding"
        } else {
            "findings"
        };
        format!(
            "{} lock/workspace {noun}: {}",
            findings.items.len(),
            sample.join(", ")
        )
    };
    if let Some(note) = held_note {
        detail.push_str(&format!("; {note}"));
    }
    let fix = if findings.needs_verify {
        "verify no Git or tree process holds affected locks before removing \
         stale locks or leftover directories"
    } else {
        "inspect and clean up stale locks or leftover directories once no tree command is running"
    };
    Check::warn("locks", detail, fix)
}

fn row_kind(row: &Value) -> &str {
    match row["kind"].as_str() {
        Some("task") if row["review"].as_bool() == Some(true) => "review",
        Some(kind) if !kind.is_empty() => kind,
        _ => "-",
    }
}

fn row_repo(row: &Value) -> &str {
    row["repo"]
        .as_str()
        .or_else(|| row["task"]["repo"].as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("-")
}

fn row_branch(row: &Value) -> &str {
    row["branch"]
        .as_str()
        .filter(|s| !s.is_empty())
        .unwrap_or("-")
}

fn row_user(row: &Value) -> String {
    let Some(user) = row.get("user").filter(|v| !v.is_null()) else {
        return "-".to_owned();
    };
    match user["kind"].as_str() {
        Some("turn") => {
            let seat = serde_json::from_value::<place::Actor>(user["seat"].clone())
                .ok()
                .map(|actor| actor.written());
            let turn = user["turn"].as_str().filter(|s| !s.is_empty());
            match (seat, turn) {
                (Some(seat), Some(turn)) => format!("turn:{seat}@{turn}"),
                (Some(seat), None) => format!("turn:{seat}"),
                (None, Some(turn)) => format!("turn:{turn}"),
                (None, None) => "turn".to_owned(),
            }
        }
        Some("build") => match user["build"].as_str().filter(|s| !s.is_empty()) {
            Some(id) => format!("build:{id}"),
            None => "build".to_owned(),
        },
        Some("run") => match user["run"].as_str().filter(|s| !s.is_empty()) {
            Some(id) => format!("run:{id}"),
            None => "run".to_owned(),
        },
        Some(other) if !other.is_empty() => other.to_owned(),
        _ => "-".to_owned(),
    }
}

fn render_list_table(value: &Value) -> String {
    let Some(items) = value.as_array() else {
        return value.to_string();
    };
    if items.is_empty() {
        return "no trees".to_owned();
    }
    const HEADERS: [&str; 7] = ["KEY", "KIND", "REPO", "BRANCH", "USER", "SIZE", "PATH"];
    let mut rows: Vec<[String; 7]> = Vec::with_capacity(items.len() + 1);
    rows.push(HEADERS.map(str::to_owned));
    for row in items {
        let key = clean_cell(row["key"].as_str().unwrap_or("-"), CELL_MAX_BYTES);
        let kind = clean_cell(row_kind(row), CELL_MAX_BYTES);
        let repo = clean_cell(row_repo(row), CELL_MAX_BYTES);
        let branch = clean_cell(row_branch(row), CELL_MAX_BYTES);
        let user = clean_cell(&row_user(row), CELL_MAX_BYTES);
        let size = row["size_bytes"]
            .as_u64()
            .map_or_else(|| "-".to_owned(), format_bytes);
        let path = clean_path(row["path"].as_str().unwrap_or("-"));
        rows.push([key, kind, repo, branch, user, size, path]);
    }
    let mut widths = [0usize; 7];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    let mut lines = Vec::with_capacity(rows.len());
    for row in &rows {
        let mut line = String::new();
        for (idx, (cell, width)) in row.iter().zip(widths).enumerate() {
            if idx > 0 {
                line.push_str("  ");
            }
            if idx + 1 == row.len() {
                line.push_str(cell);
            } else {
                let pad = width - cell.chars().count();
                line.push_str(cell);
                for _ in 0..pad {
                    line.push(' ');
                }
            }
        }
        lines.push(line);
    }
    lines.join("\n")
}

impl Trees {
    pub(crate) fn legacy_remove(
        &self,
        seat: &str,
        repo: &str,
        issue: &str,
        review: bool,
    ) -> Result<Value> {
        let seat = Seat::new(seat)?;
        let task = TaskKey {
            repo: repo.into(),
            issue: place::number(issue)?,
        };
        let dir = self.layout.task_dir(&seat, &task, review)?;
        let _held = self.inspect_lock(&dir)?;
        let begun = || -> Result<bool> { Ok(place::real_dir(&dir)? && keep::legacy_saved(&dir)) };
        let again = begun()?;
        let mut out = if let Some(journal) = self.legacy_journal(&dir) {
            self.finish_legacy(&task, &dir, &journal)?
        } else {
            match self.remove(&seat, &task, review) {
                Ok(None) => self.gone_legacy(&seat, &task, review)?,
                Ok(Some(removed)) => json!(removed),
                Err(why) if !place::real_dir(&dir)? => return Err(why),
                // Its record in place says that nothing was removed yet. This command is the
                // operator's, so the tree goes to salvage whole.
                Err(why) if !begun()? => self.keep_legacy(&seat, &task, review, &why)?,
                // Its work is saved, and only the rest does not go.
                Err(why) if again || matches!(why, TreeError::Remove { .. }) => {
                    tracing::warn!("the rest of a removed tree stands aside: {why}");
                    self.leave_legacy(&seat, &task, review)?
                }
                Err(why) => {
                    let way = "Its work is saved. The same command again sets the rest aside";
                    return Err(TreeError::Stalled(Box::new(why), way.into()));
                }
            }
        };
        out["deregistered"] = false.into();
        Ok(out)
    }

    pub(crate) fn free(&self, request: &Value) -> Result<Value> {
        let key = request["key"]
            .as_str()
            .ok_or_else(|| TreeError::Invalid("missing key".into()))?;
        let place = Place::parse(self, key)?;
        let user = User::read(&request["user"])?;
        let _held = self.inspect_lock(&place.root)?;
        // A turn that has neither tree learns who is there, as `make` tells it. The name of a
        // reader's tree has only the role, so a reader of another task can have it: a turn of
        // the asking seat in the task's tree goes before that one (hgl-ai#8485).
        let own = place.reader(&user);
        let claimed = own.as_ref().and_then(|own| place.claim_for(own, &user));
        let place = claimed.unwrap_or(&place);
        let freed = place.check_user(Some(&user))?;
        if freed {
            place.remember_head(self);
            let name = place.dir.join("user.json");
            std::fs::remove_file(&name).map_err(|e| TreeError::io(&name, e))?;
        }
        Ok(json!({"key":key,"freed":freed}))
    }

    pub(crate) fn change_branch_request(&self, request: &Value) -> Result<Value> {
        let obj = request
            .as_object()
            .ok_or_else(|| TreeError::Invalid("invalid set-branch request".into()))?;
        let key = obj
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(|| TreeError::Invalid("missing key".into()))?;
        let branch = obj
            .get("branch")
            .and_then(Value::as_str)
            .ok_or_else(|| TreeError::Invalid("missing branch".into()))?;
        let user = match obj.get("user") {
            Some(v) => Some(User::read(v)?),
            None => None,
        };
        self.change_branch(key, branch, user.as_ref())
    }

    pub(crate) fn change_branch(
        &self,
        key: &str,
        branch: &str,
        user: Option<&User>,
    ) -> Result<Value> {
        crate::check_branch(branch)
            .map_err(|_| TreeError::Invalid("invalid branch name".into()))?;
        let (dir, lock, place) = if key.contains('=') {
            let p = Place::parse(self, key)?;
            if p.suffix.is_some() || p.task.is_none() {
                return Err(TreeError::Invalid("expected a task tree".into()));
            }
            (p.dir.clone(), self.inspect_lock(&p.root)?, Some(p))
        } else {
            let row = self
                .list()?
                .into_iter()
                .find(|r| r.record.key() == key)
                .ok_or_else(|| TreeError::Invalid("no such local tree".into()))?;
            let held = self.inspect_lock(&row.dir)?;
            (row.dir, held, None)
        };
        let changed = self.change_branch_at(&dir, key, branch, place.as_ref(), user);
        drop(lock);
        match &place {
            Some(p) => self.past(p, changed),
            None => changed,
        }
    }

    fn change_branch_at(
        &self,
        dir: &Path,
        key: &str,
        branch: &str,
        place: Option<&Place>,
        user: Option<&User>,
    ) -> Result<Value> {
        if let Some(p) = place {
            p.check_user(user)?;
        }
        let mut file = read_task(dir)?;
        if self.record(dir, &file, 0).key() != key {
            return Err(TreeError::Invalid("task.json names another tree".into()));
        }
        self.clean_head(dir, &file.repo)?;
        self.set_branch(dir, &mut file, branch)?;
        Ok(json!({"key":key,"branch":branch}))
    }

    /// Rows and users are read under each place's lock. The trees are measured
    /// after its release, so no command waits for a walk (#3892).
    #[cfg(test)]
    pub(crate) fn rows_measured(
        &self,
        stale: Option<std::time::Duration>,
        measure: impl FnMut(&Path) -> (u64, Option<u64>),
    ) -> Result<Value> {
        let now = chrono::Utc::now;
        let filter = ListFilter::default();
        self.rows_with_clock(now, stale, filter, None, false, measure)
    }

    /// Rows and users are read under each place's lock. Filtered-out rows are
    /// dropped before measurement, `clock` is sampled once after row collection,
    /// and remaining trees are measured after the lock's release (stopping once
    /// `limit` surviving rows are collected in key order), so no command waits
    /// for a walk (#3892). With `no_size` nothing is measured, and no row has
    /// a size.
    pub(crate) fn rows_with_clock(
        &self,
        clock: impl FnOnce() -> chrono::DateTime<chrono::Utc>,
        stale: Option<std::time::Duration>,
        filter: ListFilter<'_>,
        limit: Option<usize>,
        no_size: bool,
        mut measure: impl FnMut(&Path) -> (u64, Option<u64>),
    ) -> Result<Value> {
        let mut found = Vec::new();
        let include_legacy = matches!(filter.kind, None | Some(ListKind::Task | ListKind::Review));
        if include_legacy {
            for t in self.unmeasured()? {
                if filter.repo.is_some_and(|r| t.record.task.repo != r) {
                    continue;
                }
                if filter.seat.is_some_and(|s| t.record.seat.as_str() != s) {
                    continue;
                }
                match filter.kind {
                    Some(ListKind::Task) if t.record.review => continue,
                    Some(ListKind::Review) if !t.record.review => continue,
                    _ => {}
                }
                let mut row = json!(t.record);
                row["key"] = t.record.key().into();
                row["kind"] = "task".into();
                found.push((t.dir, row));
            }
        }
        for p in self.places()? {
            if filter.repo.is_some_and(|r| p.repo != r) {
                continue;
            }
            match (filter.kind, p.task.is_some()) {
                (Some(ListKind::Main), true) => continue,
                (Some(kind), false) if kind != ListKind::Main => continue,
                _ => {}
            }
            let _held = self.inspect_lock(&p.root)?;
            let life = if p.task.is_some() {
                match p.life() {
                    Ok(life) if !life.unknown => Some(life.life),
                    Ok(_) => None,
                    Err(e) => {
                        tracing::warn!(key = %p.key, "the life of a place: {e}");
                        None
                    }
                }
            } else {
                None
            };
            // What a removal by opening compares with, under the same lock.
            let opening = p.opening().unwrap_or_else(|e| {
                tracing::warn!(key = %p.key, "the opening of a place: {e}");
                None
            });
            for tree in self.past(&p, p.trees(self))? {
                let kind_matches_layout = match filter.kind {
                    None => true,
                    Some(ListKind::Main) => tree.task.is_none(),
                    Some(ListKind::Test) => tree.suffix == Some("test"),
                    Some(ListKind::Debug) => tree.suffix == Some("debug"),
                    Some(ListKind::Gate) => tree.suffix == Some("gate"),
                    Some(ListKind::Task | ListKind::Review) => {
                        tree.task.is_some() && tree.suffix.is_none()
                    }
                };
                if !kind_matches_layout {
                    continue;
                }
                let user = match place::user_at(&tree.dir) {
                    Ok(user) => user,
                    // One bad record hides no other tree. The commands on this one name it.
                    Err(e) => {
                        tracing::warn!(key = %tree.key, "the user of a tree: {e}");
                        None
                    }
                };
                let reads = read_rows(&tree)?;
                if let Some(seat) = filter.seat {
                    let has = |user: &User| matches!(user, User::Turn { seat: actor, .. } if actor.matches_seat(seat));
                    let readers = reads.iter().filter_map(|(_, user)| user.as_ref());
                    if !user.iter().chain(readers).any(has) {
                        continue;
                    }
                }
                let (mut row, is_review) = if let Some(task) = &tree.task {
                    // As in v2, keep partial trees visible with the identity
                    // from the layout when no usable record was published.
                    match tree.file(task) {
                        Ok(f) => (json!(self.record(&tree.dir, &f, 0)), f.review),
                        Err(_) => (
                            json!({"host":self.host,"task":task,"path":tree.dir,
                                "created_at":mtime_stamp(&tree.dir)}),
                            false,
                        ),
                    }
                } else {
                    (
                        json!({"host":self.host,"repo":tree.repo,"path":tree.dir,"branch":"main","created_at":mtime_stamp(&tree.dir)}),
                        false,
                    )
                };
                match filter.kind {
                    Some(ListKind::Task) if is_review => continue,
                    Some(ListKind::Review) if !is_review => continue,
                    _ => {}
                }
                row["key"] = tree.key.into();
                row["kind"] = tree
                    .suffix
                    .unwrap_or(if tree.task.is_some() { "task" } else { "main" })
                    .into();
                if let Some(life) = life {
                    row["life"] = life.into();
                }
                if let Some(opening) = &opening {
                    row["opening"] = opening.as_str().into();
                }
                if let Some(user) = user {
                    row["user"] = json!(user);
                }
                if !reads.is_empty() {
                    let rows = reads.into_iter().map(|(path, user)| match user {
                        Some(user) => json!({"path":path,"user":user}),
                        None => json!({"path":path}),
                    });
                    row["reads"] = rows.collect();
                }
                found.push((tree.dir, row));
            }
        }
        found.sort_by(|a, b| a.1["key"].as_str().cmp(&b.1["key"].as_str()));
        let now = clock();
        let mut rows = Vec::new();
        for (dir, mut row) in found {
            if limit.is_some_and(|n| rows.len() >= n) {
                break;
            }
            let age = row["created_at"]
                .as_str()
                .and_then(parse_stamp)
                .and_then(|t| (now - t).to_std().ok());
            row["age_secs"] = age.map(|d| d.as_secs()).into();
            if let Some(after) = stale {
                if !age.is_some_and(|a| a > after) {
                    continue;
                }
                row["stale"] = "old".into();
            }
            let sizes = (!no_size).then(|| measure(&dir));
            // Asked after the walk: one that a removal cut short is no figure.
            if matches!(dir.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            {
                continue;
            }
            if let Some((size, build)) = sizes {
                row["size_bytes"] = size.into();
                row["build_bytes"] = build.into();
            } else if let Some(row) = row.as_object_mut() {
                // The record's own is a placeholder.
                row.remove("size_bytes");
            }
            rows.push(row);
        }
        Ok(Value::Array(rows))
    }
}

/// The readers' own trees beside the task's tree `tree`, each with its user.
fn read_rows(tree: &Place) -> Result<Vec<(std::path::PathBuf, Option<User>)>> {
    let rows = tree.readers()?.into_iter().map(|own| {
        let user = place::user_at(&own.dir).unwrap_or_else(|e| {
            tracing::warn!(dir = %own.dir.display(), "the user of a reader's tree: {e}");
            None
        });
        (own.dir, user)
    });
    Ok(rows.collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_file(root: &Path) -> PathBuf {
        let path = root.join("host.toml");
        std::fs::write(
            &path,
            format!(
                "[tree]\nhost='host-a'\nwork_root='{0}/work'\nclone_url='{0}/{{repo}}.git'\n",
                root.display()
            ),
        )
        .unwrap();
        path
    }

    fn run_err(host: &Path, args: &[&str], request: Option<Value>) -> Value {
        let ctx = Ctx {
            host_file: Some(host.to_path_buf()),
            json: true,
            args: args.iter().map(|a| (*a).to_owned()).collect(),
            request,
            ..Ctx::default()
        };
        let err = Tree.run(&ctx).unwrap_err();
        err.downcast_ref::<WithValue>().unwrap().value.clone()
    }

    #[test]
    fn free_in_use_names_the_holder_without_redaction() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let host = host_file(&root);
        let work = root.join("work");
        let repo = format!("AKIA{}", "0".repeat(16));
        let key = format!("host-a={repo}=12");
        let dir = work.join(format!(".tasks/{repo}#12/{repo}#12"));
        std::fs::create_dir_all(&dir).unwrap();

        let holder = json!({
            "kind": "turn",
            "seat": {
                "kind": "worker",
                "role": "impl",
                "repo": repo,
                "issue": 12
            },
            "turn": format!("20261219T090000Z-host-a-impl-{repo}-12-1-1")
        });
        std::fs::write(dir.join("user.json"), holder.to_string()).unwrap();

        let caller = json!({"kind": "build", "build": "20261219-085000-4c2a19"});
        let refused = run_err(
            &host,
            &["tree", "free"],
            Some(json!({"key": key, "user": caller})),
        );
        assert_eq!(refused["code"], "in-use");
        assert_eq!(refused["holder"], holder);
        let error = refused["error"].as_str().unwrap();
        assert!(!error.contains(&repo), "{error}");
        assert!(error.contains("[redacted]"), "{error}");

        // Other commands keep `in-use` without adding an undocumented `holder`.
        let remove = run_err(&host, &["tree", "remove", &key], None);
        assert_eq!(remove["code"], "in-use");
        assert!(remove.get("holder").is_none(), "{remove}");

        // Build, run, topic-turn and control-turn holders are all returned as structured JSON.
        let cases = [
            (
                work.join(".tasks/demo#12/demo#12"),
                "host-a=demo=12",
                json!({"kind": "build", "build": "20261219-085000-4c2a19"}),
                json!({"kind": "run", "run": "20261219-085100-c0ffee"}),
            ),
            (
                work.join(".tasks/demo#12/demo#12-test"),
                "host-a=demo=12=test",
                json!({"kind": "run", "run": "20261219-085100-c0ffee"}),
                json!({"kind": "build", "build": "20261219-085000-4c2a19"}),
            ),
            (
                work.join(".main/demo"),
                "host-a=demo",
                json!({"kind": "build", "build": "20261219-085000-4c2a19"}),
                json!({"kind": "build", "build": "20261219-090500-ab12cd"}),
            ),
            (
                work.join(".tasks/demo#13/demo#13"),
                "host-a=demo=13",
                json!({
                    "kind": "turn",
                    "seat": {"kind": "topic", "name": "triage", "repo": "demo", "issue": 13},
                    "turn": "20261219T090000Z-triage"
                }),
                json!({"kind": "build", "build": "20261219-085000-4c2a19"}),
            ),
            (
                work.join(".tasks/demo#14/demo#14"),
                "host-a=demo=14",
                json!({
                    "kind": "turn",
                    "seat": {"kind": "control", "name": "controller"},
                    "turn": "20261219T090000Z-controller"
                }),
                json!({"kind": "build", "build": "20261219-085000-4c2a19"}),
            ),
        ];
        for (tree_dir, tree_key, held_by, asked_by) in cases {
            std::fs::create_dir_all(&tree_dir).unwrap();
            std::fs::write(tree_dir.join("user.json"), held_by.to_string()).unwrap();
            let refused = run_err(
                &host,
                &["tree", "free"],
                Some(json!({"key": tree_key, "user": asked_by})),
            );
            assert_eq!(refused["code"], "in-use", "{tree_key}");
            assert_eq!(refused["holder"], held_by, "{tree_key}");
        }

        // When the place lock itself is held, tree does not state a holder.
        let remote = Remote {
            clone_url: format!("{}/{{repo}}.git", root.display()),
            branch_prefix: String::new(),
        };
        let layout = Layout::new(work.clone()).unwrap();
        let trees = Trees::with(layout, "host-a", &remote, Git::default());
        let place = Place::parse(&trees, "host-a=demo=12").unwrap();
        let lock_path = lock::FileLock::try_turn(&work, &place.root)
            .unwrap()
            .unwrap()
            .path()
            .to_owned();
        let lock_file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        lock_file.try_lock().unwrap();
        let locked = run_err(
            &host,
            &["tree", "free"],
            Some(json!({"key": "host-a=demo=12", "user": caller})),
        );
        assert_eq!(locked["code"], "in-use");
        assert!(locked.get("holder").is_none(), "{locked}");
        drop(lock_file);
    }

    /// Two reviewers of one role, each of another task, read in one place. The name of the
    /// reader's tree has only the role (hgl-ai#8485).
    #[test]
    fn free_names_the_turn_of_the_asking_seat_before_another_tasks_reader() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let host = host_file(&root);
        let place = root.join("work/.tasks/demo#12");
        let user = |issue: u64, at: &str| {
            json!({
                "kind": "turn",
                "seat": {"kind": "worker", "role": "review", "repo": "demo", "issue": issue},
                "turn": format!("20261219T{at}Z-review")
            })
        };
        let (first, other) = (user(12, "090000"), user(13, "090500"));
        let trees = [place.join("demo#12"), place.join("demo#12-read-review")];
        // Whichever of the two has the task's tree, the turn of the asking seat is named.
        for claims in [[&first, &other], [&other, &first]] {
            for (dir, claim) in trees.iter().zip(claims) {
                std::fs::create_dir_all(dir).unwrap();
                std::fs::write(dir.join("user.json"), claim.to_string()).unwrap();
            }
            for (issue, holder) in [(12, &first), (13, &other)] {
                let ask = json!({"key": "host-a=demo=12", "user": user(issue, "091000")});
                let refused = run_err(&host, &["tree", "free"], Some(ask));
                assert_eq!(refused["code"], "in-use", "{refused}");
                assert_eq!(&refused["holder"], holder);
            }
            for (dir, claim) in trees.iter().zip(claims) {
                let left = std::fs::read_to_string(dir.join("user.json")).unwrap();
                assert_eq!(left, claim.to_string());
            }
        }
    }

    fn run_list(host: &Path, now: chrono::DateTime<chrono::Utc>, args: &[&str]) -> Value {
        let mut full = vec!["tree".to_owned(), "list".to_owned()];
        full.extend(args.iter().map(|a| (*a).to_owned()));
        let ctx = Ctx {
            host_file: Some(host.to_path_buf()),
            json: true,
            args: full,
            ..Ctx::default()
        };
        Tree.run_with_clock(&ctx, || now).unwrap().value
    }

    fn row_keys(rows: &Value) -> Vec<&str> {
        rows.as_array()
            .unwrap()
            .iter()
            .map(|r| r["key"].as_str().unwrap())
            .collect()
    }

    fn write_v3_tree(
        dir: &Path,
        repo: &str,
        issue: u64,
        review: bool,
        created_at: &str,
        user: Option<Value>,
    ) {
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let file: TaskFile = serde_json::from_value(json!({
            "repo": repo,
            "issue": issue,
            "review": review,
            "base": "main",
            "start": "a".repeat(40),
            "created_at": created_at,
        }))
        .unwrap();
        write_task(dir, &file).unwrap();
        if let Some(user) = user {
            std::fs::write(dir.join("user.json"), user.to_string()).unwrap();
        }
    }

    fn write_legacy_tree(
        work: &Path,
        seat: &str,
        repo: &str,
        issue: u64,
        review: bool,
        created_at: &str,
    ) -> PathBuf {
        let suffix = if review { "-review" } else { "" };
        let dir = work.join(seat).join(format!("{repo}-{issue}{suffix}"));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let file: TaskFile = serde_json::from_value(json!({
            "seat": seat,
            "repo": repo,
            "issue": issue,
            "review": review,
            "base": "main",
            "start": "a".repeat(40),
            "created_at": created_at,
        }))
        .unwrap();
        write_task(&dir, &file).unwrap();
        dir
    }

    #[test]
    fn list_args_parse_and_validate() {
        assert_eq!(ListAsk::read(&[]).unwrap(), ListAsk::default());
        assert_eq!(ListAsk::read(&["--local"]).unwrap(), ListAsk::default());
        assert_eq!(
            ListAsk::read(&[
                "--local",
                "--stale",
                "--repo",
                "demo",
                "--seat",
                "w1",
                "--kind",
                "review",
                "--limit",
                "5",
                "--no-size",
            ])
            .unwrap(),
            ListAsk {
                stale: true,
                filter: ListFilter {
                    repo: Some("demo"),
                    seat: Some("w1"),
                    kind: Some(ListKind::Review),
                },
                limit: Some(5),
                no_size: true,
            }
        );
        for (args, expected) in [
            (&["--limit", "1"][..], 1usize),
            (&["--limit=25"][..], 25usize),
            (&["--limit", "100"][..], 100usize),
        ] {
            let parsed = ListAsk::read(args).unwrap();
            assert_eq!(parsed.limit, Some(expected), "{args:?}");
        }
        for (arg, kind) in [
            ("task", ListKind::Task),
            ("review", ListKind::Review),
            ("test", ListKind::Test),
            ("debug", ListKind::Debug),
            ("gate", ListKind::Gate),
            ("main", ListKind::Main),
        ] {
            let flag = format!("--kind={arg}");
            let parsed = ListAsk::read(&[flag.as_str()]).unwrap();
            assert_eq!(parsed.filter.kind, Some(kind), "{arg}");
        }
        for seat in [
            "w1",
            "seat_1",
            "controller",
            "impl-demo#12",
            "impl--demo#12",
            "review-final-demo#12",
            "triage-my.repo#5",
            "worker.impl.demo.12",
            "worker.impl.-demo.12",
            "topic.triage.demo.5",
            "control.controller",
        ] {
            let parsed = ListAsk::read(&["--seat", seat]).unwrap();
            assert_eq!(parsed.filter.seat, Some(seat), "{seat}");
        }
        for repo in ["my_repo.v2", "-demo"] {
            let flag = format!("--repo={repo}");
            let parsed = ListAsk::read(&[flag.as_str()]).unwrap();
            assert_eq!(parsed.filter.repo, Some(repo), "{repo}");
        }

        let invalid: &[&[&str]] = &[
            &["--unknown"],
            &["-r", "demo"],
            &["--"],
            &["extra"],
            &["--local=true"],
            &["--stale=1"],
            &["--local", "--local"],
            &["--stale", "--stale"],
            &["--repo"],
            &["--repo="],
            &["--repo", ""],
            &["--repo", "--stale"],
            &["--repo", "-x"],
            &["--repo", "-demo"],
            &["--repo", ".bad"],
            &["--repo=.bad"],
            &["--repo=demo."],
            &["--repo", "a/b"],
            &["--repo", "a", "--repo", "b"],
            &["--repo=a", "--repo", "b"],
            &["--seat"],
            &["--seat="],
            &["--seat", ""],
            &["--seat", "--kind", "task"],
            &["--seat", "-x"],
            &["--seat=-w1"],
            &["--seat", "BAD SEAT"],
            &["--seat", "impl-demo#0"],
            &["--seat", "worker.bad"],
            &["--seat", "worker.impl.demo_2e.1"],
            &["--seat", "worker.impl.a_2e_2eb.1"],
            &["--seat", "topic.triage.demo_2e.1"],
            &["--seat", "w1", "--seat", "w2"],
            &["--kind"],
            &["--kind="],
            &["--kind", ""],
            &["--kind", "--local"],
            &["--kind", "bogus"],
            &["--kind", "TASK"],
            &["--kind", "worker"],
            &["--kind", "task", "--kind", "main"],
            &["--limit"],
            &["--limit="],
            &["--limit", ""],
            &["--limit", "--stale"],
            &["--limit", "0"],
            &["--limit=0"],
            &["--limit", "00"],
            &["--limit", "-1"],
            &["--limit=-1"],
            &["--limit", "+1"],
            &["--limit=+1"],
            &["--limit", "abc"],
            &["--limit=1.5"],
            &["--limit", "99999999999999999999999999999"],
            &["--limit", "1", "--limit", "2"],
            &["--limit=1", "--limit=2"],
            &["--no-size", "--no-size"],
            &["--no-size=1"],
        ];
        for args in invalid {
            let err = ListAsk::read(args).unwrap_err();
            assert!(
                err.to_string().contains("usage: tree list"),
                "{args:?}: {err}"
            );
            let mut full = vec!["tree".to_owned(), "list".to_owned()];
            full.extend(args.iter().map(|a| (*a).to_owned()));
            let ctx = Ctx {
                json: true,
                args: full,
                ..Ctx::default()
            };
            let run_err = Tree.run(&ctx).unwrap_err();
            assert_eq!(
                hgl_ai_kit::command::exit_code_for(&run_err),
                hgl_ai_kit::command::EXIT_USAGE,
                "{args:?}: {run_err}"
            );
        }
    }

    /// An empty work root and its trees. The root goes with the first value.
    fn list_fixture() -> (tempfile::TempDir, PathBuf, Trees) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        let remote = Remote {
            clone_url: format!("{}/{{repo}}.git", root.display()),
            branch_prefix: String::new(),
        };
        let trees = Trees::with(
            Layout::new(work.clone()).unwrap(),
            "host-a",
            &remote,
            Git::default(),
        );
        (temp, work, trees)
    }

    #[test]
    fn list_filters_across_v3_and_legacy_and_skips_unmatched_measurement() {
        let (_temp, work, trees) = list_fixture();

        let old = "20261220T000000Z";
        let fresh = "20261225T113000Z";
        let now = parse_stamp("20261225T120000Z").unwrap();

        let alpha_task = work.join(".tasks/alpha#1/alpha#1");
        write_v3_tree(
            &alpha_task,
            "alpha",
            1,
            false,
            old,
            Some(json!({
                "kind": "turn",
                "seat": {"kind": "worker", "role": "impl", "repo": "alpha", "issue": 1},
                "turn": "20261225T100000Z-impl"
            })),
        );
        let alpha_test = work.join(".tasks/alpha#1/alpha#1-test");
        write_v3_tree(
            &alpha_test,
            "alpha",
            1,
            true,
            fresh,
            Some(json!({"kind": "run", "run": "20261225-110000-abcdef"})),
        );
        let alpha_debug = work.join(".tasks/alpha#1/alpha#1-debug");
        write_v3_tree(
            &alpha_debug,
            "alpha",
            1,
            true,
            fresh,
            Some(json!({
                "kind": "turn",
                "seat": {"kind": "topic", "name": "triage", "repo": "alpha", "issue": 1},
                "turn": "20261225T110000Z-triage"
            })),
        );
        let alpha_gate = work.join(".tasks/alpha#1/alpha#1-gate");
        write_v3_tree(
            &alpha_gate,
            "alpha",
            1,
            true,
            fresh,
            Some(json!({"kind": "build", "build": "20261225-110500-123456"})),
        );
        let alpha_review = work.join(".tasks/alpha#2/alpha#2");
        write_v3_tree(
            &alpha_review,
            "alpha",
            2,
            true,
            fresh,
            Some(json!({
                "kind": "turn",
                "seat": {"kind": "worker", "role": "review-final", "repo": "alpha", "issue": 2},
                "turn": "20261225T111500Z-review"
            })),
        );
        // A partial v3 primary tree with no task.json counts as task, not review.
        let alpha_partial = work.join(".tasks/alpha#3/alpha#3");
        std::fs::create_dir_all(alpha_partial.join("src")).unwrap();

        let beta_task = work.join(".tasks/beta#4/beta#4");
        write_v3_tree(
            &beta_task,
            "beta",
            4,
            false,
            old,
            Some(json!({
                "kind": "turn",
                "seat": {"kind": "control", "name": "controller"},
                "turn": "20261225T103000Z-ctl"
            })),
        );

        let alpha_main = work.join(".main/alpha");
        std::fs::create_dir_all(alpha_main.join("src")).unwrap();
        std::fs::write(
            alpha_main.join("user.json"),
            json!({"kind": "build", "build": "20261225-111000-654321"}).to_string(),
        )
        .unwrap();
        let beta_main = work.join(".main/beta");
        std::fs::create_dir_all(beta_main.join("src")).unwrap();

        let legacy_alpha = write_legacy_tree(&work, "w1", "alpha", 10, false, old);
        let legacy_review = write_legacy_tree(&work, "r1", "alpha", 11, true, old);
        let legacy_beta = write_legacy_tree(&work, "w1", "beta", 12, false, fresh);

        let query = |stale: Option<std::time::Duration>, filter: ListFilter<'_>, lim| {
            let mut measured = Vec::new();
            let rows = trees
                .rows_with_clock(
                    || now,
                    stale,
                    filter,
                    lim,
                    false,
                    |dir| {
                        measured.push(dir.to_path_buf());
                        (100, None)
                    },
                )
                .unwrap();
            (rows, measured)
        };

        let (all, measured_all) = query(None, ListFilter::default(), None);
        assert_eq!(all.as_array().unwrap().len(), 12);
        assert_eq!(measured_all.len(), 12);

        // --limit caps output in key order and skips measuring rows past the limit.
        let (rows, measured) = query(None, ListFilter::default(), Some(2));
        assert_eq!(
            row_keys(&rows),
            ["host-a.r1.alpha-11-review", "host-a.w1.alpha-10"]
        );
        assert_eq!(measured, [legacy_review.clone(), legacy_alpha.clone()]);

        let (rows, measured) = query(None, ListFilter::default(), Some(100));
        assert_eq!(rows.as_array().unwrap().len(), 12);
        assert_eq!(measured.len(), 12);

        // --repo filters v3 task, review, copy, main and legacy records without measuring others.
        let (rows, measured) = query(
            None,
            ListFilter {
                repo: Some("beta"),
                ..ListFilter::default()
            },
            None,
        );
        assert_eq!(
            row_keys(&rows),
            ["host-a.w1.beta-12", "host-a=beta", "host-a=beta=4"]
        );
        assert_eq!(measured.len(), 3);
        assert!(measured.contains(&beta_task));
        assert!(measured.contains(&beta_main));
        assert!(measured.contains(&legacy_beta));

        let (rows, measured) = query(
            None,
            ListFilter {
                repo: Some("missing"),
                ..ListFilter::default()
            },
            None,
        );
        assert!(row_keys(&rows).is_empty());
        assert!(measured.is_empty());

        // --kind partitions task, review, test, debug, gate and main cleanly.
        let (rows, measured) = query(
            None,
            ListFilter {
                kind: Some(ListKind::Task),
                ..ListFilter::default()
            },
            None,
        );
        assert_eq!(
            row_keys(&rows),
            [
                "host-a.w1.alpha-10",
                "host-a.w1.beta-12",
                "host-a=alpha=1",
                "host-a=alpha=3",
                "host-a=beta=4",
            ]
        );
        assert_eq!(measured.len(), 5);
        assert!(!measured.contains(&alpha_review));
        assert!(!measured.contains(&legacy_review));
        assert!(!measured.contains(&alpha_test));
        assert!(!measured.contains(&alpha_main));

        let (rows, measured) = query(
            None,
            ListFilter {
                kind: Some(ListKind::Review),
                ..ListFilter::default()
            },
            None,
        );
        assert_eq!(
            row_keys(&rows),
            ["host-a.r1.alpha-11-review", "host-a=alpha=2"]
        );
        assert_eq!(measured.len(), 2);
        assert!(measured.contains(&alpha_review));
        assert!(measured.contains(&legacy_review));

        let (rows, measured) = query(
            None,
            ListFilter {
                kind: Some(ListKind::Main),
                ..ListFilter::default()
            },
            None,
        );
        assert_eq!(row_keys(&rows), ["host-a=alpha", "host-a=beta"]);
        assert_eq!(measured.len(), 2);

        for (kind, expected_key, expected_dir) in [
            (ListKind::Test, "host-a=alpha=1=test", &alpha_test),
            (ListKind::Debug, "host-a=alpha=1=debug", &alpha_debug),
            (ListKind::Gate, "host-a=alpha=1=gate", &alpha_gate),
        ] {
            let (rows, measured) = query(
                None,
                ListFilter {
                    kind: Some(kind),
                    ..ListFilter::default()
                },
                None,
            );
            assert_eq!(row_keys(&rows), [expected_key]);
            assert_eq!(measured, std::slice::from_ref(expected_dir));
        }

        // --seat matches legacy seats and v3 turn holders (written name or seat key).
        let (rows, measured) = query(
            None,
            ListFilter {
                seat: Some("w1"),
                ..ListFilter::default()
            },
            None,
        );
        assert_eq!(row_keys(&rows), ["host-a.w1.alpha-10", "host-a.w1.beta-12"]);
        assert_eq!(measured.len(), 2);
        assert!(measured.contains(&legacy_alpha));
        assert!(measured.contains(&legacy_beta));

        for (seat, expected_key, expected_dir) in [
            ("impl-alpha#1", "host-a=alpha=1", &alpha_task),
            ("worker.impl.alpha.1", "host-a=alpha=1", &alpha_task),
            ("review-final-alpha#2", "host-a=alpha=2", &alpha_review),
            (
                "worker.review-final.alpha.2",
                "host-a=alpha=2",
                &alpha_review,
            ),
            ("triage-alpha#1", "host-a=alpha=1=debug", &alpha_debug),
            ("topic.triage.alpha.1", "host-a=alpha=1=debug", &alpha_debug),
            ("controller", "host-a=beta=4", &beta_task),
            ("control.controller", "host-a=beta=4", &beta_task),
        ] {
            let (rows, measured) = query(
                None,
                ListFilter {
                    seat: Some(seat),
                    ..ListFilter::default()
                },
                None,
            );
            assert_eq!(row_keys(&rows), [expected_key], "{seat}");
            assert_eq!(measured, std::slice::from_ref(expected_dir), "{seat}");
        }

        // Combined filters, including with --stale and --limit.
        let one_hour = Some(std::time::Duration::from_secs(3600));
        let (rows, measured) = query(
            one_hour,
            ListFilter {
                repo: Some("alpha"),
                seat: None,
                kind: Some(ListKind::Review),
            },
            None,
        );
        assert_eq!(row_keys(&rows), ["host-a.r1.alpha-11-review"]);
        assert_eq!(rows[0]["stale"], "old");
        assert_eq!(measured, std::slice::from_ref(&legacy_review));

        let (rows, measured) = query(
            one_hour,
            ListFilter {
                repo: None,
                seat: Some("w1"),
                kind: Some(ListKind::Task),
            },
            None,
        );
        assert_eq!(row_keys(&rows), ["host-a.w1.alpha-10"]);
        assert_eq!(rows[0]["stale"], "old");
        assert_eq!(measured, std::slice::from_ref(&legacy_alpha));

        let (rows, measured) = query(
            one_hour,
            ListFilter {
                repo: Some("alpha"),
                seat: None,
                kind: Some(ListKind::Task),
            },
            Some(1),
        );
        assert_eq!(row_keys(&rows), ["host-a.w1.alpha-10"]);
        assert_eq!(rows[0]["stale"], "old");
        assert_eq!(measured, std::slice::from_ref(&legacy_alpha));

        let (rows, measured) = query(
            None,
            ListFilter {
                repo: None,
                seat: Some("w1"),
                kind: None,
            },
            Some(1),
        );
        assert_eq!(row_keys(&rows), ["host-a.w1.alpha-10"]);
        assert_eq!(measured, std::slice::from_ref(&legacy_alpha));

        let (rows, measured) = query(
            None,
            ListFilter {
                repo: Some("alpha"),
                seat: Some("r1"),
                kind: Some(ListKind::Task),
            },
            None,
        );
        assert!(row_keys(&rows).is_empty());
        assert!(measured.is_empty());
    }

    #[test]
    fn list_samples_clock_after_collection_and_place_lock_release() {
        let (_temp, work, trees) = list_fixture();
        let stamp = "20261225T120000Z";
        let now = parse_stamp(stamp).unwrap();
        let dir = work.join(".tasks/alpha#1/alpha#1");
        write_v3_tree(&dir, "alpha", 1, false, stamp, None);

        let place_root = dir.parent().unwrap().to_path_buf();
        let clock_calls = std::cell::Cell::new(0usize);
        let rows = trees
            .rows_with_clock(
                || {
                    clock_calls.set(clock_calls.get() + 1);
                    let free = lock::FileLock::try_turn(&work, &place_root).unwrap();
                    assert!(free.is_some(), "place lock held");
                    now
                },
                None,
                ListFilter::default(),
                None,
                false,
                |_| {
                    assert_eq!(clock_calls.get(), 1);
                    (10, None)
                },
            )
            .unwrap();
        assert_eq!(clock_calls.get(), 1);
        assert_eq!(rows[0]["age_secs"], 0);
    }

    #[test]
    fn list_cli_executes_filters_and_stale_end_to_end() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let host = host_file(&root);
        let work = root.join("work");

        let now = parse_stamp("20261225T120000Z").unwrap();
        let old = "20261220T000000Z";
        let fresh = "20261225T110000Z";
        let alpha_task = work.join(".tasks/alpha#1/alpha#1");
        let alpha_review = work.join(".tasks/alpha#2/alpha#2");
        write_v3_tree(&alpha_task, "alpha", 1, false, old, None);
        write_v3_tree(&alpha_review, "alpha", 2, true, fresh, None);
        std::fs::create_dir_all(work.join(".main/beta/src")).unwrap();
        std::fs::create_dir_all(work.join(".main/-demo/src")).unwrap();
        write_legacy_tree(&work, "w1", "alpha", 10, false, old);
        write_legacy_tree(&work, "w1", "alpha", 11, false, fresh);

        let all = run_list(&host, now, &[]);
        assert_eq!(all.as_array().unwrap().len(), 6);

        let args = ["--local", "--repo", "alpha", "--kind", "review"];
        let alpha_reviews = run_list(&host, now, &args);
        assert_eq!(row_keys(&alpha_reviews), ["host-a=alpha=2"]);

        let beta_main = run_list(&host, now, &["--repo=beta", "--kind=main"]);
        assert_eq!(row_keys(&beta_main), ["host-a=beta"]);

        let dash_main = run_list(&host, now, &["--repo=-demo", "--kind=main"]);
        assert_eq!(row_keys(&dash_main), ["host-a=-demo"]);

        let args = ["--stale", "--repo", "alpha", "--seat", "w1"];
        let stale_w1 = run_list(&host, now, &args);
        assert_eq!(row_keys(&stale_w1), ["host-a.w1.alpha-10"]);
        assert_eq!(stale_w1[0]["stale"], "old");

        let limited = run_list(&host, now, &["--repo", "alpha", "--limit", "2"]);
        assert_eq!(
            row_keys(&limited),
            ["host-a.w1.alpha-10", "host-a.w1.alpha-11"]
        );

        let limited_stale = run_list(&host, now, &["--stale", "--repo=alpha", "--limit=1"]);
        assert_eq!(row_keys(&limited_stale), ["host-a.w1.alpha-10"]);
        assert_eq!(limited_stale[0]["stale"], "old");

        for args in [&[][..], &["--stale", "--repo=alpha", "--limit=1"]] {
            let sized = run_list(&host, now, args);
            let bare = run_list(&host, now, &[args, &["--no-size"]].concat());
            assert_eq!(bare, without_sizes(&sized), "{args:?}");
        }
    }

    /// The rows less both sizes, which each of them must have.
    fn without_sizes(rows: &Value) -> Value {
        let mut rows = rows.clone();
        for row in rows.as_array_mut().unwrap() {
            let row = row.as_object_mut().unwrap();
            for field in ["size_bytes", "build_bytes"] {
                assert!(row.remove(field).is_some(), "{field}: {row:?}");
            }
        }
        rows
    }

    #[test]
    fn list_no_size_measures_nothing_and_drops_a_vanished_tree() {
        let (_temp, work, trees) = list_fixture();
        let stamp = "20261225T110000Z";
        let now = parse_stamp("20261225T120000Z").unwrap();
        write_legacy_tree(&work, "w1", "alpha", 10, false, stamp);
        std::fs::create_dir_all(work.join(".main/alpha/src")).unwrap();
        for issue in [1, 2] {
            let dir = work.join(format!(".tasks/alpha#{issue}/alpha#{issue}"));
            write_v3_tree(&dir, "alpha", issue, false, stamp, None);
        }
        write_legacy_tree(&work, "w1", "beta", 12, false, stamp);

        let calls = std::cell::Cell::new(0usize);
        let list = |limit, no_size, gone: Option<&Path>| {
            calls.set(0);
            let filter = ListFilter {
                repo: Some("alpha"),
                ..ListFilter::default()
            };
            // The clock is read between the rows and the sizes.
            let clock = || {
                if let Some(dir) = gone {
                    std::fs::remove_dir_all(dir).unwrap();
                }
                now
            };
            let measure = |_: &Path| {
                calls.set(calls.get() + 1);
                (100, Some(40))
            };
            trees
                .rows_with_clock(clock, None, filter, limit, no_size, measure)
                .unwrap()
        };

        for (limit, count) in [(None, 4), (Some(3), 3)] {
            let sized = list(limit, false, None);
            assert_eq!(calls.get(), count);
            assert_eq!(row_keys(&sized).len(), count);
            let bare = list(limit, true, None);
            assert_eq!(calls.get(), 0);
            assert_eq!(bare, without_sizes(&sized));
        }

        let gone = work.join(".tasks/alpha#1/alpha#1");
        let rows = list(None, true, Some(&gone));
        assert_eq!(calls.get(), 0);
        assert_eq!(
            row_keys(&rows),
            ["host-a.w1.alpha-10", "host-a=alpha", "host-a=alpha=2"]
        );
    }

    #[test]
    fn list_table_renders_empty_rows_escaping_and_redaction() {
        assert_eq!(render_list_table(&json!([])), "no trees");

        let local_path = ["/", "home", "/op/work/.tasks/alpha#1/alpha#1"].concat();
        let rows = json!([
            {
                "key": "host-a=alpha=1",
                "kind": "task",
                "review": false,
                "task": {"repo": "alpha", "issue": 1},
                "branch": "v3/q1-fix",
                "user": {
                    "kind": "turn",
                    "seat": {"kind": "worker", "role": "impl", "repo": "alpha", "issue": 1},
                    "turn": "20261225T100000Z-impl"
                },
                "size_bytes": 1536,
                "path": local_path,
            },
            {
                "key": "host-a=alpha=2",
                "kind": "task",
                "review": true,
                "task": {"repo": "alpha", "issue": 2},
                "branch": null,
                "user": {
                    "kind": "turn",
                    "seat": {"kind": "worker", "role": "review-final", "repo": "alpha", "issue": 2},
                    "turn": "20261225T111500Z-review"
                },
                "size_bytes": 2 * 1024 * 1024,
                "path": "/var/work/.tasks/alpha#2/alpha#2",
            },
            {
                "key": "host-a=alpha=1=test",
                "kind": "test",
                "review": true,
                "task": {"repo": "alpha", "issue": 1},
                "branch": null,
                "user": {"kind": "run", "run": "20261225-110000-abcdef"},
                "size_bytes": 512,
                "path": "/var/work/.tasks/alpha#1/alpha#1-test",
            },
            {
                "key": "host-a=beta",
                "kind": "main",
                "repo": "beta",
                "branch": "main",
                "user": {"kind": "build", "build": "20261225-111000-654321"},
                "size_bytes": 3u64 * 1024 * 1024 * 1024,
                "path": "/var/work/.main/beta",
            },
            {
                "key": "host-a.w1.alpha-10",
                "kind": "task",
                "review": false,
                "task": {"repo": "alpha", "issue": 10},
                "branch": null,
                "size_bytes": 0,
                "path": "/var/work/w1/alpha-10",
            },
        ]);
        let table = render_list_table(&rows);
        let lines: Vec<&str> = table.lines().collect();
        assert_eq!(lines.len(), 6, "{table}");
        for line in &lines {
            assert_eq!(*line, line.trim_end(), "trailing whitespace: {line:?}");
        }
        let header: Vec<&str> = lines[0].split_whitespace().collect();
        assert_eq!(
            header,
            ["KEY", "KIND", "REPO", "BRANCH", "USER", "SIZE", "PATH"]
        );
        assert!(lines[1].contains("host-a=alpha=1"), "{}", lines[1]);
        assert!(lines[1].contains("task"), "{}", lines[1]);
        assert!(lines[1].contains("v3/q1-fix"), "{}", lines[1]);
        assert!(
            lines[1].contains("turn:impl-alpha#1@20261225T100000Z-impl"),
            "{}",
            lines[1]
        );
        assert!(lines[1].contains("1.5KiB"), "{}", lines[1]);
        assert!(lines[1].contains(&local_path), "{}", lines[1]);

        assert!(lines[2].contains("review"), "{}", lines[2]);
        assert!(
            lines[2].contains("turn:review-final-alpha#2@20261225T111500Z-review"),
            "{}",
            lines[2]
        );
        assert!(lines[2].contains("2.0MiB"), "{}", lines[2]);

        assert!(lines[3].contains("test"), "{}", lines[3]);
        assert!(
            lines[3].contains("run:20261225-110000-abcdef"),
            "{}",
            lines[3]
        );
        assert!(lines[3].contains("512B"), "{}", lines[3]);

        assert!(lines[4].contains("main"), "{}", lines[4]);
        assert!(
            lines[4].contains("build:20261225-111000-654321"),
            "{}",
            lines[4]
        );
        assert!(lines[4].contains("3.0GiB"), "{}", lines[4]);

        assert!(lines[5].contains("host-a.w1.alpha-10"), "{}", lines[5]);
        assert!(lines[5].contains("0B"), "{}", lines[5]);

        // Control characters are escaped and credentials are redacted across columns.
        let secret = format!("AKIA{}", "0".repeat(16));
        let dirty = json!([
            {
                "key": "host-a=demo=1",
                "kind": "task",
                "task": {"repo": "demo", "issue": 1},
                "branch": format!("feat/{secret}\n\x1b[31mred\x1b[0m\t\r"),
                "user": {
                    "kind": "turn",
                    "seat": {"kind": "control", "name": "ctl\ninjected"},
                    "turn": "20261225T100000Z-ctl"
                },
                "size_bytes": 100,
                "path": format!("/var/work/{secret}/dir\n\x1b[32mgreen"),
            },
        ]);
        let rendered = render_list_table(&dirty);
        let dirty_lines: Vec<&str> = rendered.lines().collect();
        assert_eq!(dirty_lines.len(), 2, "{rendered}");
        assert!(!rendered.contains('\x1b'), "{rendered}");
        assert!(!rendered.contains('\r'), "{rendered}");
        assert!(!rendered.contains('\t'), "{rendered}");
        assert!(!rendered.contains(&secret), "{rendered}");
        assert!(rendered.contains("[redacted]"), "{rendered}");
        assert!(rendered.contains(r"\n"), "{rendered}");
        assert!(rendered.contains(r"\u{1b}"), "{rendered}");
    }

    #[test]
    fn list_command_outputs_table_without_json_and_preserves_json_with_flag() {
        struct FixedTree(chrono::DateTime<chrono::Utc>);
        impl Command for FixedTree {
            fn unit(&self) -> &str {
                Tree.unit()
            }
            fn version(&self) -> &str {
                Tree.version()
            }
            fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
                Tree.run_with_clock(ctx, || self.0)
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let host = host_file(&root);
        let work = root.join("work");
        let now = parse_stamp("20261225T120000Z").unwrap();
        let old = "20261220T000000Z";

        let alpha_task = work.join(".tasks/alpha#1/alpha#1");
        write_v3_tree(
            &alpha_task,
            "alpha",
            1,
            false,
            old,
            Some(json!({
                "kind": "turn",
                "seat": {"kind": "worker", "role": "impl", "repo": "alpha", "issue": 1},
                "turn": "20261225T100000Z-impl"
            })),
        );
        std::fs::create_dir_all(work.join(".main/beta/src")).unwrap();
        write_legacy_tree(&work, "w1", "alpha", 10, false, old);

        let invoke = |extra: &[&str]| {
            let mut argv = vec![
                "--host-file".to_owned(),
                host.to_str().unwrap().to_owned(),
                "tree".to_owned(),
                "list".to_owned(),
            ];
            argv.extend(extra.iter().map(|s| (*s).to_owned()));
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = hgl_ai_kit::command::run(
                &FixedTree(now),
                &argv,
                &mut std::io::empty(),
                &mut out,
                &mut err,
            );
            (
                code,
                String::from_utf8(out).unwrap(),
                String::from_utf8(err).unwrap(),
            )
        };

        // Without --json: human-readable table bounded by --limit.
        let (code, out, err) = invoke(&["--limit", "2"]);
        assert_eq!((code, err.as_str()), (0, ""));
        assert!(serde_json::from_str::<Value>(&out).is_err(), "{out}");
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 3, "{out}");
        assert_eq!(
            lines[0].split_whitespace().collect::<Vec<_>>(),
            ["KEY", "KIND", "REPO", "BRANCH", "USER", "SIZE", "PATH"]
        );
        assert!(lines[1].contains("host-a.w1.alpha-10"), "{}", lines[1]);
        assert!(lines[2].contains("host-a=alpha=1"), "{}", lines[2]);
        assert!(
            lines[2].contains("turn:impl-alpha#1@20261225T100000Z-impl"),
            "{}",
            lines[2]
        );

        // Empty result without --json prints clear empty-state line.
        let (code, out, err) = invoke(&["--repo", "missing"]);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "no trees\n", ""));

        // With --json: output schema and fields are completely unchanged.
        let (code, out, err) = invoke(&["--limit", "2", "--json"]);
        assert_eq!((code, err.as_str()), (0, ""));
        let parsed: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(row_keys(&parsed), ["host-a.w1.alpha-10", "host-a=alpha=1"]);
        assert_eq!(parsed[0]["seat"], "w1");
        assert_eq!(parsed[0]["task"]["repo"], "alpha");
        assert_eq!(parsed[0]["task"]["issue"], 10);
        assert_eq!(parsed[0]["kind"], "task");
        assert!(parsed[0]["size_bytes"].is_u64());
        assert!(parsed[0].get("build_bytes").is_some());
        assert_eq!(parsed[1]["kind"], "task");
        assert_eq!(parsed[1]["task"]["repo"], "alpha");
        assert_eq!(parsed[1]["task"]["issue"], 1);
        assert_eq!(parsed[1]["user"]["kind"], "turn");
        assert_eq!(parsed[1]["user"]["seat"]["role"], "impl");
        assert_eq!(parsed[1]["age_secs"], 5 * 86_400 + 12 * 3_600);
        assert!(parsed[1]["size_bytes"].is_u64());
        assert!(parsed[1].get("build_bytes").is_some());

        // Empty result with --json still prints [].
        let (code, out, err) = invoke(&["--repo", "missing", "--json"]);
        assert_eq!((code, out.as_str(), err.as_str()), (0, "[]\n", ""));
    }

    struct StubHealthTree {
        git: std::result::Result<String, String>,
        lock_state: GitLockState,
    }

    impl StubHealthTree {
        fn ok() -> Self {
            Self {
                git: Ok("git version 2.47.1".to_owned()),
                lock_state: GitLockState::Stale,
            }
        }

        fn with_lock_state(lock_state: GitLockState) -> Self {
            Self {
                git: Ok("git version 2.47.1".to_owned()),
                lock_state,
            }
        }

        fn fail(reason: &str) -> Self {
            Self {
                git: Err(reason.to_owned()),
                lock_state: GitLockState::Stale,
            }
        }
    }

    impl Command for StubHealthTree {
        fn unit(&self) -> &str {
            Tree.unit()
        }
        fn version(&self) -> &str {
            Tree.version()
        }
        fn checks(&self, ctx: &Ctx) -> Vec<Check> {
            let state = self.lock_state;
            Tree.checks_with(ctx, |_| self.git.clone(), &move |_| state)
        }
        fn run(&self, ctx: &Ctx) -> anyhow::Result<Done> {
            let words: Vec<_> = ctx.args.iter().map(String::as_str).collect();
            if let ["tree", "health", args @ ..] = words.as_slice() {
                let state = self.lock_state;
                return Tree.run_health_with(ctx, args, |_| self.git.clone(), &move |_| state);
            }
            Tree.run(ctx)
        }
    }

    fn run_stub_health(
        tree: &StubHealthTree,
        host: &Path,
        args: &[&str],
        stdin: &str,
    ) -> (i32, String, String) {
        let host_str = host.to_str().unwrap().to_owned();
        let mut argv = vec!["--host-file".to_owned(), host_str];
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        let mut input = stdin.as_bytes();
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = hgl_ai_kit::command::run(tree, &argv, &mut input, &mut out, &mut err);
        (
            code,
            String::from_utf8(out).unwrap(),
            String::from_utf8(err).unwrap(),
        )
    }

    #[test]
    fn health_reports_ok_for_healthy_host_config_plain_and_json() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        std::fs::create_dir_all(work.join(".tasks/demo#1/demo#1/src")).unwrap();
        std::fs::write(work.join(".tasks/.removed-demo#9"), "{}").unwrap();
        std::fs::create_dir_all(work.join(".main/demo/src")).unwrap();
        std::fs::write(work.join(".main/.gone-other"), "{}").unwrap();
        std::fs::create_dir_all(work.join("clones/.locks")).unwrap();
        let hash = "a".repeat(64);
        std::fs::write(work.join(format!("clones/.locks/turn-{hash}.lock")), "").unwrap();
        std::fs::write(work.join(format!("clones/.locks/turn-{hash}.owner")), "").unwrap();
        std::fs::write(work.join("clones/.locks/demo.lock"), "").unwrap();
        std::fs::create_dir_all(work.join("clones/demo/refs/heads")).unwrap();
        std::fs::write(work.join("clones/demo/HEAD"), "ref: refs/heads/main\n").unwrap();

        let host = root.join("host.toml");
        std::fs::write(
            &host,
            format!(
                "[tree]\nhost='host-a'\nwork_root='{}'\nclone_url='{}/{{repo}}.git'\n\
                 branch_prefix='v3/'\nstale_after='7d'\n",
                work.display(),
                root.display()
            ),
        )
        .unwrap();

        let stub = StubHealthTree::ok();
        let (code, out, err) = run_stub_health(&stub, &host, &["tree", "health"], "");
        assert_eq!((code, err.as_str()), (0, ""));
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines.len(), 5, "{out}");
        assert_eq!(lines[0], format!("tree {}", env!("CARGO_PKG_VERSION")));
        assert!(lines[1].starts_with("ok   settings: host=host-a,"), "{out}");
        assert!(lines[1].contains("stale_after=7d"), "{out}");
        assert!(lines[1].contains("branch_prefix=v3/"), "{out}");
        assert!(lines[2].starts_with("ok   work-root: "), "{out}");
        assert_eq!(lines[3], "ok   git: git version 2.47.1");
        assert_eq!(
            lines[4],
            "ok   locks: no stale locks or temporary directories"
        );

        fn check_name(c: &Value) -> &str {
            c["name"].as_str().unwrap()
        }

        // Both `tree health --json` and bare `health --json` match health.v1.
        for args in [&["tree", "health", "--json"][..], &["health", "--json"][..]] {
            let (code, out, err) = run_stub_health(&stub, &host, args, "");
            assert_eq!((code, err.as_str()), (0, ""), "{args:?}");
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["unit"], "tree");
            assert_eq!(v["version"], env!("CARGO_PKG_VERSION"));
            let checks = v["checks"].as_array().unwrap();
            let names: Vec<_> = checks.iter().map(check_name).collect();
            assert_eq!(names, ["settings", "work-root", "git", "locks"]);
            assert!(checks.iter().all(|c| c["level"] == "ok"), "{v}");
            assert!(checks.iter().all(|c| c.get("fix").is_none()), "{v}");
        }
    }

    #[test]
    fn health_fails_on_missing_or_invalid_settings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let stub = StubHealthTree::ok();

        // Missing host file.
        let missing = root.join("missing.toml");
        let (code, out, err) = run_stub_health(&stub, &missing, &["tree", "health", "--json"], "");
        assert_eq!(code, hgl_ai_kit::command::EXIT_FAIL);
        assert!(err.contains("a check failed"), "{err}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["checks"][0]["name"], "settings");
        assert_eq!(v["checks"][0]["level"], "fail");
        assert!(v["checks"][0]["fix"].is_string());

        let host = root.join("host.toml");
        let bad_cases = [
            ("[tree\n", ""),
            ("[other]\na = 1\n", ""),
            ("tree = 'not-a-table'\n", ""),
            (
                "[tree]\nhost='Bad Host'\nwork_root='/var/work'\nclone_url='https://e/{repo}'\n",
                "Bad Host",
            ),
            (
                "[tree]\nhost='host-a'\nwork_root='relative/work'\nclone_url='https://e/{repo}'\n",
                "",
            ),
            (
                "[tree]\nhost='host-a'\nwork_root='/var/work'\n\
                 clone_url='https://secret-token@e/fixed'\n",
                "secret-token",
            ),
            (
                "[tree]\nhost='host-a'\nwork_root='/var/work'\n\
                 clone_url='https://e/{repo}'\nbranch_prefix='..bad'\n",
                "..bad",
            ),
            (
                "[tree]\nhost='host-a'\nwork_root='/var/work'\n\
                 clone_url='https://e/{repo}'\nstale_after='secret-dur'\n",
                "secret-dur",
            ),
        ];
        for (body, forbidden) in bad_cases {
            std::fs::write(&host, body).unwrap();
            let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
            assert_eq!(code, hgl_ai_kit::command::EXIT_FAIL, "{body}");
            let v: Value = serde_json::from_str(&out).unwrap();
            let settings_check = &v["checks"][0];
            assert_eq!(settings_check["name"], "settings", "{body}: {v}");
            assert_eq!(settings_check["level"], "fail", "{body}: {v}");
            assert!(settings_check["fix"].is_string(), "{body}: {v}");
            if !forbidden.is_empty() {
                let msg = format!("{body} leaked {forbidden}: {out}");
                assert!(!out.contains(forbidden), "{msg}");
            }
        }
    }

    #[test]
    fn health_checks_work_root_missing_nondir_symlink_and_readonly() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let stub = StubHealthTree::ok();
        let host = root.join("host.toml");
        let write_host = |work: &Path| {
            std::fs::write(
                &host,
                format!(
                    "[tree]\nhost='host-a'\nwork_root='{}'\nclone_url='{}/{{repo}}.git'\n",
                    work.display(),
                    root.display()
                ),
            )
            .unwrap();
        };

        // Missing work_root fails and is NOT created by health.
        let missing = root.join("absent-work");
        write_host(&missing);
        let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!(code, hgl_ai_kit::command::EXIT_FAIL);
        assert!(!missing.exists(), "health must not create work_root");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["checks"][1]["name"], "work-root");
        assert_eq!(v["checks"][1]["level"], "fail");
        let detail = v["checks"][1]["detail"].as_str().unwrap();
        assert!(detail.contains("does not exist"), "{detail}");

        // Regular file work_root fails.
        let file = root.join("not-a-dir");
        std::fs::write(&file, "x").unwrap();
        write_host(&file);
        let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!(code, hgl_ai_kit::command::EXIT_FAIL);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["checks"][1]["level"], "fail");
        let detail = v["checks"][1]["detail"].as_str().unwrap();
        assert!(detail.contains("not a directory"), "{detail}");

        // Dangling symlink fails.
        let dangling = root.join("dangling");
        symlink(root.join("nowhere"), &dangling).unwrap();
        write_host(&dangling);
        let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!(code, hgl_ai_kit::command::EXIT_FAIL);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["checks"][1]["level"], "fail");
        let detail = v["checks"][1]["detail"].as_str().unwrap();
        assert!(detail.contains("dangling symlink"), "{detail}");

        // Symlink to a regular file fails.
        let file_link = root.join("file-link");
        symlink(&file, &file_link).unwrap();
        write_host(&file_link);
        let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!(code, hgl_ai_kit::command::EXIT_FAIL);
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["checks"][1]["level"], "fail");
        let detail = v["checks"][1]["detail"].as_str().unwrap();
        assert!(detail.contains("symlink to a non-directory"), "{detail}");

        // Symlink to a writable directory warns (exit 0).
        let target_dir = root.join("real-work");
        std::fs::create_dir(&target_dir).unwrap();
        let dir_link = root.join("dir-link");
        symlink(&target_dir, &dir_link).unwrap();
        write_host(&dir_link);
        let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!(code, 0, "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["checks"][1]["level"], "warn");
        let detail = v["checks"][1]["detail"].as_str().unwrap();
        assert!(detail.contains("symlink to"), "{detail}");

        // Read-only directory fails (when not running as root).
        // SAFETY: geteuid has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            let ro = root.join("readonly-work");
            std::fs::create_dir(&ro).unwrap();
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
            write_host(&ro);
            let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
            std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
            assert_eq!(code, hgl_ai_kit::command::EXIT_FAIL, "{out}");
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["checks"][1]["level"], "fail");
            let detail = v["checks"][1]["detail"].as_str().unwrap();
            assert!(detail.contains("not writable"), "{detail}");
        }
    }

    #[test]
    fn health_checks_git_probe_ok_and_failure() {
        let script = crate::scripted::Script::default();
        script.expect(&[
            ("--version", 0, "git version 2.47.1\n"),
            ("--version", 127, ""),
        ]);
        let git = Git {
            script: Some(script.clone()),
            ..Git::default()
        };
        assert_eq!(probe_git(&git, None).as_deref(), Ok("git version 2.47.1"));
        let failed = probe_git(&git, None).unwrap_err();
        assert!(failed.contains("exit 127"), "{failed}");
        script.done();

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        std::fs::create_dir(&work).unwrap();
        let host = host_file(&root);

        let stub = StubHealthTree::fail("cannot run git: No such file or directory");
        let (code, out, err) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!(code, hgl_ai_kit::command::EXIT_FAIL);
        assert!(err.contains("a check failed"), "{err}");
        let v: Value = serde_json::from_str(&out).unwrap();
        let git_check = v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "git")
            .unwrap();
        assert_eq!(git_check["level"], "fail");
        assert!(git_check["fix"].is_string());
    }

    #[test]
    fn health_warns_on_stale_locks_and_temp_dirs_without_modifying_work_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        std::fs::create_dir_all(work.join("clones/demo/refs/heads")).unwrap();
        std::fs::create_dir_all(work.join("clones/demo/worktrees/demo-1")).unwrap();
        std::fs::create_dir_all(work.join("clones/.locks")).unwrap();
        std::fs::create_dir_all(work.join(".tasks/.left-demo#2-abc")).unwrap();
        std::fs::create_dir_all(work.join(".tasks/.retired-demo#3")).unwrap();
        std::fs::create_dir_all(work.join(".main")).unwrap();
        std::fs::create_dir_all(work.join(".tmp99999")).unwrap();

        let ref_lock = work.join("clones/demo/refs/heads/main.lock");
        let wt_lock = work.join("clones/demo/worktrees/demo-1/index.lock");
        let orphan_lock = work.join("orphan.lock");
        let main_removed = work.join(".main/.removed-demo");
        let stray_in_locks = work.join("clones/.locks/stray.txt");
        for path in [
            &ref_lock,
            &wt_lock,
            &orphan_lock,
            &main_removed,
            &stray_in_locks,
        ] {
            std::fs::write(path, "").unwrap();
        }

        let host = host_file(&root);
        let stub = StubHealthTree::ok();
        let (code, out, err) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!((code, err.as_str()), (0, ""), "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        let locks = v["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == "locks")
            .unwrap();
        assert_eq!(locks["level"], "warn", "{v}");
        let detail = locks["detail"].as_str().unwrap();
        assert!(detail.contains("8 lock/workspace findings:"), "{detail}");
        assert!(detail.contains("and 3 more"), "{detail}");
        assert!(locks["fix"].is_string());

        // Read-only check: nothing was removed or modified.
        for path in [
            ref_lock,
            wt_lock,
            orphan_lock,
            main_removed,
            stray_in_locks,
            work.join(".tasks/.left-demo#2-abc"),
            work.join(".tasks/.retired-demo#3"),
            work.join(".tmp99999"),
        ] {
            assert!(path.exists(), "health modified {}", path.display());
        }
    }

    #[test]
    fn health_rejects_extra_args_and_request_with_usage() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        std::fs::create_dir(&work).unwrap();
        let host = host_file(&root);
        let stub = StubHealthTree::ok();

        use hgl_ai_kit::command::EXIT_USAGE;
        for (args, stdin) in [
            (&["tree", "health", "extra"][..], ""),
            (&["tree", "health", "--json", "extra"][..], ""),
            (&["tree", "health", "--unknown"][..], ""),
            (&["tree", "health", "--request", "-"][..], "{}"),
            (&["tree", "health", "--json", "--request", "-"][..], "{}"),
        ] {
            let (code, out, err) = run_stub_health(&stub, &host, args, stdin);
            assert_eq!(code, EXIT_USAGE, "{args:?}: out={out} err={err}");
            assert!(out.is_empty(), "{args:?}: {out}");
            assert!(err.contains(HEALTH_USAGE), "{args:?}: {err}");
        }
    }

    #[test]
    fn health_escapes_control_characters_and_omits_clone_url_credentials() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work\nFAIL git: forged\x1b[31m");
        std::fs::create_dir(&work).unwrap();
        let secret = format!("AKIA{}", "0".repeat(16));
        let host = root.join("host.toml");
        let work_toml = serde_json::to_string(&work.display().to_string()).unwrap();
        std::fs::write(
            &host,
            format!(
                "[tree]\nhost='host-a'\nwork_root={work_toml}\n\
                 clone_url='https://{secret}@example.invalid/{{repo}}.git'\n"
            ),
        )
        .unwrap();

        let stub = StubHealthTree::ok();
        let (code, out, err) = run_stub_health(&stub, &host, &["tree", "health"], "");
        assert_eq!((code, err.as_str()), (0, ""), "{out}");
        assert_eq!(out.lines().count(), 5, "{out}");
        assert!(out.contains(r"\nFAIL git: forged"), "{out}");
        assert!(out.contains(r"\u{1b}"), "{out}");
        assert!(!out.contains('\x1b'), "{out}");
        assert!(!out.contains(&secret), "{out}");
    }

    #[test]
    fn health_distinguishes_held_stale_and_unknown_git_locks() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        let lock = work.join("clones/demo/worktrees/demo-1/index.lock");
        std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
        std::fs::write(&lock, "").unwrap();
        let host = host_file(&root);

        // Held lock is ok (active), never recommended for cleanup.
        let held = StubHealthTree::with_lock_state(GitLockState::Held);
        let (code, out, err) = run_stub_health(&held, &host, &["tree", "health", "--json"], "");
        assert_eq!((code, err.as_str()), (0, ""), "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        let locks = &v["checks"][3];
        assert_eq!(locks["level"], "ok", "{v}");
        let detail = locks["detail"].as_str().unwrap();
        assert!(detail.contains("1 active git lock held"), "{detail}");
        assert!(locks.get("fix").is_none(), "{v}");

        // Unknown lock warns distinctly and tells operator to verify first.
        let unknown = StubHealthTree::with_lock_state(GitLockState::Unknown);
        let (code, out, err) = run_stub_health(&unknown, &host, &["tree", "health", "--json"], "");
        assert_eq!((code, err.as_str()), (0, ""), "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        let locks = &v["checks"][3];
        assert_eq!(locks["level"], "warn", "{v}");
        let detail = locks["detail"].as_str().unwrap();
        assert!(detail.contains("1 lock/workspace finding:"), "{detail}");
        assert!(detail.contains("(status unknown)"), "{detail}");
        assert!(!detail.contains("stale lock"), "{detail}");
        let fix = locks["fix"].as_str().unwrap();
        assert!(fix.contains("verify"), "{fix}");

        // Stale lock warns as stale and leaves file untouched.
        let stale = StubHealthTree::with_lock_state(GitLockState::Stale);
        let (code, out, err) = run_stub_health(&stale, &host, &["tree", "health", "--json"], "");
        assert_eq!((code, err.as_str()), (0, ""), "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        let locks = &v["checks"][3];
        assert_eq!(locks["level"], "warn", "{v}");
        let detail = locks["detail"].as_str().unwrap();
        assert!(detail.contains("(stale)"), "{detail}");
        assert!(lock.exists());
    }

    #[test]
    fn health_checks_tree_tmp_scratch_and_does_not_follow_src_symlink() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        let scratch = work.join(".tasks/demo#1/demo#1/tmp/.tmpABC123");
        std::fs::create_dir_all(&scratch).unwrap();
        std::fs::write(scratch.join("salvage.index"), "").unwrap();

        // External checkout pointed to by `.main/demo/src` symlink must not be traversed.
        let external = root.join("external-checkout");
        std::fs::create_dir_all(external.join(".git")).unwrap();
        std::fs::write(external.join(".git/secret-outside.lock"), "").unwrap();
        std::fs::create_dir_all(work.join(".main/demo")).unwrap();
        symlink(&external, work.join(".main/demo/src")).unwrap();

        let host = host_file(&root);
        let stub = StubHealthTree::ok();
        let (code, out, err) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!((code, err.as_str()), (0, ""), "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        let locks = &v["checks"][3];
        assert_eq!(locks["level"], "warn", "{v}");
        let detail = locks["detail"].as_str().unwrap();
        let scratch_rel = ".tasks/demo#1/demo#1/tmp/.tmpABC123";
        assert!(detail.contains(scratch_rel), "{detail}");
        assert!(detail.contains(".main/demo/src (symlink)"), "{detail}");
        assert!(!detail.contains("secret-outside.lock"), "{detail}");
    }

    #[test]
    fn health_validates_clones_locks_names_and_companions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        let locks_dir = work.join("clones/.locks");
        std::fs::create_dir_all(&locks_dir).unwrap();
        let hash_ok = "a".repeat(64);
        let hash_no_owner = "b".repeat(64);
        let hash_no_lock = "c".repeat(64);
        let hash_repo = "d".repeat(64);

        // Valid persistent locks: paired turn lock+owner, normal repo lock, reserved repo lock.
        std::fs::write(locks_dir.join(format!("turn-{hash_ok}.lock")), "").unwrap();
        std::fs::write(locks_dir.join(format!("turn-{hash_ok}.owner")), "").unwrap();
        std::fs::write(locks_dir.join("demo.lock"), "").unwrap();
        std::fs::write(locks_dir.join("demo.lock.lock"), "").unwrap();
        std::fs::write(locks_dir.join(format!(".turn-{hash_repo}.lock")), "").unwrap();

        let host = host_file(&root);
        let stub = StubHealthTree::ok();
        let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!(code, 0, "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["checks"][3]["level"], "ok", "{v}");

        // Orphan owner, missing companions, and invalid dot-lock must all warn.
        std::fs::write(locks_dir.join("orphan.owner"), "").unwrap();
        std::fs::write(locks_dir.join(format!("turn-{hash_no_owner}.lock")), "").unwrap();
        std::fs::write(locks_dir.join(format!("turn-{hash_no_lock}.owner")), "").unwrap();
        std::fs::write(locks_dir.join(".hidden.lock"), "").unwrap();

        let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!(code, 0, "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        let locks = &v["checks"][3];
        assert_eq!(locks["level"], "warn", "{v}");
        let detail = locks["detail"].as_str().unwrap();
        assert!(detail.contains("4 lock/workspace findings:"), "{detail}");
        assert!(detail.contains("clones/.locks/orphan.owner"), "{detail}");
        assert!(detail.contains("missing .owner companion"), "{detail}");
        assert!(detail.contains("missing .lock companion"), "{detail}");
        assert!(detail.contains("clones/.locks/.hidden.lock"), "{detail}");

        // On a case-sensitive filesystem, lowercase .lock + uppercase .owner are NOT a valid pair.
        let lower_lock = locks_dir.join(format!("turn-{}.lock", "e".repeat(64)));
        let upper_owner = locks_dir.join(format!("turn-{}.owner", "E".repeat(64)));
        std::fs::write(&lower_lock, "").unwrap();
        std::fs::write(&upper_owner, "").unwrap();
        let lower_owner = locks_dir.join(format!("turn-{}.owner", "e".repeat(64)));
        let case_sensitive = !lower_owner.exists();
        if case_sensitive {
            let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
            assert_eq!(code, 0, "{out}");
            let v: Value = serde_json::from_str(&out).unwrap();
            let detail = v["checks"][3]["detail"].as_str().unwrap();
            assert!(detail.contains("6 lock/workspace findings:"), "{detail}");
        }
    }

    #[test]
    fn health_handles_repo_named_with_lock_suffix_and_deep_ref_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        std::fs::create_dir_all(work.join("clones/demo.lock/refs/heads")).unwrap();
        let clone_head = work.join("clones/demo.lock/HEAD");
        std::fs::write(&clone_head, "ref: refs/heads/main\n").unwrap();
        std::fs::create_dir_all(work.join(".main/demo.lock/src/.git")).unwrap();
        let main_head = work.join(".main/demo.lock/src/.git/HEAD");
        std::fs::write(&main_head, "ref: refs/heads/main\n").unwrap();
        let host = host_file(&root);
        let stub = StubHealthTree::ok();

        // Clean repo named `demo.lock` must not be flagged as a stale lock.
        let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!(code, 0, "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["checks"][3]["level"], "ok", "{v}");

        // Deep ref lock inside `demo.lock` clone (> old depth 8) is found.
        let deep_rel = "clones/demo.lock/refs/heads/a/b/c/d/e/f/g/topic.lock";
        let deep = work.join(deep_rel);
        std::fs::create_dir_all(deep.parent().unwrap()).unwrap();
        std::fs::write(&deep, "").unwrap();
        let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!(code, 0, "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["checks"][3]["level"], "warn", "{v}");
        let detail = v["checks"][3]["detail"].as_str().unwrap();
        assert!(detail.contains(deep_rel), "{detail}");
        std::fs::remove_file(&deep).unwrap();

        // Exceeding HEALTH_MAX_GIT_DEPTH reports incomplete scan coverage instead of silent ok.
        let mut too_deep = work.join("clones/demo.lock/refs/heads");
        for i in 0..=HEALTH_MAX_GIT_DEPTH {
            too_deep.push(format!("d{i}"));
        }
        std::fs::create_dir_all(&too_deep).unwrap();
        let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!(code, 0, "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["checks"][3]["level"], "warn", "{v}");
        let detail = v["checks"][3]["detail"].as_str().unwrap();
        assert!(detail.contains("scan depth limit reached"), "{detail}");
    }

    #[test]
    fn health_warns_on_symlink_work_root_with_trailing_slash_or_dot() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let real = root.join("real-work");
        std::fs::create_dir(&real).unwrap();
        let link = root.join("link-work");
        symlink(&real, &link).unwrap();
        let host = root.join("host.toml");
        let stub = StubHealthTree::ok();

        for suffix in ["/", "/.", "/./"] {
            let configured = format!("{}{suffix}", link.display());
            std::fs::write(
                &host,
                format!(
                    "[tree]\nhost='host-a'\nwork_root='{configured}'\n\
                     clone_url='{}/{{repo}}.git'\n",
                    root.display()
                ),
            )
            .unwrap();
            let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
            assert_eq!(code, 0, "{suffix}: {out}");
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["checks"][1]["level"], "warn", "{suffix}: {v}");
            let detail = v["checks"][1]["detail"].as_str().unwrap();
            assert!(detail.contains("symlink to"), "{suffix}: {detail}");
        }
    }

    #[test]
    fn health_rejects_overlong_branch_prefix_and_preparse_request_without_reading_stdin() {
        struct NeverRead;
        impl std::io::Read for NeverRead {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                panic!("stdin must not be read for health --request");
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        std::fs::create_dir(&work).unwrap();
        let host = root.join("host.toml");
        let stub = StubHealthTree::ok();

        // 195-byte prefix exceeds 255-byte limit with 19-digit issue + 40-byte slug; 194 passes.
        for (len, expected_level) in [(247, "fail"), (195, "fail"), (194, "ok")] {
            let prefix = "a".repeat(len);
            std::fs::write(
                &host,
                format!(
                    "[tree]\nhost='host-a'\nwork_root='{}'\nclone_url='{}/{{repo}}.git'\n\
                     branch_prefix='{prefix}'\n",
                    work.display(),
                    root.display()
                ),
            )
            .unwrap();
            let (code, out, _) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
            let expected_code = if expected_level == "ok" {
                0
            } else {
                hgl_ai_kit::command::EXIT_FAIL
            };
            assert_eq!(code, expected_code, "len={len}: {out}");
            let v: Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["checks"][0]["level"], expected_level, "len={len}: {v}");
        }

        // Pre-parse rejection never touches stdin and returns EXIT_USAGE (2).
        for raw in [
            &["tree", "health", "--request", "-"][..],
            &["tree", "health", "--json", "--request=-"][..],
            &["health", "--request", "-"][..],
            &["health", "extra"][..],
        ] {
            let args: Vec<String> = raw.iter().map(|s| (*s).to_owned()).collect();
            let (mut out, mut err) = (Vec::new(), Vec::new());
            let code = run_args(
                &args,
                hgl_ai_kit::command::parse,
                &mut NeverRead,
                &mut out,
                &mut err,
            );
            assert_eq!(code, hgl_ai_kit::command::EXIT_USAGE, "{raw:?}");
            assert!(out.is_empty(), "{raw:?}");
            let err_str = String::from_utf8(err).unwrap();
            assert!(err_str.contains(HEALTH_USAGE), "{raw:?}: {err_str}");
        }
    }

    #[test]
    fn proc_lock_scan_handles_visibility_denials_partial_reads_and_matches() {
        // procfs mountinfo parsing for hidepid visibility.
        let open_proc = "21 1 0:20 / /proc rw,nosuid,nodev,noexec,relatime - proc proc rw\n";
        assert!(proc_mount_unrestricted(open_proc));
        let zero_proc = "21 1 0:20 / /proc rw - proc proc rw,hidepid=0\n";
        assert!(proc_mount_unrestricted(zero_proc));
        let off_proc = "21 1 0:20 / /proc rw - proc proc rw,hidepid=off\n";
        assert!(proc_mount_unrestricted(off_proc));
        for restricted in [
            "21 1 0:20 / /proc rw - proc proc rw,hidepid=1\n",
            "21 1 0:20 / /proc rw - proc proc rw,hidepid=2\n",
            "21 1 0:20 / /proc rw - proc proc rw,hidepid=invisible\n",
            "21 1 0:20 / /proc rw - proc proc rw,hidepid=noaccess\n",
            "21 1 0:20 / /proc rw - proc proc rw,hidepid=ptraceable\n",
            "21 1 0:20 / /proc rw - proc proc rw,hidepid=4\n",
            "21 1 0:20 / /other rw - proc proc rw\n",
            "",
        ] {
            assert!(!proc_mount_unrestricted(restricted), "{restricted:?}");
        }
        // Stacked /proc mounts: topmost (last) mount wins.
        let hide = "22 21 0:21 / /proc rw - proc proc rw,hidepid=2\n";
        let stacked = format!("{open_proc}{hide}");
        assert!(!proc_mount_unrestricted(&stacked));

        let temp = tempfile::tempdir().unwrap();
        let proc = temp.path();
        for pid in ["10", "20", "30"] {
            std::fs::create_dir(proc.join(pid)).unwrap();
            std::fs::write(proc.join(pid).join("status"), "Threads:\t1\n").unwrap();
        }
        let target = (7, 42);
        let denied = || std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let gone = || std::io::Error::from(std::io::ErrorKind::NotFound);
        let empty = |_: &Path| Ok((vec![], false));

        // A single-threaded zombie with a non-UTF-8 name cannot hide a holder.
        std::fs::write(
            proc.join("20/status"),
            b"Name:\tworker\xff\nState:\tZ (zombie)\nThreads:\t1\n",
        )
        .unwrap();
        // All readable, own PID listed, no match -> Stale.
        let state = scan_proc_lock(proc, target, 10, true, empty, |_| Ok((1, 1)));
        assert_eq!(state, GitLockState::Stale);
        assert!(!held_open_or_age(state, Some(std::time::Duration::ZERO)));

        // Own PID missing from /proc -> Unknown.
        let state = scan_proc_lock(proc, target, 99, true, empty, |_| Ok((1, 1)));
        assert_eq!(state, GitLockState::Unknown);

        // Vanished process with all others readable -> Stale.
        let state = scan_proc_lock(
            proc,
            target,
            10,
            true,
            |d| {
                if d.parent().unwrap().ends_with("20") {
                    std::fs::remove_dir_all(proc.join("20")).unwrap();
                    Err(gone())
                } else {
                    Ok((vec![], false))
                }
            },
            |_| Ok((1, 1)),
        );
        assert_eq!(state, GitLockState::Stale);
        std::fs::create_dir(proc.join("20")).unwrap();
        std::fs::write(proc.join("20/status"), "Threads:\t1\n").unwrap();

        // Denied fd directory with no match -> Unknown (never Stale).
        let state = scan_proc_lock(
            proc,
            target,
            10,
            true,
            |d| {
                if d.parent().unwrap().ends_with("10") {
                    Err(denied())
                } else {
                    Ok((vec![], false))
                }
            },
            |_| Ok((1, 1)),
        );
        assert_eq!(state, GitLockState::Unknown);
        assert!(held_open_or_age(
            state,
            Some(GIT_LOCK_AGE_GUARD - std::time::Duration::from_secs(1))
        ));
        assert!(!held_open_or_age(state, Some(GIT_LOCK_AGE_GUARD)));

        // Partial fd iteration error: earlier matching fd still wins (Held),
        // while non-matching partial listing returns Unknown.
        let state = scan_proc_lock(
            proc,
            target,
            10,
            true,
            |d| Ok((vec![d.join("5")], true)),
            |fd| {
                if fd.ends_with("5") {
                    Ok(target)
                } else {
                    Ok((1, 1))
                }
            },
        );
        assert_eq!(state, GitLockState::Held);
        let state = scan_proc_lock(
            proc,
            target,
            10,
            true,
            |d| Ok((vec![d.join("5")], true)),
            |_| Ok((1, 1)),
        );
        assert_eq!(state, GitLockState::Unknown);

        // Denied fd metadata with no match -> Unknown.
        let state = scan_proc_lock(
            proc,
            target,
            10,
            true,
            |d| Ok((vec![d.join("3")], false)),
            |fd| {
                if fd.parent().unwrap().parent().unwrap().ends_with("20") {
                    Err(denied())
                } else {
                    Ok((1, 1))
                }
            },
        );
        assert_eq!(state, GitLockState::Unknown);

        // Positive inode match wins even when another process's fd dir is denied.
        let state = scan_proc_lock(
            proc,
            target,
            10,
            true,
            |d| {
                let p = d.parent().unwrap();
                if p.ends_with("10") {
                    Err(denied())
                } else if p.ends_with("30") {
                    Ok((vec![d.join("5")], false))
                } else {
                    Ok((vec![], false))
                }
            },
            |fd| {
                if fd.ends_with("5") {
                    Ok(target)
                } else {
                    Ok((1, 1))
                }
            },
        );
        assert_eq!(state, GitLockState::Held);
        assert!(held_open_or_age(state, Some(GIT_LOCK_AGE_GUARD * 2)));

        // Restricted visibility (e.g. hidepid=2 or non-host PID namespace):
        // Unknown on no match, Held on positive match.
        let state = scan_proc_lock(proc, target, 10, false, empty, |_| Ok((1, 1)));
        assert_eq!(state, GitLockState::Unknown);
        let state = scan_proc_lock(
            proc,
            target,
            10,
            false,
            |d| Ok((vec![d.join("5")], false)),
            |_| Ok(target),
        );
        assert_eq!(state, GitLockState::Held);
    }

    #[test]
    fn proc_lock_scan_is_incomplete_when_leader_fds_are_unavailable_with_workers() {
        let temp = tempfile::tempdir().unwrap();
        let proc = temp.path();
        for (pid, threads) in [("10", 1), ("20", 2)] {
            std::fs::create_dir(proc.join(pid)).unwrap();
            std::fs::write(
                proc.join(pid).join("status"),
                format!("Threads:\t{threads}\n"),
            )
            .unwrap();
        }

        for missing in [false, true] {
            let state = scan_proc_lock(
                proc,
                (7, 42),
                10,
                true,
                |dir| {
                    if missing && dir.ends_with("20/fd") {
                        return Err(std::io::ErrorKind::NotFound.into());
                    }
                    Ok((vec![], false))
                },
                |_| Ok((1, 1)),
            );
            assert_eq!(state, GitLockState::Unknown);
            assert!(held_open_or_age(state, Some(std::time::Duration::ZERO)));
        }
    }

    #[test]
    fn health_reports_symlink_and_directory_git_locks_as_unexpected_not_stale() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let work = root.join("work");
        let clone_dir = work.join("clones/demo");
        std::fs::create_dir_all(clone_dir.join("refs/heads/main.lock")).unwrap();
        std::fs::create_dir_all(clone_dir.join("index.lock")).unwrap();
        std::fs::create_dir_all(clone_dir.join("worktrees/demo.lock")).unwrap();
        let target = root.join("outside-file");
        std::fs::write(&target, "").unwrap();
        symlink(&target, clone_dir.join("HEAD.lock")).unwrap();
        let host = host_file(&root);

        let stub = StubHealthTree::ok();
        let (code, out, err) = run_stub_health(&stub, &host, &["tree", "health", "--json"], "");
        assert_eq!((code, err.as_str()), (0, ""), "{out}");
        let v: Value = serde_json::from_str(&out).unwrap();
        let locks = &v["checks"][3];
        assert_eq!(locks["level"], "warn", "{v}");
        let detail = locks["detail"].as_str().unwrap();
        let head_want = "clones/demo/HEAD.lock (unexpected symlink)";
        let idx_want = "clones/demo/index.lock (unexpected directory)";
        let ref_want = "clones/demo/refs/heads/main.lock (unexpected directory)";
        assert!(detail.contains("3 lock/workspace findings:"), "{detail}");
        assert!(detail.contains(head_want), "{detail}");
        assert!(detail.contains(idx_want), "{detail}");
        assert!(detail.contains(ref_want), "{detail}");
        assert!(!detail.contains("worktrees/demo.lock"), "{detail}");
        assert!(!detail.contains("(stale)"), "{detail}");
        let fix = locks["fix"].as_str().unwrap();
        assert!(fix.contains("verify"), "{fix}");
    }

    #[test]
    fn set_branch_in_use_names_the_holder_without_redaction() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let host = host_file(&root);
        let work = root.join("work");
        let repo = format!("AKIA{}", "0".repeat(16));
        let key = format!("host-a={repo}=12");
        let dir = work.join(format!(".tasks/{repo}#12/{repo}#12"));
        std::fs::create_dir_all(&dir).unwrap();

        let holder = json!({
            "kind": "turn",
            "seat": {
                "kind": "worker",
                "role": "review",
                "repo": repo,
                "issue": 12
            },
            "turn": format!("20270102T101400Z-host-a-review-{repo}-12-1-1")
        });
        std::fs::write(dir.join("user.json"), holder.to_string()).unwrap();

        let other_turn = json!({
            "kind": "turn",
            "seat": {
                "kind": "worker",
                "role": "impl",
                "repo": repo,
                "issue": 12
            },
            "turn": format!("20270102T101500Z-host-a-impl-{repo}-12-1-2")
        });

        // Direct CLI form and request form (with omitted or different user) all return `in-use` + `holder`.
        for (args, req) in [
            (
                &["tree", "set-branch", key.as_str(), "v3/q12-task"][..],
                None,
            ),
            (
                &["tree", "set-branch"][..],
                Some(json!({"key": key, "branch": "v3/q12-task"})),
            ),
            (
                &["tree", "set-branch"][..],
                Some(json!({"key": key, "branch": "v3/q12-task", "user": other_turn})),
            ),
        ] {
            let refused = run_err(&host, args, req);
            assert_eq!(refused["code"], "in-use", "{args:?}: {refused}");
            assert_eq!(refused["holder"], holder, "{args:?}: {refused}");
            let error = refused["error"].as_str().unwrap();
            assert!(!error.contains(&repo), "{error}");
            assert!(error.contains("[redacted]"), "{error}");
        }

        // When the place lock itself is held, tree does not state a holder.
        let remote = Remote {
            clone_url: format!("{}/{{repo}}.git", root.display()),
            branch_prefix: String::new(),
        };
        let layout = Layout::new(work.clone()).unwrap();
        let trees = Trees::with(layout, "host-a", &remote, Git::default());
        let place = Place::parse(&trees, &key).unwrap();
        let lock_path = lock::FileLock::try_turn(&work, &place.root)
            .unwrap()
            .unwrap()
            .path()
            .to_owned();
        let lock_file = std::fs::File::options()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        lock_file.try_lock().unwrap();
        let locked = run_err(
            &host,
            &["tree", "set-branch"],
            Some(json!({"key": key, "branch": "v3/q12-task", "user": holder})),
        );
        assert_eq!(locked["code"], "in-use");
        assert!(locked.get("holder").is_none(), "{locked}");
        drop(lock_file);
    }

    #[test]
    fn set_branch_and_reopen_validate_cli_and_requests() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let host = host_file(&root);

        // Usage errors (exit 2) for set-branch and reopen.
        for (args, request) in [
            (&["tree", "set-branch"][..], None),
            (&["tree", "set-branch", "host-a=demo=12"][..], None),
            (
                &["tree", "set-branch", "host-a=demo=12", "v3/q12-task"][..],
                Some(json!({"key": "host-a=demo=12", "branch": "v3/q12-task"})),
            ),
            (
                &["tree", "set-branch", "--unknown", "v3/q12-task"][..],
                None,
            ),
            (
                &["tree", "reopen", "host-a=demo=12", "--reason", "again"][..],
                Some(json!({})),
            ),
            (
                &[
                    "tree",
                    "reopen",
                    "host-a=demo=12",
                    "--branch",
                    "v3/q12-task",
                ][..],
                None,
            ),
        ] {
            let ctx = Ctx {
                host_file: Some(host.clone()),
                json: true,
                args: args.iter().map(|a| (*a).to_owned()).collect(),
                request,
                ..Ctx::default()
            };
            let err = Tree.run(&ctx).unwrap_err();
            assert!(err.is::<Usage>(), "{args:?}: expected Usage, got {err:?}");
        }

        // Request-file bad-request cases for set-branch.
        for bad_req in [
            Value::Null,
            json!({"branch": "v3/q12-task"}),
            json!({"key": "host-a=demo=12"}),
            json!({"key": "host-a=demo=12", "branch": ""}),
            json!({"key": "host-a=demo=12", "branch": "-bad"}),
            json!({"key": "host-a=demo=12", "branch": "v3/q12-task", "user": null}),
            json!({
                "key": "host-a=demo=12",
                "branch": "v3/q12-task",
                "user": {
                    "kind": "turn",
                    "seat": {"kind": "worker", "role": "impl", "repo": "demo", "issue": 12}
                }
            }),
        ] {
            let refused = run_err(&host, &["tree", "set-branch"], Some(bad_req.clone()));
            assert_eq!(refused["code"], "bad-request", "{bad_req}: {refused}");
        }

        // Invalid --branch on reopen returns bad-request before checking removed state.
        for bad_branch in ["", "-bad", "a..b", "HEAD"] {
            let refused = run_err(
                &host,
                &[
                    "tree",
                    "reopen",
                    "host-a=demo=12",
                    "--reason",
                    "again",
                    "--branch",
                    bad_branch,
                ],
                None,
            );
            assert_eq!(refused["code"], "bad-request", "{bad_branch:?}: {refused}");
        }
    }
}
