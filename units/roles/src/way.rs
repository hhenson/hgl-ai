//! The operator's ways past a stall, as the text of the stalled state names them
//! (design/v3/3-contracts.md, "The way out"). A role runs none of them.
use crate::{TreeError, job::Job, redact::single_line, review::Kind, work::WORK_FILE};

/// The longest reason of a result, in bytes.
const MOST: usize = 512;

/// `why` with the way past it. A long reason is cut, and never the way.
pub fn with(why: &str, way: &str) -> String {
    let room = MOST.saturating_sub(way.len() + 2);
    format!("{}. {way}", single_line(why, room))
}

/// Past a checkout or a journal that no turn can use: the place is made anew.
pub fn renew(key: &str) -> String {
    format!(
        "The operator's way past it: `hgl-ai bridge override tree remove {key} --reason TEXT` \
         saves the work, but a submodule's unpushed work has to be pushed or dropped first. \
         Push what it saved to the task's branch, move the saved file away, then `hgl-ai tree \
         reopen {key} --reason TEXT`"
    )
}

/// Past tree's `removed`. It has one code for a place that is gone and for a turn of an
/// earlier life of the task, and only its `reopen` tells them apart.
pub fn removed(j: &Job) -> String {
    format!(
        "If the task goes on: `hgl-ai tree reopen {} --reason TEXT`. If that says \
         `not-removed`, this turn is of an earlier life of the task: `hgl-ai bridge override \
         drop NOTE --at REVISION --reason TEXT` if its note still waits, then {}",
        j.key(),
        step(j)
    )
}

/// Past tree's `not-clean`, which `why` explains.
pub fn unclean(j: &Job, why: &str) -> String {
    match &j.create {
        // The one refusal that is of the request's branch. Any other needs a new place.
        Some(create) if why.contains("requested branch differs") => branch(&j.key(), create),
        _ => renew(&j.key()),
    }
}

/// The coordinator's step that asks for the turn's work again. No step asks for a sign-off
/// or a contract read: there the change lands without it.
pub fn step(j: &Job) -> String {
    let (repo, issue) = (j.repo(), j.issue());
    match &j.review {
        Some(r) if r.kind == Kind::Review => format!(
            "`hgl-ai coordinator override step {repo}#{issue} review --pr {} --head {} \
             --reason TEXT`",
            r.pr, r.head
        ),
        Some(r) => format!(
            "`hgl-ai land override merge {repo}#{} {} --reason TEXT`",
            r.pr, r.head
        ),
        None => {
            format!("`hgl-ai coordinator override step {repo}#{issue} assign --reason TEXT`")
        }
    }
}

/// Past a turn that gave no verdict.
pub fn unanswered(j: &Job) -> String {
    format!("The operator's way past it: {}", step(j))
}

/// After a turn that paid an older debt and could not go on to its own note.
pub fn paid(j: &Job) -> String {
    format!(
        "The owed round end is paid, and the next turn goes on. If the note does not come \
         again: {}",
        step(j)
    )
}

/// Past a tree at another branch than its pull request's, which `create` names.
pub fn branch(key: &str, create: &serde_json::Value) -> String {
    let branch = single_line(create["branch"].as_str().unwrap_or_default(), 150);
    format!(
        "The operator's way past it: `hgl-ai bridge override tree set-branch {key} {branch} \
         --reason TEXT`"
    )
}

/// Past a place that a closing turn cannot remove.
pub fn remove(key: &str) -> String {
    format!(
        "The operator's way past it: `hgl-ai bridge override tree remove {key} --reason TEXT`, \
         which saves the work first, but refuses a submodule's unpushed work: push or drop \
         that in the checkout, then ask again"
    )
}

/// Past a question that nothing will answer, for the operator whose `ready` it refused.
pub fn question(ids: &[String], repo: &str, issue: u64) -> String {
    format!(
        "Ready refused: this task waits for the owner's answer to {}, and no override stands in \
         for one. For a question that nothing will answer: `hgl-ai thread override close ID \
         --reason TEXT`, then `hgl-ai coordinator override step {repo}#{issue} assign --reason \
         TEXT` for a turn that withdraws it, then this override again",
        single_line(&ids.join(", "), 100)
    )
}

/// The error of a read of the journal. A file that is no journal is so at every turn.
pub fn unread(e: anyhow::Error, key: &str) -> anyhow::Error {
    let journal = match e.downcast_ref() {
        Some(TreeError::Json { path, .. } | TreeError::Io { path, .. }) => {
            path.ends_with(WORK_FILE)
        }
        _ => false,
    };
    if journal {
        anyhow::anyhow!(with(&e.to_string(), &renew(key)))
    } else {
        e
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_reason_leaves_the_way_whole() {
        let way = renew("host-a=demo=12");
        let text = with(&"x".repeat(2000), &way);
        assert!(text.len() <= MOST, "{}", text.len());
        assert!(text.ends_with(&way), "{text}");
    }
}
