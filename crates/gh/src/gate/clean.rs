//! Independent review evidence at exact heads, before the remaining landing checks.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use hgl_ai_bus::Bus;
use hgl_ai_proto::{Family, repo_key};

use super::{Pr, carry, signoff};
use crate::land::check::{self, Evidence, Seats};
use crate::{GateRules, Result, Settings};

/// Read the notes once for all candidate heads in the repository.
pub(crate) struct Reviews<'a> {
    bus: &'a Bus,
    repo: &'a str,
    rules: GateRules,
    evidence: BTreeMap<(String, u64), Evidence>,
}

impl<'a> Reviews<'a> {
    pub(crate) async fn read(bus: &'a Bus, s: &Settings, repo: &'a str) -> Result<Self> {
        let seats = Seats::from_hosts(&bus.hosts().await?);
        Ok(Self {
            bus,
            repo,
            rules: s.gate_rules(repo),
            evidence: check::read_evidence(bus, s, &seats).await?,
        })
    }

    fn evidence(&self, number: u64) -> Option<&Evidence> {
        self.evidence.get(&(repo_key(self.repo), number))
    }

    pub(crate) fn has_candidate(&self, number: u64, head: &str) -> bool {
        self.evidence(number)
            .is_some_and(|ev| ev.reviews.iter().any(|r| r.clean && r.head == head))
    }

    pub(crate) async fn clean(&self, git: &Path, main: &str, pr: &Pr) -> Result<bool> {
        let Some(ev) = self.evidence(pr.number) else {
            return Ok(false);
        };
        let authors =
            crate::authors::authors_or_branch_tasks(self.bus, self.repo, pr.number, &pr.branch)
                .await?;
        if authors.families.is_empty() {
            return Err(crate::invalid(format!(
                "no author family recorded for #{}",
                pr.number
            )));
        }
        let mut excluded: BTreeSet<_> = authors.families.into_iter().collect();
        let mut gpt_signed = false;
        if self.rules.owner_bar {
            let changes = signoff::changes_in(git, main, &pr.head).await?;
            if signoff::needed(true, &self.rules.signoff_paths, Ok(&changes)).required() {
                let merge = if ev.signoffs.iter().any(|s| s.typed && s.head != pr.head) {
                    carry::main_merge(
                        git,
                        self.repo,
                        &pr.head,
                        main,
                        &self.rules.global_paths,
                        true,
                    )
                    .await
                    .map_err(crate::invalid)?
                } else {
                    None
                };
                for signer in check::applicable_signers(ev, &pr.head, merge.as_ref()) {
                    gpt_signed |= signer.family == Family::Gpt;
                    excluded.insert(signer.family);
                }
            }
        }
        let bases = check::bases_on_main(git, main, ev).await;
        let waiver = super::waiver::Policy::new(
            self.rules.gpt_review_waiver,
            &authors.gpt_seats,
            gpt_signed,
        );
        Ok(check::clean_at(ev, &pr.head, &excluded, &bases, waiver).is_some())
    }
}
