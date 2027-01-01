//! Landings that wait for what the forge has yet to state, by EVT place.
use crate::{
    events::{Fact, Landing, fact},
    evt::{At, Origin, in_order},
};
use anyhow::Result;
use hgl_ai_kit::{Hub, Message};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Clone, Debug, Serialize, Deserialize)]
struct Kept {
    #[serde(flatten)]
    landing: Landing,
    // The EVT that its place is of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    origin: Option<Origin>,
    // The others at its place, of EVTs before that. Inside it, so that an earlier
    // version still reads the row.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    earlier: Vec<Kept>,
}

impl Kept {
    fn at(&self, seq: u64) -> At {
        At {
            seq,
            origin: self.origin,
        }
    }

    fn is(&self, at: At, landing: &Landing) -> bool {
        self.at(at.seq).is(&at) && self.landing == *landing
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub(crate) struct Landings(BTreeMap<u64, Kept>);

impl Landings {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// True if it was not kept yet.
    pub fn keep(&mut self, at: At, landing: Landing) -> bool {
        let mut new = Kept {
            landing,
            origin: at.origin,
            earlier: Vec::new(),
        };
        let Some(top) = self.0.get_mut(&at.seq) else {
            self.0.insert(at.seq, new);
            return true;
        };
        if top.is(at, &new.landing) || top.earlier.iter().any(|k| k.is(at, &new.landing)) {
            return false;
        }
        if at.newer(&top.at(at.seq)) {
            std::mem::swap(top, &mut new);
            top.earlier = std::mem::take(&mut new.earlier);
        }
        top.earlier.push(new);
        true
    }

    /// All of them, in the order of EVT.
    pub fn all(&self) -> Vec<(At, Landing)> {
        let each = self.0.iter().flat_map(|(&seq, top)| {
            let kept = top.earlier.iter().chain([top]);
            kept.map(move |k| (k.at(seq), k.landing.clone()))
        });
        in_order(each, |(at, _)| *at)
    }

    pub fn remove(&mut self, at: At, landing: &Landing) {
        let Some(mut top) = self.0.remove(&at.seq) else {
            return;
        };
        let mut left = std::mem::take(&mut top.earlier);
        left.push(top);
        for k in left.into_iter().filter(|k| !k.is(at, landing)) {
            self.keep(k.at(at.seq), k.landing);
        }
    }

    /// Find the EVT of each place that an earlier version saved without it.
    pub async fn date(&mut self, hub: &dyn Hub) -> Result<()> {
        for (&seq, kept) in &mut self.0 {
            if kept.origin.is_none() {
                kept.origin = Some(landed_at(hub, seq, &kept.landing).await?);
            }
        }
        Ok(())
    }
}

/// The EVT of a landing that was saved by its place alone.
pub(crate) async fn landed_at(hub: &dyn Hub, seq: u64, landing: &Landing) -> Result<Origin> {
    let same = |m: &Message| matches!(fact(m), Ok(Fact::Landed(l)) if l == *landing);
    Origin::of_place(hub, &["evt.lander.landed"], seq, same).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_kit::Time;
    use serde_json::json;

    fn landing(head: &str) -> Landing {
        Landing {
            repo: "demo".into(),
            issue: None,
            pr: Some(40),
            head: head.into(),
            base: "base".into(),
        }
    }

    #[test]
    fn two_landings_at_one_place_of_two_evts_are_both_kept() {
        let of = |seq, s| At {
            seq,
            origin: Some(Origin::of(Time::UNIX_EPOCH + chrono::Duration::seconds(s))),
        };
        let given = [
            (of(60, 100), "new"),
            (of(60, 0), "old"),
            (of(20, 100), "low"),
        ];
        for order in [[0, 1, 2], [2, 1, 0]] {
            let mut kept = Landings::default();
            for (at, head) in order.map(|n| given[n]) {
                assert!(kept.keep(at, landing(head)));
                assert!(!kept.keep(at, landing(head)));
            }
            let saved = json!(kept);
            // What an earlier version finds at the place is the newest one.
            assert_eq!(saved["60"]["head"], "new");
            let mut kept: Landings = serde_json::from_value(saved).unwrap();
            let heads = |kept: &Landings| -> Vec<String> {
                kept.all().into_iter().map(|(_, l)| l.head).collect()
            };
            assert_eq!(heads(&kept), ["old", "low", "new"]);
            kept.remove(of(60, 100), &landing("new"));
            assert_eq!(heads(&kept), ["old", "low"]);
            kept.remove(of(60, 0), &landing("old"));
            assert_eq!(heads(&kept), ["low"]);
        }
    }

    #[test]
    fn a_landing_of_an_earlier_version_is_read() {
        let saved = json!({"60": landing("old")});
        let kept: Landings = serde_json::from_value(saved).unwrap();
        let (at, l) = kept.all().remove(0);
        assert_eq!((at.seq, at.origin, l), (60, None, landing("old")));
    }
}
