use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

use hgl_ai_config::{Resolved, model_args};
use hgl_ai_proto::{Runtime, Seat, utc_now_stamp};
use serde_json::Value;
use tokio::sync::watch;
use tokio::time::Instant;

use super::{Screen, policy::Proposal};
use hgl_ai_bridge::adapter::Parser;
use hgl_ai_bridge::proc::{self, CmdSpec, Limits, Stop};
use hgl_ai_seats::usage::RefusedTurn;

impl Screen<'_> {
    pub(super) async fn ask(
        &self,
        seq: u64,
        prompt: &str,
        within: Duration,
    ) -> Option<(String, Option<Proposal>)> {
        let screen = self.bridge.config().screen.as_ref()?;
        let path = self.bridge.config().data_dir().ok()?.join("screen");
        std::fs::create_dir_all(&path).ok()?;
        let deadline = Instant::now() + within;
        let mut last = None;
        for binding in &screen.bindings {
            let model = self.bridge.config().resolve(binding).ok()?;
            // Codex's public CLI does not enforce an empty tool list. Skip that binding
            // until the runtime can enforce the screen's no-tools contract.
            if model.runtime != Runtime::Claude {
                continue;
            }
            let bin = self.bridge.options().bins.get(&model.runtime)?;
            let time_left = deadline.saturating_duration_since(Instant::now());
            if time_left.is_zero() {
                break;
            }
            let mut events = Events::default();
            let mut parser = Parser::new(model.runtime);
            let (_stop, stopped) = watch::channel(Stop::None);
            let marker = self.bridge.next_turn_id(&Seat::screen());
            let limits = Limits {
                mem_bytes: self
                    .bridge
                    .config()
                    .limits
                    .memcap_gb
                    .saturating_mul(1 << 30),
                cpus: self.bridge.config().limits.turn_cpus,
                deadline: deadline.min(Instant::now() + Duration::from_secs(60)),
                max_line: 64 * 1024,
                kill_grace: self.bridge.options().kill_grace,
                method: self.bridge.options().cap_method,
            };
            let launch = hgl_ai_seats::seatbelt::LaunchOptions::new(
                self.bridge.options().require_seatbelt,
                bin,
                self.bridge.options().config_path.as_deref(),
            );
            #[cfg(test)]
            let launch = launch.with_test_profile(
                self.bridge.options().scripted_cli_root.as_deref(),
                crate::tests::scripted_seat,
            );
            let sandbox = match hgl_ai_seats::seatbelt::seat(
                self.bridge.config(),
                &launch,
                model.runtime,
                &path,
                &[],
                true,
                None,
            ) {
                Ok(sandbox) => sandbox,
                Err(e) => {
                    tracing::warn!("Seatbelt seat: {e}");
                    return None;
                }
            };
            let spec = command(bin, &model, prompt, &path, &marker, sandbox.as_ref());
            let outcome = proc::run_agent(
                model.runtime,
                proc::Auth::Native(&self.bridge.options().usage_sources.credentials.screen()),
                &spec,
                &proc::Masker::default(),
                proc::AgentLaunch::Screen(sandbox.as_ref()),
                limits,
                stopped,
                None,
                &marker,
                None,
                |line| {
                    parser.line(line);
                    events.line(line);
                },
                None,
                None,
            )
            .await;
            let parsed = parser.finish(outcome.ended.success(), &outcome.stderr_tail);
            if let Some(usage) = self.usage.get(&model.runtime) {
                usage.after_turn(
                    model.runtime,
                    parsed.quota.then(|| RefusedTurn {
                        profile: None,
                        seat: Seat::screen(),
                        family: model.family,
                        model: model.model.clone(),
                        at: utc_now_stamp(),
                        id: format!("{marker}-{seq}"),
                    }),
                );
            }
            if parsed.quota {
                last = Some((model.model, None));
                continue;
            }
            let proposal = (parsed.success(outcome.ended.success()) && outcome.long_lines == 0)
                .then(|| events.proposal())
                .flatten();
            return Some((model.model, proposal));
        }
        last
    }
}

fn command(
    bin: &Path,
    model: &Resolved,
    prompt: &str,
    cwd: &Path,
    marker: &str,
    sandbox: Option<&hgl_ai_seatbelt::Launch>,
) -> CmdSpec {
    // Launch with the runtime's login environment and none of the bridge's credentials.
    let mut args = vec![OsString::from("-i")];
    for key in [
        "PATH",
        "HOME",
        "USER",
        "LOGNAME",
        "LANG",
        "TMPDIR",
        "CLAUDE_CONFIG_DIR",
    ] {
        if let Some(value) = sandbox
            .and_then(|s| s.env.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone()))
            .or_else(|| std::env::var_os(key))
        {
            let mut pair = OsString::from(format!("{key}="));
            pair.push(value);
            args.push(pair);
        }
    }
    if let Some(run) = sandbox {
        for (key, val) in &run.env {
            if key == "CLAUDE_CODE_TMPDIR" {
                let mut pair = key.clone();
                pair.push("=");
                pair.push(val);
                args.push(pair);
            }
        }
    }
    args.extend(
        hgl_ai_usage::unattended::ENV
            .iter()
            .map(|(key, value)| OsString::from(format!("{key}={value}"))),
    );
    args.push(format!("{}={marker}", proc::MARKER).into());
    args.push(bin.as_os_str().to_owned());
    args.extend(
        [
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--safe-mode",
            "--tools",
            "",
            "--strict-mcp-config",
            "--setting-sources",
            "",
            "--disable-slash-commands",
            "--no-chrome",
            "--no-session-persistence",
        ]
        .map(OsString::from),
    );
    if cfg!(target_os = "macos") {
        args.extend(["--settings", r#"{"sandbox":{"enabled":false}}"#].map(OsString::from));
    }
    args.extend(model_args(model).into_iter().map(OsString::from));
    CmdSpec {
        isolated: false,
        program: PathBuf::from("env"),
        args,
        env: Vec::new(),
        cwd: cwd.to_owned(),
        input: prompt.as_bytes().to_vec(),
    }
}

#[derive(Default)]
struct Events {
    init_seen: bool,
    invalid: bool,
    result: Option<Proposal>,
}

impl Events {
    fn line(&mut self, line: &str) {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            self.invalid = true;
            return;
        };
        match (event["type"].as_str(), event["subtype"].as_str()) {
            (Some("system"), Some("init")) => {
                self.invalid |= self.init_seen
                    || !["tools", "mcp_servers"]
                        .iter()
                        .all(|key| event[key].as_array().is_some_and(Vec::is_empty));
                self.init_seen = true;
            }
            (Some("assistant"), _) => {
                self.invalid |= event
                    .pointer("/message/content")
                    .and_then(Value::as_array)
                    .is_some_and(|parts| parts.iter().any(|p| p["type"] == "tool_use"));
            }
            (Some("result"), Some("success")) => {
                self.result = event["result"].as_str().and_then(parse_proposal);
            }
            _ => {}
        }
    }

    fn proposal(self) -> Option<Proposal> {
        if self.init_seen && !self.invalid {
            self.result
        } else {
            None
        }
    }
}

fn parse_proposal(text: &str) -> Option<Proposal> {
    let text = text.trim();
    let json = if text.starts_with("```") {
        let (open, rest) = text.split_once('\n')?;
        let language = open.trim().strip_prefix("```")?.trim();
        let (body, close) = rest.rsplit_once('\n')?;
        if !(language.is_empty() || language.eq_ignore_ascii_case("json")) || close.trim() != "```"
        {
            return None;
        }
        body
    } else {
        text
    };
    serde_json::from_str(json).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_restores_unattended_settings_before_starting_the_model() {
        let model = Resolved {
            runtime: Runtime::Claude,
            family: hgl_ai_proto::Family::Claude,
            model: "test".into(),
            profile: None,
            effort: None,
        };
        let bin = Path::new("scripted-claude");
        let spec = command(bin, &model, "", Path::new("."), "marker", None);
        assert_eq!(spec.program, Path::new("env"));
        assert_eq!(spec.args[0], "-i");
        let end = spec.args.iter().position(|arg| arg == bin).unwrap();
        for (key, value) in hgl_ai_usage::unattended::ENV {
            let assignment = OsString::from(format!("{key}={value}"));
            assert!(spec.args[1..end].contains(&assignment), "{key}");
        }
    }

    #[test]
    fn accepts_only_a_single_json_proposal_with_an_optional_fence() {
        let valid = r#"{"rule":"ack","action":"close","reply":""}"#;
        for text in [
            valid.to_owned(),
            format!("  ```json\n{valid}\n``` \n"),
            format!("``` JSON \r\n{valid}\r\n```"),
            format!("```\n{valid}\n```"),
        ] {
            assert!(parse_proposal(&text).is_some(), "{text:?}");
        }
        for text in [
            format!("Reply:\n```json\n{valid}\n```"),
            format!("```json\n{valid}\n```\nExtra"),
            format!("```json\n{valid}\n```\n```json\n{valid}\n```"),
            format!("```js\n{valid}\n```"),
        ] {
            assert!(parse_proposal(&text).is_none(), "{text:?}");
        }
    }

    #[test]
    fn a_second_init_cannot_clear_a_tool_manifest() {
        let mut events = Events::default();
        events.line(r#"{"type":"system","subtype":"init","tools":["Read"],"mcp_servers":[]}"#);
        events.line(r#"{"type":"system","subtype":"init","tools":[],"mcp_servers":[]}"#);
        events.line(r#"{"type":"result","subtype":"success","result":"{\"rule\":\"ack\",\"action\":\"close\",\"reply\":\"\"}"}"#);
        assert!(events.proposal().is_none());
    }
}
