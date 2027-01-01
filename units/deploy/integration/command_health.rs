//! Run this executable as the agent, the installed command and the installer. Give the
//! agent a private environment so the test never changes the runner's own.
use anyhow::Result;
use futures::StreamExt;
use hgl_ai_deploy::{
    Options,
    limits::Limits,
    local::Helper,
    rights::{Installer, Program},
    serve,
};
use hgl_ai_kit::{
    Hub,
    hub::memory::MemoryHub,
    settings::{self, HOST_FILE_ENV},
};
use serde_json::json;
use std::{env, path::PathBuf, process::Command, sync::Arc};

const COMMIT: &str = "1111111111111111111111111111111111111111";
const OLD: &str = "2222222222222222222222222222222222222222";
const BOOT: &str = "20261218T020000Z";

#[derive(serde::Deserialize)]
struct Probe {
    directory: PathBuf,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [flag, verb] if flag == "--json" && verb == "health" => {
            let probe: Probe = settings::load("probe")?;
            for key in ["HOME", "XDG_CONFIG_HOME", "PATH"] {
                assert_eq!(env::var_os(key).unwrap(), probe.directory.as_os_str());
            }
            assert!(env::var_os("DEPLOY_TEST_PRIVATE").is_none());
            if probe.directory.join("noisy").exists() {
                use std::io::Write;
                std::io::stdout().write_all(&vec![b'x'; 128 * 1024])?;
                std::io::stdout().flush()?;
                // The reader must stop the command before EOF.
                std::future::pending::<()>().await;
            }
            let mut health = hgl_ai_kit::way::health("probe", "1", &[]);
            health["running_commit"] = COMMIT.into();
            println!("{health}");
            // As with a failed check, which the agent asks nothing about.
            if probe.directory.join("fail").exists() {
                std::process::exit(1);
            }
        }
        // As units/install answers: a refusal is on stdout too.
        [flag, group, verb] if flag == "--json" && group == "install" && verb == "rights" => {
            let request: serde_json::Value = serde_json::from_reader(std::io::stdin())?;
            if request["in_use"]["probe"][0] == "refused" {
                println!("{}", json!({"ok":false,"error":"no such version"}));
                std::process::exit(1);
            }
            let left = json!({"unit":"probe","version":request["in_use"]["probe"][0],
                "of":"probe","right":"writing note.>","by_apply":true});
            println!("{}", json!({"ok":true,"messages":[],"left_out":[left]}));
        }
        [flag, file] if flag == "--agent" => {
            let mut options = Options::load(file.as_ref())?;
            let agent = options.agent.as_mut().unwrap();
            let health = agent.units["probe"].command_health().await?;
            assert_eq!(health["unit"], "probe");
            let probe: Probe = settings::load_from(file.as_ref(), "probe")?;
            let noisy = probe.directory.join("noisy");
            std::fs::write(&noisy, "")?;
            let error = agent.units["probe"].command_health().await.unwrap_err();
            assert_eq!(error.to_string(), "too long an answer");
            std::fs::remove_file(noisy)?;
            // While no agent ran, the unit left its settings and another program came.
            agent.units.clear();
            std::fs::write(probe.directory.join("fail"), "")?;
            let program = probe.directory.join("hgl-ai-probe");
            std::fs::copy(env::current_exe()?, &program)?;
            agent.observed.get_mut("probe").unwrap().binary = program.clone();
            let (memory, _) = MemoryHub::scripted();
            let hub = Arc::new(memory.connect("deploy"));
            let name = "doc.deploy.host.demo";
            let seen =
                |version| json!({"probe": {"version": version, "where": "program hgl-ai-probe"}});
            let last = json!({
                "running_version": "1", "updated_at": BOOT, "observed": seen(OLD),
                "units": {"probe": {
                    "installed": OLD, "build": "20261218-160000-000000", "state": "idle",
                    "last_round": BOOT, "failed": {}, "seconds": {}, "since_us": 0
                }}
            });
            hub.doc_create(name, last).await?;
            let mut reports = hub.doc_watch(name).await?;
            reports.next().await.unwrap()?;
            let boot = BOOT.to_owned().into();
            // Each next report is there or the agent has ended, so nothing is waited for
            // that a wrong report would leave out.
            let story = async {
                let first = reports.next().await.unwrap()?.value;
                assert_eq!(first["observed"], seen(COMMIT));
                assert!(first["units"]["probe"]["installed"].is_null());
                // One of the documents that give the agent a pass.
                std::fs::remove_file(&program)?;
                let rules = memory.connect("rules");
                rules.doc_create("doc.rules.rules", json!({})).await?;
                let next = reports.next().await.unwrap()?.value;
                assert!(next["observed"].is_null(), "{next}");
                anyhow::Ok(())
            };
            tokio::select! {
                ended = serve(hub.clone(), &options, &boot) => panic!("the agent ended: {ended:?}"),
                told = story => told?,
            }
        }
        _ => {
            let dir = tempfile::tempdir()?;
            let file = dir.path().join("selected.toml");
            let exe = env::current_exe()?;
            let config = json!({
                "probe": {"directory": dir.path()},
                "deploy": {
                    "repo":"hgl-ai", "host":"demo", "contracts":"unused",
                    "hub":"unused", "credential":"unused",
                    "agent": {
                        "platform":"linux-x86_64", "reboot":"unused", "lock":dir.path().join("lock"),
                        "observed":{"probe":{"binary":exe}},
                        "units":{"probe":{
                            "binary":exe, "service":false, "helper":"unused",
                            "stage":dir.path(), "artifact":"unused"
                        }}
                    }
                }
            });
            std::fs::write(&file, toml::to_string(&config)?)?;
            let status = Command::new(exe)
                .arg("--agent")
                .arg(file)
                .env(HOST_FILE_ENV, dir.path().join("wrong.toml"))
                .env("HOME", dir.path())
                .env("XDG_CONFIG_HOME", dir.path())
                .env("PATH", dir.path())
                .env("DEPLOY_TEST_PRIVATE", "private")
                .status()?;
            assert!(status.success());

            let installer = Program(env::current_exe()?);
            let limits = Limits::default();
            // More than a pipe holds, as the files of a few versions are.
            let text = "x".repeat(1 << 20);
            let request = |version: &str| {
                json!({"in_use":{"probe":[version, "unknown"]},
                    "files":{"probe":{version:{"a file":text}}}})
            };
            let given = installer.give(&request("wanted"), &limits).await?;
            let left = given.left_out;
            assert_eq!((left.len(), left[0].version.as_str()), (1, "wanted"));
            assert!(given.read.iter().eq(["wanted"]));
            let refused = installer.give(&request("refused"), &limits).await;
            assert_eq!(refused.unwrap_err().to_string(), "no such version");
        }
    }
    Ok(())
}
