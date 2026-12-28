//! A build that is asked for after the end of its task, or after a `tree-remove` of its
//! place, comes behind that removal (hgl-ai#6569). The requests do not wait for tree, so the
//! build does: it takes no checkout before the removal is over, and that removal does not
//! stop it.
use super::owner::{Place, place};
use super::*;

/// In the record of a queued build: a removal of its place was due when it was asked for.
pub(super) const BEHIND: &str = "behind_removal";

/// The removals that are due, by the landing row or the override that asks for each: its
/// place, and its number.
type Rows = (u64, BTreeMap<String, (Place, u64)>);

/// The removals that events and overrides have asked for and that are not over.
#[derive(Default)]
pub(super) struct Due(tokio::sync::watch::Sender<Rows>);

impl Due {
    pub(super) fn add(&self, by: &str, place: Place) {
        self.0.send_modify(|(last, due)| {
            *last += 1;
            due.insert(by.into(), (place, *last));
        });
    }

    /// The number of the last one.
    pub(super) fn last(&self) -> u64 {
        self.0.borrow().0
    }

    /// Those of `by` up to the number `last` are over. One that was asked for since is not.
    pub(super) fn over(&self, last: u64, by: impl Fn(&str) -> bool) {
        self.0
            .send_modify(|(_, due)| due.retain(|name, (_, n)| *n > last || !by(name)));
    }

    fn has(rows: &Rows, of: &Place) -> bool {
        rows.1.values().any(|(place, _)| place == of)
    }
}

/// The place that the item of a `tree-remove` names, if a build can have it.
pub(super) fn named(item: &Value) -> Option<Place> {
    let mut parts = item["id"].as_str()?.split('=').skip(1);
    let repo = parts.next()?.to_owned();
    let issue = match parts.next() {
        Some(issue) => Some(issue.parse().ok()?),
        None => None,
    };
    // The builds of main share these, and have no task.
    Some((repo, issue.filter(|&n| n < crate::lane::FIRST_POOL_TREE)))
}

impl Worker {
    /// Mark the new record `r` if a removal of its place is due.
    pub(super) fn put_behind(&self, r: &mut Value) {
        if Due::has(&self.due.0.borrow(), &place(r)) {
            r[BEHIND] = true.into();
        }
    }

    /// Wait until no removal is due that the queued build `d` comes behind. `false`: no
    /// queued build starts here any more.
    pub(super) async fn after_removals(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        cancel: &Cancel,
    ) -> Result<bool> {
        if d.value[BEHIND] != true {
            return Ok(true);
        }
        let place = place(&d.value);
        let mut due = self.due.0.subscribe();
        let over = async {
            let none = due.wait_for(|rows| !Due::has(rows, &place)).await;
            none.map(drop).expect("the sender lives in self");
        };
        tokio::select! {
            () = over => {}
            () = cancelled(cancel) => bail!("ended"),
            () = self.none_starts() => return Ok(false),
        }
        // A later end of the task is its end too.
        d.value.as_object_mut().unwrap().remove(BEHIND);
        self.save(h, d).await?;
        Ok(true)
    }
}
