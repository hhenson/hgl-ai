//! Pure host placement from offers, live host settings and rank (`design/v3/hosts.md`, "Which host").

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::clock::Time;

use super::offer::{Kind, Offer, Takes};
use super::rank::{Rank, rank_with_gates};
use super::settings::Hosts;
use super::{Asked, Class};

/// What an ask needs from a host (or a build+test pair on one host).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Need {
    pub kind: Kind,
    pub platform: Option<String>,
    pub arch: Option<String>,
    pub repo: String,
    pub tools: BTreeSet<String>,
    pub sdks: BTreeSet<String>,
    pub pin: Option<String>,
    pub near: Option<String>,
    pub asked: Asked,
}

/// The chosen host, why it won, and how many asks are ahead of this ask there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Choice {
    pub host: String,
    pub why: String,
    pub ahead: usize,
}

/// Why no host could be chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoHost {
    Nobody { why: Vec<(String, String)> },
    Away { host: String, why: String },
}

/// Whether `offer` statically fits `need` under live host settings `s`:
/// kind, pinned host, platform, architecture, tools, SDKs and repository.
pub fn fits(need: &Need, offer: &Offer, s: &Hosts) -> Result<(), String> {
    fits_for_kind(need, need.kind, offer, s)
}

/// Choose one host for `need` among `offers` under live settings `s` at `now`.
pub fn place(need: &Need, offers: &[Offer], s: &Hosts, now: Time) -> Result<Choice, NoHost> {
    let by_host = index_offers(offers, need.kind);
    let mut all_hosts: BTreeSet<&str> = by_host.keys().copied().collect();
    if let Some(pin) = &need.pin {
        all_hosts.insert(pin.as_str());
    }

    let mut candidates = Vec::new();
    let mut reasons = Vec::new();
    let mut away = Vec::new();

    for host in all_hosts {
        let offer = by_host.get(host).copied();
        let check = match offer {
            Some(o) => check_offer(need, need.kind, o, s, now),
            None => check_missing(need, host, need.kind, s),
        };
        match check {
            Check::Candidate => {
                let offer = offer.expect("candidate has offer");
                let ahead = asks_ahead(&need.asked, offer, s, now);
                let free = has_free_place(offer, ahead);
                let ratio = (ahead as u128, u128::from(offer.places));
                let near = need.near.as_deref() == Some(host);
                candidates.push(Candidate {
                    host: host.to_owned(),
                    free,
                    ratio,
                    ahead,
                    near,
                });
            }
            Check::Away(why) => {
                reasons.push((host.to_owned(), why.clone()));
                away.push((host.to_owned(), why));
            }
            Check::Ineligible(why) => {
                reasons.push((host.to_owned(), why));
            }
        }
    }

    if let Some(choice) = pick_best(candidates, need.pin.is_some(), false) {
        return Ok(choice);
    }

    if away.len() == 1 {
        let (host, why) = away.pop().expect("len == 1");
        return Err(NoHost::Away { host, why });
    }

    Err(NoHost::Nobody { why: reasons })
}

/// Choose one host that serves both build and test for a Ready `need` at `now`.
///
/// Both halves must be candidates. A place is free iff both halves have one, and the half
/// with more asks ahead per place counts.
pub fn pair(
    need: &Need,
    build: &[Offer],
    test: &[Offer],
    s: &Hosts,
    now: Time,
) -> Result<Choice, NoHost> {
    let build_by_host = index_offers(build, Kind::Build);
    let test_by_host = index_offers(test, Kind::Test);
    let mut all_hosts: BTreeSet<&str> = BTreeSet::new();
    all_hosts.extend(build_by_host.keys().copied());
    all_hosts.extend(test_by_host.keys().copied());
    if let Some(pin) = &need.pin {
        all_hosts.insert(pin.as_str());
    }

    let mut candidates = Vec::new();
    let mut reasons = Vec::new();
    let mut away = Vec::new();

    for host in all_hosts {
        let b = build_by_host.get(host).copied();
        let t = test_by_host.get(host).copied();
        let is_pinned = need.pin.as_deref() == Some(host);

        let check_half = |offer: Option<&Offer>, kind: Kind| match offer {
            Some(o) => check_offer(need, kind, o, s, now),
            None if is_pinned => check_missing(need, host, kind, s),
            None => Check::Ineligible("no offer".into()),
        };

        let b_check = check_half(b, Kind::Build);
        let t_check = check_half(t, Kind::Test);

        match (b_check, t_check) {
            (Check::Candidate, Check::Candidate) => {
                let b_offer = b.expect("candidate has offer");
                let t_offer = t.expect("candidate has offer");
                let b_ahead = asks_ahead(&need.asked, b_offer, s, now);
                let t_ahead = asks_ahead(&need.asked, t_offer, s, now);
                let b_free = has_free_place(b_offer, b_ahead);
                let t_free = has_free_place(t_offer, t_ahead);
                let b_ratio = (b_ahead as u128, u128::from(b_offer.places));
                let t_ratio = (t_ahead as u128, u128::from(t_offer.places));
                let (ratio, ahead) = match ratio_cmp(b_ratio, t_ratio) {
                    Ordering::Greater => (b_ratio, b_ahead),
                    Ordering::Less => (t_ratio, t_ahead),
                    Ordering::Equal => (b_ratio, b_ahead.max(t_ahead)),
                };
                let near = need.near.as_deref() == Some(host);
                candidates.push(Candidate {
                    host: host.to_owned(),
                    free: b_free && t_free,
                    ratio,
                    ahead,
                    near,
                });
            }
            (Check::Away(bw), Check::Away(tw)) => {
                let why = format!("builder: {bw}; tester: {tw}");
                reasons.push((host.to_owned(), why.clone()));
                away.push((host.to_owned(), why));
            }
            (Check::Away(bw), Check::Candidate) => {
                let why = format!("builder: {bw}");
                reasons.push((host.to_owned(), why.clone()));
                away.push((host.to_owned(), why));
            }
            (Check::Candidate, Check::Away(tw)) => {
                let why = format!("tester: {tw}");
                reasons.push((host.to_owned(), why.clone()));
                away.push((host.to_owned(), why));
            }
            (b_res, t_res) => {
                reasons.push((host.to_owned(), combine_reasons(b_res, t_res)));
            }
        }
    }

    if let Some(choice) = pick_best(candidates, need.pin.is_some(), true) {
        return Ok(choice);
    }

    if away.len() == 1 {
        let (host, why) = away.pop().expect("len == 1");
        return Err(NoHost::Away { host, why });
    }

    Err(NoHost::Nobody { why: reasons })
}

struct Candidate {
    host: String,
    free: bool,
    ratio: (u128, u128),
    ahead: usize,
    near: bool,
}

enum Check {
    Candidate,
    Away(String),
    Ineligible(String),
}

fn fits_for_kind(need: &Need, kind: Kind, offer: &Offer, s: &Hosts) -> Result<(), String> {
    if offer.kind != kind {
        return Err(format!(
            "kind {}, needs {}",
            kind_str(offer.kind),
            kind_str(kind)
        ));
    }
    if let Some(pin) = &need.pin
        && offer.host != *pin
    {
        return Err(format!("not pinned host {pin}"));
    }
    if let Some(platform) = &need.platform
        && offer.machine.platform != *platform
    {
        return Err(format!(
            "platform {}, needs {platform}",
            offer.machine.platform
        ));
    }
    if let Some(arch) = &need.arch
        && offer.machine.arch != *arch
    {
        return Err(format!("arch {}, needs {arch}", offer.machine.arch));
    }
    let missing_tools: Vec<&str> = need
        .tools
        .iter()
        .filter(|tool| !offer.tools.contains_key(tool.as_str()))
        .map(String::as_str)
        .collect();
    if !missing_tools.is_empty() {
        let word = if missing_tools.len() == 1 {
            "tool"
        } else {
            "tools"
        };
        return Err(format!("lacks {word}: {}", missing_tools.join(", ")));
    }
    let missing_sdks: Vec<&str> = need
        .sdks
        .iter()
        .filter(|sdk| !offer.sdks.contains(sdk.as_str()))
        .map(String::as_str)
        .collect();
    if !missing_sdks.is_empty() {
        let word = if missing_sdks.len() == 1 {
            "sdk"
        } else {
            "sdks"
        };
        return Err(format!("lacks {word}: {}", missing_sdks.join(", ")));
    }
    if !need.repo.is_empty() {
        if s.closed(&offer.host, &need.repo) {
            return Err(format!("closed to repo {}", need.repo));
        }
        if let Some(repos) = &offer.repos
            && !repos.contains(&need.repo)
        {
            return Err(format!("does not serve repo {}", need.repo));
        }
    }
    Ok(())
}

fn check_missing(need: &Need, host: &str, kind: Kind, s: &Hosts) -> Check {
    if !need.repo.is_empty() && s.closed(host, &need.repo) {
        return Check::Ineligible(format!("closed to repo {}", need.repo));
    }
    if s.places(host, kind) == 0 {
        return Check::Ineligible("closed: 0 places".into());
    }
    Check::Away("no offer".into())
}

fn check_offer(need: &Need, kind: Kind, offer: &Offer, s: &Hosts, now: Time) -> Check {
    if let Err(why) = fits_for_kind(need, kind, offer, s) {
        return Check::Ineligible(why);
    }
    if s.places(&offer.host, offer.kind) == 0 || offer.places == 0 {
        return Check::Ineligible("closed: 0 places".into());
    }
    if is_silent(offer, now) {
        return Check::Away("silent".into());
    }
    match &offer.takes {
        Takes::Yes => Check::Candidate,
        Takes::No { why } => Check::Away(why.clone()),
    }
}

fn combine_reasons(b: Check, t: Check) -> String {
    let mut parts = Vec::new();
    match b {
        Check::Candidate => {}
        Check::Away(w) | Check::Ineligible(w) => parts.push(format!("builder: {w}")),
    }
    match t {
        Check::Candidate => {}
        Check::Away(w) | Check::Ineligible(w) => parts.push(format!("tester: {w}")),
    }
    parts.join("; ")
}

fn index_offers<'a>(offers: &'a [Offer], preferred_kind: Kind) -> BTreeMap<&'a str, &'a Offer> {
    let mut by_host: BTreeMap<&'a str, &'a Offer> = BTreeMap::new();
    for offer in offers {
        match by_host.get(offer.host.as_str()) {
            None => {
                by_host.insert(offer.host.as_str(), offer);
            }
            Some(prev) => {
                let prev_matches = prev.kind == preferred_kind;
                let cur_matches = offer.kind == preferred_kind;
                if (cur_matches && !prev_matches)
                    || (cur_matches == prev_matches && offer.at >= prev.at)
                {
                    by_host.insert(offer.host.as_str(), offer);
                }
            }
        }
    }
    by_host
}

fn is_silent(offer: &Offer, now: Time) -> bool {
    let limit_secs =
        u64::from(offer.every_s).saturating_mul(u64::from(offer.silent_after_or_default()));
    now.signed_duration_since(offer.at)
        .to_std()
        .is_ok_and(|age| age > Duration::from_secs(limit_secs))
}

fn has_free_place(offer: &Offer, ahead: usize) -> bool {
    u128::from(offer.used) + (ahead as u128) < u128::from(offer.places)
}

fn asks_ahead(asked: &Asked, offer: &Offer, s: &Hosts, now: Time) -> usize {
    let listed_ahead = offer
        .waiting
        .iter()
        .filter(|w| w.id != asked.id && is_waiting_ahead(asked, w, offer, s, now))
        .count();
    let more = usize::try_from(offer.waiting_more).unwrap_or(usize::MAX);
    listed_ahead.saturating_add(more)
}

fn is_waiting_ahead(asked: &Asked, waiting: &Asked, offer: &Offer, s: &Hosts, now: Time) -> bool {
    match &offer.running_gates {
        Some(gates) => {
            let my_gates = gate_count(asked, gates);
            let w_gates = gate_count(waiting, gates);
            rank_with_gates(waiting, w_gates, s, now) <= rank_with_gates(asked, my_gates, s, now)
        }
        None => {
            let my_rank = rank_with_gates(asked, 0, s, now);
            let w_rank = rank_with_gates(waiting, 0, s, now);
            // When `running_gates` is absent (`None`, not 0) and places are in use, another
            // repository's gate or an unlisted non-gate (always 0 running gates) sharing the
            // same class and priority could have fewer running gates than `asked`.
            if offer.used > 0
                && asked.class() == Class::Gate
                && asked.repo.is_some()
                && (waiting.class() != Class::Gate || waiting.repo != asked.repo)
                && let (
                    Rank::Ordinary {
                        class: my_class,
                        ordinary: my_ord,
                        ..
                    },
                    Rank::Ordinary {
                        class: w_class,
                        ordinary: w_ord,
                        ..
                    },
                ) = (my_rank, w_rank)
                && my_class == w_class
                && my_ord == w_ord
            {
                return true;
            }
            w_rank <= my_rank
        }
    }
}

fn gate_count(asked: &Asked, gates: &BTreeMap<String, u32>) -> usize {
    if asked.class() != Class::Gate {
        return 0;
    }
    asked
        .repo
        .as_deref()
        .and_then(|repo| gates.get(repo))
        .copied()
        .map_or(0, |n| usize::try_from(n).unwrap_or(usize::MAX))
}

fn ratio_cmp((a_num, a_den): (u128, u128), (b_num, b_den): (u128, u128)) -> Ordering {
    (a_num * b_den).cmp(&(b_num * a_den))
}

fn pick_best(mut candidates: Vec<Candidate>, pinned: bool, is_pair: bool) -> Option<Choice> {
    if candidates.is_empty() {
        return None;
    }
    candidates.sort_unstable_by(|a, b| {
        b.free
            .cmp(&a.free)
            .then_with(|| ratio_cmp(a.ratio, b.ratio))
            .then_with(|| b.near.cmp(&a.near))
            .then_with(|| a.host.cmp(&b.host))
    });
    let why = match candidates.get(1) {
        None if pinned => "pinned host",
        None => "only candidate",
        Some(next) if candidates[0].free != next.free => {
            if is_pair {
                "free place for both build and test"
            } else {
                "free place"
            }
        }
        Some(next) if ratio_cmp(candidates[0].ratio, next.ratio).is_lt() => {
            "fewest asks ahead per place"
        }
        Some(next) if candidates[0].near != next.near => "author's host",
        Some(_) => "host name",
    };
    let best = candidates.swap_remove(0);
    Some(Choice {
        host: best.host,
        why: why.into(),
        ahead: best.ahead,
    })
}

const fn kind_str(kind: Kind) -> &'static str {
    match kind {
        Kind::Build => "build",
        Kind::Test => "test",
        Kind::Turn => "turn",
    }
}

#[cfg(test)]
mod tests {
    use chrono::Duration;
    use serde_json::json;

    use super::*;
    use crate::clock::parse_stamp;
    use crate::contract::Open;
    use crate::fleet::offer::Machine;

    fn now() -> Time {
        parse_stamp("20270101T120000Z").unwrap()
    }

    fn ask(id: &str, class: Class, priority: bool, repo: &str, waited_s: i64) -> Asked {
        Asked {
            id: id.into(),
            class: Open::Known(class),
            priority,
            repo: Some(repo.into()),
            asked_at: now() - Duration::seconds(waited_s),
        }
    }

    fn offer(host: &str, kind: Kind, platform: &str, places: u32, used: u32) -> Offer {
        Offer {
            host: host.into(),
            kind,
            at: now(),
            every_s: 10,
            silent_after: Some(3),
            machine: Machine {
                platform: platform.into(),
                arch: if platform == "macos" {
                    "aarch64".into()
                } else {
                    "x86_64".into()
                },
                cores: 16,
                memory_bytes: 64 * 1024 * 1024 * 1024,
            },
            memory_available_bytes: Some(32 * 1024 * 1024 * 1024),
            tools: BTreeMap::from([("cargo".into(), "1.92.0".into()), ("tar".into(), "".into())]),
            sdks: BTreeSet::from(["demo-sdk".into()]),
            repos: Some(BTreeSet::from(["demo".into()])),
            takes: Takes::Yes,
            places,
            used,
            running_gates: Some(BTreeMap::new()),
            waiting: Vec::new(),
            waiting_more: 0,
        }
    }

    fn need(kind: Kind, asked: Asked) -> Need {
        Need {
            kind,
            platform: None,
            arch: None,
            repo: "demo".into(),
            tools: BTreeSet::new(),
            sdks: BTreeSet::new(),
            pin: None,
            near: None,
            asked,
        }
    }

    fn hosts(v: serde_json::Value) -> Hosts {
        Hosts::read(&v).unwrap()
    }

    /// Restates `units/coordinator/src/ready_placement.rs:163-223` without platform weights.
    #[test]
    fn table_ready_placement_cases_without_weights() {
        let s = hosts(json!({"hosts": {}}));
        let ready = ask("r-new", Class::Ready, false, "demo", 0);
        let waiting_ready = |n: usize| -> Vec<Asked> {
            (0..n)
                .map(|i| {
                    ask(
                        &format!("w-{i}"),
                        Class::Ready,
                        false,
                        "demo",
                        10 + i as i64,
                    )
                })
                .collect()
        };

        // Case 1 (`a_full_mac_gets_no_more_while_linux_has_room`):
        // mac: build 0/4, test 3/3 + 5 waiting; linux: build 0/4, test 0/3 + 0 waiting; near = mac.
        let builds = vec![
            offer("mac", Kind::Build, "macos", 4, 0),
            offer("linux", Kind::Build, "linux", 4, 0),
        ];
        let mut mac_test = offer("mac", Kind::Test, "macos", 3, 3);
        mac_test.waiting = waiting_ready(5);
        let mut linux_test = offer("linux", Kind::Test, "linux", 3, 0);

        let mut req = need(Kind::Build, ready.clone());
        req.near = Some("mac".into());

        // 1a: platform = None -> linux wins (free place for both).
        let choice = pair(
            &req,
            &builds,
            &[mac_test.clone(), linux_test.clone()],
            &s,
            now(),
        )
        .unwrap();
        assert_eq!(choice.host, "linux");
        assert_eq!(choice.why, "free place for both build and test");
        assert_eq!(choice.ahead, 0);

        // 1b: platform = Some("macos") -> mac wins (only candidate).
        req.platform = Some("macos".into());
        let choice = pair(
            &req,
            &builds,
            &[mac_test.clone(), linux_test.clone()],
            &s,
            now(),
        )
        .unwrap();
        assert_eq!(choice.host, "mac");
        assert_eq!(choice.why, "only candidate");
        assert_eq!(choice.ahead, 5);

        // 1c: platform = None, linux test also full (3/3, 0 waiting) -> still chooses linux
        // (both full, 0/3 < 5/3).
        req.platform = None;
        linux_test.used = 3;
        let choice = pair(&req, &builds, &[mac_test, linux_test], &s, now()).unwrap();
        assert_eq!(choice.host, "linux");
        assert_eq!(choice.why, "fewest asks ahead per place");
        assert_eq!(choice.ahead, 0);

        // Case 2 (`queues_and_live_weights_change_the_choice`, without weights):
        // mac: build 0/4, test 0/3 + 1 waiting; linux: build 0/4, test 0/3 + 0 waiting; near = None.
        // No macOS weight can override fewer asks ahead per place.
        let mut mac_test_q = offer("mac", Kind::Test, "macos", 3, 0);
        mac_test_q.waiting = waiting_ready(1);
        mac_test_q.machine.cores = 128;
        mac_test_q.machine.memory_bytes = 512 * 1024 * 1024 * 1024;
        let linux_test_q = offer("linux", Kind::Test, "linux", 3, 0);
        let req_unpinned = need(Kind::Build, ready);
        let choice = pair(
            &req_unpinned,
            &builds,
            &[mac_test_q, linux_test_q],
            &s,
            now(),
        )
        .unwrap();
        assert_eq!(choice.host, "linux");
        assert_eq!(choice.why, "fewest asks ahead per place");
        assert_eq!(choice.ahead, 0);
    }

    #[test]
    fn table_fits_checks_all_static_and_policy_requirements() {
        let base_offer = offer("host-a", Kind::Build, "linux", 2, 0);
        let base_need = need(Kind::Build, ask("a1", Class::Ready, false, "demo", 0));
        let default_s = Hosts::default();
        let closed_s = hosts(json!({"hosts": {"closed": {"host-a": ["demo"]}}}));

        // Healthy baseline fits, including empty-version tool (`tar`) and unknown repos (`None`).
        let mut need_tar = base_need.clone();
        need_tar.tools = BTreeSet::from(["cargo".into(), "tar".into()]);
        need_tar.sdks = BTreeSet::from(["demo-sdk".into()]);
        need_tar.platform = Some("linux".into());
        need_tar.arch = Some("x86_64".into());
        need_tar.pin = Some("host-a".into());
        assert_eq!(fits(&need_tar, &base_offer, &default_s), Ok(()));

        let mut unknown_repos = base_offer.clone();
        unknown_repos.repos = None;
        assert_eq!(fits(&base_need, &unknown_repos, &default_s), Ok(()));
        // Live closure still blocks even when `offer.repos` is `None`.
        assert!(fits(&base_need, &unknown_repos, &closed_s).is_err());

        // Work with no repo skips repo checks even on a host with `repos: Some(empty)`.
        let mut empty_repos = base_offer.clone();
        empty_repos.repos = Some(BTreeSet::new());
        let mut no_repo_need = base_need.clone();
        no_repo_need.repo = String::new();
        assert_eq!(fits(&no_repo_need, &empty_repos, &closed_s), Ok(()));

        // Table of rejection reasons.
        let mut wrong_kind = base_need.clone();
        wrong_kind.kind = Kind::Test;

        let mut wrong_pin = base_need.clone();
        wrong_pin.pin = Some("host-b".into());

        let mut wrong_platform = base_need.clone();
        wrong_platform.platform = Some("macos".into());

        let mut wrong_arch = base_need.clone();
        wrong_arch.arch = Some("aarch64".into());

        let mut missing_tool = base_need.clone();
        missing_tool.tools = BTreeSet::from(["cmake".into()]);

        let mut missing_sdk = base_need.clone();
        missing_sdk.sdks = BTreeSet::from(["other-sdk".into()]);

        let mut unserved_repo = base_need.clone();
        unserved_repo.repo = "other".into();

        let bad_cases: &[(&str, &Need, &Offer, &Hosts, &str)] = &[
            ("wrong kind", &wrong_kind, &base_offer, &default_s, "kind"),
            ("wrong pin", &wrong_pin, &base_offer, &default_s, "pinned"),
            (
                "wrong platform",
                &wrong_platform,
                &base_offer,
                &default_s,
                "platform",
            ),
            ("wrong arch", &wrong_arch, &base_offer, &default_s, "arch"),
            (
                "missing tool",
                &missing_tool,
                &base_offer,
                &default_s,
                "cmake",
            ),
            (
                "missing sdk",
                &missing_sdk,
                &base_offer,
                &default_s,
                "other-sdk",
            ),
            (
                "closed by rules",
                &base_need,
                &base_offer,
                &closed_s,
                "closed to repo demo",
            ),
            (
                "unserved repo",
                &unserved_repo,
                &base_offer,
                &default_s,
                "does not serve repo other",
            ),
            (
                "empty repos list",
                &base_need,
                &empty_repos,
                &default_s,
                "does not serve repo demo",
            ),
        ];

        for (label, n, o, s, expected_substr) in bad_cases {
            let err = fits(n, o, s).unwrap_err();
            assert!(
                err.contains(expected_substr),
                "{label}: expected `{expected_substr}` in `{err}`"
            );
        }
    }

    #[test]
    fn table_place_tie_breakers_and_rank_aware_ahead_counting() {
        let s = hosts(json!({"hosts": {}}));

        // 1. Free place beats full even when full host is `near` and has an earlier name.
        let mut a = offer("host-a", Kind::Build, "linux", 2, 2);
        let b = offer("host-b", Kind::Build, "linux", 2, 1);
        let mut req = need(Kind::Build, ask("me", Class::Ready, false, "demo", 0));
        req.near = Some("host-a".into());
        let c = place(&req, &[a.clone(), b.clone()], &s, now()).unwrap();
        assert_eq!(
            (c.host.as_str(), c.why.as_str(), c.ahead),
            ("host-b", "free place", 0)
        );

        // 2. When both full, fewest asks ahead per place wins (exact rational: 1/3 < 1/2).
        a.places = 2;
        a.used = 2;
        a.waiting = vec![ask("w1", Class::Gate, false, "demo", 5)];
        let mut b_full = offer("host-b", Kind::Build, "linux", 3, 3);
        b_full.waiting = vec![ask("w2", Class::Gate, false, "demo", 5)];
        let c = place(&req, &[a.clone(), b_full], &s, now()).unwrap();
        assert_eq!(
            (c.host.as_str(), c.why.as_str(), c.ahead),
            ("host-b", "fewest asks ahead per place", 1)
        );

        // 3. Equal ratio (2/4 == 1/2) breaks tie by `near`, then by host name.
        let mut big = offer("host-z", Kind::Build, "linux", 4, 4);
        big.waiting = vec![
            ask("w1", Class::Gate, false, "demo", 5),
            ask("w2", Class::Gate, false, "demo", 4),
        ];
        req.near = Some("host-z".into());
        let c = place(&req, &[a.clone(), big.clone()], &s, now()).unwrap();
        assert_eq!(
            (c.host.as_str(), c.why.as_str(), c.ahead),
            ("host-z", "author's host", 2)
        );

        req.near = None;
        let c = place(&req, &[big, a], &s, now()).unwrap();
        assert_eq!(
            (c.host.as_str(), c.why.as_str(), c.ahead),
            ("host-a", "host name", 1)
        );

        // 4. Lower-ranked asks do NOT count as ahead; `waiting_more` ALWAYS counts as ahead;
        //    the sequence of `waiting` counts for nothing.
        let mut host_a = offer("host-a", Kind::Build, "linux", 2, 2);
        host_a.waiting = vec![
            ask("it-1", Class::Iterate, false, "demo", 60),
            ask("it-2", Class::Iterate, false, "demo", 30),
            ask("art-1", Class::Artifact, false, "demo", 10),
        ];
        let mut host_b = offer("host-b", Kind::Build, "linux", 2, 2);
        host_b.waiting = vec![ask("g-1", Class::Gate, false, "demo", 1)];
        let c = place(&req, &[host_a.clone(), host_b.clone()], &s, now()).unwrap();
        assert_eq!((c.host.as_str(), c.ahead), ("host-a", 0));

        // Adding `waiting_more: 2` on host-a puts 2 unknown asks ahead of `req` (2/2 > 1/2).
        host_a.waiting_more = 2;
        let c = place(&req, &[host_a.clone(), host_b.clone()], &s, now()).unwrap();
        assert_eq!((c.host.as_str(), c.ahead), ("host-b", 1));

        // Reversing `waiting` produces the exact same result.
        let mut host_c = offer("host-c", Kind::Build, "linux", 2, 2);
        host_c.waiting = vec![
            ask("art-1", Class::Artifact, false, "demo", 10),
            ask("g-1", Class::Gate, false, "demo", 5),
            ask("aged-it", Class::Iterate, false, "demo", 20 * 60),
        ];
        let mut host_c_rev = host_c.clone();
        host_c_rev.waiting.reverse();
        assert_eq!(
            asks_ahead(&req.asked, &host_c, &s, now()),
            asks_ahead(&req.asked, &host_c_rev, &s, now())
        );
        assert_eq!(asks_ahead(&req.asked, &host_c, &s, now()), 2);
    }

    #[test]
    fn running_gates_known_vs_unknown_affects_gate_asks_ahead() {
        let s = hosts(json!({"hosts": {}}));
        let my_gate = ask("g-me", Class::Gate, false, "alpha", 60);
        let req = need(Kind::Build, my_gate);

        // Waiting gate in repo "beta" was asked LATER than `my_gate`.
        let later_beta = ask("g-beta", Class::Gate, false, "beta", 10);

        // Known: alpha has 1 running gate, beta has 0 -> beta goes ahead of alpha!
        let mut known_busy = offer("host-a", Kind::Build, "linux", 2, 2);
        known_busy.running_gates = Some(BTreeMap::from([("alpha".into(), 1)]));
        known_busy.waiting = vec![later_beta.clone()];
        assert_eq!(asks_ahead(&req.asked, &known_busy, &s, now()), 1);

        // Known: 0 running gates in both repos -> earlier asked_at (alpha) goes first!
        let mut known_empty = offer("host-b", Kind::Build, "linux", 2, 2);
        known_empty.running_gates = Some(BTreeMap::new());
        known_empty.waiting = vec![later_beta.clone()];
        assert_eq!(asks_ahead(&req.asked, &known_empty, &s, now()), 0);

        // Unknown (`running_gates: None`) with `used > 0`: conservative -> beta counts as ahead!
        let mut unknown_busy = offer("host-c", Kind::Build, "linux", 2, 2);
        unknown_busy.running_gates = None;
        unknown_busy.waiting = vec![later_beta.clone()];
        assert_eq!(asks_ahead(&req.asked, &unknown_busy, &s, now()), 1);

        // Unknown (`running_gates: None`) with `used == 0`: no gates can be running -> 0 ahead!
        let mut unknown_idle = offer("host-d", Kind::Build, "linux", 2, 0);
        unknown_idle.running_gates = None;
        unknown_idle.waiting = vec![later_beta];
        assert_eq!(asks_ahead(&req.asked, &unknown_idle, &s, now()), 0);

        // When `s.order()` omits `Class::Gate` (empty or partial) and `running_gates` is `None`
        // with `used > 0`, an unlisted non-gate (always 0 running gates) shares the gate's class
        // index and could outrank it despite a later `asked_at`.
        let later_iterate = ask("it-later", Class::Iterate, false, "alpha", 10);
        let later_same_gate = ask("g-alpha-later", Class::Gate, false, "alpha", 10);
        let later_ready = ask("r-later", Class::Ready, false, "alpha", 10);
        for (label, order_s, expected_with_ready) in [
            ("empty order", hosts(json!({"hosts": {"order": []}})), 2),
            (
                "partial order omitting gate",
                hosts(json!({"hosts": {"order": ["ready"]}})),
                2,
            ),
        ] {
            let mut o = offer("host-e", Kind::Build, "linux", 2, 2);
            o.running_gates = None;
            o.waiting = vec![
                later_iterate.clone(),
                later_same_gate.clone(),
                later_ready.clone(),
            ];
            // `later_iterate` counts as ahead (unlisted non-gate vs gate with unknown count);
            // `later_same_gate` does NOT (same repo cancels out, later `asked_at` loses);
            // `later_ready` counts as ahead (in empty order unlisted non-gate; in partial order
            // listed ahead of unlisted gate).
            assert_eq!(
                asks_ahead(&req.asked, &o, &order_s, now()),
                expected_with_ready,
                "{label}"
            );
            // When `running_gates` is known empty (`Some({})`), `later_iterate` does NOT beat
            // an earlier `Gate` (both have 0 running gates, so `asked_at` decides).
            o.running_gates = Some(BTreeMap::new());
            o.waiting = vec![later_iterate.clone(), later_same_gate.clone()];
            assert_eq!(asks_ahead(&req.asked, &o, &order_s, now()), 0, "{label}");
        }
    }

    #[test]
    fn silence_boundaries_closed_places_and_no_host_variants() {
        let s = hosts(json!({"hosts": {"places": {"by_host": {"closed-by-rule": {"build": 0}}}}}));
        let req = need(Kind::Build, ask("a1", Class::Ready, false, "demo", 0));

        // Exact silence boundary: `every_s = 10`, absent `silent_after` (defaults to 3) -> 30s.
        let mut at_boundary = offer("host-a", Kind::Build, "linux", 2, 0);
        at_boundary.silent_after = None;
        at_boundary.at = now() - Duration::seconds(30);
        assert_eq!(
            place(&req, std::slice::from_ref(&at_boundary), &s, now())
                .unwrap()
                .host,
            "host-a"
        );

        let mut past_boundary = at_boundary.clone();
        past_boundary.at = now() - Duration::seconds(30) - Duration::nanoseconds(1);
        assert_eq!(
            place(&req, &[past_boundary.clone()], &s, now()),
            Err(NoHost::Away {
                host: "host-a".into(),
                why: "silent".into(),
            })
        );

        // One fitting host draining + one non-fitting host -> `NoHost::Away` naming the one away.
        let mut draining = offer("host-b", Kind::Build, "linux", 2, 0);
        draining.takes = Takes::No {
            why: "drain: update".into(),
        };
        let wrong_os = offer("host-c", Kind::Build, "macos", 2, 0);
        let mut linux_req = req.clone();
        linux_req.platform = Some("linux".into());
        assert_eq!(
            place(&linux_req, &[draining.clone(), wrong_os], &s, now()),
            Err(NoHost::Away {
                host: "host-b".into(),
                why: "drain: update".into(),
            })
        );

        // Two fitting hosts away -> `NoHost::Nobody` with a reason for each.
        assert_eq!(
            place(&req, &[past_boundary, draining], &s, now()),
            Err(NoHost::Nobody {
                why: vec![
                    ("host-a".into(), "silent".into()),
                    ("host-b".into(), "drain: update".into()),
                ],
            })
        );

        // Closed by `offer.places == 0` or by `Hosts::places == 0` -> `NoHost::Nobody`.
        let closed_offer = offer("closed-in-offer", Kind::Build, "linux", 0, 0);
        let closed_rule = offer("closed-by-rule", Kind::Build, "linux", 2, 0);
        assert_eq!(
            place(&req, &[closed_offer, closed_rule], &s, now()),
            Err(NoHost::Nobody {
                why: vec![
                    ("closed-by-rule".into(), "closed: 0 places".into()),
                    ("closed-in-offer".into(), "closed: 0 places".into()),
                ],
            })
        );

        // Pinned host with no offer -> `NoHost::Away` when open, `NoHost::Nobody` when closed
        // by live rules (`places == 0` or `closed(host, repo)`).
        let s_pin_closed = hosts(json!({
            "hosts": {
                "places": {"by_host": {"closed-places": {"build": 0}}},
                "closed": {"closed-repo": ["demo"]}
            }
        }));
        let mut pinned = req.clone();
        pinned.pin = Some("missing-host".into());
        assert_eq!(
            place(&pinned, &[], &s_pin_closed, now()),
            Err(NoHost::Away {
                host: "missing-host".into(),
                why: "no offer".into(),
            })
        );
        pinned.pin = Some("closed-places".into());
        assert_eq!(
            place(&pinned, &[], &s_pin_closed, now()),
            Err(NoHost::Nobody {
                why: vec![("closed-places".into(), "closed: 0 places".into())],
            })
        );
        pinned.pin = Some("closed-repo".into());
        assert_eq!(
            place(&pinned, &[], &s_pin_closed, now()),
            Err(NoHost::Nobody {
                why: vec![("closed-repo".into(), "closed to repo demo".into())],
            })
        );

        // Empty offers, unpinned -> `NoHost::Nobody { why: [] }`.
        assert_eq!(
            place(&req, &[], &s, now()),
            Err(NoHost::Nobody { why: vec![] })
        );
    }

    #[test]
    fn pair_requires_both_halves_and_reports_bottleneck_and_away() {
        let s = hosts(json!({"hosts": {}}));
        let req = need(Kind::Build, ask("r1", Class::Ready, false, "demo", 0));

        // Host with only a builder and host with only a tester cannot form a pair.
        let b_only = offer("build-only", Kind::Build, "linux", 2, 0);
        let t_only = offer("test-only", Kind::Test, "linux", 2, 0);
        assert_eq!(
            pair(&req, &[b_only], &[t_only], &s, now()),
            Err(NoHost::Nobody {
                why: vec![
                    ("build-only".into(), "tester: no offer".into()),
                    ("test-only".into(), "builder: no offer".into()),
                ],
            })
        );

        // Single fitting pair whose tester is draining -> `NoHost::Away`.
        let b_ok = offer("host-a", Kind::Build, "linux", 2, 0);
        let mut t_drain = offer("host-a", Kind::Test, "linux", 2, 0);
        t_drain.takes = Takes::No {
            why: "handover".into(),
        };
        assert_eq!(
            pair(&req, std::slice::from_ref(&b_ok), &[t_drain], &s, now()),
            Err(NoHost::Away {
                host: "host-a".into(),
                why: "tester: handover".into(),
            })
        );

        // Pinned host missing one or both offers: `Away` when open, `Nobody` when closed in rules.
        let s_closed = hosts(json!({
            "hosts": {
                "places": {
                    "by_host": {
                        "closed-test": {"test": 0},
                        "closed-build": {"build": 0}
                    }
                },
                "closed": {"closed-repo": ["demo"]}
            }
        }));
        let mut pin_open = req.clone();
        pin_open.pin = Some("host-a".into());
        assert_eq!(
            pair(
                &pin_open,
                std::slice::from_ref(&b_ok),
                &[],
                &s_closed,
                now()
            ),
            Err(NoHost::Away {
                host: "host-a".into(),
                why: "tester: no offer".into(),
            })
        );
        assert_eq!(
            pair(&pin_open, &[], &[], &s_closed, now()),
            Err(NoHost::Away {
                host: "host-a".into(),
                why: "builder: no offer; tester: no offer".into(),
            })
        );

        let mut pin_closed_test = req.clone();
        pin_closed_test.pin = Some("closed-test".into());
        let b_ct = offer("closed-test", Kind::Build, "linux", 2, 0);
        assert_eq!(
            pair(&pin_closed_test, &[b_ct], &[], &s_closed, now()),
            Err(NoHost::Nobody {
                why: vec![("closed-test".into(), "tester: closed: 0 places".into())],
            })
        );

        let mut pin_closed_build = req.clone();
        pin_closed_build.pin = Some("closed-build".into());
        let t_cb = offer("closed-build", Kind::Test, "linux", 2, 0);
        assert_eq!(
            pair(&pin_closed_build, &[], &[t_cb], &s_closed, now()),
            Err(NoHost::Nobody {
                why: vec![("closed-build".into(), "builder: closed: 0 places".into())],
            })
        );

        let mut pin_closed_repo = req.clone();
        pin_closed_repo.pin = Some("closed-repo".into());
        assert_eq!(
            pair(&pin_closed_repo, &[], &[], &s_closed, now()),
            Err(NoHost::Nobody {
                why: vec![(
                    "closed-repo".into(),
                    "builder: closed to repo demo; tester: closed to repo demo".into(),
                )],
            })
        );

        // Bottleneck half decides when both hosts are full:
        // host-a: build 2/2 (3 ahead -> 3/2), test 2/2 (0 ahead -> 0/2) => max 3/2
        // host-b: build 2/2 (0 ahead -> 0/2), test 2/2 (2 ahead -> 2/2) => max 2/2 (wins)
        let mut ba = offer("host-a", Kind::Build, "linux", 2, 2);
        ba.waiting_more = 3;
        let ta = offer("host-a", Kind::Test, "linux", 2, 2);
        let bb = offer("host-b", Kind::Build, "linux", 2, 2);
        let mut tb = offer("host-b", Kind::Test, "linux", 2, 2);
        tb.waiting_more = 2;
        let c = pair(&req, &[ba, bb], &[ta, tb], &s, now()).unwrap();
        assert_eq!(
            (c.host.as_str(), c.why.as_str(), c.ahead),
            ("host-b", "fewest asks ahead per place", 2)
        );
    }
}
