//! The provider's probe (FORGE-19): in one context, can the credential be read, can a fleet
//! repository be fetched, and can the forge's port be read. `hgl-ai forge probe` runs it and
//! prints three words per line; `doctor` runs that command in each context that consumes the
//! forge on the host (the bridge's own, and a turn's through `[forge_install] seat_launcher`)
//! and reads the lines back. Nothing the forge or Git said is repeated.

use std::time::Duration;

use hgl_ai_config::ForgeInstall;

use super::api::{Http, Req};
use super::read_token;
use crate::sys::{Cmd, System};

/// What one context can do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Outcome {
    pub credential_readable: bool,
    pub fetch_ok: bool,
    pub port_ok: bool,
}

/// The probe's output for this process's own context.
pub async fn run(sys: &dyn System, f: &ForgeInstall, http: &dyn Http) -> String {
    let token = f
        .credential
        .as_ref()
        .and_then(|c| read_token(sys, &sys.env().expand(&c.file)).ok());
    let credential = token.is_some();
    let repo = f.repos.first().map(String::as_str).unwrap_or_default();
    // One fetch: the repository's head by Git, with the host's own configuration.
    let fetch = sys
        .query(
            &Cmd::new("git")
                .args(["ls-remote", "--exit-code"])
                .arg(format!(
                    "{}/{}/{repo}.git",
                    f.url.trim_end_matches('/'),
                    f.owner()
                ))
                .arg("HEAD")
                .env("GIT_TERMINAL_PROMPT", "0")
                .timeout(Duration::from_secs(30)),
        )
        .is_ok_and(|o| o.ok());
    // One port read: the repository, by API, with the token this context can read.
    let port = match &token {
        Some(t) => http
            .send(Req::get(format!("/repos/{}/{repo}", f.owner()), t))
            .await
            .is_ok_and(|r| r.status == 200),
        None => false,
    };
    fn word(ok: bool, yes: &'static str, no: &'static str) -> &'static str {
        if ok { yes } else { no }
    }
    format!(
        "credential {}\nfetch {}\nport {}\n",
        word(credential, "readable", "unreadable"),
        word(fetch, "ok", "FAIL"),
        word(port, "ok", "FAIL"),
    )
}

/// Read a probe's output back. Anything else is not an outcome.
pub fn parse(stdout: &str) -> Option<Outcome> {
    let mut credential = None;
    let mut fetch = None;
    let mut port = None;
    for l in stdout.lines() {
        match l.trim() {
            "credential readable" => credential = Some(true),
            "credential unreadable" => credential = Some(false),
            "fetch ok" => fetch = Some(true),
            "fetch FAIL" => fetch = Some(false),
            "port ok" => port = Some(true),
            "port FAIL" => port = Some(false),
            _ => {}
        }
    }
    Some(Outcome {
        credential_readable: credential?,
        fetch_ok: fetch?,
        port_ok: port?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_probes_lines_read_back_and_nothing_else_does() {
        let o = parse("credential readable\nfetch ok\nport FAIL\n").unwrap();
        assert_eq!(
            o,
            Outcome {
                credential_readable: true,
                fetch_ok: true,
                port_ok: false
            }
        );
        assert!(parse("credential readable\nfetch ok\n").is_none());
        assert!(parse("").is_none());
        assert!(parse("sudo: a password is required\n").is_none());
    }
}
