//! What a step reserves follows from its measured runs and the figures in force
//! (hgl-ai#4399). The clock is scripted.
use super::admission::{Client, Host, Permit};
use crate::build::{StepStatus, StepSummary};
use crate::{Step, config::Builder};
use serde_json::json;
use std::sync::Arc;

const GIB: u64 = 1 << 30;

fn step(name: &str, fields: &str) -> Step {
    let text = format!("repo='demo'\n[[step]]\nname='{name}'\nrun='true'\n{fields}");
    crate::Recipe::parse(&text).unwrap().steps.remove(0)
}

/// A host with 48 GiB, all of it the pool.
fn pool() -> Arc<Host> {
    Host::new(48 * GIB, 32, true)
}

/// The same with the step mode of a macOS host (hgl-ai#4486).
fn mac() -> Arc<Host> {
    let mut host = Host::new(48 * GIB, 32, false);
    Arc::get_mut(&mut host).unwrap().profiles = true;
    host
}

/// Change figures while the pool runs, as the rules document does.
fn set(host: &Host, change: impl Fn(&mut Builder)) {
    let mut cfg = Builder {
        step_reserve_gib: Some(0),
        ..Default::default()
    };
    change(&mut cfg);
    host.adjust(&cfg).unwrap();
}

/// The step `unit` ended in the `n`th build.
fn ended(host: &Host, n: i64, status: StepStatus, peak: u64) {
    let mut row = StepSummary::new("unit", status);
    (row.peak_bytes, row.peak_at_us) = (Some(peak), Some(n));
    host.record("gate", &format!("b{n:02}"), &row);
}

fn ask(client: &Client, scope: &str, step: &Step) -> Option<Permit> {
    client.admit(0, scope, step, 1).unwrap()
}

fn reserved(host: &Arc<Host>, scope: &str, step: &Step) -> u64 {
    ask(&host.build().client(|| {}), scope, step)
        .unwrap()
        .reserved
}

#[test]
fn the_raw_peak_decides_the_bypass_and_the_scaled_charge_stays_in_the_pool() {
    let host = pool();
    let work = step("unit", "memcap_gb=8");
    let owner = host.build().client(|| {});
    let running = owner.take(48 * GIB, false).unwrap();
    let client = host.build().client(|| {});
    let run = || ask(&client, "gate", &work);
    let change = |small| {
        set(&host, |c| {
            c.step_count_percent = Some(50);
            c.step_small_mib = Some(small);
        })
    };
    change(1024);
    assert!(run().is_none());
    assert_eq!(client.blocked().unwrap().request, 8 * GIB);
    ended(&host, 1, StepStatus::Pass, GIB);
    for limit in [0, 1023] {
        change(limit);
        assert!(run().is_none());
        assert_eq!(client.blocked().unwrap().request, 640 << 20);
    }
    change(1024);
    let grant = run().unwrap();
    assert_eq!(grant.reserved, 640 << 20);
    assert_eq!(grant.session_limit(work.memcap_bytes()), 8 * GIB);
    drop(running);
    assert!(owner.take(48 * GIB, false).is_none());
    drop(grant);
    assert!(owner.take(48 * GIB, false).is_some());
}

#[tokio::test(start_paused = true)]
async fn first_iteration_uses_the_highest_recent_peak_until_it_has_its_own() {
    let host = pool();
    set(&host, |c| c.step_peak_runs = Some(2));
    let work = step("unit", "");
    let key = |purpose: &str| {
        super::peaks::scope(&json!({
            "repo":"demo", "unit":"common", "purpose":purpose
        }))
    };
    let iteration = key("iterate");
    let record = |scope: &str, n: i64, gib: u64| {
        let mut row = StepSummary::new("unit", StepStatus::Pass);
        row.peak_at_us = Some(n);
        row.peak_bytes = Some(gib * GIB);
        host.record(scope, &format!("run-{n}"), &row);
    };
    record(&key("ready"), 1, 20);
    record(&key("ready"), 2, 10);
    record(&key("gate"), 3, 1);
    record(
        &super::peaks::scope(&json!({"repo":"demo","unit":"other","purpose":"ready"})),
        4,
        30,
    );
    record(
        &super::peaks::scope(&json!({"repo":"other","unit":"common","purpose":"ready"})),
        5,
        30,
    );
    assert_eq!(reserved(&host, &iteration, &work), 11 * GIB);
    record(&iteration, 6, 1);
    assert_eq!(reserved(&host, &iteration, &work), GIB + (256 << 20));
}

#[test]
fn a_step_reserves_its_highest_measured_peak_and_the_margin() {
    for host in [pool(), mac()] {
        let (plain, capped) = (step("unit", ""), step("unit", "memcap_gb=4"));
        // The first run: the recipe's figure, or the setting's where it has none.
        assert_eq!(reserved(&host, "gate", &plain), 32 * GIB);
        assert_eq!(reserved(&host, "gate", &capped), 4 * GIB);
        set(&host, |c| c.step_unmeasured_gib = Some(8));
        assert_eq!(reserved(&host, "gate", &plain), 8 * GIB);
        assert_eq!(reserved(&host, "gate", &capped), 4 * GIB);

        ended(&host, 1, StepStatus::Pass, GIB / 2);
        let small = GIB / 2 + (256 << 20);
        assert_eq!(reserved(&host, "gate", &plain), small);
        assert_eq!(reserved(&host, "gate", &capped), small);
        // An unrelated scope and another step were not measured.
        assert_eq!(reserved(&host, "artifact", &plain), 8 * GIB);
        assert_eq!(reserved(&host, "gate", &step("other", "")), 8 * GIB);

        // It grew, and failed by it. A step that was stopped tells nothing.
        ended(&host, 2, StepStatus::Fail, 10 * GIB);
        ended(&host, 3, StepStatus::Stopped, 20 * GIB);
        assert_eq!(reserved(&host, "gate", &plain), 11 * GIB);
        // Never more than its limit, which it cannot pass, and which stays the recipe's.
        let held = ask(&host.build().client(|| {}), "gate", &capped).unwrap();
        assert_eq!(held.reserved, 4 * GIB);
        assert_eq!(held.session_limit(capped.memcap_bytes()), 4 * GIB);
    }
}

/// hgl-ai#3068: the page cache of a step is no growth that is still to come.
#[test]
fn a_step_reserves_what_it_held_without_its_page_cache() {
    let host = pool();
    let unit = step("unit", "");
    let mut row = StepSummary::new("unit", StepStatus::Pass);
    (row.peak_bytes, row.held_bytes) = (Some(14 * GIB), Some(GIB));
    row.peak_at_us = Some(1);
    host.record("gate", "b01", &row);
    assert_eq!(reserved(&host, "gate", &unit), GIB + (256 << 20));
    // A run that was not sampled counts with its whole peak.
    ended(&host, 2, StepStatus::Pass, 10 * GIB);
    assert_eq!(reserved(&host, "gate", &unit), 11 * GIB);
}

#[test]
fn a_high_peak_drops_out_after_the_set_number_of_runs() {
    let host = pool();
    let unit = step("unit", "");
    set(&host, |c| c.step_peak_runs = Some(3));
    ended(&host, 1, StepStatus::Pass, 20 * GIB);
    for n in [2, 3] {
        ended(&host, n, StepStatus::Pass, 10 * GIB);
        assert_eq!(reserved(&host, "gate", &unit), 22 * GIB);
    }
    ended(&host, 4, StepStatus::Pass, 10 * GIB);
    assert_eq!(reserved(&host, "gate", &unit), 11 * GIB);
    // A changed setting counts from the next request, back to the older runs too.
    set(&host, |c| c.step_peak_runs = Some(4));
    assert_eq!(reserved(&host, "gate", &unit), 22 * GIB);
    set(&host, |c| c.step_peak_margin_percent = Some(50));
    assert_eq!(reserved(&host, "gate", &unit), 30 * GIB);
    set(&host, |c| c.step_peak_margin_mib = Some(5 * 1024));
    assert_eq!(reserved(&host, "gate", &unit), 25 * GIB);
    set(&host, |c| c.step_peak_runs = Some(0));
    assert_eq!(reserved(&host, "gate", &unit), 32 * GIB);
}

/// Three such steps with their caps would need 96 GiB.
#[test]
fn measured_steps_without_a_cap_run_together() {
    for host in [pool(), mac()] {
        let unit = step("unit", "");
        let clients: Vec<_> = (0..3).map(|_| host.build().client(|| {})).collect();
        let first = ask(&clients[0], "gate", &unit);
        assert!(first.is_some());
        assert!(ask(&clients[1], "gate", &unit).is_none());
        ended(&host, 1, StepStatus::Pass, GIB);
        drop(first);
        // The one that waits comes first, and what it asks for has changed too.
        let order = [1, 2, 0].map(|i| ask(&clients[i], "gate", &unit));
        assert!(order.iter().all(Option::is_some));
    }
}

#[test]
fn a_waiting_step_takes_a_changed_default_at_once() {
    let host = pool();
    let unit = step("unit", "");
    let (first, second) = (host.build().client(|| {}), host.build().client(|| {}));
    let held = ask(&first, "gate", &unit).unwrap();
    assert!(ask(&second, "gate", &unit).is_none());
    set(&host, |c| c.step_unmeasured_gib = Some(16));
    assert_eq!(ask(&second, "gate", &unit).unwrap().reserved, 16 * GIB);
    // A running step keeps what it has.
    assert_eq!(held.reserved, 32 * GIB);
}

/// hgl-ai#4461: a peak says what the jobs of its run used. A run on a busy host has few,
/// and the next may have many.
#[test]
fn a_measured_peak_counts_with_the_jobs_of_its_run() {
    for host in [pool(), mac()] {
        const MIB: u64 = 1 << 20;
        let unit = step(
            "unit",
            "jobs=16\nmemory_per_job_mib=1024\njob_budget_mib=16384",
        );
        let client = host.build().client(|| {});
        let grant = || {
            let permit = ask(&client, "gate", &unit).unwrap();
            (permit.jobs, permit.reserved / MIB)
        };
        let ran = |n: i64, jobs, peak| {
            let mut row = StepSummary::new("unit", StepStatus::Pass);
            (row.peak_bytes, row.peak_at_us) = (Some(peak), Some(n));
            row.jobs = Some(jobs);
            host.record("gate", &format!("b{n:02}"), &row);
        };
        // Without a measured run, the estimate for each job.
        assert_eq!(grant(), (16, 16 * 1024));
        // The 14 jobs that the measured run did not have add the estimate.
        ran(1, 2, 2 * GIB);
        assert_eq!(grant(), (16, 2048 + 256 + 14 * 1024));
        // With 10 GiB free, the full request waits.
        let other = host.build().client(|| {});
        let held = other.take(38 * GIB, false).unwrap();
        assert!(ask(&client, "gate", &unit).is_none());
        drop(held);
        // Once a run had as many jobs, its peak counts, whatever the estimate says.
        set(&host, |c| c.step_peak_runs = Some(1));
        ran(2, 16, GIB);
        assert_eq!(grant(), (16, 1024 + 256));
    }
}

/// hgl-ai#4482: a run that went above the pool must not keep the step out for good. It has
/// the whole pool, and is measured again.
#[test]
fn a_peak_above_the_pool_leaves_the_step_the_whole_pool() {
    for host in [pool(), mac()] {
        let unit = step("unit", "memcap_gb=60\nmemory_per_job_mib=1024");
        set(&host, |c| c.step_peak_runs = Some(1));
        ended(&host, 1, StepStatus::Pass, 47 * GIB);
        assert_eq!(reserved(&host, "gate", &unit), 48 * GIB);
        ended(&host, 2, StepStatus::Fail, 60 * GIB);
        let held = ask(&host.build().client(|| {}), "gate", &unit).unwrap();
        assert_eq!(held.reserved, 48 * GIB);
        assert!(host.build().client(|| {}).take(1, false).is_none());
        drop(held);
        ended(&host, 3, StepStatus::Pass, GIB);
        assert!(reserved(&host, "gate", &unit) < 48 * GIB);
    }
}

/// hgl-ai#4491: with a pool of all memory less the reserve, what is free is always less.
#[test]
fn a_step_that_asks_for_the_whole_pool_starts_alone_with_what_is_free() {
    let host = Host::with_sample(24 * GIB, || {
        Ok(super::capacity::Capacity { bytes: 23 * GIB })
    });
    let unit = step("unit", "memcap_gb=44\nmemory_per_job_mib=1024");
    ended(&host, 1, StepStatus::Pass, 30 * GIB);
    let (client, other) = (host.build().client(|| {}), host.build().client(|| {}));
    let held = other.take(GIB, false).unwrap();
    assert!(ask(&client, "gate", &unit).is_none());
    drop(held);
    let grant = ask(&client, "gate", &unit).unwrap();
    assert_eq!((grant.reserved, grant.jobs), (24 * GIB, 8));
    assert!(other.take(1, false).is_none());
}

#[test]
fn a_start_reserves_what_the_records_show() {
    let host = pool();
    let build = json!({"id":"20261201-100000-aaaaaa","host":"h","repo":"demo","unit":"common",
        "purpose":"gate","ended_at":"20261201T100005Z",
        "steps":[{"name":"unit","status":"pass","peak_bytes":GIB}]});
    host.learn(std::slice::from_ref(&build), "h");
    let scope = super::peaks::scope(&build);
    assert_eq!(
        reserved(&host, &scope, &step("unit", "")),
        GIB + (256 << 20)
    );
}
