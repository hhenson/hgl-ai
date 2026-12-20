use super::*;

// ---- One account per role (hgl-ai#141) ----------------------------------------------
//
// The broker checks a publish on its subject only, and JetStream writes its replies
// inside its account unchecked, so no permission inside one account is a boundary
// between roles. On this layout `HUB` holds every stream and bucket and only the admin
// user; each other role has an account without JetStream whose only way into `HUB` is
// the services `HUB` exports to it: a reply to a role's request goes back to the role's
// account, never into `HUB`. The exports come from one table, [`access_table`].

/// The account that holds the streams and buckets, and the admin user.
pub const HUB_ACCOUNT: &str = "HUB";

/// The console's durable `HGL_OWNER` feed (`hgl_ai_owner::FEED`).
pub const CONSOLE_FEED: &str = "console";

impl Role {
    /// The role's account on the account layout.
    pub fn account(self) -> &'static str {
        match self {
            Role::Seat => "SEAT",
            Role::Host => "HOST",
            Role::HostRestart => "HOST_RESTART",
            Role::Lander => "LANDER",
            Role::Controller => "CONTROLLER",
            Role::Coord => "COORD",
            Role::Builder => "BUILDER",
            Role::Console => "CONSOLE",
            Role::Slack => "SLACK",
            Role::Screen => "SCREEN",
            Role::ScreenRules => "SCREEN_RULES",
            Role::PrecheckRules => "PRECHECK_RULES",
            Role::Precheck => "PRECHECK",
            Role::ControllerBridge => "CONTROLLER_BRIDGE",
            Role::Scheduler => "SCHEDULER",
            Role::ForgeAdaptor => "FORGE_ADAPTOR",
            Role::ForgeBackup => "FORGE_BACKUP",
            Role::ReviewRecipe => "REVIEW_RECIPE",
            // Not rendered yet: the viewer's account and imports are hgl-ai#148.
            Role::Viewer => "VIEWER",
            Role::Admin => HUB_ACCOUNT,
        }
    }
}

/// A service `HUB` exports: requests on `subject`, answered by one message or by several
/// (`stream`: a pull's batch, a direct get's).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Service {
    pub subject: String,
    pub stream: bool,
}

impl Target {
    /// The services `access` to this target takes.
    pub fn services(&self, access: Access) -> Vec<Service> {
        let mut out = Vec::new();
        if access.reads() {
            match self {
                Target::AccountInfo => out.push(api("INFO")),
                Target::StreamInfo(stream) => out.push(api(&format!("STREAM.INFO.{stream}"))),
                Target::Keys { bucket, keys } => {
                    let s = kv(bucket);
                    out.push(api_stream(&format!("DIRECT.GET.{s}.$KV.{bucket}.{keys}")));
                    // The stream's state (counts, and key names by subject filter) only
                    // with every key: some keys are read by subject alone.
                    if keys == ">" {
                        out.push(api(&format!("STREAM.INFO.{s}")));
                        out.push(api_stream(&format!("DIRECT.GET.{s}")));
                        out.push(api(&format!("STREAM.MSG.GET.{s}")));
                        out.extend(consumers(&s));
                    }
                }
                Target::DirectKeys { bucket, keys } => {
                    let s = kv(bucket);
                    out.push(api_stream(&format!("DIRECT.GET.{s}.$KV.{bucket}.{keys}")));
                    if keys == ">" {
                        out.push(api(&format!("STREAM.INFO.{s}")));
                    }
                }
                Target::Stream(s) => {
                    out.push(api(&format!("STREAM.INFO.{s}")));
                    out.push(api(&format!("STREAM.MSG.GET.{s}")));
                    out.extend(consumers(s));
                    out.push(api(&format!("CONSUMER.DURABLE.CREATE.{s}.*")));
                    out.push(plain(format!("$JS.ACK.{s}.>")));
                }
                Target::Feed { stream, consumer } => {
                    let (s, c) = (stream, consumer);
                    out.push(api(&format!("STREAM.INFO.{s}")));
                    out.push(api(&format!("CONSUMER.CREATE.{s}.{c}")));
                    out.push(api(&format!("CONSUMER.CREATE.{s}.{c}.>")));
                    out.push(api(&format!("CONSUMER.DURABLE.CREATE.{s}.{c}")));
                    out.extend(feed_pull(s, c));
                }
                Target::ProvisionedFeed { stream, consumer } => {
                    out.extend(feed_pull(stream, consumer));
                }
                Target::LastForSubject { stream, subject } => {
                    out.push(api_stream(&format!("DIRECT.GET.{stream}.{subject}")));
                }
                Target::BySequence(s) => {
                    out.push(api(&format!("STREAM.INFO.{s}")));
                    out.push(api(&format!("STREAM.MSG.GET.{s}")));
                }
                Target::Canary(bucket) => {
                    let s = kv(bucket);
                    out.push(api(&format!("STREAM.INFO.{s}")));
                    out.push(api(&format!("STREAM.MSG.GET.{s}")));
                    out.push(api_stream(&format!("DIRECT.GET.{s}.$KV.{bucket}.>")));
                }
                Target::Subjects(_) => {}
            }
        }
        if access.writes() {
            match self {
                Target::Keys { bucket, keys } | Target::DirectKeys { bucket, keys } => {
                    out.push(plain(format!("$KV.{bucket}.{keys}")))
                }
                Target::Subjects(s) => out.push(plain(s.clone())),
                _ => {}
            }
        }
        out
    }
}

fn feed_pull(stream: &str, consumer: &str) -> [Service; 3] {
    [
        api(&format!("CONSUMER.INFO.{stream}.{consumer}")),
        api_stream(&format!("CONSUMER.MSG.NEXT.{stream}.{consumer}")),
        plain(format!("$JS.ACK.{stream}.{consumer}.>")),
    ]
}

/// The subject a role's account imports `hub_subject` as: the JetStream API and bucket
/// writes under [`hgl_ai_proto::HUB_API_PREFIX`], everything else by its own name.
pub fn local_subject(hub_subject: &str) -> String {
    let p = hgl_ai_proto::HUB_API_PREFIX;
    if let Some(rest) = hub_subject.strip_prefix("$JS.API.") {
        format!("{p}.{rest}")
    } else if hub_subject.starts_with("$KV.") {
        format!("{p}.{hub_subject}")
    } else {
        hub_subject.to_string()
    }
}

/// The services `role` may use, from the access table, each once.
pub fn role_services(role: Role) -> Vec<Service> {
    let mut out: std::collections::BTreeSet<Service> = Default::default();
    for row in access_table() {
        out.extend(row.target.services(row.of(role)));
    }
    out.into_iter().collect()
}

/// Keys whose rows narrow a bucket some roles write whole. Account imports only add, so
/// a role whose row does not write such a key has it denied on its publish permission
/// (a deny wins over its bucket-wide allow): the per-PR author ledgers, which only the
/// coordinator writes (hgl-ai#736), the controller's runbook and its history, which only
/// the lander publishes (hgl-ai#721), the review policy and its history, which only the
/// lander writes too (hgl-ai#2526), the controller bridge's durable release decisions
/// (hgl-ai#764), the forge providers' finding records, which builders only read
/// (hgl-ai#833), and the forge doctor's change log (hgl-ai#1062).
pub const WRITE_NARROWED: &[&str] = &[
    "authors.>",
    hgl_ai_proto::capacity::KEY,
    hgl_ai_proto::KEY_COORD_OPERATOR,
    hgl_ai_proto::KEY_COORD_TASK_HEADS,
    hgl_ai_proto::GATE_ANSWER_KEYS,
    hgl_ai_proto::GATE_SPEED_KEYS,
    hgl_ai_proto::GATE_SPEED_CONSOLE,
    hgl_ai_proto::OWNER_LAND_KEYS,
    "idle-intake.>",
    "idle-intake-ack.>",
    "controller.runbook",
    "controller.runbook.>",
    hgl_ai_proto::review_policy::KEY,
    hgl_ai_proto::review_policy::KEYS,
    hgl_ai_proto::LANDER_KEYS,
    "forge.findings.>",
    hgl_ai_proto::KEY_FORGE_FIXES,
    hgl_ai_proto::INBOX_RELEASE_KEYS,
    hgl_ai_proto::SCHEDULE_STATE_KEYS,
    hgl_ai_proto::SEQUENCE_STATE_KEYS,
    hgl_ai_proto::usage_dispatch::KEY,
];

/// The local subjects `role`'s users may not publish although an import allows them:
/// each [`WRITE_NARROWED`] key of `HGL_STATE` that its row does not let the role write.
pub fn publish_deny(role: Role) -> Vec<String> {
    if role == Role::Host {
        // No HGL_STATE import. This role has exact per-user allows.
        return Vec::new();
    }
    let mut out = Vec::new();
    for row in access_table() {
        if let Target::Keys { bucket, keys } = &row.target
            && bucket == hgl_ai_proto::KV_STATE
            && WRITE_NARROWED.contains(&keys.as_str())
            && !row.of(role).writes()
        {
            out.push(local_subject(&format!("$KV.{bucket}.{keys}")));
        }
    }
    out
}

/// What `HUB` exports to the role accounts: each service once, with the accounts it is
/// for. Every service names at least one account (an export naming none would be open to
/// every account).
pub fn exports() -> BTreeMap<Service, Vec<Role>> {
    let mut out: BTreeMap<Service, Vec<Role>> = BTreeMap::new();
    for role in ACCOUNT_ROLES {
        for s in role_services(role) {
            out.entry(s).or_default().push(role);
        }
    }
    out
}

/// `nats.conf` for one account per role (hgl-ai#141), in place of the `authorization`
/// block: `HUB` with the admin users, JetStream and its service exports, and one account
/// per role with its imports. Every account, export and import is there whether or not
/// the role has users yet, so the first user of a role needs only the reload that adds
/// it (a reload that added the account left its imports unanswered: r1 on hgl-ai#152).
/// Each user publishes only on what its account imports, and subscribes to its own inbox
/// only (hgl-ai#111). Viewer users are not rendered: their account is hgl-ai#148.
pub fn render_accounts(reg: &Registry) -> String {
    let used: std::collections::BTreeSet<Role> = reg.users.iter().map(|u| u.role).collect();
    let user_line = |u: &User, perms: Option<&str>| match perms {
        Some(_) if u.role == Role::Host => format!(
            "      {{ nkey: \"{}\", permissions: {{ publish: {}, subscribe: {{ allow: {} }} }} }}  # {} ({})\n",
            u.nkey,
            access_host::permissions(u, true),
            conf_list(&subscribe_allow(u.role, &u.nkey)),
            u.name,
            u.role
        ),
        Some(v) => format!(
            "      {{ nkey: \"{}\", permissions: {{ publish: ${v}, subscribe: {{ allow: {} }} }} }}  # {} ({})\n",
            u.nkey,
            conf_list(&subscribe_allow(u.role, &u.nkey)),
            u.name,
            u.role
        ),
        None => format!(
            "      {{ nkey: \"{}\" }}  # {} ({})\n",
            u.nkey, u.name, u.role
        ),
    };
    let mut s = String::new();
    for role in ACCOUNT_ROLES
        .iter()
        .filter(|r| **r != Role::Host && used.contains(r))
    {
        let local: Vec<String> = role_services(*role)
            .iter()
            .map(|x| local_subject(&x.subject))
            .collect();
        let deny = publish_deny(*role);
        if deny.is_empty() {
            s.push_str(&format!(
                "{}_PUBLISH = {{ allow = {} }}\n",
                role.account(),
                conf_list(&local)
            ));
        } else {
            s.push_str(&format!(
                "{}_PUBLISH = {{ allow = {}, deny = {} }}\n",
                role.account(),
                conf_list(&local),
                conf_list(&deny)
            ));
        }
    }
    s.push_str(&format!(
        "accounts {{\n  {HUB_ACCOUNT} {{\n    jetstream: enabled\n    users: [\n"
    ));
    for u in reg.users.iter().filter(|u| u.role == Role::Admin) {
        s.push_str(&user_line(u, None));
    }
    s.push_str("    ]\n    exports: [\n");
    for (svc, roles) in exports() {
        let accounts: Vec<&str> = roles.iter().map(|r| r.account()).collect();
        s.push_str(&format!(
            "      {{ service: \"{}\", accounts: [{}]{} }}\n",
            svc.subject,
            accounts.join(", "),
            if svc.stream {
                ", response_type: stream"
            } else {
                ""
            }
        ));
    }
    s.push_str("    ]\n  }\n");
    for role in ACCOUNT_ROLES.iter() {
        let var = format!("{}_PUBLISH", role.account());
        s.push_str(&format!("  {} {{\n    users: [\n", role.account()));
        for u in reg.users.iter().filter(|u| u.role == *role) {
            s.push_str(&user_line(u, Some(&var)));
        }
        s.push_str("    ]\n    imports: [\n");
        for svc in role_services(*role) {
            let to = local_subject(&svc.subject);
            let to = if to == svc.subject {
                String::new()
            } else {
                format!(", to: \"{to}\"")
            };
            s.push_str(&format!(
                "      {{ service: {{ account: {HUB_ACCOUNT}, subject: \"{}\" }}{to} }}\n",
                svc.subject
            ));
        }
        s.push_str("    ]\n  }\n");
    }
    if let Some(key) = &reg.probe {
        s.push_str(&format!("  RELOAD {{ users: [{{ nkey: \"{key}\", permissions: {{ publish: {{ deny: [\">\"] }}, subscribe: {{ deny: [\">\"] }} }} }}] }}\n"));
    }
    s.push_str("}\n");
    s
}

/// The streams `role` may look up (`STREAM.INFO`) by the access table, by stream name
/// (a bucket's is `KV_<bucket>`): what `doctor` checks are there (`hub`).
pub fn stream_reads(role: Role) -> std::collections::BTreeSet<String> {
    role_services(role)
        .into_iter()
        .filter_map(|s| {
            s.subject
                .strip_prefix("$JS.API.STREAM.INFO.")
                .map(String::from)
        })
        .collect()
}
