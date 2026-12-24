//! Forgejo's grouped event headers and the subscribed event types they represent.

use crate::fact::Event;
use crate::fact::{ForgeFact, ReviewVerdict, Revision, timestamp};
use axum::http::StatusCode;
use serde_json::Value;

use super::super::ForgejoForge;
use super::{review, risk::Subject, sync};

const BAD: StatusCode = StatusCode::BAD_REQUEST;
const UPSTREAM: StatusCode = StatusCode::BAD_GATEWAY;

#[derive(Default)]
pub(super) struct Normalized {
    pub events: Vec<Event>,
    pub reviews: review::Evidence,
}

impl Normalized {
    pub fn events(events: Vec<Event>) -> Self {
        Self {
            events,
            ..Default::default()
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Delivery {
    Issue,
    IssueLabel,
    PullLabel,
    Comment {
        pull: bool,
    },
    Review(ReviewVerdict),
    /// A review was dismissed, edited or deleted. It publishes nothing.
    ReviewChanged(ReviewVerdict),
    Threads,
    Push,
    PullRequest,
    Sync,
}

impl Delivery {
    pub(super) fn supports_subscription(event: &str) -> bool {
        matches!(
            event,
            "issues"
                | "issue_label"
                | "pull_request_label"
                | "issue_comment"
                | "pull_request_comment"
                | "pull_request_review"
                | "pull_request_review_approved"
                | "pull_request_review_rejected"
                | "pull_request_review_comment"
                | "pull_request"
                | "pull_request_sync"
        )
    }

    pub(super) fn supports_header(event: &str) -> bool {
        matches!(
            event,
            "issues"
                | "issue_comment"
                | "pull_request_approved"
                | "pull_request_rejected"
                | "pull_request_comment"
                | "pull_request_review_comment"
                | "push"
                | "pull_request"
        )
    }

    pub(super) fn route(event: &str, payload: &Value) -> Option<Self> {
        let action = payload["action"].as_str().unwrap_or_default();
        Some(match (event, action) {
            ("issues", "opened" | "reopened" | "edited" | "closed") => Self::Issue,
            ("issues", "label_updated" | "label_cleared") => Self::IssueLabel,
            ("issue_comment", "created" | "edited" | "deleted") => Self::Comment {
                pull: payload["is_pull"] == true
                    || payload["pull_request"].is_object()
                    || payload["issue"]["pull_request"].is_object(),
            },
            ("pull_request_approved", "reviewed") => Self::Review(ReviewVerdict::Approved),
            ("pull_request_rejected", "reviewed") => Self::Review(ReviewVerdict::ChangesRequested),
            ("pull_request_comment", "reviewed") => Self::Review(ReviewVerdict::Commented),
            (
                "pull_request_comment" | "pull_request_review_comment",
                "created" | "edited" | "deleted",
            ) => Self::Threads,
            ("pull_request_approved", "dismissed" | "edited" | "deleted") => {
                Self::ReviewChanged(ReviewVerdict::Approved)
            }
            ("pull_request_rejected", "dismissed" | "edited" | "deleted") => {
                Self::ReviewChanged(ReviewVerdict::ChangesRequested)
            }
            ("pull_request_comment", "dismissed") => Self::ReviewChanged(ReviewVerdict::Commented),
            ("push", _) => Self::Push,
            ("pull_request", "label_updated" | "label_cleared") => Self::PullLabel,
            ("pull_request", "opened" | "reopened" | "edited" | "closed") => Self::PullRequest,
            ("pull_request", "synchronized") => Self::Sync,
            _ => return None,
        })
    }

    // The issue or the pull request that it is about, as it was signed.
    fn item(self, payload: &Value) -> &Value {
        match self {
            Self::Issue | Self::IssueLabel | Self::Comment { .. } => &payload["issue"],
            Self::Threads if !payload["pull_request"].is_object() => &payload["issue"],
            _ => &payload["pull_request"],
        }
    }

    pub(super) fn number(self, payload: &Value) -> Result<u64, StatusCode> {
        number(self.item(payload), payload)
    }

    /// The labels that it showed when it came, which the forge may not show any
    /// more. Those with no usable name are none that a document can state.
    pub(super) fn shown(self, payload: &Value) -> Vec<Value> {
        let labels = self.item(payload)["labels"].as_array();
        let names = labels.into_iter().flatten().map(|row| &row["name"]);
        let usable = |name: &&Value| {
            let name = name.as_str().map(|s| s.chars().count());
            name.is_some_and(|count| (1..=255).contains(&count))
        };
        names.filter(usable).cloned().collect()
    }

    /// Which documents it concerns. A closed pull request gets none.
    pub(super) fn concerns(self, number: u64, payload: &Value) -> Subject {
        match self {
            Self::Issue | Self::IssueLabel | Self::Comment { pull: false } => {
                Subject::Issue(number)
            }
            Self::PullRequest | Self::PullLabel | Self::Sync
                if self.item(payload)["state"] != "closed" =>
            {
                Subject::Pull(number)
            }
            _ => Subject::Text(number),
        }
    }

    fn event_type(self) -> &'static str {
        match self {
            Self::Issue => "issues",
            Self::IssueLabel => "issue_label",
            Self::PullLabel => "pull_request_label",
            Self::Comment { pull: false } => "issue_comment",
            Self::Comment { pull: true } => "pull_request_comment",
            Self::Review(ReviewVerdict::Approved)
            | Self::ReviewChanged(ReviewVerdict::Approved) => "pull_request_review_approved",
            Self::Review(ReviewVerdict::ChangesRequested)
            | Self::ReviewChanged(ReviewVerdict::ChangesRequested) => {
                "pull_request_review_rejected"
            }
            Self::Review(ReviewVerdict::Commented)
            | Self::ReviewChanged(ReviewVerdict::Commented) => "pull_request_review_comment",
            Self::Threads => "pull_request_review_comment",
            Self::Push => "push",
            Self::PullRequest => "pull_request",
            Self::Sync => "pull_request_sync",
        }
    }

    pub(super) fn in_scope(self, event_type: Option<&str>, subscriptions: &[String]) -> bool {
        let expected = self.event_type();
        event_type.is_none_or(|actual| actual == expected)
            && subscriptions.iter().any(|sub| {
                sub == expected
                    || (matches!(
                        self,
                        Self::Review(_) | Self::ReviewChanged(_) | Self::Threads
                    ) && sub == "pull_request_review")
            })
    }

    pub(super) async fn normalize(
        self,
        repo: &ForgejoForge,
        main_branch: &str,
        review_bot: &str,
        payload: &Value,
        origin: &sync::Origin,
    ) -> Result<Normalized, StatusCode> {
        let mut pr = None;
        let mut commit = None;
        let action = payload["action"].as_str().unwrap_or_default();
        let issue = &payload["issue"];
        let pull = &payload["pull_request"];
        let fact = match self {
            Self::Issue => issue_fact(action, issue, payload)?,
            Self::IssueLabel => label_fact(issue, payload)?,
            Self::PullLabel => {
                pr = Some(number(pull, payload)?);
                ForgeFact::PullRequestLabelled {
                    updated_at: date(&pull["updated_at"])?,
                    labels: labels(pull)?,
                }
            }
            Self::Comment { pull } => {
                let number = number(issue, payload)?;
                if pull {
                    pr = Some(number);
                    if payload["pull_request"].is_object()
                        && payload["pull_request"]["number"].as_u64() != pr
                    {
                        return Err(BAD);
                    }
                }
                comment_fact(action, number, &payload["comment"])?
            }
            Self::Review(verdict) => {
                let number = number(pull, payload)?;
                return review::observe(
                    repo,
                    number,
                    review_bot,
                    verdict,
                    self.event_type(),
                    payload,
                )
                .await;
            }
            Self::ReviewChanged(_) | Self::Threads => return Ok(Normalized::default()),
            Self::Push => {
                let after = string(&payload["after"])?;
                if after == "0000000000000000000000000000000000000000" {
                    return Ok(Normalized::default());
                }
                let reference = string(&payload["ref"])?;
                // Forgejo peels the tag in the repository before constructing
                // head_commit. The signed after field retains the ref object.
                let head = if reference.starts_with("refs/tags/") {
                    string(&payload["head_commit"]["id"])?
                } else {
                    after
                };
                commit = Some(head.to_owned());
                ForgeFact::Push {
                    reference: reference.to_owned(),
                    before: string(&payload["before"])?.to_owned(),
                    after: after.to_owned(),
                }
            }
            Self::Sync => {
                let number = number(pull, payload)?;
                return sync::observe(repo, number, payload, origin)
                    .await?
                    .into_iter()
                    .map(|(push, head)| {
                        event(
                            repo,
                            Some(number),
                            Some(&head),
                            ForgeFact::PullRequestSynchronized { push },
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()
                    .map(Normalized::events);
            }
            Self::PullRequest => {
                if action == "closed"
                    && pull["merged"] != false
                    && let Some(merged) = repo
                        .merge_from_delivery(main_branch, payload)
                        .await
                        .map_err(|_| UPSTREAM)?
                {
                    return Ok(Normalized::events(vec![merged]));
                }
                pr = Some(number(pull, payload)?);
                pull_fact(action, pull)?
            }
        };
        // For closed PRs the recorder resolves the closure's stored head.
        if matches!(self, Self::PullRequest | Self::PullLabel) && pull["state"] != "closed" {
            commit = crate::sha_at(pull, "/head/sha").map(str::to_owned);
        }
        let mut observed = event(repo, pr, commit.as_deref(), fact)?;
        if matches!(self, Self::PullRequest | Self::PullLabel)
            && pull["state"] == "closed"
            && pull["merged"] != true
        {
            observed.close_id = Some(sync::close_id(repo, pr.ok_or(BAD)?, pull).await?);
        }
        if matches!(observed.forge, ForgeFact::PullRequestEdited { .. }) {
            observed.base_changed = base_changed(payload, main_branch);
        }
        Ok(Normalized::events(vec![observed]))
    }
}

/// Whether an edit can have moved the base. Forgejo names each field that it
/// changed in `changes`: `title`, `body`, and `ref` for the base. Its `from`
/// there can be the new base, so only the name counts. The pull request is the
/// live one: another base than main shows a change whose own hook is yet to come.
fn base_changed(payload: &Value, main_branch: &str) -> Option<bool> {
    let changes = payload["changes"].as_object()?;
    if changes.contains_key("ref") || payload["pull_request"]["base"]["ref"] != main_branch {
        return Some(true);
    }
    let text = |field: &String| matches!(field.as_str(), "title" | "body");
    (!changes.is_empty() && changes.keys().all(text)).then_some(false)
}

fn event(
    repo: &ForgejoForge,
    pr: Option<u64>,
    commit: Option<&str>,
    fact: ForgeFact,
) -> Result<Event, StatusCode> {
    fact.into_event(&repo.repo, pr, commit).map_err(|_| BAD)
}

fn issue_fact(action: &str, issue: &Value, payload: &Value) -> Result<ForgeFact, StatusCode> {
    let number = number(issue, payload)?;
    Ok(match action {
        "opened" | "reopened" => ForgeFact::IssueOpened { number },
        "edited" => ForgeFact::IssueEdited {
            number,
            revision: revision(issue, &[&issue["title"], &issue["body"]])?,
        },
        "closed" => ForgeFact::IssueClosed {
            number,
            closed_at: date(&issue["closed_at"])?,
        },
        _ => unreachable!("checked issue action"),
    })
}

fn label_fact(issue: &Value, payload: &Value) -> Result<ForgeFact, StatusCode> {
    let number = number(issue, payload)?;
    // Forgejo supplies the resulting set and issue revision for both add and
    // remove. It does not supply a label operation ID.
    Ok(ForgeFact::IssueLabelled {
        number,
        updated_at: date(&issue["updated_at"])?,
        labels: labels(issue)?,
    })
}
fn labels(issue: &Value) -> Result<Vec<u64>, StatusCode> {
    let mut labels = issue["labels"]
        .as_array()
        .ok_or(BAD)?
        .iter()
        .map(|label| id(&label["id"]))
        .collect::<Result<Vec<_>, _>>()?;
    labels.sort_unstable();
    labels.dedup();
    Ok(labels)
}

/// What a read of the forge says of one comment: that it was made, and its last
/// edit. The forge's times are in whole seconds, so with two equal ones it can have
/// been edited too. The recorder drops what it has published before.
pub(super) fn existing_comment(
    repo: &ForgejoForge,
    number: u64,
    pull: bool,
    row: &Value,
) -> Result<Vec<Event>, StatusCode> {
    let at = |field: &str| row[field].as_str().and_then(timestamp);
    let edited = at("created_at").is_some() && at("updated_at").is_some();
    let mut events = Vec::new();
    for action in ["created", "edited"] {
        if action == "edited" && !edited {
            continue;
        }
        let fact = comment_fact(action, number, row)?;
        let mut found = event(repo, pull.then_some(number), None, fact)?;
        found.comment = Some(row.clone());
        events.push(found);
    }
    Ok(events)
}

fn comment_fact(action: &str, number: u64, value: &Value) -> Result<ForgeFact, StatusCode> {
    let comment = id(&value["id"])?;
    Ok(match action {
        "created" => ForgeFact::CommentCreated { number, comment },
        "edited" => ForgeFact::CommentEdited {
            number,
            comment,
            revision: revision(value, &[&value["body"]])?,
        },
        "deleted" => ForgeFact::CommentDeleted { number, comment },
        _ => unreachable!("checked comment action"),
    })
}

/// The revision that `pull-request-edited` states.
pub(super) fn pull_revision(pull: &Value) -> Result<Revision, StatusCode> {
    revision(pull, &[&pull["title"], &pull["body"], &pull["base"]["ref"]])
}

fn pull_fact(action: &str, pull: &Value) -> Result<ForgeFact, StatusCode> {
    Ok(match action {
        "opened" | "reopened" => ForgeFact::PullRequestOpened,
        "edited" => ForgeFact::PullRequestEdited {
            revision: pull_revision(pull)?,
        },
        "closed" => ForgeFact::PullRequestClosed {
            closed_at: date(&pull["closed_at"])?,
        },
        _ => unreachable!("checked pull request action"),
    })
}

fn number(item: &Value, payload: &Value) -> Result<u64, StatusCode> {
    let number = id(&item["number"])?;
    if payload
        .get("number")
        .is_some_and(|outer| outer.as_u64() != Some(number))
    {
        return Err(BAD);
    }
    Ok(number)
}

pub(super) fn id(value: &Value) -> Result<u64, StatusCode> {
    value.as_u64().filter(|id| *id != 0).ok_or(BAD)
}

pub(super) fn string(value: &Value) -> Result<&str, StatusCode> {
    value.as_str().ok_or(BAD)
}

fn date(value: &Value) -> Result<String, StatusCode> {
    timestamp(string(value)?).ok_or(BAD)
}

fn revision(item: &Value, fields: &[&Value]) -> Result<Revision, StatusCode> {
    let fields = fields
        .iter()
        .map(|field| string(field))
        .collect::<Result<Vec<_>, _>>()?;
    Revision::new(string(&item["updated_at"])?, &fields).ok_or(BAD)
}
