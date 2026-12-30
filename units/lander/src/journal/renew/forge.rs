//! What a renewal asks of the forge's repository, and what Forge told of a head.
use crate::{
    attempt::{Attempt, Land, Mark},
    git::full_head,
    landing::{Allowed, MARK, Remotes},
    visits::Pull,
};
use anyhow::Result;
use hgl_ai_kit::{
    Message, hub,
    landing::{Change, Transition, Visit},
};
use std::collections::{BTreeMap, BTreeSet};

impl Remotes {
    /// The last landing here: what the newest mark that states one says, and its merge,
    /// if `main` holds that. `main` and the mark move in one push.
    pub(in crate::journal) async fn last_landing(&self) -> Result<Option<(Mark, String)>> {
        let Some(mark) = self.current_mark().await? else {
            return Ok(None);
        };
        let main = self.required_main().await?;
        let land = "--grep=\"land\"[[:space:]]*:";
        let args = [
            "log",
            "-z",
            "-n",
            "1",
            "--format=%B",
            "--extended-regexp",
            land,
            &mark,
        ];
        let text = self.ws.run_checked(&args, None, None).await?;
        let Some(text) = text.split_terminator('\0').next() else {
            return Ok(None);
        };
        let attempt = match Mark::read(text)? {
            Mark::Single(attempt) => attempt,
            Mark::Train(train) => {
                self.verify_train(&train, &main).await?;
                let tip = train.land.tip.clone();
                return Ok(Some((Mark::Train(train), tip)));
            }
        };
        let Some(Land { base, head, .. }) = &attempt.land else {
            return Ok(None);
        };
        if !full_head(base) || !full_head(head) || !self.ws.commit_exists(base).await? {
            return Ok(None);
        }
        let range = format!("{base}..{main}");
        let args = ["rev-list", "--topo-order", "--merges", "--parents", &range];
        let merges = self.ws.run_checked(&args, None, None).await?;
        let merge = merge_of(&merges, base, head).map(str::to_owned);
        Ok(merge.map(|merge| (Mark::Single(attempt), merge)))
    }

    /// The merges on `main`, by each head that they joined to it.
    pub(in crate::journal) async fn merges(&self) -> Result<BTreeMap<String, Vec<String>>> {
        let main = self.required_main().await?;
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
        let previous = self.current_mark().await?.unwrap_or_default();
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
    pull: Pull,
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
        let (_, pull) = Pull::of(m)?;
        Some((about.pr?, Self { id, what, pull }))
    }

    /// The newest head, of what was told in this order. It is the coordinator's
    /// (`Pull::current` in `units/coordinator/src/pull.rs`): an older push that is told late
    /// moves nothing, and only a push brings back a head that was left. After a close only an
    /// opening counts, at whatever head, and a merge is the end.
    pub fn newest<'a>(all: impl IntoIterator<Item = &'a Self>) -> Option<&'a str> {
        Self::visit(all).0
    }

    /// Keep task evidence only from the events that establish this visit.
    /// A late push cannot contribute a binding even when it names the same SHA.
    pub(super) fn visit<'a>(all: impl IntoIterator<Item = &'a Self>) -> (Option<&'a str>, Pull) {
        let mut visit = Visit::default();
        let mut seen = BTreeSet::new();
        let mut proof = None;
        for told in all {
            if !seen.insert(told.id.as_str()) {
                continue;
            }
            let change = match &told.what {
                What::Opened(to) => Change::Opened(to),
                What::Pushed(to, push) => Change::Pushed(to, *push),
                What::Shown(to) => Change::Shown(to),
                What::Closed => Change::Closed,
                What::Merged => Change::Merged,
            };
            match visit.observe(change) {
                Transition::Start => proof = Some(told.pull.clone()),
                Transition::Supplement => {
                    // A conflict invalidates the proof until a new visit starts.
                    if let Some(current) = &mut proof
                        && !current.supplement(&told.pull)
                    {
                        proof = None;
                    }
                }
                Transition::Ignore => {}
                Transition::Closed => proof = None,
                Transition::Merged => return (visit.head(), Pull::default()),
            }
        }
        (visit.head(), proof.unwrap_or_default())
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
            pull: Pull::default(),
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

    #[tokio::test]
    async fn an_unbound_return_cannot_borrow_a_task_from_the_same_sha() -> Result<()> {
        let mut events = told(&[
            (pushed("b", 11), Some(14)),
            (pushed("a", 12), Some(13)),
            (pushed("b", 13), None),
            (pushed("b", 10), Some(15)),
        ])
        .await?;
        assert_eq!(Told::visit(&events[..1]).1.visit_task(), Some(14));
        events.push(events[0].clone());
        let (current, visit) = Told::visit(&events);
        assert_eq!(current, Some("b".repeat(40).as_str()));
        assert_eq!(visit.visit_task(), None);
        Ok(())
    }

    #[tokio::test]
    async fn same_push_keeps_only_an_unambiguous_task() -> Result<()> {
        let events = told(&[
            (pushed("b", 11), Some(14)),
            (pushed("b", 11), None),
            (pushed("b", 11), Some(15)),
            (pushed("b", 11), Some(14)),
            (pushed("b", 12), None),
            (pushed("b", 12), Some(15)),
        ])
        .await?;
        let task = |n| Told::visit(&events[..n]).1.visit_task();
        assert_eq!(task(2), Some(14));
        assert_eq!(task(3), None);
        assert_eq!(task(4), None);
        assert_eq!(task(5), None);
        assert_eq!(task(6), Some(15));
        Ok(())
    }

    #[tokio::test]
    async fn only_the_current_open_visit_can_bind_a_task() -> Result<()> {
        let events = told(&[
            (opened("a"), Some(13)),
            (pushed("b", 11), None),
            (pushed("a", 10), Some(13)),
            (shown("a"), Some(13)),
            (shown("b"), Some(14)),
            (pushed("b", 12), None),
            (shown("b"), Some(15)),
            (What::Closed, None),
            (shown("b"), Some(15)),
            (opened("a"), Some(16)),
            (What::Merged, None),
            (opened("b"), Some(17)),
        ])
        .await?;
        let task = |n| Told::visit(&events[..n]).1.visit_task();
        assert_eq!(task(3), None);
        assert_eq!(task(4), None);
        assert_eq!(task(5), Some(14));
        assert_eq!(task(6), None);
        assert_eq!(task(7), Some(15));
        assert_eq!(task(8), None);
        assert_eq!(task(9), None);
        assert_eq!(task(10), Some(16));
        let (head, proof) = Told::visit(&events);
        assert_eq!(head, Some("a".repeat(40).as_str()));
        assert_eq!(proof.visit_task(), None);
        Ok(())
    }

    async fn told(rows: &[(What, Option<u64>)]) -> Result<Vec<Told>> {
        use hgl_ai_kit::{About, Draft, Hub, hub::memory::MemoryHub};
        use serde_json::json;

        let (hub, _) = MemoryHub::scripted();
        let forge = hub.connect("forge");
        let lander = hub.connect("lander");
        let mut events = Vec::new();
        for (what, issue) in rows {
            let (head, body) = match what {
                What::Opened(h) => (Some(h), json!({"kind":"pull-request-opened"})),
                What::Pushed(h, n) => {
                    let body = json!({"kind":"pull-request-synchronized","push":n});
                    (Some(h), body)
                }
                What::Shown(h) => (Some(h), json!({"kind":"pull-request-read"})),
                What::Closed => (None, json!({"kind":"pull-request-closed"})),
                What::Merged => (None, json!({"kind":"pull-request-merged"})),
            };
            let event = Draft::new("evt.forge.pr", body).about(About {
                repo: Some("demo".into()),
                pr: Some(35),
                head: head.map(|sha| sha.repeat(40)),
                issue: *issue,
                ..Default::default()
            });
            let place = forge.publish(event).await?.place;
            let m = lander.read_at(&place).await?.unwrap();
            events.push(Told::of(&m, "demo").unwrap().1);
        }
        Ok(events)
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
            pull: Pull::default(),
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
