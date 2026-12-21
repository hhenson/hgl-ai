use super::*;

/// A role's publish permissions, allow and deny. `None`: no limits (admin). What a user
/// may subscribe to is its own: [`subscribe_allow`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Permissions {
    pub publish_allow: Vec<String>,
    pub publish_deny: Vec<String>,
}

/// What the user with public key `nkey` may subscribe to: its own inbox prefix
/// ([`hgl_ai_proto::user_inbox`]; the viewer's is [`VIEWER_INBOX`], which the console's
/// page uses), never `_INBOX.>`, where every client's JetStream and KV replies would be
/// (the console's sessions, threads, notes; hgl-ai#111).
pub fn subscribe_allow(role: Role, nkey: &str) -> Vec<String> {
    let inbox = if role == Role::Viewer {
        VIEWER_INBOX.to_string()
    } else {
        hgl_ai_proto::user_inbox(nkey)
    };
    vec![format!("{inbox}.>")]
}

/// The buckets the viewer reads: the telemetry (docs/owner.md §3). Not `HGL_TREES`: its
/// records hold the trees' paths; the page reads the trees from `HGL_STATE/tasks`.
pub const VIEWER_BUCKETS: [&str; 6] = [KV_HOSTS, KV_STATE, KV_METRICS, KV_BUILD, KV_USAGE, KV_CAPS];

/// Buckets the viewer read in an earlier version (`HGL_TREES` until hgl-ai#173). A viewer
/// consumer made then may still deliver there: `doctor` audits them and `server install`
/// retires them ([`crate::hub::retire_viewer_consumers`]).
pub const VIEWER_RETIRED_BUCKETS: [&str; 1] = [KV_TREES];

/// The buckets whose consumers `doctor` audits: what the viewer reads and once read.
pub fn viewer_audit_buckets() -> impl Iterator<Item = &'static str> {
    VIEWER_BUCKETS.into_iter().chain(VIEWER_RETIRED_BUCKETS)
}

/// The streams the one-account roles direct-get from (the denies below narrow some per
/// role): every stream and bucket but `HGL_SCREEN` (the screen roles') and the canary.
fn direct_streams() -> Vec<String> {
    let buckets = [
        KV_STATE,
        KV_HOSTS,
        KV_TREES,
        KV_LOCKS,
        KV_ENDED,
        KV_THREADS,
        KV_METRICS,
        KV_CONSOLE,
        KV_USAGE,
        KV_BUILD,
        KV_SLACK,
        KV_VERDICTS,
        KV_PRECHECK,
        KV_CAPS,
        hgl_ai_bus::timers::KV_TIMERS,
    ];
    [
        STREAM_NOTES,
        STREAM_OWNER,
        STREAM_USAGE,
        hgl_ai_proto::STREAM_ROUTING,
    ]
    .map(String::from)
    .into_iter()
    .chain(buckets.map(kv))
    .collect()
}

pub fn permissions(role: Role) -> Option<Permissions> {
    match role {
        Role::Admin => return None,
        Role::Viewer => return Some(viewer()),
        // Host operations and delegated recipe writes require isolated replies.
        Role::Host | Role::HostRestart | Role::ReviewRecipe => {
            return Some(Permissions {
                publish_allow: Vec::new(),
                publish_deny: vec![">".into()],
            });
        }
        Role::Screen
        | Role::ScreenRules
        | Role::PrecheckRules
        | Role::Precheck
        | Role::ControllerBridge
        | Role::Scheduler
        | Role::ForgeAdaptor
        | Role::ForgeBackup => {
            return Some(Permissions {
                publish_allow: role_services(role).into_iter().map(|s| s.subject).collect(),
                publish_deny: Vec::new(),
            });
        }
        _ => {}
    }
    let slack_bucket = kv(KV_SLACK);
    if role == Role::Slack {
        let mut publish_allow = vec![
            SLACK_OWNER_FILTER.into(),
            format!("$KV.{KV_SLACK}.>"),
            format!("$KV.{KV_STATE}.{}", hgl_ai_proto::SLACK_STARTUP_KEY),
            format!("$JS.API.STREAM.INFO.{}", kv(KV_STATE)),
            format!("$JS.API.STREAM.INFO.{slack_bucket}"),
            format!("$JS.API.DIRECT.GET.{slack_bucket}.>"),
            format!("$JS.API.STREAM.MSG.GET.{slack_bucket}"),
            format!("$JS.API.STREAM.INFO.{STREAM_OWNER}"),
            format!("$JS.API.STREAM.MSG.GET.{STREAM_OWNER}"),
        ];
        for feed in [SLACK_FEED, SLACK_STATUS_FEED] {
            publish_allow.extend([
                format!("$JS.API.CONSUMER.CREATE.{STREAM_OWNER}.{feed}"),
                format!("$JS.API.CONSUMER.INFO.{STREAM_OWNER}.{feed}"),
                format!("$JS.API.CONSUMER.MSG.NEXT.{STREAM_OWNER}.{feed}"),
                format!("$JS.ACK.{STREAM_OWNER}.{feed}.>"),
            ]);
        }
        return Some(Permissions {
            // The role boundary canary (`doctor`, `hub boundary`).
            publish_allow: publish_allow.into_iter().chain(canary_legacy()).collect(),
            publish_deny: Vec::new(),
        });
    }
    // Reads everyone needs: stream and bucket lookups, consumer state, and flow control
    // for older clients' ordered consumers.
    let mut allow: Vec<String> = [
        "$JS.API.INFO",
        "$JS.API.STREAM.INFO.*",
        "$JS.API.STREAM.NAMES",
        "$JS.API.STREAM.MSG.GET.*",
        "$JS.API.CONSUMER.INFO.*.*",
        "$JS.FC.>",
    ]
    .map(String::from)
    .to_vec();
    // Direct gets by stream, never the canary's (its keys only, `canary_legacy`): a
    // deny cannot carve the bare form out of a wildcard without the keys too (r6 on #192).
    for s in direct_streams() {
        allow.extend([
            format!("$JS.API.DIRECT.GET.{s}"),
            format!("$JS.API.DIRECT.GET.{s}.>"),
        ]);
    }
    let buckets = [
        KV_STATE,
        KV_HOSTS,
        KV_TREES,
        KV_LOCKS,
        KV_ENDED,
        KV_THREADS,
        KV_METRICS,
        KV_USAGE,
        KV_BUILD,
        KV_VERDICTS,
    ];
    // The usage history (PROTO-24) is read by every role through short-lived consumers.
    let mut streams: Vec<String> = vec![
        STREAM_NOTES.to_string(),
        STREAM_USAGE.to_string(),
        hgl_ai_proto::STREAM_ROUTING.to_string(),
    ];
    streams.extend(buckets.iter().map(|b| kv(b)));
    if role == Role::Console {
        streams.push(STREAM_OWNER.to_string());
        streams.push(kv(KV_CONSOLE));
    }
    // The turn records (hgl-ai#728 phase 3): read by the console's hub user, and by the
    // controller's and the coordinator's for `backtest archive` (hgl-ai#1861).
    let reads_turns = matches!(role, Role::Console | Role::Controller | Role::Coord);
    if reads_turns {
        streams.push(STREAM_TURNS.to_string());
    }
    for s in &streams {
        allow.extend(consumers_on(s));
    }
    for b in buckets {
        allow.push(format!("$JS.API.CONSUMER.MSG.NEXT.{}.*", kv(b)));
    }
    // The role boundary canary's probe, pulled through a consumer (`hub boundary`).
    allow.extend(canary_legacy());
    // `doctor` lists the consumers on the telemetry streams (durables the viewer made).
    allow.extend(viewer_audit_buckets().map(|b| format!("$JS.API.CONSUMER.LIST.{}", kv(b))));
    if reads_turns {
        allow.extend(pull_from(STREAM_TURNS));
    }
    allow.extend(pull_from(STREAM_NOTES));
    allow.extend(pull_from(hgl_ai_proto::STREAM_ROUTING));
    allow.push(format!("$JS.API.CONSUMER.MSG.NEXT.{STREAM_USAGE}.*"));
    // The owner's subjects; denied to every client but the console.
    let owner = vec![
        format!("{OWNER_PREFIX}.>"),
        format!("{OWNER_NOTES_PREFIX}.>"),
        format!("$KV.{KV_THREADS}.>"),
    ];
    let mut deny = Vec::new();
    match role {
        Role::Seat | Role::Lander | Role::Controller | Role::Coord | Role::Builder => {
            allow.push(format!("$KV.{KV_SCREEN}.intake.>"));
            allow.push(format!("{SUBJECT_PREFIX}.*"));
            allow.push(format!("{CONSOLE_PREFIX}.>"));
            for b in [KV_STATE, KV_HOSTS, KV_TREES, KV_LOCKS, KV_ENDED, KV_USAGE] {
                allow.push(format!("$KV.{b}.>"));
            }
            // Usage records and their history (PROTO-23).
            allow.push(format!("{USAGE_PREFIX}.>"));
            // The bridge's turn records (hgl-ai#728 phase 3).
            allow.push(format!("{}.>", hgl_ai_proto::turns::TURNS_PREFIX));
            // `HGL_BUILD`: run summaries, and active configuration for the dedicated lander.
            allow.push(format!("$KV.{KV_BUILD}.run.>"));
            allow.push(format!("$KV.{KV_BUILD}.landing.>"));
            if role == Role::Lander {
                allow.extend([
                    format!("$KV.{KV_BUILD}.recipe.>"),
                    format!("$KV.{KV_BUILD}.review-recipe.>"),
                    format!("$KV.{KV_BUILD}.release.>"),
                    format!("$KV.{KV_BUILD}.release-back.>"),
                    format!("$KV.{KV_BUILD}.release-back-epoch.>"),
                ]);
            }
            if role == Role::Controller {
                allow.push(format!("$KV.{KV_BUILD}.review-recipe.>"));
                // The capability table the controller writes with the owner (hgl-ai#1069).
                allow.push(format!("$KV.{KV_CAPS}.>"));
            }
            if role == Role::Builder {
                allow.push(format!("$KV.{KV_VERDICTS}.>"));
                allow.push(format!("{BUILDER_NOTES_PREFIX}.*"));
                allow.push(format!("$KV.{KV_BUILD}.{COMPLETION_KEYS}"));
            }
            if role == Role::Coord {
                allow.push(hgl_ai_proto::GATE_SPEED_PAGE.into());
                allow.push(format!("$KV.{KV_BUILD}.nightly.>"));
                allow.push(format!("{}.>", hgl_ai_proto::ROUTING_PREFIX));
                allow.push(format!("$KV.{KV_METRICS}.>"));
                allow.push(format!("$KV.{KV_PRECHECK}.counter.>"));
                allow.push(format!("{BUILD_RECOVERY_NOTES_PREFIX}.*"));
            }
            // The local build verdicts the merge gate reads: only a builder's user writes
            // them, from the builds it ran (BUILD-15); a seat's is refused (hgl-ai#16).
            let verdicts = format!("$KV.{KV_STATE}.{VERDICT_PREFIX}>");
            // Legacy clients still read `HGL_OWNER` through short-lived consumers.
            allow.push(format!("$JS.API.CONSUMER.CREATE.{STREAM_OWNER}"));
            allow.push(format!("$JS.API.CONSUMER.MSG.NEXT.{STREAM_OWNER}.*"));
            deny.extend(owner);
            if role != Role::Builder {
                deny.push(verdicts);
            }
            if role != Role::Coord {
                deny.push(format!("$KV.{KV_STATE}.{}", hgl_ai_proto::GATE_SPEED_KEYS));
                deny.push(format!("$KV.{KV_STATE}.authors.>"));
                // The coordinator's answers to a seat's gate asks (hgl-ai#2471).
                deny.push(format!("$KV.{KV_STATE}.{}", hgl_ai_proto::GATE_ANSWER_KEYS));
                deny.push(format!("$KV.{KV_STATE}.{}", hgl_ai_proto::capacity::KEY));
                deny.push(format!(
                    "$KV.{KV_STATE}.{}",
                    hgl_ai_proto::KEY_COORD_OPERATOR
                ));
                deny.push(format!(
                    "$KV.{KV_STATE}.{}",
                    hgl_ai_proto::KEY_COORD_TASK_HEADS
                ));
                deny.push(format!("$KV.{KV_STATE}.idle-intake.>"));
            }
            deny.push(format!(
                "$KV.{KV_STATE}.{}",
                hgl_ai_proto::GATE_SPEED_CONSOLE
            ));
            deny.push(format!("$KV.{KV_STATE}.{}", hgl_ai_proto::OWNER_LAND_KEYS));
            // FORGE-5's finding records: only the controller, the lander and the coordinator
            // write them; a seat or a builder reads them (hgl-ai#833).
            if !matches!(role, Role::Controller | Role::Lander | Role::Coord) {
                deny.push(format!(
                    "$KV.{KV_STATE}.{}.>",
                    hgl_ai_proto::KEY_FORGE_FINDINGS
                ));
            }
            // Only the lander publishes the controller's runbook (hgl-ai#721).
            if role != Role::Lander {
                deny.push(format!("$KV.{KV_STATE}.{}", hgl_ai_proto::LANDER_KEYS));
                let k = hgl_ai_proto::runbook::KEY;
                deny.extend([
                    format!("$KV.{KV_STATE}.{k}"),
                    format!("$KV.{KV_STATE}.{k}.>"),
                ]);
                // And the review policy and its history (hgl-ai#2526).
                deny.extend(
                    [
                        hgl_ai_proto::review_policy::KEY,
                        hgl_ai_proto::review_policy::KEYS,
                    ]
                    .map(|k| format!("$KV.{KV_STATE}.{k}")),
                );
            }
            // Only the controller bridge writes durable release decisions (hgl-ai#764).
            deny.push(format!(
                "$KV.{KV_STATE}.{}",
                hgl_ai_proto::INBOX_RELEASE_KEYS
            ));
            // The controller and console write dynamic schedules, triggers and task sequences.
            if role != Role::Controller {
                deny.extend(
                    [
                        "idle-intake-ack.>",
                        hgl_ai_proto::SCHEDULE_STATE_KEYS,
                        hgl_ai_proto::usage_dispatch::KEY,
                    ]
                    .map(|keys| format!("$KV.{KV_STATE}.{keys}")),
                );
            }
            // The coordinator's responder claims and records sequence starts (hgl-ai#1466).
            if !matches!(role, Role::Controller | Role::Coord) {
                deny.push(format!(
                    "$KV.{KV_STATE}.{}",
                    hgl_ai_proto::SEQUENCE_STATE_KEYS
                ));
            }
            deny.extend(
                [
                    "$JS.API.STREAM.CREATE.>",
                    "$JS.API.STREAM.UPDATE.>",
                    "$JS.API.STREAM.DELETE.>",
                    "$JS.API.STREAM.PURGE.>",
                    "$JS.API.STREAM.MSG.DELETE.>",
                    "$JS.API.CONSUMER.DELETE.>",
                ]
                .map(String::from),
            );
            deny.extend([
                format!("$JS.API.CONSUMER.CREATE.{STREAM_OWNER}.>"),
                format!("$JS.API.CONSUMER.DURABLE.CREATE.{STREAM_OWNER}.*"),
                format!("$JS.API.CONSUMER.MSG.NEXT.{STREAM_OWNER}.console"),
                format!(
                    "$JS.API.CONSUMER.MSG.NEXT.{STREAM_OWNER}.{}",
                    hgl_ai_proto::GATE_SPEED_FEED
                ),
                format!("$JS.API.CONSUMER.MSG.NEXT.{STREAM_OWNER}.{SLACK_FEED}"),
                format!("$JS.API.CONSUMER.MSG.NEXT.{STREAM_OWNER}.{SLACK_STATUS_FEED}"),
                format!("$JS.ACK.{STREAM_OWNER}.>"),
            ]);
            // The console's own state (sessions) is not for agents to read.
            let c = kv(KV_CONSOLE);
            deny.extend([
                format!("$KV.{KV_CONSOLE}.>"),
                format!("$JS.API.DIRECT.GET.{c}"),
                format!("$JS.API.DIRECT.GET.{c}.>"),
                format!("$JS.API.STREAM.MSG.GET.{c}"),
                format!("$JS.API.CONSUMER.CREATE.{c}"),
                format!("$JS.API.CONSUMER.CREATE.{c}.>"),
            ]);
        }
        Role::Console => {
            allow.push(format!(
                "$JS.API.CONSUMER.INFO.{STREAM_OWNER}.{}",
                hgl_ai_proto::GATE_SPEED_FEED
            ));
            allow.push(format!(
                "$JS.ACK.{STREAM_OWNER}.{}.>",
                hgl_ai_proto::GATE_SPEED_FEED
            ));
            allow.push(format!(
                "$KV.{KV_STATE}.{}",
                hgl_ai_proto::GATE_SPEED_CONSOLE
            ));
            allow.push(format!("$KV.{KV_STATE}.{}", hgl_ai_proto::OWNER_LAND_KEYS));
            allow.push(format!("$KV.{KV_BUILD}.run.>"));
            // `tick` notes to the controller, the owner's notes and thread events.
            allow.push(format!("{SUBJECT_PREFIX}.*"));
            allow.extend([
                format!("{OWNER_PREFIX}.thread.*"),
                format!("{SLACK_DIGEST_PREFIX}.*.*"),
                format!("{OWNER_NOTES_PREFIX}.>"),
                format!("$KV.{KV_THREADS}.>"),
            ]);
            allow.extend(pull_from(STREAM_OWNER));
            allow.push(format!("$JS.API.CONSUMER.MSG.NEXT.{}.*", kv(KV_CONSOLE)));
            allow.push(format!("$KV.{KV_STATE}.decisions.log"));
            allow.push(format!("$KV.{KV_CONSOLE}.>"));
            // The capability table the owner (the console) writes with the controller
            // (hgl-ai#1069).
            allow.push(format!("$KV.{KV_CAPS}.>"));
            // Dynamic schedules, manual trigger requests and ordered task plans.
            allow.push(format!(
                "$KV.{KV_LOCKS}.{}",
                hgl_ai_proto::SEQUENCE_LEASE_KEYS
            ));
            allow.extend(
                [
                    hgl_ai_proto::SCHEDULE_STATE_KEYS,
                    hgl_ai_proto::SEQUENCE_STATE_KEYS,
                    hgl_ai_proto::usage_dispatch::KEY,
                ]
                .map(|keys| format!("$KV.{KV_STATE}.{keys}")),
            );
        }
        Role::Viewer
        | Role::Slack
        | Role::Screen
        | Role::ScreenRules
        | Role::PrecheckRules
        | Role::Precheck
        | Role::ControllerBridge
        | Role::Scheduler
        | Role::ForgeAdaptor
        | Role::ForgeBackup
        | Role::ReviewRecipe
        | Role::Host
        | Role::HostRestart
        | Role::Admin => {
            unreachable!()
        }
    }
    // The access table's event subjects (hgl-ai#1006): one per kind, each role only the
    // kinds its row lets it publish, from the table itself.
    for row in access_table() {
        if let Target::Subjects(s) = &row.target
            && s.starts_with(&format!("{}.", hgl_ai_proto::EVENTS_PREFIX))
            && row.of(role).writes()
        {
            allow.push(s.clone());
        }
    }
    // The provisioned event durables (hgl-ai#1006): each role pulls from and
    // acknowledges its own responders' only, as on the account layout.
    let events_feeds = |responders: &[&str]| -> Vec<String> {
        responders
            .iter()
            .flat_map(|r| {
                let c = hgl_ai_proto::responder_consumer(r);
                [
                    format!(
                        "$JS.API.CONSUMER.MSG.NEXT.{}.{c}",
                        hgl_ai_proto::STREAM_EVENTS
                    ),
                    format!("$JS.ACK.{}.{c}.>", hgl_ai_proto::STREAM_EVENTS),
                ]
            })
            .collect()
    };
    match role {
        Role::Coord => allow.extend(events_feeds(&[
            "coordinator",
            "watcher",
            hgl_ai_proto::timer::SCHEDULE_FLEET_HEALTH,
            hgl_ai_proto::timer::SCHEDULE_NIGHTLY,
            hgl_ai_proto::timer::SCHEDULE_GATE_SPEED,
        ])),
        Role::Lander => allow.extend(events_feeds(&[
            "pin-updater",
            "recipe-refresher",
            hgl_ai_proto::timer::SCHEDULE_RELEASE_BACK,
        ])),
        Role::Controller => allow.extend(events_feeds(&["controller"])),
        Role::Console => allow.extend(events_feeds(&["console"])),
        _ => {}
    }
    // Broad legacy message APIs must never bypass the mailbox's key grants.
    for run_bucket in [kv(KV_PRECHECK_REQUESTS), kv(KV_PRECHECK_RUNS)] {
        deny.extend([
            format!("$JS.API.STREAM.MSG.GET.{run_bucket}"),
            format!("$JS.API.STREAM.INFO.{run_bucket}"),
            format!("$JS.API.CONSUMER.INFO.{run_bucket}.*"),
        ]);
    }
    if role == Role::Coord {
        allow.extend(
            role_services(Role::Coord)
                .into_iter()
                .map(|service| service.subject)
                .filter(|subject| {
                    subject.contains(KV_PRECHECK_RUNS) || subject.contains(KV_PRECHECK_REQUESTS)
                }),
        );
    }
    if role == Role::Console {
        let bucket = kv(KV_PRECHECK);
        deny.extend([
            format!("$JS.API.STREAM.INFO.{bucket}"),
            format!("$JS.API.STREAM.MSG.GET.{bucket}"),
            format!("$JS.API.DIRECT.GET.{bucket}"),
            format!("$JS.API.DIRECT.GET.{bucket}.>"),
        ]);
    }
    let screen_bucket = kv(KV_SCREEN);
    deny.extend([
        format!("$JS.API.STREAM.INFO.{screen_bucket}"),
        format!("$JS.API.STREAM.MSG.GET.{screen_bucket}"),
        format!("$JS.API.DIRECT.GET.{screen_bucket}"),
    ]);
    if role == Role::Console {
        // The owner's rule listing (hgl-ai#1786): the rules by key and nothing else.
        allow.push(format!(
            "$JS.API.DIRECT.GET.{screen_bucket}.$KV.{KV_SCREEN}.{}",
            hgl_ai_proto::SCREEN_RULE_KEYS
        ));
    } else {
        deny.push(format!("$JS.API.DIRECT.GET.{screen_bucket}.>"));
    }
    // The canary: its three reads only (`canary_legacy`), not the wildcards' consumer
    // state (r6 on #192).
    deny.push(format!("$JS.API.CONSUMER.INFO.{}.*", kv(KV_CANARY)));
    deny.push(format!("$JS.API.DIRECT.GET.{slack_bucket}"));
    deny.push(format!("$JS.API.STREAM.MSG.GET.{slack_bucket}"));
    // The console can read the link index (links.<scope>.<id>), while the
    // four-token delivery and reverse mapping keys stay with the adapter.
    let private_keys = if role == Role::Console {
        "*.*.*.*"
    } else {
        ">"
    };
    deny.push(format!(
        "$JS.API.DIRECT.GET.{slack_bucket}.$KV.{KV_SLACK}.{private_keys}"
    ));
    if role != Role::Console {
        deny.push(format!("$JS.API.DIRECT.GET.{slack_bucket}.>"));
    }
    Some(Permissions {
        publish_allow: allow,
        publish_deny: deny,
    })
}

/// The `authorization { ... }` block of `nats.conf` for these users: a publish block per
/// role (`SEAT_PUBLISH`), and per user that and its own inbox to subscribe to.
pub fn render_authorization(reg: &Registry) -> String {
    let mut s = String::from("authorization {\n");
    let used: std::collections::BTreeSet<Role> = reg.users.iter().map(|u| u.role).collect();
    let mut vars = BTreeMap::new();
    for role in used.into_iter().filter(|r| *r != Role::Host) {
        let Some(p) = permissions(role) else { continue };
        let var = format!("{}_PUBLISH", role.account());
        let mut publish = format!("allow = {}", conf_list(&p.publish_allow));
        if !p.publish_deny.is_empty() {
            publish.push_str(&format!(", deny = {}", conf_list(&p.publish_deny)));
        }
        s.push_str(&format!("  {var} = {{ {publish} }}\n"));
        vars.insert(role, var);
    }
    s.push_str("  users = [\n");
    for u in &reg.users {
        if u.role == Role::Host {
            s.push_str(&format!(
                "    {{ nkey: \"{}\", permissions: {{ publish: {}, subscribe: {{ allow: {} }} }} }}  # {} ({})\n",
                u.nkey, access_host::permissions(u, false), conf_list(&subscribe_allow(u.role, &u.nkey)), u.name, u.role
            ));
            continue;
        }
        match vars.get(&u.role) {
            Some(v) => s.push_str(&format!(
                "    {{ nkey: \"{}\", permissions: {{ publish: ${v}, subscribe: {{ allow: {} }} }} }}  # {} ({})\n",
                u.nkey,
                conf_list(&subscribe_allow(u.role, &u.nkey)),
                u.name,
                u.role
            )),
            None => s.push_str(&format!(
                "    {{ nkey: \"{}\" }}  # {} ({})\n",
                u.nkey, u.name, u.role
            )),
        }
    }
    if let Some(probe) = &reg.probe {
        s.push_str(&format!(
            "    {{ nkey: \"{probe}\", permissions: {{ publish: {{ deny: [\">\"] }}, subscribe: {{ deny: [\">\"] }} }} }}  # reload probe (no rights)\n"
        ));
    }
    s.push_str("  ]\n}\n");
    s
}
