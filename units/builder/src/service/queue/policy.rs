//! What a waiting build states of its turn, and the priority of its task.
use super::*;

impl Held {
    /// The rule that gives the build `n` its turn, and when its age puts it first.
    pub(super) fn rule(&self, n: u64, now: Time) -> (String, Option<Time>) {
        let (rank, Ask::Build(_, build, _)) = &self.line[&n] else {
            return (String::new(), None);
        };
        if rank::is_main(rank) {
            return ("after foreground builds".into(), None);
        }
        let gate = self.is_gate(rank, build);
        let deadline = self.ranks.deadline(rank);
        if deadline.is_some_and(|at| now >= at) {
            return (
                format!(
                    "waited {} min or more, oldest first",
                    self.ranks.wait_minutes()
                ),
                None,
            );
        }
        let mut rule = if self.ranks.gates_only() {
            if !gate {
                return ("arrival after gates".into(), None);
            }
            "gates first".to_owned()
        } else {
            let class = if gate { "gate" } else { &rank.class };
            let label = if rank.priority { ", priority" } else { "" };
            format!("{class}{label}")
        };
        if gate {
            let running = self.running_gates();
            let running = running.get(build.repo.as_str()).copied().unwrap_or(0);
            let last = match self.ranks.gates_only() {
                true => "arrival",
                false => "the time asked",
            };
            rule.push_str(&format!(
                ", fewer running gates first ({running} in repo), then {last}"
            ));
        }
        (rule, deadline)
    }
}

/// A slow or unavailable task document must never delay a grant.
pub(super) async fn priority(h: &dyn Hub, repo: &str, issue: Option<u64>) -> bool {
    let (Ok(token), Some(issue)) = (hgl_ai_kit::hub::key_token(repo), issue) else {
        return false;
    };
    let name = format!("doc.state.task.{token}.{issue}");
    matches!(h.doc_get(&name).await, Ok(Some(doc))
        if doc.value["repo"] == repo && doc.value["issue"] == issue && doc.value["priority"] == true)
}
