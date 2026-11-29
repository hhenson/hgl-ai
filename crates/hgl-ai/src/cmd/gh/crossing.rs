//! Agent callers delegate the complete gated operation. The helper acquires its own
//! landing lock and uses only the landing user's installed configuration and binaries.
use super::*;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

const REQUEST_LIMIT: usize = 64 * 1024;
const HELPER: &str = "/usr/local/libexec/hgl-approve-and-merge";

#[derive(Serialize, Deserialize)]
pub(super) enum Operation {
    Land(LandArgs),
    Once(GateArgs),
    TrainFront(hgl_ai_gh::train::Front),
}

impl Operation {
    fn target(&self) -> (&str, u64, &str) {
        let g = match self {
            Self::Land(a) => &a.gate,
            Self::Once(g) => g,
            Self::TrainFront(f) => return (&f.repo, f.pr, &f.head),
        };
        (&g.repo, g.pr, &g.head)
    }

    fn options(&self) -> Option<(&GateArgs, LandOpts)> {
        let a = match self {
            Self::Land(a) => a,
            Self::Once(g) => return Some((g, g.opts())),
            Self::TrainFront(_) => return None,
        };
        let mut o = a.gate.opts();
        o.timeout = a.timeout;
        o.interval = a.interval;
        o.sync_pins = !a.no_pins;
        o.trailer = a.trailer.clone();
        o.footer = a.footer.clone();
        o.lock_wait = a.gate.lock_wait.unwrap_or(LandOpts::default().lock_wait);
        Some((&a.gate, o))
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    operation: Operation,
    json: bool,
}

pub(super) async fn run(
    ctx: &Ctx,
    cfg: &hgl_ai_config::Config,
    s: &Settings,
    gh: &GhCli,
    op: Operation,
) -> anyhow::Result<i32> {
    if let Some((gate, opts)) = op.options()
        && gate.dry_run
    {
        let bus = dry_run_bus(cfg, "verdicts and receipts are").await;
        let result = land::plan(
            &ReadOnly(gh.clone()),
            s,
            bus.as_ref(),
            &gate.repo,
            gate.pr,
            &gate.head,
            &opts,
        )
        .await
        .map_err(lift)?;
        return report(ctx, result);
    }
    let bus = Bus::connect(cfg).await?;
    if cfg.github.landing_via_sudo {
        let (repo, pr, head) = op.target();
        check_target(repo, pr, head)?;
        if bus
            .state_get(hgl_ai_gh::state::KEY_HOLD)
            .await?
            .is_some_and(|h| hgl_ai_gh::table::hold_active(&h.value, chrono::Utc::now()))
        {
            return Err(NotReady("landing deferred while GitHub is on hold".into()).into());
        }
        let main = match &op {
            Operation::TrainFront(f) => f.main.clone(),
            _ => hgl_ai_gh::merge::current_main(gh, &s.full(repo))
                .await
                .map_err(lift)?,
        };
        let mut cmd = tokio::process::Command::new("/usr/bin/sudo");
        cmd.args([
            "-n",
            "-u",
            "hgl-lander",
            "--",
            HELPER,
            repo,
            &pr.to_string(),
            head,
            &main,
        ])
        .stdin(Stdio::piped())
        .kill_on_drop(true);
        let data = serde_json::to_vec(&Request {
            operation: op,
            json: ctx.json,
        })?;
        anyhow::ensure!(
            data.len() <= REQUEST_LIMIT,
            "landing options exceed size limit"
        );
        let mut child = cmd.spawn()?;
        let mut pipe = child.stdin.take().expect("piped");
        pipe.write_all(&data).await?;
        drop(pipe);
        return Ok(child.wait().await?.code().unwrap_or(1));
    }
    execute(ctx, cfg, s, gh, &bus, op, None).await
}

fn check_target(repo: &str, pr: u64, head: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        repo == "hgl-ai" && pr > 0 && hgl_ai_proto::check_head(head).is_ok(),
        "invalid landing helper target"
    );
    Ok(())
}

fn decode(
    input: impl Read,
    repo: &str,
    pr: u64,
    head: &str,
    main: &str,
) -> anyhow::Result<Request> {
    check_target(repo, pr, head)?;
    anyhow::ensure!(
        hgl_ai_proto::check_head(main).is_ok(),
        "invalid landing helper main"
    );
    let mut bytes = Vec::new();
    input
        .take(REQUEST_LIMIT as u64 + 1)
        .read_to_end(&mut bytes)?;
    anyhow::ensure!(
        bytes.len() <= REQUEST_LIMIT,
        "landing options exceed size limit"
    );
    let request: Request =
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid landing options"))?;

    anyhow::ensure!(
        request.operation.target() == (repo, pr, head),
        "landing target mismatch"
    );
    if let Operation::TrainFront(f) = &request.operation {
        anyhow::ensure!(f.main == main, "train landing main mismatch");
    }
    if let Some((g, _)) = request.operation.options() {
        anyhow::ensure!(
            !g.dry_run && !g.triaged && !g.hygiene_read && g.closes.is_none(),
            "delegated landings require the configured gate and registered task"
        );
    }
    Ok(request)
}

pub(super) async fn receive(
    cfg: &hgl_ai_config::Config,
    s: &Settings,
    gh: &GhCli,
    repo: &str,
    pr: u64,
    head: &str,
    main: &str,
) -> anyhow::Result<i32> {
    let request = decode(std::io::stdin().lock(), repo, pr, head, main)?;
    anyhow::ensure!(
        cfg.github.merge_token_file.is_some(),
        "merge needs the merge token (see install.md)"
    );
    anyhow::ensure!(
        !cfg.github.landing_via_sudo && cfg.github.token_file.is_some(),
        "landing helper needs its dedicated configuration and bot credential (see install.md)"
    );
    let ctx = Ctx {
        config_path: None,
        json: request.json,
    };
    execute(
        &ctx,
        cfg,
        s,
        gh,
        &Bus::connect(cfg).await?,
        request.operation,
        Some(main.as_bytes().try_into()?),
    )
    .await
}

async fn execute(
    ctx: &Ctx,
    cfg: &hgl_ai_config::Config,
    s: &Settings,
    gh: &GhCli,
    bus: &Bus,
    op: Operation,
    main: Option<[u8; 40]>,
) -> anyhow::Result<i32> {
    if let Operation::TrainFront(f) = &op {
        let kind = hgl_ai_gh::train::land_front(gh, s, bus, f)
            .await
            .map_err(train_error)?;
        println!("#{}: front landing {}", f.pr, kind.word());
        return Ok(if kind.satisfied() {
            EXIT_OK
        } else {
            crate::cmd::EXIT_NOT_READY
        });
    }
    let (g, mut o) = op.options().expect("ordinary landing options");
    o.builds = Some(gate_builds(cfg)?);
    o.gate.pinned_main = main;
    let result = match &op {
        Operation::Land(_) => land::land(gh, s, bus, &g.repo, g.pr, &g.head, &o).await,
        Operation::TrainFront(_) => unreachable!("handled above"),
        Operation::Once(_) => land::merge_once(gh, s, bus, &g.repo, g.pr, &g.head, &o).await,
    };
    report(ctx, result.map_err(lift)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use serde_json::{Value, json};

    const HEAD: &str = "1111111111111111111111111111111111111111";
    const MAIN: &str = "2222222222222222222222222222222222222222";

    #[derive(Parser)]
    struct Args {
        #[command(flatten)]
        land: LandArgs,
    }

    fn request(once: bool) -> Value {
        let land = Args::parse_from(["test", "hgl-ai", "7", HEAD]).land;
        let operation = if once {
            Operation::Once(land.gate)
        } else {
            Operation::Land(land)
        };
        serde_json::to_value(Request {
            operation,
            json: true,
        })
        .unwrap()
    }

    #[test]
    fn delegated_requests_pin_target_and_reject_gate_overrides() {
        let decode_body = |v: &Value| decode(v.to_string().as_bytes(), "hgl-ai", 7, HEAD, MAIN);
        for once in [true, false] {
            let body = request(once);
            assert!(decode_body(&body).unwrap().json);
            let gate = if once {
                "/operation/Once"
            } else {
                "/operation/Land/gate"
            };
            for (key, value) in [
                ("pr", json!(8)),
                ("repo", json!("other")),
                ("head", json!(MAIN)),
                ("closes", json!(7)),
                ("triaged", json!(true)),
                ("hygiene_read", json!(true)),
                ("dry_run", json!(true)),
                ("config", json!("private-marker")),
            ] {
                let mut invalid = body.clone();
                invalid.pointer_mut(gate).unwrap()[key] = value;
                let err = decode_body(&invalid).err().unwrap();
                assert!(!err.to_string().contains("private-marker"));
            }
        }
        let body = request(true).to_string();
        for (repo, pr, head, main) in [
            ("other", 7, HEAD, MAIN),
            ("hgl-ai", 0, HEAD, MAIN),
            ("hgl-ai", 7, "--config", MAIN),
            ("hgl-ai", 7, HEAD, "origin/main"),
        ] {
            assert!(decode(body.as_bytes(), repo, pr, head, main).is_err());
        }
        let oversized = vec![b'x'; REQUEST_LIMIT + 1];
        assert_eq!(
            decode(&oversized[..], "hgl-ai", 7, HEAD, MAIN)
                .err()
                .unwrap()
                .to_string(),
            "landing options exceed size limit"
        );
    }

    #[test]
    fn delegated_train_front_pins_main_and_accepts_only_the_target() {
        let body = json!({"operation": {"TrainFront": {
            "repo": "hgl-ai", "pr": 7, "head": HEAD, "main": MAIN, "revision": 42
        }}, "json": false});
        let parse = |value: &Value| decode(value.to_string().as_bytes(), "hgl-ai", 7, HEAD, MAIN);
        assert!(parse(&body).is_ok());
        for (key, value) in [
            ("pr", json!(8)),
            ("head", json!(MAIN)),
            ("main", json!(HEAD)),
            ("repo", json!("other")),
            ("triaged", json!(true)),
            ("what", json!("private-marker")),
        ] {
            let mut invalid = body.clone();
            invalid["operation"]["TrainFront"][key] = value;
            assert!(
                !parse(&invalid)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("private-marker")
            );
        }
    }

    #[test]
    fn installed_helper_executes_only_fixed_command_with_clean_environment() {
        use std::process::Command;
        let script = include_str!("../../../../../packaging/hgl-approve-and-merge");
        // Substitute only the installed binary to observe its argv, cwd and environment.
        let probe = r#"/bin/sh -c 'test "$PWD" = / && test "$HOME" = /var/lib/hgl-lander &&
            test "$HGL_AI_SEAT" = controller && test -z "${GH_CONFIG_DIR-}${HTTPS_PROXY-}${HGL_AI_CONFIG-}${SSL_CERT_FILE-}" &&
            printf "%s\n" "$@"' capture"#;
        let script = script.replace(
            "/usr/local/bin/hgl-ai --config",
            &format!("{probe} --config"),
        );
        let run = |args: &[&str]| {
            Command::new("/bin/sh")
                .args(["-c", &script, "helper"])
                .args(args)
                .env("GH_CONFIG_DIR", "caller")
                .env("HTTPS_PROXY", "caller")
                .env("HGL_AI_CONFIG", "caller")
                .env("SSL_CERT_FILE", "caller")
                .output()
                .unwrap()
        };
        let out = run(&["hgl-ai", "7", HEAD, MAIN]);
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8(out.stdout)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            [
                "--config",
                "/etc/hgl-ai/landing.toml",
                "gh",
                "approve-and-merge",
                "hgl-ai",
                "7",
                HEAD,
                MAIN
            ]
        );
        for args in [
            vec!["other", "7", HEAD, MAIN],
            vec!["hgl-ai", "--config", HEAD, MAIN],
            vec!["hgl-ai", "7", HEAD, "HEAD"],
            vec!["hgl-ai", "7", HEAD, MAIN, "--config"],
        ] {
            let out = run(&args);
            assert_eq!(out.status.code(), Some(2));
            assert!(out.stdout.is_empty() && out.stderr.is_empty());
        }
    }
}
