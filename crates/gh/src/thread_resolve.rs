//! `thread resolve` above the port (FORGE-5): who may resolve a review thread. The
//! thread's opener, the owner or the controller may; any other seat is refused before the
//! forge is written to. The port entry ([`ForgeWrite::resolve_thread`]) does the rest.
//!
//! The asker comes authenticated from the caller (the bridge that started the turn, or the
//! owner's console). The opener is read from the forge: a thread the owner's login opened
//! is the owner's; one a fleet login opened (`note_authors`) names its seat in its first
//! line, as every fleet comment does (`[family] (seat, model) ...`). A thread opened by
//! anyone else names no seat, so only the owner or the controller may resolve it.

use std::sync::LazyLock;

use hgl_ai_proto::Seat;
use regex::Regex;

use crate::forge::{ForgeWrite, ReviewThreadComment, ThreadResolution, ThreadResolveOutcome};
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

/// Resolve thread `resolution.thread` of `repo#number` for `asker`, replying on it. A seat
/// that is not the thread's opener (nor the controller) is refused with nothing written.
pub async fn resolve<F: ForgeWrite>(
    forge: &F,
    s: &Settings,
    repo: &str,
    asker: &Asker,
    resolution: &ThreadResolution,
) -> Result<ThreadResolveOutcome> {
    let threads = forge.review_threads(repo, resolution.number).await?;
    let Some(first) = threads
        .iter()
        .filter_map(|t| t.first_comment.as_ref())
        .find(|c| c.id == Some(resolution.thread))
    else {
        return Ok(ThreadResolveOutcome::NoSuchThread);
    };
    if !may_resolve(s, asker, &opener(s, first)) {
        return Err(Error::Invalid(format!(
            "{repo}#{}: only the thread's opener, the owner or the controller may resolve thread {}; nothing written",
            resolution.number, resolution.thread
        )));
    }
    let who = match asker {
        Asker::Owner => "the owner".to_owned(),
        Asker::Seat(seat) => format!("`{seat}`"),
    };
    let reply = ThreadResolution {
        reply: format!("Resolved by {who}.\n\n{}", resolution.reply.trim()),
        ..resolution.clone()
    };
    forge.resolve_thread(repo, &reply).await
}
