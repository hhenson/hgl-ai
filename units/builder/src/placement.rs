//! v2 placement policy, shared by request routing and landed artifacts.
pub mod sdk;
#[cfg(test)]
mod sdk_tests;

use crate::build::Platform;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangeSlot {
    pub repo: String,
    pub change: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BuilderRecord {
    pub label: String,
    pub platform: Platform,
    #[serde(default)]
    pub arch: Option<String>,
    pub executor: String,
    #[serde(default)]
    pub toolchains: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub missing_toolchains: BTreeSet<String>,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub running_version: String,
    pub recipe_schema: Option<u32>,
    pub state: String,
    pub reachable: bool,
    pub busy: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub load: Option<f64>,
    pub slots: u32,
    pub image_digest: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sdks: Option<BTreeSet<String>>,
    pub hgraph_sdk_tags: Option<BTreeSet<String>>,
    #[serde(default)]
    pub measurement_jobs: bool,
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
    // Nonnegative loads have the same order as their bit patterns.
    pub(super) fn load_key(&self) -> u64 {
        self.load.map_or(u64::MAX, f64::to_bits)
    }

    pub fn ready(&self) -> bool {
        self.power.awake()
            && self.state == "active"
            && self.reachable
            && !self.takeover_pending
            && self.busy < self.slots
    }
}
/// A named builder, or a ready builder by load. Cache affinity breaks ties.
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
            !b.reachable,
            b.load_key(),
            !change.is_some_and(|slot| b.change_slots.contains(slot)),
            u64::from(b.busy) * 1000 / u64::from(b.slots.max(1)),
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
/// the hard keys and ready now by load, with soft keys breaking ties. In the queue,
/// prefer every key, then the hard keys, then those that report no keys.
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
        let mut ready: Vec<_> = builders
            .iter()
            .filter(|b| b.platform == platform && b.ready() && tiers[1](b))
            .cloned()
            .collect();
        if let Some(load) = ready.iter().map(BuilderRecord::load_key).min() {
            ready.retain(|b| b.load_key() == load);
            if ready.iter().any(tiers[0]) {
                ready.retain(tiers[0]);
            }
            return Ok(choose(&ready, platform, None, change));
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
impl ChangeSlot {
    /// The slot a job of `repo` at `head` for pull request `issue` (0 for none) builds in.
    pub fn of(repo: &str, issue: u64, head: &str) -> Self {
        Self {
            repo: repo.to_string(),
            change: change_key(issue, head),
        }
    }
}
/// The change a job builds, which names its build slot: `pr/<n>` for a pull request,
/// otherwise `head/<sha>`, the head being its own change.
pub fn change_key(issue: u64, head: &str) -> String {
    if issue > 0 {
        format!("pr/{issue}")
    } else {
        format!("head/{head}")
    }
}
impl Power {
    pub fn grace_until(self) -> Option<i64> {
        match self {
            Self::Awake => None,
            Self::Sleeping { grace_until, .. } | Self::PresumedAsleep { grace_until, .. } => {
                Some(grace_until)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn free_slots_come_before_load_and_load_before_a_warm_checkout() {
        let mut rows = [builder("warm", 0, None), builder("cool", 1, None)];
        let change = ChangeSlot::of("demo", 1, "");
        rows[0].change_slots.push(change.clone());
        rows[0].load = Some(999.0);
        rows[1].load = Some(12.5);
        let pick = |rows: &[BuilderRecord]| {
            choose(rows, Platform::Macos, None, Some(&change))
                .unwrap()
                .label
        };
        assert_eq!(pick(&rows), "cool");
        rows[1].busy = rows[1].slots;
        assert_eq!(pick(&rows), "warm");
        rows[0].load = None;
        assert_eq!(pick(&rows), "warm");
    }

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

    pub(super) fn builder(label: &str, busy: u32, sdks: Option<&[&str]>) -> BuilderRecord {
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
    pub(super) fn keys(k: &[&str]) -> BTreeSet<String> {
        k.iter().map(|k| k.to_string()).collect()
    }

    pub(super) fn needs(hard: &[&str], soft: &[&str]) -> SdkNeeds {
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
            pick(&[worker_a.clone(), worker_b.clone()]),
            Ok(Some("worker_b".into()))
        );
        let mut measured = [worker_a.clone(), worker_b];
        measured[0].load = Some(0.5);
        measured[1].load = Some(2.0);
        assert_eq!(pick(&measured), Ok(Some("worker_a".into())));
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
#[cfg(test)]
mod cli_tests {
    use super::*;
    fn rec(label: &str, platform: Platform, reachable: bool, busy: u32) -> BuilderRecord {
        serde_json::from_value(serde_json::json!({
            "label":label,"platform":platform,"reachable":reachable,"busy":busy,
            "slots":1,"executor":"local","state":"active"
        }))
        .unwrap()
    }
    #[test]
    fn sleeping_builders_are_excluded_even_by_label() {
        let mut b = rec("b", Platform::Linux, true, 0);
        for p in [
            Power::Sleeping {
                since: 1,
                grace_until: 3,
            },
            Power::PresumedAsleep {
                since: 1,
                grace_until: 3,
            },
        ] {
            b.power = p;
            assert!(!b.ready());
            for label in [Some("b"), None] {
                assert!(choose(std::slice::from_ref(&b), Platform::Linux, label, None).is_none());
            }
        }
    }
    #[test]
    fn chooses_a_ready_builder() {
        let b = vec![
            rec("a", Platform::Linux, true, 1),
            rec("b", Platform::Linux, true, 0),
            rec("c", Platform::Windows, false, 0),
            rec("d", Platform::Linux, false, 0),
        ];
        assert_eq!(choose(&b, Platform::Linux, None, None).unwrap().label, "b");
        assert_eq!(
            choose(&b, Platform::Linux, Some("d"), None).unwrap().label,
            "d"
        );
        assert_eq!(
            choose(&b, Platform::Windows, None, None).unwrap().label,
            "c",
            "an unreachable one holds the job"
        );
        assert!(choose(&b, Platform::Macos, None, None).is_none());
        let mut comparison = b[0].clone();
        comparison.state = "comparison".into();
        comparison.executor = "container".into();
        assert!(
            choose(
                std::slice::from_ref(&comparison),
                Platform::Linux,
                None,
                None
            )
            .is_none()
        );
        assert_eq!(
            choose(&[comparison], Platform::Linux, Some("a"), None)
                .unwrap()
                .executor,
            "container"
        );
        let mut r = b.clone();
        r[1].state = "draining".into();
        assert_eq!(choose(&r, Platform::Linux, None, None).unwrap().label, "a");
    }

    /// hgl-ai#1065: a job goes to the ready builder that holds its change's slot, however
    /// busy, before a less busy one; with no ready holder, to the usual choice (cold).
    #[test]
    fn chooses_the_builder_holding_the_change_slot() {
        let mut b = vec![
            rec("a", Platform::Linux, true, 0),
            rec("b", Platform::Linux, true, 1),
        ];
        b[1].slots = 4;
        let slot = ChangeSlot::of("demo", 12, &"a".repeat(40));
        b[1].change_slots.push(slot.clone());
        assert_eq!(choose(&b, Platform::Linux, None, None).unwrap().label, "a");
        assert_eq!(
            choose(&b, Platform::Linux, None, Some(&slot))
                .unwrap()
                .label,
            "b"
        );
        let other = ChangeSlot::of("demo", 13, &"a".repeat(40));
        assert_eq!(
            choose(&b, Platform::Linux, None, Some(&other))
                .unwrap()
                .label,
            "a",
            "no builder holds it: the least busy, cold"
        );
        let elsewhere = ChangeSlot::of("tool", 12, &"a".repeat(40));
        assert_eq!(
            choose(&b, Platform::Linux, None, Some(&elsewhere))
                .unwrap()
                .label,
            "a"
        );
        b[1].busy = 4;
        assert_eq!(
            choose(&b, Platform::Linux, None, Some(&slot))
                .unwrap()
                .label,
            "a",
            "the holder is full: a ready one, cold"
        );
        b[0].busy = 1;
        assert_eq!(choose(&b, Platform::Linux, None, None).unwrap().label, "a");
        assert_eq!(
            choose(&b, Platform::Linux, None, Some(&slot))
                .unwrap()
                .label,
            "b",
            "none ready: the job waits for the holder"
        );
    }

    /// hgl-ai#1712: a remote lane taking the remote over from the outgoing builder of a
    /// handover is reachable with a slot free, yet starts nothing until its adopted builds
    /// end. A warm job goes to an idle builder of the platform instead; with none, it
    /// queues on that lane.
    #[test]
    fn a_pending_remote_takeover_is_a_fallback_not_a_ready_builder() {
        let slot = ChangeSlot::of("demo", 12, &"a".repeat(40));
        let mut promoting = rec("remote-a", Platform::Windows, true, 1);
        promoting.slots = 2;
        promoting.takeover_pending = true;
        promoting.change_slots.push(slot.clone());
        let idle = rec("remote-b", Platform::Windows, true, 0);
        assert!(!promoting.ready());
        assert!(idle.ready());
        let both = vec![promoting.clone(), idle];
        for change in [Some(&slot), None] {
            assert_eq!(
                choose(&both, Platform::Windows, None, change)
                    .unwrap()
                    .label,
                "remote-b",
                "{change:?}"
            );
        }
        assert_eq!(
            choose(
                std::slice::from_ref(&promoting),
                Platform::Windows,
                None,
                Some(&slot)
            )
            .unwrap()
            .label,
            "remote-a",
            "the only one of the platform: the job waits for it"
        );
        promoting.takeover_pending = false;
        assert_eq!(
            choose(
                &[promoting, rec("remote-b", Platform::Windows, true, 0)],
                Platform::Windows,
                None,
                Some(&slot)
            )
            .unwrap()
            .label,
            "remote-a",
            "promoted: the slot holder builds it warm"
        );
    }
}
