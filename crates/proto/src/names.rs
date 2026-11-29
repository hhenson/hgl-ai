/// Current note envelope version.
pub const NOTE_VERSION: u32 = 1;

pub const STREAM_NOTES: &str = "HGL_NOTES";

pub const SUBJECT_PREFIX: &str = "hgl.notes";

pub const KV_STATE: &str = "HGL_STATE";

/// The controller's decision log in `HGL_STATE` (OWN-8).
pub const KEY_DECISIONS: &str = "decisions.log";

pub const KV_HOSTS: &str = "HGL_HOSTS";

pub const KV_TREES: &str = "HGL_TREES";

pub const KV_LOCKS: &str = "HGL_LOCKS";

pub const KV_ENDED: &str = "HGL_ENDED";

/// The broadcast seat (PROTO-7).
pub const BROADCAST: &str = "all";

/// The owner channel (docs/owner.md §4): status reports, thread events, no age limit.
pub const STREAM_OWNER: &str = "HGL_OWNER";

/// One record per owner thread; only the console writes it.
pub const KV_THREADS: &str = "HGL_THREADS";

/// Daily samples per repository; the coordinator writes them.
pub const KV_METRICS: &str = "HGL_METRICS";

/// The console's own state (sign-in sessions, the pending `p2` batch); only the console
/// reads or writes it.
pub const KV_CONSOLE: &str = "HGL_CONSOLE";

/// A hub user's inbox prefix (hgl-ai#111): `_INBOX.<nkey>`, its public NKey. Its JetStream
/// and KV replies and deliveries go there, and `nats.conf` lets each user subscribe to its
/// own prefix only, so no client sees another's. It stays under `_INBOX.`, which a hub
/// whose `nats.conf` predates it allows every client: upgrade clients first, then the hub.
pub fn user_inbox(nkey: &str) -> String {
    format!("_INBOX.{nkey}")
}

/// Where a role's account finds the hub's JetStream API on a hub with an account per role
/// (hgl-ai#141): `$JS.API.<x>` is `JS.HUB.API.<x>`, a bucket's `$KV.<b>.<k>` is
/// `JS.HUB.API.$KV.<b>.<k>` (a JetStream context with this API prefix writes there), and
/// note, owner and usage subjects and acknowledgements keep their names.
pub const HUB_API_PREFIX: &str = "JS.HUB.API";

/// The inbox prefix of the `viewer` hub user (the console's page, docs/owner.md §3): its
/// replies and deliveries come here, the only subjects it may subscribe to, so it never
/// sees another client's replies on `_INBOX.>`. The page uses the same (`web/src/hub.ts`).
pub const VIEWER_INBOX: &str = "_INBOX_VIEWER";

/// The `HGL_STATE` keys the console's page reads (`web/src/tables.ts`, `STATE_KEYS`);
/// the `viewer` user may read no other.
pub const VIEWER_STATE_KEYS: [&str; 6] = ["prs", "backlog", "landed.log", "tasks", "mode", "hold"];

/// The Slack adapter's delivery state and thread mappings.
pub const KV_SLACK: &str = "HGL_SLACK";

/// Pre-check rules and counters.
pub const KV_PRECHECK: &str = "HGL_PRECHECK";

/// A bucket no hub role may write and every role reads: `doctor` (`hub boundary`) tries a
/// write there that its role must not have, to detect one that arrives (hgl-ai#146).
pub const KV_CANARY: &str = "HGL_CANARY";

/// Last Slack adapter startup result, readable by doctor.
pub const SLACK_STARTUP_KEY: &str = "slack.startup";

/// Rules and decision records for the screen.
pub const KV_SCREEN: &str = "HGL_SCREEN";

pub const SCREEN_RULE_KEYS: &str = "rule.>";

pub const SCREEN_LOG_KEYS: &str = "log.>";

/// Owner words (OWN-5).
pub const OWNER_PREFIX: &str = "hgl.owner";

/// One owner event per Slack workspace, channel and reply or action timestamp in a thread.
pub const SLACK_OWNER_FILTER: &str = "hgl.owner.thread.*.slack.*.*.*";

/// The Slack adapter's durable owner feed.
pub const SLACK_FEED: &str = "slack";

/// Console-generated Slack batches, scoped to a workspace and private channel.
pub const SLACK_DIGEST_PREFIX: &str = "hgl.owner.digest";

/// Independent Slack delivery for status digests.
pub const SLACK_STATUS_FEED: &str = "slack-status";

/// Agent traffic for the owner: `hgl.console.status`, `hgl.console.thread.<id>`.
pub const CONSOLE_PREFIX: &str = "hgl.console";

/// Owner notes to a seat travel on `hgl.notes.owner.<seat>`, which only the console's hub
/// user may publish; a note with sender `owner` is valid only there (OWN-5).
pub const OWNER_NOTES_PREFIX: &str = "hgl.notes.owner";

/// Screen replies and digests (PROTO-20).
pub const SCREEN_NOTES_PREFIX: &str = "hgl.notes.screen";

/// The screen's sender name and intake address.
pub const SCREEN: &str = "screen";

/// The sender of the owner's words; never a seat.
pub const OWNER: &str = "owner";

/// The sender of the console's own notes (`tick`); never a seat.
pub const CONSOLE: &str = "console";

/// Names no configured seat may take.
pub const RESERVED_SEATS: [&str; 4] = [BROADCAST, OWNER, CONSOLE, SCREEN];

/// A repository's one key: its name in lower case. GitHub resolves a repository's name
/// whatever its case, so every record, lock, pin and comparison takes this spelling, made
/// where the name comes in (the configuration, a command line, a note, GitHub's answer).
pub fn repo_key(repo: &str) -> String {
    repo.to_ascii_lowercase()
}

/// Serde for a repository name field: read and written as its [`repo_key`].
pub mod repo_serde {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &str, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&super::repo_key(v))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        String::deserialize(d).map(|r| super::repo_key(&r))
    }

    /// The same for an optional name.
    pub mod opt {
        use serde::{Deserialize, Deserializer, Serializer};

        pub fn serialize<S: Serializer>(v: &Option<String>, s: S) -> Result<S::Ok, S::Error> {
            match v {
                Some(r) => s.serialize_some(&super::super::repo_key(r)),
                None => s.serialize_none(),
            }
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
            Option::<String>::deserialize(d).map(|r| r.map(|r| super::super::repo_key(&r)))
        }
    }
}
