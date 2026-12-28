//! A gate at a staged tip has one target per member, with repetitions.
//! Prove the chain from immutable objects before admitting any work.
use super::{Lane, WrongTarget};
use anyhow::{Context, Result, ensure};
use std::collections::BTreeSet;

const BATCH: &str = "Batch: merge #";

impl Lane {
    fn train_commit(&self, src: &str, at: &str) -> Result<String> {
        self.git(
            src,
            &[
                "--no-replace-objects",
                "show",
                "--no-patch",
                "--no-notes",
                "--no-show-signature",
                "--format=%T%x00%P%x00%s",
                at,
                "--",
            ],
        )
    }

    /// A Ready job may build a branch at a Batch tip. Its pass cannot
    /// answer a gate before the member chain and routing PR are checked.
    pub(in crate::lane) fn batch_tip(&self, src: &str, at: &str) -> Result<bool> {
        let text = self.train_commit(src, at)?;
        let subject = text.splitn(3, '\0').nth(2).context("missing subject")?;
        Ok(subject.starts_with(BATCH))
    }

    pub(super) fn train_targets(
        &self,
        src: &str,
        base: &str,
        tip: &str,
        pr: Option<u64>,
        target: impl Fn(&str, &str) -> Result<String>,
    ) -> Result<Option<BTreeSet<String>>> {
        chain(
            base,
            tip,
            pr,
            |at| self.train_commit(src, at),
            |parent, head, tree| {
                let merged = self
                    .exec
                    .merge_tree(src, crate::unit::HOME, parent, head, Some(parent))
                    .map_err(|e| anyhow::anyhow!("{e:?}"))?;
                ensure!(
                    merged.ok && merged.stdout.trim() == tree,
                    WrongTarget("unproved train merge".into())
                );
                let start = self.git(
                    src,
                    &["--no-replace-objects", "merge-base", "--all", parent, head],
                )?;
                ensure!(
                    crate::check_head(&start).is_ok(),
                    WrongTarget("ambiguous train merge base".into())
                );
                let unit = target(parent, tree)?;
                ensure!(
                    target(&start, head)? == unit,
                    WrongTarget("train member changes target on merge".into())
                );
                Ok(unit)
            },
        )
    }
}

/// Only the first commit can select the ordinary gate path. Once the
/// tip claims a train every first parent must lead back to the named base.
fn chain(
    base: &str,
    tip: &str,
    last: Option<u64>,
    read: impl Fn(&str) -> Result<String>,
    verify: impl Fn(&str, &str, &str) -> Result<String>,
) -> Result<Option<BTreeSet<String>>> {
    let mut targets = BTreeSet::new();
    let mut prs = BTreeSet::new();
    let mut at = tip.to_owned();
    while at != base {
        let text = read(&at)?;
        let mut fields = text.splitn(3, '\0');
        let tree = fields.next().context("missing tree")?;
        let parents = fields.next().context("missing parents")?;
        let subject = fields.next().context("missing subject")?;
        if prs.is_empty() && !subject.starts_with(BATCH) {
            return Ok(None);
        }
        let invalid = || WrongTarget("invalid train member".into());
        let (parent, head) = parents.split_once(' ').ok_or_else(invalid)?;
        let pr = subject
            .strip_prefix(BATCH)
            .and_then(|line| line.split_once(" at "))
            .and_then(|(n, _)| n.parse::<u64>().ok())
            .ok_or_else(invalid)?;
        ensure!(
            [parent, head, tree]
                .into_iter()
                .all(|id| crate::check_head(id).is_ok())
                && pr != 0
                && subject == format!("Batch: merge #{pr} at {head}")
                && (!prs.is_empty() || last == Some(pr))
                && prs.insert(pr),
            invalid()
        );
        targets.insert(verify(parent, head, tree)?);
        at = parent.into();
    }
    Ok((!targets.is_empty()).then_some(targets))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(pr: u64, parent: &str, head: &str) -> String {
        format!(
            "{}\0{parent} {head}\0Batch: merge #{pr} at {head}",
            "f".repeat(40)
        )
    }

    #[test]
    fn the_union_keeps_earlier_targets_and_deduplicates_repeats() {
        let [base, first, second, tip, a, b] = ["0", "1", "2", "3", "a", "b"].map(|c| c.repeat(40));
        let read = |at: &str| {
            Ok(match at {
                s if s == tip => member(13, &second, &a),
                s if s == second => member(12, &first, &a),
                s if s == first => member(11, &base, &b),
                _ => panic!("unexpected commit"),
            })
        };
        let targets = chain(&base, &tip, Some(13), read, |_, head, _| {
            Ok(if head == a { "alpha" } else { "bravo" }.into())
        });
        assert_eq!(
            targets.unwrap().unwrap(),
            BTreeSet::from(["alpha".into(), "bravo".into()])
        );
    }

    #[test]
    fn a_claim_needs_the_whole_chain_and_the_routing_pr() {
        let [base, first, tip, a, b] = ["0", "1", "2", "a", "b"].map(|c| c.repeat(40));
        let ordinary = format!("{a}\0{base}\0ordinary");
        let last = member(12, &first, &a);
        let earlier = member(11, &base, &b);
        let prove = |one: &str, two: &str, pr, fail: bool| {
            chain(
                &base,
                &tip,
                pr,
                |at| Ok(if at == tip { two } else { one }.to_owned()),
                |_, head, _| {
                    ensure!(!fail || head != b, "bad merge");
                    Ok("alpha".into())
                },
            )
        };
        assert_eq!(prove(&earlier, &ordinary, None, false).unwrap(), None);
        assert!(prove(&earlier, &last, Some(11), false).is_err());
        assert!(prove(&earlier, &last, None, false).is_err());
        assert!(prove(&earlier, &last, Some(12), true).is_err());
        assert!(prove(&ordinary, &last, Some(12), false).is_err());
        assert!(prove(&member(12, &base, &b), &last, Some(12), false).is_err());
        let wrong = earlier.replace(&format!("at {b}"), &format!("at {a}"));
        assert!(prove(&wrong, &last, Some(12), false).is_err());
    }
}
