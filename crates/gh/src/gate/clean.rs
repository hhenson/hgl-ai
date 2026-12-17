//! Required review evidence at exact heads, before the remaining landing checks.
use std::collections::BTreeMap;
use std::path::Path;

use hgl_ai_bus::Bus;
use hgl_ai_proto::repo_key;

use super::{Pr, carry, signoff};
use crate::land::check::{self, Evidence, Seats};
use crate::{GateRules, Result, Settings};

/// Read the notes once for all candidate heads in the repository.
pub(crate) struct Reviews<'a> {
    bus: &'a Bus,
    settings: &'a Settings,
    repo: &'a str,
    rules: GateRules,
    evidence: BTreeMap<(String, u64), Evidence>,
}

impl<'a> Reviews<'a> {
    pub(crate) async fn read(bus: &'a Bus, s: &'a Settings, repo: &'a str) -> Result<Self> {
        let seats = Seats::from_hosts(&bus.hosts().await?);
        Ok(Self {
            bus,
            settings: s,
            repo,
            rules: s.gate_rules(repo),
            evidence: check::read_evidence(bus, s, &seats).await?,
        })
    }

    fn evidence(&self, number: u64) -> Option<&Evidence> {
        self.evidence.get(&(repo_key(self.repo), number))
    }

    pub(crate) fn has_candidate(&self, number: u64, head: &str) -> bool {
        self.evidence(number).is_some_and(|ev| {
            ev.reviews
                .iter()
                .chain(&ev.confirmations)
                .any(|r| r.clean && r.head == head)
        })
    }

    pub(crate) async fn clean(
        &self,
        forge: &impl crate::forge::Forge,
        git: &Path,
        main: &str,
        pr: &Pr,
    ) -> Result<bool> {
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
        let simple = super::policy::gpt(&authors.families)
            && super::policy::non_complex(forge, self.settings, self.repo, &authors.tasks).await?;
        let rule = super::policy::Rule::for_authors(&authors.families, simple);
        let mut confirmed;
        let ev = if super::policy::gpt(&authors.families) && !ev.confirmations.is_empty() {
            confirmed = ev.clone();
            confirmed.reviews.append(&mut confirmed.confirmations);
            &confirmed
        } else {
            ev
        };
        let verified = if super::policy::gpt(&authors.families) {
            super::policy::VerifiedReviews::read(
                self.bus,
                self.settings,
                self.repo,
                pr.number,
                (&pr.head, main),
                ev.clean_at_head(&pr.head),
            )
            .await?
        } else {
            None
        };
        let mut excluded = super::policy::exclusions(&authors.families);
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
                excluded.extend(
                    check::applicable_signers(ev, &pr.head, merge.as_ref())
                        .iter()
                        .map(|s| s.family),
                );
            }
        }
        let bases = check::bases_on_main(git, main, ev).await;
        let mut evidence;
        let ev = if !authors.seats.is_empty() {
            evidence = ev.clone();
            evidence
                .reviews
                .retain(|r| !r.clean || !authors.seats.contains(&r.reviewer));
            &evidence
        } else {
            ev
        };
        Ok(check::clean_at(ev, &pr.head, &excluded, &bases, rule, verified.as_ref()).is_some())
    }
}
