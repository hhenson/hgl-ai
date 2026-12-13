use super::*;
use hgl_ai_proto::host::{BUCKET, ORDERS, consumer, record, subject};

/// The account has all labels so adding its first user needs only a reload.
/// Each user's allow list below instantiates these rows for exactly one label.
fn host_rows(label: Option<&str>) -> Vec<Row> {
    use Access::{No, R, W};
    let own = |target, host| Row {
        host,
        ..row(target, [No; 9])
    };
    let name = label.map_or_else(|| "*".into(), consumer);
    let key = record(label.unwrap_or("*"));
    vec![
        own(Target::AccountInfo, R),
        own(
            Target::DirectKeys {
                bucket: KV_CANARY.into(),
                keys: ">".into(),
            },
            R,
        ),
        own(
            Target::ProvisionedFeed {
                stream: ORDERS.into(),
                consumer: name,
            },
            R,
        ),
        own(keys(BUCKET, &key), W),
        own(keys(BUCKET, &format!("{key}.result.*")), W),
    ]
}

pub(super) fn rows() -> Vec<Row> {
    use Access::{No, R, W};
    let mut rows = host_rows(None);
    for (target, controller, host_restart, coord) in [
        // Bus::connect uses account info to discover the imported API.
        (Target::AccountInfo, No, R, No),
        (subj(subject("*", false)), W, No, No),
        (subj(subject("*", true)), No, W, No),
        (
            Target::DirectKeys {
                bucket: BUCKET.into(),
                keys: ">".into(),
            },
            R,
            R,
            R,
        ),
    ] {
        let mut grant = row(target, [No; 9]);
        grant.access[1] = coord;
        grant.controller = controller;
        grant.host_restart = host_restart;
        rows.push(grant);
    }
    rows
}

pub(super) fn allow(user: &User, accounts: bool) -> Vec<String> {
    let Ok(label) = host_label(&user.name) else {
        return Vec::new();
    };
    if !accounts {
        // Only report why the agent is disabled.
        return vec![format!("$KV.{BUCKET}.{}", record(label))];
    }
    host_rows(Some(label))
        .into_iter()
        .flat_map(|r| r.target.services(r.host))
        .map(|s| local_subject(&s.subject))
        .collect()
}

pub(super) fn permissions(user: &User, accounts: bool) -> String {
    let subjects = allow(user, accounts);
    if subjects.is_empty() {
        return "{ deny: [\">\"] }".into();
    }
    format!("{{ allow: {} }}", conf_list(&subjects))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_binds_two_hosts_to_their_own_rows() {
        let mut reg = Registry::default();
        assert!(reg.issue("bad", Role::Host, false).is_err());
        for name in ["a-host", "b-host"] {
            reg.issue(name, Role::Host, false).unwrap();
        }
        reg.issue("seat", Role::Seat, false).unwrap();
        reg.issue("scheduler-client", Role::Coord, false).unwrap();
        reg.issue("issuer", Role::Controller, false).unwrap();
        reg.issue("operator", Role::HostRestart, false).unwrap();
        let conf = render_accounts(&reg);
        let clean = audit(&conf, &reg).unwrap();
        assert_eq!(clean.layout, Layout::Accounts);
        assert!(clean.problems.is_empty(), "{clean:?}");
        let key = local_subject(&format!("$KV.{BUCKET}.host.a"));
        let get = local_subject(&format!("$JS.API.STREAM.MSG.GET.{ORDERS}"));
        let extra_grant = |role: Role, target: &str| {
            let start = format!("{}_PUBLISH = {{ allow = [", role.account());
            conf.replacen(&start, &format!("{start}\"{target}\", "), 1)
        };
        for bad in [
            conf.replacen(&key, "", 1),
            conf.replacen(&key, &format!("{key}\", \"{get}"), 1),
            extra_grant(Role::Seat, &key),
            extra_grant(Role::Coord, &subject("*", false)),
            extra_grant(Role::Coord, &subject("*", true)),
            extra_grant(Role::Controller, &subject("*", true)),
            extra_grant(Role::HostRestart, &subject("*", false)),
            conf.replacen("host-a", "host-b", 1),
            conf.replacen(
                &subscribe_allow(Role::Host, &reg.get("a-host").unwrap().nkey)[0],
                "_INBOX.>",
                1,
            ),
        ] {
            assert!(bad != conf);
            assert!(!audit(&bad, &reg).unwrap().problems.is_empty());
        }
    }
}
