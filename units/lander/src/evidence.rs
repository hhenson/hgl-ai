//! One fact per original authenticated EVT place (#2630). No routed copies.
mod carry;
pub use carry::main_carries;
mod writers;
pub use writers::Writers;

use crate::review_facts::{Carry, Change, Fact, MainFact, Proof, ProofFact, Receipt};
use hgl_ai_kit::{
    Message,
    hub::{self, Seat},
};
use serde_json::json;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy)]
pub struct Target<'a> {
    pub repo: &'a str,
    pub issue: u64,
    pub pr: u64,
    pub head: &'a str,
    pub main: &'a str,
}

fn bridge(m: &Message, kind: &str) -> bool {
    m.place.stream == hub::EVENTS
        && m.place.seq > 0
        && m.env.kind == kind
        && m.env.v == 2
        && m.env
            .sender
            .strip_prefix("bridge.")
            .is_some_and(hub::is_host)
        && m.env.check().is_ok()
}

fn family(s: &str) -> bool {
    (1..=23).contains(&s.len())
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
}

fn label(issue: Option<&Message>, prefix: &str) -> Fact<String> {
    let mut names = issue
        .and_then(|m| m.body["names"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|n| n.as_str()?.strip_prefix(prefix));
    match (names.next(), names.next()) {
        (Some(v), None) if !v.is_empty() => Fact::Known(v.into()),
        _ => Fact::Unknown(format!(
            "missing or conflicting {prefix} label on bound task"
        )),
    }
}

pub struct Checked<'a> {
    pub(crate) target: Target<'a>,
    pub change: Change,
    pub receipts: Vec<Receipt>,
}

fn identity(m: &Message, t: Target<'_>, signoff: bool) -> Result<Seat, &'static str> {
    let b = &m.body;
    let s = m.env.from_seat().ok_or("no stamped seat")?;
    let matches = match &s {
        Seat::Worker { role, repo, issue } => {
            !signoff
                && repo == t.repo
                && *issue == t.issue
                && (role == "review" || role.starts_with("review-"))
        }
        Seat::Control { .. } => signoff,
        Seat::Topic { .. } => false,
    };
    let role = if signoff { "architect" } else { "reviewer" };
    if !matches
        || m.env.role.as_deref() != Some(role)
        || serde_json::from_value::<Seat>(b["reviewer"].clone())
            .ok()
            .as_ref()
            != Some(&s)
    {
        return Err("reviewer disagrees with bridge");
    }
    if !b["family"].as_str().is_some_and(family)
        || !b["model"].as_str().is_some_and(|s| !s.trim().is_empty())
        || m.env
            .model
            .as_ref()
            .is_some_and(|model| b["model"] != *model)
        || b.get("receipt_identity")
            .is_some_and(|i| *i != json!([role, b["family"], b["model"]]))
        || !b["main"].as_str().is_some_and(hub::is_head)
        || !b["evidence"].as_str().is_some_and(|s| !s.trim().is_empty())
        || !matches!(b["verdict"].as_str(), Some("clean" | "findings"))
        || (signoff && (b["kind"] != "signoff" || b["verdict"] != "clean"))
        || (!signoff && b.get("kind").is_some_and(|k| k != "review"))
    {
        return Err("invalid bridge receipt");
    }
    if let Some(c) = b.get("receipt_checkout")
        && (c["main"] != b["main"]
            || !c["request"].as_u64().is_some_and(|n| n > 0)
            || !c["base"]
                .as_str()
                .is_some_and(|base| !base.is_empty() && (!hub::is_head(base) || base == b["main"])))
    {
        return Err("checkout disagrees with receipt");
    }
    Ok(s)
}

impl<'a> Checked<'a> {
    /// A missing writer link prevents judgement even if a policy does not
    /// name authors. Each proof belongs to its own original, never its seat's latest.
    pub fn check(
        t: Target<'a>,
        events: &[Message],
        on_main: impl Fn(&str) -> bool,
        main_fact: impl Fn(&str) -> MainFact,
        revoked: impl Fn(&str, u64) -> bool,
    ) -> Result<Self, String> {
        let writers = Writers::chain(&t, events, &on_main)?;
        let issue = events
            .iter()
            .filter(|m| {
                m.env.sender == "forge"
                    && m.env.kind == "evt.forge.issue"
                    && m.env.v == 1
                    && m.place.stream == hub::EVENTS
                    && m.body["number"] == t.issue
                    && m.env.about.as_ref().and_then(|a| a.repo.as_deref()) == Some(t.repo)
            })
            .max_by_key(|m| m.place.seq);
        let mut signers = BTreeSet::new();
        let mut by_seq = BTreeMap::new();
        for m in events {
            let signoff = bridge(m, "evt.roles.signoff");
            if !(signoff || bridge(m, "evt.roles.receipt")) || revoked(&m.env.sender, m.place.seq) {
                continue;
            }
            let b = &m.body;
            let Some(a) = m.env.about.as_ref() else {
                continue;
            };
            if a.repo.as_deref() != Some(t.repo)
                || a.issue.unwrap_or(t.pr) != t.issue
                || a.pr != Some(t.pr)
                || a.head.as_deref() != Some(t.head)
                || b["repo"] != t.repo
                || b["pr"] != t.pr
                || b["head"] != t.head
            {
                continue;
            }
            if let Some(previous) = by_seq.insert(m.place.seq, m)
                && previous != m
            {
                return Err("conflicting EVT place".into());
            }
        }
        let mut receipts = Vec::new();
        for (seq, m) in by_seq {
            let signoff = m.env.kind == "evt.roles.signoff";
            let b = &m.body;
            let text = |k: &str| b[k].as_str().unwrap_or_default().to_owned();
            let result = identity(m, t, signoff).and_then(|s| s.key().map_err(|_| "bad seat"));
            let delta = b.get("review_base");
            let proven =
                delta.is_none_or(|v| v.as_str().is_some_and(|s| hub::is_head(s) && on_main(s)));
            if signoff {
                if let Ok(key) = result
                    && proven
                    && !writers.seats.contains(&key)
                {
                    signers.insert(text("family"));
                }
                continue;
            }
            let proof = match &result {
                Err(e) => ProofFact::Refused((*e).into()),
                Ok(_) if !proven => ProofFact::Refused("review base is not on main".into()),
                Ok(_) => ProofFact::Proven {
                    kind: Proof::Bridge,
                    note: None,
                },
            };
            let reviewed = text("main");
            receipts.push(Receipt {
                seq,
                seat: result.unwrap_or_default(),
                family: text("family"),
                model: text("model"),
                effort: b["receipt_effort"].as_str().map_or_else(
                    || Fact::Unknown("not recorded".into()),
                    |s| Fact::Known(s.into()),
                ),
                runtime: Fact::Unknown("not recorded by receipt".into()),
                verdict: text("verdict"),
                proof,
                main: if reviewed == t.main {
                    MainFact::Current
                } else {
                    main_fact(&reviewed)
                },
                carry: if delta.is_some() {
                    Carry::Delta
                } else {
                    Carry::Exact
                },
            });
        }
        let change = Change {
            repo: Fact::Known(t.repo.into()),
            authors: Fact::Known(writers.families.into_iter().collect()),
            contributors: Fact::Known(writers.seats.into_iter().collect()),
            signers: Fact::Known(signers.into_iter().collect()),
            class: label(issue, "complexity:"),
            risk: label(issue, "risk:"),
            last_finding: Fact::Known(
                receipts
                    .iter()
                    .filter(|r| r.verdict == "findings")
                    .map(|r| r.seq)
                    .max(),
            ),
        };
        Ok(Self {
            target: t,
            change,
            receipts,
        })
    }
}

#[cfg(test)]
mod tests;
