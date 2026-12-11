//! Facts shared by forge webhook ingress and provider catch-up.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{Event, EventKind};
use crate::{ProtoError, check_head};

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
    },
    Push {
        reference: String,
        before: String,
        /// Ref target object. An annotated tag's object differs from the commit.
        after: String,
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
}

impl ForgeFact {
    pub fn into_event(
        self,
        repo: &str,
        pr: Option<u64>,
        commit: Option<&str>,
        at: String,
        by: String,
    ) -> Result<Event, ProtoError> {
        let mut event = Event::new(self.id(repo, pr), at, by, self.kind());
        event.repo = Some(repo.into());
        event.pr = pr;
        event.commit = commit.map(str::to_owned);
        event.forge = Some(self);
        event.check()?;
        Ok(event)
    }

    fn kind(&self) -> EventKind {
        match self {
            Self::IssueOpened { .. }
            | Self::IssueEdited { .. }
            | Self::IssueClosed { .. }
            | Self::IssueLabelled { .. } => EventKind::Issue,
            Self::CommentCreated { .. }
            | Self::CommentEdited { .. }
            | Self::CommentDeleted { .. } => EventKind::Comment,
            Self::Review { .. } => EventKind::Review,
            Self::Push { .. } => EventKind::Push,
            Self::PullRequestOpened
            | Self::PullRequestEdited { .. }
            | Self::PullRequestSynchronized { .. }
            | Self::PullRequestClosed { .. } => EventKind::PullRequest,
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

    pub(super) fn check_event(&self, event: &Event) -> Result<(), ProtoError> {
        let invalid = || ProtoError::Note("invalid forge event fact".into());
        let repo = event.repo.as_deref().ok_or_else(invalid)?;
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
                    && check_head(before).is_ok()
                    && exact_commit(after)
                    && event.commit.as_deref().is_some_and(exact_commit)
                    && (reference.starts_with("refs/tags/")
                        || event.commit.as_deref() == Some(after))
            }
            Self::PullRequestOpened => event.pr.is_some(),
            Self::PullRequestEdited { revision } => event.pr.is_some() && revision.valid(),
            Self::PullRequestSynchronized { push } => {
                *push > 0 && event.pr.is_some() && event.commit.as_deref().is_some_and(exact_commit)
            }
            Self::PullRequestClosed { closed_at } => {
                event.pr.is_some() && canonical_timestamp(closed_at)
            }
        };
        if !valid || event.kind != self.kind() {
            return Err(invalid());
        }
        if event.id != self.id(repo, event.pr) {
            return Err(ProtoError::Note(
                "event id does not match the forge fact".into(),
            ));
        }
        Ok(())
    }
}

pub fn exact_commit(value: &str) -> bool {
    check_head(value).is_ok() && value.bytes().any(|b| b != b'0')
}

fn digest(value: &(impl Serialize + ?Sized)) -> String {
    let bytes = serde_json::to_vec(value).expect("forge fact identity serializes");
    hex::encode(Sha256::digest(bytes))
}
