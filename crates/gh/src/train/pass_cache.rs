//! Pass-scoped read deduplication for [`super::GateAdapter`] (hgl-ai#752).
//!
//! Only immutable commit-SHA reads and within-pass PR/issue/check metadata are
//! kept, and only for the duration of a single train pass. Mutable head/main
//! reads (`pulls/<n>` JSON, `git/ref/heads/main`), write operations, and all
//! authoritative landing (`hgl-ai gh land`) checks stay uncached.

use std::collections::HashMap;
use std::sync::Mutex;

use crate::exec::{Gh, GraphqlEndpoint, LandingWrite, MergeRequest, Output};
use crate::guard::Guard;
use crate::{Error, Result};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Exec {
        token_scope: Option<u64>,
        args: Vec<String>,
    },
    Bounded {
        token_scope: Option<u64>,
        path: String,
        include_headers: bool,
    },
}

fn token_scope(token: Option<&str>) -> Option<u64> {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    token?.hash(&mut h);
    Some(h.finish())
}

/// Wraps a [`Gh`] runner with an in-memory cache scoped to one train pass.
pub(super) struct PassCacheGh<'a, G> {
    inner: &'a G,
    exec_cache: Mutex<HashMap<Key, Output>>,
    bounded_cache: Mutex<HashMap<Key, String>>,
}

impl<'a, G: Gh> PassCacheGh<'a, G> {
    pub(super) fn new(inner: &'a G) -> Self {
        Self {
            inner,
            exec_cache: Mutex::new(HashMap::new()),
            bounded_cache: Mutex::new(HashMap::new()),
        }
    }
}

fn hex40(s: &str) -> bool {
    s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn cacheable_path(path: &str, accept: Option<&str>) -> bool {
    let bare = path.strip_prefix("https://api.github.com/").unwrap_or(path);
    let (route, query) = bare.split_once('?').unwrap_or((bare, ""));
    let segs: Vec<&str> = route.split('/').collect();

    // Pagination links from GitHub may use `repositories/<id>/...` instead of `repos/<o>/<r>/...`.
    let rest = match segs.as_slice() {
        ["repos", o, r, rest @ ..] if !o.is_empty() && !r.is_empty() => rest,
        ["repositories", id, rest @ ..] if digits(id) => rest,
        _ => return false,
    };

    match rest {
        // Immutable SHA-to-SHA comparison.
        ["compare", spec] => spec
            .split_once("...")
            .is_some_and(|(a, b)| hex40(a) && hex40(b)),
        // Immutable commit object.
        ["git", "commits", sha] => hex40(sha),
        // Commit-keyed checks & statuses.
        ["commits", sha, "check-runs" | "status"] => hex40(sha),
        // Open PR list (peer discovery in `stack::predecessor`).
        ["pulls"] => query.split('&').any(|p| p == "state=open"),
        // PR files list or PR diff (never JSON `pulls/<n>`).
        ["pulls", n, "files"] => digits(n),
        ["pulls", n] => {
            digits(n)
                && accept.is_some_and(|a| a.eq_ignore_ascii_case("application/vnd.github.v3.diff"))
        }
        // Issue metadata, labels, and risk-high events (not issue comments).
        ["issues", n] | ["issues", n, "labels" | "events"] => digits(n),
        _ => false,
    }
}

fn cacheable_exec(args: &[String]) -> bool {
    let mut it = args.iter().map(String::as_str);
    if it.next() != Some("api") {
        return false;
    }
    let Some(first) = it.next() else {
        return false;
    };
    if first == "graphql" {
        return args.iter().any(|a| {
            a.starts_with("query=query ClosingIssues(")
                || a.starts_with("query=query ReviewThreads(")
        });
    }
    let mut path = None;
    let mut accept = None;
    let mut cur = Some(first);
    while let Some(a) = cur {
        match a {
            "--include" => {}
            "--method" | "-X" => {
                if it.next() != Some("GET") {
                    return false;
                }
            }
            "--hostname" => {
                if it.next() != Some("github.com") {
                    return false;
                }
            }
            "-H" | "--header" => {
                let Some(h) = it.next() else {
                    return false;
                };
                let Some(val) = h
                    .get(..7)
                    .filter(|p| p.eq_ignore_ascii_case("accept:"))
                    .map(|_| h[7..].trim())
                else {
                    return false;
                };
                accept = Some(val);
            }
            "--" => {
                path = it.next();
                if it.next().is_some() {
                    return false;
                }
                break;
            }
            s if s.starts_with('-') => return false,
            s if path.is_none() => path = Some(s),
            _ => return false,
        }
        cur = it.next();
    }
    path.is_some_and(|p| cacheable_path(p, accept))
}

impl<G: Gh> Gh for PassCacheGh<'_, G> {
    async fn update_branch_if(
        &self,
        url: &str,
        branch: &str,
        commit: &str,
        expected: &str,
        token: Option<&str>,
    ) -> Result<()> {
        self.inner
            .update_branch_if(url, branch, commit, expected, token)
            .await
    }

    async fn push_release_tag(
        &self,
        full: &str,
        tag: &str,
        commit: &str,
        main: &str,
        guard: Guard<'_>,
    ) -> Result<()> {
        self.inner
            .push_release_tag(full, tag, commit, main, guard)
            .await
    }

    fn git_read_token(&self) -> Option<&str> {
        self.inner.git_read_token()
    }

    fn token_host(&self) -> Option<&str> {
        self.inner.token_host()
    }

    fn git_write_token(&self) -> Result<Option<&str>> {
        self.inner.git_write_token()
    }

    async fn landing_write(&self, request: &MergeRequest, write: LandingWrite) -> Result<Output> {
        self.inner.landing_write(request, write).await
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
        if stdin.is_some() || !cacheable_exec(&args) {
            return self.inner.exec_with_token(args, stdin, token).await;
        }
        let key = Key::Exec {
            token_scope: token_scope(token),
            args: args.clone(),
        };
        if let Some(hit) = self
            .exec_cache
            .lock()
            .expect("pass cache poisoned")
            .get(&key)
            .cloned()
        {
            return Ok(hit);
        }
        let out = self.inner.exec_with_token(args, None, token).await?;
        if out.ok {
            self.exec_cache
                .lock()
                .expect("pass cache poisoned")
                .insert(key, out.clone());
        }
        Ok(out)
    }

    async fn graphql_read_with_token(
        &self,
        endpoint: &GraphqlEndpoint,
        query: &str,
        vars: &[(&str, String)],
        token: Option<&str>,
    ) -> Result<Output> {
        self.inner
            .graphql_read_with_token(endpoint, query, vars, token)
            .await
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
        if !cacheable_path(path, None) {
            return self
                .inner
                .read_bounded_page_with_token(path, include_headers, max, token)
                .await;
        }
        let key = Key::Bounded {
            token_scope: token_scope(token),
            path: path.to_owned(),
            include_headers,
        };
        if let Some(hit) = self
            .bounded_cache
            .lock()
            .expect("pass cache poisoned")
            .get(&key)
            .cloned()
        {
            if hit.len() > max {
                return Err(Error::ResponseTooLarge);
            }
            return Ok(hit);
        }
        let out = self
            .inner
            .read_bounded_page_with_token(path, include_headers, max, token)
            .await?;
        self.bounded_cache
            .lock()
            .expect("pass cache poisoned")
            .insert(key, out.clone());
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::PassCacheGh;
    use crate::exec::Gh;
    use crate::exec::fake::FakeGh;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[tokio::test]
    async fn caches_immutable_and_pass_reads_but_never_mutable_heads_or_writes() {
        let sha1 = "a".repeat(40);
        let sha2 = "b".repeat(40);
        let gh = FakeGh::default()
            .on("compare/", r#"{"ahead_by":0}"#)
            .on("/check-runs", r#"{"check_runs":[]}"#)
            .on("/status", r#"{"statuses":[]}"#)
            .on("git/commits/", r#"{"parents":[]}"#)
            .on("pulls?state=open", "[]")
            .on("pulls/7/files", "[]")
            .on(
                "Accept: application/vnd.github.v3.diff",
                "diff --git a/x b/x",
            )
            .on("repos/o/r/pulls/7", r#"{"number":7,"state":"open"}"#)
            .on("issues/7/labels", "[]")
            .on("issues/7/events", "[]")
            .on("issues/7/comments", "[]")
            .on("repos/o/r/issues/7", r#"{"number":7,"labels":[]}"#)
            .on("git/ref/heads/main", r#"{"object":{"sha":"dead"}}"#)
            .on("ClosingIssues", r#"{"data":{}}"#)
            .on("ReviewThreads", r#"{"data":{}}"#)
            .on("TrainReady", r#"{"data":{}}"#)
            .push_fail_once("pulls/8/files", "rate limit")
            .on("pulls/8/files", "[]");
        let cached = PassCacheGh::new(&gh);

        let cacheable_calls = [
            args(&[
                "api",
                "--hostname",
                "github.com",
                "--",
                &format!("repos/o/r/compare/{sha1}...{sha2}?per_page=100"),
            ]),
            args(&[
                "api",
                &format!("repos/o/r/commits/{sha1}/check-runs?filter=latest"),
            ]),
            args(&[
                "api",
                &format!("repos/o/r/commits/{sha1}/status?per_page=100"),
            ]),
            args(&["api", &format!("repos/o/r/git/commits/{sha1}")]),
            args(&["api", "repos/o/r/pulls?state=open&per_page=100"]),
            args(&["api", "repos/o/r/pulls/7/files?per_page=100"]),
            args(&[
                "api",
                "-H",
                "Accept: application/vnd.github.v3.diff",
                "repos/o/r/pulls/7",
            ]),
            args(&["api", "repos/o/r/issues/7"]),
            args(&["api", "repos/o/r/issues/7/labels?per_page=100"]),
            args(&["api", "repos/o/r/issues/7/events?per_page=100"]),
            args(&[
                "api",
                "graphql",
                "-f",
                "query=query ClosingIssues($owner:String!) { }",
            ]),
            args(&[
                "api",
                "graphql",
                "-f",
                "query=query ReviewThreads($owner:String!) { }",
            ]),
        ];
        for call in &cacheable_calls {
            assert!(cached.exec(call.clone(), None).await.unwrap().ok);
            assert!(cached.exec(call.clone(), None).await.unwrap().ok);
        }
        assert_eq!(gh.calls().len(), cacheable_calls.len());

        let page_path = "repos/o/r/pulls/7/files?per_page=100";
        cached
            .read_bounded_page(page_path, true, 1024)
            .await
            .unwrap();
        cached
            .read_bounded_page(page_path, true, 1024)
            .await
            .unwrap();
        assert_eq!(gh.calls().len(), cacheable_calls.len() + 1);

        let uncached_calls = [
            args(&["api", "--hostname", "github.com", "--", "repos/o/r/pulls/7"]),
            args(&[
                "api",
                "--hostname",
                "github.com",
                "--",
                "repos/o/r/git/ref/heads/main",
            ]),
            args(&["api", "repos/o/r/issues/7/comments?per_page=100"]),
            args(&[
                "api",
                "graphql",
                "-f",
                "query=query TrainReady($r0:String!) { }",
            ]),
            args(&["api", "-X", "POST", "repos/o/r/pulls/7/files"]),
        ];
        let before = gh.calls().len();
        for call in &uncached_calls {
            assert!(cached.exec(call.clone(), None).await.unwrap().ok);
            assert!(cached.exec(call.clone(), None).await.unwrap().ok);
        }
        cached
            .read_bounded_page("repos/o/r/pulls/7", false, 1024)
            .await
            .unwrap();
        cached
            .read_bounded_page("repos/o/r/pulls/7", false, 1024)
            .await
            .unwrap();
        assert_eq!(gh.calls().len() - before, uncached_calls.len() * 2 + 2);

        // Failed commands and calls with stdin must not be cached.
        let fail_call = args(&["api", "repos/o/r/pulls/8/files?per_page=100"]);
        assert!(!cached.exec(fail_call.clone(), None).await.unwrap().ok);
        assert!(cached.exec(fail_call, None).await.unwrap().ok);
        let with_stdin = args(&["api", "repos/o/r/issues/7"]);
        assert!(
            cached
                .exec(with_stdin.clone(), Some(b"{}".to_vec()))
                .await
                .unwrap()
                .ok
        );
        assert!(
            cached
                .exec(with_stdin, Some(b"{}".to_vec()))
                .await
                .unwrap()
                .ok
        );
    }
}
