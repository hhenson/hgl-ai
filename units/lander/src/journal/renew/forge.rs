//! What a renewal asks of the forge's repository, and what Forge told of a head.
use crate::{
    attempt::{Attempt, Land},
    git::full_head,
    landing::{Allowed, MAIN, MARK, Remotes},
};
use anyhow::{Context, Result};
use hgl_ai_kit::{Message, hub};
use std::collections::{BTreeMap, BTreeSet};

impl Remotes {
    /// The last landing here: what the newest mark that states one says, and its merge,
    /// if `main` holds that. `main` and the mark move in one push.
    pub(in crate::journal) async fn last_landing(&self) -> Result<Option<(Attempt, String)>> {
        let main = self
            .ws
            .fetch_ref_history(&self.forge, MAIN, "refs/hgl/main")
            .await?
            .context("main is absent")?;
        let mark = self
            .ws
            .fetch_ref_history(&self.forge, MARK, "refs/hgl/mark")
            .await?;
        let Some(mark) = mark else {
            return Ok(None);
        };
        // As [Attempt::message] writes it.
        let land = "--grep=\"land\":{";
        let args = [
            "log",
            "-z",
            "-n",
            "1",
            "--format=%B",
            "--fixed-strings",
            land,
            &mark,
        ];
        let text = self.ws.run_checked(&args, None, None).await?;
        let mut stated = text
            .split('\0')
            .filter_map(|text| Attempt::of_message(text).ok());
        let Some(attempt) = stated.next() else {
            return Ok(None);
        };
        let Some(Land { base, head, .. }) = &attempt.land else {
            return Ok(None);
        };
        if !full_head(base) || !full_head(head) || !self.ws.commit_exists(base).await? {
            return Ok(None);
        }
        let range = format!("{base}..{main}");
        let args = ["rev-list", "--merges", "--parents", &range];
        let merges = self.ws.run_checked(&args, None, None).await?;
        let parents = format!(" {base} {head}");
        let merge = merges.lines().find_map(|row| row.strip_suffix(&parents));
        let merge = merge.map(str::to_owned);
        Ok(merge.map(|merge| (attempt, merge)))
    }

    /// The merges on `main`, by each head that they joined to it.
    pub(in crate::journal) async fn merges(&self) -> Result<BTreeMap<String, Vec<String>>> {
        let main = self
            .ws
            .fetch_ref_history(&self.forge, MAIN, "refs/hgl/main")
            .await?
            .context("main is absent")?;
        let args = ["rev-list", "--merges", "--parents", &main];
        let rows = self.ws.run_checked(&args, None, None).await?;
        let mut merges = BTreeMap::<String, Vec<String>>::new();
        for row in rows.lines() {
            let mut commits = row.split_whitespace();
            let Some(merge) = commits.next() else {
                continue;
            };
            for head in commits.skip(1) {
                merges.entry(head.into()).or_default().push(merge.into());
            }
        }
        Ok(merges)
    }

    /// The mark that lets no older push land, on the forge with this receiver and on no other:
    /// the mark names it, and another receiver refuses that. `allowed` is asked last before
    /// the push.
    pub(in crate::journal) async fn fence_for(
        &self,
        receiver: &str,
        allowed: &Allowed<'_>,
    ) -> Result<()> {
        let previous = self
            .ws
            .fetch_ref_history(&self.forge, MARK, "refs/hgl/mark")
            .await?
            .unwrap_or_default();
        let fence = Attempt::new(receiver, &hub::new_id(), None);
        let next = self.mark(&previous, &fence).await?;
        allowed()?;
        self.ws
            .push_ref(&self.forge, &next, MARK, Some(&previous))
            .await
            .map(drop)
    }
}

/// A head that one event of Forge names, and the push that brought it, where it says so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Told {
    pub head: String,
    pub push: Option<u64>,
}

impl Told {
    /// With its pull request. The end of one names its last head, and moves none.
    pub fn of(m: &Message, repo: &str) -> Option<(u64, Self)> {
        let about = m.env.about.as_ref()?;
        let ends = ["pull-request-closed", "pull-request-merged"];
        if m.env.sender != "forge"
            || m.env.kind != "evt.forge.pr"
            || about.repo.as_deref() != Some(repo)
            || ends.iter().any(|end| m.body["kind"] == *end)
        {
            return None;
        }
        let head = about.head.clone().filter(|head| full_head(head))?;
        let push = m.body["push"].as_u64();
        Some((about.pr?, Self { head, push }))
    }

    /// The newest head, of what was told in this order. It is the coordinator's
    /// (`units/coordinator/src/pull.rs`): an older push that is told late moves nothing, and
    /// only a push brings back a head that was left.
    pub fn newest<'a>(all: impl IntoIterator<Item = &'a Self>) -> Option<&'a str> {
        let (mut head, mut last) = (None, 0_u64);
        let mut left = BTreeSet::<&str>::new();
        for told in all {
            let to = told.head.as_str();
            let moves = head != Some(to);
            let late = |push: u64| push < last || (moves && push == last);
            if told.push.is_some_and(late) || (told.push.is_none() && moves && left.contains(to)) {
                continue;
            }
            if moves {
                left.extend(head);
                left.remove(to);
                head = Some(to);
            }
            last = told.push.unwrap_or(last);
        }
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_push_that_is_told_late_moves_no_head() {
        for (all, newest) in [
            (&[("a", None), ("b", Some(11)), ("a", Some(10))][..], "b"),
            // A read, a label or an edit of the head before.
            (&[("a", Some(10)), ("b", Some(11)), ("a", None)][..], "b"),
            (&[("b", Some(11)), ("a", Some(10)), ("b", None)][..], "b"),
            // The same push does not have two heads.
            (&[("b", Some(11)), ("a", Some(11))][..], "b"),
            // Forge did not tell of the push yet.
            (&[("a", Some(10)), ("b", None)][..], "b"),
            // The branch came back.
            (
                &[("a", Some(10)), ("b", Some(11)), ("a", Some(12))][..],
                "a",
            ),
            (
                &[
                    ("a", Some(10)),
                    ("b", Some(11)),
                    ("a", Some(12)),
                    ("b", None),
                ][..],
                "a",
            ),
        ] {
            let all: Vec<_> = all
                .iter()
                .map(|(head, push)| Told {
                    head: head.to_string(),
                    push: *push,
                })
                .collect();
            assert_eq!(Told::newest(&all), Some(newest), "{all:?}");
        }
        assert_eq!(Told::newest(&[]), None);
    }
}
