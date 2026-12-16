//! Exercise the role's headerless legacy write, then only production CASes.
use super::*;
use crate::{
    nats::{Auth, render_conf},
    users::{Registry, Role, local_subject},
};
use hgl_ai_proto::host::{BUCKET, DEPLOY_HISTORY_FULL, DEPLOY_KEY, deploy_stop_id};

// Interrupt after the real alert has been acknowledged but before its
// confirmation CAS. A fresh deployer has only the stored intent to go on.
struct Interrupt<'a>(Hub<'a>);

impl Journal for Interrupt<'_> {
    fn now(&self) -> i64 {
        self.0.now()
    }
    async fn save(&mut self, record: &Record) -> Result<()> {
        if record.pending.is_none() {
            return Err(other("interrupted before confirmation"));
        }
        self.0.save(record).await
    }
    async fn delivered(&self, id: &str) -> Result<bool> {
        self.0.delivered(id).await
    }
    async fn alert(&self, id: &str, body: &str) -> Result<()> {
        self.0.alert(id, body).await
    }
    async fn daemons(&self, _: &str, _: i64, _: DeployCheck<'_>) -> Result<bool> {
        panic!("a full record must stop before work")
    }
}

fn legacy(positional: bool, history: bool) -> Vec<u8> {
    let mut value = serde_json::json!({
        "last_round":"","state":"idle","seconds":{},"since_us":0,"failed":{MAIN:""}
    });
    if history {
        value["installed"] = BASE.into();
        value["pending"] = MAIN.into();
        value["unconfirmed"] = serde_json::json!([NEXT]);
    }
    if positional {
        value = serde_json::json!([
            value["installed"],
            "",
            "idle",
            null,
            null,
            value["failed"],
            {},
            0,
            value["pending"],
            if history { vec![NEXT] } else { vec![] },
            null
        ]);
    }
    let room = hgl_ai_bus::MAX_VALUE_BYTES - serde_json::to_vec(&value).unwrap().len();
    let failed = if positional {
        &mut value[5]
    } else {
        &mut value["failed"]
    };
    failed[MAIN] = "x".repeat(room).into();
    let bytes = serde_json::to_vec(&value).unwrap();
    assert_eq!(bytes.len(), 1_048_576);
    bytes
}

async fn full_role_round(positional: bool, history: bool) {
    let dir = tempfile::tempdir().unwrap();
    let mut registry = Registry::default();
    let mut issue = |name, role| {
        let text = registry.issue(name, role, false).unwrap();
        hgl_ai_bus::parse_credential(&text).unwrap().unwrap()
    };
    let admin = issue("hub-admin", Role::Admin);
    let deploy = issue("deploy_chief", Role::Host);
    std::fs::create_dir(dir.path().join("store")).unwrap();
    let conf = render_conf(
        "127.0.0.1",
        0,
        &dir.path().join("store"),
        &Auth::Accounts(&registry),
    );
    let server = hgl_ai_test_hub::HubOptions::conf(conf)
        .dir(dir.path())
        .start();
    let connect = |cred: &Credential| {
        let Credential::Nkey { seed, .. } = cred else {
            unreachable!()
        };
        async_nats::ConnectOptions::with_nkey(seed.clone())
            .custom_inbox_prefix(cred.inbox_prefix().unwrap())
            .connect(server.url())
    };
    let js = async_nats::jetstream::new(connect(&admin).await.unwrap());
    js.query_account().await.unwrap();
    Bus::connect_with(server.url(), Some(admin))
        .await
        .unwrap()
        .provision()
        .await
        .unwrap();

    let payload = legacy(positional, history);
    let mut expected: Record = serde_json::from_slice(&payload).unwrap();
    let writer = async_nats::jetstream::new(connect(&deploy).await.unwrap());
    let seq = writer
        .publish(
            local_subject(&format!("$KV.{BUCKET}.{DEPLOY_KEY}")),
            payload.into(),
        )
        .await
        .unwrap()
        .await
        .unwrap()
        .sequence;
    let controller = Seat::new("chief").unwrap();
    let sys = Fake::new(dir.path(), Os::Linux);
    let f = fixture(&sys, Scenario::default());
    {
        let bus = Bus::connect_with(server.url(), Some(deploy.clone()))
            .await
            .unwrap();
        assert!(bus.uses_role_account());
        let (record, revision) = bus.deploy_record().await.unwrap();
        assert_eq!(revision, seq);
        assert!(record.as_ref() == Some(&expected));
        let mut first = Deployer {
            local: f.local,
            services: f.services.clone(),
            record: record.unwrap(),
            hub: Interrupt(Hub {
                bus: &bus,
                host: "lab",
                controller: controller.clone(),
                services: &f.services,
                revision,
            }),
        };
        let error = first.recover().await.unwrap_err();
        assert!(
            error
                .to_string()
                .contains("interrupted before confirmation"),
            "{error}"
        );
    }

    let bus = Bus::connect_with(server.url(), Some(deploy)).await.unwrap();
    let (record, revision) = bus.deploy_record().await.unwrap();
    assert_eq!(revision, seq + 1);
    let stopped = record.unwrap();
    let id = deploy_stop_id(stopped.since_us, DEPLOY_HISTORY_FULL);
    assert_eq!(stopped.pending.as_ref(), Some(&id));
    assert!(bus.deploy_alert_confirmed(&controller, &id).await.unwrap());
    if let Some(old) = expected.pending.take() {
        expected.unconfirmed.insert(old);
    }
    let verify = |r: &Record| {
        assert_eq!(r.state, State::Broken);
        assert_eq!(r.reason.as_deref(), Some(DEPLOY_HISTORY_FULL));
        assert_eq!(r.installed, expected.installed);
        assert!(r.failed == expected.failed);
        assert_eq!(r.unconfirmed, expected.unconfirmed);
    };
    verify(&stopped);
    let mut restarted = Deployer {
        local: fixture(&sys, Scenario::default()).local,
        services: f.services.clone(),
        record: stopped,
        hub: Hub {
            bus: &bus,
            host: "lab",
            controller,
            services: &f.services,
            revision,
        },
    };
    restarted.recover().await.unwrap();
    let (confirmed, rev) = bus.deploy_record().await.unwrap();
    assert_eq!(rev, revision + 1);
    let confirmed = confirmed.unwrap();
    verify(&confirmed);
    assert!(confirmed.pending.is_none());
    restarted.round().await.unwrap();
    let (record, rev) = bus.deploy_record().await.unwrap();
    assert_eq!(rev, revision + 2);
    let record = record.unwrap();
    verify(&record);
    assert!(record.pending.is_none());
    let mut notes = js.get_stream("HGL_NOTES").await.unwrap();
    assert_eq!(notes.info().await.unwrap().state.messages, 1);
    assert!(sys.runs().is_empty());
}

#[tokio::test]
async fn headerless_sparse_idle_recovers_as_deploy_role() {
    for history in [false, true] {
        full_role_round(false, history).await;
    }
}

#[tokio::test]
async fn headerless_positional_idle_recovers_as_deploy_role() {
    for history in [false, true] {
        full_role_round(true, history).await;
    }
}
