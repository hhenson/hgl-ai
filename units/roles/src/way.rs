//! The operator's ways past a stall, as the text of the stalled state names them
//! (design/v3/3-contracts.md, "The way out"). A role runs none of them.
use crate::{TreeError, redact::single_line};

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
         saves the work. Push that to the task's branch, move the saved file away, then \
         `hgl-ai tree reopen {key} --reason TEXT`"
    )
}

/// Past a place that was removed while its task goes on.
pub fn reopen(key: &str) -> String {
    format!("If the task goes on: `hgl-ai tree reopen {key} --reason TEXT`")
}

/// Past a tree at another branch than its pull request's, which `create` names.
pub fn branch(key: &serde_json::Value, create: &serde_json::Value) -> String {
    let of = |v: &serde_json::Value| single_line(v.as_str().unwrap_or_default(), 150);
    format!(
        "The operator's way past it: `hgl-ai bridge override tree set-branch {} {} --reason TEXT`",
        of(key),
        of(&create["branch"])
    )
}

/// Past a place that a closing turn cannot remove.
pub fn remove(key: &str) -> String {
    format!(
        "The operator's way past it: `hgl-ai bridge override tree remove {key} --reason TEXT`, \
         which saves the work first"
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

/// The error of a read of the journal. One that is no journal is so at every turn.
pub fn unread(e: anyhow::Error, key: &str) -> anyhow::Error {
    if matches!(e.downcast_ref(), Some(TreeError::Json { .. })) {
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
