use std::collections::BTreeSet;

use hgl_ai_bus::Bus;
use hgl_ai_proto::{Family, ReceiptKind};

use super::{Pr, read_receipts};
use crate::exec::{Gh, MergeRequest};
use crate::{Result, Settings, merge, state};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Signoff {
    Missing,
    Owner,
    Architect(BTreeSet<Family>),
}

impl Signoff {
    pub(super) fn add_families(&self, authors: &mut Vec<Family>) {
        if let Self::Architect(signers) = self {
            authors.extend(signers);
            authors.sort();
            authors.dedup();
        }
    }
}

pub(super) async fn check<G: Gh>(
    gh: &G,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    pr: &Pr,
    task: Option<u64>,
) -> Result<Signoff> {
    if let Some(bus) = bus {
        let (hosts, trees) = tokio::try_join!(bus.hosts(), bus.trees())?;
        let families: BTreeSet<_> = read_receipts(bus, s, |r| {
            r.kind == ReceiptKind::Signoff
                && r.repo == repo
                && r.pr == pr.number
                && r.head == pr.head
                && state::architect_family_matches(&hosts, r)
                && !state::is_tree_author(&trees, &r.reviewer, repo, r.pr, &pr.branch, task)
        })
        .await?
        .into_iter()
        .map(|r| r.receipt.family)
        .collect();
        if !families.is_empty() {
            return Ok(Signoff::Architect(families));
        }
    }
    // Design sign-off is exact-head only. An older sign-off never triggers a Git fetch.
    let target = MergeRequest::new(&s.full(repo), pr.number, &pr.head)?;
    Ok(if merge::owner_signoff(gh, &target).await? {
        Signoff::Owner
    } else {
        Signoff::Missing
    })
}
