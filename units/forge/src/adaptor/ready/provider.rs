//! Forgejo checks and the single create operation for a task branch.
use super::{
    Cause, ForgejoForge, Intent, Ready, Refusal, Result, Stop, Tracking, failed, record, refuse,
    retry, rows, shown, unread,
};
use crate::{
    MAX_JSON, PAGE_LIMIT,
    http::{self, Method, Request},
    sha_at,
};
use hgl_ai_kit::{Clock, hub::is_repo};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(super) enum OpenFailure {
    NotCreated(Stop),
    /// Nor did this create make it, but the forge says that the branch has one.
    Exists(Stop),
    Uncertain,
}

/// What the forge says of the task now.
pub(super) struct Live {
    /// The tip of the main branch.
    pub base: String,
    /// What the issue's labels allow.
    pub allowed: BTreeSet<String>,
}

/// `gone`: the cause if the forge has no such branch.
pub(super) async fn tip(repo: &ForgejoForge, branch: &str, gone: Cause) -> Result<String> {
    let api = api(repo)?;
    let absent = || {
        refuse(
            gone,
            format!(
                "the forge has no single branch {}: push it, then send a new Ready",
                branch
            ),
        )
    };
    let suffix = format!("heads/{branch}");
    let rows = repo
        .get_opt("branch ref", &format!("{api}/git/refs/{suffix}"), MAX_JSON)
        .await
        .inspect_err(crate::adaptor::read::remember)
        .map_err(|_| unread("a branch"))?
        .ok_or_else(absent)?;
    // Forgejo returns a prefix search, even for a full branch name.
    let name = format!("refs/{suffix}");
    let mut exact = rows
        .as_array()
        .ok_or_else(|| unread("a branch"))?
        .iter()
        .filter(|row| row["ref"] == name);
    let row = exact.next().ok_or_else(absent)?;
    if exact.next().is_some() || row["object"]["type"] != "commit" {
        return Err(absent());
    }
    sha_at(row, "/object/sha")
        .map(str::to_owned)
        .ok_or_else(absent)
}

fn api(repo: &ForgejoForge) -> Result<String> {
    repo.repo_api(&repo.repo).map_err(|_| {
        refuse(
            Cause::NotServed,
            "the repository has no valid name on the forge",
        )
    })
}

/// Every changed path is in what the labels allow.
pub(super) fn inside(allowed: &BTreeSet<String>, files: &[String], quoted: usize) -> Result<()> {
    let outside = files.iter().filter(|path| !rows::covers(allowed, path));
    let mut rest = outside.clone();
    let Some(first) = rest.next() else {
        return Ok(());
    };
    let more = match rest.count() {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    let allowed = allowed.iter().map(String::as_str).collect::<Vec<_>>();
    let why = format!(
        "{}{more} is outside {}, which the issue's labels allow: take it out of the change",
        shown(first, quoted),
        shown(&allowed.join(", "), quoted)
    );
    let refusal = Refusal::new(Cause::Outside, why);
    Err(Stop::Refused(refusal.paths(outside)))
}

#[cfg(test)]
#[test]
fn a_refusal_names_the_first_twenty_paths_that_are_outside() {
    let files = (0..25).map(|i| format!("kit/{i}")).collect::<Vec<_>>();
    let allowed = BTreeSet::from(["units/demo/".to_owned()]);
    let Err(Stop::Refused(refusal)) = inside(&allowed, &files, 300) else {
        panic!("not refused");
    };
    let body = json!(refusal);
    assert_eq!(body["paths"], json!(files[..20]));
    let line = body["line"].as_str().unwrap();
    assert!(
        line.starts_with("kit/0 and 24 more is outside units/demo/"),
        "{line}"
    );
}

impl Ready<'_> {
    pub(super) fn api(&self) -> Result<String> {
        api(self.repo)
    }

    /// The task and the head, as in a refusal.
    pub(super) fn task(&self) -> String {
        self.work.task()
    }

    // For an existing PR the caller holds its lock. A stale Ready can
    // be the only reader of a branch tip ahead of the PR and both feeds.
    // The labels can change after the comparison: `files` are checked against
    // the ones that are there now.
    pub(super) async fn live(
        &self,
        tracking: Option<Tracking<'_>>,
        files: &[String],
    ) -> Result<Live> {
        let work = self.work;
        let task = self.task();
        let path = format!("{}/issues/{}", self.api()?, work.issue);
        let issue = self
            .repo
            .get("Ready task", &path, MAX_JSON)
            .await
            .map_err(|_| unread("the task's issue"))?;
        if issue["number"] != work.issue || !issue["pull_request"].is_null() {
            return Err(refuse(
                Cause::Closed,
                format!("{task} is not an issue on the forge"),
            ));
        }
        if issue["state"] != "open" {
            return Err(refuse(
                Cause::Closed,
                format!("{task} is not open: open the issue again"),
            ));
        }
        let labels = issue["labels"].as_array().into_iter().flatten();
        let labels = labels
            .filter_map(|label| label["name"].as_str())
            .collect::<Vec<_>>();
        let allowed = self.row.allowed(&labels);
        if allowed.is_empty() {
            return Err(refuse(
                Cause::NoScope,
                format!(
                    "no label of {task} ({}) has a scope in [[forge.ready]]: label the issue, or add the scope",
                    shown(&labels.join(", "), self.quoted)
                ),
            ));
        }
        inside(&allowed, files, self.quoted)?;
        let base = tip(self.repo, self.base, Cause::Comparison).await?;
        let tip = tip(self.repo, &work.branch, Cause::Moved).await?;
        if let Some(tracking) = tracking {
            let branch = record::Observation::Branch {
                head: &tip,
                verified_open: tracking.verified_open,
            };
            record::observe_cursor(tracking.hub, self.repo, tracking.pr, branch)
                .await
                .map_err(|e| failed(e, "the pull request's head", &work.branch))?;
        }
        if tip != work.head {
            return Err(refuse(
                Cause::Moved,
                format!(
                    "branch {} is at {tip}, not at the Ready's {}: send a Ready for its present head",
                    work.branch, work.head
                ),
            ));
        }
        Ok(Live { base, allowed })
    }

    /// The pull request of the branch. `known`: its number, where the claim has one.
    // Forgejo answers by base and head at once, for a pull request of any state,
    // but names one of several. The list has the others, also those to another
    // base. The branch had none before its task, and none beside the claim's own
    // when that was made, so the list is read only back to there (hgl-ai#4211).
    pub(super) async fn branch_pr(&mut self, known: Option<u64>) -> Result<Option<u64>> {
        let pulls = format!("{}/pulls", self.api()?);
        let path = format!("{pulls}/{}/{}", self.base, self.work.branch);
        let mut found = self.own_pull(&path).await?;
        if let Some(known) = known {
            if found.is_none() {
                found = self.own_pull(&format!("{pulls}/{known}")).await?;
            }
            if let Some(other) = found.filter(|&number| number != known) {
                return Err(self.two(known, other));
            }
        }
        // Issues and pull requests are numbered in one row.
        let after = known.unwrap_or(self.work.issue);
        for pull in &self.pulls_after(&pulls, after).await? {
            let Some(number) = self.own(pull).await? else {
                continue;
            };
            if let Some(first) = found.replace(number)
                && first != number
            {
                return Err(self.two(first, number));
            }
        }
        Ok(found)
    }

    /// Those of any state with a higher number than `after`, newest first. One
    /// that is made during the read moves the others to later pages: go on after
    /// the last one taken.
    async fn pulls_after(&self, pulls: &str, after: u64) -> Result<Vec<Value>> {
        let unusable = || unread("the list of the newest pull requests");
        let mut found = Vec::new();
        let mut last: Option<u64> = None;
        let mut repeated: Option<u64> = None;
        let mut size: Option<usize> = None;
        let mut newest: Option<usize> = None;
        let first = self
            .repo
            .url(&format!("{pulls}?state=all&limit={PAGE_LIMIT}"));
        for page in 1..=http::MAX_PAGES {
            let url = match page {
                1 => first.clone(),
                _ => format!("{first}&page={page}"),
            };
            let reply = self
                .repo
                .fetch(&url, http::JSON, MAX_JSON, "newest pull requests")
                .await
                .map_err(|_| unusable())?
                .ok_or_else(unusable)?;
            let total = reply
                .header("x-total-count")
                .and_then(|count| count.trim().parse::<usize>().ok())
                .ok_or_else(unusable)?;
            let size = *size.get_or_insert(total);
            match newest.replace(total) {
                Some(old) if old > total => return Err(unusable()),
                Some(old) if old < total => repeated = last,
                _ => (),
            }
            let rows: Vec<Value> = serde_json::from_str(&reply.body).map_err(|_| unusable())?;
            if rows.is_empty() && size > 0 {
                return Err(unusable());
            }
            for row in rows {
                let number = row["number"].as_u64().ok_or_else(unusable)?;
                if let Some(seen) = repeated {
                    if number < seen {
                        return Err(unusable());
                    }
                    if number == seen {
                        repeated = None;
                    }
                    continue;
                }
                if number <= after {
                    return Ok(found);
                }
                if last.replace(number).is_some_and(|last| last <= number) {
                    return Err(unusable());
                }
                found.push(row);
            }
            if found.len() >= size {
                return Ok(found);
            }
        }
        Err(unusable())
    }

    /// A branch lookup can see a create before it reaches the list. Conversely,
    /// the branch can name a different PR, so neither read replaces the other.
    pub(super) async fn recover_creation(
        &self,
        recovery: &mut super::life::Recovery<'_>,
    ) -> Result<Option<(u64, bool)>> {
        let pulls = format!("{}/pulls", self.api()?);
        let intent = &recovery.intent;
        let path = format!("{pulls}/{}/{}", intent.base, intent.branch);
        let direct = self
            .repo
            .get_opt("pull request of an ended life", &path, MAX_JSON)
            .await
            .map_err(|_| unread("the ended life's branch"))?;
        let branch = match direct {
            Some(pull) => Some(recovery.observe(&pull).await?),
            None => None,
        };
        let mut found = branch.and_then(|(pr, state)| state.map(|open| (pr, open)));
        for pull in self.pulls_after(&pulls, self.work.issue).await? {
            let (number, state) = recovery.observe(&pull).await?;
            if let Some((pr, prior)) = branch
                && pr == number
                && prior != state
            {
                return Err(retry(
                    "the forge disagrees about the ended life's pull request",
                ));
            }
            if let Some(open) = state {
                found = Some((number, open));
            }
        }
        Ok(found)
    }

    /// Whether the lost create made a closed pull request in this life.
    pub(super) async fn lost_closed(&self, intent: &Intent) -> Result<Option<u64>> {
        let pulls = format!("{}/pulls", self.api()?);
        for pull in self.pulls_after(&pulls, self.work.issue).await? {
            let number = pull["number"]
                .as_u64()
                .ok_or_else(|| unread("the branch's pull request"))?;
            if intent.matches_identity(number, &pull) {
                return Ok((pull["state"] == "closed").then_some(number));
            }
        }
        Ok(None)
    }

    /// As [`Self::own`], of the one at `path`. None also if the forge has none there.
    async fn own_pull(&mut self, path: &str) -> Result<Option<u64>> {
        let pull = self
            .repo
            .get_opt("pull request by branch", path, MAX_JSON)
            .await
            .map_err(|_| unread("the branch's pull request"))?;
        match pull {
            Some(pull) => self.own(&pull).await,
            None => Ok(None),
        }
    }

    /// Its number, if it is of the branch in this repository and of the task's life
    /// now. A closed one is refused: after a lost response it still spent the claim.
    async fn own(&mut self, pull: &Value) -> Result<Option<u64>> {
        let unusable = || unread("the branch's pull request");
        // Before filtering on the new branch, check both directions. The
        // marker can surface late, or disappear from a PR it already proved.
        if let Some(previous) = &mut self.previous {
            let recovered = previous.intent.recovered;
            let (number, state) = previous.observe(pull).await?;
            let expected = (recovered == Some(number)).then_some(false);
            if state != expected {
                return Err(retry(
                    "the ended life's pull request changed during preflight",
                ));
            }
        }
        let branch = &self.work.branch;
        if pull["head"]["ref"].as_str().ok_or_else(unusable)? != branch {
            return Ok(None);
        }
        // A deleted fork can leave its branch name in the PR history.
        let repo = &pull["head"]["repo"];
        if repo.is_null() {
            return Ok(None);
        }
        let name = repo["full_name"]
            .as_str()
            .filter(|name| {
                name.split_once('/')
                    .is_some_and(|(owner, repo)| is_repo(owner) && is_repo(repo))
            })
            .ok_or_else(unusable)?;
        if !name.eq_ignore_ascii_case(&self.repo.full(&self.repo.repo)) {
            return Ok(None);
        }
        let number = pull["number"]
            .as_u64()
            .filter(|&n| n > 0)
            .ok_or_else(unusable)?;
        let open = pull["state"] == "open";
        if !open && self.past.contains(&number) {
            return Ok(None);
        }
        if !open {
            return Err(refuse(
                Cause::Branch,
                format!(
                    "pull request #{number} of branch {branch} is closed, and a branch and a task have one: the operator has to open it again on the forge, then send a new Ready, or make a new issue for the work"
                ),
            ));
        }
        Ok(Some(number))
    }

    fn two(&self, first: u64, second: u64) -> Stop {
        refuse(
            Cause::Branch,
            format!(
                "branch {} has two pull requests, #{first} and #{second}: close the foreign one",
                self.work.branch
            ),
        )
    }

    // v2 open_pull_request, always to the configured base. No model text
    // or forge credentials are included in a write or a diagnostic.
    pub(super) async fn check_create(
        &self,
        intent: &Intent,
        base: &str,
        files: &[String],
    ) -> Result<()> {
        let actor = self
            .repo
            .get("forge writer", "user", MAX_JSON)
            .await
            .map_err(|_| unread("the adaptor's own user"))?;
        if actor["id"] != intent.writer_id {
            return Err(refuse(
                Cause::Forge,
                format!(
                    "the adaptor's token is not of the writer {}: correct writer_id in [[forge.ready]] or the token",
                    intent.writer_id
                ),
            ));
        }
        if self.live(None, files).await?.base != base {
            return Err(retry("main moved during the checks"));
        }
        Ok(())
    }

    pub(super) async fn open(
        &self,
        clock: &dyn Clock,
        intent: &mut Intent,
        base: &str,
        files: &[String],
        closing: Option<&str>,
    ) -> std::result::Result<(), OpenFailure> {
        use OpenFailure::{Exists, NotCreated, Uncertain};

        // The claim may have waited behind other hub writes. Recheck
        // live evidence with no hub round trip before the POST.
        if self.live(None, files).await.map_err(NotCreated)?.base != base {
            return Err(NotCreated(retry("main moved during the checks")));
        }
        let body = json!({
            "title": format!("Task #{}",intent.issue),
            "body":intent.body(closing, self.work.said.as_deref()),
            "head":intent.branch,
            "base":intent.base
        });
        let url = self
            .repo
            .url(&format!("{}/pulls", self.api().map_err(NotCreated)?));
        let authorization = self.repo.read_authorization();
        intent.dispatched_at = Some(clock.now());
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
                crate::Error::NotSent => NotCreated(retry(
                    "the forge could not be reached to create the pull request",
                )),
                _ => Uncertain,
            })?;
        match reply.status {
            201 => (),
            421 | 425 | 429 => {
                return Err(NotCreated(retry(format_args!(
                    "the forge put off the creation of the pull request (HTTP {})",
                    reply.status
                ))));
            }
            // Explicit request, permission, or protocol rejections. Avoid
            // treating arbitrary client-range proxy codes as proof.
            400..=407 | 409..=415 | 417 | 422..=424 | 426 | 428 | 431 | 451 | 501 | 505 => {
                let why = format!("forge rejected PR creation (HTTP {})", reply.status);
                let why = refuse(Cause::Forge, why);
                return Err(match reply.status {
                    409 => Exists(why),
                    _ => NotCreated(why),
                });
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
            } else if head == self.work.head {
                intent.confirmed_head = Some(head.to_owned());
            } else {
                // A different reported tip can be the opening or a later
                // update. Reconcile it with the feed on the next attempt.
                intent.told = Some(intent.tips.len());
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
            .pr_value(&self.repo.repo, number, MAX_JSON)
            .await
            .map_err(|_| unread("the pull request"))?;
        if !intent.matches(number, &pull) {
            return Err(refuse(
                Cause::Branch,
                format!(
                    "pull request #{number} is not the open one that the adaptor made for {}",
                    self.task()
                ),
            ));
        }
        Ok(pull)
    }
}

impl Intent {
    fn matches(&self, number: u64, pull: &Value) -> bool {
        pull["state"] == "open" && pull["merged"] == false && self.matches_identity(number, pull)
    }

    pub(super) fn matches_identity(&self, number: u64, pull: &Value) -> bool {
        ["head", "base"].iter().all(|side| {
            pull[*side]["repo"]["full_name"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(&self.repository))
        }) && pull["number"] == number
            && pull["user"]["id"] == self.writer_id
            && pull["head"]["ref"] == self.branch
            && pull["base"]["ref"] == self.base
            && (self.pr.is_some() || self.create_of(&pull["body"]).is_some())
    }
}
