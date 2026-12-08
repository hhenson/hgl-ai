//! Kimi Code CLI print mode (2.8.1).

use serde_json::Value;

use super::{Parsed, str_at};

// Print mode requires an argument. Keep it out of the cap's command line and
// append it only at launch. The sentinel preserves trailing newlines. The shell
// waits with the turn lock open even if Kimi closes extra descriptors.
pub(crate) const PROMPT_ARG: &str = r#"prompt=$(/bin/cat && printf .) || exit 1; "$@" "--prompt=${prompt%.}" </dev/null; exit "$?""#;

pub(crate) fn check_prompt(bytes: &[u8]) -> Result<(), &'static str> {
    // Headroom under Linux's 128 KiB per-argument limit and macOS's total limit.
    if bytes.len() > 100 * 1024 {
        return Err("Kimi print mode accepts prompts up to 100 KiB");
    }
    if bytes.contains(&0) {
        return Err("Kimi print mode cannot accept NUL in a prompt");
    }
    Ok(())
}

pub(super) fn event(v: &Value, p: &mut Parsed, quota_retry: &mut bool) {
    match (str_at(v, "role"), str_at(v, "type")) {
        (Some("meta"), Some("system.version")) => {}
        (Some("meta"), Some("turn.step.retrying")) => {
            *quota_retry = v["status_code"].as_u64() == Some(429);
        }
        (Some("meta"), Some("session.resume_hint")) => {
            if let Some(id) = str_at(v, "session_id").filter(|id| {
                !id.is_empty()
                    && id.len() <= 128
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || b"_-".contains(&c))
            }) {
                p.session_id = Some(id.to_owned());
                if p.result_ok.is_none() {
                    p.result_ok = Some(true);
                }
            } else {
                p.activity = true;
            }
        }
        (None | Some("meta"), Some("error")) => {
            p.result_ok = Some(false);
            p.quota = str_at(v, "code") == Some("provider.rate_limit")
                || v["status_code"].as_u64() == Some(429);
            p.rate_limit = p.quota;
            // The CLI's error payloads can echo provider credentials or tool output.
            p.error = Some(
                if p.quota {
                    "Kimi quota refusal"
                } else {
                    "Kimi turn failed"
                }
                .into(),
            );
        }
        _ => {
            p.activity = true;
            *quota_retry = false;
        }
    }
}

pub(super) fn finish(p: &mut Parsed, exited_ok: bool, stderr: &str, quota_retry: bool) {
    if p.success(exited_ok) {
        p.quota = false;
        return;
    }
    // Kimi prints terminal provider errors on stderr. Match the CLI's diagnostic
    // and its log trailer, never text from a retry, tool, or ordinary log line.
    let mut tail = stderr.lines().rev().filter(|line| !line.is_empty());
    if tail.next().is_some_and(|l| l.starts_with("See log: "))
        && tail
            .next()
            .is_some_and(|l| l.starts_with("error: failed to run prompt: provider.rate_limit:"))
        && p.result_ok.is_none()
        && (!p.activity || quota_retry)
        && !exited_ok
    {
        p.quota = true;
        p.rate_limit = true;
        p.error = Some("Kimi quota refusal".into());
    }
}

#[cfg(test)]
mod tests {
    use super::super::Parser;
    use hgl_ai_proto::Runtime;

    const OK: &str = include_str!("../../../fixtures/kimi-ok.jsonl");
    const QUOTA: &str = include_str!("../../../fixtures/kimi-quota.synthetic.jsonl");
    const TERMINAL: &str =
        "error: failed to run prompt: provider.rate_limit: fixture secret\nSee log: hidden\n";

    fn parse(events: &str, exited_ok: bool, stderr: &str) -> super::Parsed {
        let mut parser = Parser::new(Runtime::Kimi);
        events.lines().for_each(|line| parser.line(line));
        parser.finish(exited_ok, stderr)
    }

    #[test]
    fn kimi_print_requires_a_valid_terminal_session_hint_and_zero_exit() {
        let p = parse(OK, true, "");
        assert!(p.success(true));
        assert!(p.activity);
        assert_eq!(p.session_id.as_deref(), Some("session_fixture"));
        assert!(!parse(OK, false, "").success(false));
        assert!(!parse(QUOTA, true, "").success(true));
        for event in [
            r#"{"role":"meta","type":"session.resume_hint","session_id":"bad\nvalue"}"#,
            r#"{"role":"assistant","type":"session.resume_hint","session_id":"wrong_role"}"#,
        ] {
            assert!(!parse(event, true, "").success(true));
        }
    }

    #[test]
    fn kimi_quota_requires_a_terminal_error_and_discards_diagnostics() {
        let p = parse(QUOTA, false, TERMINAL);
        assert!(p.quota);
        assert!(!p.activity);
        assert_eq!(p.error.as_deref(), Some("Kimi quota refusal"));
        assert!(!parse(QUOTA, false, "panic at main.rs:429").quota);
        assert!(!parse(QUOTA, false, "tool says rate limit").quota);
        assert!(parse(&format!("{QUOTA}{OK}"), true, "").success(true));
        assert!(!parse(r#"{"role":"tool","content":"429"}"#, false, TERMINAL).quota);
        assert!(!parse(OK, true, TERMINAL).quota);
        let failed = parse(
            r#"{"type":"error","code":"session.occupied","message":"rate limit secret"}"#,
            false,
            "",
        );
        assert!(!failed.quota);
        assert_eq!(failed.error.as_deref(), Some("Kimi turn failed"));
    }

    #[test]
    fn kimi_bounds_prompt_before_launch() {
        assert!(super::check_prompt(&vec![b'x'; 100 * 1024]).is_ok());
        assert!(super::check_prompt(&vec![b'x'; 100 * 1024 + 1]).is_err());
        assert!(super::check_prompt(b"a\0b").is_err());
    }
}
