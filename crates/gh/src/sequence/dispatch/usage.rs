use hgl_ai_bus::StateEntry;
use hgl_ai_proto::usage_dispatch::{self, Guard, Policy};
use hgl_ai_proto::{
    HostRecord, Seat, SeatRecord, UsageBucket, UsageRecord, parse_stamp, usage_key,
};

use crate::forge::Forge;

use super::{Checks, TaskSequence, state_time};

impl<F: Forge> TaskSequence<'_, F> {
    pub(super) async fn check_usage(
        &self,
        checks: &mut Checks,
        target: &Seat,
        serving: Option<(&HostRecord, &SeatRecord)>,
        policy: Option<StateEntry>,
    ) -> Option<String> {
        if !self.bus.uses_nkey() {
            checks.report(
                "usage_policy_authority",
                "HGL_STATE/usage.dispatch",
                "",
                "shared-token credentials cannot establish who authorized the usage policy",
                "use a hub with separate NKey roles and a controller- or console-authored policy",
            );
            return None;
        }
        let Some(entry) = policy else {
            checks.unavailable("HGL_STATE/usage.dispatch");
            return None;
        };
        let Ok(policy) = serde_json::from_str::<Policy>(&entry.value) else {
            checks.unavailable("HGL_STATE/usage.dispatch");
            return None;
        };
        if policy.validate().is_err() {
            checks.unavailable("HGL_STATE/usage.dispatch");
            return None;
        }
        let reference =
            |comment| format!("{}#{} comment {comment}", self.full_repo, self.task.issue);
        if let Some((required, waiver)) = policy.required_seat(self.task)
            && required != target
        {
            checks.report(
                "usage_seat_required",
                reference(waiver.owner_comment),
                &state_time(&entry, checks.now),
                format!("owner ruling requires seat {required} and its bound account"),
                "restore the seat and account named by the usage policy",
            );
            return None;
        }
        let guard = policy.guards.get(target)?;
        checks.reservations(&policy, guard);
        let (host, seat) = serving?;
        if seat.runtime != guard.runtime
            || seat.profile.as_deref() != Some(guard.profile.as_str())
            || seat.model != guard.model
        {
            checks.report(
                "usage_binding",
                "HGL_STATE/usage.dispatch",
                &host.updated_at,
                "seat is serving a different runtime, profile or model from its usage guard",
                "restore the policy's seat binding",
            );
            return None;
        }
        let waiver = guard
            .waiver_for(self.task)
            .map(|waiver| reference(waiver.owner_comment));
        let key = format!("HGL_USAGE/{}", usage_key(guard.runtime, &guard.account));
        match self
            .bus
            .usage_observation(guard.runtime, &guard.account)
            .await
        {
            Ok(Some(record)) => checks.observation(guard, &host.host, &record, waiver.is_some()),
            Ok(None) => checks.report(
                "usage_missing",
                key,
                &state_time(&entry, checks.now),
                "no usage observation for the bound account",
                "collect usage for the assigned seat's account",
            ),
            Err(_) => checks.unavailable(key),
        }
        waiver
    }
}

impl Checks {
    pub(super) fn reservations(&mut self, policy: &Policy, guard: &Guard) {
        for reservation in &policy.reservations {
            if reservation.runtime == guard.runtime
                && reservation.account == guard.account
                && parse_stamp(&reservation.since).is_some_and(|since| self.now >= since)
                && reservation
                    .until
                    .as_deref()
                    .and_then(parse_stamp)
                    .is_none_or(|end| self.now < end)
            {
                self.report(
                    "fallback_reserved",
                    format!("{}/{}", usage_dispatch::KEY, reservation.id),
                    &reservation.since,
                    format!("account is reserved for {}", reservation.seat),
                    "wait for the reservation to expire or be removed",
                );
            }
        }
    }

    pub(super) fn observation(
        &mut self,
        guard: &Guard,
        host: &str,
        record: &UsageRecord,
        waived: bool,
    ) {
        let key = format!("HGL_USAGE/{}", record.key());
        let at = &record.observed_at;
        if record.runtime != guard.runtime
            || record.account != guard.account
            || record.profile.as_deref() != Some(guard.profile.as_str())
            || record.host != host
            || record.replaced_by.is_some()
        {
            self.report(
                "usage_binding",
                key,
                at,
                "observation does not match the active seat's account and profile",
                "collect usage from the expected profile on the serving host",
            );
            return;
        }
        let fresh = parse_stamp(at)
            .zip(parse_stamp(&record.collected_at))
            .is_some_and(|(observed, collected)| {
                observed <= collected
                    && collected <= self.now
                    && (self.now - observed)
                        .to_std()
                        .is_ok_and(|age| age.as_secs() < guard.max_age_s)
                    && record.source_age_s < guard.max_age_s
            });
        if !fresh {
            self.report(
                "usage_stale",
                key,
                at,
                "usage observation is outside its freshness window",
                "collect a fresh usable observation for the same account",
            );
            return;
        }
        if record.limit_reached.is_some() {
            self.report(
                "usage_exhausted",
                &key,
                at,
                "usage provider reports an exhausted limit",
                "wait for the same account to reset and collect a fresh usable observation",
            );
        }
        for limit in &guard.limits {
            let mut found = record
                .buckets
                .iter()
                .filter(|bucket| bucket.scope == limit.scope && bucket.window == limit.window);
            let reference = format!("{key} {}/{}", limit.scope, limit.window);
            if let Some(spent) = record.exhaustion.iter().find(|spent| {
                spent.scope == limit.scope
                    && spent.window == limit.window
                    && parse_stamp(&spent.resets_at) > parse_stamp(at)
            }) {
                self.report(
                    "usage_exhausted",
                    reference,
                    &spent.observed_at,
                    format!(
                        "account exhausted until the observed reset {}",
                        spent.resets_at
                    ),
                    "wait for the same account to reset and collect a fresh usable observation",
                );
                continue;
            }
            let Some(bucket) = found.next().filter(|_| found.next().is_none()) else {
                self.report(
                    "usage_window_missing",
                    reference,
                    at,
                    "expected one observation for the required window",
                    "collect a complete usable observation for the same account",
                );
                continue;
            };
            self.window(
                &reference,
                at,
                bucket,
                limit.stop_at_pct.filter(|_| !waived),
            );
        }
    }

    fn window(&mut self, reference: &str, at: &str, bucket: &UsageBucket, threshold: Option<f64>) {
        if !(0.0..=100.0).contains(&bucket.used_pct) {
            self.unavailable(reference);
        } else if bucket.used_pct == 100.0 {
            let reset = bucket.resets_at.as_deref().and_then(parse_stamp);
            let detail = reset.map_or_else(
                || "100% used, reset time unavailable".to_owned(),
                |time| {
                    format!(
                        "100% used, observed reset {}",
                        hgl_ai_proto::utc_stamp(time)
                    )
                },
            );
            self.report(
                "usage_exhausted",
                reference,
                at,
                detail,
                "wait for the same account to reset and collect a fresh usable observation",
            );
        } else if bucket
            .resets_at
            .as_deref()
            .is_some_and(|end| parse_stamp(end).is_none_or(|end| self.now >= end))
        {
            self.report(
                "usage_window_elapsed",
                reference,
                at,
                "the observation's usage window has ended",
                "collect a usable observation from the new window on the same account",
            );
        } else if let Some(threshold) = threshold
            && bucket.used_pct >= threshold
        {
            self.report(
                "usage_threshold",
                reference,
                at,
                format!("{}% used, threshold {threshold}%", bucket.used_pct),
                "wait for a fresh observation below the configured threshold",
            );
        }
    }
}
