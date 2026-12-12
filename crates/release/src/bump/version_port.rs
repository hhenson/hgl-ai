//! The GitHub provider's entries for a version publication (FORGE-17, FORGE-12; #837):
//! tag reads, the owner's tag push, the release workflow's runs and dispatch on the tag's
//! ref, and the asset and tap verification of §8 at the release commit.
use std::time::Duration;

use serde_json::{Value, json};

use super::{BumpRepo, Release, execute, get, publish};
use crate::release_back::port::BoxFuture;
use crate::release_back::version::{
    PublicationProof, ReleaseRun, TapJournal, VersionPublicPort, VersionRecord,
};
use crate::{Result, Settings, exec::Gh, guard::Guard, invalid};

/// [`VersionPublicPort`] over `gh` for one public repository. The owner's client makes only
/// the authorised step, the tag push, and names the login that authorises it; the fleet App's
/// client reads tags and runs, starts the workflow and verifies the publication (FORGE-10).
pub struct GhVersionPort<'a, G: Gh> {
    owner: &'a G,
    app: &'a G,
    working: Option<&'a G>,
    settings: &'a Settings,
    release: &'a Release,
    revision: u64,
    guard: Guard<'a>,
    interval: Duration,
    target: BumpRepo,
    expected: Option<(String, String)>,
}

impl<'a, G: Gh> GhVersionPort<'a, G> {
    /// `public` is the public (GitHub) side of the repository, as the release back resolves it.
    pub fn new(
        owner: &'a G,
        app: &'a G,
        settings: &'a Settings,
        (release, revision): (&'a Release, u64),
        guard: Guard<'a>,
        interval: Duration,
        public: crate::forge::ResolvedRepo,
    ) -> Result<Self> {
        Ok(Self {
            owner,
            app,
            working: None,
            settings,
            release,
            revision,
            guard,
            interval,
            target: BumpRepo::from_resolved(public)?,
            expected: None,
        })
    }

    /// Carry the selected bump through every pass, including a wait for release back.
    pub fn for_bump(mut self, commit: String, tag: String) -> Self {
        self.expected = Some((commit, tag));
        self
    }

    /// Use the working profile for blocker reads, including during a resumed publication.
    pub fn with_working(mut self, working: &'a G) -> Self {
        self.working = Some(working);
        self
    }

    fn api(&self, repo: &str) -> Result<String> {
        if !repo.eq_ignore_ascii_case(&self.target.resolved.repo) {
            return Err(invalid("the version port serves another repository"));
        }
        Ok(self.target.api())
    }

    async fn working_blockers(&self, repo: &str) -> Result<()> {
        if super::released_back(self.settings, repo) {
            let client = self
                .working
                .ok_or_else(|| invalid("missing working forge client"))?;
            let working = crate::forge::for_repo(client, self.settings, repo)?;
            working.check_release_blockers(repo).await?;
        }
        Ok(())
    }

    fn recorded(&self, repo: &str, record: &VersionRecord) -> Result<execute::Record> {
        self.api(repo)?;
        let r: execute::Record = serde_json::from_value(json!(record))
            .map_err(|_| invalid("incomplete bump record for publication"))?;
        if r.name != self.release.name(repo) || r.revision != self.revision {
            return Err(invalid(
                "publication requires the original named release revision",
            ));
        }
        Ok(r)
    }

    async fn workflow_id(&self, repo: &str, workflow: &str) -> Result<u64> {
        let ids = publish::workflow_ids(self.app, &self.api(repo)?, self.release).await?;
        self.release
            .trigger
            .workflows
            .iter()
            .zip(ids.iter())
            .find(|(name, _)| *name == workflow)
            .map(|(_, id)| *id)
            .ok_or_else(|| invalid("the release workflow is not configured"))
    }
}

fn field(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_string()
}

impl<G: Gh + Send> VersionPublicPort for GhVersionPort<'_, G> {
    fn check_record(&self, record: &VersionRecord) -> Result<()> {
        if let Some((commit, tag)) = &self.expected
            && (record.landed.as_ref() != Some(commit) || &record.tag != tag)
        {
            return Err(invalid("the recorded bump changed before publication"));
        }
        Ok(())
    }

    fn before_release_back<'a>(&'a self, repo: &'a str) -> BoxFuture<'a, Result<()>> {
        Box::pin(self.working_blockers(repo))
    }

    fn login(&self) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            let user: Value = get(self.owner, &self.target.user_endpoint(), 16 << 10).await?;
            user["login"]
                .as_str()
                .filter(|l| !l.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| invalid("GitHub returned no login"))
        })
    }

    fn preflight<'a>(
        &'a self,
        repo: &'a str,
        record: &'a VersionRecord,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let r = self.recorded(repo, record)?;
            for target in &self.release.targets {
                if let super::Target::HomebrewTap { name, repo, .. } = target {
                    let tap = publish::resolve_authorized_tap(
                        self.app,
                        &self.target,
                        self.settings,
                        repo,
                    )?;
                    crate::forge::github::app::TapAccess::preflight(
                        self.app,
                        self.settings,
                        &tap.resolved,
                        r.merge_targets.contains(name),
                    )
                    .await?;
                }
            }
            Ok(())
        })
    }

    fn workflows(&self) -> Vec<String> {
        self.release.trigger.workflows.clone()
    }

    fn tag_commit<'a>(
        &'a self,
        repo: &'a str,
        tag: &'a str,
    ) -> BoxFuture<'a, Result<Option<String>>> {
        Box::pin(async move {
            if !super::valid_tag(tag) {
                return Err(invalid("invalid release tag"));
            }
            let path = format!("{}/git/ref/tags/{tag}", self.api(repo)?);
            let Some(found) = execute::lookup(self.app, &path).await? else {
                return Ok(None);
            };
            if found["object"]["type"] != "commit" {
                return Err(invalid("release tag does not name a commit"));
            }
            Ok(Some(execute::sha(&found["object"]["sha"])?.to_string()))
        })
    }

    fn preflight_tag<'a>(
        &'a self,
        repo: &'a str,
        record: &'a VersionRecord,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            let api = self.api(repo)?;
            let planned = self.recorded(repo, record)?;
            publish::validate_targets(
                self.app,
                &self.target,
                self.settings,
                self.release,
                &planned,
                commit,
                None,
            )
            .await?;
            publish::preflight(self.app, &api, self.release, commit).await?;
            self.working_blockers(repo).await
        })
    }

    fn push_tag<'a>(
        &'a self,
        repo: &'a str,
        tag: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            self.api(repo)?;
            let main = self.target.main_head(self.owner).await?;
            self.guard
                .check("pushing the owner-authorised release tag")
                .await?;
            self.owner
                .push_release_tag(&self.target.resolved, tag, commit, &main, self.guard)
                .await
                .map_err(crate::redacted_gh_error(
                    "tag push failed; the next pass reads the ref",
                ))
        })
    }

    fn release_runs<'a>(
        &'a self,
        repo: &'a str,
        tag: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<Vec<ReleaseRun>>> {
        Box::pin(async move {
            hgl_ai_proto::check_head(commit)?;
            let api = self.api(repo)?;
            let ids = publish::workflow_ids(self.app, &api, self.release).await?;
            let mut out = Vec::new();
            for (name, id) in self.release.trigger.workflows.iter().zip(ids.iter()) {
                let id = *id;
                let runs = crate::exec::actions::workflow_runs(
                    self.app,
                    &format!("{api}/actions/workflows/{id}/runs?head_sha={commit}&per_page=100"),
                )
                .await?;
                // Any event: a run by push and one by hand on the tag's ref are both adopted.
                for run in publish::tag_runs(&runs, tag, commit, id, None)? {
                    out.push(ReleaseRun {
                        id: run["id"]
                            .as_u64()
                            .filter(|n| *n > 0)
                            .ok_or_else(|| invalid("invalid release run id"))?,
                        workflow: name.clone(),
                        event: field(run, "event"),
                        status: field(run, "status"),
                        conclusion: run["conclusion"].as_str().map(str::to_owned),
                    });
                }
            }
            Ok(out)
        })
    }

    fn dispatch_release<'a>(
        &'a self,
        repo: &'a str,
        workflow: &'a str,
        tag: &'a str,
        intent: &'a str,
        commit: &'a str,
    ) -> BoxFuture<'a, Result<()>> {
        Box::pin(async move {
            hgl_ai_proto::check_head(commit)?;
            if !super::valid_tag(tag) {
                return Err(invalid("invalid release tag"));
            }
            let id = self.workflow_id(repo, workflow).await?;
            let path = format!("{}/actions/workflows/{id}/dispatches", self.api(repo)?);
            let body = json!({"ref": tag, "inputs": {"intent": intent, "release_commit": commit}});
            self.guard
                .check("starting the release workflow on the tag")
                .await?;
            let (out, _) = crate::exec::send_json(self.app, "POST", &path, &body).await?;
            if !out.ok {
                return Err(invalid("GitHub refused the release workflow dispatch"));
            }
            Ok(())
        })
    }

    fn verify_publication<'a>(
        &'a self,
        repo: &'a str,
        record: &'a VersionRecord,
        commit: &'a str,
        journal: &'a mut dyn TapJournal,
    ) -> BoxFuture<'a, Result<PublicationProof>> {
        Box::pin(async move {
            let record = self.recorded(repo, record)?;
            let timeout = hgl_ai_config::parse_duration(&self.release.trigger.timeout)
                .ok_or_else(|| invalid("invalid release timeout"))?;
            let deadline = tokio::time::Instant::now() + timeout;
            let (assets, taps) = publish::verify(
                self.app,
                self.settings,
                self.guard,
                self.release,
                &self.target,
                &record,
                journal,
                commit,
                deadline,
                self.interval,
            )
            .await?;
            Ok(PublicationProof { assets, taps })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec::fake::FakeGh;
    use crate::testutil::settings;

    const R: &str = "1111111111111111111111111111111111111111";

    fn config() -> crate::release::Config {
        crate::release::Config::parse("hgl-ai", include_str!("../../../../release.toml")).unwrap()
    }

    fn sources(config: &crate::release::Config) -> &Release {
        let crate::release::Entry::Sources(r) = config.select("hgl-ai", None).unwrap() else {
            panic!("explicit sources")
        };
        r
    }

    fn recorded(land: bool) -> VersionRecord {
        serde_json::from_value(json!({
            "name":"hgl-ai", "revision":7, "next":"1", "tag":"1", "base":R,
            "current":"0", "created":"fixture", "tag_intent":false,"tagged":false,
            "merge_targets":if land { vec!["tap"] } else { vec![] }
        }))
        .unwrap()
    }

    const GRANTS: &str = "installation/repositories?per_page=2";
    const VALID: &str =
        r#"{"total_count":1,"repositories":[{"full_name":"hhenson/homebrew-hgraph"}]}"#;

    #[tokio::test]
    async fn publication_requires_the_checked_revision_and_recorded_choice_before_source_writes() {
        let gh = FakeGh::default().on(GRANTS, VALID);
        let mut s = settings();
        let api = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(api.path(), "fixture-fleet").unwrap();
        let cfg = config();
        let preflight = async |s: &Settings,
                               record: &VersionRecord,
                               config: &crate::release::Config,
                               revision| {
            let port = GhVersionPort::new(
                &gh,
                &gh,
                s,
                (sources(config), revision),
                Guard::new(None, None),
                Duration::from_secs(1),
                s.resolved_repo("hgl-ai"),
            )
            .unwrap();
            port.preflight("hgl-ai", record).await
        };
        let source = BumpRepo::resolve(&s, "hgl-ai").unwrap();
        let verification: execute::Record = serde_json::from_value(json!(recorded(false))).unwrap();
        let error =
            publish::validate_targets(&gh, &source, &s, sources(&cfg), &verification, R, None)
                .await
                .unwrap_err();
        assert!(error.to_string().contains("api_token_file"));
        assert!(preflight(&s, &recorded(false), &cfg, 7).await.is_err());
        s.tap.api_token_file = Some(api.path().display().to_string());
        preflight(&s, &recorded(false), &cfg, 7).await.unwrap();
        s.tap.pr_author = Some("tap[bot]".into());
        assert!(
            preflight(&s, &recorded(true), &cfg, 7)
                .await
                .unwrap_err()
                .to_string()
                .contains("push_token_file")
        );
        let newer = crate::release::Config::parse(
            "hgl-ai",
            &include_str!("../../../../release.toml").replace("merge = false", "merge = true"),
        )
        .unwrap();
        assert!(
            preflight(&s, &recorded(false), &newer, 8)
                .await
                .unwrap_err()
                .to_string()
                .contains("revision")
        );
        s.tap.repo = "different".into();
        assert!(preflight(&s, &recorded(false), &cfg, 7).await.is_err());
        assert_eq!(gh.calls().len(), 1);
        assert!(gh.calls()[0].ends_with(GRANTS));
    }

    #[tokio::test]
    async fn both_publication_paths_probe_expired_grants_before_source_writes() {
        let cfg = config();
        let mut s = settings();
        let api = tempfile::NamedTempFile::new().unwrap();
        let push = tempfile::NamedTempFile::new().unwrap();
        let fleet = "fixture-tap-fleet-grant";
        let release = "fixture-tap-release-grant";
        std::fs::write(api.path(), fleet).unwrap();
        std::fs::write(push.path(), release).unwrap();
        s.tap.api_token_file = Some(api.path().display().to_string());
        s.tap.push_token_file = Some(push.path().display().to_string());
        s.tap.pr_author = Some("tap[bot]".into());

        for land in [false, true] {
            for at_r in [false, true] {
                // Verification needs the fleet grant. For landing let that grant
                // pass, then reject the still-readable release grant.
                let gh = if land {
                    FakeGh::default().once(GRANTS, VALID)
                } else {
                    FakeGh::default()
                }
                .fail(GRANTS, "expired installation token (HTTP 401)");
                let record = recorded(land);
                let error = if at_r {
                    let port = GhVersionPort::new(
                        &gh,
                        &gh,
                        &s,
                        (sources(&cfg), 7),
                        Guard::new(None, None),
                        Duration::from_secs(1),
                        s.resolved_repo("hgl-ai"),
                    )
                    .unwrap();
                    port.preflight("hgl-ai", &record).await.unwrap_err()
                } else {
                    let source = BumpRepo::resolve(&s, "hgl-ai").unwrap();
                    let bump = serde_json::from_value(json!(record)).unwrap();
                    publish::validate_targets(&gh, &source, &s, sources(&cfg), &bump, R, None)
                        .await
                        .unwrap_err()
                };
                assert!(error.to_string().contains("Refresh the grants"), "{error}");
                let calls = gh.recorded_tokens();
                assert!(calls.iter().all(
                    |(args, _)| args.starts_with("api --method GET ") && args.ends_with(GRANTS)
                ));
                assert_eq!(calls.len(), if land { 2 } else { 1 });
                assert_eq!(calls[0].1.as_deref(), Some(fleet));
                if land {
                    assert_eq!(calls[1].1.as_deref(), Some(release));
                }
            }
        }
    }

    fn workflows(gh: FakeGh) -> FakeGh {
        gh.on(
            "actions/workflows?per_page=100",
            r#"{"workflows":[{"id":7,"name":"Release","state":"active","path":".github/workflows/release.yml"}]}"#,
        )
    }

    /// Runs by push and by hand on the tag's ref at R are both found; others are not.
    #[tokio::test]
    async fn release_runs_on_the_tag_ref_at_r_any_event() {
        let s = settings();
        let config = config();
        let release = sources(&config);
        let first = json!({"total_count":4,"workflow_runs": [
            {"id": 1, "workflow_id": 7, "head_branch": "2026.12.1", "head_sha": R, "event": "push", "status": "completed", "conclusion": "failure"}
        ]});
        let runs = json!({"total_count":4,"workflow_runs":[
            {"id": 2, "workflow_id": 7, "head_branch": "2026.12.1", "head_sha": R, "event": "workflow_dispatch", "status": "in_progress", "conclusion": null},
            {"id": 3, "workflow_id": 7, "head_branch": "main", "head_sha": R, "event": "push", "status": "completed", "conclusion": "success"},
            {"id": 4, "workflow_id": 8, "head_branch": "2026.12.1", "head_sha": R, "event": "push", "status": "completed", "conclusion": "success"}
        ]});
        let next = format!(
            "{}/repos/{}/actions/workflows/7/runs?head_sha={R}&per_page=100&page=2",
            crate::exec::GITHUB_API_BASE,
            s.full("hgl-ai")
        );
        let gh = workflows(FakeGh::default())
            .once(
                "workflows/7/runs?head_sha=",
                &format!("HTTP/2 200 OK\r\nLink: <{next}>; rel=next\r\n\r\n{first}"),
            )
            .on(&next, &runs.to_string());
        let owner = FakeGh::default().on("user", r#"{"login":"owner-login"}"#);
        let port = GhVersionPort::new(
            &owner,
            &gh,
            &s,
            (release, 1),
            Guard::new(None, None),
            Duration::from_millis(1),
            s.resolved_repo("hgl-ai"),
        )
        .unwrap();
        let found = port.release_runs("hgl-ai", "2026.12.1", R).await.unwrap();
        let ids: Vec<(u64, &str)> = found.iter().map(|r| (r.id, r.event.as_str())).collect();
        assert_eq!(ids, [(1, "push"), (2, "workflow_dispatch")]);
        assert!(
            owner.calls().is_empty(),
            "runs are read with the fleet App's token"
        );
    }

    #[tokio::test]
    async fn unresolved_run_is_not_absence_for_dispatch() {
        let s = settings();
        let config = config();
        let owner = FakeGh::default();
        for missing in ["head_branch", "workflow_id"] {
            let mut run = json!({"id":1, "workflow_id":7, "head_branch":"v1", "head_sha":R,
                "event":"workflow_dispatch", "status":"in_progress"});
            run.as_object_mut().unwrap().remove(missing);
            let page = json!({"total_count":1, "workflow_runs":[run]});
            let gh = workflows(FakeGh::default()).on("workflows/7/runs?", &page.to_string());
            let port = GhVersionPort::new(
                &owner,
                &gh,
                &s,
                (sources(&config), 1),
                Guard::new(None, None),
                Duration::ZERO,
                s.resolved_repo("hgl-ai"),
            )
            .unwrap();
            let error = port.release_runs("hgl-ai", "v1", R).await.unwrap_err();
            assert!(
                error.to_string().contains("unresolved tag workflow"),
                "{error}"
            );
        }
    }

    /// The manual start goes to the tag's ref, carries the intent's id and R, and is sent with
    /// the fleet App's client; only the authorising login is read with the owner's.
    #[tokio::test]
    async fn dispatch_carries_the_intent_and_r_on_the_tag_ref() {
        let s = settings();
        let config = config();
        let release = sources(&config);
        let gh = workflows(FakeGh::default()).on("dispatches", "");
        let owner = FakeGh::default().on("user", r#"{"login":"owner-login"}"#);
        let port = GhVersionPort::new(
            &owner,
            &gh,
            &s,
            (release, 1),
            Guard::new(None, None),
            Duration::from_millis(1),
            s.resolved_repo("hgl-ai"),
        )
        .unwrap();
        port.dispatch_release("hgl-ai", "Release", "2026.12.1", "intent-1", R)
            .await
            .unwrap();
        // F2 of review r16: the workflow is started with the fleet App's token, never the owner's.
        assert!(owner.calls().is_empty(), "{:?}", owner.calls());
        assert_eq!(port.login().await.unwrap(), "owner-login");
        assert!(gh.calls().iter().all(|c| !c.ends_with("user")));
        let inputs = gh.inputs.lock().unwrap().clone();
        let (args, body) = inputs.last().unwrap();
        assert!(args.contains("actions/workflows/7/dispatches"), "{args}");
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(
            body,
            json!({"ref": "2026.12.1", "inputs": {"intent": "intent-1", "release_commit": R}})
        );
    }
}
