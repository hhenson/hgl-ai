//! Whether a later event of a bound subject is of other work only (#7131).
//! What is not certain refuses, as every later event did before.
use super::{Bound, Tasks};
use crate::adaptor::watched;
use crate::receiver::flow::identity;
use hgl_ai_kit::{Message, hub::is_host, testing::player::Contracts};
use serde_json::Value;
use std::collections::BTreeSet;

/// Issues and pull requests by the last part of their repository's name,
/// which is all that an event has of it.
pub(in crate::receiver) type Related = BTreeSet<(String, u64)>;

/// Every subject that the members' risk records watch: the pull request, its
/// task, what it closes and what their memory of labels names, in any
/// repository, before and after a move. `None` if a record cannot say, and
/// then no event is known to be of others.
pub(in crate::receiver) fn related(risks: &[Value]) -> Option<Related> {
    let mut all = Related::new();
    for doc in risks {
        // `seen.whole` does not count here. A label that did not fit only makes it
        // harder to clear one on a subject of the record, and each is in the list.
        if doc["read"]["closing"]["state"] != "known" {
            return None;
        }
        for part in [&doc["read"], &doc["kept"]] {
            let closing = part["closing"]["references"].as_array();
            let task = Some(&part["task"]).filter(|task| !task.is_null());
            let mut references = closing.into_iter().flatten().chain(task);
            if !references.all(|r| matches!(r["is"].as_str(), Some("issue" | "pull-request"))) {
                return None;
            }
        }
        all.extend(watched(doc).map(|(repo, n)| identity(&repo, n)));
    }
    Some(all)
}

/// Whether the unit that owns this kind sent it, by its hub identity.
fn published(m: &Message) -> bool {
    let unit = match m.env.kind.split('.').nth(1) {
        Some("roles") => "bridge",
        Some(unit @ ("forge" | "coordinator" | "builder" | "tester")) => unit,
        _ => return false,
    };
    let sender = match m.env.sender.strip_prefix(unit) {
        Some("") => unit != "bridge",
        Some(host) => {
            matches!(unit, "bridge" | "builder" | "tester")
                && host.strip_prefix('.').is_some_and(is_host)
        }
        None => false,
    };
    sender && (unit == "bridge" || m.env.from_seat().is_none())
}

/// The fields that state a commit or a piece of work in an event of this kind.
/// The text of a comment, a title or a label can say anything, so it is none.
fn stated(kind: &str) -> (&'static [&'static str], &'static [&'static str]) {
    match kind.split('.').nth(1) {
        Some("forge") => (&["head", "merge_commit", "resulting_main"], &[]),
        Some("roles") => (&["head", "tip", "main", "base", "review_base"], &[]),
        Some("coordinator") => (&["head", "carried"], &[]),
        _ => (
            &[
                "head",
                "source_head",
                "checkout_sha",
                "tree",
                "version",
                "compared",
                "base_sha",
            ],
            &[
                "id", "build", "run", "for", "from", "replaces", "retry_of", "deploy",
            ],
        ),
    }
}

/// Every name in the envelope and the body, however deep.
#[derive(Default)]
struct Names<'a> {
    repos: Vec<&'a Value>,
    numbers: Vec<&'a Value>,
    commits: Vec<&'a str>,
    works: Vec<&'a str>,
}

impl<'a> Names<'a> {
    fn take(&mut self, kind: &str, value: &'a Value) {
        let (commits, works) = stated(kind);
        match value {
            Value::Object(fields) => {
                for (key, child) in fields {
                    let key = key.as_str();
                    match (key, child) {
                        ("repo", _) => self.repos.push(child),
                        ("issue" | "number" | "pr", _) => self.numbers.push(child),
                        (_, Value::String(text)) if commits.contains(&key) => {
                            self.commits.push(text);
                        }
                        (_, Value::String(text)) if works.contains(&key) => self.works.push(text),
                        _ => self.take(kind, child),
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.take(kind, item);
                }
            }
            _ => {}
        }
    }
}

impl Tasks {
    /// Whether a build or a run that names no issue and no pull request is of
    /// another repository's release, artifact or nightly tests. No gate reads
    /// those of another repository. In this one they can be of any change.
    fn elsewhere(&self, m: &Message) -> bool {
        let text = |key: &str| m.body[key].as_str();
        matches!(m.env.kind.split('.').nth(1), Some("builder" | "tester"))
            && text("repo").is_some_and(|repo| !self.repo.eq_ignore_ascii_case(repo))
            && matches!(text("purpose"), Some("release" | "artifact" | "nightly"))
            && text("id").is_some()
            && (text("head").is_some() || text("build").is_some())
    }

    /// An event passes only if it names one repository throughout and at least
    /// one issue or pull request there, and none that a member rests on, or if
    /// it is work of another repository without either. It may also state no
    /// commit of the train and none of the work behind its gate: another task
    /// alone proves nothing about a build.
    pub(super) fn others(
        &self,
        m: &Message,
        wire: &Value,
        bounds: &[Bound],
        contracts: &mut Option<Contracts>,
    ) -> bool {
        let Some(related) = &self.related else {
            return false;
        };
        let mut names = Names::default();
        names.take(&m.env.kind, wire);
        let about = m.env.about.as_ref().and_then(|a| a.repo.as_deref());
        let home = if names.numbers.is_empty() {
            // A nightly run states its repository in the body only.
            m.body["repo"].as_str().filter(|_| self.elsewhere(m))
        } else {
            about
        };
        let Some(home) = home else {
            return false;
        };
        let same = |r: &Value| r.as_str().is_some_and(|r| r.eq_ignore_ascii_case(home));
        let clear = |n: &Value| {
            n.as_u64()
                .is_some_and(|n| self.disjoint(home, n) && !related.contains(&identity(home, n)))
        };
        let gate = |text: &str| {
            let is = |b: &Bound, prefix: &str| b.subject.strip_prefix(prefix) == Some(text);
            bounds.iter().any(|b| {
                is(b, "$KV.doc_builder.build.")
                    || is(b, "$KV.doc_builder.compile.")
                    || is(b, "$KV.doc_tester.run.")
            })
        };
        if !published(m)
            || (self.compile.is_some() && self.compile_events.is_empty())
            || self.compile_events.contains(&m.env.id)
            || !names.numbers.iter().all(|n| clear(n))
            || !names.repos.iter().all(|r| same(r))
            || names.commits.iter().any(|sha| self.commits.contains(*sha))
            || names.works.iter().any(|id| gate(id))
        {
            return false;
        }
        // Only a version that this receiver has can be read for its names.
        if contracts.is_none() {
            *contracts = Contracts::built().ok();
        }
        let id = format!("{}.v{}", m.env.kind, m.env.v);
        contracts
            .as_mut()
            .is_some_and(|c| c.check_value(&id, &m.body).is_empty())
    }
}

#[cfg(test)]
mod tests;
