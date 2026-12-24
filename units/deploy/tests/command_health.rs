//! Run this executable as the agent, the installed command and the installer. Give the
//! agent a private environment so the test never changes the runner's own.
use anyhow::Result;
use hgl_ai_deploy::{
    Options,
    limits::Limits,
    local::Helper,
    rights::{Installer, Program},
};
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
