use super::*;
use hgl_ai_proto::host::{BUCKET, DEPLOY_KEY, DEPLOY_SCHEDULE, ORDERS, consumer, record, subject};

fn deploy_rows(controller: &str) -> Vec<Row> {
    use Access::{No, R, RW, W};
    let own = |target, host| Row {
        host,
        ..row(target, [No; 9])
    };
    let alert = format!("{SUBJECT_PREFIX}.deploy.{controller}");
    vec![
        own(Target::AccountInfo, R),
        own(
            Target::DirectKeys {
                bucket: KV_CANARY.into(),
                keys: ">".into(),
            },
            R,
        ),
        own(keys(BUCKET, DEPLOY_KEY), RW),
        own(
            Target::ProvisionedFeed {
                stream: hgl_ai_proto::STREAM_EVENTS.into(),
                consumer: hgl_ai_proto::responder_consumer(DEPLOY_SCHEDULE),
            },
            R,
        ),
        own(Target::StreamInfo(format!("KV_{KV_HOSTS}")), R),
        // Instance IDs include the host ID and a random ID as separate tokens.
        own(keys(KV_HOSTS, "bridge.*.>"), R),
        own(keys(KV_HOSTS, "builder.*"), R),
        own(
            Target::DirectKeys {
                bucket: KV_STATE.into(),
                keys: hgl_ai_proto::LANDER_HEARTBEAT.into(),
            },
            R,
        ),
        // No sequence lookup, generic direct get or ordinary inbox access.
        own(
            Target::LastForSubject {
                stream: hgl_ai_proto::STREAM_NOTES.into(),
                subject: alert.clone(),
            },
            R,
        ),
        own(subj(alert), W),
    ]
}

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
    rows.extend(deploy_rows("*"));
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
    if let Some(controller) = deploy_controller(&user.name) {
        if !accounts {
            return Vec::new();
        }
        return deploy_rows(controller.as_str())
            .into_iter()
            .flat_map(|r| r.target.services(r.host))
            .map(|s| local_subject(&s.subject))
            .collect();
    }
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
    fn deploy_grants_are_exclusive_and_bound_to_the_controller() {
        let mut reg = Registry::default();
        reg.issue("alpha-host", Role::Host, false).unwrap();
        reg.issue("deploy_chief", Role::Host, false).unwrap();
        assert!(reg.issue("deploy_other", Role::Host, false).is_err());
        assert!(reg.issue("deploy_all", Role::Host, false).is_err());
        let deploy = reg.get("deploy_chief").unwrap();
        let own = allow(deploy, true);
        assert!(allow(deploy, false).is_empty());
        let host = allow(reg.get("alpha-host").unwrap(), true);
        for subject in [
            "hgl.notes.deploy.chief".to_owned(),
            local_subject("$JS.API.DIRECT.GET.HGL_NOTES.hgl.notes.deploy.chief"),
            local_subject(&format!("$KV.{BUCKET}.{DEPLOY_KEY}")),
            local_subject(&format!(
                "$JS.API.DIRECT.GET.KV_{KV_STATE}.$KV.{KV_STATE}.{}",
                hgl_ai_proto::LANDER_HEARTBEAT
            )),
        ] {
            assert!(own.contains(&subject));
            assert!(!host.contains(&subject));
        }
        assert!(
            !own.iter()
                .any(|s| s.contains(ORDERS) || s == "hgl.notes.*" || s.ends_with(".main"))
        );
        let conf = render_accounts(&reg);
        assert!(audit(&conf, &reg).unwrap().problems.is_empty());
        let bad = conf.replace("hgl.notes.deploy.chief", "hgl.notes.*");
        assert!(!audit(&bad, &reg).unwrap().problems.is_empty());
    }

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
