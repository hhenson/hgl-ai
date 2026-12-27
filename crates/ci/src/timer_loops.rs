use std::{collections::BTreeSet, path::Path};

use anyhow::Result;

use crate::{
    common::{CountCheck, Counts, line_of, prefix, read, tracked},
    rust_source::{cfg_spans, mask, matching_delimiter, production_files},
    test_time::{feature_only, integration_only_file},
};

const CHECK: CountCheck = CountCheck {
    label: "timer-loops",
    baseline: "ci/timer-loops-baseline.tsv",
    kinds: &["loop", "timer-unit"],
};

// Q3 option a keeps component-internal waits within their owner.
const ALLOWED_WAITS: &[(&str, &str, &str)] = &[
    (
        "crates/install/src/host/deploy/round.rs",
        "wait_for_evidence",
        "bounded deployment journal and daemon readiness checks",
    ),
    // Heartbeats
    (
        "crates/gh/src/land/service.rs",
        "watch",
        "lander heartbeat and missed input recovery (#2152)",
    ),
    (
        "crates/build/src/service/ownership.rs",
        "lane_loop",
        "builder lease refresher",
    ),
    (
        "crates/build/src/service/queue.rs",
        "pull",
        "inbox read error backoff",
    ),
    (
        "crates/install/src/host.rs",
        "serve",
        "host agent heartbeat and open operation readiness",
    ),
    (
        "crates/bridge/src/service.rs",
        "heartbeat_loop",
        "bridge host heartbeat",
    ),
    (
        "crates/build/src/service/ownership.rs",
        "acquire",
        "outgoing builder handover wait",
    ),
    (
        "crates/build/src/service/heartbeat.rs",
        "run",
        "builder heartbeat",
    ),
    (
        "crates/build/src/service/queue.rs",
        "run",
        "builder queue at capacity",
    ),
    (
        "crates/build/src/service/queue.rs",
        "dispatch",
        "job keepalive",
    ),
    (
        "crates/gh/src/power.rs",
        "run",
        "coordinator main-node heartbeat and power recovery",
    ),
    // Lease refreshes and ack keepalives
    (
        "crates/bridge/src/lib.rs",
        "serve_inbox",
        "seat in_progress keepalive and handover/shutdown/deferred/cleanup waits",
    ),
    (
        "crates/bridge/src/lib.rs",
        "fetch_inbox",
        "bridge inbox fetch retry backoff",
    ),
    (
        "crates/bus/src/reader.rs",
        "past_the_limit",
        "bounded reader open backoff at the consumer limit",
    ),
    (
        "crates/roles/src/precheck.rs",
        "serve",
        "bridge precheck seat lease refresh",
    ),
    (
        "crates/roles/src/precheck.rs",
        "serve_request",
        "single precheck request completion poll",
    ),
    (
        "crates/roles/src/screen.rs",
        "run_screen",
        "bridge screen seat lease refresh",
    ),
    (
        "crates/roles/src/screen.rs",
        "run",
        "bridge screen hub retry backoff",
    ),
    (
        "crates/bridge/src/service.rs",
        "lease_loop",
        "bridge seat lease refresh loop",
    ),
    (
        "crates/gh/src/lock.rs",
        "lease_every",
        "coordinator lock acquire poll",
    ),
    (
        "crates/gh/src/lock.rs",
        "keep",
        "coordinator lock lease refresh",
    ),
    (
        "crates/hgl-ai/src/cmd/note.rs",
        "keep_lease",
        "CLI note-wait lease refresh",
    ),
    (
        "crates/install/src/forge/staging.rs",
        "acquire",
        "forge staging lease refresh",
    ),
    (
        "crates/release/src/release_back/store.rs",
        "keep_release_lease",
        "release-back lease refresh",
    ),
    (
        "crates/release/src/release_back/store.rs",
        "acquire_release_lease_waiting",
        "release-back lease acquire poll",
    ),
    // CAS / hub / network / Slack / P1 retry backoffs
    (
        "crates/bridge/src/dispatch.rs",
        "fetch_loop",
        "bridge dispatcher hub retry backoff",
    ),
    (
        "crates/roles/src/soft_limit.rs",
        "beside",
        "running turn's soft deadline and its event's hub retry backoff",
    ),
    (
        "crates/roles/src/silence.rs",
        "observe",
        "agent inactivity deadline and operator alert retry backoff (#5672)",
    ),
    (
        "crates/bridge/src/inbox_record.rs",
        "sync_release_tries",
        "durable release nak retry backoff",
    ),
    (
        "crates/bridge/src/inbox_record.rs",
        "persist_pending_releases",
        "pending release retry backoff",
    ),
    (
        "crates/bridge/src/inbox_record.rs",
        "sync_watch_tries",
        "watch record nak retry backoff",
    ),
    (
        "crates/bridge/src/seat_lease.rs",
        "take_seat",
        "seat lease acquisition retry backoff",
    ),
    (
        "crates/bridge/src/seat_lease.rs",
        "read_lease_timing",
        "hub retry backoff until the seat lease lifetime is known (#5857)",
    ),
    (
        "crates/bus/src/decision.rs",
        "append_decision",
        "CAS retry backoff",
    ),
    ("crates/bus/src/hosts.rs", "tree_merge", "CAS retry backoff"),
    (
        "crates/bus/src/hosts.rs",
        "tree_del_of",
        "CAS retry backoff",
    ),
    (
        "crates/bus/src/leases.rs",
        "advance_end_record",
        "CAS retry backoff",
    ),
    (
        "crates/bus/src/screen.rs",
        "reserve_rule_id",
        "CAS retry backoff",
    ),
    (
        "crates/bus/src/state.rs",
        "append_line_inner",
        "CAS retry backoff",
    ),
    ("crates/bus/src/usage.rs", "usage_put", "CAS retry backoff"),
    (
        "crates/bus/src/usage.rs",
        "usage_history_written",
        "CAS retry backoff",
    ),
    (
        "crates/bus/src/usage.rs",
        "usage_forget",
        "CAS retry backoff",
    ),
    (
        "crates/bus/src/usage.rs",
        "usage_supersede",
        "CAS retry backoff",
    ),
    (
        "crates/bus/src/usage.rs",
        "usage_quota_refusal",
        "CAS retry backoff",
    ),
    (
        "crates/bus/src/usage.rs",
        "usage_provider_turn",
        "CAS retry backoff",
    ),
    (
        "crates/console/src/service.rs",
        "p1_loop",
        "console P1 notification retry backoff",
    ),
    (
        "crates/console/src/service.rs",
        "fold_loop",
        "console hub reconnect backoff",
    ),
    (
        "crates/console/src/service.rs",
        "spawn_persist",
        "console CAS/hub persist retry backoff",
    ),
    (
        "crates/console/src/service.rs",
        "restore_disk_with",
        "console disk restore retry backoff",
    ),
    (
        "crates/console/src/service.rs",
        "start_background",
        "console initial hub connect backoff",
    ),
    (
        "crates/gh/src/coord/harvest.rs",
        "watch",
        "harvest subscriber hub reconnect backoff",
    ),
    (
        "crates/gh/src/coord/fleet_health.rs",
        "watch",
        "fleet-health subscriber hub reconnect backoff",
    ),
    ("crates/gh/src/store.rs", "put_latest", "CAS retry backoff"),
    (
        "crates/gh/src/store.rs",
        "append_bounded",
        "CAS retry backoff",
    ),
    ("crates/gh/src/store.rs", "append_once", "CAS retry backoff"),
    ("crates/gh/src/store.rs", "put_fresh", "CAS retry backoff"),
    (
        "crates/slack/src/lib.rs",
        "run",
        "Slack Socket Mode reconnect backoff",
    ),
    (
        "crates/slack/src/lib.rs",
        "clear_startup",
        "Slack startup status retry backoff",
    ),
    (
        "crates/slack/src/lib.rs",
        "pause",
        "Slack Socket Mode retry backoff",
    ),
    (
        "crates/slack/src/lib.rs",
        "drain_feed",
        "Slack owner feed retry backoff",
    ),
    (
        "crates/slack/src/web.rs",
        "post",
        "Slack API rate-limit Retry-After wait",
    ),
    // Process / cgroup / cap / upgrade / handover / startup / CLI polls and shutdown/TLS timeouts
    (
        "crates/bridge/src/lock.rs",
        "registry",
        "worktree registry lock poll",
    ),
    (
        "crates/bridge/src/lock.rs",
        "patient_turn",
        "bounded turn lock retry while a forked child may still hold the descriptor",
    ),
    (
        "crates/bridge/src/note_send.rs",
        "serve_exchange",
        "one-shot drain grace after the turn stops",
    ),
    (
        "crates/seats/src/proc.rs",
        "run_with_env",
        "process cgroup poll and shutdown grace timeout",
    ),
    (
        "crates/seats/src/proc.rs",
        "gone_within",
        "process group exit poll",
    ),
    (
        "crates/build/src/admit.rs",
        "admit",
        "builder admission: a follower polls the identical running build (BUILD-26)",
    ),
    (
        "crates/build/src/exec/launch.rs",
        "leader_token",
        "leader token handoff poll",
    ),
    (
        "crates/build/src/exec/ssh.rs",
        "run_with_timeout",
        "SSH child exit poll",
    ),
    (
        "crates/build/src/exec/ssh.rs",
        "connect_via",
        "SSH control socket poll",
    ),
    (
        "crates/build/src/exec/ssh.rs",
        "supervise",
        "SSH remote build cancel/exit poll",
    ),
    (
        "crates/build/src/exec/ssh.rs",
        "fetch",
        "SSH fetch child exit poll",
    ),
    (
        "crates/build/src/exec/ssh.rs",
        "run_step",
        "SSH step child exit poll",
    ),
    (
        "crates/build/src/exec/toolchain.rs",
        "lock",
        "toolchain lock file poll",
    ),
    (
        "crates/build/src/log.rs",
        "serve",
        "build log tailer drain poll",
    ),
    (
        "crates/build/src/service.rs",
        "await_wake",
        "builder lane shutdown wake poll",
    ),
    (
        "crates/build/src/service/ownership.rs",
        "finish_handed_over",
        "outgoing builder handover drain deadline",
    ),
    (
        "crates/build/src/service/publication.rs",
        "publish",
        "builder publication retry",
    ),
    (
        "crates/bus/src/build.rs",
        "next_build_reply",
        "build reply wait poll",
    ),
    (
        "crates/bus/src/build.rs",
        "poll_ordinary_reply",
        "build reply wait poll",
    ),
    (
        "crates/bus/src/timers.rs",
        "retry_held",
        "timer generator lease poll",
    ),
    (
        "crates/bus/src/upgrade.rs",
        "replaced",
        "binary replacement watch poll",
    ),
    (
        "crates/cap/src/container.rs",
        "reap",
        "wait for the reserved cgroup subtree to empty",
    ),
    (
        "crates/cap/src/container.rs",
        "kill_carriers",
        "cgroup carrier drain poll",
    ),
    (
        "crates/cap/src/container.rs",
        "empty_session",
        "systemd scope session drain poll",
    ),
    (
        "crates/cap/src/lib.rs",
        "scope_runs",
        "cap scope startup poll",
    ),
    ("crates/cap/src/lib.rs", "run_quiet", "cap quiet child poll"),
    ("crates/cap/src/lib.rs", "drain", "cap output drain poll"),
    (
        "crates/cap/src/lib.rs",
        "supervise",
        "cap child supervision poll",
    ),
    (
        "crates/cap/src/lib.rs",
        "supervise_profile",
        "macOS step profile supervision and drain poll",
    ),
    (
        "crates/cap/src/procs/macos.rs",
        "recover",
        "macOS step profile takeover drain poll",
    ),
    (
        "crates/cap/src/lib.rs",
        "drain_session",
        "cap session process drain poll",
    ),
    (
        "crates/cap/src/remote_helper.rs",
        "wait_while",
        "remote helper session drain poll",
    ),
    (
        "crates/console/src/service.rs",
        "run",
        "console TLS certificate reload wait",
    ),
    (
        "crates/console/src/service.rs",
        "serve_until",
        "console HTTP shutdown grace timeout",
    ),
    (
        "crates/gh/src/gate.rs",
        "read_back",
        "gate read-back propagation wait",
    ),
    (
        "crates/gh/src/land.rs",
        "report_wait",
        "CLI landing helper progress wait",
    ),
    (
        "crates/gh/src/land.rs",
        "wait_for_table",
        "CLI landing helper table poll",
    ),
    (
        "crates/gh/src/land.rs",
        "wait_for_hold",
        "CLI landing helper hold poll",
    ),
    (
        "crates/gh/src/land.rs",
        "land_locked_inner",
        "CLI merge/check wait poll",
    ),
    (
        "crates/gh/src/land.rs",
        "main_with",
        "CLI landing helper retry pause",
    ),
    ("crates/gh/src/merge.rs", "next", "CLI merge check poll"),
    (
        "crates/hgl-ai/src/cmd/bridge.rs",
        "wait_for_seats",
        "CLI bridge drain poll",
    ),
    (
        "crates/hgl-ai/src/cmd/build.rs",
        "wait_for_pending_term",
        "CLI signal drain wait",
    ),
    (
        "crates/hgl-ai/src/cmd/build.rs",
        "gate",
        "CLI build gate poll",
    ),
    (
        "crates/hgl-ai/src/cmd/build.rs",
        "wait",
        "CLI build wait poll",
    ),
    (
        "crates/hgl-ai/src/cmd/build.rs",
        "recorded_within",
        "CLI poll for a sent job's hub record (hgl-ai#1530)",
    ),
    (
        "crates/hgl-ai/src/cmd/gh/crossing.rs",
        "stop",
        "CLI landing helper stop deadline",
    ),
    (
        "crates/hgl-ai/src/cmd/gh/release_back.rs",
        "run",
        "CLI release-back single-pass check poll",
    ),
    (
        "crates/hgl-ai/src/cmd/gh/release_back.rs",
        "publish_selected",
        "CLI release publish and bump wait for checks on one requested version (#925)",
    ),
    (
        "crates/hgl-ai/src/cmd/precheck/judgement/remote.rs",
        "run",
        "precheck request completion poll",
    ),
    (
        "crates/ci/src/image/builder_test.rs",
        "wait_for",
        "role image builder test fixture startup poll",
    ),
    (
        "crates/install/src/forge/backup.rs",
        "snapshot_hub_store",
        "cold snapshot file scan pause",
    ),
    (
        "crates/install/src/hub.rs",
        "read_boundary",
        "CLI hub boundary canary poll",
    ),
    (
        "crates/install/src/server.rs",
        "wait_port",
        "hub startup port wait poll",
    ),
    (
        "crates/install/src/server.rs",
        "provision_locked",
        "hub start: registry lock wait and provisioning retry (run_hub)",
    ),
    (
        "crates/install/src/service/ab_units.rs",
        "wait_drained",
        "systemd A/B unit drain poll",
    ),
    (
        "crates/install/src/sys.rs",
        "sleep",
        "system trait sleep wrapper",
    ),
    (
        "crates/install/src/sys.rs",
        "probe_hub",
        "install hub startup probe poll",
    ),
    (
        "crates/install/src/sys.rs",
        "probe_once",
        "install hub TCP probe poll",
    ),
    (
        "crates/install/src/sys.rs",
        "exec",
        "install command retry pause",
    ),
    (
        "crates/install/src/system.rs",
        "wait_port",
        "install port readiness poll",
    ),
    // One deadline bounds it; a listening port sends no event.
    (
        "crates/install/src/system.rs",
        "answers_within",
        "printed install steps' hub readiness poll",
    ),
    (
        "crates/owner/src/lib.rs",
        "wait_folded",
        "CLI owner thread fold poll",
    ),
    (
        "crates/release/src/bump/execute.rs",
        "wait",
        "CLI release workflow poll",
    ),
    (
        "crates/release/src/release.rs",
        "watch_runs",
        "CLI release workflow run poll",
    ),
    (
        "crates/seatbelt/src/fetch_env.rs",
        "wait_bounded",
        "fetch sandbox pipe drain poll",
    ),
    (
        "crates/seatbelt/src/fetch_env.rs",
        "wait_pipe_or_sleep",
        "fetch sandbox pipe wait",
    ),
    (
        "crates/test-hub/src/lib.rs",
        "stop_graceful",
        "test-hub process shutdown poll",
    ),
    (
        "crates/test-hub/src/lib.rs",
        "wait_for_ports",
        "test-hub port startup poll",
    ),
    ("crates/tree/src/work.rs", "take", "worktree lock poll"),
    // Scheduler's own clock
    (
        "crates/bus/src/scheduler.rs",
        "run_service",
        "scheduler service's own tick clock",
    ),
];

fn imported_short_names(no_comments: &str) -> (BTreeSet<&str>, bool) {
    let mut names = BTreeSet::new();
    let mut alias = false;
    for m in re!(r"\buse\s+[^;]*\btokio\s*::\s*time\b[^;]*;").find_iter(no_comments) {
        alias |= re!(r"\btokio\s*::\s*time\s*(?:;|as\s+time\b|\{\s*self\b)").is_match(m.as_str());
        for name in re!(r"\b(?:interval|interval_at|sleep|sleep_until)\b").find_iter(m.as_str()) {
            names.insert(name.as_str());
        }
    }
    for m in re!(r"\buse\s+[^;]*\bstd\s*::\s*thread\b[^;]*;").find_iter(no_comments) {
        if re!(r"\bsleep\b").is_match(m.as_str()) {
            names.insert("sleep");
        }
    }
    (names, alias)
}

fn fn_body_spans(code: &str) -> Vec<(usize, usize, &str)> {
    let mut spans = Vec::new();
    for m in re!(r#"(?m)^[ \t]*(?:pub(?:\s*\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:const\s+)?(?:extern\s+"[^"]*"\s+)?fn\s+([A-Za-z_]\w*)\b"#).captures_iter(code) {
        let end = m.get(0).unwrap().end();
        let Some(open) = code[end..].find('(').map(|i| i + end) else { continue; };
        let Some(mut i) = matching_delimiter(code, open, b'(', b')').map(|i| i + 1) else { continue; };
        let mut angle: usize = 0;
        let mut bracket: usize = 0;
        let bytes = code.as_bytes();
        while let Some(&byte) = bytes.get(i) {
            match byte {
                b'<' => angle += 1,
                b'>' => angle = angle.saturating_sub(1),
                b'[' => bracket += 1,
                b']' => bracket = bracket.saturating_sub(1),
                b'(' if bracket == 0 => {
                    let Some(end) = matching_delimiter(code, i, b'(', b')') else { break; };
                    i = end;
                }
                b';' if angle == 0 && bracket == 0 => break,
                b'{' if angle == 0 && bracket == 0 => {
                    if let Some(close) = matching_delimiter(code, i, b'{', b'}') {
                        spans.push((i, close, m.get(1).unwrap().as_str()));
                    }
                    break;
                }
                _ => {}
            }
            i += 1;
        }
    }
    spans
}

fn timer_offsets(no_comments: &str, code: &str) -> BTreeSet<usize> {
    let mut offsets = re!(r"\b(?:tokio\s*::\s*time\s*::\s*(?:interval|interval_at|sleep|sleep_until)|(?:std\s*::\s*)?thread\s*::\s*sleep)\s*\(")
        .find_iter(code).map(|m| m.start()).collect::<BTreeSet<_>>();
    let (names, time_alias) = imported_short_names(no_comments);
    if time_alias {
        offsets.extend(
            re!(r"\btime\s*::\s*(?:interval|interval_at|sleep|sleep_until)\s*\(")
                .find_iter(code)
                .map(|m| m.start()),
        );
    }
    if !names.is_empty() {
        for m in re!(r"\b(interval|interval_at|sleep|sleep_until)\s*\(").captures_iter(code) {
            let i = m.get(0).unwrap().start();
            if names.contains(&m[1])
                && !code[..i].ends_with(['.', ':'])
                && !re!(r"\bfn\s+$").is_match(prefix(code, i, 12))
            {
                offsets.insert(i);
            }
        }
    }
    offsets
}

fn unit_offsets(text: &str) -> Vec<usize> {
    re!(r"\[Timer\]|(?:\\n)?(?:OnCalendar|OnUnitActiveSec|OnUnitInactiveSec|StartCalendarInterval|StartInterval)\b")
        .find_iter(text).filter(|m| {
            m.as_str().starts_with(['[', '\\']) || text.as_bytes()[..m.start()].last()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && *c != b'_')
        }).map(|m| m.start()).collect()
}

fn record(found: &mut Counts, path: &str, kind: &'static str, text: &str, offsets: &[usize]) {
    if let Some(&first) = offsets.first() {
        found
            .entry(path.to_owned())
            .or_default()
            .insert(kind, (offsets.len(), line_of(text, first)));
    }
}

fn scan(root: &Path) -> Result<Counts> {
    let files = tracked(root, &["crates", "packaging"])?;
    let rust_files = files
        .iter()
        .filter(|path| path.ends_with(".rs"))
        .cloned()
        .collect();
    let mut found = Counts::new();
    for (path, source) in production_files(root, &rust_files, None)? {
        if integration_only_file(&source.code, &source.no_comments) {
            continue;
        }
        let spans = cfg_spans(&source.no_comments, feature_only);
        let no_comments = mask(&source.no_comments, &spans);
        let code = mask(&source.code, &spans);
        let functions = fn_body_spans(&code);
        let lines: Vec<_> = no_comments.lines().collect();
        let loops = timer_offsets(&no_comments, &code)
            .into_iter()
            .filter(|&offset| {
                let function = functions
                    .iter()
                    .filter(|&&(start, end, _)| start <= offset && offset <= end)
                    .min_by_key(|&&(start, end, _)| end - start)
                    .map_or("<top>", |&(_, _, name)| name);
                if ALLOWED_WAITS
                    .iter()
                    .any(|&(file, name, _)| file == path && name == function)
                {
                    return false;
                }
                let line = lines.get(line_of(&code, offset) - 1).copied().unwrap_or("");
                !(path == "crates/seats/src/usage.rs"
                    && function == "run"
                    && line.contains("sleep_until(earliest)"))
            })
            .collect::<Vec<_>>();
        record(&mut found, &path, "loop", &code, &loops);
        // The checker's pattern names the directives it detects.
        if path != "crates/ci/src/timer_loops.rs" {
            record(
                &mut found,
                &path,
                "timer-unit",
                &no_comments,
                &unit_offsets(&no_comments),
            );
        }
    }
    for path in files.iter().filter(|path| path.starts_with("packaging/")) {
        let text = read(root, path)?;
        record(&mut found, path, "timer-unit", &text, &unit_offsets(&text));
    }
    Ok(found)
}

pub(crate) fn run(root: &Path, print: bool) -> Result<u8> {
    CHECK.run(root, print, || scan(root))
}
