//! Implementor rotation limits from collected usage (hgl-ai#2188).
//!
//! A profile's `rotation_limit` takes its implementor seats out of rotation while the
//! latest collected all-models weekly usage is at or over the limit. A missing or stale
//! reading (older than two collection intervals) counts as over the limit.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use hgl_ai_bus::{Bus, UsageProfile};
use hgl_ai_proto::usage::COLLECTION_INTERVAL_SECS;
use hgl_ai_proto::{HostRecord, Role, Seat, UsageRecord, parse_stamp};

use crate::Settings;

/// A reading older than this many collection intervals counts as over the limit.
pub const STALE_COLLECTION_INTERVALS: u64 = 2;

/// Current `(host, profile)` identities. The account is preferred over the winning
/// account observation's `profile` field.
pub(crate) type ProfileAccounts = BTreeMap<(String, String), UsageProfile>;

fn missing(profile: &str, limit: u8) -> String {
    format!(
        "profile {profile} has no collected all-models weekly usage reading (rotation limit {limit}%)"
    )
}

fn stale(profile: &str, limit: u8) -> String {
    format!("profile {profile} usage reading is stale (rotation limit {limit}%)")
}

/// Why the profile is out of rotation at `now`, or `None` while its latest collected
/// all-models weekly reading is fresh and below `limit`.
pub(crate) fn profile_block(
    host: &str,
    profile: &str,
    limit: u8,
    records: &[UsageRecord],
    accounts: &ProfileAccounts,
    now: DateTime<Utc>,
) -> Option<String> {
    let (record, mapping_at) =
        if let Some(identity) = accounts.get(&(host.to_string(), profile.to_string())) {
            let Some(mapping_at) = parse_stamp(&identity.observed_at) else {
                return Some(stale(profile, limit));
            };
            let Some(record) = records
                .iter()
                .find(|r| r.runtime == identity.runtime && r.account == identity.account)
            else {
                return Some(missing(profile, limit));
            };
            (record, Some(mapping_at))
        } else {
            // Older hubs write no identity key; a record still carrying the profile on
            // this reporting host is evidence.
            let Some(record) = records
                .iter()
                .filter(|r| r.host == host && r.profile.as_deref() == Some(profile))
                .max_by_key(|r| (parse_stamp(&r.collected_at), parse_stamp(&r.observed_at)))
            else {
                return Some(missing(profile, limit));
            };
            (record, None)
        };
    if record.replaced_by.is_some() {
        return Some(stale(profile, limit));
    }
    let (Some(observed), Some(collected)) = (
        parse_stamp(&record.observed_at),
        parse_stamp(&record.collected_at),
    ) else {
        return Some(stale(profile, limit));
    };
    // A mapping written before its account observation landed must not use an older
    // reading, including when the mapping and record reads straddle that write.
    if mapping_at.is_some_and(|mapping| observed < mapping) {
        return Some(stale(profile, limit));
    }
    let max_age =
        i64::try_from(COLLECTION_INTERVAL_SECS.saturating_mul(STALE_COLLECTION_INTERVALS))
            .unwrap_or(i64::MAX);
    if observed > collected
        || collected > now
        || (now - observed).num_seconds() > max_age
        || (now - collected).num_seconds() > max_age
    {
        return Some(stale(profile, limit));
    }
    let mut used: Option<f64> = None;
    for bucket in record
        .buckets
        .iter()
        .filter(|b| b.scope == "all" && b.window == "week")
    {
        if !bucket.used_pct.is_finite() || !(0.0..=100.0).contains(&bucket.used_pct) {
            return Some(missing(profile, limit));
        }
        used = Some(used.map_or(bucket.used_pct, |u| u.max(bucket.used_pct)));
    }
    let Some(used) = used else {
        return Some(missing(profile, limit));
    };
    (used >= f64::from(limit)).then(|| {
        format!("profile {profile} all-models week is {used}% used (rotation limit {limit}%)")
    })
}

fn blocked_profile(
    host: &str,
    seat: &Seat,
    profile: &str,
    settings: &Settings,
    records: &[UsageRecord],
    accounts: &ProfileAccounts,
    now: DateTime<Utc>,
) -> Option<String> {
    let limit = *settings.rotation_limits.get(profile)?;
    profile_block(host, profile, limit, records, accounts, now)
        .map(|why| format!("seat {seat} is out of rotation: {why}"))
}

/// Implementor seats served by `hosts` that are out of rotation, with their reasons.
pub(crate) fn blocked_hosts(
    settings: &Settings,
    hosts: &[HostRecord],
    records: &[UsageRecord],
    accounts: &ProfileAccounts,
    now: DateTime<Utc>,
) -> BTreeMap<Seat, String> {
    let mut blocked = BTreeMap::new();
    for host in hosts {
        for seat in &host.seats {
            if seat.role != Role::Implementor {
                continue;
            }
            // A live record with no profile is a native binding, not a missing record.
            let Some(profile) = seat.profile.as_deref() else {
                continue;
            };
            if let Some(why) = blocked_profile(
                &host.host, &seat.seat, profile, settings, records, accounts, now,
            ) {
                blocked.entry(seat.seat.clone()).or_insert(why);
            }
        }
    }
    blocked
}

async fn collect_readings(bus: &Bus) -> (Vec<UsageRecord>, ProfileAccounts) {
    match tokio::try_join!(bus.usage(), bus.usage_profile_accounts()) {
        Ok((records, accounts)) => (records, accounts),
        Err(e) => {
            // A missing reading counts as over the limit, so an unreadable hub is empty.
            tracing::warn!("reading usage for rotation limits: {e}");
            (Vec::new(), BTreeMap::new())
        }
    }
}

/// [`blocked_hosts`] with the hub's collected usage records.
pub(crate) async fn blocked_hosts_for(
    bus: &Bus,
    settings: &Settings,
    hosts: &[HostRecord],
    now: DateTime<Utc>,
) -> BTreeMap<Seat, String> {
    if settings.rotation_limits.is_empty() {
        return BTreeMap::new();
    }
    let (records, accounts) = collect_readings(bus).await;
    blocked_hosts(settings, hosts, &records, &accounts, now)
}

/// [`blocked_hosts`] for one seat, reading usage only when its profile has a limit.
pub(crate) async fn blocked_seat_for(
    bus: &Bus,
    settings: &Settings,
    hosts: &[HostRecord],
    seat: &Seat,
    now: DateTime<Utc>,
) -> Option<String> {
    if settings.rotation_limits.is_empty() {
        return None;
    }
    let serving: Vec<_> = hosts
        .iter()
        .flat_map(|h| {
            h.seats
                .iter()
                .filter(move |r| &r.seat == seat)
                .map(move |r| (h, r))
        })
        .collect();
    let (host, profile) = if serving.is_empty() {
        // An absent seat record falls back to the configured primary profile on this host.
        let profile = settings.seat_profiles.get(seat)?.to_string();
        (settings.host.clone(), profile)
    } else {
        // The limit gates implementor seats only; architect and designer seats use the
        // same profile without leaving their work.
        if !serving.iter().any(|(_, r)| r.role == Role::Implementor) {
            return None;
        }
        // A live record with no profile is a native binding, not a missing record.
        let (host, profile) = serving
            .iter()
            .find_map(|(h, r)| r.profile.as_deref().map(|p| (h.host.as_str(), p)))?;
        (host.to_string(), profile.to_string())
    };
    let limit = *settings.rotation_limits.get(&profile)?;
    let (records, accounts) = collect_readings(bus).await;
    profile_block(&host, &profile, limit, &records, &accounts, now)
        .map(|why| format!("seat {seat} is out of rotation: {why}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hgl_ai_proto::UsageBucket;
    use serde_json::json;

    const NOW: &str = "20261214T180000Z";
    const HOST: &str = "host-a";

    fn now() -> DateTime<Utc> {
        parse_stamp(NOW).unwrap()
    }

    fn block(
        profile: &str,
        limit: u8,
        records: &[UsageRecord],
        now: DateTime<Utc>,
    ) -> Option<String> {
        profile_block(HOST, profile, limit, records, &ProfileAccounts::new(), now)
    }

    fn identity(account: &str, observed_at: &str) -> UsageProfile {
        UsageProfile {
            runtime: hgl_ai_proto::Runtime::Claude,
            account: account.into(),
            observed_at: observed_at.into(),
        }
    }

    fn record(profile: Option<&str>, used: f64, observed: &str, collected: &str) -> UsageRecord {
        serde_json::from_value(json!({
            "runtime": "claude",
            "profile": profile,
            "account": "0123456789ab",
            "host": HOST,
            "observed_at": observed,
            "collected_at": collected,
            "source_age_s": 0,
            "buckets": [
                {"scope": "all", "window": "week", "used_pct": used},
                {"scope": "fable", "window": "week", "used_pct": 99.0}
            ]
        }))
        .unwrap()
    }

    fn settings() -> Settings {
        let mut s = crate::testutil::settings();
        s.rotation_limits.insert("claude-e-hn".into(), 85);
        s.seat_profiles
            .insert(Seat::new("w2").unwrap(), "claude-e-hn".into());
        s
    }

    fn host(seats: &[(&str, Role, Option<&str>)]) -> HostRecord {
        let seats: Vec<_> = seats
            .iter()
            .map(|(name, role, profile)| {
                json!({
                    "seat": name,
                    "role": role.as_str(),
                    "runtime": "claude",
                    "family": "claude",
                    "model": "claude-opus-5-5",
                    "profile": profile
                })
            })
            .collect();
        serde_json::from_value(json!({
            "host": HOST,
            "seats": seats,
            "memcap_gb": 32,
            "work_root_free_gb": 500,
            "updated_at": NOW
        }))
        .unwrap()
    }

    #[test]
    fn settings_carry_profile_limits_and_implementor_seat_profiles_only() {
        let mut cfg: hgl_ai_config::Config = toml::from_str(
            r#"
host = "test"
[profile.claude-e-hn]
runtime = "claude"
config_dir = "/state"
rotation_limit = 85
[[seat]]
name = "w2"
role = "implementor"
runtime = "claude"
profile = "claude-e-hn"
model = "claude-opus-5-5"
[[seat]]
name = "architect"
role = "architect"
runtime = "claude"
profile = "claude-e-hn"
model = "claude-opus-5-5"
"#,
        )
        .unwrap();
        cfg.paths.data_dir = "/nonexistent/hgl-ai-test".into();
        cfg.validate().unwrap();
        let s = Settings::from_config(&cfg).unwrap();
        assert_eq!(s.rotation_limits.get("claude-e-hn"), Some(&85));
        assert_eq!(
            s.seat_profiles
                .get(&Seat::new("w2").unwrap())
                .map(String::as_str),
            Some("claude-e-hn")
        );
        assert!(
            !s.seat_profiles
                .contains_key(&Seat::new("architect").unwrap())
        );
    }

    #[test]
    fn a_fresh_reading_at_or_over_the_limit_blocks_until_it_drops() {
        let records = [record(Some("claude-e-hn"), 85.0, NOW, NOW)];
        assert!(block("claude-e-hn", 85, &records, now()).is_some());
        let over = block("claude-e-hn", 85, &records, now()).unwrap();
        assert!(
            over.contains("85% used") && over.contains("limit 85%"),
            "{over}"
        );
        let records = [record(Some("claude-e-hn"), 84.9, NOW, NOW)];
        assert_eq!(block("claude-e-hn", 85, &records, now()), None);
        let records = [record(Some("claude-e-hn"), 100.0, NOW, NOW)];
        assert!(block("claude-e-hn", 100, &records, now()).is_some());
    }

    #[test]
    fn only_the_all_models_week_bucket_counts() {
        let mut r = record(Some("claude-e-hn"), 50.0, NOW, NOW);
        r.buckets[1].used_pct = 100.0;
        assert_eq!(block("claude-e-hn", 85, &[r.clone()], now()), None);
        r.buckets.clear();
        r.buckets.push(
            serde_json::from_value::<UsageBucket>(
                json!({"scope":"fable","window":"week","used_pct":100.0}),
            )
            .unwrap(),
        );
        assert!(
            block("claude-e-hn", 85, &[r], now())
                .unwrap()
                .contains("no collected")
        );
    }

    #[test]
    fn the_latest_collected_reading_wins_and_reopens_rotation() {
        let mut old = record(
            Some("claude-e-hn"),
            90.0,
            "20261214T175000Z",
            "20261214T175000Z",
        );
        old.account = "aaaaaaaaaaaa".into();
        let mut new = record(
            Some("claude-e-hn"),
            40.0,
            "20261214T175500Z",
            "20261214T175500Z",
        );
        new.account = "bbbbbbbbbbbb".into();
        assert_eq!(
            block("claude-e-hn", 85, &[old.clone(), new.clone()], now()),
            None
        );
        assert_eq!(block("claude-e-hn", 85, &[new, old], now()), None);
        let over = record(
            Some("claude-e-hn"),
            86.0,
            "20261214T175900Z",
            "20261214T175900Z",
        );
        assert!(block("claude-e-hn", 85, &[over], now()).is_some());
    }

    #[test]
    fn missing_and_stale_readings_count_as_over_the_limit() {
        assert!(block("claude-e-hn", 85, &[], now()).is_some());
        let other = record(Some("claude-hh-ggl"), 10.0, NOW, NOW);
        assert!(block("claude-e-hn", 85, &[other], now()).is_some());
        let mut replaced = record(Some("claude-e-hn"), 10.0, NOW, NOW);
        replaced.replaced_by = Some("fedcba987654".into());
        assert!(block("claude-e-hn", 85, &[replaced], now()).is_some());
        // Two collection intervals (30 minutes) is fresh; one second older is stale.
        for (collected, allowed) in [("20261214T173000Z", true), ("20261214T172959Z", false)] {
            let r = record(Some("claude-e-hn"), 10.0, collected, collected);
            assert_eq!(
                block("claude-e-hn", 85, &[r], now()).is_none(),
                allowed,
                "{collected}"
            );
        }
        let observed_stale = record(
            Some("claude-e-hn"),
            10.0,
            "20261214T172959Z",
            "20261214T175900Z",
        );
        assert!(block("claude-e-hn", 85, &[observed_stale], now()).is_some());
        let future = record(Some("claude-e-hn"), 10.0, NOW, "20261214T180001Z");
        assert!(block("claude-e-hn", 85, &[future], now()).is_some());
        let mut bad = record(Some("claude-e-hn"), 10.0, NOW, NOW);
        bad.collected_at = "not-a-stamp".into();
        assert!(block("claude-e-hn", 85, &[bad], now()).is_some());
    }

    #[test]
    fn profile_identity_comes_from_its_account_not_the_winning_record() {
        let mut accounts = ProfileAccounts::new();
        accounts.insert(
            (HOST.into(), "claude-e-hn".into()),
            identity("0123456789ab", NOW),
        );
        // A native observation overwrote the account's KV record and its profile field.
        let native = record(None, 40.0, NOW, NOW);
        assert_eq!(
            profile_block(
                HOST,
                "claude-e-hn",
                85,
                std::slice::from_ref(&native),
                &accounts,
                now()
            ),
            None
        );
        let over = record(None, 90.0, NOW, NOW);
        assert!(profile_block(HOST, "claude-e-hn", 85, &[over], &accounts, now()).is_some());
        // Two profiles on one account share the account's latest reading.
        accounts.insert(
            (HOST.into(), "claude-hh-ggl".into()),
            identity("0123456789ab", NOW),
        );
        let other_wins = record(Some("claude-hh-ggl"), 50.0, NOW, NOW);
        assert_eq!(
            profile_block(
                HOST,
                "claude-e-hn",
                85,
                std::slice::from_ref(&other_wins),
                &accounts,
                now()
            ),
            None
        );
        assert_eq!(
            profile_block(HOST, "claude-hh-ggl", 85, &[other_wins], &accounts, now()),
            None
        );
        // A mapping whose account has no current record is unread.
        let mut absent = ProfileAccounts::new();
        absent.insert(
            (HOST.into(), "claude-e-hn".into()),
            identity("ffffffffffff", NOW),
        );
        assert!(
            profile_block(
                HOST,
                "claude-e-hn",
                85,
                std::slice::from_ref(&native),
                &absent,
                now()
            )
            .unwrap()
            .contains("no collected")
        );
    }

    #[test]
    fn only_the_profiles_current_account_is_selected() {
        let mut accounts = ProfileAccounts::new();
        accounts.insert(
            (HOST.into(), "claude-e-hn".into()),
            identity("bbbbbbbbbbbb", "20261214T174500Z"),
        );
        let mut old = record(
            Some("claude-e-hn"),
            10.0,
            "20261214T175500Z",
            "20261214T175500Z",
        );
        old.account = "aaaaaaaaaaaa".into();
        let mut current = record(
            Some("claude-e-hn"),
            90.0,
            "20261214T174500Z",
            "20261214T174500Z",
        );
        current.account = "bbbbbbbbbbbb".into();
        // The old account's fresher below-limit record cannot mask the current over-limit one.
        assert!(
            profile_block(
                HOST,
                "claude-e-hn",
                85,
                &[old.clone(), current.clone()],
                &accounts,
                now()
            )
            .is_some()
        );
        // Nor can the old account's over-limit record block the current healthy one.
        old.buckets[0].used_pct = 95.0;
        current.buckets[0].used_pct = 40.0;
        assert_eq!(
            profile_block(HOST, "claude-e-hn", 85, &[old, current], &accounts, now()),
            None
        );
    }

    #[test]
    fn profile_identity_is_per_serving_host() {
        let mut accounts = ProfileAccounts::new();
        accounts.insert(
            ("host-a".into(), "claude-e-hn".into()),
            identity("aaaaaaaaaaaa", NOW),
        );
        accounts.insert(
            ("host-b".into(), "claude-e-hn".into()),
            identity("bbbbbbbbbbbb", NOW),
        );
        let mut a = record(Some("claude-e-hn"), 95.0, NOW, NOW);
        a.account = "aaaaaaaaaaaa".into();
        a.host = "host-a".into();
        let mut b = record(Some("claude-e-hn"), 20.0, NOW, NOW);
        b.account = "bbbbbbbbbbbb".into();
        b.host = "host-b".into();
        let records = [a, b];
        assert!(profile_block("host-a", "claude-e-hn", 85, &records, &accounts, now()).is_some());
        assert_eq!(
            profile_block("host-b", "claude-e-hn", 85, &records, &accounts, now()),
            None
        );
    }

    #[test]
    fn mapping_newer_than_the_account_observation_blocks() {
        let mut accounts = ProfileAccounts::new();
        accounts.insert(
            (HOST.into(), "claude-e-hn".into()),
            identity("0123456789ab", "20261214T175500Z"),
        );
        let old = record(
            Some("claude-e-hn"),
            20.0,
            "20261214T174500Z",
            "20261214T174500Z",
        );
        assert!(
            profile_block(
                HOST,
                "claude-e-hn",
                85,
                std::slice::from_ref(&old),
                &accounts,
                now()
            )
            .unwrap()
            .contains("stale")
        );
        let current = record(
            Some("claude-e-hn"),
            20.0,
            "20261214T175500Z",
            "20261214T175500Z",
        );
        assert_eq!(
            profile_block(
                HOST,
                "claude-e-hn",
                85,
                std::slice::from_ref(&current),
                &accounts,
                now()
            ),
            None
        );
        let mut over = current;
        over.buckets[0].used_pct = 90.0;
        assert!(profile_block(HOST, "claude-e-hn", 85, &[over], &accounts, now()).is_some());
    }

    #[test]
    fn only_implementor_seats_on_a_limited_profile_are_gated() {
        let s = settings();
        let hosts = [host(&[
            ("w2", Role::Implementor, Some("claude-e-hn")),
            ("architect", Role::Architect, Some("claude-e-hn")),
            ("designer", Role::Architect, Some("claude-e-hn")),
            ("w3", Role::Implementor, Some("claude-hh-ggl")),
        ])];
        let over = [record(Some("claude-e-hn"), 90.0, NOW, NOW)];
        let blocked = blocked_hosts(&s, &hosts, &over, &ProfileAccounts::new(), now());
        assert_eq!(blocked.keys().map(Seat::as_str).collect::<Vec<_>>(), ["w2"]);
        assert!(blocked[&Seat::new("w2").unwrap()].contains("out of rotation"));
        // A live record with no profile is a native binding; the configured primary
        // profile does not apply.
        let hosts = [host(&[("w2", Role::Implementor, None)])];
        assert!(blocked_hosts(&s, &hosts, &over, &ProfileAccounts::new(), now()).is_empty());
        // A profile without a limit is never gated.
        let mut s = crate::testutil::settings();
        s.rotation_limits.clear();
        assert!(blocked_hosts(&s, &hosts, &over, &ProfileAccounts::new(), now()).is_empty());
    }
}
