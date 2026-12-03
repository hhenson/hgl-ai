use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_bus::Bus;
use hgl_ai_proto::{Family, ReceiptKind, Verdict};

use super::{Facts, SeenReceipt, carry, moved_in, read_receipts, unresolved_threads};
use crate::forge::{Forge, LandingTarget};
use crate::{GateRules, Result, Settings, merge, state};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Signoff {
    Missing,
    Unverified(String),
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

pub(super) async fn check<F: Forge>(
    forge: &F,
    s: &Settings,
    bus: Option<&Bus>,
    repo: &str,
    f: &Facts,
    rules: &GateRules,
) -> Result<Signoff> {
    let pr = &f.pr;
    let signoffs = if let Some(bus) = bus {
        let hosts = bus.hosts().await?;
        read_receipts(bus, s, |r| {
            r.kind == ReceiptKind::Signoff
                && r.repo == repo
                && r.pr == pr.number
                && state::architect_family_matches(&hosts, r)
        })
        .await?
    } else {
        Vec::new()
    };
    let families = signers_at(&signoffs, &pr.head);
    if !families.is_empty() {
        return Ok(Signoff::Architect(families));
    }

    let target = LandingTarget::new(s, repo, pr.number, &pr.head)?;
    if merge::owner_signoff(forge, &target).await? {
        return Ok(Signoff::Owner);
    }
    if signoffs.is_empty() {
        return Ok(Signoff::Missing);
    }
    let parent_count = match &f.parents {
        Some(parents) => parents.len(),
        None => forge.commit_parents(repo, &pr.head).await?.len(),
    };
    if parent_count != 2 {
        return Ok(Signoff::Missing);
    }

    let main = f.main.as_deref().expect("the gate read main");
    let verdicts: BTreeMap<_, _> = signoffs
        .iter()
        .map(|r| (r.receipt.head.as_str(), Verdict::Clean))
        .collect();
    let chain = carry::from_remote(
        &s.clone_url_for(repo),
        &pr.head,
        &[main],
        &verdicts,
        forge.git_read_token(),
        carry::Policy::Signoff,
    )
    .await;
    let chain = match chain {
        Ok(Some(chain)) => chain,
        Ok(None) => return Ok(Signoff::Missing),
        Err(e) => return Ok(Signoff::Unverified(e)),
    };
    let Some(signed) = chain.last() else {
        return Ok(Signoff::Missing);
    };
    let read_threads;
    let threads = match &f.threads {
        Some(threads) => threads,
        None => {
            read_threads =
                unresolved_threads(&forge.review_threads(repo, pr.number).await?, &s.review_bot);
            &read_threads
        }
    };
    if chain.iter().any(|commit| threads.bot_at(commit) != 0) {
        return Ok(Signoff::Missing);
    }
    if repo != super::RECEIPT_CARRY_REPO {
        let to_list = |res: Result<Vec<String>>| match res {
            Ok(files) => Ok(super::FileList { files, whole: true }),
            Err(crate::Error::IncompleteComparison(_)) => Ok(super::FileList {
                files: Vec::new(),
                whole: false,
            }),
            Err(e) => Err(e),
        };
        let mine = to_list(forge.compare_files(repo, main, signed).await)?;
        let theirs = to_list(forge.compare_files(repo, signed, main).await)?;
        if moved_in(&mine, &theirs, &rules.global_paths).is_some() {
            return Ok(Signoff::Missing);
        }
    }
    Ok(Signoff::Architect(signers_at(&signoffs, signed)))
}

fn signers_at(signoffs: &[SeenReceipt], head: &str) -> BTreeSet<Family> {
    signoffs
        .iter()
        .filter(|r| r.receipt.head == head)
        .map(|r| r.receipt.family)
        .collect()
}
