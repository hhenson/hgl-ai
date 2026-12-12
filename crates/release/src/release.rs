//! `gh release watch SHA`: hold the repository's landing lock (the hub lease of
//! [`LockAcquire`]) while every workflow run on the commit (of one event, `push` by default)
//! finishes, so `main` does not move under a release. Prints each run and the jobs of the
//! release workflows; the last line is `ALL GREEN on <sha8>` or `NOT ALL GREEN on <sha8>`.

use std::time::Duration;
use tokio::time::Instant;

use hgl_ai_bus::Bus;
use serde_json::Value;

use crate::exec::{self, Gh};
use crate::guard::{Checked, Guard, LeaseCheck};
use crate::{Result, Settings, invalid, short};

/// A held hub lock that confirms its lease before writes and releases cleanly when done.
pub trait ReleaseLock: LeaseCheck {
    /// Only a landing lease carries an epoch in the release record's stream.
    fn build_fence(&self) -> Result<&hgl_ai_bus::LandingBuildFence>;

    fn release(self) -> impl std::future::Future<Output = ()> + Send;
}

/// Acquires hub locks for release flows (`release watch`, `bump execute`).
pub trait LockAcquire {
    type Lock: ReleaseLock;

    /// Take the repository's landing lock (`lock.land.<repo>`).
    fn acquire_landing<'a>(
        &'a self,
        bus: &'a Bus,
        s: &'a Settings,
        repo: &'a str,
        what: &'a str,
        wait: Duration,
    ) -> impl std::future::Future<Output = Result<Self::Lock>> + Send + 'a;

    /// Take a named hub lease with the same renewal and ownership checks.
    fn acquire_named<'a>(
        &'a self,
        bus: &'a Bus,
        s: &'a Settings,
        name: &'a str,
        what: &'a str,
        wait: Duration,
    ) -> impl std::future::Future<Output = Result<Self::Lock>> + Send + 'a;
}

mod config;
pub use config::{Config, Entry, config_key, import_config, load, load_publication, plan};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
    pub attempt: u64,
}

/// Runs from `actions/runs` pages.
pub fn runs(pages: &[Value]) -> Vec<Run> {
    pages
        .iter()
        .filter_map(|p| p["workflow_runs"].as_array())
        .flatten()
        .map(parse_run)
        .collect()
}

fn parse_run(r: &Value) -> Run {
    Run {
        id: r.get("id").and_then(Value::as_u64).unwrap_or(0),
        name: r
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        status: r
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        conclusion: r
            .get("conclusion")
            .and_then(Value::as_str)
            .map(String::from),
        attempt: r.get("run_attempt").and_then(Value::as_u64).unwrap_or(1),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Watch {
    /// Not finished: why.
    Waiting(String),
    Done {
        green: bool,
    },
}

/// Finished when every expected workflow has a run and no run is still going.
pub fn evaluate(runs: &[Run], expected: &[String]) -> Watch {
    if runs.is_empty() {
        return Watch::Waiting("no runs yet".into());
    }
    let missing: Vec<&str> = expected
        .iter()
        .filter(|w| !runs.iter().any(|r| &r.name == *w))
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Watch::Waiting(format!("no run yet of {}", missing.join(", ")));
    }
    let busy: Vec<&str> = runs
        .iter()
        .filter(|r| r.status != "completed")
        .map(|r| r.name.as_str())
        .collect();
    if !busy.is_empty() {
        return Watch::Waiting(format!("running: {}", busy.join(", ")));
    }
    Watch::Done {
        green: runs
            .iter()
            .all(|r| r.conclusion.as_deref() == Some("success")),
    }
}

pub fn render(runs: &[Run]) -> String {
    runs.iter()
        .map(|r| {
            format!(
                "{}\t{}\t{}\t{}\t{}\n",
                r.id,
                r.name,
                r.status,
                r.conclusion.as_deref().unwrap_or("-"),
                r.attempt
            )
        })
        .collect()
}

/// `  job <name>: <conclusion or status>` for each job of a run.
pub fn render_jobs(v: &Value) -> String {
    v.get("jobs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|j| {
            let name = j.get("name").and_then(Value::as_str).unwrap_or("");
            let st = j
                .get("conclusion")
                .and_then(Value::as_str)
                .or_else(|| j.get("status").and_then(Value::as_str))
                .unwrap_or("");
            format!("  job {name}: {st}\n")
        })
        .collect()
}

pub fn verdict_line(green: bool, sha: &str) -> String {
    if green {
        format!("ALL GREEN on {}", short(sha))
    } else {
        format!("NOT ALL GREEN on {}", short(sha))
    }
}

#[derive(Debug, Clone)]
pub struct WatchOpts {
    pub repo: String,
    pub event: String,
    pub timeout: Duration,
    pub interval: Duration,
    pub lock_wait: Duration,
    /// Read once, take no lock.
    pub dry_run: bool,
}

/// Watch the runs on `sha`, under the landing lock unless a dry run; the report and
/// whether all are green.
pub async fn watch<G: Gh, L: LockAcquire>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    locks: &L,
    sha: &str,
    o: &WatchOpts,
) -> Result<(String, bool)> {
    hgl_ai_proto::check_head(sha)?;
    let lock = match bus {
        _ if o.dry_run => None,
        Some(bus) => {
            let what = format!("release watch {}", short(sha));
            Some(
                locks
                    .acquire_landing(bus, s, &o.repo, &what, o.lock_wait)
                    .await?,
            )
        }
        None => return Err(invalid("release watch takes the landing lock on the hub")),
    };
    let guard = match &lock {
        Some(lock) => Guard::new(bus, Some(lock)),
        None => Guard::new(None, None),
    };
    let watched = watch_runs(gh, s, sha, o, guard).await;
    if let Some(lock) = lock {
        lock.release().await;
    }
    watched
}

async fn watch_runs<G: Gh>(
    gh: &G,
    s: &Settings,
    sha: &str,
    o: &WatchOpts,
    guard: Guard<'_>,
) -> Result<(String, bool)> {
    let gh = &Checked::new(gh, guard);
    let path = format!(
        "repos/{}/actions/runs?head_sha={sha}&event={}&per_page=50",
        s.full(&o.repo),
        o.event
    );
    let deadline = Instant::now() + o.timeout;
    let (list, green) = loop {
        let list: Vec<_> = exec::actions::workflow_runs(gh, &path)
            .await?
            .iter()
            .filter(|run| run["head_sha"] == sha && run["event"] == o.event)
            .map(parse_run)
            .collect();
        match evaluate(&list, &s.release.workflows) {
            Watch::Done { green } => break (list, green),
            Watch::Waiting(why) => {
                if o.dry_run || Instant::now() + o.interval >= deadline {
                    eprintln!("{why}");
                    break (list, false);
                }
                tokio::time::sleep(o.interval).await;
            }
        }
    };
    let mut report = render(&list);
    for r in list
        .iter()
        .filter(|r| s.release.list_jobs.contains(&r.name))
    {
        let jobs = exec::get(
            gh,
            &format!(
                "repos/{}/actions/runs/{}/jobs?per_page=100",
                s.full(&o.repo),
                r.id
            ),
        )
        .await?;
        report.push_str(&render_jobs(&jobs));
    }
    guard
        .confirm_lock("reporting the release workflow verdict")
        .await?;
    report.push_str(&verdict_line(green, sha));
    report.push('\n');
    Ok((report, green))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{json, settings};

    fn expected() -> Vec<String> {
        settings().release.workflows
    }

    #[test]
    fn finished_and_green() {
        let r = runs(&[json("runs-green.json")]);
        assert_eq!(r.len(), 2);
        assert_eq!(evaluate(&r, &expected()), Watch::Done { green: true });
        assert_eq!(render(&r[..1]), "101\tCI\tcompleted\tsuccess\t1\n");
        assert_eq!(verdict_line(true, &"a".repeat(40)), "ALL GREEN on aaaaaaaa");
    }

    #[test]
    fn waiting_or_red() {
        let r = runs(&[json("runs-green.json")]);
        assert!(
            matches!(evaluate(&r[..1], &expected()), Watch::Waiting(w) if w.contains("Release bundles"))
        );
        assert!(matches!(evaluate(&[], &expected()), Watch::Waiting(_)));
        let mut busy = r.clone();
        busy[1].status = "in_progress".into();
        busy[1].conclusion = None;
        assert!(
            matches!(evaluate(&busy, &expected()), Watch::Waiting(w) if w == "running: Release bundles")
        );
        let mut red = r.clone();
        red[0].conclusion = Some("failure".into());
        assert_eq!(evaluate(&red, &expected()), Watch::Done { green: false });
        assert_eq!(verdict_line(false, "abc"), "NOT ALL GREEN on abc");
    }

    #[test]
    fn jobs() {
        let j = serde_json::json!({"jobs": [{"name": "bundle", "status": "completed", "conclusion": "success"}, {"name": "publish", "status": "queued", "conclusion": null}]});
        assert_eq!(
            render_jobs(&j),
            "  job bundle: success\n  job publish: queued\n"
        );
    }

    fn watch_options() -> WatchOpts {
        WatchOpts {
            repo: "hgl-ai".into(),
            event: "push".into(),
            timeout: Duration::from_secs(10),
            interval: Duration::from_secs(1),
            lock_wait: Duration::ZERO,
            dry_run: true,
        }
    }

    #[tokio::test]
    async fn release_watch_requires_every_page_before_a_verdict() {
        use crate::exec::{GITHUB_API_BASE, fake::FakeGh};
        let mut s = settings();
        s.release.list_jobs.clear();
        let mut first = json("runs-green.json");
        first["total_count"] = 3.into();
        let path = format!(
            "repos/{}/actions/runs?head_sha={}&event=push&per_page=50",
            s.full("hgl-ai"),
            "7".repeat(40)
        );
        let linked = format!(
            "HTTP/2 200 OK\r\nLink: <{GITHUB_API_BASE}/{path}&page=2>; rel=next\r\n\r\n{first}"
        );
        let gh = || FakeGh::default().once(&path, &linked);
        let mut last = first["workflow_runs"][0].clone();
        last["id"] = 103.into();
        last["conclusion"] = "failure".into();
        let failed = serde_json::json!({"total_count":3,"workflow_runs":[last]});
        let sha = "7".repeat(40);
        let opts = watch_options();
        let (report, green) = watch_runs(
            &gh().on("&page=2", &failed.to_string()),
            &s,
            &sha,
            &opts,
            Guard::new(None, None),
        )
        .await
        .unwrap();
        assert!(
            !green && report.contains("103\tCI\tcompleted\tfailure"),
            "{report}"
        );
        for incomplete in [
            gh().fail("&page=2", "untrusted diagnostic"),
            gh().on("&page=2", "{}"),
            gh().on(
                "&page=2",
                &serde_json::json!({"total_count":3,"workflow_runs":[first["workflow_runs"][0]]})
                    .to_string(),
            ),
            FakeGh::default().on(&path, &first.to_string()),
        ] {
            let error = watch_runs(&incomplete, &s, &sha, &opts, Guard::new(None, None))
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("untrusted"));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn losing_the_lease_between_polls_or_during_the_final_read_stops_watch() {
        use crate::exec::fake::FakeGh;

        // The lease is taken over during the first request. No second read
        // or successful verdict may follow, even if that request was green.
        struct TakenOver<'a>(&'a FakeGh);
        impl LeaseCheck for TakenOver<'_> {
            fn confirm<'a>(
                &'a self,
                before: &'a str,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>>
            {
                Box::pin(async move {
                    if !self.0.calls().is_empty() {
                        return Err(crate::Error::LeaseLost(before.into()));
                    }
                    Ok(())
                })
            }
        }
        let mut s = settings();
        s.release.list_jobs.clear();
        let sha = "7".repeat(40);
        let mut opts = watch_options();
        opts.dry_run = false;
        let green = crate::testutil::fixture("runs-green.json");
        for first in [r#"{"total_count":0,"workflow_runs":[]}"#, &green] {
            let gh = FakeGh::default()
                .once("actions/runs?", first)
                .on("actions/runs?", &green);
            let lease = TakenOver(&gh);
            let result = watch_runs(&gh, &s, &sha, &opts, Guard::new(None, Some(&lease))).await;
            assert!(
                matches!(result, Err(crate::Error::LeaseLost(_))),
                "{result:?}"
            );
            assert_eq!(gh.calls().len(), 1);
        }
    }

    #[tokio::test]
    async fn watch_dry_run_skips_lock_and_non_dry_run_requires_bus() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct CountingLocks(AtomicUsize);
        struct DummyLock;

        impl LeaseCheck for DummyLock {
            fn confirm<'a>(
                &'a self,
                _before: &'a str,
            ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send + 'a>>
            {
                Box::pin(async { Ok(()) })
            }
        }

        impl ReleaseLock for DummyLock {
            fn build_fence(&self) -> Result<&hgl_ai_bus::LandingBuildFence> {
                panic!("release watch never writes build records")
            }

            async fn release(self) {}
        }

        impl LockAcquire for CountingLocks {
            type Lock = DummyLock;

            async fn acquire_landing<'a>(
                &'a self,
                _bus: &'a Bus,
                _s: &'a Settings,
                _repo: &'a str,
                _what: &'a str,
                _wait: Duration,
            ) -> Result<DummyLock> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(DummyLock)
            }

            async fn acquire_named<'a>(
                &'a self,
                _bus: &'a Bus,
                _s: &'a Settings,
                _name: &'a str,
                _what: &'a str,
                _wait: Duration,
            ) -> Result<DummyLock> {
                self.0.fetch_add(1, Ordering::SeqCst);
                Ok(DummyLock)
            }
        }

        let s = settings();
        let sha = "7".repeat(40);
        let locks = CountingLocks(AtomicUsize::new(0));
        let gh = crate::exec::ReadOnly(
            crate::exec::fake::FakeGh::default()
                .on(
                    "actions/runs?",
                    &crate::testutil::fixture("runs-green.json"),
                )
                .on("jobs?", r#"{"jobs":[]}"#),
        );
        let mut opts = watch_options();
        let (report, green) = watch(&gh, &s, None, &locks, &sha, &opts).await.unwrap();
        assert!(green, "{report}");
        assert!(report.contains("ALL GREEN on 77777777"), "{report}");
        assert_eq!(locks.0.load(Ordering::SeqCst), 0);

        opts.dry_run = false;
        let err = watch(&gh, &s, None, &locks, &sha, &opts)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("landing lock on the hub"), "{err}");
        assert_eq!(locks.0.load(Ordering::SeqCst), 0);
    }
}
