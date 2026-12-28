//! A build that is asked for after the end of its task, or after a `tree-remove` of its
//! place, comes behind that removal (hgl-ai#6569). The requests do not wait for tree, so the
//! build does: it takes no checkout before the removal is over, and that removal does not
//! stop it. A later end of the task does.
use super::owner::{Place, place};
use super::*;

/// In the record of a queued build: `by`, the removals of its place that were due when it
/// was asked for, and `ended_seq`, the last end of its task that was known then.
pub(super) const BEHIND: &str = "behind_removal";

/// Tree has removed the place, and the hub does not hold that yet: the next try removes
/// again by the same key. Until then the builds behind the removal wait.
#[derive(Debug, thiserror::Error)]
#[error("the place is removed, but its row does not say so")]
pub(super) struct Unsaved;

struct Removal {
    place: Place,
    number: u64,
    /// The last end of the task by then, 0 for none.
    ended_seq: u64,
}

/// The last number, and the removals by what asks for each.
type Rows = (u64, BTreeMap<String, Removal>);

/// The removals that events and overrides have asked for and that are not over.
#[derive(Default)]
pub(super) struct Due(tokio::sync::watch::Sender<Rows>);

impl Due {
    pub(super) fn add(&self, by: &str, place: Place, ended_seq: u64) {
        self.0.send_modify(|(last, due)| {
            *last += 1;
            let removal = Removal {
                place,
                number: *last,
                ended_seq,
            };
            due.insert(by.into(), removal);
        });
    }

    /// The number of the last one.
    pub(super) fn last(&self) -> u64 {
        self.0.borrow().0
    }

    pub(super) fn has(&self, by: impl Fn(&str) -> bool) -> bool {
        self.0.borrow().1.keys().any(|name| by(name))
    }

    /// Those of `by`, up to the number `last` and the end `ended_seq`, are over. One that
    /// was asked for since is not, and neither is one by an end that the hub does not hold.
    pub(super) fn over(&self, last: u64, ended_seq: u64, by: impl Fn(&str) -> bool) {
        let stays =
            |name: &str, r: &Removal| r.number > last || r.ended_seq > ended_seq || !by(name);
        self.0
            .send_modify(|(_, due)| due.retain(|name, r| stays(name, r)));
    }

    /// The removal `by` is over for good.
    pub(super) fn settled(&self, by: impl Fn(&str) -> bool) {
        self.over(u64::MAX, u64::MAX, by);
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

/// Whether the queued build `r` comes behind the end `ended_seq` of its task, so that the
/// cleanup of that end leaves it alone.
pub(super) fn is_behind(r: &Value, ended_seq: u64) -> bool {
    pending(r) && r[BEHIND].is_object() && !ended_since(r, ended_seq)
}

/// Whether the end `ended_seq` is a later one than those that the build `r` comes behind,
/// and not of a life before the one that its ask names.
fn ended_since(r: &Value, ended_seq: u64) -> bool {
    let life = asked_body(&r["asked"])["life"].as_u64();
    let known = r[BEHIND]["ended_seq"].as_u64();
    ended_seq > known.max(life).unwrap_or(0)
}

/// What becomes of a queued build once the removals before it are over.
pub(super) enum After {
    Goes,
    /// No queued build starts here any more.
    Stays,
    /// Its own life of the task has ended meanwhile.
    Ended,
}

impl Worker {
    /// Mark the new record `r` if a removal of its place is due.
    pub(super) fn put_behind(&self, r: &mut Value) {
        let rows = self.due.0.borrow();
        let own = place(r);
        let due = rows.1.iter().filter(|(_, removal)| removal.place == own);
        let (by, ends): (Vec<_>, Vec<_>) = due.map(|(by, r)| (by, r.ended_seq)).unzip();
        if let Some(ended_seq) = ends.into_iter().max() {
            r[BEHIND] = json!({"by":by,"ended_seq":ended_seq});
        }
    }

    /// Wait until the removals are over that the queued build `d` comes behind.
    pub(super) async fn after_removals(
        &self,
        h: &dyn Hub,
        d: &mut Doc,
        cancel: &Cancel,
    ) -> Result<After> {
        if !d.value[BEHIND].is_object() {
            return Ok(After::Goes);
        }
        let by = d.value[BEHIND]["by"].as_array().cloned();
        let by: Vec<_> = by.iter().flatten().filter_map(Value::as_str).collect();
        let mut due = self.due.0.subscribe();
        let over = async {
            let none = due.wait_for(|rows| !by.iter().any(|by| rows.1.contains_key(*by)));
            none.await.map(drop).expect("the sender lives in self");
        };
        tokio::select! {
            () = over => {}
            () = cancelled(cancel) => bail!("ended"),
            () = self.none_starts() => return Ok(After::Stays),
        }
        if ended_since(&d.value, self.last_end(h, &place(&d.value)).await?) {
            return Ok(After::Ended);
        }
        d.value.as_object_mut().unwrap().remove(BEHIND);
        self.save(h, d).await?;
        Ok(After::Goes)
    }
}
