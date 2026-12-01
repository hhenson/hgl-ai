use std::path::Path;
use std::time::Duration;

use hgl_ai_bridge::proc::{self, CmdSpec, Ended, Limits, Stop};
use hgl_ai_bus::Bus;
use hgl_ai_config::{Resolved, model_args};
use hgl_ai_gh::exec::GhLaunch;
use hgl_ai_gh::{Settings, exec::ReadOnly};
use hgl_ai_proto::Runtime;
use serde_json::{Value, json};

use crate::cmd::{Ctx, EXIT_OK, gh};

mod evaluate;
use evaluate::{Model, Reply, Request, RunStatus, Runner, Tokens};

#[derive(clap::Args)]
pub(super) struct Args {
    repo: String,
    pr: u64,
    head: String,
    /// Read the PR and rules without calling models or recording results.
    #[arg(long)]
    dry_run: bool,
}

pub(super) async fn run(ctx: &Ctx, args: Args) -> anyhow::Result<i32> {
    let cfg = ctx.load_config()?;
    let models = resolve_models(&cfg)?;
    let report = if models.is_empty() {
        evaluate::Report {
            dry_run: args.dry_run,
            ..Default::default()
        }
    } else {
        let bus = Bus::connect(&cfg).await?;
        let settings = Settings::from_config(&cfg).map_err(gh::lift)?;
        let client = ReadOnly(gh::configured_gh(&cfg, GhLaunch::Operator)?);
        let runner = LocalRunner {
            mem_bytes: cfg.limits.memcap_gb.saturating_mul(1 << 30),
        };
        evaluate::evaluate(
            &client,
            &bus,
            &settings,
            &Request {
                repo: &args.repo,
                pr: args.pr,
                head: &args.head,
                dry_run: args.dry_run,
            },
            &models,
            &runner,
        )
        .await?
    };
    if ctx.json {
        println!("{}", serde_json::to_string(&report)?);
    } else {
        println!("{}", serde_json::to_string_pretty(&report)?);
    }
    Ok(EXIT_OK)
}

fn resolve_models(cfg: &hgl_ai_config::Config) -> anyhow::Result<Vec<Model>> {
    cfg.precheck
        .models
        .iter()
        .map(|seat| {
            let configured = cfg.seat(seat.as_str()).expect("validated config");
            let binding = cfg
                .resolve(&configured.binding)
                .map_err(anyhow::Error::msg)?;
            anyhow::ensure!(
                binding.runtime != Runtime::Kimi,
                "precheck.models: {seat} uses Kimi, whose print mode enables tools"
            );
            Ok(Model {
                seat: seat.clone(),
                binding,
            })
        })
        .collect()
}

mod coordinator;
pub(crate) use coordinator::Coordinator;

const TIMEOUT: Duration = Duration::from_secs(120);
const MAX_EVENT: usize = 128 * 1024;
const MAX_ANSWER: usize = 64 * 1024;

pub(crate) struct LocalRunner {
    mem_bytes: u64,
}

impl Runner for LocalRunner {
    async fn run(&self, model: &Model, prompt: &str) -> Reply {
        let mut reply = Reply {
            status: RunStatus::Failed,
            text: String::new(),
            tokens: None,
        };
        let Ok(dir) = tempfile::Builder::new().prefix("precheck-").tempdir() else {
            return reply;
        };
        let spec = command(&model.binding, dir.path(), prompt);
        let marker = dir
            .path()
            .file_name()
            .expect("temporary name")
            .to_string_lossy();
        let (_stop, rx) = tokio::sync::watch::channel(Stop::None);
        let mut events = Events::default();
        let result = proc::run_agent(
            model.binding.runtime,
            &hgl_ai_usage::auth::ProbeCredentials::from_env(),
            &spec,
            proc::AgentLaunch::Host,
            Limits {
                mem_bytes: self.mem_bytes,
                timeout: TIMEOUT,
                kill_grace: Duration::from_secs(2),
                max_line: MAX_EVENT,
                method: None,
            },
            rx,
            None,
            &marker,
            None,
            |line| events.line(model.binding.runtime, line),
            None,
            None,
        )
        .await;
        reply.tokens = events.tokens;
        reply.status = match result.ended {
            Ended::TimedOut => RunStatus::TimedOut,
            Ended::Exited(0) if result.reaped && events.succeeded => RunStatus::Complete,
            _ => RunStatus::Failed,
        };
        if reply.status == RunStatus::Complete {
            reply.text = events.answer.unwrap_or_default();
        }
        reply
    }
}

// Use the configured logins in a fresh directory with no checkout, without the
// bridge's agent permissions. The PR content stays on stdin.
fn command(binding: &Resolved, cwd: &Path, prompt: &str) -> CmdSpec {
    let (mut args, input) = match binding.runtime {
        Runtime::Codex => (
            vec![
                "exec",
                "--json",
                "--strict-config",
                "--ephemeral",
                "--ignore-user-config",
                "--ignore-rules",
                "--skip-git-repo-check",
                "--sandbox",
                "read-only",
                "-c",
                "approval_policy=\"never\"",
                "-c",
                "web_search=\"disabled\"",
                "--disable",
                "shell_tool",
                "--disable",
                "apps",
                "--disable",
                "plugins",
                "--disable",
                "hooks",
                "--disable",
                "multi_agent",
                "--disable",
                "multi_agent_v2",
                "--disable",
                "view_image",
                "--disable",
                "image_generation",
            ]
            .into_iter()
            .map(String::from)
            .collect::<Vec<_>>(),
            prompt.as_bytes().to_vec(),
        ),
        Runtime::Agy => {
            let settings = json!({
                "toolPermission": "strict",
                "agentMode": "",
                "allowNonWorkspaceAccess": false,
                "useG1Credits": false,
                "permissions": {"deny": [
                    "read_file(*)", "write_file(*)", "command(*)", "unsandboxed(*)",
                    "read_url(*)", "execute_url(*)", "mcp(*)"
                ]},
            });
            let args = vec![
                "--input-format".into(),
                "stream-json".into(),
                "--output-format".into(),
                "stream-json".into(),
                "--disable-slash-commands".into(),
                "--sandbox".into(),
                "--settings".into(),
                settings.to_string(),
                "--log-file".into(),
                cwd.join("runtime.log").to_string_lossy().into_owned(),
            ];
            let input = json!({"event":"user", "message":{"role":"user", "content":prompt}});
            (args, format!("{input}\n").into_bytes())
        }
        Runtime::Claude => (
            vec![
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--restricted",
                "--tools",
                "",
                "--strict-mcp-config",
                "--disable-slash-commands",
                "--no-session-persistence",
                "--permission-mode",
                "dontAsk",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            prompt.as_bytes().to_vec(),
        ),
        Runtime::Kimi => unreachable!("precheck cannot use Kimi print mode"),
    };
    args.extend(model_args(binding));
    if binding.runtime == Runtime::Codex {
        args.push("-".into());
    }
    CmdSpec {
        program: binding.runtime.to_string().into(),
        args: args.into_iter().map(Into::into).collect(),
        env: Vec::new(),
        cwd: cwd.to_path_buf(),
        input,
    }
}

#[derive(Default)]
struct Events {
    answer: Option<String>,
    tokens: Option<Tokens>,
    succeeded: bool,
}

impl Events {
    fn line(&mut self, runtime: Runtime, line: &str) {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return;
        };
        let kind = v["type"].as_str().or_else(|| v["event"].as_str());
        match (runtime, kind) {
            (Runtime::Codex, Some("item.completed")) if v["item"]["type"] == "agent_message" => {
                self.answer(&v["item"]["text"]);
            }
            (Runtime::Codex, Some("turn.completed" | "turn.failed")) => {
                self.succeeded = kind == Some("turn.completed");
                self.tokens = usage(runtime, &v["usage"]);
            }
            (Runtime::Agy, Some("step_update")) => {
                let step = &v["step_update"];
                if let Some(tokens) = usage(runtime, &step["usage"]) {
                    self.tokens = Some(tokens);
                }
            }
            (Runtime::Agy, Some("result")) => {
                let result = &v["result"];
                self.succeeded = result["status"] == "SUCCESS";
                self.answer(&result["response"]);
                self.tokens = usage(runtime, &result["usage"]).or(self.tokens);
            }
            (Runtime::Claude, Some("assistant")) => {
                let message = &v["message"];
                if let Some(tokens) = usage(runtime, &message["usage"]) {
                    self.tokens = Some(tokens);
                }
            }
            (Runtime::Claude, Some("result")) => {
                self.succeeded = v["subtype"] == "success" && v["is_error"] == false;
                self.answer(&v["result"]);
                self.tokens = usage(runtime, &v["usage"]).or(self.tokens);
            }
            _ => {}
        }
    }

    fn answer(&mut self, text: &Value) {
        self.answer = text
            .as_str()
            .filter(|s| s.len() <= MAX_ANSWER)
            .map(String::from);
    }
}

fn usage(runtime: Runtime, v: &Value) -> Option<Tokens> {
    let (cached, reasoning, cache_write) = match runtime {
        Runtime::Codex => (
            "cached_input_tokens",
            "reasoning_output_tokens",
            "cache_write_input_tokens",
        ),
        Runtime::Agy => (
            "cache_read_tokens",
            "thinking_tokens",
            "cache_creation_input_tokens",
        ),
        Runtime::Claude => (
            "cache_read_input_tokens",
            "thinking_tokens",
            "cache_creation_input_tokens",
        ),
        Runtime::Kimi => return None,
    };
    let n = |key: &str| v[key].as_u64().unwrap_or_default();
    Some(Tokens {
        input: v["input_tokens"].as_u64()?,
        output: v["output_tokens"].as_u64()?,
        cached_input: n(cached),
        reasoning: n(reasoning),
        cache_write: n(cache_write),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_final_answers_and_usage_from_one_turn() {
        let streams = [
            (
                Runtime::Codex,
                include_str!("../../../../bridge/fixtures/codex-ok.jsonl"),
                15954,
            ),
            (
                Runtime::Agy,
                include_str!("../../../../bridge/fixtures/agy-ok.jsonl"),
                9568,
            ),
            (
                Runtime::Claude,
                include_str!("../../../../bridge/fixtures/claude-ok.jsonl"),
                2,
            ),
        ];
        for (runtime, stream, input) in streams {
            let mut events = Events::default();
            for line in stream.lines() {
                events.line(runtime, line);
            }
            assert!(events.succeeded);
            assert_eq!(events.answer.as_deref().unwrap().trim(), "OK");
            assert_eq!(events.tokens.unwrap().input, input);
        }
    }

    #[test]
    fn records_codex_cache_write_tokens() {
        let mut events = Events::default();
        events.line(Runtime::Codex, r#"{"type":"turn.completed","usage":{"input_tokens":41,"cached_input_tokens":5,"cache_write_input_tokens":8,"output_tokens":9,"reasoning_output_tokens":3}}"#);
        assert_eq!(
            events.tokens,
            Some(Tokens {
                input: 41,
                output: 9,
                cached_input: 5,
                reasoning: 3,
                cache_write: 8,
            })
        );
    }
}
