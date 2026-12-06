//! The check before each GitHub write of a landing (hgl-ai#123, the fencing design,
//! section 2): the landing lock confirmed ours and the hold read right before the call
//! (update-branch, the merge request, the comment, the pin tree, commit, branch and pull
//! request). A lost lease is [`Error::LeaseLost`], an active hold [`Error::Held`]; the call
//! is not made. A hold raised or a lease lost after the check does not stop the one call
//! that follows (accepted: one GitHub call per landing). Hub writes are not held: they record
//! what GitHub answered, and the landing record's are fenced instead ([`crate::lock`]).

use std::future::Future;
use std::pin::Pin;

use hgl_ai_bus::Bus;
use serde_json::Value;

use crate::exec::{self, BranchUpdate, BranchUpdated, Gh, Output};
use crate::forge::hold_active;
use crate::{Error, Result};

/// The hub state key carrying an active API rate-limit or operator hold.
pub const KEY_HOLD: &str = "hold";

/// Confirming that a landing lease is still held before a forge write (`docs/design.md` §13,
/// hgl-ai#949). Implemented by [`crate::lock::LandLock`] in the gate group.
pub trait LeaseCheck: Sync {
    fn confirm<'a>(
        &'a self,
        before: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<()>> + Send + 'a>>;
}

/// Read the hub hold now. `Some(until)` while it holds, bounded to 80 characters.
pub async fn hold_now(bus: &Bus) -> Result<Option<String>> {
    Ok(bus
        .state_get(KEY_HOLD)
        .await?
        .filter(|h| hold_active(&h.value, chrono::Utc::now()))
        .map(|h| h.value.trim().chars().take(80).collect()))
}

/// The landing's hub and its lock, if any: what each write is checked against.
#[derive(Clone, Copy)]
pub struct Guard<'a> {
    bus: Option<&'a Bus>,
    lock: Option<&'a dyn LeaseCheck>,
}

impl<'a> Guard<'a> {
    /// A guard over `bus` (the hold) and `lock` (the lease). Without the hub nothing is
    /// read (a dry run); without a lock no lease is confirmed (a write outside a landing,
    /// such as the pin pull request's branch, which the hold still stops).
    pub fn new(bus: Option<&'a Bus>, lock: Option<&'a dyn LeaseCheck>) -> Guard<'a> {
        Guard { bus, lock }
    }

    pub fn bus(&self) -> Option<&'a Bus> {
        self.bus
    }

    /// Confirm the landing lock lease alone (without blocking on an active hold).
    pub(crate) async fn confirm_lock(&self, before: &str) -> Result<()> {
        if let Some(l) = self.lock {
            l.confirm(before).await?;
        }
        Ok(())
    }

    /// Read the hub hold alone (without re-confirming the lease).
    pub(crate) async fn check_hold(&self, before: &str) -> Result<()> {
        if let Some(b) = self.bus
            && let Some(until) = hold_now(b).await?
        {
            return Err(Error::Held {
                until,
                before: before.to_string(),
            });
        }
        Ok(())
    }

    /// Right before the write `before`: the lease confirmed ours, then the hold read.
    pub async fn check(&self, before: &str) -> Result<()> {
        self.confirm_lock(before).await?;
        self.check_hold(before).await
    }

    /// [`exec::write`], checked.
    pub async fn gh_write<G: Gh>(
        &self,
        gh: &G,
        method: &str,
        path: &str,
        fields: &[(&str, &str)],
    ) -> Result<Value> {
        self.check(&format!("{method} {path}")).await?;
        exec::write(gh, method, path, fields).await
    }

    /// [`exec::write_json`], checked.
    pub async fn gh_write_json<G: Gh>(
        &self,
        gh: &G,
        method: &str,
        path: &str,
        body: &Value,
    ) -> Result<Value> {
        self.check(&format!("{method} {path}")).await?;
        exec::write_json(gh, method, path, body).await
    }
}

/// `gh` with the guard's check right before every call, reads included (the fencing
/// design's I4: no GitHub call without the lease and hold check before it). A call the
/// check stops is a failed read or a write not made: [`Error::Held`] or
/// [`Error::LeaseLost`]. Used for everything a landing does under its lock.
pub struct Checked<'a, G> {
    gh: &'a G,
    g: Guard<'a>,
}

impl<'a, G> Checked<'a, G> {
    pub fn new(gh: &'a G, g: Guard<'a>) -> Checked<'a, G> {
        Checked { gh, g }
    }
}

impl<G: Gh> Gh for Checked<'_, G> {
    async fn update_branch_if(
        &self,
        update: &BranchUpdate<'_>,
        guards: &[Guard<'_>],
    ) -> Result<BranchUpdated> {
        self.g.check("moving a branch conditionally").await?;
        self.gh.update_branch_if(update, guards).await
    }

    async fn push_release_tag(
        &self,
        resolved: &crate::forge::ResolvedRepo,
        tag: &str,
        sha: &str,
        main: &str,
        guard: Guard<'_>,
    ) -> Result<()> {
        self.g.check("pushing owner-authorised release tag").await?;
        self.gh
            .push_release_tag(resolved, tag, sha, main, guard)
            .await
    }

    fn git_read_token(&self) -> Option<&str> {
        self.gh.git_read_token()
    }

    fn token_host(&self) -> Option<&str> {
        self.gh.token_host()
    }

    async fn landing_write(
        &self,
        target: &exec::MergeRequest,
        write: exec::LandingWrite,
    ) -> Result<Output> {
        self.g.check("writing the gated landing").await?;
        self.gh.landing_write(target, write).await
    }

    async fn read_bounded_page(
        &self,
        path: &str,
        include_headers: bool,
        max: usize,
    ) -> Result<String> {
        self.g.check("reading the landing target").await?;
        self.gh.read_bounded_page(path, include_headers, max).await
    }

    async fn read_bounded_page_with_token(
        &self,
        path: &str,
        include_headers: bool,
        max: usize,
        token: Option<&str>,
    ) -> Result<String> {
        self.g.check("reading the landing target").await?;
        self.gh
            .read_bounded_page_with_token(path, include_headers, max, token)
            .await
    }

    async fn exec(&self, args: Vec<String>, stdin: Option<Vec<u8>>) -> Result<Output> {
        let what: String = format!("`gh {}`", args.join(" "))
            .chars()
            .take(120)
            .collect();
        self.g.check(&what).await?;
        self.gh.exec(args, stdin).await
    }

    async fn exec_with_token(
        &self,
        args: Vec<String>,
        stdin: Option<Vec<u8>>,
        token: Option<&str>,
    ) -> Result<Output> {
        let what: String = format!("`gh {}`", args.join(" "))
            .chars()
            .take(120)
            .collect();
        self.g.check(&what).await?;
        self.gh.exec_with_token(args, stdin, token).await
    }

    async fn graphql_read_with_token(
        &self,
        endpoint: &exec::GraphqlEndpoint,
        query: &str,
        vars: &[(&str, String)],
        token: Option<&str>,
    ) -> Result<Output> {
        self.g.check("reading GraphQL state").await?;
        self.gh
            .graphql_read_with_token(endpoint, query, vars, token)
            .await
    }
}

/// Whether `e` is a call the guard stopped (a hold, a lost lease): no answer of GitHub's.
pub fn stopped(e: &Error) -> bool {
    matches!(e, Error::Held { .. } | Error::LeaseLost(_))
}

/// Whether `e` is no answer of GitHub's: a call the guard stopped, or the hub failing while
/// the guard read the hold or the lease (`gh` itself never gives a hub error). A caller that
/// turns GitHub's failures into a verdict propagates these instead (r5's F12 at b8b0ef2b on
/// #257).
pub fn not_github(e: &Error) -> bool {
    stopped(e) || matches!(e, Error::Bus(_) | Error::Unsupported(_))
}
