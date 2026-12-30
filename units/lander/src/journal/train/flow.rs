//! Fill proof references only after all members share one ordered bound list.
use super::*;
use crate::flow::Flow;

fn places(name: &str, d: &gate::Decision, proofs: &[Proved]) -> Result<BTreeSet<u64>> {
    let mut places = BTreeSet::new();
    match name {
        "reviewed" => {
            if let Outcome::Holds { stages, .. } = &d.review.outcome {
                places.extend(stages.iter().map(|s| s.seq));
            }
        }
        "signed" => places.extend(d.signoff),
        "no-finding" => {
            places.insert(d.snapshot.context("missing blocking review snapshot")?);
        }
        "tested" => places.extend(proofs.iter().flat_map(|p| [p.build, p.verdict])),
        "pull-request" | "merges" | "no-hold" => {}
        _ => anyhow::bail!("unknown landing proof {name}"),
    }
    Ok(places)
}

fn uses(name: &str, b: &attempt::Bound, risk: &str) -> bool {
    let subject = b.subject.as_str();
    let work = matches!(b.stream.as_str(), "KV_doc_builder" | "KV_doc_tester")
        || subject.starts_with("evt.builder.")
        || subject.starts_with("evt.tester.");
    match name {
        "merges" => false,
        "tested" => work,
        "no-hold" => {
            subject == risk
                || matches!(
                    subject,
                    "evt.forge.issue"
                        | "evt.forge.pr"
                        | "$KV.doc_rules.rules"
                        | "$KV.doc_owner.thread.>"
                )
        }
        _ => !work && (b.stream == "EVT" || subject == risk || subject == "$KV.doc_rules.rules"),
    }
}

pub(super) fn fill(
    attempt: &mut attempt::Train,
    repo: &str,
    decisions: &[gate::Decision],
    reviews: &mut [Reviewed],
    proofs: &[Proved],
) -> Result<()> {
    let first = decisions.first().context("empty flow landing")?;
    let rev = first.review.revision.context("missing rules revision")?;
    let tested = Flow::gate(decisions.iter().map(|d| &d.flow));
    ensure!(
        tested != proofs.is_empty(),
        "train testing requirements changed"
    );
    let waived = !tested && decisions.iter().any(|d| d.flow.test_waived());
    let land = &mut attempt.land;
    land.repo = Some(repo.into());
    land.rules_rev = Some(rev);
    if decisions.iter().any(|d| d.flow.land(7)) {
        land.hold_labels = Some(first.holds.clone());
    }
    let token = crate::queue::token(repo)?;
    for ((entry, d), review) in land.members.iter_mut().zip(decisions).zip(reviews) {
        ensure!(
            d.review.revision == Some(rev) && d.holds == first.holds,
            "different rules or hold labels across train"
        );
        entry.issue = Some(review.ask.task());
        let risk = format!("$KV.doc_forge.risk.{token}.{}", entry.pr);
        let mut j = d.flow.mark.clone().context("member lacks flow decision")?;
        if waived && !d.flow.test_waived() {
            j["tested_waiver"] = d
                .flow
                .support
                .as_ref()
                .context("missing supporting waiver")?
                .1
                .clone();
        }
        for need in j["needs"].as_array_mut().context("missing needs")? {
            if tested && need["name"] == "tested" {
                need.as_object_mut()
                    .context("invalid need")?
                    .remove("waiver");
            }
            if need.get("waiver").is_some() {
                continue;
            }
            let name = need["name"].as_str().context("missing need name")?;
            let bounds: Vec<_> = land
                .evidence
                .hub
                .iter()
                .enumerate()
                .filter_map(|(i, b)| uses(name, b, &risk).then_some(i))
                .collect();
            let places = places(name, d, proofs)?;
            need["proof"] = json!({"places":places,"bounds":bounds});
        }
        entry.judged = Some(j);
        review.review.judged = entry.audit()?;
    }
    Ok(())
}

pub(super) fn live(decisions: &[gate::Decision], now: Time) -> Result<()> {
    ensure!(
        decisions.iter().all(|d| d.flow.live(now)),
        "waiver expired before push"
    );
    if decisions.iter().any(|d| d.flow.test_waived())
        && !Flow::gate(decisions.iter().map(|d| &d.flow))
    {
        ensure!(
            decisions
                .iter()
                .all(|d| d.flow.support.as_ref().is_some_and(|(end, _)| now < *end)),
            "train test waiver expired"
        );
    }
    Ok(())
}
