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
        let merge = merge_of(&merges, base, head).map(str::to_owned);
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

/// The merge of these two parents and no other, in rows of `rev-list --parents`.
fn merge_of<'a>(rows: &'a str, base: &str, head: &str) -> Option<&'a str> {
    let parents = format!(" {base} {head}");
    let mut merges = rows.lines().filter_map(|row| row.strip_suffix(&parents));
    merges.find(|merge| full_head(merge))
}

/// What one event of Forge says of a pull request's head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Told {
    /// The event's ID. One that comes again tells nothing new.
    id: String,
    what: What,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum What {
    /// It is open at this head: opened, opened again, or a supplement to that.
    Opened(String),
    /// This push of the branch brought the head.
    Pushed(String, u64),
    /// A read, a label or an edit names the head.
    Shown(String),
    Closed,
    Merged,
}

impl Told {
    /// With its pull request.
    pub fn of(m: &Message, repo: &str) -> Option<(u64, Self)> {
        let about = m.env.about.as_ref()?;
        if m.env.sender != "forge"
            || m.env.kind != "evt.forge.pr"
            || about.repo.as_deref() != Some(repo)
        {
            return None;
        }
        let head = about.head.clone().filter(|head| full_head(head));
        let what = match m.body["kind"].as_str()? {
            // The end of one can name no head.
            "pull-request-closed" => What::Closed,
            "pull-request-merged" => What::Merged,
            "pull-request-opened" => What::Opened(head?),
            "pull-request-synchronized" => What::Pushed(head?, m.body["push"].as_u64()?),
            _ => What::Shown(head?),
        };
        let id = m.env.id.clone();
        Some((about.pr?, Self { id, what }))
    }

    /// The newest head, of what was told in this order. It is the coordinator's
    /// (`Pull::current` in `units/coordinator/src/pull.rs`): an older push that is told late
    /// moves nothing, and only a push brings back a head that was left. After a close only an
    /// opening counts, at whatever head, and a merge is the end.
    pub fn newest<'a>(all: impl IntoIterator<Item = &'a Self>) -> Option<&'a str> {
        let (mut head, mut last) = (None::<&str>, 0_u64);
        let (mut left, mut seen) = (BTreeSet::<&str>::new(), BTreeSet::<&str>::new());
        let mut shut = false;
        for told in all {
            if !seen.insert(told.id.as_str()) {
                continue;
            }
            let (to, push) = match &told.what {
                What::Merged => break,
                What::Closed => {
                    shut = true;
                    continue;
                }
                What::Opened(to) if shut => {
                    shut = false;
                    left.extend(head);
                    left.remove(to.as_str());
                    head = Some(to);
                    continue;
                }
                _ if shut => continue,
                What::Opened(to) | What::Shown(to) => (to.as_str(), None),
                What::Pushed(to, push) => (to.as_str(), Some(*push)),
            };
            let moves = head != Some(to);
            let late = |push: u64| push < last || (moves && push == last);
            if push.is_some_and(late) || (push.is_none() && moves && left.contains(to)) {
                continue;
            }
            if moves {
                left.extend(head);
                left.remove(to);
                head = Some(to);
            }
            last = push.unwrap_or(last);
        }
        head
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opened(head: &str) -> What {
        What::Opened(head.into())
    }
    fn pushed(head: &str, push: u64) -> What {
        What::Pushed(head.into(), push)
    }
    fn shown(head: &str) -> What {
        What::Shown(head.into())
    }

    fn newest(all: Vec<What>) -> Option<String> {
        let all = all.into_iter().enumerate().map(|(n, what)| Told {
            id: format!("pr-{n}"),
            what,
        });
        let all: Vec<_> = all.collect();
        Told::newest(&all).map(str::to_owned)
    }

    #[test]
    fn a_merge_of_three_parents_is_not_the_landing() {
        let [octopus, merge, other, base, head] = ["1", "2", "3", "4", "5"].map(|c| c.repeat(40));
        let three = format!("{octopus} {other} {base} {head}\n");
        assert_eq!(merge_of(&three, &base, &head), None);
        let rows = format!("{three}{merge} {base} {head}\n");
        assert_eq!(merge_of(&rows, &base, &head), Some(&*merge));
        assert_eq!(merge_of(&rows, &head, &base), None);
    }

    #[test]
    fn a_push_that_is_told_late_moves_no_head() {
        for (all, head) in [
            (vec![opened("a"), pushed("b", 11), pushed("a", 10)], "b"),
            (vec![pushed("a", 10), pushed("b", 11), shown("a")], "b"),
            (vec![pushed("a", 10), pushed("b", 11), opened("a")], "b"),
            (vec![pushed("b", 11), pushed("a", 10), shown("b")], "b"),
            // The same push does not have two heads.
            (vec![pushed("b", 11), pushed("a", 11)], "b"),
            // Forge did not tell of the push yet.
            (vec![pushed("a", 10), shown("b")], "b"),
            // The branch came back.
            (vec![pushed("a", 10), pushed("b", 11), pushed("a", 12)], "a"),
        ] {
            let said = format!("{all:?}");
            assert_eq!(newest(all).as_deref(), Some(head), "{said}");
        }
        assert_eq!(newest(Vec::new()), None);
    }

    #[test]
    fn an_opening_after_a_close_counts_at_whatever_head() {
        use What::{Closed, Merged};
        for (after, head) in [
            (vec![Closed, opened("a")], "a"),
            (vec![Closed, opened("b")], "b"),
            (vec![Closed, opened("c")], "c"),
            // Between the two nothing counts, and the pushes keep their order after them.
            (vec![Closed, shown("a"), pushed("c", 12)], "b"),
            (vec![Closed, opened("a"), pushed("b", 11)], "a"),
            (vec![Closed, opened("a"), shown("b")], "a"),
            (vec![Closed, opened("a"), pushed("b", 12)], "b"),
            (vec![Merged, opened("a")], "b"),
        ] {
            let said = format!("{after:?}");
            let mut all = vec![opened("a"), pushed("b", 11)];
            all.extend(after);
            assert_eq!(newest(all).as_deref(), Some(head), "{said}");
        }
        // The first opening again, under its own ID, is no new one.
        let told = |id: &str, what| Told {
            id: id.into(),
            what,
        };
        let first = told("pr-1", opened("a"));
        let all = [
            first.clone(),
            told("pr-2", pushed("b", 11)),
            told("pr-3", Closed),
            first,
        ];
        assert_eq!(Told::newest(&all), Some("b"));
    }
}
