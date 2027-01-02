//! What a waiting build states of its turn, and the priority of its task.
use super::*;

impl Held {
    /// The rule that gives the build `n` its turn, and when its age puts it first.
    pub(super) fn rule(&self, n: u64, now: Time) -> (String, Option<Time>) {
        let order = self.order(Some(now));
        let running = self.running_asks();
        let mut own = None;
        let mut waiting = Vec::new();
        for (number, what) in order {
            if !matches!(what, For::Slot | For::Tree(_)) {
                continue;
            }
            let Some(entry) = self.line.get(&number) else {
                continue;
            };
            let asked = self.asked(entry, number.to_string());
            if number == n {
                own = Some(asked.clone());
            }
            waiting.push(asked);
        }
        let Some(own) = own else {
            return (String::new(), None);
        };
        let (rank, Ask::Build(_, build, _)) = &self.line[&n] else {
            return (String::new(), None);
        };
        if rank::is_main(rank) {
            return ("after foreground builds".into(), None);
        }
        if self.ranks.gates_only() {
            let gate = self.is_gate(rank, build);
            if !gate {
                return ("arrival after gates".into(), None);
            }
            let running = self.running_gates();
            let count = running.get(build.repo.as_str()).copied().unwrap_or(0);
            return (
                format!("gates first, fewer running gates first ({count} in repo), then arrival"),
                None,
            );
        }
        let said = fleet::rank::said(&own, &waiting, &running, &self.ranks, now);
        let mut rule = said.rule;
        let mut details = Vec::new();
        if !said.ahead.is_empty() {
            let ahead = said
                .ahead
                .iter()
                .map(|(class, count)| format!("{class} {count}"))
                .collect::<Vec<_>>()
                .join(", ");
            details.push(format!("ahead: {ahead}"));
        }
        if let Some(at) = said.first_at {
            details.push(format!("first by age at {}", utc_stamp(at)));
        }
        if !details.is_empty() {
            rule.push_str(") (");
            rule.push_str(&details.join("; "));
        }
        (rule, said.first_at)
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
