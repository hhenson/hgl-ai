use std::collections::{BTreeMap, BTreeSet};

use hgl_ai_bus::Bus;
use hgl_ai_proto::{Family, ReceiptKind, Verdict};

use super::{Facts, SeenReceipt, carry, compare_files, moved_in, parents, read_receipts};
use crate::exec::{self, Gh, MergeRequest};
use crate::{Error, GateRules, Result, Settings, merge, state};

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
    f: &Facts,
    rules: &GateRules,
    task: Option<u64>,
) -> Result<Signoff> {
    if let Some(bus) = bus {
        let (hosts, trees) = tokio::try_join!(bus.hosts(), bus.trees())?;
        let signoffs = read_receipts(bus, s, |r| {
            r.kind == ReceiptKind::Signoff
                && r.repo == repo
                && r.pr == f.pr.number
                && state::architect_family_matches(&hosts, r)
                && !state::is_tree_author(&trees, &r.reviewer, repo, r.pr, &f.pr.branch, task)
        })
        .await?;
        let families = signers_at(&signoffs, &f.pr.head);
        if !families.is_empty() {
            return Ok(Signoff::Architect(families));
        }

        let full = s.full(repo);
        if !signoffs.is_empty() && parents(gh, &full, &f.pr.head).await?.len() == 2 {
            let main = f.main.as_deref().expect("the gate read main");
            let verdicts: BTreeMap<_, _> = signoffs
                .iter()
                .map(|r| (r.receipt.head.as_str(), Verdict::Clean))
                .collect();
            let chain = carry::from_remote(&s.clone_url_for(repo), &f.pr.head, main, &verdicts)
                .await
                .map_err(Error::Invalid)?;
            if let Some(chain) = chain
                && let Some(signed) = chain.last()
                && !f
                    .threads
                    .as_ref()
                    .is_some_and(|threads| chain.iter().any(|commit| threads.bot_at(commit) != 0))
            {
                // Outside hgl-ai, ROLE-11 also checks the PR's paths and global paths.
                if repo != super::RECEIPT_CARRY_REPO {
                    let mine = compare_files(
                        &exec::get(gh, &format!("repos/{full}/compare/{main}...{signed}")).await?,
                    )?;
                    let theirs = compare_files(
                        &exec::get(gh, &format!("repos/{full}/compare/{signed}...{main}")).await?,
                    )?;
                    if moved_in(&mine, &theirs, &rules.global_paths).is_some() {
                        return owner(gh, s, repo, f).await;
                    }
                }
                return Ok(Signoff::Architect(signers_at(&signoffs, signed)));
            }
        }
    }
    owner(gh, s, repo, f).await
}

fn signers_at(signoffs: &[SeenReceipt], head: &str) -> BTreeSet<Family> {
    signoffs
        .iter()
        .filter(|r| r.receipt.head == head)
        .map(|r| r.receipt.family)
        .collect()
}

async fn owner<G: Gh>(gh: &G, s: &Settings, repo: &str, f: &Facts) -> Result<Signoff> {
    let target = MergeRequest::new(&s.full(repo), f.pr.number, &f.pr.head)?;
    Ok(if merge::owner_signoff(gh, &target).await? {
        Signoff::Owner
    } else {
        Signoff::Missing
    })
}
