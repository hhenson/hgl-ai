//! Run this executable as both the agent and the installed command. Give the
//! agent a private environment so the test never changes the runner's own.
use anyhow::Result;
use hgl_ai_deploy::{Options, local::Helper};
use hgl_ai_kit::settings::{self, HOST_FILE_ENV};
use serde_json::json;
use std::{env, path::PathBuf, process::Command};

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let args: Vec<_> = env::args_os().skip(1).collect();
    match args.as_slice() {
        [flag, verb] if flag == "--json" && verb == "health" => {
            #[derive(serde::Deserialize)]
            struct Probe {
                directory: PathBuf,
            }
            let probe: Probe = settings::load("probe")?;
            for key in ["HOME", "XDG_CONFIG_HOME", "PATH"] {
                assert_eq!(env::var_os(key).unwrap(), probe.directory.as_os_str());
            }
            assert!(env::var_os("DEPLOY_TEST_PRIVATE").is_none());
            println!("{}", hgl_ai_kit::way::health("probe", "1", &[]));
        }
        [flag, file] if flag == "--agent" => {
            let options = Options::load(file.as_ref())?;
            let health = options.agent.unwrap().units["probe"]
                .command_health()
                .await?;
            assert_eq!(health["unit"], "probe");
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
                        "platform":"linux-x86_64", "reboot":"unused", "lock":"unused",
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
        }
    }
    Ok(())
}
