//! Whether a later event of a bound subject is of other work only (#7131).
//! What is not certain refuses, as every later event did before.
use super::{Bound, Tasks};
use crate::receiver::flow::identity;
use hgl_ai_kit::{Message, hub::is_host, testing::player::Contracts};
use serde_json::Value;
use std::collections::BTreeSet;

/// Issues and pull requests by the last part of their repository's name,
/// which is all that an event has of it.
pub(in crate::receiver) type Related = BTreeSet<(String, u64)>;

/// Every subject that the members' risk records name: the pull request, its
/// task and what it closes, in any repository, before and after a move.
/// `None` if a record cannot say, and then no event is known to be of others.
pub(in crate::receiver) fn related(risks: &[Value]) -> Option<Related> {
    let subject = |v: &Value| {
        let n = v["number"].as_u64()?;
        Some(identity(v["full_repo"].as_str()?, n))
    };
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let mut all = Related::new();
    for doc in risks {
        if doc["read"]["closing"]["state"] != "known" {
            return None;
        }
        for part in [&doc["read"], &doc["kept"]] {
            let mut references = list(&part["closing"]["references"]);
            references.extend(Some(part["task"].clone()).filter(|task| !task.is_null()));
            for r in &references {
                if !matches!(r["is"].as_str(), Some("issue" | "pull-request")) {
                    return None;
                }
                all.insert(subject(&r["named"])?);
                all.insert(subject(&r["to"])?);
            }
            for s in &list(&part["subjects"]) {
                all.insert(subject(s)?);
            }
        }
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

/// Every name in the envelope and the body, however deep.
#[derive(Default)]
struct Names<'a> {
    repos: Vec<&'a Value>,
    numbers: Vec<&'a Value>,
    texts: Vec<&'a str>,
}

impl<'a> Names<'a> {
    fn take(&mut self, value: &'a Value) {
        match value {
            Value::Object(fields) => {
                for (key, child) in fields {
                    match key.as_str() {
                        "repo" => self.repos.push(child),
                        "issue" | "number" | "pr" => self.numbers.push(child),
                        _ => self.take(child),
                    }
                }
            }
            Value::Array(items) => {
                for item in items {
                    self.take(item);
                }
            }
            Value::String(text) => self.texts.push(text),
            _ => {}
        }
    }
}

impl Tasks {
    /// An event passes only if it names one repository throughout and at least
    /// one issue or pull request there, and none that a member rests on. It may
    /// also name no commit of the train and none of the work behind its gate:
    /// another task alone proves nothing about a build.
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
        let about = m.env.about.as_ref();
        let Some(home) = about.and_then(|a| a.repo.as_deref()) else {
            return false;
        };
        let mut names = Names::default();
        names.take(wire);
        let same = |r: &Value| r.as_str().is_some_and(|r| r.eq_ignore_ascii_case(home));
        let clear = |n: &Value| {
            n.as_u64()
                .is_some_and(|n| self.disjoint(home, n) && !related.contains(&identity(home, n)))
        };
        let work = |text: &str| {
            let is = |b: &Bound, prefix: &str| b.subject.strip_prefix(prefix) == Some(text);
            bounds
                .iter()
                .any(|b| is(b, "$KV.doc_builder.build.") || is(b, "$KV.doc_tester.run."))
        };
        if !published(m)
            || names.numbers.is_empty()
            || !names.numbers.iter().all(|n| clear(n))
            || !names.repos.iter().all(|r| same(r))
            || names
                .texts
                .iter()
                .any(|text| self.commits.contains(*text) || work(text))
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
