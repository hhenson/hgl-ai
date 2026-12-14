use super::*;

/// How `nats.conf` lets users in, as `doctor` reads it (`hub accounts`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Layout {
    /// No users: one shared token, or none.
    Token,
    /// Users with permissions, all in one account: role boundaries are not enforced.
    OneAccount { users: usize },
    /// One account per role (hgl-ai#141).
    Accounts,
}

/// What [`audit`] finds: the layout, and on the account layout every way it is wider
/// than [`render_accounts`] would make it from the registry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Audit {
    pub layout: Layout,
    pub problems: Vec<String>,
}

/// Whether every subject `required` matches is matched by `pattern` too (`*` is one token,
/// a final `>` one or more): a broader deny refuses what a narrower one would.
pub(super) fn subject_covered(pattern: &str, required: &str) -> bool {
    let p: Vec<&str> = pattern.split('.').collect();
    let r: Vec<&str> = required.split('.').collect();
    for (i, t) in p.iter().enumerate() {
        match (*t, r.get(i)) {
            (">", at) => return at.is_some(),
            ("*", Some(&x)) if x != ">" => {}
            (t, Some(&x)) if t != "*" && t == x => {}
            _ => return false,
        }
    }
    p.len() == r.len()
}

/// Check a hub's `nats.conf` against the registry and the access table (hgl-ai#141):
/// each role's users in its own account and nowhere else, the admin alone in `HUB`,
/// JetStream in `HUB` only, no stream exports, and service exports from `HUB` only, each
/// to no account the table does not give it. Exports the table has and the file lacks are
/// not problems: they take nothing away from the boundary.
pub fn audit(text: &str, reg: &Registry) -> std::result::Result<Audit, String> {
    use crate::conf::Value;
    let conf = crate::conf::parse(text)?;
    let Some(accounts) = conf.get("accounts") else {
        let users = conf
            .get("authorization")
            .and_then(|a| a.get("users"))
            .map_or(0, |u| u.items().len());
        return Ok(Audit {
            layout: if users == 0 {
                Layout::Token
            } else {
                Layout::OneAccount { users }
            },
            problems: Vec::new(),
        });
    };
    let mut problems: Vec<String> = conf
        .repeated_keys()
        .into_iter()
        .map(|k| format!("{k} is given more than once (by case): ambiguous"))
        .collect();
    if accounts.get(HUB_ACCOUNT).is_none() {
        problems.push(format!("no {HUB_ACCOUNT} account"));
    }
    if conf.get("authorization").is_some() {
        problems.push("an `authorization` block beside the accounts".to_string());
    }
    let by_key: BTreeMap<&str, &User> = reg.users.iter().map(|u| (u.nkey.as_str(), u)).collect();
    let want = exports();
    let mut placed: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let str_of = |v: Option<&Value>| v.and_then(Value::as_str).map(str::to_string);
    for (name, acct) in accounts.entries() {
        for u in acct.get("users").map(Value::items).unwrap_or_default() {
            let Some(nkey) = u.get("nkey").and_then(Value::as_str) else {
                problems.push(format!("{name} has a user without an NKey"));
                continue;
            };
            match by_key.get(nkey) {
                Some(user) => {
                    placed.entry(&user.nkey).or_default().push(name);
                    let permissions = u.get("permissions");
                    let allows = |kind| {
                        permissions
                            .and_then(|p| p.get(kind))
                            .and_then(|p| p.get("allow"))
                            .map(Value::items)
                            .unwrap_or_default()
                            .into_iter()
                            .filter_map(Value::as_str)
                            .map(String::from)
                            .collect::<std::collections::BTreeSet<_>>()
                    };
                    let publish = allows("publish");
                    if user.role == Role::Host {
                        let expected = access_host::allow(user, true);
                        if expected.is_empty()
                            || publish != expected.into_iter().collect()
                            || allows("subscribe")
                                != subscribe_allow(user.role, nkey).into_iter().collect()
                            || permissions
                                .and_then(|p| p.get("publish"))
                                .and_then(|p| p.get("deny"))
                                .is_some()
                        {
                            problems.push(format!(
                                "{} lacks its exact host label and inbox grants",
                                user.name
                            ));
                        }
                    } else if matches!(
                        user.role,
                        Role::Seat
                            | Role::Lander
                            | Role::Builder
                            | Role::Controller
                            | Role::Coord
                            | Role::HostRestart
                    ) {
                        let want = role_services(user.role);
                        if publish.is_empty()
                            || publish.iter().any(|p| {
                                !want
                                    .iter()
                                    .any(|s| subject_covered(&local_subject(&s.subject), p))
                            })
                        {
                            problems.push(format!("{} may publish beyond its role", user.name));
                        }
                    }
                    // Effective publish permissions: the narrowed keys its role's rows do
                    // not write must be denied, or an import covers them (hgl-ai#736). A
                    // file rendered before the deny existed has none.
                    if let Some(role) = ACCOUNT_ROLES.iter().find(|r| r.account() == name.as_str())
                    {
                        let denied: Vec<&str> = u
                            .get("permissions")
                            .and_then(|p| p.get("publish"))
                            .and_then(|p| p.get("deny"))
                            .map(Value::items)
                            .unwrap_or_default()
                            .into_iter()
                            .filter_map(Value::as_str)
                            .collect();
                        for subject in publish_deny(*role) {
                            if !denied.iter().any(|d| subject_covered(d, &subject)) {
                                problems.push(format!(
                                    "{name} user {} may publish {subject}: its publish permissions lack the deny",
                                    user.name
                                ));
                            }
                        }
                    }
                }
                // A transient reload challenge has no registry entry and no
                // imports. Both directions must be completely denied.
                None if name == "RELOAD"
                    && ["publish", "subscribe"].iter().all(|kind| {
                        u.get("permissions")
                            .and_then(|v| v.get(kind))
                            .and_then(|v| v.get("deny"))
                            .is_some_and(|v| v.items().iter().any(|s| s.as_str() == Some(">")))
                    }) => {}
                None => problems.push(format!(
                    "{name} has a user the registry lacks ({})",
                    fingerprint(nkey)
                )),
            }
        }
        let js = str_of(acct.get("jetstream"));
        let js_on = acct.get("jetstream").is_some()
            && !matches!(js.as_deref(), Some("disabled" | "false" | "disable"));
        if js_on && name != HUB_ACCOUNT {
            problems.push(format!("{name} has JetStream"));
        }
        // Imports: from `HUB` only, services only, each one the table gives the account's
        // role, under the local name `render_accounts` gives it.
        let role = ACCOUNT_ROLES.iter().find(|r| r.account() == name.as_str());
        for i in acct.get("imports").map(Value::items).unwrap_or_default() {
            let Some(svc) = i.get("service") else {
                problems.push(format!("{name} has an import that is not a service"));
                continue;
            };
            let from = str_of(svc.get("account")).unwrap_or_default();
            let subject = str_of(svc.get("subject")).unwrap_or_default();
            let Some(role) = role.filter(|_| from == HUB_ACCOUNT) else {
                problems.push(format!("{name} imports {subject} from {from:?}"));
                continue;
            };
            if !role_services(*role).iter().any(|s| s.subject == subject) {
                problems.push(format!("{name} imports {subject}, beyond the access table"));
                continue;
            }
            let to = str_of(i.get("to")).unwrap_or_else(|| subject.clone());
            if to != local_subject(&subject) {
                problems.push(format!("{name} imports {subject} as {to}"));
            }
        }
        for e in acct.get("exports").map(Value::items).unwrap_or_default() {
            if let Some(s) = str_of(e.get("stream")) {
                problems.push(format!("{name} exports the stream {s}"));
                continue;
            }
            let Some(subject) = str_of(e.get("service")) else {
                problems.push(format!("{name} has an export that is not a service"));
                continue;
            };
            if name != HUB_ACCOUNT {
                problems.push(format!(
                    "{name} exports {subject}: only {HUB_ACCOUNT} exports"
                ));
                continue;
            }
            // An export with no recipients, by omission or an empty list, is public.
            let to: Vec<&str> = e
                .get("accounts")
                .map(Value::items)
                .unwrap_or_default()
                .into_iter()
                .filter_map(Value::as_str)
                .collect();
            if to.is_empty() {
                problems.push(format!("{HUB_ACCOUNT} exports {subject} to every account"));
                continue;
            }
            let allowed: Vec<&str> = want
                .iter()
                .find(|(svc, _)| svc.subject == subject)
                .map(|(_, roles)| roles.iter().map(|r| r.account()).collect())
                .unwrap_or_default();
            if allowed.is_empty() {
                problems.push(format!(
                    "{HUB_ACCOUNT} exports {subject}, which the access table has not"
                ));
                continue;
            }
            let wider: Vec<&str> = to.into_iter().filter(|a| !allowed.contains(a)).collect();
            if !wider.is_empty() {
                problems.push(format!(
                    "{HUB_ACCOUNT} exports {subject} to {}, beyond the access table",
                    wider.join(", ")
                ));
            }
        }
    }
    for u in &reg.users {
        let at = placed.get(u.nkey.as_str()).cloned().unwrap_or_default();
        let own = u.role.account();
        match (u.role, at.as_slice()) {
            // Not rendered until the viewer has its account (hgl-ai#148).
            (Role::Viewer, []) => {}
            (_, [a]) if *a == own => {}
            (_, []) => problems.push(format!("{} ({}) is in no account", u.name, u.role)),
            (_, _) => problems.push(format!(
                "{} ({}) is in {}, not {own} alone",
                u.name,
                u.role,
                at.join(", ")
            )),
        }
    }
    Ok(Audit {
        layout: Layout::Accounts,
        problems,
    })
}
