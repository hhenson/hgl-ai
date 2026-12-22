//! Forgejo checks and the single create operation for a task branch.
use super::{
    Assignment, ForgejoForge, Handled, Hub, Intent, Ready, Result, Tracking, record, refuse, retry,
};
use crate::{
    MAX_JSON,
    http::{Method, Request},
    sha_at,
};
use hgl_ai_kit::hub::is_repo;
use serde_json::{Value, json};

pub(super) enum OpenFailure {
    NotCreated(Handled),
    Uncertain,
}

impl Assignment {
    pub(in crate::adaptor) async fn branch_tip(&self, repo: &ForgejoForge) -> Result<String> {
        tip(repo, &self.branch).await
    }

    /// The PR of this task's create claim, verified or only reported.
    pub(in crate::adaptor) async fn bound(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
    ) -> Result<Option<u64>> {
        if self.repo != repo.repo {
            return Ok(None);
        }
        let key = super::binding_key(&self.repo, self.issue);
        let Some(doc) = hub.doc_get(&key).await.map_err(|_| retry())? else {
            return Ok(None);
        };
        let intent: Intent = serde_json::from_value(doc.value).map_err(|_| retry())?;
        Ok(intent
            .pr
            .or(intent.created)
            .filter(|_| intent.repository == repo.full(&self.repo)))
    }

    // A scan or sync may recover this PR before the next Ready attempt.
    // Only import the claim's observations after verifying its marker.
    pub(in crate::adaptor) async fn recover_claim(
        &self,
        hub: &dyn Hub,
        repo: &ForgejoForge,
        number: u64,
        pull: &Value,
    ) -> std::result::Result<Option<String>, axum::http::StatusCode> {
        let unavailable = axum::http::StatusCode::SERVICE_UNAVAILABLE;
        let key = super::binding_key(&self.repo, self.issue);
        let Some(doc) = hub.doc_get(&key).await.map_err(|_| unavailable)? else {
            return Ok(None);
        };
        let intent: Intent = serde_json::from_value(doc.value).map_err(|_| unavailable)?;
        if !intent.unsent
            && intent.pr.is_none()
            && intent.created.is_none_or(|pr| pr == number)
            && intent.repository == repo.full(&self.repo)
            && intent.issue == self.issue
            && intent.writer_id == self.writer_id
            && intent.matches_identity(number, pull)
        {
            if pull["state"] == "open" && pull["merged"] == false {
                intent.replay_tips(hub, repo, number, pull).await?;
            } else if pull["state"] == "closed" && intent.created == Some(number) {
                // A late sync needs the verified 201 even if no open
                // read imported the claim. Never replay tips while closed.
                return Ok(intent.empty_opening);
            }
        }
        Ok(None)
    }
}

async fn tip(repo: &ForgejoForge, branch: &str) -> Result<String> {
    let api = repo.repo_api(&repo.repo).map_err(|_| refuse())?;
    let suffix = format!("heads/{branch}");
    let rows = repo
        .get_opt("branch ref", &format!("{api}/git/refs/{suffix}"), MAX_JSON)
        .await
        .map_err(|_| retry())?
        .ok_or_else(refuse)?;
    // Forgejo returns a prefix search, even for a full branch name.
    let name = format!("refs/{suffix}");
    let mut exact = rows
        .as_array()
        .ok_or_else(retry)?
        .iter()
        .filter(|row| row["ref"] == name);
    let row = exact.next().ok_or_else(refuse)?;
    if exact.next().is_some() || row["object"]["type"] != "commit" {
        return Err(refuse());
    }
    sha_at(row, "/object/sha")
        .map(str::to_owned)
        .ok_or_else(refuse)
}

impl Ready<'_> {
    fn api(&self) -> Result<String> {
        self.repo
            .repo_api(&self.assignment.repo)
            .map_err(|_| refuse())
    }

    // For an existing PR the caller holds its lock. A stale Ready can
    // be the only reader of a branch tip ahead of the PR and both feeds.
    pub(super) async fn live(&self, tracking: Option<Tracking<'_>>) -> Result<String> {
        let row = self.assignment;
        let path = format!("{}/issues/{}", self.api()?, row.issue);
        let issue = self
            .repo
            .get("Ready task", &path, MAX_JSON)
            .await
            .map_err(|_| retry())?;
        if issue["number"] != row.issue
            || !issue["pull_request"].is_null()
            || issue["state"] != "open"
            || !issue["labels"]
                .as_array()
                .is_some_and(|labels| labels.iter().any(|l| l["name"] == row.label))
        {
            return Err(refuse());
        }
        let base = tip(self.repo, self.base).await?;
        let tip = row.branch_tip(self.repo).await?;
        if let Some(tracking) = tracking {
            let branch = record::Observation::Branch {
                head: &tip,
                verified_open: tracking.verified_open,
            };
            record::observe_cursor(tracking.hub, self.repo, tracking.pr, branch)
                .await
                .map_err(|_| retry())?;
        }
        if tip != self.head {
            return Err(refuse());
        }
        Ok(base)
    }

    // v2 read_branch_pulls. Forgejo cannot filter by head branch. Include
    // closed PRs: a closed result after a lost response still spent the key.
    pub(super) async fn branch_pr(&self) -> Result<Option<u64>> {
        let full = self.repo.full(&self.assignment.repo);
        let pulls = self
            .repo
            .list(
                "pull requests by branch",
                &format!("{}/pulls?state=all", self.api()?),
            )
            .await
            .map_err(|_| retry())?;
        let mut found = None;
        for pull in pulls {
            if pull["head"]["ref"].as_str().ok_or_else(retry)? != self.assignment.branch {
                continue;
            }
            // A deleted fork can leave its branch name in the PR history.
            let repo = &pull["head"]["repo"];
            if repo.is_null() {
                continue;
            }
            let name = repo["full_name"]
                .as_str()
                .filter(|name| {
                    name.split_once('/')
                        .is_some_and(|(owner, repo)| is_repo(owner) && is_repo(repo))
                })
                .ok_or_else(retry)?;
            if !name.eq_ignore_ascii_case(&full) {
                continue;
            }
            let number = pull["number"]
                .as_u64()
                .filter(|&n| n > 0)
                .ok_or_else(retry)?;
            if found.replace(number).is_some() || pull["state"] != "open" {
                return Err(refuse());
            }
        }
        Ok(found)
    }

    // v2 open_pull_request, always to the configured base. No model text
    // or forge credentials are included in a write or a diagnostic.
    pub(super) async fn check_create(&self, intent: &Intent, base: &str) -> Result<()> {
        let actor = self
            .repo
            .get("forge writer", "user", MAX_JSON)
            .await
            .map_err(|_| retry())?;
        if actor["id"] != intent.writer_id {
            return Err(refuse());
        }
        if self.live(None).await? != base {
            return Err(retry());
        }
        Ok(())
    }

    pub(super) async fn open(
        &self,
        intent: &mut Intent,
        base: &str,
    ) -> std::result::Result<(), OpenFailure> {
        use OpenFailure::{NotCreated, Uncertain};

        // The claim may have waited behind other hub writes. Recheck
        // live evidence with no hub round trip before the POST.
        if self.live(None).await.map_err(NotCreated)? != base {
            return Err(NotCreated(retry()));
        }
        let body = json!({
            "title": format!("Task #{}",intent.issue),
            "body":intent.body(),
            "head":intent.branch,
            "base":intent.base
        });
        let url = self
            .repo
            .url(&format!("{}/pulls", self.api().map_err(NotCreated)?));
        let authorization = self.repo.read_authorization();
        let reply = self
            .repo
            .transport
            .send_create(Request::write(
                Method::Post,
                &url,
                Some(&body),
                Some(&authorization),
                MAX_JSON,
            ))
            .await
            .map_err(|err| match err {
                crate::Error::NotSent => NotCreated(retry()),
                _ => Uncertain,
            })?;
        match reply.status {
            201 => (),
            421 | 425 | 429 => return Err(NotCreated(retry())),
            // Explicit request, permission, or protocol rejections. Avoid
            // treating arbitrary client-range proxy codes as proof.
            400..=407 | 409..=415 | 417 | 422..=424 | 426 | 428 | 431 | 451 | 501 | 505 => {
                return Err(NotCreated(Handled::Refused(format!(
                    "forge rejected PR creation (HTTP {})",
                    reply.status
                ))));
            }
            // A gateway or internal failure can follow a committed write.
            _ => return Err(Uncertain),
        }
        let made: Value = serde_json::from_str(&reply.body).map_err(|_| Uncertain)?;
        let number = made["number"]
            .as_u64()
            .filter(|&n| n > 0)
            .ok_or(Uncertain)?;
        intent.created = Some(number);
        if let Some(head) = sha_at(&made, "/head/sha") {
            if Some(head) == sha_at(&made, "/base/sha") {
                // The create response establishes an empty opening even
                // when the branch moved during POST.
                intent.empty_opening = Some(head.to_owned());
            } else if head == self.head {
                intent.confirmed_head = Some(head.to_owned());
            } else {
                // A different reported tip can be the opening or a later
                // update. Reconcile it with the feed on the next attempt.
                intent.tips.push(head.to_owned());
            }
        }
        Ok(())
    }

    // Pushing the checked branch updates an existing PR on Forgejo.
    // Never retarget somebody else's PR or write a stale head back.
    pub(super) async fn current(&self, intent: &Intent, number: u64) -> Result<Value> {
        let pull = self
            .repo
            .pr_value(&self.assignment.repo, number, MAX_JSON)
            .await
            .map_err(|_| retry())?;
        if !intent.matches(number, &pull) {
            return Err(refuse());
        }
        Ok(pull)
    }
}

impl Intent {
    fn matches(&self, number: u64, pull: &Value) -> bool {
        pull["state"] == "open" && pull["merged"] == false && self.matches_identity(number, pull)
    }

    fn matches_identity(&self, number: u64, pull: &Value) -> bool {
        ["head", "base"].iter().all(|side| {
            pull[*side]["repo"]["full_name"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(&self.repository))
        }) && pull["number"] == number
            && pull["user"]["id"] == self.writer_id
            && pull["head"]["ref"] == self.branch
            && pull["base"]["ref"] == self.base
            && (self.pr.is_some() || pull["body"] == self.body())
    }
}
