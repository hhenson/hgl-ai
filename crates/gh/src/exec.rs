//! Running `gh`. The trait is the only effect the GitHub logic has; [`ReadOnly`] wraps any
//! runner so that a dry run cannot change GitHub.

use std::future::Future;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{Error, Result};

mod conditional;
pub use conditional::Etags;
mod controller_merge;
pub use controller_merge::{LandingWrite, MergeRequest};

/// What one `gh` run returned.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Output {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

/// Runs `gh` with arguments and optional standard input.
pub trait Gh: Sync {
    /// Publish a create-only tag using the same authenticated owner as the API calls.
    fn push_release_tag(
        &self,
        _full: &str,
        _tag: &str,
        _commit: &str,
        _main: &str,
        _guard: crate::guard::Guard<'_>,
    ) -> impl Future<Output = Result<()>> + Send {
        async { Err(crate::invalid("this runner cannot publish release tags")) }
    }

    fn git_read_token(&self) -> Option<&str> {
        None
    }
    /// Whether this runner permits a Git branch write. Read-only wrappers and
    /// unrecognised runners fail closed.
    fn git_write_token(&self) -> Result<Option<&str>> {
        Err(crate::invalid("git branch write is not permitted"))
    }

    fn exec(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
    ) -> impl Future<Output = Result<Output>> + Send;

    /// Run `gh` with an explicit private role credential override when `Some`,
    /// falling back to the executor's own credential when `None`.
    fn exec_with_token(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
        _token: Option<&str>,
    ) -> impl Future<Output = Result<Output>> + Send {
        self.exec(args, stdin)
    }

    /// Only a runner with an explicit controller transport may approve or merge.
    fn landing_write(
        &self,
        _request: &MergeRequest,
        _write: LandingWrite,
    ) -> impl Future<Output = Result<Output>> + Send {
        async { Err(crate::invalid("landing writes are not permitted")) }
    }

    /// Read a GitHub API endpoint, limiting the bytes captured and omitting diagnostics.
    /// A missing first page reports a missing resource. A missing continuation fails the read.
    fn read_bounded(
        &self,
        path: &str,
        paginate: bool,
        max: usize,
    ) -> impl Future<Output = Result<String>> + Send {
        async move {
            if !paginate {
                return self.read_bounded_page(path, false, max).await;
            }
            let mut text = String::new();
            let mut remaining = max;
            let mut next = path.to_owned();
            for page_index in 0..MAX_PAGES {
                let page = self
                    .read_bounded_page(&next, true, remaining)
                    .await
                    .map_err(|error| match error {
                        Error::BoundedReadNotFound if page_index > 0 => {
                            crate::invalid("missing continuation of bounded GitHub response")
                        }
                        error => error,
                    })?;
                remaining = remaining
                    .checked_sub(page.len())
                    .ok_or(Error::ResponseTooLarge)?;
                let (headers, body) = split_included(&page);
                if body.trim().is_empty() {
                    return Err(crate::invalid("empty bounded GitHub page"));
                }
                text.push_str(body);
                let Some(url) = headers.and_then(next_link) else {
                    return Ok(text);
                };
                if origin_of(&url) != Some(API_ORIGIN) {
                    return Err(crate::invalid(
                        "invalid next page for bounded GitHub response",
                    ));
                }
                next = url;
            }
            Err(Error::ResponseTooLarge)
        }
    }

    /// One bounded GET. A landing guard checks its hold and lease before each page.
    fn read_bounded_page(
        &self,
        path: &str,
        include_headers: bool,
        max: usize,
    ) -> impl Future<Output = Result<String>> + Send {
        self.read_bounded_page_with_token(path, include_headers, max, None)
    }

    /// One bounded GET using an explicit private role credential override when `Some`.
    fn read_bounded_page_with_token(
        &self,
        path: &str,
        include_headers: bool,
        max: usize,
        token: Option<&str>,
    ) -> impl Future<Output = Result<String>> + Send {
        async move {
            let out = self
                .exec_with_token(read_args(path, include_headers), None, token)
                .await
                .map_err(crate::redacted_gh_error(
                    "could not read bounded GitHub response",
                ))?;
            if !out.ok {
                return Err(bounded_read_error(
                    out.stderr.as_bytes(),
                    out.stdout.as_bytes(),
                ));
            }
            if out.stdout.len() > max {
                return Err(Error::ResponseTooLarge);
            }
            Ok(out.stdout)
        }
    }
}

fn bounded_read_error(stderr: &[u8], stdout: &[u8]) -> Error {
    const MESSAGE: &str = "could not read bounded GitHub response";
    #[derive(serde::Deserialize)]
    struct Diagnostic<'a> {
        message: &'a str,
    }
    let stderr = String::from_utf8_lossy(&stderr[..stderr.len().min(4096)]);
    let from_body = || {
        stdout.len() <= 4096
            && serde_json::from_slice::<Diagnostic>(stdout)
                .is_ok_and(|d| is_rate_limit_text(d.message))
    };
    if is_rate_limit_text(&stderr) || from_body() {
        Error::RateLimited(MESSAGE.into())
    } else if http_status(&stderr) == Some(404) {
        Error::BoundedReadNotFound
    } else {
        crate::invalid(MESSAGE)
    }
}

fn read_args(path: &str, include_headers: bool) -> Vec<String> {
    let host = match url_host(path) {
        None | Some("api.github.com") => "github.com",
        Some(other) => other,
    };
    let mut args = s(&["api", "--method", "GET", "--hostname", host]);
    if include_headers {
        args.push("--include".into());
    }
    args.extend(s(&["--", path]));
    args
}

/// Who is launching `gh`. Operator commands let `gh` resolve its own keyring login.
#[derive(Debug, Clone, Copy)]
pub enum GhLaunch {
    Operator,
    /// Release operations address the same host as their authenticated identity checks.
    Release,
    Unattended,
}

impl GhLaunch {
    fn command(
        self,
        program: &str,
        has_probe_credential: impl FnOnce() -> bool,
    ) -> Result<std::process::Command> {
        match self {
            Self::Operator | Self::Release => {
                let mut cmd = std::process::Command::new(program);
                cmd.stdin(Stdio::null());
                Ok(cmd)
            }
            Self::Unattended if has_probe_credential() => {
                hgl_ai_usage::unattended::command(program)
                    .map_err(|_| crate::invalid("cannot prepare GitHub CLI"))
            }
            Self::Unattended => Err(Error::Auth("not signed in".into())),
        }
    }
}

/// The real `gh` from `PATH`, each run bounded in time (the scripts used `timeout 60`).
#[derive(Debug, Clone)]
pub struct GhCli {
    pub launch: GhLaunch,
    pub program: String,
    pub timeout: Duration,
    /// `GH_TOKEN` for every run (`[github] token_file`), else `gh`'s own sign-in.
    pub token: Option<String>,
    /// Path only. The controller credential is never cached on the runner.
    pub merge_token_file: Option<String>,
    /// Answers kept for conditional reads (hgl-ai#753), shared by clones of this runner.
    pub etags: std::sync::Arc<conditional::Etags>,
}

impl Default for GhCli {
    fn default() -> Self {
        GhCli {
            launch: GhLaunch::Unattended,
            program: "gh".into(),
            timeout: Duration::from_secs(90),
            token: None,
            merge_token_file: None,
            etags: Default::default(),
        }
    }
}

impl GhCli {
    fn command(&self) -> Result<tokio::process::Command> {
        let mut cmd = tokio::process::Command::from(self.launch.command(&self.program, || {
            self.token.is_some() || hgl_ai_usage::auth::ProbeCredentials::from_env().github()
        })?);
        if let Some(token) = &self.token {
            cmd.env("GH_TOKEN", token);
        }
        cmd.kill_on_drop(true);
        Ok(cmd)
    }

    /// With the token in `path` (trimmed), refused when group or others can read it.
    pub fn with_token_file(mut self, path: &std::path::Path) -> Result<Self> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let m = std::fs::metadata(path)
                .map_err(|e| Error::Auth(format!("{}: {e}", path.display())))?
                .permissions()
                .mode();
            if m & 0o077 != 0 {
                return Err(Error::Auth(format!(
                    "{}: mode {:o} is open to group or others; a token needs 0600",
                    path.display(),
                    m & 0o777
                )));
            }
        }
        let t = std::fs::read_to_string(path)
            .map_err(|e| Error::Auth(format!("{}: {e}", path.display())))?;
        let t = t.trim();
        if t.is_empty() {
            return Err(Error::Auth(format!("{} is empty", path.display())));
        }
        self.token = Some(t.to_string());
        // An answer is the credential's own; a new credential starts without any.
        self.etags = Default::default();
        Ok(self)
    }
}

impl Gh for GhCli {
    async fn push_release_tag(
        &self,
        full: &str,
        tag: &str,
        commit: &str,
        main: &str,
        guard: crate::guard::Guard<'_>,
    ) -> Result<()> {
        crate::bump::push_owner_tag(self, full, tag, commit, main, guard).await
    }

    async fn landing_write(&self, request: &MergeRequest, write: LandingWrite) -> Result<Output> {
        controller_merge::submit(self, request, write).await
    }

    fn git_read_token(&self) -> Option<&str> {
        self.token.as_deref()
    }
    fn git_write_token(&self) -> Result<Option<&str>> {
        Ok(self.token.as_deref())
    }

    async fn read_bounded_page(
        &self,
        path: &str,
        include_headers: bool,
        max: usize,
    ) -> Result<String> {
        self.read_bounded_page_with_token(path, include_headers, max, None)
            .await
    }

    async fn read_bounded_page_with_token(
        &self,
        path: &str,
        include_headers: bool,
        max: usize,
        token: Option<&str>,
    ) -> Result<String> {
        let scoped;
        let cli = match token {
            Some(tok) => {
                let mut cloned = self.clone();
                cloned.token = Some(tok.to_owned());
                scoped = cloned;
                &scoped
            }
            None => self,
        };
        let args = read_args(path, include_headers);
        // The headers a conditional run asks for are not the caller's bytes.
        let settled = match cli.conditional_get(&args) {
            Some(get) => {
                cli.conditional(&args, get, Some(max + HEADER_ALLOWANCE))
                    .await?
            }
            // Not a plain GET (an empty or multi-line path, GraphQL) or no fixed credential.
            None => {
                let out = match cli.run_bounded(&args, max).await {
                    Ok(out) => out,
                    Err(e) => {
                        meter::record(&args, meter::Outcome::Failed);
                        return Err(e);
                    }
                };
                meter::record(&args, outcome_of(&out));
                out
            }
        };
        if !settled.ok {
            return Err(bounded_read_error(
                settled.stderr.as_bytes(),
                settled.stdout.as_bytes(),
            ));
        }
        if settled.stdout.len() > max {
            return Err(Error::ResponseTooLarge);
        }
        Ok(settled.stdout)
    }

    async fn exec_with_token(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
        token: Option<&str>,
    ) -> Result<Output> {
        if let Some(tok) = token {
            let mut scoped = self.clone();
            scoped.token = Some(tok.to_owned());
            return scoped.exec(args, stdin).await;
        }
        self.exec(args, stdin).await
    }

    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<Output> {
        let get = if stdin.is_none() {
            self.conditional_get(&args)
        } else {
            None
        };
        let Some(get) = get else {
            let out = self.run(args.clone(), stdin).await;
            meter::record(
                &args,
                match &out {
                    Ok(o) => outcome_of(o),
                    Err(_) => meter::Outcome::Failed,
                },
            );
            return out;
        };
        self.conditional(&args, get, None).await
    }
}

fn outcome_of(out: &Output) -> meter::Outcome {
    if out.ok {
        meter::Outcome::Ok
    } else {
        meter::Outcome::Failed
    }
}

/// What the headers of a conditional read may add to a bounded read's bytes.
const HEADER_ALLOWANCE: usize = 16 * 1024;

use crate::meter;

impl GhCli {
    /// `args` as a conditional read under this runner's credential and origin, if it is one.
    ///
    /// Only a read of the body alone: a caller that asks for the headers is following pages,
    /// and a `304` does not say whether the pages it links changed. Nor one without a token
    /// of its own (see [`conditional::scope_of`]). It is sent to github.com whatever the
    /// environment says ([`conditional::request_args`]).
    ///
    /// Every such read is one `gh` run: a `304` is answered from what was held when the
    /// request was made and a refusal is the caller's to handle, so a landing guard's check
    /// before the call (`guard::Checked`) is the check before every run.
    fn conditional_get<'a>(&self, args: &'a [String]) -> Option<conditional::PlainGet<'a>> {
        let mut get = conditional::plain_get(args).filter(|g| !g.include)?;
        get.scope = conditional::scope_of(self.token.as_deref())?;
        Some(get)
    }

    /// One run for [`Self::conditional`], counted as `args` when it fails to run.
    async fn attempt(
        &self,
        sent: Vec<String>,
        args: &[String],
        limit: Option<usize>,
    ) -> Result<Output> {
        let ran = match limit {
            Some(limit) => self.run_bounded(&sent, limit).await,
            None => self.run(sent, None).await,
        };
        if ran.is_err() {
            meter::record(args, meter::Outcome::Failed);
        }
        ran
    }

    /// A plain GET revalidated with the `ETag` held for it: one `gh` run, counted once.
    /// `limit` bounds its bytes.
    async fn conditional(
        &self,
        args: &[String],
        get: conditional::PlainGet<'_>,
        limit: Option<usize>,
    ) -> Result<Output> {
        use conditional::Settled;
        let held = self.etags.held(&get);
        let sent = conditional::request_args(args, held.as_ref().map(conditional::Held::etag));
        let ran = self.attempt(sent, args, limit).await?;
        let (out, outcome) = match self.etags.settle(&get, held.as_ref(), ran) {
            Settled::NotModified(o) => (o, meter::Outcome::NotModified),
            Settled::Fresh(o) => (o, meter::Outcome::Ok),
            Settled::Other(o) => {
                let outcome = outcome_of(&o);
                (o, outcome)
            }
        };
        meter::record(args, outcome);
        Ok(out)
    }

    /// One bounded run of `gh`: at most `limit` bytes of output.
    async fn run_bounded(&self, args: &[String], limit: usize) -> Result<Output> {
        let failed = || crate::invalid("could not read bounded GitHub response");
        let mut cmd = self.command()?;
        cmd.args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GH_PROMPT_DISABLED", "1")
            .env_remove("GH_DEBUG")
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|_| failed())?;
        let stdout = child.stdout.take().expect("piped");
        let diagnostics = child.stderr.take().expect("piped");
        tokio::time::timeout(self.timeout, async {
            let mut bytes = Vec::new();
            let mut stderr = Vec::new();
            tokio::try_join!(
                async { stdout.take(limit as u64 + 1).read_to_end(&mut bytes).await },
                async { diagnostics.take(4096).read_to_end(&mut stderr).await }
            )
            .map_err(|_| failed())?;
            if bytes.len() > limit {
                return Err(Error::ResponseTooLarge);
            }
            let ok = child.wait().await.map_err(|_| failed())?.success();
            // A refusal's body is classified whatever its bytes; an answer must be text.
            if ok && std::str::from_utf8(&bytes).is_err() {
                return Err(failed());
            }
            Ok(Output {
                ok,
                stdout: String::from_utf8_lossy(&bytes).into_owned(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            })
        })
        .await
        .map_err(|_| failed())?
    }

    /// One `gh` run, unconditionally.
    async fn run(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<Output> {
        let shown = args.join(" ");
        let mut cmd = self.command()?;
        if matches!(self.launch, GhLaunch::Release)
            && args.first().is_some_and(|a| a == "api")
            && !args.iter().any(|a| a == "--hostname")
        {
            cmd.args(["api", "--hostname", "github.com"])
                .args(&args[1..]);
        } else {
            cmd.args(&args);
        }
        cmd.stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .env("GH_PROMPT_DISABLED", "1")
            .env("NO_COLOR", "1")
            .kill_on_drop(true);
        if stdin.is_some() {
            cmd.stdin(Stdio::piped());
        }
        let mut child = cmd.spawn().map_err(|e| Error::Command {
            args: shown.clone(),
            msg: e.to_string(),
        })?;
        if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(&input).await.map_err(|e| Error::Command {
                args: shown.clone(),
                msg: e.to_string(),
            })?;
        }
        let out = tokio::time::timeout(self.timeout, child.wait_with_output())
            .await
            .map_err(|_| Error::Command {
                args: shown.clone(),
                msg: format!("no answer in {:?}", self.timeout),
            })?
            .map_err(|e| Error::Command {
                args: shown.clone(),
                msg: e.to_string(),
            })?;
        Ok(Output {
            ok: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        })
    }
}

/// Refuses every run that could change GitHub: `gh api` with a method other than `GET`
/// (a GraphQL query is allowed, a mutation is not) and every other subcommand except
/// downloads and `run view`.
#[derive(Debug, Clone)]
pub struct ReadOnly<G>(pub G);

fn is_graphql_endpoint(endpoint: &str) -> bool {
    if endpoint == "graphql" {
        return true;
    }
    let Some(origin) = origin_of(endpoint) else {
        return false;
    };
    let path = endpoint[origin.len()..]
        .split(['?', '#'])
        .next()
        .unwrap_or("");
    !path.contains("/repos/") && (path == "/graphql" || path.ends_with("/api/graphql"))
}

fn is_read_only_graphql_query(args: &[&str]) -> bool {
    let Some(query) = args.iter().find_map(|s| s.strip_prefix("query=")) else {
        return false;
    };
    let trimmed = query.trim_start();
    trimmed.starts_with("query ")
        || trimmed.starts_with("query(")
        || trimmed.starts_with("query{")
        || trimmed.starts_with('{')
}

/// Whether these `gh` arguments only read.
pub fn is_read_only(args: &[String]) -> bool {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.first() {
        Some(&"api") => {
            let mut method = None;
            let mut has_fields = false;
            let mut has_input = false;
            let mut i = 1;
            while i < a.len() {
                match a[i] {
                    "-X" | "--method" => {
                        method = a.get(i + 1).map(|m| m.to_ascii_uppercase());
                        i += 1;
                    }
                    "-f" | "-F" | "--field" | "--raw-field" => {
                        has_fields = true;
                        i += 1;
                    }
                    "--input" => {
                        has_fields = true;
                        has_input = true;
                        i += 1;
                    }
                    s if s.starts_with("--method=") => method = Some(s[9..].to_ascii_uppercase()),
                    s if s.starts_with("--input=") => {
                        has_fields = true;
                        has_input = true;
                    }
                    _ => {}
                }
                i += 1;
            }
            if matches!(method.as_deref(), None | Some("POST"))
                && !has_input
                && a.get(1)
                    .is_some_and(|endpoint| is_graphql_endpoint(endpoint))
            {
                return is_read_only_graphql_query(&a);
            }
            match method.as_deref() {
                Some("GET") => true,
                Some(_) => false,
                None => !has_fields,
            }
        }
        Some(&"auth") => a.get(1) == Some(&"status"),
        Some(&"run") => matches!(a.get(1), Some(&"download") | Some(&"view") | Some(&"list")),
        Some(&"release") => matches!(a.get(1), Some(&"download") | Some(&"view") | Some(&"list")),
        _ => false,
    }
}

impl<G: Gh> Gh for ReadOnly<G> {
    fn git_read_token(&self) -> Option<&str> {
        self.0.git_read_token()
    }
    async fn read_bounded_page(
        &self,
        path: &str,
        include_headers: bool,
        max: usize,
    ) -> Result<String> {
        self.0.read_bounded_page(path, include_headers, max).await
    }

    async fn read_bounded_page_with_token(
        &self,
        path: &str,
        include_headers: bool,
        max: usize,
        token: Option<&str>,
    ) -> Result<String> {
        self.0
            .read_bounded_page_with_token(path, include_headers, max, token)
            .await
    }

    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<Output> {
        self.exec_with_token(args, stdin, None).await
    }

    async fn exec_with_token(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
        token: Option<&str>,
    ) -> Result<Output> {
        if !is_read_only(&args) {
            return Err(Error::Invalid(format!(
                "dry run: refused `gh {}`",
                args.join(" ")
            )));
        }
        self.0.exec_with_token(args, stdin, token).await
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn first_lines(t: &str) -> String {
    t.lines()
        .filter(|l| !l.trim().is_empty())
        .take(3)
        .collect::<Vec<_>>()
        .join(" / ")
}

/// Whether a failed run's message is GitHub's rate limit (primary or secondary).
pub fn is_rate_limit_text(t: &str) -> bool {
    let t = t.to_ascii_lowercase();
    t.contains("rate limit") || t.contains("rate_limited") || t.contains("submitted too quickly")
}

/// Whether a failed run says the object does not exist (HTTP 404), as opposed to a failure
/// that a retry may cure (HTTP 5xx, a timeout, an unreadable answer).
pub fn is_not_found(e: &Error) -> bool {
    match e {
        Error::Command { msg, .. } => {
            let m = msg.to_ascii_lowercase();
            m.contains("http 404") || m.contains("not found")
        }
        _ => false,
    }
}

/// Whether a failed run's message says the credentials are missing or refused.
pub fn is_auth_text(t: &str) -> bool {
    let t = t.to_ascii_lowercase();
    t.contains("http 401") || t.contains("bad credentials") || t.contains("gh auth login")
}

/// Whether `gh auth status`'s own text refuses the credentials or names no sign-in. Its
/// "gh auth login" line is only a remediation hint: gh <= 2.39 appends it to a
/// quota-caused bad-token verdict too, so it must not skip the quota probe.
fn is_status_sign_in_failure(t: &str) -> bool {
    let t = t.to_ascii_lowercase();
    t.contains("http 401") || t.contains("bad credentials") || t.contains("not logged into")
}

/// The REST core allowance as the free `rate_limit` endpoint reports it.
#[derive(Debug, Clone, Copy)]
struct RestCore {
    remaining: u64,
    reset: Option<chrono::DateTime<chrono::Utc>>,
}

/// Ask the free `rate_limit` endpoint for the REST core allowance. It answers even when
/// the allowance is spent, so it tells a quota failure from a refused token.
async fn rest_core<G: Gh>(gh: &G) -> Result<RestCore> {
    let v: Value = get(gh, "rate_limit").await?;
    let core = v
        .pointer("/resources/core")
        .filter(|c| c.is_object())
        .ok_or_else(|| crate::invalid("the rate_limit response has no REST core allowance"))?;
    let remaining = core
        .get("remaining")
        .and_then(Value::as_u64)
        .ok_or_else(|| crate::invalid("the rate_limit response has no core remaining"))?;
    let reset = core
        .get("reset")
        .and_then(Value::as_i64)
        .and_then(|epoch| chrono::DateTime::from_timestamp(epoch, 0));
    Ok(RestCore { remaining, reset })
}

/// The error for a `gh auth status` failure that a rate limit caused: keep the rate-limit
/// diagnosis, and name the reset GitHub gave when the REST core allowance is the one spent.
fn rest_quota_error(core: Option<&RestCore>) -> Error {
    let Some(core) = core.filter(|c| c.remaining == 0) else {
        return Error::RateLimited("the sign-in check was rate limited".into());
    };
    match core.reset {
        Some(t) => Error::RateLimited(format!(
            "the REST quota is exhausted; resets at {}",
            t.format("%Y-%m-%dT%H:%M:%SZ")
        )),
        None => Error::RateLimited("the REST quota is exhausted".into()),
    }
}

/// Fail clearly unless `gh` runs and is signed in to github.com.
pub async fn check_auth<G: Gh>(gh: &G) -> Result<()> {
    let args = s(&["auth", "status", "--hostname", "github.com"]);
    let out = match gh.exec(args, None).await {
        Ok(o) => o,
        Err(e) => {
            return Err(Error::Auth(format!(
                "cannot run the GitHub CLI `gh` ({e}); install it and run `gh auth login`"
            )));
        }
    };
    if out.ok {
        return Ok(());
    }
    let not_signed_in = || {
        Error::Auth(
            "`gh` is not signed in to github.com for this user; run `gh auth login` or set GH_TOKEN"
                .into(),
        )
    };
    let diagnostics = format!("{}\n{}", out.stderr, out.stdout);
    // `gh auth status` proves the token with a REST request. A spent REST quota makes
    // GitHub refuse that request, and gh then reports a bad token without the rate-limit
    // text (older releases) or with it (later ones). Preserve a rate limit it names and
    // add the reset time from the free quota endpoint.
    if is_rate_limit_text(&diagnostics) {
        let core = rest_core(gh).await;
        return Err(rest_quota_error(core.as_ref().ok()));
    }
    // The output itself refuses the credentials or names no sign-in: no quota question to
    // ask. A lone "gh auth login" hint does not: gh <= 2.39 appends it to a quota-caused
    // bad-token verdict too, so the probe below must still classify that.
    if is_status_sign_in_failure(&diagnostics) {
        return Err(not_signed_in());
    }
    // Otherwise ask the free quota endpoint which failure it was: a spent REST quota is
    // the common way a valid token's check fails with no sign-in wording in the output.
    let core = rest_core(gh).await;
    match &core {
        Ok(core) if core.remaining == 0 => Err(rest_quota_error(Some(core))),
        Err(Error::RateLimited(_)) => Err(rest_quota_error(None)),
        _ => Err(not_signed_in()),
    }
}

/// Run and return standard output, failing on a non-zero exit.
pub async fn text<G: Gh>(gh: &G, args: Vec<String>) -> Result<String> {
    text_in(gh, args, None).await
}

async fn text_in<G: Gh>(gh: &G, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<String> {
    let shown = args.join(" ");
    let out = gh.exec(args, stdin).await?;
    if out.ok {
        return Ok(out.stdout);
    }
    Err(failure(shown, &out))
}

/// The HTTP status of GitHub's answer as `gh api` reports a failed run: its own wording,
/// `HTTP 409: ...` at the start of a line or `... (HTTP 409)` at its end, never a status
/// quoted inside a message. `None` when no line says one, or when the lines disagree
/// (`HTTP 503: upstream returned HTTP 404`: 503), as for EOF, a timeout or a run that did
/// not reach GitHub: no answer read.
pub fn http_status(stderr: &str) -> Option<u16> {
    let code = |t: &str| -> Option<u16> {
        let d = t.get(..3)?;
        (d.bytes().all(|c| c.is_ascii_digit())).then(|| d.parse().ok())?
    };
    let mut found: Option<u16> = None;
    for line in stderr.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let lead = line
            .strip_prefix("HTTP ")
            .filter(|r| r.as_bytes().get(3).is_none_or(|c| matches!(c, b':' | b' ')))
            .and_then(code);
        let tail = line
            .strip_suffix(')')
            .and_then(|l| l.len().checked_sub(9).map(|i| (l, i)))
            .and_then(|(l, i)| l.get(i..))
            .and_then(|t| t.strip_prefix("(HTTP "))
            .and_then(code);
        let here = match (lead, tail) {
            (Some(a), Some(b)) if a != b => return None,
            (a, b) => a.or(b),
        };
        match (found, here) {
            (Some(f), Some(h)) if f != h => return None,
            (None, h) => found = h,
            _ => {}
        }
    }
    found
}

/// The error for a failed run: a rate limit, refused credentials, or the command's message.
pub(crate) fn failure(shown: String, out: &Output) -> Error {
    let msg = first_lines(&format!("{}\n{}", out.stderr, out.stdout));
    // HTTP 429 is a rate limit whatever its message says (r5 on #241, round 2, finding 9).
    if is_rate_limit_text(&msg) || http_status(&out.stderr) == Some(429) {
        return Error::RateLimited(msg);
    }
    if is_auth_text(&msg) {
        return Error::Auth(format!(
            "`gh {shown}`: {msg}; run `gh auth login` or set GH_TOKEN"
        ));
    }
    Error::Command { args: shown, msg }
}

/// Parse a sequence of JSON values, as `gh api --paginate` prints them (`[..][..]`).
pub fn parse_stream(what: &str, text: &str) -> Result<Vec<Value>> {
    serde_json::Deserializer::from_str(text)
        .into_iter::<Value>()
        .collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|e| Error::Response {
            what: what.into(),
            msg: e.to_string(),
        })
}

/// Concatenate the arrays of a paginated list.
pub fn flatten(pages: Vec<Value>) -> Vec<Value> {
    pages
        .into_iter()
        .flat_map(|p| match p {
            Value::Array(v) => v,
            other => vec![other],
        })
        .collect()
}

/// `gh api PATH` (GET) as JSON.
pub async fn get<G: Gh>(gh: &G, path: &str) -> Result<Value> {
    let t = text(gh, s(&["api", path])).await?;
    serde_json::from_str(&t).map_err(|e| Error::Response {
        what: path.into(),
        msg: e.to_string(),
    })
}

/// `gh api PATH` (GET) as text with an `Accept` header, for diffs and raw files.
pub async fn get_raw<G: Gh>(gh: &G, path: &str, accept: &str) -> Result<String> {
    text(gh, s(&["api", path, "-H", &format!("Accept: {accept}")])).await
}

/// Every page of a paginated read (GET): every element of every page.
pub async fn get_list<G: Gh>(gh: &G, path: &str) -> Result<Vec<Value>> {
    Ok(flatten(get_pages(gh, path).await?))
}

/// The most pages one paginated read follows.
pub(crate) const MAX_PAGES: usize = 1000;

/// Every page of a paginated read (GET), each as returned: one `gh api --include` per page,
/// the next named by the answer's `Link` header, so a runner that checks before each call
/// ([`crate::guard::Checked`]) checks before each page (r5's finding 11 on #257). A next page
/// elsewhere than GitHub's API (or the first page's origin) is not followed.
pub async fn get_pages<G: Gh>(gh: &G, path: &str) -> Result<Vec<Value>> {
    let origin = origin_of(path).unwrap_or(API_ORIGIN).to_string();
    let mut pages = Vec::new();
    let mut next = Some(path.to_string());
    let mut asked = 0;
    while let Some(p) = next.take() {
        asked += 1;
        if asked > MAX_PAGES {
            return Err(Error::Response {
                what: path.into(),
                msg: format!("more than {MAX_PAGES} pages"),
            });
        }
        let t = text(gh, s(&["api", "--include", &p])).await?;
        let (headers, body) = split_included(&t);
        pages.extend(parse_stream(path, body)?);
        next = headers.and_then(next_link);
        // A next page that is not followed leaves the read incomplete: a failed read, never
        // the pages so far as the whole (r5's F11 at b8b0ef2b on #257).
        if let Some(n) = &next
            && origin_of(n) != Some(origin.as_str())
        {
            return Err(Error::Response {
                what: path.into(),
                msg: format!(
                    "the next page is elsewhere ({}); not followed",
                    n.chars().take(80).collect::<String>()
                ),
            });
        }
    }
    Ok(pages)
}

/// GitHub's REST API, where a relative path goes.
const API_ORIGIN: &str = "https://api.github.com";

/// `scheme://host[:port]` of an absolute URL (rejecting userinfo).
pub(crate) fn origin_of(url: &str) -> Option<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(&url[..url.len() - rest.len() + end])
}

/// Host (without port) of an absolute URL, rejecting userinfo.
pub(crate) fn url_host(url: &str) -> Option<&str> {
    let origin = origin_of(url)?;
    let authority = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))?;
    let host = if let Some(bracketed) = authority.strip_prefix('[') {
        bracketed.split(']').next()?
    } else {
        authority.split(':').next()?
    };
    (!host.is_empty()).then_some(host)
}

/// The status line and headers `gh api --include` prints, and the body after them. Output
/// without them (a runner that does not print them) is all body.
pub(crate) fn split_included(t: &str) -> (Option<&str>, &str) {
    if !t.starts_with("HTTP/") {
        return (None, t);
    }
    let end = [("\r\n\r\n", 4), ("\n\n", 2)]
        .iter()
        .filter_map(|(sep, n)| t.find(sep).map(|i| (i, *n)))
        .min();
    match end {
        Some((i, n)) => (Some(&t[..i]), &t[i + n..]),
        None => (Some(t), ""),
    }
}

/// The `rel="next"` target of a `Link` header among `headers`.
pub(crate) fn next_link(headers: &str) -> Option<String> {
    headers
        .lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| k.trim().eq_ignore_ascii_case("link"))
        .flat_map(|(_, v)| v.split(','))
        .find_map(|part| {
            let (url, params) = part.split_once(';')?;
            params
                .split(';')
                .any(|p| p.trim().eq_ignore_ascii_case("rel=\"next\""))
                .then(|| {
                    url.trim()
                        .trim_start_matches('<')
                        .trim_end_matches('>')
                        .to_string()
                })
        })
}

/// The first `pageInfo` of a GraphQL page: whether there is a next page, and its cursor.
fn page_info(v: &Value) -> Option<(bool, Option<String>)> {
    match v {
        Value::Object(m) => {
            if let Some(Value::Object(pi)) = m.get("pageInfo") {
                return Some((
                    pi.get("hasNextPage").and_then(Value::as_bool) == Some(true),
                    pi.get("endCursor")
                        .and_then(Value::as_str)
                        .map(String::from),
                ));
            }
            m.values().find_map(page_info)
        }
        Value::Array(a) => a.iter().find_map(page_info),
        _ => None,
    }
}

/// A request that changes something, with string fields (`-f`).
pub async fn write<G: Gh>(
    gh: &G,
    method: &str,
    path: &str,
    fields: &[(&str, &str)],
) -> Result<Value> {
    let mut args = s(&["api", "-X", method, path]);
    for (k, v) in fields {
        args.push("-f".into());
        args.push(format!("{k}={v}"));
    }
    let t = text(gh, args).await?;
    if t.trim().is_empty() {
        return Ok(Value::Null);
    }
    serde_json::from_str(&t).map_err(|e| Error::Response {
        what: path.into(),
        msg: e.to_string(),
    })
}

/// A request that changes something, with a JSON body.
pub async fn write_json<G: Gh>(gh: &G, method: &str, path: &str, body: &Value) -> Result<Value> {
    let args = json_args(method, path);
    let t = text_in(gh, args, Some(body.to_string().into_bytes())).await?;
    serde_json::from_str(&t).map_err(|e| Error::Response {
        what: path.into(),
        msg: e.to_string(),
    })
}

fn json_args(method: &str, path: &str) -> Vec<String> {
    s(&["api", "-X", method, path, "--input", "-"])
}

/// [`write_json`], returning the run as it was, a failed one included: for an answer whose
/// error body carries what the caller needs (a pending request's id). With its arguments
/// as shown, for [`failure`].
pub(crate) async fn send_json<G: Gh>(
    gh: &G,
    method: &str,
    path: &str,
    body: &Value,
) -> Result<(Output, String)> {
    let args = json_args(method, path);
    let shown = args.join(" ");
    let out = gh.exec(args, Some(body.to_string().into_bytes())).await?;
    Ok((out, shown))
}

/// A GraphQL query with string variables. With `paginate`, the query takes `$endCursor`
/// and every page is returned. A response that carries `errors` fails, as a rate limit
/// where GitHub says so.
pub async fn graphql<G: Gh>(
    gh: &G,
    query: &str,
    vars: &[(&str, String)],
    paginate: bool,
) -> Result<Vec<Value>> {
    Box::pin(graphql_pages_at(gh, "graphql", query, vars, paginate, None)).await
}

pub(crate) async fn graphql_at<G: Gh>(
    gh: &G,
    endpoint: &str,
    query: &str,
    vars: &[(&str, String)],
    paginate: bool,
) -> Result<Vec<Value>> {
    Box::pin(graphql_pages_at(gh, endpoint, query, vars, paginate, None)).await
}

pub(crate) async fn graphql_pages<G: Gh>(
    gh: &G,
    query: &str,
    vars: &[(&str, String)],
    paginate: bool,
    reserve: Option<u64>,
) -> Result<Vec<Value>> {
    Box::pin(graphql_pages_at(
        gh, "graphql", query, vars, paginate, reserve,
    ))
    .await
}

async fn graphql_pages_at<G: Gh>(
    gh: &G,
    endpoint: &str,
    query: &str,
    vars: &[(&str, String)],
    paginate: bool,
    reserve: Option<u64>,
) -> Result<Vec<Value>> {
    // Page by page, one `gh` run each, so a checked runner checks before each (r5's finding
    // 11 on #257): `$endCursor` from the page before.
    let mut all = Vec::new();
    let mut cursor: Option<String> = None;
    // The cursors asked for, the caller's first one included.
    let mut seen: Vec<String> = vars
        .iter()
        .filter(|(k, _)| *k == "endCursor")
        .map(|(_, c)| c.clone())
        .collect();
    loop {
        if all.len() >= MAX_PAGES {
            return Err(Error::Response {
                what: "graphql".into(),
                msg: format!("more than {MAX_PAGES} pages"),
            });
        }
        let mut vars: Vec<(&str, String)> = vars.to_vec();
        if let Some(c) = &cursor {
            vars.retain(|(k, _)| *k != "endCursor");
            vars.push(("endCursor", c.clone()));
        }
        let pages = graphql_page(gh, endpoint, query, &vars, reserve).await?;
        let next = pages.last().and_then(page_info);
        if paginate
            && matches!(next, Some((true, _)))
            && let Some(floor) = reserve
            && let Some(page) = pages.last()
        {
            crate::table::parse_rate(&page["data"])?.before_next_page(floor)?;
        }
        all.extend(pages);
        // A next page that cannot be asked for (no cursor, or one already asked) leaves the
        // read incomplete: a failed read (r5's F11 at b8b0ef2b on #257).
        match next {
            Some((true, c)) if paginate => match c {
                Some(c) if !seen.contains(&c) => {
                    seen.push(c.clone());
                    cursor = Some(c);
                }
                c => {
                    return Err(Error::Response {
                        what: "graphql".into(),
                        msg: format!(
                            "hasNextPage with {}; the read is incomplete",
                            if c.is_some() {
                                "a cursor already read"
                            } else {
                                "no cursor"
                            }
                        ),
                    });
                }
            },
            _ => return Ok(all),
        }
    }
}

fn numeric_header(headers: Option<&str>, name: &str) -> Option<u64> {
    headers?
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.eq_ignore_ascii_case(name))?
        .1
        .trim()
        .parse()
        .ok()
}

/// One GraphQL request ([`graphql`]).
async fn graphql_page<G: Gh>(
    gh: &G,
    endpoint: &str,
    query: &str,
    vars: &[(&str, String)],
    reserve: Option<u64>,
) -> Result<Vec<Value>> {
    let mut args = s(&["api", endpoint, "--include"]);
    args.push("-f".into());
    args.push(format!("query={query}"));
    for (k, v) in vars {
        args.push("-f".into());
        args.push(format!("{k}={v}"));
    }
    let out = gh.exec(args, None).await?;
    let (headers, body) = split_included(&out.stdout);
    let mut pages = parse_stream("graphql", body).unwrap_or_default();
    for page in &mut pages {
        if let Some(rate) = page
            .pointer_mut("/data/rateLimit")
            .filter(|v| v.is_object())
        {
            for (name, key) in [
                ("x-ratelimit-limit", "limit"),
                ("x-ratelimit-remaining", "remaining"),
            ] {
                if let Some(n) = numeric_header(headers, name) {
                    rate[key] = n.into();
                }
            }
            if let Some(cost) = rate["cost"].as_u64() {
                let operation = query
                    .strip_prefix("query ")
                    .and_then(|q| q.split_once('('))
                    .map_or("anonymous", |(name, _)| name);
                tracing::info!(
                    target: "hgl_ai_gh::budget", operation,
                    cost,
                    remaining = rate["remaining"].as_u64(),
                    "GraphQL points"
                );
            }
        }
    }
    let errors: Vec<&Value> = pages.iter().filter_map(|p| p.get("errors")).collect();
    let rate_limited = errors.iter().any(|e| {
        is_rate_limit_text(&e.to_string()) || e.to_string().contains("graphql_rate_limit")
    });
    if rate_limited || (!out.ok && is_rate_limit_text(&out.stderr)) {
        // A refused request can have no data at all. Use this token's reset header;
        // a separate rate_limit read can report a different allowance.
        if reserve.is_some()
            && numeric_header(headers, "x-ratelimit-remaining") == Some(0)
            && let Some(reset) = numeric_header(headers, "x-ratelimit-reset")
                .and_then(|n| i64::try_from(n).ok())
                .and_then(|n| chrono::DateTime::from_timestamp(n, 0))
            && let Some(limit) = numeric_header(headers, "x-ratelimit-limit")
        {
            return Err(Error::GraphqlReserve(crate::table::RateLimit {
                limit,
                cost: 0,
                remaining: 0,
                reset_at: reset.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            }));
        }
        return Err(Error::RateLimited(first_lines(&format!(
            "{}\n{}",
            out.stderr, body
        ))));
    }
    if !out.ok && is_auth_text(&out.stderr) {
        return Err(Error::Auth(format!(
            "GraphQL: {}; run `gh auth login` or set GH_TOKEN",
            first_lines(&out.stderr)
        )));
    }
    if !out.ok || !errors.is_empty() || pages.is_empty() {
        let msg = if errors.is_empty() {
            first_lines(&out.stderr)
        } else {
            first_lines(&errors[0].to_string())
        };
        return Err(Error::Response {
            what: "graphql".into(),
            msg,
        });
    }
    Ok(pages)
}

#[cfg(test)]
pub(crate) mod fake {
    //! A scripted `gh` for orchestration tests: each run is matched by a substring of its
    //! joined arguments, in order of the rules.
    use std::sync::Mutex;

    use super::*;

    // Feed typed landing writes through the scripted runner and its race hooks.
    macro_rules! scripted_landing {
        () => {
            async fn landing_write(
                &self,
                request: &$crate::exec::MergeRequest,
                write: $crate::exec::LandingWrite,
            ) -> $crate::Result<$crate::exec::Output> {
                self.exec(request.args(write), Some(request.body(write)))
                    .await
            }
        };
    }
    pub(crate) use scripted_landing;

    #[derive(Default)]
    pub struct FakeGh {
        /// (pattern, output, used once)
        pub rules: Mutex<Vec<(String, Output, bool)>>,
        pub calls: Mutex<Vec<String>>,
        /// (joined arguments, standard input) of each run given one.
        pub inputs: Mutex<Vec<(String, String)>>,
        /// (joined arguments, role token override) recorded for each run.
        pub tokens: Mutex<Vec<(String, Option<String>)>>,
    }

    impl FakeGh {
        /// The bot's last read before the privileged write, and a previously posted
        /// exact-head approval for tests concerned only with the merge and its aftermath.
        pub(crate) fn approved_landing(self, full: &str, head: &str, main: &str, pr: &str) -> Self {
            let pull = format!("repos/{full}/pulls/7");
            let owner = full.split('/').next().unwrap();
            let reviews =
                serde_json::json!([{"user":{"login":owner},"state":"APPROVED","commit_id":head}]);
            self.on(
                &format!("--include -- {pull}/reviews"),
                &reviews.to_string(),
            )
            .on(&format!("--hostname github.com -- {pull}"), pr)
            .on(
                &format!("--hostname github.com -- repos/{full}/git/ref/heads/main"),
                &serde_json::json!({"object":{"sha":main}}).to_string(),
            )
        }

        fn push(self, pattern: &str, out: Output, once: bool) -> Self {
            self.rules.lock().unwrap().push((pattern.into(), out, once));
            self
        }
        pub fn on(self, pattern: &str, stdout: &str) -> Self {
            self.push(
                pattern,
                Output {
                    ok: true,
                    stdout: stdout.into(),
                    stderr: String::new(),
                },
                false,
            )
        }
        /// Answers the first matching run only.
        pub fn once(self, pattern: &str, stdout: &str) -> Self {
            self.push(
                pattern,
                Output {
                    ok: true,
                    stdout: stdout.into(),
                    stderr: String::new(),
                },
                true,
            )
        }
        /// Fails the first matching run only.
        pub fn push_fail_once(self, pattern: &str, stderr: &str) -> Self {
            self.push(
                pattern,
                Output {
                    ok: false,
                    stdout: String::new(),
                    stderr: stderr.into(),
                },
                true,
            )
        }
        pub fn fail(self, pattern: &str, stderr: &str) -> Self {
            self.push(
                pattern,
                Output {
                    ok: false,
                    stdout: String::new(),
                    stderr: stderr.into(),
                },
                false,
            )
        }
        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        pub fn recorded_tokens(&self) -> Vec<(String, Option<String>)> {
            self.tokens.lock().unwrap().clone()
        }
    }

    impl Gh for FakeGh {
        scripted_landing!();
        fn git_write_token(&self) -> Result<Option<&str>> {
            Ok(None)
        }

        async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<Output> {
            self.exec_with_token(args, stdin, None).await
        }

        async fn exec_with_token(
            &self,
            args: Vec<String>,
            stdin: Option<Vec<u8>>,
            token: Option<&str>,
        ) -> Result<Output> {
            let joined = args.join(" ");
            self.calls.lock().unwrap().push(joined.clone());
            self.tokens
                .lock()
                .unwrap()
                .push((joined.clone(), token.map(str::to_owned)));
            if let Some(i) = stdin {
                let i = String::from_utf8_lossy(&i).into_owned();
                self.inputs.lock().unwrap().push((joined.clone(), i));
            }
            let mut rules = self.rules.lock().unwrap();
            match rules
                .iter()
                .position(|(p, _, _)| joined.contains(p.as_str()))
            {
                Some(i) => {
                    let out = rules[i].1.clone();
                    if rules[i].2 {
                        rules.remove(i);
                    }
                    Ok(out)
                }
                // Most gate fixtures have only the target PR.
                None if joined
                    .starts_with("api --method GET --hostname github.com --include -- ")
                    && joined.ends_with("/pulls?state=open&per_page=100") =>
                {
                    Ok(Output {
                        ok: true,
                        stdout: "[]".into(),
                        stderr: String::new(),
                    })
                }
                // Most landing scripts have no repository configuration files.
                None if args.iter().any(|a| {
                    a.contains("/contents/recipes/") || a.contains("/contents/release.toml?ref=")
                }) =>
                {
                    Ok(Output {
                        stderr: "gh: Not Found (HTTP 404)".into(),
                        ..Output::default()
                    })
                }
                None => Err(Error::Command {
                    args: joined,
                    msg: "no fake rule".into(),
                }),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn a(v: &str) -> Vec<String> {
        v.split(' ').map(String::from).collect()
    }

    #[test]
    fn operator_defers_keyring_login_to_gh() {
        let cmd = GhLaunch::Operator
            .command("gh", || panic!("operator launch probed credentials"))
            .unwrap();
        assert_eq!(cmd.get_program(), "gh");
    }

    #[test]
    fn unattended_gh_requires_a_non_keyring_credential() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hosts.yml");
        let probe = hgl_ai_usage::auth::ProbeCredentials::new(None, |key| {
            (key == "GH_CONFIG_DIR").then(|| dir.path().as_os_str().to_owned())
        });
        let launch = || GhLaunch::Unattended.command("gh", || probe.github());
        std::fs::write(
            &path,
            "github.com:\n  user: operator\n  users:\n    operator: {}\n",
        )
        .unwrap();
        assert!(matches!(launch(), Err(Error::Auth(_))));
        std::fs::write(&path, "github.com:\n  oauth_token: fixture\n").unwrap();
        assert!(launch().is_ok());
    }

    /// r5's finding 11 on #257: one request per page, the next from the `Link` header (only
    /// on the same origin), GraphQL from `pageInfo`; output without headers is one page.
    #[tokio::test]
    async fn pages_one_request_each() {
        let included = |body: &str, next: Option<&str>| {
            let link = next
                .map(|n| format!("Link: <{n}>; rel=\"next\", <https://api.github.com/x?page=9>; rel=\"last\"\r\n"))
                .unwrap_or_default();
            format!("HTTP/2.0 200 OK\r\nContent-Type: application/json\r\n{link}\r\n{body}")
        };
        let gh = fake::FakeGh::default()
            .once(
                "--include repos/o/r/issues",
                &included(
                    "[1]",
                    Some("https://api.github.com/repositories/5/issues?page=2"),
                ),
            )
            .once(
                "--include https://api.github.com/repositories/5/issues?page=2",
                &included("[2]", Some("https://elsewhere.example/issues?page=3")),
            );
        // r5's F11 at b8b0ef2b: a next page off GitHub is not followed, and the read is
        // incomplete: an error, not the pages so far.
        let e = get_pages(&gh, "repos/o/r/issues").await.unwrap_err();
        assert!(e.to_string().contains("not followed"), "{e}");
        assert_eq!(
            gh.calls().len(),
            2,
            "not followed off GitHub: {:?}",
            gh.calls()
        );
        let gh = fake::FakeGh::default()
            .once(
                "--include repos/o/r/issues",
                &included(
                    "[1]",
                    Some("https://api.github.com/repositories/5/issues?page=2"),
                ),
            )
            .once(
                "--include https://api.github.com/repositories/5/issues?page=2",
                &included("[2]", None),
            );
        let pages = get_pages(&gh, "repos/o/r/issues").await.unwrap();
        assert_eq!(pages, vec![serde_json::json!([1]), serde_json::json!([2])]);
        // A runner that prints no headers: one page.
        let gh = fake::FakeGh::default().on("--include", "[1][2]");
        assert_eq!(get_list(&gh, "p").await.unwrap().len(), 2);
        // GraphQL: `endCursor` from the page before, once per page, the caller's replaced.
        let page = |next: bool, c: &str| {
            format!(
                "{{\"data\":{{\"r\":{{\"pageInfo\":{{\"hasNextPage\":{next},\"endCursor\":\"{c}\"}}}}}}}}"
            )
        };
        let gh = fake::FakeGh::default()
            .once("endCursor=c1", &page(true, "c2"))
            .once("endCursor=c2", &page(false, "c3"))
            .once("graphql", &page(true, "c1"));
        let pages = graphql(&gh, "query Q{x}", &[("endCursor", "c0".into())], true)
            .await
            .unwrap();
        assert_eq!(pages.len(), 3);
        let calls = gh.calls();
        assert_eq!(calls.len(), 3, "{calls:?}");
        assert!(calls[0].contains("endCursor=c0") && !calls[1].contains("endCursor=c0"));
        // A next page with no cursor, or one already asked for: incomplete, an error.
        let gh = fake::FakeGh::default().on(
            "graphql",
            "{\"data\":{\"r\":{\"pageInfo\":{\"hasNextPage\":true,\"endCursor\":null}}}}",
        );
        assert!(graphql(&gh, "query Q{x}", &[], true).await.is_err());
        let gh = fake::FakeGh::default().on("graphql", &page(true, "c1"));
        let e = graphql(&gh, "query Q{x}", &[], true).await.unwrap_err();
        assert!(e.to_string().contains("already read"), "{e}");
        assert_eq!(gh.calls().len(), 2, "no page twice: {:?}", gh.calls());
        // Not paginated: one request.
        let gh = fake::FakeGh::default().on("graphql", &page(true, "c1"));
        assert_eq!(
            graphql(&gh, "query Q{x}", &[], false).await.unwrap().len(),
            1
        );
        assert_eq!(gh.calls().len(), 1);
    }

    #[test]
    fn read_only_guard() {
        assert!(is_read_only(&a("api repos/o/r/pulls/1")));
        assert!(is_read_only(&a(
            "api --paginate repos/o/r/issues/1/comments"
        )));
        assert!(is_read_only(&a("api -X GET search/issues -f q=x")));
        assert!(!is_read_only(&a(
            "api -X PUT repos/o/r/pulls/1/merge -f sha=x"
        )));
        assert!(
            !is_read_only(&a("api repos/o/r/issues/1/comments -f body=x")),
            "fields imply POST"
        );
        assert!(!is_read_only(&a("api --method=POST repos/o/r/git/refs")));
        assert!(is_read_only(&[
            "api".into(),
            "graphql".into(),
            "-f".into(),
            "query=query{viewer{login}}".into()
        ]));
        assert!(!is_read_only(&[
            "api".into(),
            "graphql".into(),
            "-f".into(),
            "query=mutation{x}".into()
        ]));
        assert!(!is_read_only(&a("workflow run x.yml")));
        assert!(!is_read_only(&a("pr comment 1")));
        assert!(is_read_only(&a("run download 5")));
        assert!(is_read_only(&a("release download 1.0")));
    }

    #[test]
    fn pages_and_rate_limits() {
        let v = parse_stream("x", "[1,2][3]\n").unwrap();
        assert_eq!(
            flatten(v),
            vec![Value::from(1), Value::from(2), Value::from(3)]
        );
        assert!(parse_stream("x", "[1,").is_err());
        assert!(is_rate_limit_text(
            "gh: API rate limit exceeded for user ID 1. (HTTP 403)"
        ));
        assert!(is_rate_limit_text("{\"type\":\"RATE_LIMITED\"}"));
        assert!(!is_rate_limit_text("HTTP 404: Not Found"));
        assert!(is_auth_text("gh: Bad credentials (HTTP 401)"));
        assert!(is_auth_text(
            "To get started with GitHub CLI, please run:  gh auth login"
        ));
        assert!(!is_auth_text("HTTP 404: Not Found"));
        // The login hint is not a sign-in failure: gh <= 2.39 appends it to a quota's.
        assert!(!is_status_sign_in_failure(
            "To re-authenticate, run: gh auth login -h github.com"
        ));
        assert!(is_status_sign_in_failure("gh: Bad credentials (HTTP 401)"));
        assert!(is_status_sign_in_failure(
            "You are not logged into any GitHub hosts."
        ));
        let cmd = |m: &str| Error::Command {
            args: "api x".into(),
            msg: m.into(),
        };
        assert!(is_not_found(&cmd("gh: Not Found (HTTP 404)")));
        assert!(!is_not_found(&cmd("gh: Server Error (HTTP 502)")));
        assert!(!is_not_found(&Error::RateLimited("x".into())));
        assert!(is_read_only(&a("auth status --hostname github.com")));
        assert!(!is_read_only(&a("auth login")));
    }

    #[tokio::test]
    async fn graphql_errors() {
        let gh = fake::FakeGh::default()
            .on(
                "RL",
                r#"{"errors":[{"type":"RATE_LIMITED","message":"API rate limit exceeded"}]}"#,
            )
            .on("OK", r#"{"data":{"x":1}}"#);
        let e = graphql(&gh, "query RL{x}", &[], false).await.unwrap_err();
        assert!(matches!(e, Error::RateLimited(_)), "{e}");
        let ok = graphql(&gh, "query OK{x}", &[("a", "b".into())], false)
            .await
            .unwrap();
        assert_eq!(ok[0]["data"]["x"], 1);
        assert!(gh.calls()[1].contains("-f a=b"));
        let headers = fake::FakeGh::default().on("--include",
            "HTTP/2 200 OK\r\nX-Ratelimit-Remaining: 1200\r\nx-ratelimit-limit: 6000\r\n\r\n{\"data\":{\"rateLimit\":{\"cost\":3,\"remaining\":1201}}}");
        let pages = graphql(
            &headers,
            "query Budget{rateLimit{cost remaining limit}}",
            &[],
            false,
        )
        .await
        .unwrap();
        let rate = crate::table::parse_rate(&pages[0]["data"]).unwrap();
        assert_eq!((rate.cost, rate.remaining, rate.limit), (3, 1200, 6000));
        assert!(rate.low(100));
        let exhausted = fake::FakeGh::default().on("--include",
            "HTTP/2 200 OK\nx-ratelimit-limit: 5000\nx-ratelimit-remaining: 0\nx-ratelimit-reset: 4102444800\n\n{\"errors\":[{\"type\":\"RATE_LIMIT\",\"code\":\"graphql_rate_limit\"}]}");
        assert!(
            matches!(graphql_pages(&exhausted, "query Budget{viewer{login}}", &[], false, Some(100)).await,
            Err(Error::GraphqlReserve(rate)) if rate.reset_at == "2100-01-01T00:00:00Z")
        );
        let signed_out = fake::FakeGh::default().fail(
            "auth status",
            "fixture-secret: To log in, run: gh auth login",
        );
        assert!(
            matches!(check_auth(&signed_out).await, Err(Error::Auth(m)) if m.contains("not signed in") && !m.contains("fixture-secret"))
        );
        assert!(
            check_auth(&fake::FakeGh::default().on("auth status", ""))
                .await
                .is_ok()
        );
        let ro = ReadOnly(fake::FakeGh::default().on("", "{}"));
        assert!(
            write(&ro, "PUT", "repos/o/r/pulls/1/merge", &[])
                .await
                .is_err()
        );
        assert!(get(&ro, "repos/o/r").await.is_ok());
    }

    /// `gh auth status` reflects a spent REST quota as a bad token. The free quota endpoint
    /// keeps the rate-limit diagnosis and its reset; a refused token stays a sign-in
    /// failure (hgl-ai#741).
    #[tokio::test]
    async fn check_auth_keeps_a_rest_quota_failure_apart_from_a_sign_in_failure() {
        let quota = serde_json::json!({
            "resources": {
                "core": {"limit": 5000, "used": 5000, "remaining": 0, "reset": 1796234989i64},
                "graphql": {"limit": 5000, "used": 205, "remaining": 4795, "reset": 1796234989i64}
            }
        })
        .to_string();
        // The quota is spent: gh names a bad token, the free endpoint says which failure
        // it is and carries the reset GitHub gave.
        let limited = fake::FakeGh::default()
            .fail(
                "auth status",
                "github.com\n  X Failed to log in to github.com using token (GH_TOKEN)\n  - The token in GH_TOKEN is invalid.\n",
            )
            .on("api rate_limit", &quota);
        let e = check_auth(&limited).await.unwrap_err();
        assert!(
            matches!(&e, Error::RateLimited(m) if m == "the REST quota is exhausted; resets at 2026-12-02T18:09:49Z"),
            "{e}"
        );
        assert!(!e.to_string().contains("not signed in"), "{e}");
        // gh <= 2.39 appends the "gh auth login" remedy to a quota-caused bad-token
        // verdict for a hosts.yml sign-in; the hint must not skip the probe (r13).
        let hinted = fake::FakeGh::default()
            .fail(
                "auth status",
                "github.com\n  X Failed to log in to github.com account fleet (config/gh/hosts.yml)\n  - The token in config/gh/hosts.yml is invalid.\n  - To re-authenticate, run: gh auth login -h github.com\n",
            )
            .on("api rate_limit", &quota);
        let e = check_auth(&hinted).await.unwrap_err();
        assert!(
            matches!(&e, Error::RateLimited(m) if m == "the REST quota is exhausted; resets at 2026-12-02T18:09:49Z"),
            "{e}"
        );
        assert_eq!(
            hinted.calls().len(),
            2,
            "the quota probe ran: {:?}",
            hinted.calls()
        );
        // A gh release that prints the rate limit: keep the diagnosis even if the free
        // endpoint cannot be read.
        let named = fake::FakeGh::default().fail(
            "auth status",
            "github.com\n  X Failed to log in to github.com using token (GH_TOKEN)\n  - Error: HTTP 403: API rate limit exceeded (https://api.github.com/)\n",
        );
        let e = check_auth(&named).await.unwrap_err();
        assert!(matches!(&e, Error::RateLimited(_)), "{e}");
        assert!(!e.to_string().contains("not signed in"), "{e}");
        // The same hint on a genuinely refused token: the free endpoint answers 401.
        let signed_out = fake::FakeGh::default()
            .fail(
                "auth status",
                "github.com\n  X Failed to log in to github.com account fleet (config/gh/hosts.yml)\n  - The token in config/gh/hosts.yml is invalid.\n  - To re-authenticate, run: gh auth login -h github.com\n",
            )
            .fail("api rate_limit", "gh: Bad credentials (HTTP 401)");
        assert!(
            matches!(check_auth(&signed_out).await, Err(Error::Auth(m)) if m.contains("not signed in")),
        );
        // An allowance still left means the status failure is not a quota failure.
        let allowed = fake::FakeGh::default()
            .fail("auth status", "fixture-secret: the token check failed")
            .on(
                "api rate_limit",
                r#"{"resources":{"core":{"remaining":4000,"reset":1796234989}}}"#,
            );
        assert!(
            matches!(check_auth(&allowed).await, Err(Error::Auth(m)) if m.contains("not signed in") && !m.contains("fixture-secret")),
        );
        // Output that itself says no sign-in needs no quota question.
        let no_hosts = fake::FakeGh::default().fail(
            "auth status",
            "You are not logged into any GitHub hosts. To log in, run: gh auth login",
        );
        assert!(
            matches!(check_auth(&no_hosts).await, Err(Error::Auth(m)) if m.contains("not signed in")),
        );
        assert_eq!(no_hosts.calls().len(), 1);
        assert!(
            check_auth(&fake::FakeGh::default().on("auth status", ""))
                .await
                .is_ok()
        );
    }
}
