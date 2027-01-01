#[cfg(test)]
mod in_a_turn {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};
    use hgl_ai_kit::{
        ScriptedClock,
        hub::memory::{MemoryClient, MemoryHub},
        testing::relay::PlayedRelay,
    };

    const RUN: &str = "20261218-181500-6e7f80";

    /// A hub with the tester's rights and one run, and a controller's turn on it.
    async fn turn() -> (MemoryHub, ScriptedClock, MemoryClient, PlayedRelay) {
        let (hub, clock) = MemoryHub::scripted();
        let rights = include_str!("../../../../contracts/tester/hub.toml");
        let mut rights: Value = toml::from_str(rights).unwrap();
        rights["per_host"] = true.into();
        hub.rights(&rights);
        hub.unit("bridge", "bridge", true);
        let run = include_str!(
            "../../../../contracts/tester/doc.tester.run.v2.examples/ok/ready-from-built.json"
        );
        let mut run: Value = serde_json::from_str(run).unwrap();
        run["id"] = RUN.into();
        let tester = hub.connect("tester.test-a");
        let name = format!("doc.tester.run.{RUN}");
        tester.doc_create(&name, run).await.unwrap();
        let sends = [("req.tester.log", 1), ("req.tester.again", 1)];
        let bridge = Arc::new(hub.connect("bridge.host-a"));
        let relay = PlayedRelay::serve(bridge, "desk", "controller", &sends).await;
        (hub, clock, tester, relay.unwrap())
    }

    /// The command as the turn runs it. It has no host file.
    async fn run(relay: &PlayedRelay, args: &[&str]) -> Result<Done> {
        let words = ["test"].iter().chain(args);
        let ctx = Ctx {
            args: words.map(|a| (*a).to_owned()).collect(),
            host_file: Some("missing.toml".into()),
            env: relay.env(),
            ..Ctx::default()
        };
        let run = tokio::task::spawn_blocking(move || Test.run(&ctx));
        run.await.unwrap()
    }

    #[tokio::test]
    async fn a_command_gives_what_it_gives_on_the_hub() {
        let (hub, _clock, tester, relay) = turn().await;
        let mut requests = tester.requests("tester").await.unwrap();
        tokio::spawn(async move {
            while let Some(given) = requests.next().await {
                let given = given.unwrap();
                let m = given.message.clone().unwrap();
                let value = match m.env.kind.as_str() {
                    "req.tester.log" => json!({"data":STANDARD.encode("test unit ... ok\n")}),
                    _ => json!({"id":"20261218-181501-6e7f80"}),
                };
                let reply = Reply::value(value).body(&m.env.id);
                tester.answer(&m, reply).await.unwrap();
                given.ack().await.unwrap();
            }
        });
        let operator = hub.connect("operator");
        for args in [
            &["status", RUN][..],
            &["list"],
            &["list", "builder"],
            &["list", "--status", "pass", "--platform", "linux"],
            &["speed"],
            &["speed", "builder", "--platform", "linux-x86_64"],
            &["log", RUN, "--step", "unit"],
            &["again", RUN],
        ] {
            let given: Vec<_> = args[1..].iter().map(|a| (*a).to_owned()).collect();
            let on_the_hub = client(&operator, args[0], &given, None).await.unwrap();
            let empty = [json!([]), json!({})].contains(&on_the_hub.value);
            assert!(!empty, "{args:?}");
            let before = relay.exchanges().len();
            assert_eq!(run(&relay, args).await.unwrap(), on_the_hub, "{args:?}");
            assert!(relay.exchanges().len() > before, "{args:?}");
        }
    }

    #[tokio::test]
    async fn json_output_works_for_list_and_speed() {
        let (_hub, _clock, _tester, relay) = turn().await;
        for args in [
            &["test", "list", "--repo", "hgl-ai", "--limit", "1", "--json"][..],
            &["test", "speed", "builder", "--platform", "linux", "--json"],
        ] {
            let listed = args[1] == "list";
            let env = relay.env();
            let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
            let (code, out, err) = tokio::task::spawn_blocking(move || {
                let mut ctx = command::parse(&args, &mut std::io::empty()).unwrap();
                ctx.host_file = Some("missing.toml".into());
                ctx.env = env;
                let (mut out, mut err) = (Vec::new(), Vec::new());
                let code = command::run_parsed(
                    &Test,
                    &args,
                    Ok(ctx),
                    &mut std::io::empty(),
                    &mut out,
                    &mut err,
                );
                let out = String::from_utf8(out).unwrap();
                let err = String::from_utf8(err).unwrap();
                (code, out, err)
            })
            .await
            .unwrap();
            assert_eq!(code, command::EXIT_OK, "{err}");
            assert!(err.is_empty(), "{err}");
            let parsed: Value = serde_json::from_str(out.trim()).unwrap();
            assert!(parsed.is_array() || parsed.is_object(), "{parsed}");
            if listed {
                assert_eq!(parsed[0]["id"], RUN);
            }
        }
    }

    #[tokio::test]
    async fn an_again_with_no_answer_names_its_request() {
        let (_hub, clock, tester, relay) = turn().await;
        let mut requests = tester.requests("tester").await.unwrap();
        let taken = async {
            let given = requests.next().await.unwrap().unwrap();
            let id = given.message.as_ref().unwrap().env.id.clone();
            given.ack().await.unwrap();
            clock.advance(chrono::Duration::minutes(5));
            id
        };
        let (lost, id) = tokio::join!(run(&relay, &["again", RUN]), taken);
        let lost = lost.unwrap_err().to_string();
        assert_eq!(lost, format!("outcome unknown for {id}"));
    }
}
