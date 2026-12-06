use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;
use std::sync::LazyLock;

use chrono::Utc;
use hgl_ai_bus::{Bus, BusError};
use hgl_ai_owner::{self as owner, ReviewCheckpoint, Status};
use hgl_ai_proto::build::check_repo;
use hgl_ai_proto::{Seat, check_head};
use regex::Regex;
use serde_json::Value;

use super::{ReviewRecord, list};
use crate::exec::Gh;
use crate::land::queue as land_queue;
use crate::table::{hold_active, parse_time};
use crate::{Error, Result, Settings, bot, invalid, state};

const WINDOW: usize = 25;
const ESCAPED: &str = "escaped";
type Pull = (String, u64);

struct Landing {
    pull: Pull,
    merge: String,
    record: ReviewRecord,
}

impl Landing {
    fn parse(line: &str) -> Option<Self> {
        let (prefix, data) = line.split_once('\t')?;
        let mut fields = prefix.split_whitespace();
        parse_time(fields.next()?)?;
        let repo = fields.next()?;
        check_repo(repo).ok()?;
        let pr = fields.next()?.strip_prefix('#')?.parse().ok()?;
        let merge = fields.next()?;
        check_head(merge).ok()?;
        let record: ReviewRecord = serde_json::from_str(data).ok()?;
        (fields.next().is_none() && pr > 0).then(|| Self {
            pull: (repo.to_ascii_lowercase(), pr),
            merge: merge.to_string(),
            record,
        })
    }

    fn checkpoint(&self) -> String {
        format!("{}#{}@{}", self.pull.0, self.pull.1, self.merge)
    }
}

fn pending<'a>(landings: &'a [Landing], through: Option<&str>) -> &'a [Landing] {
    let start = through
        .and_then(|through| {
            landings
                .iter()
                .position(|landing| landing.checkpoint() == through)
        })
        .map_or(0, |index| index + 1);
    let count = (landings.len() - start) / WINDOW * WINDOW;
    &landings[start..start + count]
}

// Explicit GitHub PR links, qualified references, and local #references. GitHub shares
// issue and PR numbers within each repository. Resolve these only against recorded PRs.
static PR_REF: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"(?i)(?:https://github\.com/(?P<link_owner>[a-z0-9-]+)/(?P<link_repo>[a-z0-9_.-]+)/pull/",
        r"|(?:\b(?:(?P<owner>[a-z0-9-]+)/)?(?P<repo>[a-z0-9_.-]+)#)",
        r"|(?:^|[\s(\[{])#)(?P<pr>[1-9][0-9]{0,19})\b"
    ))
    .unwrap()
});

fn escaped_pulls(owner: &str, source: &str, item: &Value) -> BTreeSet<Pull> {
    let mut pulls = BTreeSet::new();
    for field in ["title", "body"] {
        let Some(text) = item.get(field).and_then(Value::as_str) else {
            continue;
        };
        for names in PR_REF.captures_iter(text) {
            if names
                .name("link_owner")
                .or_else(|| names.name("owner"))
                .is_some_and(|found| !owner.eq_ignore_ascii_case(found.as_str()))
            {
                continue;
            }
            let repo = names
                .name("link_repo")
                .or_else(|| names.name("repo"))
                .map_or(source, |found| found.as_str());
            if let Ok(pr) = names["pr"].parse()
                && !(source.eq_ignore_ascii_case(repo)
                    && item.get("number").and_then(Value::as_u64) == Some(pr))
            {
                pulls.insert((repo.to_ascii_lowercase(), pr));
            }
        }
    }
    pulls
}

async fn escapes<G: Gh>(
    gh: &G,
    s: &Settings,
    landings: &[Landing],
) -> Result<BTreeMap<Pull, usize>> {
    let targets: BTreeSet<_> = landings.iter().map(|landing| &landing.pull).collect();
    let mut counts = BTreeMap::new();
    // Include open and closed issues and fix PRs (including reverts) whose naming
    // text comes from a configured note author or the owner.
    for repo in &s.repos {
        let full = s.full(repo);
        let path = format!("repos/{full}/issues?state=all&labels={ESCAPED}&per_page=100");
        for defect in list(gh, &path, "escaped defects").await? {
            let login = defect.pointer("/user/login").and_then(Value::as_str);
            if !login.is_some_and(|login| bot::is_note_author(login, &s.note_authors)) {
                continue;
            }
            for pr in escaped_pulls(&s.owner, repo, &defect) {
                if targets.contains(&pr) {
                    *counts.entry(pr).or_insert(0) += 1;
                }
            }
        }
    }
    Ok(counts)
}

fn render(window: &[Landing], escapes: &BTreeMap<Pull, usize>, all: &[Landing]) -> String {
    let mut report = String::from("### Review record · 25 landed PRs\n\n");
    report.push_str("| Tier | PRs | Median rounds | Reviewer turns / PR | Bot rounds / PR | Escaped defects | Retained escapes | Batch drop rate |\n| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for tier in [Some(1), Some(2), Some(3), None] {
        let in_tier = |landing: &&Landing| match tier {
            Some(tier) => landing.record.tier == Some(tier),
            None => !matches!(landing.record.tier, Some(1..=3)),
        };
        let group: Vec<_> = window.iter().filter(in_tier).collect();
        let tier = tier.map_or_else(|| "Unknown".to_owned(), |n| n.to_string());
        let count = group.len();
        let escaped = |landing: &Landing| escapes.get(&landing.pull).copied().unwrap_or(0);
        let retained: usize = all.iter().filter(in_tier).map(escaped).sum();
        if count == 0 {
            writeln!(report, "| {tier} | 0 | — | — | — | 0 | {retained} | — |").unwrap();
            continue;
        }
        let mut rounds: Vec<_> = group.iter().map(|landing| landing.record.rounds).collect();
        rounds.sort_unstable();
        let median = (rounds[(count - 1) / 2] as f64 + rounds[count / 2] as f64) / 2.;
        let turns = group
            .iter()
            .map(|landing| landing.record.reviewer_turns as f64)
            .sum::<f64>()
            / count as f64;
        let bot = group
            .iter()
            .map(|landing| landing.record.bot_rounds as f64)
            .sum::<f64>()
            / count as f64;
        let defects: usize = group.iter().copied().map(escaped).sum();
        let dropped = group
            .iter()
            .filter(|landing| landing.record.dropped)
            .count();
        let batched = group
            .iter()
            .filter(|landing| landing.record.batch.is_some() || landing.record.dropped)
            .count();
        let drop = if batched == 0 {
            "—".into()
        } else {
            format!("{dropped}/{batched}")
        };
        writeln!(report, "| {tier} | {count} | {median} | {turns:.2} | {bot:.2} | {defects} | {retained} | {drop} |").unwrap();
    }
    report
}

fn status_error(err: owner::Error) -> Error {
    match err {
        owner::Error::Bus(err) => err.into(),
        owner::Error::Invalid(message) => invalid(message),
    }
}

/// Append any complete review windows to the controller's normal report. Report and
/// checkpoint are the same durable owner event, compared against the status subject.
pub async fn post_status<G: Gh>(
    bus: &Bus,
    s: &Settings,
    sender: &Seat,
    body: &str,
    github: impl Fn() -> Option<G>,
) -> Result<u64> {
    if sender != &s.controller || body.trim().is_empty() {
        return owner::status_post(bus, sender, body)
            .await
            .map_err(status_error);
    }
    let now = Utc::now();
    let asks = land_queue::history(bus, s).await?;
    let held = bus
        .state_get(state::KEY_HOLD)
        .await?
        .is_some_and(|hold| hold_active(&hold.value, now));
    let asks = if asks.is_empty() || held {
        asks
    } else {
        let gh =
            github().ok_or_else(|| invalid("could not configure the forge for open Land asks"))?;
        land_queue::reconcile(bus, asks, |repo| {
            crate::forge::for_repo(&gh, s, repo).map_err(Box::new)
        })
        .await?
    };
    let mut body = body.trim_end().to_string();
    if let Some(warning) = land_queue::status_warning(&land_queue::at(asks, now)) {
        body.push_str(&warning);
    }
    let subject = owner::event::status_subject();
    for _ in 0..8 {
        let last = bus.owner_event_last(&subject).await?;
        let previous = last.as_ref().map_or(0, |event| event.seq);
        let mut through = last
            .as_ref()
            .and_then(|event| Status::checkpoint(&event.payload))
            .filter(|checkpoint| checkpoint.controller == *sender);
        let mut report = body.clone();
        let log = bus.state_get(state::KEY_LANDED).await?;
        let mut seen = BTreeSet::new();
        let landings: Vec<_> = log
            .iter()
            .flat_map(|log| log.value.lines())
            .filter_map(Landing::parse)
            .filter(|landing| seen.insert(landing.pull.clone()))
            .collect();
        if landings.len() >= WINDOW {
            let ready = pending(
                &landings,
                through
                    .as_ref()
                    .map(|checkpoint| checkpoint.through.as_str()),
            );
            if !ready.is_empty()
                && !bus
                    .state_get(state::KEY_HOLD)
                    .await?
                    .is_some_and(|hold| hold_active(&hold.value, Utc::now()))
            {
                let gh = github()
                    .ok_or_else(|| invalid("could not configure GitHub for the review record"))?;
                let found = escapes(&gh, s, &landings).await?;
                for window in ready.as_chunks::<WINDOW>().0 {
                    report.push_str("\n\n");
                    report.push_str(&render(window, &found, &landings));
                }
                through = ready.last().map(|landing| ReviewCheckpoint {
                    controller: sender.clone(),
                    through: landing.checkpoint(),
                });
            }
        }
        match owner::status_post_after(bus, sender, &report, through, previous).await {
            Err(owner::Error::Bus(BusError::Conflict { .. })) => continue,
            result => return result.map_err(status_error),
        }
    }
    Err(invalid("the owner status subject kept changing"))
}
