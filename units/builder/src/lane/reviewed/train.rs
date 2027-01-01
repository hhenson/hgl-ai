//! A gate at a staged tip has one target per member, with repetitions.
//! Prove the chain from immutable objects before admitting any work.
use super::{Lane, WrongTarget};
use crate::{
    exec::Workspace,
    lane::{Told, checks::Judge},
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};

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

    /// The targets of the members, if `tip` claims a train. The commands for it are as many
    /// for forty members as for one (hgl-ai#8061).
    pub(super) fn train_targets(
        &self,
        ws: &Workspace,
        (base, tip, pr): (&str, &str, Option<u64>),
        judge: &Judge,
        told: Told<'_>,
    ) -> Result<Option<BTreeSet<String>>> {
        let src = &ws.src;
        let Some(members) = chain(base, tip, pr, &self.train_commits(src, base, tip)?)? else {
            return Ok(None);
        };
        told(&format!("prepare: {} members of the group", members.len()));
        let starts = self.member_starts(src, &members)?;
        // The merge onto its first parent, and the member's own change.
        let merges = members.iter().map(|m| [&m.commit, &m.parent]);
        let own = members
            .iter()
            .zip(&starts)
            .map(|(m, start)| [&m.head, start]);
        let changes = self.changes(src, &merges.chain(own).collect::<Vec<_>>())?;
        self.prove_merges(src, &members, &changes[..members.len()])?;
        let units = self.targets(ws, judge, &changes)?;
        let (units, before) = units.split_at(members.len());
        ensure!(
            units == before,
            WrongTarget("train member changes target on merge".into())
        );
        Ok(Some(units.iter().cloned().collect()))
    }

    /// The first parents from `tip` back to `base`, each with its tree, parents and subject.
    fn train_commits(&self, src: &str, base: &str, tip: &str) -> Result<Commits> {
        let log = self.git(
            src,
            &[
                "--no-replace-objects",
                "log",
                "-z",
                "--first-parent",
                "--no-patch",
                "--no-notes",
                "--no-show-signature",
                "--format=%H%x00%T%x00%P%x00%s",
                &format!("{base}..{tip}"),
                "--",
            ],
        )?;
        let fields: Vec<_> = log.split_terminator('\0').map(String::from).collect();
        let (commits, rest) = fields.as_chunks::<4>();
        ensure!(rest.is_empty(), "invalid Git log");
        let commits = commits.iter().cloned();
        Ok(commits
            .map(|[commit, tree, parents, subject]| (commit, [tree, parents, subject]))
            .collect())
    }

    /// The one commit from which each member left its first parent's line.
    fn member_starts(&self, src: &str, members: &[Member]) -> Result<Vec<String>> {
        let pairs: Vec<_> = members
            .iter()
            .map(|m| format!("{}...{}", m.parent, m.head))
            .collect();
        let mut args = vec!["--no-replace-objects", "rev-parse"];
        args.extend(pairs.iter().map(String::as_str));
        // For each pair its two commits, and then every best common ancestor after a `^`.
        let found = self.git(src, &args)?;
        let mut lines = found.lines().peekable();
        let mut starts = Vec::new();
        for member in members {
            ensure!(
                lines.next() == Some(&member.head) && lines.next() == Some(&member.parent),
                "invalid Git merge bases"
            );
            let mut bases = Vec::new();
            while let Some(base) = lines.peek().and_then(|line| line.strip_prefix('^')) {
                bases.push(base);
                lines.next();
            }
            let [start] = bases[..] else {
                return Err(WrongTarget("ambiguous train merge base".into()).into());
            };
            crate::check_head(start)?;
            starts.push(start.to_owned());
        }
        ensure!(lines.next().is_none(), "invalid Git merge bases");
        Ok(starts)
    }

    /// Each member is the clean merge of its two parents, by the attributes of the first
    /// one. `changes` are those of the members on their first parents.
    fn prove_merges(&self, src: &str, members: &[Member], changes: &[Value]) -> Result<()> {
        // One command has the attributes of one commit. They hold up to the first member
        // that changes them.
        let members: Vec<_> = members.iter().zip(changes).collect();
        for alike in members.split_inclusive(|(_, change)| changes_attributes(change)) {
            let merges: Vec<_> = alike
                .iter()
                .map(|(m, _)| (m.parent.as_str(), m.head.as_str()))
                .collect();
            let merged = self
                .exec
                .merge_trees(src, crate::unit::HOME, &merges, merges[0].0)
                .map_err(|e| anyhow::anyhow!("{e:?}"))?;
            let clean = alike.iter().flat_map(|(m, _)| ["1", &m.tree, ""]);
            ensure!(
                merged.ok && merged.stdout.split_terminator('\0').eq(clean),
                WrongTarget("unproved train merge".into())
            );
        }
        Ok(())
    }
}

fn changes_attributes(change: &Value) -> bool {
    let sides = ["base", "tree"].into_iter();
    let mut paths = sides
        .filter_map(|side| change[side].as_object())
        .flat_map(|files| files.keys());
    paths.any(|path| {
        path.split('/')
            .any(|part| part.eq_ignore_ascii_case(".gitattributes"))
    })
}

/// By its ID: the tree, the parents and the subject of a commit.
type Commits = HashMap<String, [String; 3]>;

#[derive(Debug, PartialEq, Eq)]
struct Member {
    commit: String,
    parent: String,
    head: String,
    tree: String,
}

/// The members, the oldest first. Only the first commit can select the ordinary gate path.
/// Once the tip claims a train every first parent must lead back to the named base.
fn chain(
    base: &str,
    tip: &str,
    last: Option<u64>,
    commits: &Commits,
) -> Result<Option<Vec<Member>>> {
    let mut members = Vec::new();
    let mut prs = BTreeSet::new();
    let mut at = tip;
    while at != base {
        let invalid = || WrongTarget("invalid train member".into());
        let [tree, parents, subject] = commits.get(at).ok_or_else(invalid)?;
        if prs.is_empty() && !subject.starts_with(BATCH) {
            return Ok(None);
        }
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
                && *subject == format!("Batch: merge #{pr} at {head}")
                && (!prs.is_empty() || last == Some(pr))
                && prs.insert(pr),
            invalid()
        );
        members.push(Member {
            commit: at.to_owned(),
            parent: parent.to_owned(),
            head: head.to_owned(),
            tree: tree.clone(),
        });
        at = parent;
    }
    members.reverse();
    Ok((!members.is_empty()).then_some(members))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn member(pr: u64, parent: &str, head: &str) -> [String; 3] {
        [
            "f".repeat(40),
            format!("{parent} {head}"),
            format!("Batch: merge #{pr} at {head}"),
        ]
    }

    fn commits(all: &[(&String, [String; 3])]) -> Commits {
        let all = all.iter();
        all.map(|(id, commit)| ((*id).clone(), commit.clone()))
            .collect()
    }

    #[test]
    fn the_members_come_oldest_first_and_a_head_can_come_again() {
        let [base, first, second, tip, a, b] = ["0", "1", "2", "3", "a", "b"].map(|c| c.repeat(40));
        let all = commits(&[
            (&tip, member(13, &second, &a)),
            (&second, member(12, &first, &a)),
            (&first, member(11, &base, &b)),
        ]);
        let members = chain(&base, &tip, Some(13), &all).unwrap().unwrap();
        let found: Vec<_> = members
            .iter()
            .map(|m| [&m.commit, &m.parent, &m.head])
            .collect();
        assert_eq!(
            found,
            [
                [&first, &base, &b],
                [&second, &first, &a],
                [&tip, &second, &a]
            ]
        );
    }

    #[test]
    fn a_claim_needs_the_whole_chain_and_the_routing_pr() {
        let [base, first, tip, a, b] = ["0", "1", "2", "a", "b"].map(|c| c.repeat(40));
        let ordinary = [a.clone(), base.clone(), "ordinary".into()];
        let last = member(12, &first, &a);
        let earlier = member(11, &base, &b);
        let prove = |one: &[String; 3], two: &[String; 3], pr| {
            let all = commits(&[(&first, one.clone()), (&tip, two.clone())]);
            chain(&base, &tip, pr, &all)
        };
        assert_eq!(prove(&earlier, &ordinary, None).unwrap(), None);
        assert!(prove(&earlier, &last, Some(12)).unwrap().is_some());
        assert!(prove(&earlier, &last, Some(11)).is_err());
        assert!(prove(&earlier, &last, None).is_err());
        assert!(prove(&ordinary, &last, Some(12)).is_err());
        assert!(prove(&member(12, &base, &b), &last, Some(12)).is_err());
        let wrong =
            member(11, &base, &b).map(|s| s.replace(&format!("at {b}"), &format!("at {a}")));
        assert!(prove(&wrong, &last, Some(12)).is_err());
        // The first parents pass the base by.
        let all = commits(&[(&tip, last)]);
        assert!(chain(&base, &tip, Some(12), &all).is_err());
    }

    #[test]
    fn a_changed_attributes_file_is_seen_at_any_depth_and_on_both_sides() {
        for (path, changes) in [
            (".gitattributes", true),
            ("units/demo/.gitattributes", true),
            ("units/demo/gitattributes", false),
            ("docs/a.gitattributes", false),
        ] {
            for side in ["base", "tree"] {
                let mut change = json!({"base":{"a":"before"},"tree":{"a":"after"}});
                change[side][path] = "x".into();
                assert_eq!(changes_attributes(&change), changes, "{path} {side}");
            }
        }
    }
}
