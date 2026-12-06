//! Running `gh`. The trait is the only effect the GitHub logic has; [`ReadOnly`] wraps any
//! runner so that a dry run cannot change GitHub.

use std::future::Future;
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::forge::http::{
    Boxed, Flow, JSON, Links, Method, Pages, Paging, Reply, Request, Transport,
};
use crate::{Error, Result};

pub(crate) mod actions;
mod conditional;
pub use conditional::Etags;
mod controller_merge;
#[cfg(test)]
pub(crate) use controller_merge::submit_under as submit_landing_under;
pub use controller_merge::{LandingWrite, MergeRequest};

/// A conditional update of one branch of a repository's remote ([`Gh::update_branch_if`]).
#[derive(Debug, Clone, Copy)]
pub struct BranchUpdate<'a> {
    pub url: &'a str,
    pub branch: &'a str,
    /// The commit the branch becomes; `None` removes the branch.
    pub commit: Option<&'a str>,
    /// The commit the branch must still hold for the update to be made.
    pub expected: &'a str,
    pub token: Option<&'a str>,
}

/// What a conditional branch update did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchUpdated {
    /// This call changed the branch.
    Done,
    /// The branch already held the commit asked for (another writer made the same update, or
    /// an earlier attempt did): nothing was done by this call.
    AlreadyThere,
}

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
        _resolved: &crate::forge::ResolvedRepo,
        _tag: &str,
        _commit: &str,
        _main: &str,
        _guard: crate::guard::Guard<'_>,
    ) -> impl Future<Output = Result<()>> + Send {
        async { Err(crate::invalid("this runner cannot publish release tags")) }
    }

    /// Move `update.branch` of the repository at `update.url` from `update.expected` to
    /// `update.commit` (or remove it) only if it still holds `expected`: the Git protocol's own
    /// old-value check, made by the server, so a push between the caller's read and this
    /// update cannot be overwritten. Every guard is checked again after the commit was
    /// fetched and right before the push. `Err` when the branch was not changed (it holds
    /// something else, or the push failed); [`BranchUpdated::AlreadyThere`] when it already
    /// held the commit, so nothing was done by this call.
    fn update_branch_if(
        &self,
        _update: &BranchUpdate<'_>,
        _guards: &[crate::guard::Guard<'_>],
    ) -> impl Future<Output = Result<BranchUpdated>> + Send {
        async {
            Err(crate::invalid(
                "this runner cannot update a branch conditionally",
            ))
        }
    }

    fn git_read_token(&self) -> Option<&str> {
        None
    }
    /// Issuing hostname for an explicit token when pinned to a single GitHub host.
    fn token_host(&self) -> Option<&str> {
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

    /// Execute a read-only GraphQL query against a resolved [`GraphqlEndpoint`].
    /// `ReadOnly` validates that `query` is a single read-only query operation with no
    /// `operationName` override, bound to the resolved endpoint without path-suffix guessing.
    fn graphql_read_with_token(
        &self,
        endpoint: &GraphqlEndpoint,
        query: &str,
        vars: &[(&str, String)],
        token: Option<&str>,
    ) -> impl Future<Output = Result<Output>> + Send {
        let args = graphql_args(endpoint.as_str(), query, vars);
        self.exec_with_token(args, None, token)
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
            let on_api = |next: &str| {
                if origin_of(next) == Some(API_ORIGIN) {
                    Ok(())
                } else {
                    Err(crate::invalid(
                        "invalid next page for bounded GitHub response",
                    ))
                }
            };
            read_bounded_pages(&GhTransport::runner(self), path.to_owned(), max, &on_api).await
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

/// Default public GitHub web base URL for legacy `[github]` profiles without `web_url`.
pub(crate) const GITHUB_WEB_BASE: &str = "https://github.com";
/// Default public GitHub REST API base URL for legacy `[github]` profiles.
pub(crate) const GITHUB_API_BASE: &str = "https://api.github.com";
/// Default public GitHub CLI hostname.
pub(crate) const GITHUB_HOST: &str = "github.com";

pub(crate) fn is_github_api_host(host: &str) -> bool {
    host.eq_ignore_ascii_case(&GITHUB_API_BASE["https://".len()..])
}

/// CLI `--hostname` value for an absolute URL (normalizing the default GitHub API host).
pub(crate) fn cli_hostname(url: &str) -> Option<&str> {
    let host = url_host(url)?;
    if is_github_api_host(host) {
        Some(GITHUB_HOST)
    } else {
        Some(host)
    }
}

/// Resolved GitHub CLI hostname for a [`crate::forge::ResolvedRepo`] (normalizing the default
/// public API host). Fails closed when `api_base` has no valid origin.
pub fn host_for_resolved(resolved: &crate::forge::ResolvedRepo) -> Result<&str> {
    cli_hostname(&resolved.api_base)
        .ok_or_else(|| crate::invalid("invalid resolved forge api_base"))
}

pub(crate) fn has_hostname_flag(args: &[String]) -> bool {
    for arg in args {
        if arg == "--" {
            break;
        }
        if arg == "--hostname" || arg.starts_with("--hostname=") {
            return true;
        }
    }
    false
}

/// Target CLI hostname for `args`: explicit `--hostname`, else the host of an absolute
/// `gh api` endpoint URL, else the default public host.
pub(crate) fn target_host(args: &[String]) -> &str {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            break;
        }
        if a == "--hostname" {
            if let Some(h) = args.get(i + 1) {
                return if is_github_api_host(h) {
                    GITHUB_HOST
                } else {
                    h.as_str()
                };
            }
            break;
        }
        if let Some(h) = a.strip_prefix("--hostname=") {
            return if is_github_api_host(h) {
                GITHUB_HOST
            } else {
                h
            };
        }
        i += 1;
    }
    if args.first().map(String::as_str) == Some("api") {
        let mut idx = 1;
        let mut after_dash = false;
        while idx < args.len() {
            let a = args[idx].as_str();
            if !after_dash {
                if a == "--" {
                    after_dash = true;
                    idx += 1;
                    continue;
                }
                if matches!(
                    a,
                    "-X" | "--method"
                        | "-H"
                        | "--header"
                        | "-f"
                        | "-F"
                        | "--field"
                        | "--raw-field"
                        | "--input"
                        | "--hostname"
                        | "-q"
                        | "--jq"
                        | "-t"
                        | "--template"
                        | "--cache"
                        | "-p"
                        | "--preview"
                ) {
                    idx += 2;
                    continue;
                }
                if a.starts_with('-') {
                    idx += 1;
                    continue;
                }
            }
            if let Some(h) = cli_hostname(a) {
                return h;
            }
            break;
        }
    }
    GITHUB_HOST
}

fn read_args(path: &str, include_headers: bool) -> Vec<String> {
    let host = cli_hostname(path).unwrap_or(GITHUB_HOST);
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
    /// For a repository GitHub does not serve (hgl-ai#1220): every run is refused before
    /// any credential is looked for, ambient ones included.
    NoGithub,
}

impl GhLaunch {
    fn command(
        self,
        program: &str,
        has_probe_credential: impl FnOnce() -> bool,
    ) -> Result<std::process::Command> {
        match self {
            Self::NoGithub => Err(Error::Auth(
                "GitHub does not serve this repository; `gh` is not run for it".into(),
            )),
            Self::Operator | Self::Release => {
                let mut cmd = std::process::Command::new(program);
                cmd.stdin(Stdio::null());
                Ok(cmd)
            }
            Self::Unattended if has_probe_credential() => {
                hgl_ai_usage::unattended::command(program)
                    .map_err(|_| crate::invalid("cannot prepare GitHub CLI"))
            }
            Self::Unattended => Err(Error::Auth(
                "no GitHub credential for unattended gh (GH_TOKEN, `[github] token_file` or an \
                 oauth_token in gh's hosts.yml); a repository the forge serves needs a `[forge]` \
                 profile instead"
                    .into(),
            )),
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
    /// Issuing hostname for `token` when pinned to one host (refuses mismatched hosts before launch).
    pub token_host: Option<String>,
    /// Path only. The controller credential is never cached on the runner.
    pub merge_token_file: Option<String>,
    /// Answers kept for conditional reads (hgl-ai#753), shared by clones of this runner.
    pub etags: std::sync::Arc<conditional::Etags>,
    /// Environment variables removed from spawned `gh` processes (used to isolate test fixtures).
    #[doc(hidden)]
    pub scrub_env: Vec<String>,
}

impl Default for GhCli {
    fn default() -> Self {
        GhCli {
            launch: GhLaunch::Unattended,
            program: "gh".into(),
            timeout: Duration::from_secs(90),
            token: None,
            token_host: None,
            merge_token_file: None,
            etags: Default::default(),
            scrub_env: Vec::new(),
        }
    }
}

impl GhCli {
    /// Pin an explicit token to its issuing hostname, clearing cached ETags.
    pub fn with_host_token(mut self, host: impl Into<String>, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self.token_host = Some(host.into());
        self.etags = Default::default();
        self
    }

    fn command_for_host(&self, host: &str) -> Result<tokio::process::Command> {
        if self.token.is_some()
            && let Some(bound_host) = &self.token_host
            && !bound_host.eq_ignore_ascii_case(host)
        {
            return Err(Error::Auth(format!(
                "pinned GitHub credential for {bound_host} cannot be used for {host}"
            )));
        }
        let mut cmd = tokio::process::Command::from(self.launch.command(&self.program, || {
            self.token.is_some() || hgl_ai_usage::auth::ProbeCredentials::from_env().github()
        })?);
        for key in &self.scrub_env {
            cmd.env_remove(key);
        }
        if let Some(token) = &self.token {
            cmd.env_remove("GITHUB_TOKEN")
                .env_remove("GITHUB_ENTERPRISE_TOKEN");
            if host.eq_ignore_ascii_case(GITHUB_HOST) {
                cmd.env("GH_TOKEN", token).env_remove("GH_ENTERPRISE_TOKEN");
            } else {
                cmd.env("GH_ENTERPRISE_TOKEN", token).env_remove("GH_TOKEN");
            }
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
        resolved: &crate::forge::ResolvedRepo,
        tag: &str,
        commit: &str,
        main: &str,
        guard: crate::guard::Guard<'_>,
    ) -> Result<()> {
        crate::forge::github::git::push_owner_tag(self, resolved, tag, commit, main, guard).await
    }

    async fn update_branch_if(
        &self,
        update: &BranchUpdate<'_>,
        guards: &[crate::guard::Guard<'_>],
    ) -> Result<BranchUpdated> {
        let token = update
            .token
            .or(self.token.as_deref())
            .ok_or_else(|| crate::invalid("a branch update requires a fixed credential"))?;
        crate::forge::github::git::update_branch_if(update, token, guards).await
    }

    async fn landing_write(&self, request: &MergeRequest, write: LandingWrite) -> Result<Output> {
        controller_merge::submit(self, request, write).await
    }

    fn git_read_token(&self) -> Option<&str> {
        self.token.as_deref()
    }
    fn token_host(&self) -> Option<&str> {
        self.token_host.as_deref()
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
                cloned.token_host = None;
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
            scoped.token_host = None;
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
        let host = target_host(args);
        let mut cmd = self.command_for_host(host)?;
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
        let host = target_host(&args);
        let mut cmd = self.command_for_host(host)?;
        let pin_host = args.first().is_some_and(|a| a == "api") && !has_hostname_flag(&args);
        if pin_host {
            cmd.args(["api", "--hostname", host]).args(&args[1..]);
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
/// (a validated single-operation GraphQL query is allowed, a mutation is not) and every other
/// subcommand except downloads and `run view`.
#[derive(Debug, Clone)]
pub struct ReadOnly<G>(pub G);

/// A GraphQL endpoint bound either to default GitHub (`"graphql"`) or to a validated
/// [`crate::forge::ResolvedRepo`]. Callers cannot construct arbitrary endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphqlEndpoint {
    url: String,
}

impl GraphqlEndpoint {
    pub(crate) fn default_github() -> Self {
        Self {
            url: "graphql".to_owned(),
        }
    }

    pub(crate) fn for_resolved(resolved: &crate::forge::ResolvedRepo) -> Result<Self> {
        if resolved.is_default_github_api() {
            return Ok(Self::default_github());
        }
        let api_base = resolved.api_base.trim_end_matches('/');
        if origin_of(api_base).is_none() || api_base.contains(['?', '#', ' ', '\t', '\r', '\n']) {
            return Err(crate::invalid("invalid resolved forge api_base"));
        }
        let url = if let Some(prefix) = api_base.strip_suffix("/v3") {
            format!("{prefix}/graphql")
        } else {
            format!("{api_base}/graphql")
        };
        Ok(Self { url })
    }

    pub(crate) fn as_str(&self) -> &str {
        &self.url
    }
}

fn graphql_args(endpoint: &str, query: &str, vars: &[(&str, String)]) -> Vec<String> {
    let mut args = s(&["api", endpoint, "--include"]);
    args.push("-f".into());
    args.push(format!("query={query}"));
    for (k, v) in vars {
        args.push("-f".into());
        args.push(format!("{k}={v}"));
    }
    args
}

/// Validate that `doc` is a GraphQL document containing exactly one read-only `query`
/// operation (plus optional fragment definitions), with no `mutation`, `subscription`,
/// second operation, or malformed tokens.
pub(crate) fn is_single_read_only_graphql_query(doc: &str) -> bool {
    let bytes = doc.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    let skip_ignored = |i: &mut usize| {
        while *i < len {
            if bytes[*i..].starts_with(&[0xEF, 0xBB, 0xBF]) {
                *i += 3;
                continue;
            }
            match bytes[*i] {
                b' ' | b'\t' | b'\r' | b'\n' | b',' => *i += 1,
                b'#' => {
                    while *i < len && bytes[*i] != b'\n' && bytes[*i] != b'\r' {
                        *i += 1;
                    }
                }
                _ => break,
            }
        }
    };

    let skip_string = |i: &mut usize| -> bool {
        if bytes[*i..].starts_with(b"\"\"\"") {
            *i += 3;
            while *i < len {
                if bytes[*i..].starts_with(b"\\\"\"\"") {
                    *i += 4;
                    continue;
                }
                if bytes[*i..].starts_with(b"\"\"\"") {
                    *i += 3;
                    return true;
                }
                *i += 1;
            }
            return false;
        }
        *i += 1;
        while *i < len {
            match bytes[*i] {
                b'\\' => {
                    *i += 2;
                    if *i > len {
                        return false;
                    }
                }
                b'"' => {
                    *i += 1;
                    return true;
                }
                b'\n' | b'\r' => return false,
                _ => *i += 1,
            }
        }
        false
    };

    let skip_balanced = |i: &mut usize, open: u8, close: u8| -> bool {
        if *i >= len || bytes[*i] != open {
            return false;
        }
        let mut depth = 0usize;
        while *i < len {
            skip_ignored(i);
            if *i >= len {
                return false;
            }
            match bytes[*i] {
                b'"' => {
                    if !skip_string(i) {
                        return false;
                    }
                }
                b if b == open => {
                    depth += 1;
                    *i += 1;
                }
                b if b == close => {
                    depth -= 1;
                    *i += 1;
                    if depth == 0 {
                        return true;
                    }
                }
                _ => *i += 1,
            }
        }
        false
    };

    let read_name = |i: &mut usize| -> Option<&str> {
        let start = *i;
        if *i >= len || !(bytes[*i].is_ascii_alphabetic() || bytes[*i] == b'_') {
            return None;
        }
        *i += 1;
        while *i < len && (bytes[*i].is_ascii_alphanumeric() || bytes[*i] == b'_') {
            *i += 1;
        }
        std::str::from_utf8(&bytes[start..*i]).ok()
    };

    let skip_directives = |i: &mut usize| -> bool {
        loop {
            skip_ignored(i);
            if *i < len && bytes[*i] == b'@' {
                *i += 1;
                if read_name(i).is_none() {
                    return false;
                }
                skip_ignored(i);
                if *i < len && bytes[*i] == b'(' && !skip_balanced(i, b'(', b')') {
                    return false;
                }
            } else {
                return true;
            }
        }
    };

    let mut operations = 0usize;
    let mut shorthand = false;
    let mut definitions = 0usize;

    loop {
        skip_ignored(&mut i);
        if i >= len {
            break;
        }
        definitions += 1;
        if bytes[i] == b'{' {
            if !skip_balanced(&mut i, b'{', b'}') {
                return false;
            }
            operations += 1;
            shorthand = true;
            continue;
        }
        let Some(kw) = read_name(&mut i) else {
            return false;
        };
        match kw {
            "query" => {
                operations += 1;
                skip_ignored(&mut i);
                let _ = read_name(&mut i);
                skip_ignored(&mut i);
                if i < len && bytes[i] == b'(' && !skip_balanced(&mut i, b'(', b')') {
                    return false;
                }
                if !skip_directives(&mut i) {
                    return false;
                }
                skip_ignored(&mut i);
                if !skip_balanced(&mut i, b'{', b'}') {
                    return false;
                }
            }
            "fragment" => {
                skip_ignored(&mut i);
                let Some(name) = read_name(&mut i) else {
                    return false;
                };
                if name == "on" {
                    return false;
                }
                skip_ignored(&mut i);
                if read_name(&mut i) != Some("on") {
                    return false;
                }
                skip_ignored(&mut i);
                if read_name(&mut i).is_none() {
                    return false;
                }
                if !skip_directives(&mut i) {
                    return false;
                }
                skip_ignored(&mut i);
                if !skip_balanced(&mut i, b'{', b'}') {
                    return false;
                }
            }
            _ => return false,
        }
    }

    operations == 1 && (!shorthand || definitions == 1)
}

fn is_valid_graphql_var_name(key: &str) -> bool {
    !key.is_empty()
        && !key.eq_ignore_ascii_case("query")
        && !key.eq_ignore_ascii_case("operationName")
        && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

/// Whether these `gh` arguments only read. Fails closed on unrecognized or ambiguous CLI option forms.
pub fn is_read_only(args: &[String]) -> bool {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    match a.first() {
        Some(&"api") => {
            let mut method: Option<String> = None;
            let mut hostname: Option<&str> = None;
            let mut has_fields = false;
            let mut raw_fields: Vec<&str> = Vec::new();
            let mut typed_fields: Vec<&str> = Vec::new();
            let mut endpoint: Option<&str> = None;
            let mut after_dash = false;
            let mut i = 1;
            while i < a.len() {
                let arg = a[i];
                if after_dash {
                    if endpoint.replace(arg).is_some() {
                        return false;
                    }
                    i += 1;
                    continue;
                }
                match arg {
                    "--" => after_dash = true,
                    "--include" | "--paginate" => {}
                    "-X" | "--method" => {
                        let Some(val) = a.get(i + 1) else {
                            return false;
                        };
                        if method.replace(val.to_ascii_uppercase()).is_some() {
                            return false;
                        }
                        i += 1;
                    }
                    s if s.starts_with("--method=") => {
                        let val = &s[9..];
                        if val.is_empty() || method.replace(val.to_ascii_uppercase()).is_some() {
                            return false;
                        }
                    }
                    "-H" | "--header" => {
                        if a.get(i + 1).is_none_or(|v| v.is_empty()) {
                            return false;
                        }
                        i += 1;
                    }
                    s if s.starts_with("--header=") => {
                        if s.split_once('=').is_none_or(|(_, v)| v.is_empty()) {
                            return false;
                        }
                    }
                    "--hostname" => {
                        let Some(val) = a.get(i + 1).copied() else {
                            return false;
                        };
                        if val.is_empty() || hostname.replace(val).is_some() {
                            return false;
                        }
                        i += 1;
                    }
                    s if s.starts_with("--hostname=") => {
                        let val = &s[11..];
                        if val.is_empty() || hostname.replace(val).is_some() {
                            return false;
                        }
                    }
                    "-f" | "--raw-field" => {
                        let Some(val) = a.get(i + 1) else {
                            return false;
                        };
                        has_fields = true;
                        raw_fields.push(val);
                        i += 1;
                    }
                    s if s.starts_with("--raw-field=") => {
                        has_fields = true;
                        raw_fields.push(&s[12..]);
                    }
                    "-F" | "--field" => {
                        let Some(val) = a.get(i + 1) else {
                            return false;
                        };
                        has_fields = true;
                        typed_fields.push(val);
                        i += 1;
                    }
                    s if s.starts_with("--field=") => {
                        has_fields = true;
                        typed_fields.push(&s[8..]);
                    }
                    // Fail closed on --input, attached short flags (-XDELETE, -fbody=x), or any unknown flag.
                    s if s.starts_with('-') => return false,
                    pos => {
                        if endpoint.replace(pos).is_some() {
                            return false;
                        }
                    }
                }
                i += 1;
            }
            let Some(endpoint) = endpoint else {
                return false;
            };
            // Raw `gh api` GraphQL exception is bound strictly to the default provider's
            // `"graphql"` endpoint; resolved non-default GraphQL endpoints use
            // `Gh::graphql_read_with_token`.
            if endpoint == "graphql"
                && hostname.is_none_or(|h| h.eq_ignore_ascii_case(GITHUB_HOST))
                && matches!(method.as_deref(), None | Some("POST"))
            {
                if typed_fields.iter().any(|f| {
                    f.split_once('=').is_some_and(|(k, _)| {
                        k.eq_ignore_ascii_case("query") || k.eq_ignore_ascii_case("operationName")
                    })
                }) {
                    return false;
                }
                let mut query: Option<&str> = None;
                for field in &raw_fields {
                    let Some((key, val)) = field.split_once('=') else {
                        return false;
                    };
                    if key.eq_ignore_ascii_case("operationName") {
                        return false;
                    }
                    if key.eq_ignore_ascii_case("query")
                        && (key != "query" || query.replace(val).is_some())
                    {
                        return false;
                    }
                }
                return query.is_some_and(is_single_read_only_graphql_query);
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
    fn token_host(&self) -> Option<&str> {
        self.0.token_host()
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
        if stdin.is_some() || !is_read_only(&args) {
            return Err(Error::Invalid(format!(
                "dry run: refused `gh {}`",
                args.join(" ")
            )));
        }
        self.0.exec_with_token(args, stdin, token).await
    }

    async fn graphql_read_with_token(
        &self,
        endpoint: &GraphqlEndpoint,
        query: &str,
        vars: &[(&str, String)],
        token: Option<&str>,
    ) -> Result<Output> {
        if !vars.iter().all(|(k, _)| is_valid_graphql_var_name(k))
            || !is_single_read_only_graphql_query(query)
        {
            return Err(Error::Invalid(format!(
                "dry run: refused GraphQL read at `{}`",
                endpoint.as_str()
            )));
        }
        self.0
            .graphql_read_with_token(endpoint, query, vars, token)
            .await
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
async fn rest_core<G: Gh>(gh: &G, host: &str) -> Result<RestCore> {
    let v: Value = if host.eq_ignore_ascii_case(GITHUB_HOST) {
        get(gh, "rate_limit").await?
    } else {
        let t = text(gh, s(&["api", "--hostname", host, "rate_limit"])).await?;
        serde_json::from_str(&t).map_err(|e| Error::Response {
            what: "rate_limit".into(),
            msg: e.to_string(),
        })?
    };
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
    check_auth_on(gh, GITHUB_HOST).await
}

/// Fail clearly unless `gh` runs and is signed in to `host` (a GitHub Enterprise host for a
/// repository its profile serves there; hgl-ai#1220).
pub async fn check_auth_on<G: Gh>(gh: &G, host: &str) -> Result<()> {
    let args = s(&["auth", "status", "--hostname", host]);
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
        Error::Auth(format!(
            "`gh` is not signed in to {host} for this user; run `gh auth login` or set GH_TOKEN"
        ))
    };
    let diagnostics = format!("{}\n{}", out.stderr, out.stdout);
    // `gh auth status` proves the token with a REST request. A spent REST quota makes
    // GitHub refuse that request, and gh then reports a bad token without the rate-limit
    // text (older releases) or with it (later ones). Preserve a rate limit it names and
    // add the reset time from the free quota endpoint.
    if is_rate_limit_text(&diagnostics) {
        let core = rest_core(gh, host).await;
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
    let core = rest_core(gh, host).await;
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
pub(crate) const MAX_PAGES: usize = crate::forge::http::MAX_PAGES;

/// Every page of a paginated read (GET), each as returned: one `gh api --include` per page,
/// the next named by the answer's `Link` header, so a runner that checks before each call
/// ([`crate::guard::Checked`]) checks before each page (r5's finding 11 on #257). A next page
/// elsewhere than GitHub's API (or the first page's origin) is not followed.
pub async fn get_pages<G: Gh>(gh: &G, path: &str) -> Result<Vec<Value>> {
    let origin = origin_of(path).unwrap_or(API_ORIGIN).to_string();
    let over_cap = || Error::Response {
        what: path.into(),
        msg: format!("more than {MAX_PAGES} pages"),
    };
    // A next page that is not followed leaves the read incomplete: a failed read, never the
    // pages so far as the whole (r5's F11 at b8b0ef2b on #257).
    let same_origin = |n: &str| {
        if origin_of(n) == Some(origin.as_str()) {
            return Ok(());
        }
        Err(Error::Response {
            what: path.into(),
            msg: format!(
                "the next page is elsewhere ({}); not followed",
                n.chars().take(80).collect::<String>()
            ),
        })
    };
    let mut pages = Pages::new(
        path.to_string(),
        Paging {
            what: path,
            links: Links::Guarded(&same_origin),
            max_pages: MAX_PAGES,
            max_total: usize::MAX,
            over_cap: Some(&over_cap),
        },
    );
    let mut values = Vec::new();
    while let Some(p) = pages.next_url()? {
        let reply = Reply::from_included(&text(gh, s(&["api", "--include", &p])).await?);
        pages.receive(&reply)?;
        values.extend(parse_stream(path, &reply.body)?);
        pages.advance(&reply, Flow::Follow)?;
    }
    Ok(values)
}

/// Every page of a bounded paginated read through `transport`, bodies joined: each page
/// asked for with what is left of `max`, the next named by the page's `Link` header and
/// refused by `guard` with its own error. A first page that is absent is
/// [`Error::BoundedReadNotFound`]; a later one, an empty page, and more than [`MAX_PAGES`]
/// pages (as [`Error::ResponseTooLarge`]) fail the read.
pub(crate) async fn read_bounded_pages<T: Transport + ?Sized>(
    transport: &T,
    first: String,
    max: usize,
    guard: &(dyn Fn(&str) -> Result<()> + Send + Sync),
) -> Result<String> {
    let over_cap = || Error::ResponseTooLarge;
    let mut pages = Pages::new(
        first,
        Paging {
            what: "bounded GitHub response",
            links: Links::Guarded(guard),
            max_pages: MAX_PAGES,
            max_total: max,
            over_cap: Some(&over_cap),
        },
    );
    let mut text = String::new();
    while let Some(url) = pages.next_url()? {
        let reply = transport
            .send(Request::get(&url, JSON, None, max - text.len()))
            .await
            .map_err(|error| match error {
                Error::BoundedReadNotFound if pages.number() > 1 => {
                    crate::invalid("missing continuation of bounded GitHub response")
                }
                error => error,
            })?;
        pages.receive(&reply)?;
        if reply.body.trim().is_empty() {
            return Err(crate::invalid("empty bounded GitHub page"));
        }
        text.push_str(&reply.body);
        pages.advance(&reply, Flow::Follow)?;
    }
    Ok(text)
}

/// The `gh` runner as a [`Transport`] (CRATE-2): a `GET` is one bounded `gh api --include`
/// read ([`Gh::read_bounded_page`], or [`Gh::read_bounded_page_with_token`] with a role
/// credential), so a checked runner checks before each page. A failed run is the runner's
/// error ([`Error::BoundedReadNotFound`] for a `404`). The runner sends its own credential
/// and media type: a request that names an authorization, a write and a body are refused.
pub(crate) struct GhTransport<'a, G: ?Sized> {
    gh: &'a G,
    /// `None`: the runner's own read; `Some`: the role credential override, as given.
    role: Option<Option<&'a str>>,
}

impl<'a, G: Gh + ?Sized> GhTransport<'a, G> {
    /// Reads with the runner's own credential.
    pub(crate) fn runner(gh: &'a G) -> Self {
        Self { gh, role: None }
    }

    /// Reads with a role credential override when `token` is `Some`.
    pub(crate) fn with_token(gh: &'a G, token: Option<&'a str>) -> Self {
        Self {
            gh,
            role: Some(token),
        }
    }
}

impl<G: Gh + ?Sized> Transport for GhTransport<'_, G> {
    fn send<'b>(&'b self, request: Request<'b>) -> Boxed<'b, Result<Reply>> {
        Box::pin(async move {
            if request.method != Method::Get
                || request.body.is_some()
                || request.authorization.is_some()
            {
                return Err(Error::Unsupported(
                    "the gh runner transport reads (GET) with its own credential".into(),
                ));
            }
            let raw = match self.role {
                None => {
                    self.gh
                        .read_bounded_page(request.url, true, request.max)
                        .await?
                }
                Some(token) => {
                    self.gh
                        .read_bounded_page_with_token(request.url, true, request.max, token)
                        .await?
                }
            };
            Ok(Reply::from_included(&raw))
        })
    }
}

/// GitHub's REST API, where a relative path goes.
const API_ORIGIN: &str = GITHUB_API_BASE;

/// `https://host[:port]` of an HTTPS URL (rejecting `http://`, userinfo, empty authority).
pub(crate) fn https_origin_of(url: &str) -> Option<&str> {
    let rest = url.strip_prefix("https://")?;
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains('@') {
        return None;
    }
    Some(&url[..url.len() - rest.len() + end])
}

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

pub(crate) use crate::forge::http::split_included;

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
    let endpoint = GraphqlEndpoint::default_github();
    Box::pin(graphql_pages_at(gh, &endpoint, query, vars, paginate, None)).await
}

pub(crate) async fn graphql_at<G: Gh>(
    gh: &G,
    endpoint: &GraphqlEndpoint,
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
    let endpoint = GraphqlEndpoint::default_github();
    Box::pin(graphql_pages_at(
        gh, &endpoint, query, vars, paginate, reserve,
    ))
    .await
}

pub(crate) async fn graphql_pages_at<G: Gh>(
    gh: &G,
    endpoint: &GraphqlEndpoint,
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
            crate::forge::github::round::parse_rate(&page["data"])?.before_next_page(floor)?;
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
    endpoint: &GraphqlEndpoint,
    query: &str,
    vars: &[(&str, String)],
    reserve: Option<u64>,
) -> Result<Vec<Value>> {
    let out = gh
        .graphql_read_with_token(endpoint, query, vars, None)
        .await?;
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
            return Err(Error::GraphqlReserve(crate::forge::RateLimit {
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
    #[cfg(feature = "integration-tests")]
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
        /// The remote (URL) of each conditional branch update, in order.
        pub remotes: Mutex<Vec<String>>,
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
        /// The `body` field of the JSON each run sent on standard input, for runs whose
        /// arguments contain `fragment` (a comment posted through the forge port).
        pub fn sent_bodies(&self, fragment: &str) -> Vec<String> {
            self.inputs
                .lock()
                .unwrap()
                .iter()
                .filter(|(args, _)| args.contains(fragment))
                .filter_map(|(_, input)| serde_json::from_str::<serde_json::Value>(input).ok())
                .filter_map(|v| v["body"].as_str().map(str::to_owned))
                .collect()
        }
        pub fn recorded_tokens(&self) -> Vec<(String, Option<String>)> {
            self.tokens.lock().unwrap().clone()
        }
    }

    impl Gh for FakeGh {
        scripted_landing!();
        /// Scripted: the call `git-push-if BRANCH COMMIT EXPECTED` (or `git-delete-if BRANCH
        /// EXPECTED`) is answered by the rules, after the guards; an answer that says
        /// "up-to-date" is [`BranchUpdated::AlreadyThere`] and a refusal is an error, as the
        /// real push's would be.
        async fn update_branch_if(
            &self,
            update: &BranchUpdate<'_>,
            guards: &[crate::guard::Guard<'_>],
        ) -> Result<BranchUpdated> {
            let args = match update.commit {
                Some(commit) => vec![
                    "git-push-if".to_string(),
                    update.branch.to_string(),
                    commit.to_string(),
                    update.expected.to_string(),
                ],
                None => vec![
                    "git-delete-if".to_string(),
                    update.branch.to_string(),
                    update.expected.to_string(),
                ],
            };
            let shown = args.join(" ");
            for guard in guards {
                guard.check(&shown).await?;
            }
            self.remotes.lock().unwrap().push(update.url.to_owned());
            let out = self.exec_with_token(args, None, update.token).await?;
            if !out.ok {
                return Err(Error::Command {
                    args: shown,
                    msg: out.stderr,
                });
            }
            Ok(if out.stdout.contains("up-to-date") {
                BranchUpdated::AlreadyThere
            } else {
                BranchUpdated::Done
            })
        }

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
        // The refusal names the real requirement, and the forge route around it (hgl-ai#1262).
        assert!(matches!(
            launch(),
            Err(Error::Auth(m)) if m.contains("GitHub credential") && m.contains("[forge]")
        ));
        std::fs::write(&path, "github.com:\n  oauth_token: fixture\n").unwrap();
        assert!(launch().is_ok());
    }

    /// r5's finding 11 on #257: one request per page, the next from the `Link` header (only
    /// on the same origin), GraphQL from `pageInfo`; output without headers is one page.
    /// A runner that records which bounded read each page went through.
    struct Which(fake::FakeGh, std::sync::Mutex<Vec<&'static str>>);

    impl Gh for Which {
        async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<Output> {
            self.0.exec(args, stdin).await
        }

        async fn read_bounded_page(
            &self,
            path: &str,
            include_headers: bool,
            max: usize,
        ) -> Result<String> {
            self.1.lock().unwrap().push("runner");
            self.0.read_bounded_page(path, include_headers, max).await
        }

        async fn read_bounded_page_with_token(
            &self,
            path: &str,
            include_headers: bool,
            max: usize,
            token: Option<&str>,
        ) -> Result<String> {
            self.1.lock().unwrap().push("role");
            self.0
                .read_bounded_page_with_token(path, include_headers, max, token)
                .await
        }
    }

    #[tokio::test]
    async fn the_gh_transport_reads_one_included_page_and_refuses_the_rest() {
        let url = "https://api.github.com/repos/o/r/issues";
        let answer =
            "HTTP/2.0 200 OK\r\nLink: <https://api.github.com/x?page=2>; rel=\"next\"\r\n\r\n[1]";
        let gh = Which(
            fake::FakeGh::default().on(&format!("--include -- {url}"), answer),
            Default::default(),
        );
        let reply = GhTransport::runner(&gh)
            .send(Request::get(url, JSON, None, 1 << 10))
            .await
            .unwrap();
        assert_eq!(reply.status, 200);
        assert_eq!(
            reply.header("link"),
            Some("<https://api.github.com/x?page=2>; rel=\"next\"")
        );
        assert_eq!(reply.body, "[1]");
        GhTransport::with_token(&gh, Some("role-token"))
            .send(Request::get(url, JSON, None, 1 << 10))
            .await
            .unwrap();
        GhTransport::with_token(&gh, None)
            .send(Request::get(url, JSON, None, 1 << 10))
            .await
            .unwrap();
        assert_eq!(*gh.1.lock().unwrap(), ["runner", "role", "role"]);
        let tokens: Vec<_> = gh.0.recorded_tokens().into_iter().map(|(_, t)| t).collect();
        assert_eq!(tokens, [None, Some("role-token".to_owned()), None]);
        // Each page is bounded by the runner: an answer over `max` is too large.
        let err = GhTransport::runner(&gh)
            .send(Request::get(url, JSON, None, 8))
            .await
            .unwrap_err();
        assert!(matches!(err, Error::ResponseTooLarge), "{err:?}");

        let body = serde_json::json!({});
        let calls = gh.0.calls().len();
        for request in [
            Request::write(Method::Post, url, Some(&body), None, 1 << 10),
            Request::write(Method::Delete, url, None, None, 1 << 10),
            Request::get(url, JSON, Some("token x"), 1 << 10),
        ] {
            let err = GhTransport::runner(&gh).send(request).await.unwrap_err();
            assert!(matches!(err, Error::Unsupported(_)), "{err:?}");
        }
        assert_eq!(gh.0.calls().len(), calls, "a refused request runs nothing");
    }

    #[tokio::test]
    async fn a_bounded_paged_read_follows_links_on_the_api_and_fails_whole() {
        let first = "repos/o/r/issues";
        let two = "https://api.github.com/repos/o/r/issues?page=2";
        let page = |body: &str, next: Option<&str>| {
            let link = next
                .map(|n| format!("Link: <{n}>; rel=\"next\"\r\n"))
                .unwrap_or_default();
            format!("HTTP/2.0 200 OK\r\n{link}\r\n{body}")
        };
        let gh = fake::FakeGh::default()
            .once(&format!("-- {first}"), &page("[1]", Some(two)))
            .once(&format!("-- {two}"), &page("[2]", None));
        assert_eq!(
            gh.read_bounded(first, true, 1 << 10).await.unwrap(),
            "[1][2]"
        );
        assert_eq!(gh.calls().len(), 2);

        // A first page that is absent is a missing resource; a later one fails the read.
        let gh = fake::FakeGh::default().fail(&format!("-- {first}"), "HTTP 404: Not Found");
        let err = gh.read_bounded(first, true, 1 << 10).await.unwrap_err();
        assert!(matches!(err, Error::BoundedReadNotFound), "{err:?}");
        let gh = fake::FakeGh::default()
            .once(&format!("-- {first}"), &page("[1]", Some(two)))
            .fail(&format!("-- {two}"), "HTTP 404: Not Found");
        let err = gh.read_bounded(first, true, 1 << 10).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("missing continuation of bounded GitHub response"),
            "{err}"
        );

        // A next page off the API is not followed, and an empty page fails the read.
        let gh = fake::FakeGh::default().once(
            &format!("-- {first}"),
            &page(
                "[1]",
                Some("https://elsewhere.example/repos/o/r/issues?page=2"),
            ),
        );
        let err = gh.read_bounded(first, true, 1 << 10).await.unwrap_err();
        assert!(
            err.to_string()
                .contains("invalid next page for bounded GitHub response"),
            "{err}"
        );
        assert_eq!(gh.calls().len(), 1);
        let gh = fake::FakeGh::default().once(&format!("-- {first}"), &page(" ", None));
        let err = gh.read_bounded(first, true, 1 << 10).await.unwrap_err();
        assert!(
            err.to_string().contains("empty bounded GitHub page"),
            "{err}"
        );

        // The pages share one bound: page 2 is asked for with what page 1 left.
        let (one, two_body) = ("1".repeat(80), "2".repeat(130));
        let read = |max: usize| {
            let gh = fake::FakeGh::default()
                .once(&format!("-- {first}"), &page(&one, Some(two)))
                .once(&format!("-- {two}"), &page(&two_body, None));
            async move { gh.read_bounded(first, true, max).await }
        };
        let err = read(200).await.unwrap_err();
        assert!(matches!(err, Error::ResponseTooLarge), "{err:?}");
        assert_eq!(read(260).await.unwrap().len(), 210);
    }

    #[tokio::test]
    async fn pages_one_request_each() {
        let page_two = "https://api.github.com/repositories/5/issues?page=2";
        let last = "<https://api.github.com/x?page=9>; rel=last";
        let included = |body: &str, links: &str| {
            format!(
                "HTTP/2.0 200 OK\r\nContent-Type: application/json\r\nLink: {links}\r\n\r\n{body}"
            )
        };
        let gh = fake::FakeGh::default()
            .once(
                "--include repos/o/r/issues",
                &included("[1]", &format!("<{page_two}>; rel=\"next\"")),
            )
            .once(
                &format!("--include {page_two}"),
                &included(
                    "[2]",
                    "<https://elsewhere.example/issues?page=3>; rel=\"next\"",
                ),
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
        for relation in ["next", r#""next""#] {
            let gh = fake::FakeGh::default()
                .once(
                    "--include repos/o/r/issues",
                    &included("[1]", &format!("{last}, <{page_two}>; rel={relation}")),
                )
                .once(&format!("--include {page_two}"), &included("[2]", last));
            let pages = get_pages(&gh, "repos/o/r/issues").await.unwrap();
            assert_eq!(pages, vec![serde_json::json!([1]), serde_json::json!([2])]);
            assert_eq!(gh.calls().len(), 2, "rel={relation}");
        }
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

    /// A repository's sign-in is checked on its own GitHub host, and so is the quota probe
    /// that tells a spent allowance from a refused token (hgl-ai#1220).
    #[tokio::test]
    async fn check_auth_on_asks_the_repositorys_own_github_host() {
        let ghe = fake::FakeGh::default().on("auth status --hostname ghe.example", "");
        check_auth_on(&ghe, "ghe.example").await.unwrap();
        assert_eq!(ghe.calls(), ["auth status --hostname ghe.example"]);
        let quota = serde_json::json!({
            "resources": {"core": {"limit": 5000, "used": 5000, "remaining": 0, "reset": 1796234989i64}}
        })
        .to_string();
        let limited = fake::FakeGh::default()
            .fail(
                "auth status",
                "ghe.example\n  X Failed to log in to ghe.example using token\n",
            )
            .on("api --hostname ghe.example rate_limit", &quota);
        let e = check_auth_on(&limited, "ghe.example").await.unwrap_err();
        assert!(matches!(&e, Error::RateLimited(_)), "{e}");
        assert!(
            limited
                .calls()
                .iter()
                .all(|c| c.contains("--hostname ghe.example")),
            "{:?}",
            limited.calls()
        );
        let refused = fake::FakeGh::default().fail("auth status", "HTTP 401: Bad credentials");
        let e = check_auth_on(&refused, "ghe.example").await.unwrap_err();
        assert!(
            e.to_string().contains("not signed in to ghe.example"),
            "{e}"
        );
    }

    /// The executor of a repository GitHub does not serve refuses every run before any
    /// credential is looked for: an ambient one found changes nothing (hgl-ai#1220).
    #[tokio::test]
    async fn a_no_github_executor_refuses_before_credential_discovery() {
        let mut discovered = false;
        let refused = GhLaunch::NoGithub.command("gh", || {
            discovered = true;
            true
        });
        assert!(matches!(refused, Err(Error::Auth(_))));
        assert!(!discovered, "no credential discovery");
        let gh = GhCli {
            launch: GhLaunch::NoGithub,
            token: Some("synthetic-ambient".into()),
            ..GhCli::default()
        };
        let e = gh
            .exec(s(&["auth", "status", "--hostname", "github.com"]), None)
            .await
            .unwrap_err();
        assert!(
            matches!(&e, Error::Auth(m) if !m.contains("synthetic")),
            "{e:?}"
        );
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
