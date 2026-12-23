//! Facts shared by forge webhook ingress and provider catch-up.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Error, invalid};
use hgl_ai_kit::hub::{is_head, is_repo};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Event {
    pub id: String,
    pub repo: String,
    pub pr: Option<u64>,
    pub commit: Option<String>,
    pub forge: ForgeFact,
    pub review: Option<serde_json::Value>,
    /// The forge's row of a comment that a read found. A webhook has it in its payload.
    pub comment: Option<serde_json::Value>,
    /// Count to publish only if a delayed sync introduces an intermediate head.
    pub push_blocking: Option<u64>,
    /// Provider evidence for a closed PR, kept out of the v1 body.
    pub close_id: Option<u64>,
    /// Only a checked Ready snapshot carries the task and its comparison.
    pub binding: Option<Binding>,
    /// The issue of the verified binding, on a read of the pull request.
    pub task: Option<u64>,
    /// Whether an edit can have moved the base. `None`: the forge does not say.
    pub base_changed: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Binding {
    pub issue: u64,
    pub files: Vec<String>,
    /// Provider ordering evidence staged with the comparison, off wire.
    pub position: Option<u64>,
    pub updates: u64,
    pub anchor: Option<crate::adaptor::Anchor>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventMerge {
    pub merge_commit: String,
    pub resulting_main: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub updated_at: String,
    pub fingerprint: String,
}

impl Revision {
    /// Hash the ordered, provider-normalized fields of the changed record.
    pub fn new(updated_at: &str, fields: &[&str]) -> Option<Self> {
        Some(Self {
            updated_at: timestamp(updated_at)?,
            fingerprint: digest(fields),
        })
    }

    fn valid(&self) -> bool {
        canonical_timestamp(&self.updated_at)
            && self.fingerprint.len() == 64
            && self
                .fingerprint
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }
}

/// A provider record timestamp, normalized without discarding subsecond precision.
pub fn timestamp(value: &str) -> Option<String> {
    Some(
        DateTime::parse_from_rfc3339(value)
            .ok()?
            .with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::AutoSi, true),
    )
}

fn canonical_timestamp(value: &str) -> bool {
    timestamp(value).as_deref() == Some(value)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ReviewVerdict {
    Approved,
    ChangesRequested,
    Commented,
}

/// The review bot's state at a head (v2's BotState).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Bot {
    Clean,
    Findings,
    Running,
    Requested,
    None,
    Limit,
}

/// The hosted checks at a head together (v2's Checks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Checks {
    Pass,
    Fail,
    Pending,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckCounts {
    pub passed: u64,
    pub total: u64,
}

/// The identifiers and revisions of a normalized provider observation. Edit text
/// is hashed before publication. The serialized fields used in IDs are stable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum ForgeFact {
    IssueOpened {
        number: u64,
    },
    IssueEdited {
        number: u64,
        revision: Revision,
    },
    IssueClosed {
        number: u64,
        closed_at: String,
    },
    IssueLabelled {
        number: u64,
        updated_at: String,
        /// Sorted provider label IDs after the change.
        labels: Vec<u64>,
    },
    CommentCreated {
        number: u64,
        comment: u64,
    },
    CommentEdited {
        number: u64,
        comment: u64,
        revision: Revision,
    },
    CommentDeleted {
        number: u64,
        comment: u64,
    },
    Review {
        review: u64,
        verdict: ReviewVerdict,
        blocking: Option<u64>,
    },
    ReviewThreads {
        blocking: Option<u64>,
    },
    Push {
        reference: String,
        before: String,
        /// Ref target object. An annotated tag's object differs from the commit.
        after: String,
    },
    PullRequestMerged {
        merge: EventMerge,
    },
    PullRequestLabelled {
        updated_at: String,
        labels: Vec<u64>,
    },
    PullRequestOpened,
    PullRequestEdited {
        revision: Revision,
    },
    PullRequestSynchronized {
        /// Provider timeline record for this push to the PR.
        push: u64,
    },
    PullRequestClosed {
        closed_at: String,
    },
    /// The open pull request as it was at its head, whole.
    PullRequestRead {
        draft: bool,
        bot: Bot,
        unresolved: u64,
        checks: Checks,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        counts: Option<CheckCounts>,
    },
}

impl ForgeFact {
    pub fn into_event(
        self,
        repo: &str,
        pr: Option<u64>,
        commit: Option<&str>,
    ) -> Result<Event, Error> {
        let event = Event {
            id: self.id(repo, pr),
            repo: repo.into(),
            pr,
            commit: commit.map(str::to_owned),
            forge: self,
            review: None,
            comment: None,
            push_blocking: None,
            close_id: None,
            binding: None,
            task: None,
            base_changed: None,
        };
        event.forge.check_event(&event)?;
        Ok(event)
    }

    pub fn kind(&self) -> &'static str {
        match self {
            Self::IssueOpened { .. }
            | Self::IssueEdited { .. }
            | Self::IssueClosed { .. }
            | Self::IssueLabelled { .. } => "issue",
            Self::CommentCreated { .. }
            | Self::CommentEdited { .. }
            | Self::CommentDeleted { .. } => "comment",
            Self::Review { .. } | Self::ReviewThreads { .. } => "review",
            Self::Push { .. } => "push",
            Self::PullRequestOpened
            | Self::PullRequestLabelled { .. }
            | Self::PullRequestEdited { .. }
            | Self::PullRequestSynchronized { .. }
            | Self::PullRequestMerged { .. }
            | Self::PullRequestRead { .. }
            | Self::PullRequestClosed { .. } => "pr",
        }
    }

    fn id(&self, repo: &str, pr: Option<u64>) -> String {
        let pr = pr.unwrap_or_default();
        let fingerprint = match self {
            Self::Review { review, .. } => digest(&(repo, pr, review)),
            Self::Push {
                reference,
                before,
                after,
            } => digest(&(repo, reference, before, after)),
            _ => digest(&(repo, pr, self)),
        };
        format!("{}-{}", self.kind(), &fingerprint[..24])
    }

    pub(super) fn check_event(&self, event: &Event) -> Result<(), Error> {
        if !is_repo(&event.repo)
            || event.pr == Some(0)
            || event
                .commit
                .as_deref()
                .is_some_and(|head| !exact_commit(head))
        {
            return Err(invalid("invalid forge event subject"));
        }
        let valid = match self {
            Self::IssueOpened { number } => *number > 0 && event.pr.is_none(),
            Self::IssueEdited { number, revision } => {
                *number > 0 && event.pr.is_none() && revision.valid()
            }
            Self::IssueClosed { number, closed_at } => {
                *number > 0 && event.pr.is_none() && canonical_timestamp(closed_at)
            }
            Self::IssueLabelled {
                number,
                updated_at,
                labels,
            } => {
                *number > 0
                    && event.pr.is_none()
                    && canonical_timestamp(updated_at)
                    && !labels.contains(&0)
                    && labels.windows(2).all(|pair| pair[0] < pair[1])
            }
            Self::CommentCreated { number, comment } | Self::CommentDeleted { number, comment } => {
                *number > 0 && *comment > 0 && event.pr.is_none_or(|pr| pr == *number)
            }
            Self::CommentEdited {
                number,
                comment,
                revision,
            } => {
                *number > 0
                    && *comment > 0
                    && event.pr.is_none_or(|pr| pr == *number)
                    && revision.valid()
            }
            Self::Review { review, .. } => {
                *review > 0
                    && event.pr.is_some()
                    && event.commit.as_deref().is_some_and(exact_commit)
            }
            Self::ReviewThreads { .. } => event.pr.is_some() && event.commit.is_some(),
            Self::Push {
                reference,
                before,
                after,
            } => {
                event.pr.is_none()
                    && reference.starts_with("refs/")
                    && reference.len() > 5
                    && reference.len() <= 1024
                    && !reference
                        .chars()
                        .any(|c| c.is_control() || c.is_whitespace())
                    && is_head(before)
                    && exact_commit(after)
                    && event.commit.as_deref().is_some_and(exact_commit)
                    && (reference.starts_with("refs/tags/")
                        || event.commit.as_deref() == Some(after))
            }
            Self::PullRequestMerged { merge } => {
                event.pr.is_some()
                    && event.commit.is_some()
                    && exact_commit(&merge.merge_commit)
                    && exact_commit(&merge.resulting_main)
            }
            Self::PullRequestLabelled { updated_at, labels } => {
                event.pr.is_some()
                    && canonical_timestamp(updated_at)
                    && !labels.contains(&0)
                    && labels.windows(2).all(|pair| pair[0] < pair[1])
            }
            Self::PullRequestOpened => event.pr.is_some(),
            Self::PullRequestEdited { revision } => event.pr.is_some() && revision.valid(),
            Self::PullRequestSynchronized { push } => {
                *push > 0 && event.pr.is_some() && event.commit.as_deref().is_some_and(exact_commit)
            }
            Self::PullRequestClosed { closed_at } => {
                event.pr.is_some() && canonical_timestamp(closed_at)
            }
            Self::PullRequestRead { counts, .. } => {
                event.pr.is_some()
                    && event.commit.is_some()
                    && counts.is_none_or(|c| c.passed <= c.total)
            }
        };
        if !valid {
            return Err(invalid("invalid forge event fact"));
        }
        Ok(())
    }
}

pub fn exact_commit(value: &str) -> bool {
    is_head(value) && value.bytes().any(|b| b != b'0')
}

pub(crate) fn digest(value: &(impl Serialize + ?Sized)) -> String {
    let bytes = serde_json::to_vec(value).expect("forge fact identity serializes");
    hex::encode(Sha256::digest(bytes))
}
