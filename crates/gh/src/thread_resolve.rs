//! `thread resolve` above the port (FORGE-5): who may resolve a review thread. The
//! thread's opener, the owner or the controller may; any other seat is refused before the
//! forge is written to. Then it replies on the thread
//! ([`ForgeWrite::reply_to_review_thread`]) and resolves it
//! ([`ForgeWrite::resolve_review_thread`]), both at the exact head. A provider that keeps
//! its own records (Forgejo) finds its earlier reply on a retry instead of posting again.
//!
//! The asker comes authenticated from the caller (the bridge that started the turn, or the
//! owner's console). The opener is read from the forge: a thread the owner's login opened
//! is the owner's; one a fleet login opened (`note_authors`) names its seat in its first
//! line, as every fleet comment does (`[family] (seat, model) ...`). A thread opened by
//! anyone else names no seat, so only the owner or the controller may resolve it.
//!
//! Only the hub roles that run this check write the records it closes (the controller, the
//! lander, the coordinator; hgl-ai#833): a seat asks one of them, which authenticates the
//! asker before it calls [`resolve`]. A seat's own hub credential can read a record and not
//! write one.

use std::sync::LazyLock;

use hgl_ai_proto::Seat;
use hgl_ai_proto::review_thread::{Outcome, Resolve};
use regex::Regex;

use crate::forge::write::ReviewReply;
use crate::forge::{ForgeWrite, ReviewThreadComment, ThreadReply, ThreadResolution};
use crate::{Error, Result, Settings};

/// Who asks to resolve a thread, as authenticated by the caller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Asker {
    Owner,
    Seat(Seat),
}

/// Who opened a thread, as far as the forge shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Opener {
    Owner,
    Seat(Seat),
    /// Not the owner and no fleet seat named: only the owner or the controller resolves it.
    Other,
}

static HEADER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\[[A-Za-z0-9@._-]{1,40}\] \(([a-z][a-z0-9-]{0,31})[,)]").unwrap()
});

/// The opener of the thread whose first comment is `first`.
pub fn opener(s: &Settings, first: &ReviewThreadComment) -> Opener {
    let Some(author) = first.author.as_deref() else {
        return Opener::Other;
    };
    if author.eq_ignore_ascii_case(&s.owner) {
        return Opener::Owner;
    }
    let fleet = s
        .note_authors
        .iter()
        .any(|a| a.eq_ignore_ascii_case(author));
    if !fleet || first.author_is_bot {
        return Opener::Other;
    }
    let line = first.body.lines().next().unwrap_or_default().trim_start();
    HEADER
        .captures(line)
        .and_then(|c| Seat::new(c[1].to_owned()).ok())
        .map_or(Opener::Other, Opener::Seat)
}

/// Whether `asker` may resolve a thread `opener` opened.
pub fn may_resolve(s: &Settings, asker: &Asker, opener: &Opener) -> bool {
    match asker {
        Asker::Owner => true,
        Asker::Seat(seat) if *seat == s.controller => true,
        Asker::Seat(seat) => matches!(opener, Opener::Seat(o) if o == seat),
    }
}

/// One `thread resolve`: the thread (its [`crate::forge::ReviewThread::id`]) of pull request `number`,
/// judged at `head`, and the reply to leave on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub number: u64,
    pub thread: String,
    pub head: String,
    pub reply: String,
}

/// Resolve a thread for `asker`, replying on it first. A seat that is not the thread's
/// opener (nor the controller) is refused with nothing written; a thread already resolved
/// gets no reply.
pub async fn resolve<F: ForgeWrite>(
    forge: &F,
    s: &Settings,
    repo: &str,
    asker: &Asker,
    request: &Request,
    fence: &crate::forge::Fence<'_>,
) -> Result<ThreadResolution> {
    let threads = forge.review_threads(repo, request.number).await?;
    let Some((resolved, first, seen)) = threads.iter().find_map(|t| {
        t.first_comment
            .as_ref()
            .filter(|_| t.id == request.thread)
            .map(|c| (t.resolved, c, t.seen.clone()))
    }) else {
        return Ok(ThreadResolution::NotFound);
    };
    if !may_resolve(s, asker, &opener(s, first)) {
        return Err(Error::ThreadForbidden);
    }
    if resolved {
        return Ok(ThreadResolution::AlreadyResolved);
    }
    let who = match asker {
        Asker::Owner => "the owner".to_owned(),
        Asker::Seat(seat) => format!("`{seat}`"),
    };
    let body = format!("Resolved by {who}.\n\n{}", request.reply.trim());
    let (n, head, thread) = (request.number, &request.head, &request.thread);
    let seen = match forge
        .reply_to_review_thread_as_read(
            repo,
            n,
            head,
            thread,
            ReviewReply {
                body: &body,
                seen: seen.as_deref(),
            },
            fence,
        )
        .await?
    {
        ThreadReply::Posted(_) => seen,
        ThreadReply::Disposition { seen } => Some(seen),
        ThreadReply::HeadMoved { head } => return Ok(ThreadResolution::HeadMoved { head }),
        ThreadReply::NotFound => return Ok(ThreadResolution::NotFound),
    };
    // Closed as far as what was read and authorized here, never further.
    match forge
        .resolve_review_thread_as_read(repo, n, head, thread, seen.as_deref(), fence)
        .await
        .map_err(Error::after_thread_reply)?
    {
        // A push between the two operations is already after the disposition.
        ThreadResolution::HeadMoved { head } => Err(Error::ThreadWriteHeadMoved {
            operation: "reply_to_review_thread",
            head,
        }),
        ThreadResolution::NotFound => {
            Err(Error::FindingChanged("closure lookup").after_thread_reply())
        }
        outcome => Ok(outcome),
    }
}

/// Execute a private bridge request using only the service's settings and hub.
pub async fn dispatch(
    s: &Settings,
    bus: &hgl_ai_bus::Bus,
    seat: &Seat,
    draft: Resolve,
) -> Result<Outcome> {
    use crate::forge::{self, Forge};
    use crate::guard::Guard;

    draft.validate().map_err(|e| Error::Invalid(e.into()))?;
    let repo = hgl_ai_proto::repo_key(&draft.repo);
    if !s.repos.iter().any(|r| r.eq_ignore_ascii_case(&repo)) || s.github_serves(&repo) {
        return Err(Error::Invalid(
            "expected a configured Forgejo repository".into(),
        ));
    }
    let gh = crate::exec::GhCli::no_github();
    let forge = forge::for_repo(&gh, s, &repo)?.with_existing_findings(bus);
    let guard = Guard::new(Some(bus), None);
    let forge = forge::Guarded::new(&forge, guard);
    // Check even a no-op retry at the requested head. The provider checks again
    // on both sides of each write.
    let head = forge.land_pull(&repo, draft.pr).await?.head;
    if !head.eq_ignore_ascii_case(&draft.head) {
        return Ok(Outcome::StaleHead { head });
    }
    let request = Request {
        number: draft.pr,
        thread: draft.thread.to_string(),
        head: draft.head,
        reply: draft.reply,
    };
    outcome(
        resolve(
            &forge,
            s,
            &repo,
            &Asker::Seat(seat.clone()),
            &request,
            &forge::Fence::none(),
        )
        .await,
    )
}

pub(crate) fn outcome(result: Result<ThreadResolution>) -> Result<Outcome> {
    Ok(match result {
        Ok(ThreadResolution::Resolved) => Outcome::Resolved,
        Ok(ThreadResolution::AlreadyResolved) => Outcome::AlreadyResolved,
        Ok(ThreadResolution::NotFound) => Outcome::NotFound,
        Ok(ThreadResolution::HeadMoved { head }) => Outcome::StaleHead { head },
        Err(Error::ThreadForbidden) => Outcome::Forbidden,
        Err(Error::ThreadWriteHeadMoved { operation, head }) => Outcome::HeadMovedAfterWrite {
            operation: operation.into(),
            head,
        },
        Err(Error::FindingChanged(during)) => Outcome::FindingChanged {
            during: during.into(),
            reply_acknowledged: false,
        },
        Err(Error::ThreadReplyIndeterminate) => Outcome::Indeterminate {
            reply_acknowledged: false,
        },
        Err(Error::ThreadReplyAcknowledged(source)) => match *source {
            Error::FindingChanged(during) => Outcome::FindingChanged {
                during: during.into(),
                reply_acknowledged: true,
            },
            _ => Outcome::Indeterminate {
                reply_acknowledged: true,
            },
        },
        Err(e) => return Err(e),
    })
}
