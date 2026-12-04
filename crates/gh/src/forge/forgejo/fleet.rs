//! The Forgejo answers to slice 2b's fleet-wide reads (#830, #832 PR 2): the coordinator's
//! round, the backlog and intake's changes, for the configured repositories a Forgejo
//! profile serves. Forgejo meters no reads, so the allowance is unmetered and every list is
//! read to its end; each answer is complete or an error.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Duration, Utc};
use hgl_ai_config::WorkLabel;
use hgl_ai_proto::{MetricsSample, utc_stamp};
use serde_json::Value;

use super::{ForgejoForge, MAX_JSON, resp, str_at};
use crate::backlog::{
    Backlog, Candidate, Reading as BacklogReading, clean_title, order, prioritise,
};
use crate::forge::{FleetReads, RepoRound, Round};
use crate::intake::{Event, Item, ItemKind, Node, Reading as IntakeReading};
use crate::table::RateLimit;
use crate::{Result, Settings};

/// The Forgejo-served repositories of a fleet, each with its own provider.
pub(crate) struct ForgejoFleet {
    settings: Settings,
    /// The fleet's configured repositories, in order (for queue and sort positions).
    order: Vec<String>,
    repos: Vec<(String, ForgejoForge<'static>)>,
}

impl ForgejoFleet {
    pub(crate) fn new(settings: Settings, repos: Vec<(String, ForgejoForge<'static>)>) -> Self {
        Self {
            order: settings.repos.clone(),
            settings,
            repos,
        }
    }

    fn index(&self, repo: &str) -> usize {
        self.order
            .iter()
            .position(|r| r == repo)
            .unwrap_or(self.order.len())
    }
}

fn time(v: &Value, key: &str, what: &str) -> Result<DateTime<Utc>> {
    time_of(v.get(key), what)
}

fn time_of(v: Option<&Value>, what: &str) -> Result<DateTime<Utc>> {
    v.and_then(Value::as_str)
        .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
        .map(|t| t.with_timezone(&Utc))
        .ok_or_else(|| resp(what, "an item without its time"))
}

fn label_names(v: &Value, what: &str) -> Result<Vec<String>> {
    super::labels_of(what, v)
}

fn assignees(v: &Value, what: &str) -> Result<usize> {
    match v.get("assignees") {
        None | Some(Value::Null) => Ok(0),
        Some(Value::Array(list)) => Ok(list.len()),
        Some(_) => Err(resp(what, "malformed assignees")),
    }
}

impl ForgejoForge<'_> {
    /// Whether the repository exists for this credential (a missing one is named, not read).
    async fn repository_answers(&self, repo: &str) -> Result<bool> {
        let api = self.repo_api(repo)?;
        Ok(self.get_opt("repository", &api, MAX_JSON).await?.is_some())
    }
}

impl FleetReads for ForgejoFleet {
    async fn open_pull_requests(&self) -> Result<Round> {
        let mut repos = Vec::new();
        let mut missing = Vec::new();
        for (repo, forge) in &self.repos {
            if !forge.repository_answers(repo).await? {
                missing.push(repo.clone());
                continue;
            }
            let main = forge.branch_head(repo, MAX_JSON).await?;
            let pulls = forge.read_open_pull_evidence(repo).await?;
            let listed = pulls.len();
            repos.push(RepoRound {
                repo: repo.clone(),
                main,
                pulls: Some(pulls),
                listed,
                complete: true,
                more: false,
                total: Some(listed as u64),
            });
        }
        Ok(Round {
            repos,
            missing,
            allowance: RateLimit::unmetered(),
        })
    }

    async fn backlog(&self, now: DateTime<Utc>) -> Result<BacklogReading> {
        let what = "backlog";
        let read = utc_stamp(now);
        let date = now.format("%Y%m%d").to_string();
        let day_start = now
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .expect("midnight")
            .and_utc();
        let day_end = day_start + Duration::days(1);
        let mut b = Backlog {
            read: read.clone(),
            ..Backlog::default()
        };
        let mut queue: Vec<Candidate> = Vec::new();
        let mut samples = Vec::new();
        let mut missing = Vec::new();
        for (repo, forge) in &self.repos {
            if !forge.repository_answers(repo).await? {
                missing.push(repo.clone());
                continue;
            }
            let i = self
                .order
                .iter()
                .position(|r| r == repo)
                .ok_or_else(|| resp(what, "a repository not configured"))?;
            let api = forge.repo_api(repo)?;
            let work = self.settings.work_labels(repo);
            // Issues only, as GitHub's `Repository.issues`, `Label.issues` and `is:issue`
            // searches count them: `type=issues` leaves pull requests out, and one listed
            // anyway is refused below rather than counted (r16 L1/T2 parity).
            let open = forge
                .list(
                    "open issues",
                    &format!("{api}/issues?state=open&type=issues"),
                )
                .await?;
            let mut labels: BTreeMap<String, u64> = BTreeMap::new();
            let mut recent: Vec<(DateTime<Utc>, u64, bool)> = Vec::new();
            for issue in &open {
                if !matches!(issue.get("pull_request"), None | Some(Value::Null)) {
                    return Err(resp(what, "a pull request in the issue list"));
                }
                let number = issue["number"]
                    .as_u64()
                    .filter(|n| *n != 0)
                    .ok_or_else(|| resp(what, "an issue without its number"))?;
                let names = label_names(issue, what)?;
                for name in &names {
                    *labels.entry(name.clone()).or_default() += 1;
                }
                let created = time(issue, "created_at", what)?;
                if let Some(class) = work.queue_class(names.iter().map(String::as_str)) {
                    let title = clean_title(issue["title"].as_str().unwrap_or(""));
                    queue.push((i, number, class == WorkLabel::Priority, created, title));
                }
                if names.iter().any(|n| work.kind(n) == Some(WorkLabel::Ready))
                    && assignees(issue, what)? == 0
                {
                    b.unassigned.insert((repo.clone(), number));
                }
                let security = names.iter().any(|n| n.eq_ignore_ascii_case("security"));
                recent.push((time(issue, "updated_at", what)?, number, security));
            }
            if self.settings.screen_intake {
                recent.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
                b.screenable.extend(
                    recent
                        .iter()
                        .take(100)
                        .filter(|(_, _, security)| !security)
                        .map(|(_, number, _)| (repo.clone(), *number)),
                );
            }
            // Opened and closed on the UTC day of `now`: every issue updated since its start.
            let today = forge
                .list(
                    "issues of the day",
                    &format!(
                        "{api}/issues?state=all&type=issues&since={}",
                        day_start.format("%Y-%m-%dT%H:%M:%SZ")
                    ),
                )
                .await?;
            let within = |t: DateTime<Utc>| t >= day_start && t < day_end;
            let mut opened = 0;
            let mut closed = 0;
            for issue in &today {
                if within(time(issue, "created_at", what)?) {
                    opened += 1;
                }
                if let Some(at) = issue.get("closed_at").filter(|v| !v.is_null())
                    && within(time_of(Some(at), what)?)
                {
                    closed += 1;
                }
            }
            let count = open.len() as u64;
            b.open.insert(repo.clone(), count);
            for (label, n) in &labels {
                b.labels.insert((repo.clone(), label.clone()), *n);
            }
            samples.push(MetricsSample {
                repo: repo.clone(),
                date: date.clone(),
                open: count,
                opened,
                closed,
                labels,
                taken_at: read.clone(),
            });
        }
        // Whether any configured repository answered is the fleet's rule
        // (`forge::merge_backlogs`).
        b.queue = order(queue, &self.order);
        prioritise(&mut b, &self.settings.queue_priority);
        samples.sort_by_key(|s: &MetricsSample| self.index(&s.repo));
        Ok(BacklogReading {
            backlog: b,
            samples,
            rate: RateLimit::unmetered(),
            missing,
        })
    }

    async fn changed_since(&self, from: DateTime<Utc>) -> Result<IntakeReading> {
        let what = "intake";
        let since = from.format("%Y-%m-%dT%H:%M:%SZ");
        let mut items = Vec::new();
        for (repo, forge) in &self.repos {
            let api = forge.repo_api(repo)?;
            let slug = forge.full(repo);
            // Forgejo's ids are unique within one instance; the fleet's intake cursor is
            // keyed across every profile, so an opening is named by its instance too (r16 F2).
            let instance = forge.api_base();
            let mut seen = BTreeSet::new();
            // Open pull requests, for their head branch, source and requested reviewers.
            let pulls: BTreeMap<u64, Value> = forge
                .list("intake pulls", &format!("{api}/pulls?state=open"))
                .await?
                .into_iter()
                .map(|p| {
                    let n = p["number"]
                        .as_u64()
                        .ok_or_else(|| resp(what, "an open pull request without its number"))?;
                    Ok((n, p))
                })
                .collect::<Result<_>>()?;
            for (kind, type_) in [(ItemKind::Issue, "issues"), (ItemKind::Pr, "pulls")] {
                let changed = forge
                    .list(
                        "intake",
                        &format!("{api}/issues?state=open&type={type_}&since={since}"),
                    )
                    .await?;
                for v in &changed {
                    let number = v["number"]
                        .as_u64()
                        .filter(|n| *n != 0)
                        .ok_or_else(|| resp(what, "an item without its number"))?;
                    let updated_at = time(v, "updated_at", what)?;
                    if updated_at < from || !seen.insert(number) {
                        continue;
                    }
                    let id = v["id"]
                        .as_u64()
                        .ok_or_else(|| resp(what, "an item without its id"))?;
                    let pull = match kind {
                        ItemKind::Pr => Some(pulls.get(&number).ok_or_else(|| {
                            resp(what, "a changed pull request not in the open list")
                        })?),
                        ItemKind::Issue => None,
                    };
                    // The latest reopening, from the item's timeline.
                    let timeline = forge
                        .list(
                            "intake timeline",
                            &format!("{api}/issues/{number}/timeline"),
                        )
                        .await?;
                    let mut reopened = None;
                    for e in &timeline {
                        if e["type"] == "reopen" {
                            let eid = e["id"]
                                .as_u64()
                                .ok_or_else(|| resp(what, "a reopening without its id"))?;
                            reopened = Some(Event {
                                id: format!("forgejo-reopen-{eid}@{instance}"),
                                at: time(e, "created_at", what)?,
                            });
                        }
                    }
                    items.push(Item {
                        repo: repo.clone(),
                        kind,
                        node: Node {
                            created: Event {
                                id: format!("forgejo-issue-{id}@{instance}"),
                                at: time(v, "created_at", what)?,
                            },
                            reopened,
                            number,
                            title: v["title"].as_str().unwrap_or("").to_owned(),
                            updated_at,
                            labels: label_names(v, what)?,
                            assigned: assignees(v, what)? > 0,
                            // A person or a team, as GitHub's `reviewRequests` counts both.
                            review_requested: pull.is_some_and(|p| {
                                ["requested_reviewers", "requested_reviewers_teams"]
                                    .iter()
                                    .any(|k| p[*k].as_array().is_some_and(|r| !r.is_empty()))
                            }),
                            author: str_at(v, "/user/login"),
                            cross_repository: pull.is_some_and(|p| {
                                p.pointer("/head/repo/full_name")
                                    .and_then(Value::as_str)
                                    .is_none_or(|h| !h.eq_ignore_ascii_case(&slug))
                            }),
                            head_branch: pull.and_then(|p| str_at(p, "/head/ref")),
                        },
                    });
                }
            }
        }
        items.sort_by_key(|item| (self.index(&item.repo), item.node.number));
        Ok(IntakeReading {
            rate: RateLimit::unmetered(),
            items: Some(items),
        })
    }

    async fn check_access(&self) -> Result<()> {
        // Each repository's own forge and credential (a refusal is `Error::Auth`).
        for (_, forge) in &self.repos {
            forge.read_account().await?;
        }
        Ok(())
    }

    /// Forgejo meters no reads: there is no reset to wait for.
    async fn read_resume_at(&self) -> Option<DateTime<Utc>> {
        None
    }
}
