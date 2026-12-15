use super::*;
use crate::{
    Os, Output,
    nats::{Auth, render_conf},
    sys::fake::Fake,
    users::{Registry, Role},
};
use hgl_ai_proto::host::{HostKeys, Operation, Order};
use hgl_ai_test_hub::HubOptions;

fn issue(reg: &mut Registry, name: &str, role: Role) -> Credential {
    hgl_ai_bus::parse_credential(&reg.issue(name, role, false).unwrap())
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn only_account_layout_serves_orders_and_unsafe_layouts_report_why() {
    for layout in ["token", "single", "accounts"] {
        let d = tempfile::tempdir().unwrap();
        let sys = Fake::new(d.path(), Os::Linux);
        let mut reg = Registry::default();
        let admin = issue(&mut reg, "admin", Role::Admin);
        let host = issue(&mut reg, "alpha-host", Role::Host);
        let sender = issue(&mut reg, "issuer", Role::Controller);
        let token = crate::token::generate().unwrap();
        let (auth, admin, host) = match layout {
            "token" => (
                Auth::Token(&token),
                Credential::Token(token.clone()),
                Credential::Token(token.clone()),
            ),
            "single" => (Auth::Users(&reg), admin, host),
            _ => (Auth::Accounts(&reg), admin, host),
        };
        let store = d.path().join("store");
        std::fs::create_dir_all(&store).unwrap();
        let server = HubOptions::conf(render_conf(
            &crate::nats::loopback(0).ip().to_string(),
            0,
            &store,
            &auth,
        ))
        .dir(d.path())
        .start();
        let mut cfg = Config::new("alpha");
        cfg.hub.url = server.url().into();
        cfg.paths.data_dir = d.path().join("agent").display().to_string();
        let signer = sender.nkey_keypair().unwrap().unwrap();
        cfg.host_keys = Some(HostKeys {
            install: vec![signer.public_key()],
            restart: vec![],
        });
        let admin_bus = hgl_ai_bus::Bus::connect_with(server.url(), Some(admin.clone()))
            .await
            .unwrap();
        admin_bus.provision().await.unwrap();
        let mut server_cfg = cfg.clone();
        server_cfg.server = Some(Default::default());
        let data = server_cfg.data_dir().unwrap();
        sys.mkdir(&data).unwrap();
        reg.save(&sys, &data).unwrap();
        crate::hub::provision_hosts(&admin_bus, &server_cfg, &sys)
            .await
            .unwrap();
        let hub = connect_as(&cfg, Some(admin)).await.unwrap();
        let order = Order {
            id: "upgrade".into(),
            operation: Operation::Install {
                version: "1.2.4".into(),
                prior: "1.2.3".into(),
            },
        }
        .sign("alpha", &signer)
        .unwrap();
        hub.js
            .publish(
                subject("alpha", false),
                serde_json::to_vec(&order).unwrap().into(),
            )
            .await
            .unwrap()
            .await
            .unwrap();
        if layout != "accounts" {
            assert!(probe(&cfg, Some(host.clone())).await.is_err());
            let error = run(&cfg, Some(host), &sys).await.unwrap_err();
            let value = hub
                .js
                .get_key_value(BUCKET)
                .await
                .unwrap()
                .get("host.alpha")
                .await
                .unwrap()
                .unwrap();
            let report: serde_json::Value = serde_json::from_slice(&value).unwrap();
            assert_eq!(report["blocked"], error.to_string());
            assert_eq!(
                report
                    .get("running_commit")
                    .and_then(serde_json::Value::as_str),
                option_env!("HGL_AI_BUILD_COMMIT")
            );
            let feed = feed(&hub, "alpha").await.unwrap();
            assert_eq!(feed.cached_info().num_pending, 1);
            assert!(sys.runs().is_empty());
            continue;
        }
        probe(&cfg, Some(host.clone())).await.unwrap();
        let mut results = hub
            .client
            .subscribe(format!("$KV.{BUCKET}.host.alpha.result.upgrade"))
            .await
            .unwrap();
        hub.client.flush().await.unwrap();
        sys.on(|cmd| {
            if cmd.args.last().unwrap() == "status" {
                Output::success(r#"{"installed":"1.2.3","bridge":null,"builder":null}"#)
            } else {
                Output::failure(1, "stub refusal")
            }
        });
        tokio::select! {
            end = run(&cfg, Some(host), &sys) => panic!("unexpected exit {end:?}"),
            result = results.next() => {
                let result: serde_json::Value = serde_json::from_slice(&result.unwrap().payload).unwrap();
                assert_eq!(result["state"], "helper failed", "{result}");
                assert!(sys.runs().iter().any(|cmd| cmd.ends_with("install 1.2.4")));
            }
        }
    }
}
