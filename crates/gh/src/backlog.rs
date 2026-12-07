//! `HGL_STATE/backlog` and the daily `HGL_METRICS` samples (docs/owner.md §3): one batched
//! GraphQL read of the open issues of every configured repository, every 15 minutes, rendered as
//!
//! ```text
//! # read <UTC>
//! # open <repo> <count>
//! # label <repo> <label> <count>
//! # priority <repo> <repo> ...
//! # unassigned <repo> <number>
//! REPO<TAB>NUMBER<TAB>priority|ready<TAB>CREATED<TAB>TITLE
//! ```
//!
//! One `open` line per repository; one `label` line per repository and label with open
//! issues, sorted (a label may contain spaces: the repository is the first word, the count the
//! last). The rows are the claimable queue in order (docs/work.md WORK-1, WORK-3): every issue
//! with the repository’s priority label, then those with its ready label; within each, the repositories of
//! `github.queue_priority` first, in its order, then the rest; then oldest first (ties in the
//! configured order of repositories, then by number). The `priority` line, present when that
//! list is not empty, names it. An issue also
//! marked claimed, blocked, needs-owner or PR-ready is left out.
//! Times are UTC in the compact form of a note's `created_at`. A title has tabs, CR and LF as
//! spaces and at most 200 characters.
//!
//! The same read gives each repository's sample of the UTC day, `HGL_METRICS/<repo>.<YYYYMMDD>`:
//! open issues, issues opened and closed that day, open issues per label. Every round rewrites
//! it, so the day's last round is the day's sample.

use crate::{Result, state, store};
use hgl_ai_bus::Bus;

pub use crate::forge::backlog::{
    BACKLOG_EVERY, Backlog, QueueRow, Reading, TITLE_MAX, clean_title, due, prioritise,
};
#[allow(unused_imports)]
pub(crate) use crate::forge::backlog::{Candidate, order};

/// Write a reading to the hub: `backlog`, then each repository's sample of the day.
pub async fn publish(b: &Bus, r: &Reading) -> Result<()> {
    store::put_latest(b, state::KEY_BACKLOG, &r.backlog.render()).await?;
    for m in &r.samples {
        b.metrics_put(m).await?;
    }
    Ok(())
}
