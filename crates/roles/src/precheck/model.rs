//! A pre-check model invocation in a fresh directory with a restricted login environment.

use std::ffi::OsString;
use std::path::Path;

use hgl_ai_config::{Resolved, model_args};
use hgl_ai_proto::{
    Runtime,
    precheck::{MAX_REPLY_BYTES, MODEL_TIMEOUT, ModelStatus, RunReply, Tokens},
};
use hgl_ai_usage::auth::ProbeCredentials;
use serde_json::{Value, json};
use tokio::sync::watch;

use hgl_ai_bridge::{
    adapter::Parser,
    down,
    proc::{self, CmdSpec, Ended, Limits, Stop},
};

const MAX_EVENT: usize = 128 * 1024;

pub enum Login {
    Saved,
    Inherited,
}

pub struct ModelRun {
    pub reply: RunReply,
    pub started: bool,
    pub quota: bool,
}

/// Run one capped model turn. Only structured answer text and token counts leave this function.
pub async fn run(
    bin: &Path,
    model: &Resolved,
    prompt: &str,
    mut limits: Limits,
    mut shutdown: watch::Receiver<bool>,
    marker: &str,
    login: Login,
) -> ModelRun {
    let unavailable = || ModelRun {
        reply: RunReply::unavailable(ModelStatus::Failed),
        started: false,
        quota: false,
    };
    let Ok(dir) = tempfile::Builder::new().prefix("precheck-").tempdir() else {
        return unavailable();
    };
    let Some(mut spec) = command(bin, model, dir.path(), prompt) else {
        return unavailable();
    };
    let mut reply = RunReply::unavailable(ModelStatus::Failed);
    let credentials = match login {
        Login::Saved => {
            spec.isolated = true;
            spec.env = login_env();
            ProbeCredentials::from_env().saved_agent()
        }
        Login::Inherited => ProbeCredentials::from_env(),
    };
    let marker = if marker.is_empty() {
        dir.path()
            .file_name()
            .expect("temporary name")
            .to_str()
            .expect("ASCII name")
    } else {
        marker
    };
    limits.max_line = MAX_EVENT;
    limits.deadline = limits
        .deadline
        .min(tokio::time::Instant::now() + MODEL_TIMEOUT);
    let (stop, stopped) = watch::channel(Stop::None);
    let mut events = Events::default();
    let mut parser = Parser::new(model.runtime);
    let result = {
        let masker = proc::Masker::default();
        let process = proc::run_agent(
            model.runtime,
            proc::Auth::Native(&credentials),
            &spec,
            &masker,
            proc::AgentLaunch::Host,
            limits,
            stopped,
            None,
            marker,
            None,
            |line| {
                events.line(model.runtime, line);
                parser.line(line);
            },
            None,
            None,
        );
        tokio::pin!(process);
        tokio::select! {
            biased;
            _ = down(&mut shutdown) => {
                stop.send_replace(Stop::Now);
                process.await
            }
            result = &mut process => result,
        }
    };
    let parsed = parser.finish(result.ended.success(), &result.stderr_tail);
    let started = !matches!(result.ended, Ended::CannotStart(_) | Ended::SpawnFailed(_));
    let quota = matches!(result.ended, Ended::Exited(_))
        && parsed.quota
        && !parsed.success(result.ended.success());
    reply.tokens = events.tokens;
    reply.status = match result.ended {
        Ended::TimedOut => ModelStatus::TimedOut,
        Ended::Exited(0)
            if result.reaped && events.succeeded && !quota && result.long_lines == 0 =>
        {
            ModelStatus::Complete
        }
        _ => ModelStatus::Failed,
    };
    if reply.status == ModelStatus::Complete {
        reply.text = events.answer.unwrap_or_default();
    }
    ModelRun {
        reply,
        started,
        quota,
    }
}

fn login_env() -> Vec<(OsString, OsString)> {
    [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "LANG",
        "TMPDIR",
        "CODEX_HOME",
        "CLAUDE_CONFIG_DIR",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
    ]
    .into_iter()
    .filter_map(|key| std::env::var_os(key).map(|value| (key.into(), value)))
    .collect()
}

// Use the configured logins in a fresh directory with no checkout, without the
// bridge's agent permissions. The PR content stays on stdin.
fn command(bin: &Path, binding: &Resolved, cwd: &Path, prompt: &str) -> Option<CmdSpec> {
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
                "--safe-mode",
                "--restricted",
                "--tools",
                "",
                "--strict-mcp-config",
                "--setting-sources",
                "",
                "--disable-slash-commands",
                "--no-chrome",
                "--no-session-persistence",
                "--permission-mode",
                "dontAsk",
            ]
            .into_iter()
            .map(String::from)
            .collect(),
            prompt.as_bytes().to_vec(),
        ),
        Runtime::Kimi => return None,
    };
    args.extend(model_args(binding));
    if binding.runtime == Runtime::Codex {
        args.push("-".into());
    }
    Some(CmdSpec {
        program: bin.to_owned(),
        isolated: false,
        args: args.into_iter().map(Into::into).collect(),
        env: Vec::new(),
        cwd: cwd.to_path_buf(),
        input,
    })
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
            .filter(|s| s.len() <= MAX_REPLY_BYTES)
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
                include_str!("../../../seats/fixtures/codex-ok.jsonl"),
                15954,
            ),
            (
                Runtime::Agy,
                include_str!("../../../seats/fixtures/agy-ok.jsonl"),
                9568,
            ),
            (
                Runtime::Claude,
                include_str!("../../../seats/fixtures/claude-ok.jsonl"),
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
