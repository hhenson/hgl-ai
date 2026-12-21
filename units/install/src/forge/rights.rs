//! FORGE-4's table: what each role's user and token may do, and the probes that show it.
//!
//! Compare operator-supplied status observations offline. No API calls.
use serde::{Deserialize, Serialize};
/// A forge user's role: one row of FORGE-4's table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ForgeRole {
    /// One per bridge host: task branches, pull requests, comments. Never `main`.
    Bridge,
    /// The coordinator's user on the hub: intake branches and issues.
    Coordinator,
    /// A service that writes for the controller, triage or the architect.
    Service,
    /// A builder: reads.
    Builder,
    /// The lander: the only user that moves `main`.
    Lander,
    /// The release service: the release refs.
    Release,
    /// The owner, as administrator.
    Owner,
}

impl ForgeRole {
    pub const ALL: [ForgeRole; 7] = [
        ForgeRole::Bridge,
        ForgeRole::Coordinator,
        ForgeRole::Service,
        ForgeRole::Builder,
        ForgeRole::Lander,
        ForgeRole::Release,
        ForgeRole::Owner,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ForgeRole::Bridge => "bridge",
            ForgeRole::Coordinator => "coordinator",
            ForgeRole::Service => "service",
            ForgeRole::Builder => "builder",
            ForgeRole::Lander => "lander",
            ForgeRole::Release => "release",
            ForgeRole::Owner => "owner",
        }
    }
}

impl std::fmt::Display for ForgeRole {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// What one role's user and token have.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Row {
    /// The token's scopes, as the forge names them. Every token reads its own user.
    pub scopes: &'static [&'static str],
    /// The user's permission on each fleet repository: `read` or `write`; `None` for the
    /// administrator, who owns them.
    pub permission: Option<&'static str>,
    /// Whether the user may move the main branch (only the lander).
    pub moves_main: bool,
    pub admin: bool,
}

pub fn row(role: ForgeRole) -> Row {
    const WRITER: &[&str] = &["read:user", "write:repository", "write:issue"];
    match role {
        // Push task branches; open and comment on pull requests and issues. Never `main`.
        ForgeRole::Bridge | ForgeRole::Coordinator | ForgeRole::Service => Row {
            scopes: WRITER,
            permission: Some("write"),
            moves_main: false,
            admin: false,
        },
        ForgeRole::Builder => Row {
            scopes: &["read:user", "read:repository", "read:issue"],
            permission: Some("read"),
            moves_main: false,
            admin: false,
        },
        ForgeRole::Lander => Row {
            scopes: WRITER,
            permission: Some("write"),
            moves_main: true,
            admin: false,
        },
        // The release refs; `main` is the lander's.
        ForgeRole::Release => Row {
            scopes: &["read:user", "write:repository"],
            permission: Some("write"),
            moves_main: false,
            admin: false,
        },
        ForgeRole::Owner => Row {
            scopes: &["all"],
            permission: None,
            moves_main: false,
            admin: true,
        },
    }
}

impl Row {
    /// Whether the token's scopes grant `scope`; `write:X` grants `read:X`.
    pub fn grants(&self, scope: &str) -> bool {
        self.scopes.iter().any(|s| {
            *s == "all"
                || *s == scope
                || scope
                    .strip_prefix("read:")
                    .is_some_and(|c| s.strip_prefix("write:") == Some(c))
        })
    }
}

/// One request that tells whether a scope is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub scope: &'static str,
    pub method: &'static str,
    /// `{owner}` and `{repo}` are filled in.
    pub path: &'static str,
    /// A write probe sends an empty JSON object (or names something that cannot exist), which
    /// no route accepts.
    pub body: Option<&'static str>,
    /// The statuses that show the scope is held. A read holds it only by answering 200;
    /// a write by rejecting its empty body or its absent target.
    pub allowed: &'static [u16],
}

impl Probe {
    pub fn is_write(&self) -> bool {
        self.method != "GET"
    }
    pub fn path_for(&self, owner: &str, repo: &str) -> String {
        self.path.replace("{owner}", owner).replace("{repo}", repo)
    }
    pub fn line(&self) -> String {
        format!("{} {}", self.method, self.path)
    }
}

const READ: &[u16] = &[200];
const REJECTED: &[u16] = &[400, 422];
const ABSENT: &[u16] = &[404];

pub const PROBES: &[Probe] = &[
    Probe {
        scope: "read:repository",
        method: "GET",
        path: "/repos/{owner}/{repo}",
        body: None,
        allowed: READ,
    },
    Probe {
        scope: "read:issue",
        method: "GET",
        path: "/repos/{owner}/{repo}/issues?limit=1",
        body: None,
        allowed: READ,
    },
    Probe {
        scope: "read:organization",
        method: "GET",
        path: "/user/orgs",
        body: None,
        allowed: READ,
    },
    Probe {
        scope: "read:notification",
        method: "GET",
        path: "/notifications?limit=1",
        body: None,
        allowed: READ,
    },
    Probe {
        scope: "read:package",
        method: "GET",
        path: "/packages/{owner}",
        body: None,
        allowed: READ,
    },
    Probe {
        scope: "write:repository",
        method: "POST",
        path: "/repos/{owner}/{repo}/branches",
        body: Some("{}"),
        allowed: REJECTED,
    },
    Probe {
        scope: "write:issue",
        method: "POST",
        path: "/repos/{owner}/{repo}/issues",
        body: Some("{}"),
        allowed: REJECTED,
    },
    Probe {
        scope: "write:organization",
        method: "POST",
        path: "/orgs",
        body: Some("{}"),
        allowed: REJECTED,
    },
    Probe {
        scope: "write:user",
        method: "POST",
        path: "/user/keys",
        body: Some("{}"),
        allowed: REJECTED,
    },
    Probe {
        scope: "write:admin",
        method: "POST",
        path: "/admin/users",
        body: Some("{}"),
        allowed: REJECTED,
    },
    // Notification thread 0 does not exist, so nothing changes. No package probe: a delete
    // of a package that exists would succeed, and a probe must never change anything.
    Probe {
        scope: "write:notification",
        method: "PATCH",
        path: "/notifications/threads/0",
        body: Some("{}"),
        allowed: ABSENT,
    },
];

/// Scopes the forge has that no request here can show safely: a token with one is not seen.
/// The install issues none of them.
pub const UNPROBED: &[&str] = &[
    "read:admin",
    "write:package",
    "read:misc",
    "write:misc",
    "read:activitypub",
    "write:activitypub",
];

/// What a probe's reply shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    Allowed,
    Denied,
    /// The reply says nothing about rights: a server error, a throttle, a missing resource
    /// where the scope's own answer was expected.
    Unclear,
    /// A write probe succeeded: the token may have changed something.
    Changed,
}

pub fn classify(p: &Probe, status: u16) -> Seen {
    match status {
        401 | 403 => Seen::Denied,
        s if p.allowed.contains(&s) => Seen::Allowed,
        200..=299 if p.is_write() => Seen::Changed,
        _ => Seen::Unclear,
    }
}

/// How a token's observed rights differ from its row: what it has and should not, what it
/// lacks and should have.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Drift {
    pub extra: Vec<String>,
    pub missing: Vec<String>,
    pub unclear: Vec<String>,
}

impl Drift {
    pub fn is_clean(&self) -> bool {
        self.extra.is_empty() && self.missing.is_empty() && self.unclear.is_empty()
    }
}

/// Compare what the probes saw with `role`'s row.
pub fn compare(role: ForgeRole, seen: &[(Probe, Seen)]) -> Drift {
    let row = row(role);
    let mut d = Drift::default();
    for (p, s) in seen {
        let want = row.grants(p.scope);
        match s {
            Seen::Unclear => d.unclear.push(p.line()),
            Seen::Changed => d.extra.push(format!(
                "{} (accepted: it may have changed state)",
                p.line()
            )),
            Seen::Allowed if !want => d.extra.push(format!("{} ({})", p.line(), p.scope)),
            Seen::Denied if want => d.missing.push(format!("{} ({})", p.line(), p.scope)),
            _ => {}
        }
    }
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_grants_read_and_all_grants_everything() {
        let w = row(ForgeRole::Bridge);
        assert!(w.grants("write:repository"));
        assert!(w.grants("read:repository"));
        assert!(w.grants("read:issue"));
        assert!(!w.grants("write:organization"));
        assert!(!w.grants("read:organization"));
        assert!(row(ForgeRole::Owner).grants("write:admin"));
        let b = row(ForgeRole::Builder);
        assert!(b.grants("read:repository") && !b.grants("write:repository"));
    }

    #[test]
    fn only_the_lander_moves_main() {
        for r in ForgeRole::ALL {
            assert_eq!(row(r).moves_main, r == ForgeRole::Lander, "{r}");
        }
    }

    #[test]
    fn a_builder_token_with_a_write_scope_drifts() {
        let seen: Vec<_> = PROBES
            .iter()
            .map(|p| {
                let allowed = row(ForgeRole::Builder).grants(p.scope) || p.scope == "write:issue";
                (*p, if allowed { Seen::Allowed } else { Seen::Denied })
            })
            .collect();
        let d = compare(ForgeRole::Builder, &seen);
        assert_eq!(d.extra.len(), 1, "{d:?}");
        assert!(d.extra[0].contains("write:issue"));
        assert!(d.missing.is_empty());
    }

    #[test]
    fn a_token_missing_its_scope_and_an_unclear_reply_drift() {
        let seen = vec![
            (PROBES[0], Seen::Denied),
            (PROBES[1], Seen::Unclear),
            (PROBES[2], Seen::Denied),
        ];
        let d = compare(ForgeRole::Builder, &seen);
        assert_eq!(d.missing.len(), 1);
        assert_eq!(d.unclear.len(), 1);
        assert!(d.extra.is_empty());
    }

    #[test]
    fn replies_classify_by_status() {
        let read = PROBES[0];
        let write = PROBES[5];
        assert_eq!(classify(&read, 200), Seen::Allowed);
        assert_eq!(classify(&read, 403), Seen::Denied);
        assert_eq!(classify(&write, 422), Seen::Allowed);
        assert_eq!(classify(&write, 400), Seen::Allowed);
        assert_eq!(classify(&write, 201), Seen::Changed);
        assert_eq!(classify(&write, 401), Seen::Denied);
    }

    #[test]
    fn an_answer_that_is_not_the_scopes_own_is_unclear_not_allowed() {
        let read = PROBES[0];
        let write = PROBES[5];
        // A missing repository, a throttle and a server error say nothing about the token.
        for status in [404, 429, 500, 503, 301] {
            assert_eq!(classify(&read, status), Seen::Unclear, "{status}");
        }
        assert_eq!(classify(&write, 404), Seen::Unclear);
        assert_eq!(classify(&write, 429), Seen::Unclear);
        // Where an absent target is the allowed answer, it is.
        let absent = PROBES
            .iter()
            .find(|p| p.scope == "write:notification")
            .unwrap();
        assert_eq!(classify(absent, 404), Seen::Allowed);
        assert_eq!(classify(absent, 204), Seen::Changed);
    }

    #[test]
    fn every_scope_the_forge_names_is_probed_or_listed_as_unprobed() {
        let all = [
            "activitypub",
            "admin",
            "issue",
            "misc",
            "notification",
            "organization",
            "package",
            "repository",
            "user",
        ];
        for c in all {
            for level in ["read", "write"] {
                let scope = format!("{level}:{c}");
                let probed = PROBES.iter().any(|p| p.scope == scope);
                let listed = UNPROBED.contains(&scope.as_str());
                // read:user is the identity check; no scope counts as covered by another.
                assert!(
                    probed || listed || scope == "read:user",
                    "{scope} is neither probed nor listed"
                );
            }
        }
    }

    #[test]
    fn no_probe_can_change_anything_whatever_the_token_holds() {
        // A DELETE would succeed on a thing that exists; the only writes are rejected for an
        // empty body or aimed at a thing that cannot exist.
        for p in PROBES {
            assert_ne!(p.method, "DELETE", "{p:?}");
            if p.is_write() {
                assert!(
                    p.path.ends_with("/threads/0") || p.body == Some("{}"),
                    "{p:?}"
                );
            }
        }
    }

    #[test]
    fn write_probes_send_an_empty_object_and_only_write_probes_do() {
        for p in PROBES {
            assert_eq!(p.is_write(), p.scope.starts_with("write:"), "{p:?}");
            assert!(p.body.is_none_or(|b| b == "{}"));
            assert!(
                !p.allowed.is_empty()
                    && p.allowed
                        .iter()
                        .all(|s| !(200..300).contains(s) || !p.is_write())
            );
        }
        assert_eq!(PROBES[0].path_for("o", "r"), "/repos/o/r");
    }
}
