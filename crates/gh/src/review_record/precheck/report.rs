use std::collections::{BTreeMap, BTreeSet};

use chrono::NaiveDate;
use hgl_ai_bus::Bus;
use hgl_ai_proto::precheck::{RuleCounters, Status};
use serde::Serialize;

use super::{Ledger, Shadow, decode};
use crate::precheck::Rules;
use crate::{Result, state, table::parse_time};

#[derive(Default, Serialize)]
struct Tier {
    prs: usize,
    reviewer_rounds: usize,
    reviewer_rounds_per_pr: f64,
    precheck_tokens: u64,
}

#[derive(Serialize)]
struct RuleReport {
    #[serde(flatten)]
    counts: RuleCounters,
    propose_active: bool,
    retire: Vec<&'static str>,
}

#[derive(Serialize)]
struct Report {
    rules: BTreeMap<String, RuleReport>,
    tiers: BTreeMap<String, Tier>,
    shadow_prs: usize,
    shadow: BTreeMap<String, Shadow>,
}

pub async fn report(bus: &Bus, since: Option<NaiveDate>, json: bool) -> Result<String> {
    let in_period = |at: &str| {
        parse_time(at).is_some_and(|at| since.is_none_or(|start| at.date_naive() >= start))
    };
    let mut report = Report {
        rules: BTreeMap::new(),
        tiers: BTreeMap::new(),
        shadow_prs: 0,
        shadow: BTreeMap::new(),
    };
    let mut ledgers = Vec::new();
    for key in bus.state_keys("precheck.ledger.").await? {
        if let Some(entry) = bus.state_get(&key).await? {
            ledgers.push(decode::<Ledger>(&entry.value)?);
        }
    }
    ledgers.sort_unstable_by(|a, b| (&a.at, &a.repo, a.pr).cmp(&(&b.at, &b.repo, b.pr)));
    let mut counts = BTreeMap::new();
    let mut lifetime = BTreeMap::new();
    for ledger in &ledgers {
        ledger.counts(&mut lifetime);
        if in_period(&ledger.at) {
            ledger.counts(&mut counts);
        }
    }
    // The trial cohort is the first 30 landed PRs with a shadow run. A date
    // filter narrows the view of that same cohort without selecting new PRs.
    for ledger in ledgers.iter().filter(|l| !l.shadow.is_empty()).take(30) {
        if in_period(&ledger.at) {
            report.shadow_prs += 1;
            for (seat, counts) in &ledger.shadow {
                report.shadow.entry(seat.clone()).or_default().add(counts);
            }
        }
    }
    let log = bus.state_get(state::KEY_LANDED).await?;
    let mut seen = BTreeSet::new();
    let mut monitored = Vec::new();
    let mut oldest_monitored = None;
    for line in log.iter().flat_map(|log| log.value.lines()).rev() {
        let (prefix, json) = line.split_once('\t').unwrap_or((line, ""));
        let mut fields = prefix.split_whitespace();
        let (Some(at), Some(repo), Some(pr)) = (fields.next(), fields.next(), fields.next()) else {
            continue;
        };
        let Some(pr) = pr.strip_prefix('#').and_then(|n| n.parse::<u64>().ok()) else {
            continue;
        };
        if !seen.insert((repo.to_ascii_lowercase(), pr)) {
            continue;
        }
        if ledgers.first().is_some_and(|l| at >= l.at.as_str()) && monitored.len() < 50 {
            oldest_monitored = Some(at);
            monitored.push((repo, pr));
        }
        let Ok(record) = serde_json::from_str::<super::super::ReviewRecord>(json) else {
            continue;
        };
        if in_period(at) {
            let tier = match record.tier {
                Some(tier @ 1..=3) => tier.to_string(),
                _ => "unknown".into(),
            };
            let total = report.tiers.entry(tier).or_default();
            total.prs += 1;
            total.reviewer_rounds += record.reviewer_turns;
            if let Some(precheck) = record.precheck {
                total.precheck_tokens = total.precheck_tokens.saturating_add(precheck.tokens);
            }
        }
    }
    for tier in report.tiers.values_mut() {
        tier.reviewer_rounds_per_pr = tier.reviewer_rounds as f64 / tier.prs as f64;
    }
    let rules = Rules::optional(bus)
        .await?
        .map_or_else(Vec::new, |r| r.rules);
    let ids: BTreeSet<_> = rules
        .iter()
        .map(|r| r.id.clone())
        .chain(counts.keys().cloned())
        .collect();
    for id in ids {
        let totals = lifetime.get(&id).cloned().unwrap_or_default();
        let mut rule = RuleReport {
            counts: counts.remove(&id).unwrap_or_default(),
            propose_active: false,
            retire: Vec::new(),
        };
        if let Some(config) = rules.iter().find(|r| r.id == id) {
            let catches = totals.catches.saturating_mul(2);
            rule.propose_active = matches!(config.status, Status::Trial)
                && totals.catches >= 5
                && catches >= totals.fires;
            if !matches!(config.status, Status::Retired) {
                if totals.fires >= 10 && catches < totals.fires {
                    rule.retire.push("under half catches after 10 fires");
                }
                // A new rule needs a full observation window before silence is evidence.
                let introduced = ledgers.iter().find(|l| l.known.contains(&id));
                let latest: BTreeSet<_> = monitored.iter().take(50).copied().collect();
                if latest.len() == 50
                    && introduced.is_some_and(|intro| {
                        oldest_monitored.is_some_and(|at| at >= intro.at.as_str())
                    })
                    && !ledgers.iter().any(|l| {
                        latest.contains(&(l.repo.as_str(), l.pr)) && l.rules.contains_key(&id)
                    })
                {
                    rule.retire.push("no fire in 50 landed PRs");
                }
                if config.enforced_by.is_some() {
                    rule.retire.push("covered by a lint, test or gate");
                }
            }
        }
        report.rules.insert(id, rule);
    }
    if json {
        return serde_json::to_string_pretty(&report)
            .map_err(|_| crate::invalid("could not encode pre-check report"));
    }
    Ok(render(&report))
}

fn render(report: &Report) -> String {
    use std::fmt::Write;
    let mut out = String::from(
        "Rule\tFires\tCatches\tFalse positives\tMisses\tUpkeep (all recorded landings)\n",
    );
    for (id, rule) in &report.rules {
        let mut upkeep = rule.retire.clone();
        if rule.propose_active {
            upkeep.push("propose active");
        }
        let c = &rule.counts;
        writeln!(
            out,
            "{id}\t{}\t{}\t{}\t{}\t{}",
            c.fires,
            c.catches,
            c.false_positives,
            c.misses,
            upkeep.join(", ")
        )
        .unwrap();
    }
    out.push_str("\nTier\tLanded PRs\tReviewer rounds / PR\tPre-check tokens\n");
    for (tier, count) in &report.tiers {
        writeln!(
            out,
            "{tier}\t{}\t{:.2}\t{}",
            count.prs, count.reviewer_rounds_per_pr, count.precheck_tokens
        )
        .unwrap();
    }
    writeln!(
        out,
        "\nShadow trial ({} of 30 landed PRs shown)",
        report.shadow_prs
    )
    .unwrap();
    out.push_str("Model\tCompleted / runs\tTokens\tRule predictions\tBot catches / findings\tReviewer catches / rule findings\tUnconfirmed predictions\tFalse positives\n");
    for (seat, m) in &report.shadow {
        writeln!(
            out,
            "{seat}\t{}/{}\t{}\t{}\t{}/{}\t{}/{}\t{}\t{}",
            m.completed,
            m.runs,
            m.tokens,
            m.predictions,
            m.bot_catches,
            m.bot_findings,
            m.reviewer_catches,
            m.reviewer_findings,
            m.unconfirmed,
            m.false_positives
        )
        .unwrap();
    }
    out
}
