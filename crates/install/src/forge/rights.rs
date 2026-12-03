//! FORGE-4's table: what each role's user and token may do, and the probes that show it.
//!
//! A token's scopes cannot be read back with the token itself (the listing needs the
//! user's password), so `doctor` asks the forge instead: each probe is a request that
//! the forge refuses for want of a scope or a permission (401 or 403), and otherwise
//! rejects for its empty body (4xx) before it changes anything. A probe that succeeds is
//! reported as a failure for that reason too.

use hgl_ai_config::ForgeRole;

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
    /// A write probe sends an empty JSON object, which no route accepts.
    pub body: Option<&'static str>,
}

impl Probe {
    pub fn is_write(&self) -> bool {
        self.body.is_some()
    }
    pub fn path_for(&self, owner: &str, repo: &str) -> String {
        self.path.replace("{owner}", owner).replace("{repo}", repo)
    }
    pub fn line(&self) -> String {
        format!("{} {}", self.method, self.path)
    }
}

pub const PROBES: &[Probe] = &[
    Probe {
        scope: "read:repository",
        method: "GET",
        path: "/repos/{owner}/{repo}",
        body: None,
    },
    Probe {
        scope: "read:issue",
        method: "GET",
        path: "/repos/{owner}/{repo}/issues?limit=1",
        body: None,
    },
    Probe {
        scope: "read:organization",
        method: "GET",
        path: "/user/orgs",
        body: None,
    },
    Probe {
        scope: "read:notification",
        method: "GET",
        path: "/notifications?limit=1",
        body: None,
    },
    Probe {
        scope: "write:repository",
        method: "POST",
        path: "/repos/{owner}/{repo}/branches",
        body: Some("{}"),
    },
    Probe {
        scope: "write:issue",
        method: "POST",
        path: "/repos/{owner}/{repo}/issues",
        body: Some("{}"),
    },
    Probe {
        scope: "write:organization",
        method: "POST",
        path: "/orgs",
        body: Some("{}"),
    },
    Probe {
        scope: "write:user",
        method: "POST",
        path: "/user/keys",
        body: Some("{}"),
    },
    Probe {
        scope: "write:admin",
        method: "POST",
        path: "/admin/users",
        body: Some("{}"),
    },
];

/// What a probe's reply shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seen {
    Allowed,
    Denied,
    /// The reply says nothing about rights (a server error).
    Unclear,
    /// A write probe succeeded: the token may have changed something.
    Changed,
}

pub fn classify(p: &Probe, status: u16) -> Seen {
    match status {
        401 | 403 => Seen::Denied,
        500..=599 => Seen::Unclear,
        200..=299 if p.is_write() => Seen::Changed,
        _ => Seen::Allowed,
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
        let write = PROBES[4];
        assert_eq!(classify(&read, 200), Seen::Allowed);
        assert_eq!(classify(&read, 404), Seen::Allowed);
        assert_eq!(classify(&read, 403), Seen::Denied);
        assert_eq!(classify(&write, 422), Seen::Allowed);
        assert_eq!(classify(&write, 201), Seen::Changed);
        assert_eq!(classify(&write, 503), Seen::Unclear);
        assert_eq!(classify(&write, 401), Seen::Denied);
    }

    #[test]
    fn write_probes_send_an_empty_object_and_only_write_probes_do() {
        for p in PROBES {
            assert_eq!(p.is_write(), p.scope.starts_with("write:"), "{p:?}");
            assert!(p.body.is_none_or(|b| b == "{}"));
        }
        assert_eq!(PROBES[0].path_for("o", "r"), "/repos/o/r");
    }
}
