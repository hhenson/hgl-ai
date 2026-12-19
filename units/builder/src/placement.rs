//! v2 placement policy. Host forwarding is a separate slice after #2544.
use crate::build::Platform;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct ChangeSlot {
    pub repo: String,
    pub change: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct BuilderRecord {
    pub label: String,
    pub platform: Platform,
    pub state: String,
    pub reachable: bool,
    pub busy: u32,
    pub slots: u32,
    pub image_digest: Option<String>,
    pub sdks: Option<BTreeSet<String>>,
    #[serde(default)]
    pub provisions: BTreeSet<String>,
    #[serde(default)]
    pub change_slots: Vec<ChangeSlot>,
    #[serde(default)]
    pub takeover_pending: bool,
    #[serde(default)]
    pub power: Power,
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "kebab-case")]
pub enum Power {
    #[default]
    Awake,
    Sleeping {
        since: i64,
        grace_until: i64,
    },
    PresumedAsleep {
        since: i64,
        grace_until: i64,
    },
}

impl Power {
    pub fn awake(&self) -> bool {
        *self == Self::Awake
    }
}
impl BuilderRecord {
    pub fn ready(&self) -> bool {
        self.power.awake()
            && self.state == "active"
            && self.reachable
            && !self.takeover_pending
            && self.busy < self.slots
    }
}
/// The builder of `platform` to send to: `label` if given, else a ready one, the one that
/// holds the build slot of `change` first (hgl-ai#1065), then the least busy, else a
/// reachable one, else any active one. A draining lane queues work as a last resort.
pub fn choose(
    builders: &[BuilderRecord],
    platform: Platform,
    label: Option<&str>,
    change: Option<&ChangeSlot>,
) -> Option<BuilderRecord> {
    let mut c: Vec<&BuilderRecord> = builders
        .iter()
        .filter(|b| b.power.awake() && b.platform == platform && b.state != "retired")
        .filter(|b| label.is_none_or(|l| b.label == l))
        .collect();
    if label.is_some() {
        return c.first().map(|b| (*b).clone());
    }
    // A drain can mask a comparison lane's state. It still requires an explicit label.
    c.retain(|b| b.state == "active" || (b.state == "draining" && b.image_digest.is_none()));
    c.sort_by_key(|b| {
        (
            b.state == "draining",
            !b.ready(),
            !change.is_some_and(|slot| b.change_slots.contains(slot)),
            !b.reachable,
            b.busy * 1000 / b.slots.max(1),
            b.label.clone(),
        )
    });
    c.first().map(|b| (*b).clone())
}

/// Why `chosen` of `builders` was given a job, for the submitter to print (hgl-ai#1928).
pub fn why(
    builders: &[BuilderRecord],
    chosen: &BuilderRecord,
    label: Option<&str>,
    change: Option<&ChangeSlot>,
) -> String {
    let holds = |b: &BuilderRecord| change.is_some_and(|slot| b.change_slots.contains(slot));
    let kind = if label.is_some() {
        "explicit choice"
    } else if chosen.state == "draining" {
        "queue fallback, no active builder can serve it and this one is draining"
    } else if chosen.ready() {
        "free capacity"
    } else {
        "queue fallback, no eligible builder can start now"
    };
    let mut why = format!("{kind}, load {}/{}", chosen.busy, chosen.slots);
    if holds(chosen) {
        why.push_str("; holds the change's build slot");
    } else if label.is_none()
        && let Some(holder) = builders.iter().find(|b| {
            b.platform == chosen.platform && b.state == "active" && !b.ready() && holds(b)
        })
    {
        why.push_str(&format!("; slot holder {} cannot start now", holder.label));
    }
    why
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SdkNeeds {
    pub hard: BTreeSet<String>,
    pub soft: BTreeSet<String>,
}

impl SdkNeeds {
    /// Every key the job may need.
    pub fn all(&self) -> BTreeSet<String> {
        self.hard.union(&self.soft).cloned().collect()
    }
}
/// Whether `b` advertises every key of `needs`; `None` for a builder that does not report
/// its keys.
pub fn serves(b: &BuilderRecord, needs: &BTreeSet<String>) -> Option<bool> {
    b.sdks
        .as_ref()
        .map(|have| needs.difference(have).all(|key| b.provisions.contains(key)))
}

/// [`choose`] among the builders that can serve `needs` (hgl-ai#1690): those advertising
/// every key first, then those advertising the hard keys, then those that report no keys.
/// Without a `label`, one advertising the hard keys that can start now comes before one
/// with every key that cannot (hgl-ai#1928).
/// `Err` refuses the job, naming the missing hard keys, when every builder [`choose`] could
/// take advertises lacking one.
pub fn choose_serving(
    builders: &[BuilderRecord],
    platform: Platform,
    label: Option<&str>,
    change: Option<&ChangeSlot>,
    needs: &SdkNeeds,
) -> Result<Option<BuilderRecord>, String> {
    let all = needs.all();
    if all.is_empty() {
        return Ok(choose(builders, platform, label, change));
    }
    let tiers: [&dyn Fn(&BuilderRecord) -> bool; 3] = [
        &|b| serves(b, &all) == Some(true),
        &|b| serves(b, &needs.hard) == Some(true),
        &|b| b.sdks.is_none(),
    ];
    if label.is_none() {
        for tier in &tiers[..2] {
            let c: Vec<_> = builders
                .iter()
                .filter(|b| b.ready() && tier(b))
                .cloned()
                .collect();
            if let Some(b) = choose(&c, platform, None, change) {
                return Ok(Some(b));
            }
        }
    }
    let mut draining = None;
    for tier in tiers {
        let c: Vec<_> = builders.iter().filter(|b| tier(b)).cloned().collect();
        if let Some(b) = choose(&c, platform, label, change) {
            if b.state != "draining" {
                return Ok(Some(b));
            }
            draining.get_or_insert(b);
        }
    }
    if draining.is_some() {
        return Ok(draining);
    }
    if choose(builders, platform, label, change).is_none() {
        return Ok(None);
    }
    Err(sdk_refusal(builders, platform, label, &needs.hard))
}

/// Why no builder of `platform` (or `label`) can take a job needing `needs`.
fn sdk_refusal(
    builders: &[BuilderRecord],
    platform: Platform,
    label: Option<&str>,
    needs: &BTreeSet<String>,
) -> String {
    let lacking: Vec<String> = builders
        .iter()
        .filter(|b| b.platform == platform && b.state != "retired")
        .filter(|b| label.is_none_or(|l| b.label == l))
        .filter_map(|b| {
            let have = b.sdks.as_ref()?;
            let missing: Vec<_> = needs
                .difference(have)
                .filter(|n| !b.provisions.contains(*n))
                .map(|n| format!("sdk:{n}"))
                .collect();
            (!missing.is_empty()).then(|| format!("{} lacks {}", b.label, missing.join(", ")))
        })
        .collect();
    let needs: Vec<_> = needs.iter().map(|n| format!("sdk:{n}")).collect();
    format!(
        "no {platform} builder{} advertises {} in [builder.sdk] ({})",
        label.map(|l| format!(" {l}")).unwrap_or_default(),
        needs.join(", "),
        lacking.join("; ")
    )
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_provisioner_can_take_a_cold_job() {
        let mut b = builder("cold", 0, Some(&[]));
        let needs = SdkNeeds {
            hard: ["hgraph-sdks".into(), "hgraph-deps".into()].into(),
            soft: Default::default(),
        };
        b.provisions = needs.hard.clone();
        assert_eq!(
            choose_serving(&[b], Platform::Macos, None, None, &needs)
                .unwrap()
                .unwrap()
                .label,
            "cold"
        );
    }

    fn builder(label: &str, busy: u32, sdks: Option<&[&str]>) -> BuilderRecord {
        let mut b: BuilderRecord = serde_json::from_value(serde_json::json!({
            "label": label,
            "inbox": format!("builder-{label}"),
            "platform": "macos",
            "executor": "local",
            "reachable": true,
            "state": "active",
            "slots": 4,
            "busy": busy,
            "updated_at": "20261211T000000Z"
        }))
        .unwrap();
        b.sdks = sdks.map(|keys| keys.iter().map(|k| k.to_string()).collect());
        b
    }
    fn keys(k: &[&str]) -> BTreeSet<String> {
        k.iter().map(|k| k.to_string()).collect()
    }

    fn needs(hard: &[&str], soft: &[&str]) -> SdkNeeds {
        SdkNeeds {
            hard: keys(hard),
            soft: keys(soft),
        }
    }
    #[test]
    fn placement_prefers_a_builder_that_advertises_the_keys() {
        let n = needs(&["hgraph-sdks"], &[]);
        let worker_a = builder("worker_a", 0, Some(&["other"]));
        let worker_b = builder("worker_b", 3, Some(&["hgraph-sdks"]));
        let legacy = builder("legacy", 0, None);
        let all = [worker_a.clone(), worker_b.clone(), legacy.clone()];
        let pick = |bs: &[BuilderRecord], n: &SdkNeeds| {
            choose_serving(bs, Platform::Macos, None, None, n).map(|b| b.map(|b| b.label))
        };
        assert_eq!(pick(&all, &n), Ok(Some("worker_b".into())));
        assert_eq!(
            pick(&[worker_a.clone(), legacy.clone()], &n),
            Ok(Some("legacy".into()))
        );
        // Without a requirement, the least busy wins as before.
        assert_eq!(pick(&all, &SdkNeeds::default()), Ok(Some("legacy".into())));
        assert_eq!(pick(&[], &n), Ok(None));
    }

    /// hgl-ai#1928: the full holder of the change's slot loses to a peer that can start
    /// now; with every builder full the job queues on the holder; a free peer without a
    /// needed SDK is no peer.
    #[test]
    fn a_builder_that_can_start_now_comes_before_the_warm_slot() {
        let slot = ChangeSlot {
            repo: "demo".into(),
            change: "pr/7".into(),
        };
        let n = needs(&["a"], &[]);
        let mut holder = builder("holder", 4, Some(&["a"]));
        holder.change_slots.push(slot.clone());
        let peer = builder("peer", 1, Some(&["a"]));
        let lacking = builder("lacking", 0, Some(&[]));
        let pick = |bs: &[BuilderRecord]| {
            let b = choose_serving(bs, Platform::Macos, None, Some(&slot), &n)
                .unwrap()
                .unwrap();
            let why = why(bs, &b, None, Some(&slot));
            (b.label, why)
        };
        assert_eq!(
            pick(&[holder.clone(), peer.clone()]),
            (
                "peer".into(),
                "free capacity, load 1/4; slot holder holder cannot start now".into()
            )
        );
        let mut full = peer;
        full.busy = 4;
        let queued = (
            "holder".into(),
            "queue fallback, no eligible builder can start now, load 4/4; \
             holds the change's build slot"
                .into(),
        );
        assert_eq!(pick(&[holder.clone(), full]), queued);
        assert_eq!(pick(&[holder.clone(), lacking]), queued);
        assert_eq!(
            why(&[], &holder, Some("holder"), None),
            "explicit choice, load 4/4"
        );
    }

    /// hgl-ai#1928: a builder lacking only a soft key that can start now comes before a
    /// full one with every key.
    #[test]
    fn a_soft_key_does_not_queue_behind_a_full_builder() {
        let soft = needs(&[], &["hgraph-sdks"]);
        let free = builder("worker_a", 0, Some(&[]));
        let full = builder("worker_b", 4, Some(&["hgraph-sdks"]));
        let chosen = choose_serving(&[full, free], Platform::Macos, None, None, &soft);
        assert_eq!(chosen.unwrap().unwrap().label, "worker_a");
    }

    #[test]
    fn a_drain_queues_only_when_no_active_lane_can_serve_the_request() {
        let mut lane = builder("waiting", 0, Some(&["a", "b"]));
        lane.state = "draining".into();
        let active = builder("busy", 4, Some(&["a"]));
        let pick = |bs: &[BuilderRecord], n: &SdkNeeds| {
            choose_serving(bs, Platform::Macos, None, None, n).map(|b| b.map(|b| b.label))
        };
        let both = [lane.clone(), active];
        assert_eq!(pick(&both, &needs(&["a"], &["b"])), Ok(Some("busy".into())));
        assert_eq!(pick(&both, &needs(&["b"], &[])), Ok(Some("waiting".into())));
        assert_eq!(
            why(&both, &both[0], None, None),
            "queue fallback, no active builder can serve it and this one is draining, load 0/4"
        );
        assert!(pick(&both, &needs(&["c"], &[])).is_err());
        let plain = SdkNeeds::default();
        assert_eq!(pick(&both, &plain), Ok(Some("busy".into())));
        assert_eq!(pick(&both[..1], &plain), Ok(Some("waiting".into())));
        lane.image_digest = Some("comparison".into());
        assert_eq!(pick(&[lane.clone()], &plain), Ok(None));
        lane.image_digest = None;
        lane.state = "retired".into();
        assert_eq!(pick(&[lane], &plain), Ok(None));
    }

    /// hgl-ai#1690 r25: soft keys never refuse a job; a builder that has them is preferred.
    #[test]
    fn soft_keys_prefer_but_never_refuse() {
        let soft = needs(&[], &["hgraph-sdks"]);
        let worker_a = builder("worker_a", 0, Some(&[]));
        let worker_b = builder("worker_b", 3, Some(&["hgraph-sdks"]));
        let pick = |bs: &[BuilderRecord]| {
            choose_serving(bs, Platform::Macos, None, None, &soft).map(|b| b.map(|b| b.label))
        };
        assert_eq!(
            pick(&[worker_a.clone(), worker_b]),
            Ok(Some("worker_b".into()))
        );
        assert_eq!(pick(&[worker_a]), Ok(Some("worker_a".into())));
    }

    /// hgl-ai#1690: with no builder advertising a hard key, the job is refused at submit
    /// time, naming the key and each builder that lacks it.
    #[test]
    fn a_missing_key_is_refused_at_submit() {
        let n = needs(&["hgraph-sdks"], &["runtime"]);
        let worker_a = builder("worker_a", 0, Some(&[]));
        let worker_b = builder("worker_b", 0, Some(&["hgraph-sdks"]));
        let why = choose_serving(
            std::slice::from_ref(&worker_a),
            Platform::Macos,
            None,
            None,
            &n,
        )
        .unwrap_err();
        assert_eq!(
            why,
            "no macos builder advertises sdk:hgraph-sdks in [builder.sdk] (worker_a lacks sdk:hgraph-sdks)"
        );
        // A named builder that lacks it is refused even when another has it.
        let why = choose_serving(
            &[worker_a, worker_b],
            Platform::Macos,
            Some("worker_a"),
            None,
            &n,
        )
        .unwrap_err();
        assert!(
            why.starts_with("no macos builder worker_a advertises"),
            "{why}"
        );
    }
}
