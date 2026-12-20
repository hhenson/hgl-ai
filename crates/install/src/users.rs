//! Hub users (OWN-5, docs/install.md): every client has its own NKey user with the
//! permissions of its role. The console and Slack publish owner words on separate subjects.
//!
//! The registry `<data_dir>/hub-users.toml` (mode 0600) holds names, roles and public
//! keys only; each credential (the NKey seed) is written once, to a file of mode 0600,
//! and copied to its host by hand. `nats.conf` lists the public keys with their roles'
//! permissions.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use hgl_ai_bus::Credential;
/// The local build verdict bucket, exported independently of `HGL_STATE`.
pub use hgl_ai_proto::build::KV_VERDICTS;
use hgl_ai_proto::build::{COMPLETION_KEYS, KV_BUILD};
use hgl_ai_proto::{
    BUILD_RECOVERY_NOTES_PREFIX, BUILDER_NOTES_PREFIX, CONSOLE_PREFIX, KV_CANARY, KV_CAPS,
    KV_CONSOLE, KV_ENDED, KV_HOSTS, KV_LOCKS, KV_METRICS, KV_PRECHECK, KV_PRECHECK_REQUESTS,
    KV_PRECHECK_RUNS, KV_SCREEN, KV_SLACK, KV_STATE, KV_THREADS, KV_TREES, KV_USAGE,
    OWNER_NOTES_PREFIX, OWNER_PREFIX, SLACK_DIGEST_PREFIX, SLACK_FEED, SLACK_OWNER_FILTER,
    SLACK_STATUS_FEED, STREAM_NOTES, STREAM_OWNER, STREAM_TURNS, STREAM_USAGE, SUBJECT_PREFIX,
    USAGE_PREFIX, VIEWER_INBOX, VIEWER_STATE_KEYS,
};
use serde::{Deserialize, Serialize};

use crate::sys::System;

/// The prefix of the local build verdict keys in `HGL_STATE`.
const VERDICT_PREFIX: &str = "verdict.";
use crate::{Result, io_at, other, token};

mod access_build;
mod access_canary;
mod access_caps;
mod access_events;
mod access_host;
mod access_notes;
mod access_owner;
mod access_scheduler;
mod access_screen;
mod access_slack;
mod access_state;
mod access_turns;
mod access_usage;
mod accounts;
mod audit;
mod registry;
mod single;

pub use accounts::*;
pub use audit::*;
pub use registry::*;
pub use single::*;

fn kv(bucket: &str) -> String {
    format!("KV_{bucket}")
}

/// Create consumers on `stream`: by name, durable, ephemeral.
fn consumers_on(stream: &str) -> [String; 3] {
    [
        format!("$JS.API.CONSUMER.CREATE.{stream}"),
        format!("$JS.API.CONSUMER.CREATE.{stream}.>"),
        format!("$JS.API.CONSUMER.DURABLE.CREATE.{stream}.*"),
    ]
}

/// Pull from and acknowledge consumers of `stream`.
fn pull_from(stream: &str) -> [String; 2] {
    [
        format!("$JS.API.CONSUMER.MSG.NEXT.{stream}.*"),
        format!("$JS.ACK.{stream}.>"),
    ]
}

/// The viewer's publishes: what reading and watching [`VIEWER_BUCKETS`] needs, on those
/// buckets' streams only, and of `HGL_STATE` only [`VIEWER_STATE_KEYS`]: bucket status,
/// direct gets, the ordered push consumer a watch makes and its flow control. A consumer
/// only in the filtered create form, `CONSUMER.CREATE.<stream>.<name>.<filter>`, whose
/// filter the server holds the body to (one filter, the subject's); never the bare or
/// durable form. What subjects cannot stop (a `durable_name` in the body, any
/// `deliver_subject`, an `inactive_threshold`) `doctor` reports (docs/design.md §9). Subscribes
/// to [`VIEWER_INBOX`] only ([`subscribe_allow`]): no other client's replies. And the
/// canary's three reads, as every role that runs `doctor` (`hub boundary`).
fn viewer() -> Permissions {
    let mut allow = vec!["$JS.API.INFO".to_string(), "$JS.FC.>".to_string()];
    let mut deny = Vec::new();
    for b in VIEWER_BUCKETS {
        let s = kv(b);
        allow.extend([
            format!("$JS.API.STREAM.INFO.{s}"),
            format!("$JS.API.CONSUMER.INFO.{s}.*"),
        ]);
        if b == KV_STATE {
            for k in VIEWER_STATE_KEYS {
                allow.extend([
                    format!("$JS.API.DIRECT.GET.{s}.$KV.{b}.{k}"),
                    format!("$JS.API.CONSUMER.CREATE.{s}.*.$KV.{b}.{k}"),
                ]);
            }
        } else {
            allow.extend([
                format!("$JS.API.DIRECT.GET.{s}"),
                format!("$JS.API.DIRECT.GET.{s}.>"),
                format!("$JS.API.STREAM.MSG.GET.{s}"),
                format!("$JS.API.CONSUMER.CREATE.{s}.*.$KV.{b}.>"),
            ]);
        }
        deny.extend([
            format!("$JS.API.CONSUMER.CREATE.{s}"),
            format!("$JS.API.CONSUMER.CREATE.{s}.*"),
            format!("$JS.API.CONSUMER.DURABLE.CREATE.{s}.>"),
        ]);
    }
    // The canary's three reads, as every role that runs `doctor` (`hub boundary`).
    allow.extend(canary_legacy());
    Permissions {
        publish_allow: allow,
        publish_deny: deny,
    }
}

/// What `hub boundary` needs of `HGL_CANARY` on one account, as on role accounts
/// ([`Target::Canary`]): its state, a lookup by sequence or subject (the reply route's
/// try), and its keys by direct get. No consumer, no write.
fn canary_legacy() -> Vec<String> {
    let s = kv(KV_CANARY);
    vec![
        format!("$JS.API.STREAM.INFO.{s}"),
        format!("$JS.API.STREAM.MSG.GET.{s}"),
        format!("$JS.API.DIRECT.GET.{s}.$KV.{KV_CANARY}.>"),
    ]
}

fn conf_list(items: &[String]) -> String {
    let quoted: Vec<String> = items.iter().map(|s| format!("\"{s}\"")).collect();
    format!("[{}]", quoted.join(", "))
}

/// The roles with an account of their own, in access-table order. The lander
/// inherits the seat column except for its dedicated configuration writes, and the
/// controller the seat column except for review recipe imports; the controller bridge
/// owns only `HGL_STATE/inbox.release.>`.
pub const ACCOUNT_ROLES: [Role; 18] = [
    Role::Seat,
    Role::Coord,
    Role::Builder,
    Role::Console,
    Role::Slack,
    Role::Screen,
    Role::ScreenRules,
    Role::PrecheckRules,
    Role::Precheck,
    Role::Lander,
    Role::Controller,
    Role::ControllerBridge,
    Role::Scheduler,
    Role::ForgeBackup,
    Role::ForgeAdaptor,
    Role::ReviewRecipe,
    Role::Host,
    Role::HostRestart,
];

/// What a role may do with a [`Target`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    No,
    R,
    W,
    RW,
}

impl Access {
    pub fn reads(self) -> bool {
        matches!(self, Access::R | Access::RW)
    }
    pub fn writes(self) -> bool {
        matches!(self, Access::W | Access::RW)
    }
}

/// A thing in `HUB` a row of the access table is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// `$JS.API.INFO`: the hub's JetStream use and limits.
    AccountInfo,
    /// Stream metadata (including subject names, used to list the screen log), without
    /// message or consumer access.
    StreamInfo(String),
    /// The keys of `bucket` matching `keys` (`>`: all). Read: get by key (a direct get
    /// by subject), and, for all keys, the stream's state, by sequence and through pull
    /// consumers. Write: put, create, update, delete.
    Keys { bucket: String, keys: String },
    /// Direct key access without pull consumers: `STREAM.INFO` (when `keys == ">"`),
    /// `DIRECT.GET` for reads, and `$KV.<bucket>.<keys>` for writes.
    DirectKeys { bucket: String, keys: String },
    /// A stream read through any pull consumer, with acknowledgement, and by sequence.
    Stream(String),
    /// A stream read through the one durable consumer `consumer` only.
    Feed { stream: String, consumer: String },
    /// Pull from and acknowledge a pre-provisioned consumer with fixed filters.
    ProvisionedFeed { stream: String, consumer: String },
    /// Direct lookup of the last message on a scoped stream subject.
    LastForSubject { stream: String, subject: String },
    /// A stream read by sequence only, through no consumer.
    BySequence(String),
    /// Publishing on `subject` (with wildcards), into whichever stream holds it.
    Subjects(String),
    /// `hub boundary`'s canary bucket: its state, a lookup by sequence or subject, and its
    /// keys by direct get; no consumer.
    Canary(String),
}

/// One row: a target and each role's access to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub target: Target,
    pub access: [Access; ACCOUNT_ROLES.len() - 9],
    lander: Access,
    controller: Access,
    controller_bridge: Access,
    scheduler: Access,
    forge_backup: Access,
    forge_adaptor: Access,
    review_recipe: Access,
    host: Access,
    host_restart: Access,
}

impl Row {
    pub fn of(&self, role: Role) -> Access {
        if role == Role::Lander {
            return self.lander;
        }
        if role == Role::Controller {
            return self.controller;
        }
        if role == Role::ControllerBridge {
            return self.controller_bridge;
        }
        if role == Role::Scheduler {
            return self.scheduler;
        }
        if role == Role::ForgeAdaptor {
            return self.forge_adaptor;
        }
        if role == Role::ForgeBackup {
            return self.forge_backup;
        }
        if role == Role::Host {
            return self.host;
        }
        if role == Role::HostRestart {
            return self.host_restart;
        }
        if role == Role::ReviewRecipe {
            return self.review_recipe;
        }
        ACCOUNT_ROLES
            .iter()
            .position(|r| *r == role)
            .map_or(Access::No, |i| self.access[i])
    }
}

/// The roles a host's hub credential (`hub.token`) has, which `doctor` runs as: each reads
/// the canary (`hub boundary`). The screen roles are services' own, with exact rights
/// (hgl-ai#184), and no host's.
pub const DOCTOR_ROLES: [Role; 7] = [
    Role::Seat,
    Role::Lander,
    Role::Controller,
    Role::Coord,
    Role::Builder,
    Role::Console,
    Role::Slack,
];

fn keys(b: &str, k: &str) -> Target {
    Target::Keys {
        bucket: b.into(),
        keys: k.into(),
    }
}

fn all(b: &str) -> Target {
    keys(b, ">")
}

fn subj(s: String) -> Target {
    Target::Subjects(s)
}

fn row(target: Target, access: [Access; ACCOUNT_ROLES.len() - 9]) -> Row {
    Row {
        target,
        lander: access[0],
        controller: access[0],
        controller_bridge: Access::No,
        scheduler: Access::No,
        forge_backup: Access::No,
        forge_adaptor: Access::No,
        review_recipe: Access::No,
        host: Access::No,
        host_restart: Access::No,
        access,
    }
}

/// The access map of hgl-ai#141: role → reads and writes. Stream create, update, delete
/// and purge, and consumer deletion, are the admin's, who is in `HUB` itself.
pub fn access_table() -> Vec<Row> {
    [
        access_notes::rows(),
        access_owner::rows(),
        access_events::rows(),
        access_host::rows(),
        access_scheduler::rows(),
        access_turns::rows(),
        access_state::rows(),
        access_usage::rows(),
        access_build::rows(),
        access_slack::rows(),
        access_screen::rows(),
        access_caps::rows(),
        access_canary::rows(),
    ]
    .into_iter()
    .flatten()
    .collect()
}

fn api(s: &str) -> Service {
    Service {
        subject: format!("$JS.API.{s}"),
        stream: false,
    }
}

fn api_stream(s: &str) -> Service {
    Service {
        stream: true,
        ..api(s)
    }
}

fn plain(s: String) -> Service {
    Service {
        subject: s,
        stream: false,
    }
}

/// Pull consumers on stream `s`: create (ephemeral, or by name with filters), state, pull,
/// and the list `doctor` reads for consumers that outlive a page (`telemetry consumers`,
/// hgl-ai#105). Not on `HGL_SLACK`, whose consumers' names are the adapter's.
fn consumers(s: &str) -> Vec<Service> {
    let mut out = vec![
        api(&format!("CONSUMER.CREATE.{s}")),
        api(&format!("CONSUMER.CREATE.{s}.>")),
        api(&format!("CONSUMER.INFO.{s}.*")),
        api_stream(&format!("CONSUMER.MSG.NEXT.{s}.*")),
    ];
    if s != kv(KV_SLACK) {
        out.push(api(&format!("CONSUMER.LIST.{s}")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Os;
    use crate::sys::fake::Fake;
    use std::collections::BTreeSet;

    #[test]
    fn roles_and_names() {
        for r in Role::ALL {
            assert_eq!(r.as_str().parse::<Role>().unwrap(), r);
        }
        assert!("owner".parse::<Role>().is_err());
        check_name("build-1").unwrap();
        for bad in ["", "Build", "-x", "a b", &"x".repeat(33)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn seats_never_publish_the_owners_subjects() {
        let seat = permissions(Role::Seat).unwrap();
        for s in [
            "hgl.owner.>",
            "hgl.notes.owner.>",
            "$KV.HGL_THREADS.>",
            "$JS.API.STREAM.UPDATE.>",
        ] {
            assert!(seat.publish_deny.iter().any(|d| d == s), "{s}");
            assert!(!seat.publish_allow.iter().any(|a| a == s), "{s}");
        }
        assert!(seat.publish_allow.iter().any(|a| a == "hgl.notes.*"));
        // Status reports by a short-lived consumer; never the console's feed or an ack.
        assert!(
            seat.publish_allow
                .iter()
                .any(|a| a == "$JS.API.CONSUMER.CREATE.HGL_OWNER")
        );
        for d in [
            "$JS.API.CONSUMER.CREATE.HGL_OWNER.>",
            "$JS.API.CONSUMER.DURABLE.CREATE.HGL_OWNER.*",
            "$JS.API.CONSUMER.MSG.NEXT.HGL_OWNER.console",
            "$JS.ACK.HGL_OWNER.>",
        ] {
            assert!(seat.publish_deny.iter().any(|x| x == d), "{d}");
        }
        // Builders and `build run` keep runs; a build job is a note; recipes are the
        // admin's.
        assert!(
            seat.publish_allow
                .iter()
                .any(|a| a == "$KV.HGL_BUILD.run.>")
        );
        assert!(
            !seat
                .publish_allow
                .iter()
                .any(|a| a.starts_with("$KV.HGL_BUILD.recipe"))
        );
        assert!(
            seat.publish_allow
                .iter()
                .any(|a| a == "$JS.API.CONSUMER.CREATE.KV_HGL_BUILD.>")
        );
        let coord = permissions(Role::Coord).unwrap();
        assert!(coord.publish_allow.iter().any(|a| a == "$KV.HGL_METRICS.>"));
        assert!(!seat.publish_allow.iter().any(|a| a == "$KV.HGL_METRICS.>"));
        for s in ["$KV.HGL_USAGE.>", "hgl.usage.>"] {
            assert!(seat.publish_allow.iter().any(|a| a == s), "{s}");
        }
        // The local build verdicts: a builder's user only (BUILD-15).
        for role in Role::ALL.into_iter().filter(|role| *role != Role::Admin) {
            let p = permissions(role).unwrap();
            assert_eq!(
                p.publish_allow.iter().any(|a| a == "$KV.HGL_VERDICTS.>"),
                role == Role::Builder,
                "{role:?}"
            );
        }
        let builder = permissions(Role::Builder).unwrap();
        for p in [&seat, &coord] {
            assert!(
                p.publish_deny
                    .iter()
                    .any(|d| d == "$KV.HGL_STATE.verdict.>")
            );
        }
        assert!(!builder.publish_deny.iter().any(|d| d.contains("verdict")));
        assert!(builder.publish_deny.iter().any(|d| d == "hgl.owner.>"));
        assert!(builder.publish_allow.iter().any(|a| a == "$KV.HGL_STATE.>"));
        for role in [Role::Seat, Role::Controller, Role::Lander, Role::Builder] {
            let p = permissions(role).unwrap();
            assert!(p.publish_deny.iter().any(|d| d == "$KV.HGL_STATE.caps"));
            assert!(
                p.publish_deny
                    .iter()
                    .any(|d| d == "$KV.HGL_STATE.coord.operator")
            );
            assert!(
                p.publish_deny
                    .iter()
                    .any(|d| d == "$KV.HGL_STATE.authors.>")
            );
            // A seat reads its gate answer; only the coordinator writes one (hgl-ai#2471).
            assert!(
                p.publish_deny
                    .iter()
                    .any(|d| d == "$KV.HGL_STATE.gate.ans.>"),
                "{role:?}"
            );
        }
        assert!(
            !coord
                .publish_deny
                .iter()
                .any(|d| d == "$KV.HGL_STATE.gate.ans.>")
        );
        assert!(
            !coord
                .publish_deny
                .iter()
                .any(|d| d == "$KV.HGL_STATE.authors.>")
        );
        // Only the lander publishes the controller's runbook and its history (hgl-ai#721),
        // and the review policy and its history (hgl-ai#2526).
        let runbook = [
            "$KV.HGL_STATE.controller.runbook",
            "$KV.HGL_STATE.controller.runbook.>",
            "$KV.HGL_STATE.review.policy",
            "$KV.HGL_STATE.review.policy.>",
        ];
        for role in [Role::Seat, Role::Coord, Role::Builder, Role::Controller] {
            let p = permissions(role).unwrap();
            for k in runbook {
                assert!(p.publish_deny.iter().any(|d| d == k), "{role:?} {k}");
            }
        }
        let lander = permissions(Role::Lander).unwrap();
        assert!(
            !lander
                .publish_deny
                .iter()
                .any(|d| d.contains("runbook") || d.contains("review.policy"))
        );
        // The capability table (hgl-ai#1069): only the controller's and the owner's (the
        // console's) credentials write it; the host roles, the lander and the screen read.
        let caps_row = access_table()
            .into_iter()
            .find(|r| matches!(&r.target, Target::Keys { bucket, keys } if bucket == hgl_ai_proto::KV_CAPS && keys == ">"))
            .expect("no row for the capability table");
        for role in Role::ALL.into_iter().filter(|r| *r != Role::Admin) {
            assert_eq!(
                caps_row.of(role).writes(),
                matches!(role, Role::Controller | Role::Console),
                "{role:?} on the capability table"
            );
        }
        for role in [
            Role::Seat,
            Role::Coord,
            Role::Builder,
            Role::Console,
            Role::Lander,
            Role::Controller,
            Role::Screen,
        ] {
            assert!(
                caps_row.of(role).reads(),
                "{role:?} reads the capability table"
            );
        }
        for role in [
            Role::Slack,
            Role::ScreenRules,
            Role::PrecheckRules,
            Role::Precheck,
            Role::ControllerBridge,
            Role::Viewer,
        ] {
            assert!(
                !caps_row.of(role).reads(),
                "{role:?} reads the capability table"
            );
        }
        // Only the controller bridge writes durable release decisions (hgl-ai#764).
        let release_key = format!("$KV.HGL_STATE.{}", hgl_ai_proto::INBOX_RELEASE_KEYS);
        for role in [Role::Seat, Role::Lander, Role::Coord, Role::Builder] {
            let p = permissions(role).unwrap();
            assert!(
                p.publish_deny.iter().any(|d| d == &release_key),
                "{role:?} {release_key}"
            );
        }
        let cb = permissions(Role::ControllerBridge).unwrap();
        assert_eq!(
            cb.publish_allow,
            [
                "$JS.API.DIRECT.GET.KV_HGL_STATE.$KV.HGL_STATE.inbox.release.>",
                "$KV.HGL_STATE.inbox.release.>"
            ]
        );
        assert!(cb.publish_deny.is_empty());
        assert!(
            !permissions(Role::Console)
                .unwrap()
                .publish_allow
                .iter()
                .any(|a| a.contains("runbook")
                    || a.contains("review.policy")
                    || a == "$KV.HGL_STATE.>")
        );
        let mut narrowed = 0;
        for row in access_table() {
            if let Target::Keys { bucket, keys } = &row.target
                && bucket == "HGL_STATE"
                && (keys.starts_with("controller.runbook") || keys.starts_with("review.policy"))
            {
                narrowed += usize::from(keys.starts_with("review.policy"));
                for role in ACCOUNT_ROLES.into_iter().filter(|r| *r != Role::Lander) {
                    assert!(!row.of(role).writes(), "{role:?} writes {keys}");
                }
                assert!(row.of(Role::Lander).writes() && row.of(Role::Seat).reads());
            }
        }
        assert_eq!(narrowed, 2, "the review policy and its history");
        // The delegated review writer has no grant for the active gate recipe.
        for (want, writers) in [
            ("recipe.>", vec![Role::Lander]),
            (
                "review-recipe.>",
                vec![Role::Lander, Role::Controller, Role::ReviewRecipe],
            ),
        ] {
            let row = access_table()
                .into_iter()
                .find(|r| matches!(&r.target, Target::Keys { bucket, keys } if bucket == "HGL_BUILD" && keys == want))
                .unwrap_or_else(|| panic!("no row for {want}"));
            for role in ACCOUNT_ROLES {
                assert_eq!(
                    row.of(role).writes(),
                    writers.contains(&role),
                    "{role:?} on {want}"
                );
            }
        }
        for role in Role::ALL.into_iter().filter(|r| *r != Role::Admin) {
            let p = permissions(role).unwrap();
            let covers = |k: &str| p.publish_allow.contains(&format!("$KV.HGL_BUILD.{k}"));
            assert_eq!(
                covers("review-recipe.>"),
                matches!(role, Role::Lander | Role::Controller),
                "{role:?}"
            );
            assert_eq!(covers("recipe.>"), role == Role::Lander, "{role:?}");
        }
        let console = permissions(Role::Console).unwrap();
        for s in [
            "hgl.owner.thread.*",
            "hgl.notes.owner.>",
            "$KV.HGL_THREADS.>",
        ] {
            assert!(console.publish_allow.iter().any(|a| a == s), "{s}");
        }
        assert!(
            !console
                .publish_allow
                .iter()
                .any(|a| a == SLACK_OWNER_FILTER)
        );
        assert!(permissions(Role::Admin).is_none());
    }

    /// hgl-ai#728 phase 3: a bridge publishes one record per captured turn. The console,
    /// the controller and the coordinator read them (hgl-ai#1861), and only read.
    #[test]
    fn turn_records_are_published_by_bridges_and_read_by_three_roles() {
        assert!(
            permissions(Role::Seat)
                .unwrap()
                .publish_allow
                .iter()
                .any(|a| a == "hgl.turns.record.>")
        );
        let console = permissions(Role::Console).unwrap();
        for s in [
            format!("$JS.API.CONSUMER.CREATE.{STREAM_TURNS}"),
            format!("$JS.API.CONSUMER.MSG.NEXT.{STREAM_TURNS}.*"),
            format!("$JS.ACK.{STREAM_TURNS}.>"),
        ] {
            assert!(console.publish_allow.contains(&s), "{s}");
        }
        // The stream itself is looked up through the wildcard every role has.
        assert!(
            console
                .publish_allow
                .contains(&"$JS.API.STREAM.INFO.*".to_string())
        );
        assert!(
            !console
                .publish_allow
                .iter()
                .any(|a| a.starts_with("hgl.turns."))
        );
        for role in [Role::Controller, Role::Coord] {
            let p = permissions(role).unwrap();
            for s in [
                format!("$JS.API.CONSUMER.CREATE.{STREAM_TURNS}"),
                format!("$JS.API.CONSUMER.MSG.NEXT.{STREAM_TURNS}.*"),
            ] {
                assert!(p.publish_allow.contains(&s), "{role} {s}");
            }
        }
        for role in [
            Role::Seat,
            Role::Lander,
            Role::Viewer,
            Role::Builder,
            Role::Slack,
        ] {
            let p = permissions(role).unwrap();
            assert!(
                !p.publish_allow.iter().any(|a| a.contains("HGL_TURNS")),
                "{role}"
            );
        }
        // The account layout agrees, and the readers gain no write.
        let turns = access_table()
            .into_iter()
            .find(|r| matches!(&r.target, Target::Stream(s) if s == STREAM_TURNS))
            .expect("no row for the turn records");
        for role in Role::ALL.into_iter().filter(|r| *r != Role::Admin) {
            assert_eq!(
                turns.of(role),
                if matches!(role, Role::Console | Role::Controller | Role::Coord) {
                    Access::R
                } else {
                    Access::No
                },
                "{role}"
            );
        }
        for role in [Role::Console, Role::Controller, Role::Coord] {
            assert!(stream_reads(role).contains(STREAM_TURNS), "{role}");
        }
        assert!(!stream_reads(Role::Viewer).contains(STREAM_TURNS));
        assert!(
            role_services(Role::Console)
                .iter()
                .any(|s| s.subject == "$JS.API.STREAM.INFO.HGL_TURNS")
        );
    }

    #[test]
    fn the_viewer_reads_the_page_keys_through_its_own_inbox() {
        let p = permissions(Role::Viewer).unwrap();
        assert_eq!(subscribe_allow(Role::Viewer, "UX"), ["_INBOX_VIEWER.>"]);
        assert_eq!(subscribe_allow(Role::Seat, "UX"), ["_INBOX.UX.>"]);
        let allow = |s: &str| p.publish_allow.iter().any(|a| a == s);
        // `HGL_STATE`: the page's keys by subject, never a request naming one in its body.
        assert!(allow(
            "$JS.API.DIRECT.GET.KV_HGL_STATE.$KV.HGL_STATE.landed.log"
        ));
        assert!(allow(
            "$JS.API.CONSUMER.CREATE.KV_HGL_STATE.*.$KV.HGL_STATE.prs"
        ));
        assert!(!allow("$JS.API.DIRECT.GET.KV_HGL_STATE"));
        assert!(!allow("$JS.API.STREAM.MSG.GET.KV_HGL_STATE"));
        assert!(
            p.publish_allow
                .iter()
                .filter(|a| a.contains("$KV.HGL_STATE."))
                .all(|a| VIEWER_STATE_KEYS
                    .iter()
                    .any(|k| a.ends_with(&format!(".{k}")))),
            "{:?}",
            p.publish_allow
        );
        // Consumers only in the filtered form; the bare and durable forms denied outright.
        assert!(
            p.publish_allow
                .iter()
                .filter(|a| a.contains("CONSUMER.CREATE") || a.contains("DURABLE"))
                .all(|a| a.contains(".*.$KV.")),
            "{:?}",
            p.publish_allow
        );
        for b in VIEWER_BUCKETS {
            for d in [
                format!("$JS.API.CONSUMER.CREATE.KV_{b}"),
                format!("$JS.API.CONSUMER.CREATE.KV_{b}.*"),
                format!("$JS.API.CONSUMER.DURABLE.CREATE.KV_{b}.>"),
            ] {
                assert!(p.publish_deny.contains(&d), "{d}");
            }
        }
    }

    /// The page (`crates/console/web`) uses the same inbox prefix and `HGL_STATE` keys.
    #[test]
    fn the_page_matches_the_viewer() {
        let hub = include_str!("../../console/web/src/hub.ts");
        assert!(
            hub.contains(&format!("INBOX_PREFIX = \"{VIEWER_INBOX}\"")),
            "hub.ts"
        );
        let tables = include_str!("../../console/web/src/tables.ts");
        let keys: Vec<String> = VIEWER_STATE_KEYS
            .iter()
            .map(|k| format!("\"{k}\""))
            .collect();
        assert!(
            tables.contains(&format!("STATE_KEYS = [{}] as const", keys.join(", "))),
            "tables.ts"
        );
        // And the same buckets: none it may not read, `HGL_TREES` (paths) not among them.
        let buckets: Vec<String> = VIEWER_BUCKETS.iter().map(|b| format!("\"{b}\"")).collect();
        assert!(
            tables.contains(&format!("BUCKETS = [{}] as const", buckets.join(", "))),
            "tables.ts"
        );
        assert!(!VIEWER_BUCKETS.contains(&KV_TREES));
    }

    #[test]
    fn review_readers_get_only_active_publishers_and_bound_controllers() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        let data = f.env.home.join("data");
        let view = data.join("review-authority");
        let mut reg = Registry::default();
        let seat = hgl_ai_proto::Seat::new("dispatch").unwrap();
        reg.issue("operator", Role::Controller, false).unwrap();
        reg.issue("bridge", Role::Seat, false).unwrap();
        reg.issue("router", Role::Coord, false).unwrap();
        reg.issue("admin", Role::Admin, false).unwrap();
        reg.issue_for_seat("dispatcher", Role::Controller, false, Some(&seat))
            .unwrap();
        reg.save(&f, &data).unwrap();
        assert!(!view.exists());
        f.mkdir(&view).unwrap();
        reg.save(&f, &data).unwrap();
        let public = Registry::load(&f, &view).unwrap();
        assert_eq!(public.users.len(), 3);
        assert_eq!(public.get("dispatcher").unwrap().seat.as_ref(), Some(&seat));
        assert!(public.get("router").is_some());
        assert_eq!(f.mode(&registry_path(&data)).unwrap() & 0o777, 0o600);
        assert_eq!(f.mode(&registry_path(&view)).unwrap() & 0o777, 0o644);
        reg.revoke("bridge", &public.get("bridge").unwrap().nkey);
        reg.save(&f, &data).unwrap();
        assert!(Registry::load(&f, &view).unwrap().get("bridge").is_none());
        reg.installing = Some("incomplete".into());
        reg.save(&f, &data).unwrap();
        assert!(Registry::load(&f, &view).unwrap().users.is_empty());
    }

    #[test]
    fn registry_issue_rotate_remove() {
        let d = tempfile::tempdir().unwrap();
        let f = Fake::new(d.path(), Os::Linux);
        let data = f.env.home.join(".local/share/hgl-ai");
        let mut reg = Registry::load(&f, &data).unwrap();
        let cred = reg.issue("build-1", Role::Seat, false).unwrap();
        let c = hgl_ai_bus::parse_credential(&cred).unwrap().unwrap();
        assert_eq!(c.describe(), "hub user build-1 (seat)");
        let key = reg.get("build-1").unwrap().nkey.clone();
        assert!(key.starts_with('U'));
        assert!(reg.issue("build-1", Role::Seat, false).is_err());
        reg.issue("build-1", Role::Seat, true).unwrap();
        assert_ne!(reg.get("build-1").unwrap().nkey, key, "rotated");
        reg.issue("console", Role::Console, false).unwrap();
        reg.save(&f, &data).unwrap();
        assert_eq!(f.mode(&registry_path(&data)).unwrap(), 0o600);
        let back = Registry::load(&f, &data).unwrap();
        assert_eq!(back, reg);
        let text = std::fs::read_to_string(registry_path(&data)).unwrap();
        assert!(!text.contains("seed"), "no seeds in the registry");
        assert!(reg.remove("build-1") && !reg.remove("build-1"));

        // A host's own key: only the public half is registered.
        let kp = nkeys::KeyPair::new_user();
        reg.register("host-2", Role::Seat, &kp.public_key(), false)
            .unwrap();
        assert_eq!(reg.get("host-2").unwrap().nkey, kp.public_key());
        assert!(
            reg.register("host-3", Role::Seat, &kp.public_key(), false)
                .is_err(),
            "one key, one user"
        );
        assert!(
            reg.register("host-4", Role::Seat, "UNOTAKEY", false)
                .is_err()
        );
        assert!(
            reg.register("host-4", Role::Seat, &kp.seed().unwrap(), false)
                .is_err(),
            "never a seed"
        );
        assert_eq!(fingerprint(&kp.public_key()).len(), 19);
    }

    /// The rendered block is a valid `nats-server` configuration (integration tier; a
    /// missing `nats-server` fails).
    #[cfg(feature = "integration-tests")]
    #[test]
    fn authorization_parses_with_nats_server() {
        let mut reg = Registry::default();
        for (n, r) in [
            ("hub", Role::Seat),
            ("hub-coord", Role::Coord),
            ("console", Role::Console),
            ("hub-admin", Role::Admin),
        ] {
            reg.issue(n, r, false).unwrap();
        }
        let block = render_authorization(&reg);
        let hub = &reg.get("hub").unwrap().nkey;
        assert!(
            block.contains(&format!(
                "permissions: {{ publish: $SEAT_PUBLISH, subscribe: {{ allow: [\"_INBOX.{hub}.>\"] }} }} }}  # hub (seat)"
            )),
            "{block}"
        );
        // Every user its own inbox; none `_INBOX.>` (hgl-ai#111).
        assert!(!block.contains("\"_INBOX.>\""), "{block}");
        assert!(block.contains("# hub-admin (admin)"));
        let bin = crate::sys::which_in(&std::env::var("PATH").unwrap_or_default(), "nats-server")
            .expect("nats-server is required on PATH in the integration tier");
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("nats.conf");
        let conf = crate::nats::render_conf(
            "127.0.0.1",
            4222,
            &d.path().join("store"),
            &crate::nats::Auth::Users(&reg),
        );
        std::fs::write(&p, conf).unwrap();
        let o = std::process::Command::new(bin)
            .arg("-t")
            .arg("-c")
            .arg(&p)
            .output()
            .unwrap();
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    }

    fn every_role() -> Registry {
        let mut reg = Registry::default();
        for (n, r) in [
            ("hub", Role::Seat),
            ("lab2", Role::Seat),
            ("operator", Role::HostRestart),
            ("hub-lander", Role::Lander),
            ("hub-controller", Role::Controller),
            ("hub-coord", Role::Coord),
            ("lab1-builder", Role::Builder),
            ("console", Role::Console),
            ("hub-slack", Role::Slack),
            ("screen", Role::Screen),
            ("screen-rules", Role::ScreenRules),
            ("precheck-rules", Role::PrecheckRules),
            ("precheck", Role::Precheck),
            ("controller-bridge", Role::ControllerBridge),
            ("scheduler", Role::Scheduler),
            ("forge-adaptor", Role::ForgeAdaptor),
            ("forge-backup", Role::ForgeBackup),
            ("review-recipe", Role::ReviewRecipe),
            ("hub-admin", Role::Admin),
        ] {
            reg.issue(n, r, false).unwrap();
        }
        reg
    }

    /// The exports (subject, accounts, rest of the line) and each account's imports
    /// (subject, local subject) of a rendered account layout, read back from its text.
    #[allow(clippy::type_complexity)]
    fn read_back(
        conf: &str,
    ) -> (
        Vec<(String, Vec<String>, String)>,
        BTreeMap<String, Vec<(String, String)>>,
    ) {
        let quoted = |l: &str, key: &str| {
            let rest = l.split_once(&format!("{key} \"")).map(|x| x.1)?;
            Some(rest.split_once('"').unwrap().0.to_string())
        };
        let mut exports = Vec::new();
        let mut imports: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
        let mut account = String::new();
        for l in conf.lines() {
            let t = l.trim();
            if l.starts_with("  ") && !l.starts_with("   ") && t.ends_with('{') {
                account = t.trim_end_matches('{').trim().to_string();
            } else if t.contains("{ stream:") || t.contains("stream: {") {
                panic!("a stream export or import: {l}");
            } else if t.starts_with("{ service: \"") {
                let subject = quoted(t, "service:").unwrap();
                let (_, rest) = t.split_once("accounts: [").expect(t);
                let (accs, tail) = rest.split_once(']').unwrap();
                let accs: Vec<String> = accs.split(", ").map(String::from).collect();
                exports.push((subject, accs, tail.to_string()));
            } else if t.starts_with("{ service: { account: ") {
                assert!(t.starts_with(&format!("{{ service: {{ account: {HUB_ACCOUNT},")));
                let subject = quoted(t, "subject:").unwrap();
                let to = quoted(t, "to:").unwrap_or_else(|| subject.clone());
                imports
                    .entry(account.clone())
                    .or_default()
                    .push((subject, to));
            }
        }
        (exports, imports)
    }

    /// hgl-ai#141: `HUB` exports services only, each to the accounts whose role's row has
    /// it, and every import is exactly one of those exports.
    #[test]
    fn accounts_export_services_from_the_table_only() {
        let reg = every_role();
        let conf = render_accounts(&reg);
        let (exports, imports) = read_back(&conf);
        assert!(!exports.is_empty());
        let by_account: BTreeMap<&str, Role> =
            ACCOUNT_ROLES.iter().map(|r| (r.account(), *r)).collect();
        let mut seen = std::collections::BTreeSet::new();
        for (subject, accs, tail) in &exports {
            assert!(seen.insert(subject.clone()), "exported twice: {subject}");
            assert!(
                !accs.is_empty() && !accs[0].is_empty(),
                "open export {subject}"
            );
            for a in accs {
                let role = by_account[a.as_str()];
                let svc = role_services(role);
                let s = svc.iter().find(|s| &s.subject == subject);
                let s = s.unwrap_or_else(|| panic!("{subject} to {a}: not in its row"));
                assert_eq!(
                    tail.contains("response_type: stream"),
                    s.stream,
                    "{subject}"
                );
            }
            // Never an admin's operation, never all of the API.
            for admin in [
                ".STREAM.CREATE",
                ".STREAM.UPDATE",
                ".STREAM.DELETE",
                ".STREAM.PURGE",
                ".STREAM.MSG.DELETE",
                ".CONSUMER.DELETE",
            ] {
                assert!(!subject.contains(admin), "{subject}");
            }
            assert!(
                !["$JS.API.>", "$JS.>", ">", "$KV.>", "hgl.>"].contains(&subject.as_str()),
                "{subject}"
            );
        }
        assert_eq!(imports.len(), ACCOUNT_ROLES.len(), "{conf}");
        for (account, list) in &imports {
            let role = by_account[account.as_str()];
            let want: Vec<(String, String)> = role_services(role)
                .into_iter()
                .map(|s| (local_subject(&s.subject), s.subject))
                .map(|(l, s)| (s, l))
                .collect();
            assert_eq!(list, &want, "{account}");
            for (subject, local) in list {
                let e = exports.iter().find(|e| &e.0 == subject).unwrap();
                assert!(e.1.contains(account), "{account} imports {subject}");
                // The API and bucket writes under the prefix; data and acks as they are.
                if subject.starts_with("$JS.API.") || subject.starts_with("$KV.") {
                    assert!(local.starts_with("JS.HUB.API."), "{local}");
                } else {
                    assert_eq!(local, subject);
                    assert!(subject.starts_with("hgl.") || subject.starts_with("$JS.ACK."));
                }
            }
            if role == Role::Host {
                // Each host has its own subset, checked in access_host.
                assert!(!conf.contains("HOST_PUBLISH"));
                continue;
            }
            // A user publishes on its account's imports and nothing else.
            let var = format!("{account}_PUBLISH = {{ allow = ");
            let line = conf.lines().find(|l| l.starts_with(&var)).unwrap();
            let locals: Vec<String> = list.iter().map(|x| x.1.clone()).collect();
            // ... less the narrowed keys its rows do not let it write (hgl-ai#736, #721).
            let deny = publish_deny(role);
            let want = if deny.is_empty() {
                format!("{var}{} }}", conf_list(&locals))
            } else {
                format!(
                    "{var}{}, deny = {} }}",
                    conf_list(&locals),
                    conf_list(&deny)
                )
            };
            assert_eq!(line, want);
            // Only the coordinator's account may publish the author ledgers.
            assert_eq!(
                deny.iter().any(|d| d.ends_with("authors.>")),
                role != Role::Coord,
                "{account}"
            );
            assert_eq!(
                deny.iter().any(|d| d.ends_with("$KV.HGL_STATE.caps")),
                role != Role::Coord,
                "{account}"
            );
            assert_eq!(
                deny.iter()
                    .any(|d| d.ends_with("$KV.HGL_STATE.coord.operator")),
                role != Role::Coord,
                "{account}"
            );
            let writes_runbook = role == Role::Lander;
            assert_eq!(
                deny.iter().any(|d| d.ends_with(hgl_ai_proto::LANDER_KEYS)),
                role != Role::Lander,
                "{account}"
            );
            assert_eq!(
                deny.iter().any(|d| d.ends_with("controller.runbook")),
                !writes_runbook,
                "{account}"
            );
            for k in ["review.policy", "review.policy.>"] {
                assert_eq!(
                    deny.iter().any(|d| d.ends_with(&format!("HGL_STATE.{k}"))),
                    !writes_runbook,
                    "{account} {k}"
                );
            }
            let writes_release = role == Role::ControllerBridge;
            assert_eq!(
                deny.iter().any(|d| d.ends_with("inbox.release.>")),
                !writes_release,
                "{account}"
            );
        }
        // The admin alone in `HUB`, every other user in its role's account, on its own
        // inbox (hgl-ai#111).
        let hub = conf.split("\n  SEAT {").next().unwrap();
        let admin = &reg.get("hub-admin").unwrap().nkey;
        assert!(hub.contains(&format!("{{ nkey: \"{admin}\" }}  # hub-admin (admin)")));
        assert_eq!(hub.matches("nkey:").count(), 1, "{hub}");
        for u in reg.users.iter().filter(|u| u.role != Role::Admin) {
            assert!(conf.contains(&format!(
                "{{ nkey: \"{k}\", permissions: {{ publish: ${a}_PUBLISH, subscribe: {{ allow: [\"_INBOX.{k}.>\"] }} }} }}  # {n} ({r})",
                k = u.nkey,
                a = u.role.account(),
                n = u.name,
                r = u.role,
            )));
        }
        assert!(!conf.contains("\"_INBOX.>\""));
        assert!(!conf.contains("authorization"));
    }

    /// The rows of hgl-ai#141 that are boundaries, as services.
    #[test]
    fn the_table_keeps_the_boundaries() {
        for row in access_table() {
            for a in row.access {
                match row.target {
                    Target::Subjects(_) => assert!(!a.reads(), "{row:?}"),
                    Target::Keys { .. } => {}
                    _ => assert!(!a.writes(), "{row:?}"),
                }
            }
        }
        let has = |r: Role, s: &str| role_services(r).iter().any(|x| x.subject == s);
        for role in Role::ALL {
            if role != Role::Admin && role != Role::Viewer {
                assert!(!has(role, "$JS.API.STREAM.CREATE.KV_HGL_HOSTS"), "{role}");
            }
            let Some(p) = permissions(role) else {
                continue;
            };
            for subject in [
                "$JS.API.STREAM.CREATE.KV_HGL_HOSTS",
                "$JS.API.STREAM.CREATE.KV_HGL_STATE",
                "$JS.API.STREAM.UPDATE.KV_HGL_HOSTS",
            ] {
                let granted = p.publish_allow.iter().any(|a| nats_match(a, subject))
                    && !p.publish_deny.iter().any(|d| nats_match(d, subject));
                assert!(!granted, "{role}: {subject}");
            }
        }
        let writes = |r: Role| -> Vec<String> {
            role_services(r)
                .into_iter()
                .map(|s| s.subject)
                .filter(|s| !s.starts_with("$JS."))
                .collect()
        };
        assert_eq!(
            writes(Role::Seat),
            [
                "$KV.HGL_BUILD.landing.>",
                "$KV.HGL_BUILD.run.>",
                "$KV.HGL_ENDED.>",
                "$KV.HGL_HOSTS.>",
                "$KV.HGL_LOCKS.>",
                "$KV.HGL_SCREEN.intake.>",
                "$KV.HGL_STATE.>",
                "$KV.HGL_TREES.>",
                "$KV.HGL_USAGE.>",
                "hgl.console.>",
                "hgl.events.allowance-spent",
                "hgl.events.blocked",
                "hgl.events.escaped",
                "hgl.events.failed",
                "hgl.events.question",
                "hgl.events.ready",
                "hgl.events.receipt",
                "hgl.events.run",
                "hgl.events.soft-limit",
                "hgl.events.usage",
                "hgl.notes.*",
                "hgl.turns.record.>",
                "hgl.usage.>",
            ]
        );
        let mut lander = writes(Role::Seat);
        lander.splice(
            1..1,
            [
                "$KV.HGL_BUILD.recipe.>".into(),
                "$KV.HGL_BUILD.release-back-epoch.>".into(),
                "$KV.HGL_BUILD.release-back.>".into(),
                "$KV.HGL_BUILD.release.>".into(),
                "$KV.HGL_BUILD.review-recipe.>".into(),
            ],
        );
        // The lander alone publishes the controller's runbook (hgl-ai#721).
        let at = lander.iter().position(|s| s == "$KV.HGL_STATE.>").unwrap() + 1;
        lander.splice(
            at..at,
            [
                "$KV.HGL_STATE.controller.runbook".into(),
                "$KV.HGL_STATE.controller.runbook.>".into(),
                "$KV.HGL_STATE.controller.runbook.lander.>".into(),
                // FORGE-5's finding records (hgl-ai#833).
                "$KV.HGL_STATE.forge.findings.>".into(),
                // The review policy and its history (hgl-ai#2526).
                "$KV.HGL_STATE.review.policy".into(),
                "$KV.HGL_STATE.review.policy.>".into(),
            ],
        );
        // And its gate answer and interim merged event (design/components/landing.md §4).
        let at = lander
            .iter()
            .position(|s| s == "hgl.events.question")
            .unwrap();
        lander.splice(
            at..at,
            ["hgl.events.gate".into(), "hgl.events.merged".into()],
        );
        assert_eq!(writes(Role::Lander), lander);
        // The controller's account is a seat's plus review imports (hgl-ai#866); unlike the
        // controller bridge it holds no release authority, and no active recipe write.
        let mut controller = writes(Role::Seat);
        controller.insert(1, "$KV.HGL_BUILD.review-recipe.>".into());
        // It resolves review threads: FORGE-5's finding records (hgl-ai#833).
        let at = controller
            .iter()
            .position(|s| s == "$KV.HGL_STATE.>")
            .unwrap()
            + 1;
        controller.splice(
            at..at,
            [
                "$KV.HGL_STATE.forge.findings.>".into(),
                "$KV.HGL_STATE.idle-intake-ack.>".into(),
                "$KV.HGL_STATE.schedule.>".into(),
                "$KV.HGL_STATE.sequence.>".into(),
                "$KV.HGL_STATE.usage.dispatch".into(),
            ],
        );
        // And the capability table it writes with the owner (hgl-ai#1069).
        let at = controller
            .iter()
            .position(|s| s == "$KV.HGL_BUILD.run.>")
            .unwrap()
            + 1;
        controller.insert(at, "$KV.HGL_CAPS.>".into());
        // And publishes its own decisions.
        let at = controller
            .iter()
            .position(|s| s == "hgl.events.escaped")
            .unwrap();
        controller.insert(at, "hgl.events.decision-controller".into());
        controller.push("hgl.host.*.order".into());
        controller.sort();
        assert_eq!(writes(Role::Controller), controller);
        assert!(!writes(Role::Controller).iter().any(
            |s| s.contains("inbox.release") || s.contains("recipe.>") && !s.contains("review-")
        ));
        // Turn records are the bridge's (the seat and lander columns). Coordinators and
        // builders share only the events their owner questions, usage and build recovery
        // paths publish.
        let mut coord: Vec<String> = writes(Role::Seat)
            .into_iter()
            .filter(|s| s != "hgl.turns.record.>" && !s.starts_with("hgl.events."))
            .collect();
        coord.insert(4, "$KV.HGL_METRICS.>".into());
        coord.insert(5, "$KV.HGL_PRECHECK.counter.>".into());
        coord.insert(6, "$KV.HGL_PRECHECK_REQUESTS.precheck.request.*.*".into());
        coord.insert(9, "$KV.HGL_STATE.authors.>".into());
        coord.insert(10, "$KV.HGL_STATE.forge.findings.>".into());
        coord.insert(coord.len() - 1, "hgl.routing.event.>".into());
        // The watcher's stall, routing decisions, owner questions, usage, expiry NotRun and
        // build-recovery notices.
        coord.extend([
            "$KV.HGL_BUILD.nightly.>".into(),
            "$KV.HGL_STATE.idle-intake.>".into(),
            "$KV.HGL_STATE.caps".into(),
            // The operator inbox snapshot suppresses owner pages (hgl-ai#2110).
            "$KV.HGL_STATE.coord.operator".into(),
            "$KV.HGL_STATE.coord.task-heads".into(),
            "$KV.HGL_STATE.coord.gate-speed.>".into(),
            // The answers to a seat's gate asks (hgl-ai#2471).
            "$KV.HGL_STATE.gate.ans.>".into(),
            "hgl.events.decision-routing".into(),
            "hgl.events.not-run".into(),
            "hgl.events.question".into(),
            "hgl.events.stall".into(),
            "hgl.events.usage".into(),
            "hgl.gate-speed.page".into(),
            "hgl.notes.build-recovery.*".into(),
            // The sequence responder's claims and recorded blocks (hgl-ai#1466).
            "$KV.HGL_STATE.sequence.>".into(),
        ]);
        coord.sort();
        assert_eq!(writes(Role::Coord), coord);
        assert_eq!(writes(Role::HostRestart), ["hgl.host.*.restart"]);
        let mut builder: Vec<String> = writes(Role::Seat)
            .into_iter()
            .filter(|s| s != "hgl.turns.record.>" && !s.starts_with("hgl.events."))
            .collect();
        builder.insert(8, "$KV.HGL_VERDICTS.>".into());
        // A builder's completion evidence, verdict and not-run, plus its builder notes,
        // owner questions and host usage.
        builder.extend([
            "$KV.HGL_BUILD.completion.>".into(),
            "hgl.events.not-run".into(),
            "hgl.events.question".into(),
            "hgl.events.usage".into(),
            "hgl.events.verdict".into(),
            "hgl.notes.builder.*".into(),
        ]);
        builder.sort();
        assert_eq!(writes(Role::Builder), builder);
        assert_eq!(
            writes(Role::Console),
            [
                "$KV.HGL_BUILD.run.>",
                "$KV.HGL_CAPS.>",
                "$KV.HGL_CONSOLE.>",
                "$KV.HGL_LOCKS.sequence-start.*",
                "$KV.HGL_STATE.console.gate-speed.v2",
                "$KV.HGL_STATE.decisions.log",
                "$KV.HGL_STATE.ownland.>",
                "$KV.HGL_STATE.schedule.>",
                "$KV.HGL_STATE.sequence.>",
                "$KV.HGL_STATE.usage.dispatch",
                "$KV.HGL_THREADS.>",
                "hgl.events.decision-owner",
                "hgl.notes.*",
                "hgl.notes.owner.*",
                "hgl.owner.digest.*.*",
                "hgl.owner.thread.*",
            ]
        );
        assert_eq!(
            writes(Role::Scheduler),
            [
                "$KV.HGL_LOCKS.timer.generator",
                "$KV.HGL_TIMERS.>",
                "hgl.events.tick",
            ]
        );
        assert_eq!(writes(Role::ForgeBackup), ["$KV.HGL_STATE.forge.fixes.log"]);
        assert_eq!(
            writes(Role::ReviewRecipe),
            ["$KV.HGL_BUILD.review-recipe.>"]
        );
        assert_eq!(
            writes(Role::Slack),
            [
                "$KV.HGL_SLACK.>",
                "$KV.HGL_STATE.slack.startup",
                SLACK_OWNER_FILTER
            ]
        );
        assert!(has(Role::Slack, "$JS.API.STREAM.INFO.KV_HGL_STATE"));
        assert!(
            !role_services(Role::Slack)
                .iter()
                .any(|s| s.subject.starts_with("$JS.API.DIRECT.GET.KV_HGL_STATE"))
        );
        assert_eq!(
            writes(Role::Screen),
            ["$KV.HGL_SCREEN.log.>", "hgl.notes.screen.*"]
        );
        assert_eq!(
            role_services(Role::ScreenRules)
                .iter()
                .map(|s| s.subject.as_str())
                .collect::<Vec<_>>(),
            [
                "$JS.API.DIRECT.GET.KV_HGL_SCREEN.$KV.HGL_SCREEN.intake.>",
                "$JS.API.DIRECT.GET.KV_HGL_SCREEN.$KV.HGL_SCREEN.log.>",
                "$JS.API.DIRECT.GET.KV_HGL_SCREEN.$KV.HGL_SCREEN.rule.>",
                "$JS.API.DIRECT.GET.KV_HGL_STATE.$KV.HGL_STATE.decisions.log",
                "$JS.API.DIRECT.GET.KV_HGL_THREADS.$KV.HGL_THREADS.*",
                "$JS.API.STREAM.INFO.KV_HGL_SCREEN",
                "$KV.HGL_SCREEN.rule.>",
                "$KV.HGL_STATE.decisions.log",
            ]
        );
        assert_eq!(
            role_services(Role::PrecheckRules)
                .iter()
                .map(|s| s.subject.as_str())
                .collect::<Vec<_>>(),
            [
                "$JS.API.DIRECT.GET.KV_HGL_PRECHECK.$KV.HGL_PRECHECK.rules",
                "$KV.HGL_PRECHECK.rules"
            ]
        );
        assert_eq!(
            role_services(Role::Precheck)
                .iter()
                .map(|service| service.subject.as_str())
                .collect::<Vec<_>>(),
            [
                "$JS.API.DIRECT.GET.KV_HGL_PRECHECK_REQUESTS.$KV.HGL_PRECHECK_REQUESTS.precheck.request.*.*",
                "$JS.API.STREAM.INFO.KV_HGL_PRECHECK_REQUESTS",
                "$KV.HGL_PRECHECK_RUNS.precheck.claim.*.*",
                "$KV.HGL_PRECHECK_RUNS.precheck.reply.*.*",
            ]
        );
        assert_eq!(
            role_services(Role::ControllerBridge)
                .iter()
                .map(|service| service.subject.as_str())
                .collect::<Vec<_>>(),
            [
                "$JS.API.DIRECT.GET.KV_HGL_STATE.$KV.HGL_STATE.inbox.release.>",
                "$KV.HGL_STATE.inbox.release.>",
            ]
        );
        // Seats read `HGL_OWNER` by sequence: no consumer, no feed, no ack.
        for r in [Role::Seat, Role::Coord, Role::Builder] {
            assert!(has(r, "$JS.API.STREAM.MSG.GET.HGL_OWNER"));
            assert!(
                !role_services(r)
                    .iter()
                    .any(
                        |s| s.subject.contains("HGL_OWNER") && s.subject.contains("CONSUMER")
                            || s.subject.starts_with("$JS.ACK.HGL_OWNER")
                    ),
                "{r}"
            );
            assert!(
                !role_services(r)
                    .iter()
                    .any(|s| s.subject.contains("HGL_CONSOLE") || s.subject.contains("HGL_SLACK"))
            );
        }
        // Each feed is its owner's.
        assert!(has(
            Role::Console,
            "$JS.API.CONSUMER.MSG.NEXT.HGL_OWNER.console"
        ));
        assert!(!has(
            Role::Console,
            "$JS.API.CONSUMER.MSG.NEXT.HGL_OWNER.slack"
        ));
        assert!(has(
            Role::Slack,
            "$JS.API.CONSUMER.MSG.NEXT.HGL_OWNER.slack"
        ));
        assert!(has(
            Role::Slack,
            "$JS.API.CONSUMER.MSG.NEXT.HGL_OWNER.slack-status"
        ));
        assert!(!has(
            Role::Slack,
            "$JS.API.CONSUMER.MSG.NEXT.HGL_OWNER.console"
        ));
        // The console reads the link index by key, never the adapter's delivery state.
        assert!(has(
            Role::Console,
            "$JS.API.DIRECT.GET.KV_HGL_SLACK.$KV.HGL_SLACK.links.*.*"
        ));
        // Not even the stream's state: its counts and, by subject filter, its key names.
        let slack: Vec<_> = role_services(Role::Console)
            .into_iter()
            .filter(|s| s.subject.contains("HGL_SLACK"))
            .map(|s| s.subject)
            .collect();
        assert_eq!(
            slack,
            ["$JS.API.DIRECT.GET.KV_HGL_SLACK.$KV.HGL_SLACK.links.*.*"]
        );
        assert_eq!(CONSOLE_FEED, hgl_ai_owner::FEED);
        // Consumer lists only where consumer state is read, never of `HGL_OWNER`,
        // `HGL_SLACK`, or, but for the console, `HGL_CONSOLE`; every role that reads the
        // telemetry lists its consumers, as `doctor` does (hgl-ai#105).
        for r in ACCOUNT_ROLES {
            let svcs = role_services(r);
            for s in svcs.iter().filter(|s| s.subject.contains("CONSUMER.LIST.")) {
                let stream = s.subject.rsplit('.').next().unwrap();
                assert!(
                    has(r, &format!("$JS.API.CONSUMER.INFO.{stream}.*")),
                    "{r}: {s:?}"
                );
                assert!(
                    stream != "HGL_OWNER" && stream != "KV_HGL_SLACK",
                    "{r}: {s:?}"
                );
                assert!(
                    stream != "KV_HGL_CONSOLE" || r == Role::Console,
                    "{r}: {s:?}"
                );
            }
            if !matches!(
                r,
                Role::Slack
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
            ) {
                for b in VIEWER_BUCKETS {
                    assert!(has(r, &format!("$JS.API.CONSUMER.LIST.KV_{b}")), "{r}: {b}");
                }
            }
        }
    }

    /// Every role has its account, imports and exports, with users or without.
    #[test]
    fn accounts_of_every_role_with_or_without_users() {
        let full = render_accounts(&every_role());
        let mut reg = Registry::default();
        reg.issue("hub", Role::Seat, false).unwrap();
        let conf = render_accounts(&reg);
        // The same accounts, exports and imports: the first user of a role is one reload.
        assert_eq!(read_back(&conf), read_back(&full));
        let (_, imports) = read_back(&conf);
        let mut want: Vec<&str> = ACCOUNT_ROLES.iter().map(|r| r.account()).collect();
        want.sort();
        assert_eq!(imports.keys().collect::<Vec<_>>(), want);
        assert!(conf.contains("  HUB {\n    jetstream: enabled\n    users: [\n    ]\n"));
        assert!(conf.contains("  COORD {\n    users: [\n    ]\n    imports: [\n"));
        // A publish block only for the roles in use (`nats-server -t` warns of the others).
        assert!(conf.contains("SEAT_PUBLISH = {"));
        for r in [
            Role::Controller,
            Role::Coord,
            Role::Builder,
            Role::Console,
            Role::Slack,
            Role::Screen,
            Role::ScreenRules,
            Role::PrecheckRules,
            Role::Precheck,
            Role::ControllerBridge,
        ] {
            assert!(!conf.contains(&format!("{}_PUBLISH", r.account())), "{r}");
        }
    }

    /// The account layout is a valid `nats-server` configuration (integration tier; a
    /// missing `nats-server` fails).
    #[cfg(feature = "integration-tests")]
    #[test]
    fn accounts_parse_with_nats_server() {
        let bin = crate::sys::which_in(&std::env::var("PATH").unwrap_or_default(), "nats-server")
            .expect("nats-server is required on PATH in the integration tier");
        let mut one = Registry::default();
        one.issue("hub", Role::Seat, false).unwrap();
        // Every role, one role, and no user yet: each without a warning.
        for reg in [every_role(), one, Registry::default()] {
            let d = tempfile::tempdir().unwrap();
            let p = d.path().join("nats.conf");
            let conf = crate::nats::render_conf(
                "127.0.0.1",
                4222,
                &d.path().join("store"),
                &crate::nats::Auth::Accounts(&reg),
            );
            std::fs::write(&p, &conf).unwrap();
            let o = std::process::Command::new(&bin)
                .arg("-t")
                .arg("-c")
                .arg(&p)
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&o.stderr);
            assert!(o.status.success(), "{err}\n{conf}");
            assert!(!err.contains("[WRN]") && !err.contains("[ERR]"), "{err}");
        }
    }

    /// `hub accounts` (hgl-ai#146): the rendered layouts read back as what they are, and
    /// each way of widening the account layout is found.
    #[test]
    fn audit_finds_what_widens_the_accounts() {
        let reg = every_role();
        let conf = |auth: &crate::nats::Auth| {
            crate::nats::render_conf("127.0.0.1", 4222, Path::new("/s"), auth)
        };
        let users = audit(&conf(&crate::nats::Auth::Users(&reg)), &reg).unwrap();
        assert_eq!(
            users.layout,
            Layout::OneAccount {
                users: reg.users.len()
            }
        );
        let token = audit(&conf(&crate::nats::Auth::Token("t")), &reg).unwrap();
        assert_eq!(token.layout, Layout::Token);
        let text = conf(&crate::nats::Auth::Accounts(&reg));
        let clean = audit(&text, &reg).unwrap();
        assert_eq!(clean.layout, Layout::Accounts);
        assert!(clean.problems.is_empty(), "{:?}", clean.problems);
        // A viewer user is not rendered yet (hgl-ai#148): not a problem.
        let mut with_viewer = reg.clone();
        with_viewer.issue("viewer", Role::Viewer, false).unwrap();
        assert!(audit(&text, &with_viewer).unwrap().problems.is_empty());

        // An upgrade (hgl-ai#736): a file rendered before the narrowed keys were denied
        // lets each role that does not write one publish it through a bucket-wide import.
        // Every user of such a role is found, for every key of the shared list.
        let strip = |text: &str, only: Option<&str>| -> String {
            text.lines()
                .map(|l| match l.split_once(", deny = ") {
                    Some((head, _))
                        if only.is_none_or(|a| l.starts_with(&format!("{a}_PUBLISH"))) =>
                    {
                        format!("{head} }}")
                    }
                    _ => l.to_string(),
                })
                .collect::<Vec<_>>()
                .join("\n")
                + "\n"
        };
        let old = audit(&strip(&text, None), &reg).unwrap();
        let mut want: Vec<String> = Vec::new();
        for u in reg.users.iter().filter(|u| u.role != Role::Admin) {
            for s in publish_deny(u.role) {
                want.push(format!(
                    "{} user {} may publish {s}: its publish permissions lack the deny",
                    u.role.account(),
                    u.name
                ));
            }
        }
        want.sort();
        let mut got = old.problems.clone();
        got.sort();
        assert_eq!(got, want);
        for key in WRITE_NARROWED {
            assert!(
                want.iter()
                    .any(|p| p.contains(&format!("$KV.HGL_STATE.{key}"))),
                "{key}"
            );
        }
        // The coordinator writes the ledgers and the lander the runbook: neither account
        // has the deny for its own keys, and one account without it is one account found.
        assert!(
            !want
                .iter()
                .any(|p| p.starts_with("COORD ") && p.contains("authors.>"))
        );
        assert!(!want.iter().any(|p| p.starts_with("LANDER ")
            && (p.contains("controller.runbook") || p.contains("review.policy"))));
        let seat_only = audit(&strip(&text, Some("SEAT")), &reg).unwrap();
        assert!(!seat_only.problems.is_empty());
        assert!(
            seat_only
                .problems
                .iter()
                .all(|p| p.starts_with("SEAT user "))
        );
        // A deny that names something else is no deny.
        let wrong = text.replacen(
            &format!(", deny = [\"{}\"", publish_deny(Role::Seat)[0]),
            ", deny = [\"x\"",
            1,
        );
        assert_ne!(wrong, text);
        assert!(!audit(&wrong, &reg).unwrap().problems.is_empty());
        // A broader deny that covers the whole required pattern is not a missing one; a
        // narrower or overlapping one is (r5 on hgl-ai#738).
        let one_seat_deny = |deny: &str| {
            let text = text.replacen(
                &format!(", deny = [\"{}\"", publish_deny(Role::Seat)[0]),
                &format!(", deny = [\"{deny}\""),
                1,
            );
            audit(&text, &reg)
                .unwrap()
                .problems
                .into_iter()
                .filter(|p| p.starts_with("SEAT user "))
                .collect::<Vec<_>>()
        };
        for broad in [
            "JS.HUB.API.$KV.HGL_STATE.>",
            "JS.HUB.API.$KV.*.>",
            "JS.HUB.API.>",
            ">",
        ] {
            assert_eq!(one_seat_deny(broad), Vec::<String>::new(), "{broad}");
        }
        for narrow in [
            "JS.HUB.API.$KV.HGL_STATE.authors.*",
            "JS.HUB.API.$KV.HGL_STATE.authors.alpha.>",
            "JS.HUB.API.$KV.HGL_STATE.*",
            "JS.HUB.API.$KV.HGL_BUILD.>",
        ] {
            assert!(!one_seat_deny(narrow).is_empty(), "{narrow}");
        }
        // The comparison itself: a pattern covers a required one when everything the
        // required one matches is matched.
        for (pattern, required, covered) in [
            ("a.>", "a.b.>", true),
            ("a.>", "a.>", true),
            ("a.*.>", "a.b.>", true),
            ("a.b.>", "a.>", false),
            ("a.*", "a.>", false),
            ("a.*", "a.b", true),
            ("a.b", "a.*", false),
            ("a.b.>", "a.b", false),
            (">", "a", true),
            ("a.b", "a.b.c", false),
        ] {
            assert_eq!(
                subject_covered(pattern, required),
                covered,
                "{pattern} {required}"
            );
        }

        let (service, roles) = exports()
            .into_iter()
            .find(|(service, _)| service.subject == "$KV.HGL_BUILD.run.>")
            .unwrap();
        let seat_only = service.subject;
        let accounts = format!(
            "accounts: [{}]",
            roles
                .iter()
                .map(|role| role.account())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let seat_line = text
            .lines()
            .find(|l| l.contains(&format!("\"{seat_only}\"")) && l.contains("service:"))
            .unwrap()
            .to_string();
        let hub_nkey = reg.get("hub").unwrap().nkey.clone();
        let hub_line = text
            .lines()
            .find(|l| l.contains(&hub_nkey))
            .unwrap()
            .to_string();
        let exports_at = "    exports: [\n";
        // One more import in the SEAT account's own list.
        let seat_import = |text: &str, entry: &str| {
            let at = text.find("  SEAT {\n").unwrap();
            let list = at + text[at..].find("    imports: [\n").unwrap() + "    imports: [\n".len();
            format!("{}      {entry}\n{}", &text[..list], &text[list..])
        };
        let cases: Vec<(String, String)> = vec![
            (
                text.replacen(
                    exports_at,
                    &format!("{exports_at}      {{ stream: \"hgl.>\", accounts: [SEAT] }}\n"),
                    1,
                ),
                "HUB exports the stream hgl.>".to_string(),
            ),
            (
                text.replace(&seat_line, &seat_line.replace("BUILDER", "BUILDER, SLACK")),
                format!("HUB exports {seat_only} to SLACK, beyond the access table"),
            ),
            (
                text.replace(&seat_line, &seat_line.replace(&format!(", {accounts}"), "")),
                format!("HUB exports {seat_only} to every account"),
            ),
            (
                text.replace(&seat_line, &seat_line.replace(&accounts, "accounts: []")),
                format!("HUB exports {seat_only} to every account"),
            ),
            (
                text.replacen(
                    exports_at,
                    &format!(
                        "{exports_at}      {{ service: \"$KV.HGL_CANARY.>\", accounts: [SEAT] }}\n"
                    ),
                    1,
                ),
                "HUB exports $KV.HGL_CANARY.>, which the access table has not".to_string(),
            ),
            (
                text.replacen(
                    "  SEAT {\n",
                    "  SEAT {\n    jetstream: enabled\n    exports: [ { service: \"x\" } ]\n",
                    1,
                ),
                "SEAT has JetStream".to_string(),
            ),
            (
                text.replacen(
                    "  SEAT {\n",
                    "  SEAT {\n    exports: [ { service: \"x\" } ]\n",
                    1,
                ),
                "SEAT exports x: only HUB exports".to_string(),
            ),
            (
                seat_import(
                    &text,
                    "{ service: { account: HUB, subject: \"$KV.HGL_CONSOLE.>\" }, to: \"JS.HUB.API.$KV.HGL_CONSOLE.>\" }",
                ),
                "SEAT imports $KV.HGL_CONSOLE.>, beyond the access table".to_string(),
            ),
            (
                seat_import(&text, "{ service: { account: COORD, subject: \"x\" } }"),
                "SEAT imports x from \"COORD\"".to_string(),
            ),
            (
                seat_import(&text, "{ stream: { account: HUB, subject: \"hgl.>\" } }"),
                "SEAT has an import that is not a service".to_string(),
            ),
            (
                seat_import(
                    &text,
                    "{ service: { account: HUB, subject: \"$JS.API.INFO\" }, to: \"$JS.API.INFO\" }",
                ),
                "SEAT imports $JS.API.INFO as $JS.API.INFO".to_string(),
            ),
            (
                text.replacen(&hub_line, "", 1).replacen(
                    "    users: [\n",
                    &format!("    users: [\n{hub_line}\n"),
                    1,
                ),
                "hub (seat) is in HUB, not SEAT alone".to_string(),
            ),
            (
                text.replacen(
                    &hub_line,
                    &format!("{hub_line}\n{}", hub_line.replace(&hub_nkey, "UNKNOWN")),
                    1,
                ),
                "SEAT has a user the registry lacks".to_string(),
            ),
            (
                text.replacen(&hub_line, "", 1),
                "hub (seat) is in no account".to_string(),
            ),
        ];
        // An export or import list split over keys that differ by case: the server applies
        // both, `get` would see one (r6 on #192).
        let at = text.find("  HUB {\n").unwrap();
        let split_exports = format!(
            "{}  HUB {{\n    Exports: [ {{ service: \"$JS.API.STREAM.INFO.KV_HGL_CONSOLE\", accounts: [SEAT] }} ]\n{}",
            &text[..at],
            &text[at + "  HUB {\n".len()..]
        );
        let at = text.find("  SEAT {\n").unwrap();
        let split_imports = format!(
            "{}  SEAT {{\n    IMPORTS: [ {{ service: {{ account: HUB, subject: \"$KV.HGL_CONSOLE.>\" }} }} ]\n{}",
            &text[..at],
            &text[at + "  SEAT {\n".len()..]
        );
        let mut cases = cases;
        cases.push((
            split_exports,
            "accounts.HUB.exports is given more than once".to_string(),
        ));
        cases.push((
            split_imports,
            "accounts.SEAT.imports is given more than once".to_string(),
        ));
        for (conf, want) in cases {
            let a = audit(&conf, &reg).unwrap();
            assert!(
                a.problems.iter().any(|p| p.contains(&want)),
                "{want}: {:?}",
                a.problems
            );
        }
        assert!(audit("accounts { HUB {", &reg).is_err());
    }

    /// `doctor`'s `hub` check looks up only what the role may (r1 on hgl-ai#152).
    #[test]
    fn stream_reads_follow_the_table() {
        let seat = stream_reads(Role::Seat);
        for s in [
            "HGL_NOTES",
            "HGL_OWNER",
            "KV_HGL_STATE",
            "KV_HGL_VERDICTS",
            "KV_HGL_CANARY",
        ] {
            assert!(seat.contains(s), "{s}");
        }
        for s in ["KV_HGL_CONSOLE", "KV_HGL_SLACK"] {
            assert!(!seat.contains(s), "{s}");
        }
        let slack: Vec<String> = stream_reads(Role::Slack).into_iter().collect();
        assert_eq!(
            slack,
            ["HGL_OWNER", "KV_HGL_CANARY", "KV_HGL_SLACK", "KV_HGL_STATE"]
        );
        let console = stream_reads(Role::Console);
        assert!(console.contains("KV_HGL_CONSOLE") && !console.contains("KV_HGL_SLACK"));
    }

    /// hgl-ai#1006 E1: `HGL_EVENTS` is read by sequence only (`hgl-ai event tail`), and
    /// each kind has exactly its designated publishers (hub.md's events table).
    /// The rows bind once the per-role accounts are cut over (#147).
    #[test]
    fn events_read_by_sequence_and_each_kind_has_its_publishers_row() {
        use hgl_ai_proto::EventKind;
        for r in [Role::Seat, Role::Coord, Role::Builder, Role::Console] {
            let services = role_services(r);
            let has = |s: &str| services.iter().any(|x| x.subject == s);
            assert!(has("$JS.API.STREAM.INFO.HGL_EVENTS"), "{r}");
            assert!(has("$JS.API.STREAM.MSG.GET.HGL_EVENTS"), "{r}");
            assert!(stream_reads(r).contains("HGL_EVENTS"), "{r}");
        }
        // The provisioned durables: each role pulls from and acknowledges its own
        // responders' only, and no role may create a consumer (the admin provisions).
        let feeds = [
            (Role::Coord, "coordinator"),
            (Role::Coord, "watcher"),
            (Role::Coord, hgl_ai_proto::timer::SCHEDULE_FLEET_HEALTH),
            (Role::Coord, hgl_ai_proto::timer::SCHEDULE_NIGHTLY),
            (Role::Console, "console"),
            (Role::Controller, "controller"),
            (Role::Lander, "pin-updater"),
            (Role::Lander, "recipe-refresher"),
            (Role::Lander, hgl_ai_proto::timer::SCHEDULE_RELEASE_BACK),
            (Role::ForgeBackup, hgl_ai_proto::FORGE_BACKUP_SCHEDULE),
        ];
        for (role, responder) in feeds {
            let c = hgl_ai_proto::responder_consumer(responder);
            assert!(
                role_services(role)
                    .iter()
                    .any(|s| s.subject == format!("$JS.API.CONSUMER.INFO.HGL_EVENTS.{c}")),
                "{role} opens {c}"
            );
            assert!(
                role_services(role)
                    .iter()
                    .any(|s| s.subject == format!("$JS.API.CONSUMER.MSG.NEXT.HGL_EVENTS.{c}")),
                "{role} pulls {c}"
            );
            assert!(
                role_services(role)
                    .iter()
                    .any(|s| s.subject == format!("$JS.ACK.HGL_EVENTS.{c}.>")),
                "{role} acks {c}"
            );
            for other in ACCOUNT_ROLES.iter().filter(|r| **r != role) {
                assert!(
                    !role_services(*other).iter().any(|s| {
                        s.subject.contains(&format!("HGL_EVENTS.{c}"))
                            || s.subject == format!("$JS.ACK.HGL_EVENTS.{c}.>")
                    }),
                    "{other} reads {c}"
                );
            }
        }
        // A seat, a builder and a Slack adapter have no consumer on the events stream.
        for r in [Role::Seat, Role::Builder, Role::Slack, Role::Screen] {
            assert!(
                !role_services(r).iter().any(|s| {
                    s.subject.contains("HGL_EVENTS")
                        && (s.subject.contains("CONSUMER") || s.subject.contains("$JS.ACK"))
                }),
                "{r} reads events through a consumer"
            );
        }
        for r in ACCOUNT_ROLES {
            assert!(
                !role_services(r).iter().any(|s| {
                    s.subject.contains("CONSUMER.CREATE.HGL_EVENTS")
                        || s.subject.contains("CONSUMER.DURABLE.CREATE.HGL_EVENTS")
                }),
                "{r} creates an events consumer"
            );
        }
        // One publish row per kind, its publisher only.
        let seat_kinds = [
            EventKind::Ready,
            EventKind::Receipt,
            EventKind::Blocked,
            EventKind::Question,
            EventKind::Failed,
            EventKind::SoftLimit,
            EventKind::AllowanceSpent,
            EventKind::Run,
            EventKind::Usage,
            EventKind::Escaped,
        ];
        let publishers: Vec<(EventKind, Role)> = seat_kinds
            .iter()
            .copied()
            .map(|k| (k, Role::Seat))
            .chain([
                (EventKind::Verdict, Role::Builder),
                (EventKind::NotRun, Role::Builder),
                (EventKind::Stall, Role::Coord),
                (EventKind::DecisionRouting, Role::Coord),
                (EventKind::Gate, Role::Lander),
                (EventKind::Merged, Role::Lander),
                (EventKind::Issue, Role::ForgeAdaptor),
                (EventKind::Comment, Role::ForgeAdaptor),
                (EventKind::Review, Role::ForgeAdaptor),
                (EventKind::Push, Role::ForgeAdaptor),
                (EventKind::PullRequest, Role::ForgeAdaptor),
                (EventKind::DecisionController, Role::Controller),
                (EventKind::DecisionOwner, Role::Console),
                (EventKind::Tick, Role::Scheduler),
            ])
            .collect();
        for (kind, publisher) in &publishers {
            let subject = kind.subject();
            for role in ACCOUNT_ROLES {
                assert_eq!(
                    role_services(role).iter().any(|s| s.subject == subject),
                    role == *publisher
                        || (*publisher == Role::Seat
                            && matches!(role, Role::Lander | Role::Controller))
                        || (matches!(kind, EventKind::Question | EventKind::Usage)
                            && matches!(role, Role::Coord | Role::Builder))
                        || (*kind == EventKind::Merged && role == Role::ForgeAdaptor)
                        || (*kind == EventKind::NotRun && role == Role::Coord),
                    "{role} on {subject}",
                );
            }
        }
        let adaptor_subjects = [
            "comment",
            "issue",
            "merged",
            "pull-request",
            "push",
            "review",
        ]
        .map(|kind| format!("hgl.events.{kind}"));
        assert_eq!(
            permissions(Role::ForgeAdaptor).unwrap().publish_allow,
            adaptor_subjects
        );
        assert_eq!(
            role_services(Role::ForgeAdaptor)
                .into_iter()
                .map(|s| s.subject)
                .collect::<Vec<_>>(),
            adaptor_subjects,
        );
        for r in [Role::Slack, Role::Screen, Role::Viewer] {
            assert!(!stream_reads(r).contains("HGL_EVENTS"), "{r}");
        }
        // The single-account layout takes the event subjects from the same table: a seat
        // publishes the seat kinds there too, and not the builder's or the console's.
        let seat = permissions(Role::Seat).unwrap();
        for k in seat_kinds {
            assert!(seat.publish_allow.contains(&k.subject()), "{k}");
        }
        for s in [
            EventKind::Verdict.subject(),
            EventKind::DecisionOwner.subject(),
            EventKind::DecisionController.subject(),
            EventKind::Merged.subject(),
        ] {
            assert!(!seat.publish_allow.contains(&s), "{s}");
        }
        let console = permissions(Role::Console).unwrap();
        assert!(
            console
                .publish_allow
                .contains(&EventKind::DecisionOwner.subject())
        );
        assert!(!console.publish_allow.contains(&EventKind::Ready.subject()));
        let sched = permissions(Role::Scheduler).unwrap();
        assert!(sched.publish_allow.contains(&EventKind::Tick.subject()));
        assert!(!sched.publish_allow.contains(&EventKind::Ready.subject()));
        assert!(!sched.publish_allow.contains(&EventKind::Stall.subject()));
        assert!(
            sched
                .publish_allow
                .contains(&"$KV.HGL_TIMERS.>".to_string())
        );
        assert!(
            sched
                .publish_allow
                .contains(&"$KV.HGL_LOCKS.timer.generator".to_string())
        );
        assert!(
            !sched
                .publish_allow
                .iter()
                .any(|s| s.starts_with("$KV.HGL_STATE."))
        );
        assert!(
            !sched
                .publish_allow
                .iter()
                .any(|s| s.contains("CONSUMER.CREATE"))
        );
        // Only controller and console write HGL_STATE/schedule.>.
        for r in [Role::Seat, Role::Coord, Role::Builder, Role::Lander] {
            let p = permissions(r).unwrap();
            assert!(
                p.publish_deny
                    .contains(&"$KV.HGL_STATE.schedule.>".to_string()),
                "{r} single-account must deny HGL_STATE/schedule.> writes"
            );
            assert!(
                publish_deny(r).contains(&"JS.HUB.API.$KV.HGL_STATE.schedule.>".to_string()),
                "{r} role-account must deny HGL_STATE/schedule.> writes"
            );
        }
        for r in [Role::Controller, Role::Console] {
            assert!(
                !publish_deny(r).contains(&"JS.HUB.API.$KV.HGL_STATE.schedule.>".to_string()),
                "{r} role-account may write HGL_STATE/schedule.>"
            );
        }
        assert!(
            !permissions(Role::Controller)
                .unwrap()
                .publish_deny
                .contains(&"$KV.HGL_STATE.schedule.>".to_string())
        );
        assert!(
            console
                .publish_allow
                .contains(&"$KV.HGL_STATE.schedule.>".to_string())
        );
        // And each role pulls from its own event durables there too.
        for (r, responders) in [
            (
                Role::Coord,
                [
                    "coordinator",
                    "watcher",
                    hgl_ai_proto::timer::SCHEDULE_FLEET_HEALTH,
                    hgl_ai_proto::timer::SCHEDULE_NIGHTLY,
                ]
                .as_slice(),
            ),
            (Role::Console, ["console"].as_slice()),
            (Role::Controller, ["controller"].as_slice()),
            (
                Role::Lander,
                [
                    "pin-updater",
                    "recipe-refresher",
                    hgl_ai_proto::timer::SCHEDULE_RELEASE_BACK,
                ]
                .as_slice(),
            ),
        ] {
            let p = permissions(r).unwrap();
            for responder in responders {
                let c = hgl_ai_proto::responder_consumer(responder);
                assert!(
                    p.publish_allow.iter().any(|subject| nats_match(
                        subject,
                        &format!("$JS.API.CONSUMER.INFO.HGL_EVENTS.{c}")
                    )),
                    "{r} opens {c}"
                );
                assert!(
                    p.publish_allow
                        .contains(&format!("$JS.API.CONSUMER.MSG.NEXT.HGL_EVENTS.{c}")),
                    "{r} pulls {c}"
                );
                assert!(
                    p.publish_allow
                        .contains(&format!("$JS.ACK.HGL_EVENTS.{c}.>")),
                    "{r} acks {c}"
                );
            }
        }
        assert!(
            !seat
                .publish_allow
                .iter()
                .any(|a| a.contains("HGL_EVENTS.ev-"))
        );
    }

    /// The canary's grants on one account, as ruled (seq 2068, r6 on #192): the three
    /// reads for every role that runs `doctor` and the viewer, no consumer state through a
    /// wildcard, and nothing for the screen roles.
    #[test]
    fn canary_grants_are_its_three_reads() {
        let reads = canary_legacy();
        for role in DOCTOR_ROLES.into_iter().chain([Role::Viewer]) {
            let p = permissions(role).unwrap();
            for r in &reads {
                assert!(p.publish_allow.contains(r), "{role}: {r}");
            }
            assert!(
                !p.publish_allow
                    .iter()
                    .any(|a| a.contains("HGL_CANARY") && !reads.contains(a)),
                "{role}: {:?}",
                p.publish_allow
            );
            let info = "$JS.API.CONSUMER.INFO.KV_HGL_CANARY.*".to_string();
            let wildcard = p
                .publish_allow
                .iter()
                .any(|a| a == "$JS.API.CONSUMER.INFO.*.*");
            assert_eq!(p.publish_deny.contains(&info), wildcard, "{role}");
        }
        for role in [Role::Screen, Role::ScreenRules] {
            let p = permissions(role).unwrap();
            assert!(
                !p.publish_allow.iter().any(|a| a.contains("HGL_CANARY")),
                "{role}"
            );
        }
    }

    /// NATS subject matching: `*` is one token, a final `>` one or more.
    fn nats_match(pattern: &str, subject: &str) -> bool {
        let p: Vec<&str> = pattern.split('.').collect();
        let s: Vec<&str> = subject.split('.').collect();
        for (i, t) in p.iter().enumerate() {
            match *t {
                ">" => return s.len() > i,
                "*" if i < s.len() => {}
                t if s.get(i) == Some(&t) => {}
                _ => return false,
            }
        }
        p.len() == s.len()
    }

    /// Whether `subject` acts on the canary's stream: a write to its keys, an ack of its
    /// consumer, or a JetStream API request whose stream is the canary. Not `$JS.FC`, the
    /// reply to a consumer's flow control, which no role can create on the canary.
    fn addresses_canary(subject: &str) -> bool {
        const OPS: [&str; 21] = [
            "STREAM", "CONSUMER", "DIRECT", "GET", "MSG", "DELETE", "INFO", "CREATE", "DURABLE",
            "UPDATE", "PURGE", "SNAPSHOT", "RESTORE", "LEADER", "STEPDOWN", "PEER", "REMOVE",
            "NEXT", "LIST", "NAMES", "PAUSE",
        ];
        let s = kv(KV_CANARY);
        if subject.starts_with(&format!("$KV.{KV_CANARY}."))
            || subject.starts_with(&format!("$JS.ACK.{s}."))
        {
            return true;
        }
        subject
            .strip_prefix("$JS.API.")
            .is_some_and(|rest| rest.split('.').find(|t| !OPS.contains(t)) == Some(s.as_str()))
    }

    /// The subjects acting on the canary that `allow` less `deny` lets through: each pattern's
    /// wildcards filled with canary tokens and tails, and every JetStream API form on the
    /// canary's stream (a stream create, purge, consumer, direct get by body or by any
    /// subject, a write).
    fn effective_canary(allow: &[String], deny: &[String]) -> BTreeSet<String> {
        let s = kv(KV_CANARY);
        let b = KV_CANARY;
        let one = [s.clone(), b.to_string(), "$KV".into(), "x".into()];
        let tails = [
            "x".to_string(),
            s.clone(),
            format!("{s}.x"),
            format!("{s}.x.y.z"),
            format!("{s}.$KV.{b}.k"),
            format!("{s}.$KV.{b}.a.b"),
            format!("{s}.$KV.HGL_STATE.k"),
            format!("{s}.c"),
            format!("{s}.c.$KV.{b}.k"),
            format!("$KV.{b}.k"),
            format!("{b}.k"),
        ];
        let mut candidates: BTreeSet<String> = [
            "STREAM.CREATE",
            "STREAM.UPDATE",
            "STREAM.DELETE",
            "STREAM.PURGE",
            "STREAM.INFO",
            "STREAM.MSG.GET",
            "STREAM.MSG.DELETE",
            "STREAM.SNAPSHOT",
            "STREAM.RESTORE",
            "STREAM.LEADER.STEPDOWN",
            "DIRECT.GET",
            "CONSUMER.CREATE",
            "CONSUMER.DURABLE.CREATE",
            "CONSUMER.LIST",
            "CONSUMER.NAMES",
        ]
        .into_iter()
        .flat_map(|api| {
            let base = format!("$JS.API.{api}.{s}");
            let more: Vec<String> = tails[2..9]
                .iter()
                .map(|t| format!("$JS.API.{api}.{t}"))
                .collect();
            std::iter::once(base).chain(more)
        })
        .chain(
            ["INFO", "DELETE", "MSG.NEXT", "PAUSE", "LEADER.STEPDOWN"]
                .map(|api| format!("$JS.API.CONSUMER.{api}.{s}.c")),
        )
        .chain([
            format!("$JS.ACK.{s}.c.1.1.1.1.1"),
            format!("$KV.{b}.k"),
            format!("$KV.{b}.a.b"),
        ])
        .collect();
        for a in allow {
            let mut subjects = vec![String::new()];
            for t in a.split('.') {
                let fill: Vec<String> = match t {
                    "*" => one.to_vec(),
                    ">" => tails.to_vec(),
                    t => vec![t.to_string()],
                };
                subjects = subjects
                    .iter()
                    .flat_map(|p| {
                        fill.iter().map(move |f| {
                            if p.is_empty() {
                                f.clone()
                            } else {
                                format!("{p}.{f}")
                            }
                        })
                    })
                    .collect();
            }
            candidates.extend(subjects);
        }
        candidates
            .into_iter()
            .filter(|c| addresses_canary(c))
            .filter(|c| allow.iter().any(|a| nats_match(a, c)))
            .filter(|c| !deny.iter().any(|d| nats_match(d, c)))
            .collect()
    }

    /// Every role's effective canary subjects, on one account and on role accounts: each
    /// reaches only the three reads (state, a lookup by sequence, its keys by direct get),
    /// and all three where it runs `doctor` (ROLE-15, r6 on #192). Fails on a wildcard
    /// that reaches the canary's bare direct get or any other form.
    #[test]
    fn every_roles_effective_canary_subjects_are_the_three_reads() {
        assert!(nats_match(
            "$JS.API.DIRECT.GET.>",
            "$JS.API.DIRECT.GET.KV_HGL_CANARY"
        ));
        assert!(!nats_match(
            "$JS.API.DIRECT.GET.*",
            "$JS.API.DIRECT.GET.A.B"
        ));
        assert!(!nats_match("$JS.API.DIRECT.GET.>", "$JS.API.DIRECT.GET"));
        // Each effective subject falls under one of the three grants, and each grant is
        // reached where the role runs `doctor`; none where it does not.
        let grants = canary_legacy();
        let check = |who: String, allow: &[String], deny: &[String], runs: bool| {
            let got = effective_canary(allow, deny);
            let mut reached = BTreeSet::new();
            for c in &got {
                let g = grants.iter().find(|g| nats_match(g, c));
                assert!(g.is_some(), "{who}: {c} is outside the canary's grants");
                reached.extend(g);
            }
            let want: BTreeSet<&String> = if runs {
                grants.iter().collect()
            } else {
                BTreeSet::new()
            };
            assert_eq!(reached, want, "{who}: {got:?}");
        };
        for role in Role::ALL.into_iter().filter(|r| *r != Role::Admin) {
            let p = permissions(role).unwrap();
            let runs = DOCTOR_ROLES.contains(&role) || role == Role::Viewer;
            check(
                format!("{role} on one account"),
                &p.publish_allow,
                &p.publish_deny,
                runs,
            );
        }
        for role in ACCOUNT_ROLES {
            let services: Vec<String> =
                role_services(role).into_iter().map(|s| s.subject).collect();
            if role == Role::Host {
                let allowed: Vec<_> = grants
                    .iter()
                    .filter(|s| !s.contains("STREAM.MSG.GET"))
                    .cloned()
                    .collect();
                assert_eq!(
                    effective_canary(&services, &[]),
                    effective_canary(&allowed, &[])
                );
                continue;
            }
            check(
                format!("{role} on its account"),
                &services,
                &[],
                DOCTOR_ROLES.contains(&role),
            );
        }
    }

    #[test]
    fn grants_authenticate_gate_speed_and_owner_landing_writers() {
        let permits = |allow: &[String], deny: &[String], subject: &str| {
            allow.iter().any(|pattern| nats_match(pattern, subject))
                && !deny.iter().any(|pattern| nats_match(pattern, subject))
        };
        for (subject, writer) in [
            (format!("$KV.{KV_STATE}.ownland.example.7"), Role::Console),
            (hgl_ai_proto::GATE_SPEED_PAGE.to_owned(), Role::Coord),
            (format!("$KV.{KV_STATE}.coord.gate-speed.lift"), Role::Coord),
            (
                format!("$KV.{KV_STATE}.coord.gate-speed.report.example"),
                Role::Coord,
            ),
            (
                format!("$KV.{KV_STATE}.{}", hgl_ai_proto::GATE_SPEED_CONSOLE),
                Role::Console,
            ),
            (
                format!(
                    "$JS.API.CONSUMER.MSG.NEXT.{STREAM_OWNER}.{}",
                    hgl_ai_proto::GATE_SPEED_FEED
                ),
                Role::Console,
            ),
        ] {
            for role in Role::ALL.into_iter().filter(|r| *r != Role::Admin) {
                let p = permissions(role).unwrap();
                assert_eq!(
                    permits(&p.publish_allow, &p.publish_deny, &subject),
                    role == writer,
                    "single-account {role} {subject}"
                );
                let allowed: Vec<_> = role_services(role)
                    .into_iter()
                    .map(|s| local_subject(&s.subject))
                    .collect();
                assert_eq!(
                    permits(&allowed, &publish_deny(role), &local_subject(&subject)),
                    role == writer,
                    "role account {role} {subject}"
                );
            }
        }
    }

    /// hgl-ai#1362 (B2c.1): additive receipt and completion grants across every non-Admin
    /// role, both rendered account exports/imports and single-account permissions, with no
    /// wildcard coverage for any other role and all ordinary note/build grants preserved.
    #[test]
    fn additive_receipt_and_completion_grants_cover_every_role() {
        let builder_note_pat = format!("{BUILDER_NOTES_PREFIX}.*");
        let recovery_note_pat = format!("{BUILD_RECOVERY_NOTES_PREFIX}.*");
        let completion_pat = format!("$KV.{KV_BUILD}.{COMPLETION_KEYS}");

        // 1. Access table rows: exact writers only, no unexpected reads on write-only rows.
        for (target, expected_writer) in [
            (Target::Subjects(builder_note_pat.clone()), Role::Builder),
            (Target::Subjects(recovery_note_pat.clone()), Role::Coord),
            (keys(KV_BUILD, COMPLETION_KEYS), Role::Builder),
        ] {
            let matching: Vec<Row> = access_table()
                .into_iter()
                .filter(|r| r.target == target)
                .collect();
            assert_eq!(matching.len(), 1, "{target:?}");
            let row = &matching[0];
            for role in Role::ALL.into_iter().filter(|r| *r != Role::Admin) {
                assert_eq!(
                    row.of(role).writes(),
                    role == expected_writer,
                    "{role} writes {target:?}"
                );
                assert!(!row.of(role).reads(), "{role} reads write row {target:?}");
            }
        }

        // 2. Role-account exports, imports, and rendered account publish blocks.
        let reg = every_role();
        let accounts_conf = render_accounts(&reg);
        let (exports, imports) = read_back(&accounts_conf);
        for (subject, expected_account) in [
            (&builder_note_pat, Role::Builder.account()),
            (&recovery_note_pat, Role::Coord.account()),
            (&completion_pat, Role::Builder.account()),
        ] {
            let exp = exports
                .iter()
                .find(|(s, _, _)| s == subject)
                .unwrap_or_else(|| panic!("missing export {subject}"));
            assert_eq!(exp.1, vec![expected_account], "export {subject}");
            for (account, list) in &imports {
                assert_eq!(
                    list.iter().any(|(s, _)| s == subject),
                    account == expected_account,
                    "{account} import {subject}"
                );
            }
        }

        let probe_builder_note = "hgl.notes.builder.w1";
        let probe_recovery_note = "hgl.notes.build-recovery.w1";
        let probe_completion = "$KV.HGL_BUILD.completion.del-1";
        let probe_completion_nested = "$KV.HGL_BUILD.completion.del-1.extra";
        let probe_ordinary_note = "hgl.notes.w1";
        let probe_run = "$KV.HGL_BUILD.run.20261207-120000-aaaaaa";

        // No role account gets a direct service or wildcard covering the three additive
        // resources except its designated publisher, in either hub or local subject form.
        for role in ACCOUNT_ROLES {
            let svcs: Vec<String> = role_services(role).into_iter().map(|s| s.subject).collect();
            let locals: Vec<String> = svcs.iter().map(|s| local_subject(s)).collect();
            let deny = publish_deny(role);
            let allows_hub = |subj: &str| svcs.iter().any(|p| nats_match(p, subj));
            let allows_local = |subj: &str| {
                let l = local_subject(subj);
                locals.iter().any(|p| nats_match(p, &l)) && !deny.iter().any(|d| nats_match(d, &l))
            };
            assert_eq!(
                allows_hub(probe_builder_note),
                role == Role::Builder,
                "{role} hub {probe_builder_note}"
            );
            assert_eq!(
                allows_local(probe_builder_note),
                role == Role::Builder,
                "{role} local {probe_builder_note}"
            );
            assert_eq!(
                allows_hub(probe_recovery_note),
                role == Role::Coord,
                "{role} hub {probe_recovery_note}"
            );
            assert_eq!(
                allows_local(probe_recovery_note),
                role == Role::Coord,
                "{role} local {probe_recovery_note}"
            );
            for key in [probe_completion, probe_completion_nested] {
                assert_eq!(allows_hub(key), role == Role::Builder, "{role} hub {key}");
                assert_eq!(
                    allows_local(key),
                    role == Role::Builder,
                    "{role} local {key}"
                );
            }
            // Existing ordinary note and run.>, plus HGL_BUILD reads, remain intact.
            let notes_writer = matches!(
                role,
                Role::Seat
                    | Role::Lander
                    | Role::Controller
                    | Role::Coord
                    | Role::Builder
                    | Role::Console
            );
            assert_eq!(allows_hub(probe_ordinary_note), notes_writer, "{role}");
            for subject in [
                "hgl.notes.deploy.w1",
                "$JS.API.DIRECT.GET.HGL_NOTES.hgl.notes.deploy.w1",
            ] {
                assert_eq!(
                    allows_hub(subject),
                    role == Role::Host,
                    "{role} hub {subject}"
                );
                assert_eq!(
                    allows_local(subject),
                    role == Role::Host,
                    "{role} local {subject}"
                );
            }
            let run_writer = matches!(
                role,
                Role::Seat
                    | Role::Lander
                    | Role::Controller
                    | Role::Coord
                    | Role::Builder
                    | Role::Console
            );
            assert_eq!(allows_hub(probe_run), run_writer, "{role}");
            let build_reader = notes_writer;
            assert_eq!(
                svcs.iter()
                    .any(|s| s == "$JS.API.DIRECT.GET.KV_HGL_BUILD.$KV.HGL_BUILD.>"),
                build_reader,
                "{role} HGL_BUILD read"
            );
        }

        // 3. Single-account permissions and rendered authorization block.
        assert!(permissions(Role::Admin).is_none());
        let auth_conf = render_authorization(&reg);
        for role in Role::ALL.into_iter().filter(|r| *r != Role::Admin) {
            let p = permissions(role).unwrap();
            let permits = |subj: &str| {
                p.publish_allow.iter().any(|a| nats_match(a, subj))
                    && !p.publish_deny.iter().any(|d| nats_match(d, subj))
            };
            assert_eq!(
                permits(probe_builder_note),
                role == Role::Builder,
                "{role} single {probe_builder_note}"
            );
            assert_eq!(
                permits(probe_recovery_note),
                role == Role::Coord,
                "{role} single {probe_recovery_note}"
            );
            for key in [probe_completion, probe_completion_nested] {
                assert_eq!(permits(key), role == Role::Builder, "{role} single {key}");
            }
            // No wildcard or direct grant in single-account `allow` matches a non-holder.
            assert_eq!(
                p.publish_allow
                    .iter()
                    .any(|a| nats_match(a, probe_builder_note)),
                role == Role::Builder,
                "{role} single allow {probe_builder_note}"
            );
            assert_eq!(
                p.publish_allow
                    .iter()
                    .any(|a| nats_match(a, probe_recovery_note)),
                role == Role::Coord,
                "{role} single allow {probe_recovery_note}"
            );
            assert_eq!(
                p.publish_allow
                    .iter()
                    .any(|a| nats_match(a, probe_completion)),
                role == Role::Builder,
                "{role} single allow {probe_completion}"
            );
            // Preserved ordinary grants.
            let notes_writer = matches!(
                role,
                Role::Seat
                    | Role::Lander
                    | Role::Controller
                    | Role::Coord
                    | Role::Builder
                    | Role::Console
            );
            assert_eq!(
                permits(probe_ordinary_note),
                notes_writer,
                "{role} ordinary note"
            );
            let run_writer = matches!(
                role,
                Role::Seat
                    | Role::Lander
                    | Role::Controller
                    | Role::Coord
                    | Role::Builder
                    | Role::Console
            );
            assert_eq!(permits(probe_run), run_writer, "{role} run.>");
            assert_eq!(
                permits("$JS.API.DIRECT.GET.KV_HGL_BUILD.$KV.HGL_BUILD.completion.del-1"),
                notes_writer || role == Role::Viewer,
                "{role} HGL_BUILD direct get"
            );

            // Check rendered single-account publish variable line directly.
            let var_prefix = format!("  {}_PUBLISH = ", role.account());
            if let Some(line) = auth_conf.lines().find(|l| l.starts_with(&var_prefix)) {
                assert_eq!(
                    line.contains(&format!("\"{builder_note_pat}\"")),
                    role == Role::Builder,
                    "{line}"
                );
                assert_eq!(
                    line.contains(&format!("\"{recovery_note_pat}\"")),
                    role == Role::Coord,
                    "{line}"
                );
                assert_eq!(
                    line.contains(&format!("\"{completion_pat}\"")),
                    role == Role::Builder,
                    "{line}"
                );
            }
        }
    }
}
