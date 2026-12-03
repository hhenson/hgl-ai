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
    /// The credential file can be opened by this context. Said of a file, whatever it holds.
    pub credential_readable: bool,
    /// What it holds is a token the install would accept (its mode and its form).
    pub token_valid: bool,
    pub fetch_ok: bool,
    pub port_ok: bool,
    /// The forge's address answers at all (any HTTP status, no credential): reachability,
    /// apart from whether this context can authenticate.
    pub route_ok: bool,
}

/// The probe's output for this process's own context.
pub async fn run(sys: &dyn System, f: &ForgeInstall, http: &dyn Http) -> String {
    let file = f.credential.as_ref().map(|c| sys.env().expand(&c.file));
    // Reachability first, with no token: a context that can reach a private forge but cannot
    // authenticate is not a context with no route.
    let route = http
        .send(Req::anonymous(format!(
            "{}/api/v1/version",
            f.url.trim_end_matches('/')
        )))
        .await
        .is_ok();
    let credential = file.as_deref().is_some_and(|p| sys.can_read(p));
    let token = file.as_deref().and_then(|p| read_token(sys, p).ok());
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
        "credential {}\ntoken {}\nfetch {}\nport {}\nroute {}\n",
        word(credential, "readable", "unreadable"),
        word(token.is_some(), "ok", "invalid"),
        word(fetch, "ok", "FAIL"),
        word(port, "ok", "FAIL"),
        word(route, "ok", "FAIL"),
    )
}

/// Read a probe's output back. Anything else is not an outcome.
pub fn parse(stdout: &str) -> Option<Outcome> {
    let mut credential = None;
    let mut token = None;
    let mut fetch = None;
    let mut port = None;
    let mut route = None;
    for l in stdout.lines() {
        match l.trim() {
            "credential readable" => credential = Some(true),
            "credential unreadable" => credential = Some(false),
            "token ok" => token = Some(true),
            "token invalid" => token = Some(false),
            "fetch ok" => fetch = Some(true),
            "fetch FAIL" => fetch = Some(false),
            "port ok" => port = Some(true),
            "port FAIL" => port = Some(false),
            "route ok" => route = Some(true),
            "route FAIL" => route = Some(false),
            _ => {}
        }
    }
    Some(Outcome {
        credential_readable: credential?,
        token_valid: token?,
        fetch_ok: fetch?,
        port_ok: port?,
        route_ok: route?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_probes_lines_read_back_and_nothing_else_does() {
        let o =
            parse("credential readable\ntoken invalid\nfetch ok\nport FAIL\nroute ok\n").unwrap();
        assert_eq!(
            o,
            Outcome {
                credential_readable: true,
                token_valid: false,
                fetch_ok: true,
                port_ok: false,
                route_ok: true
            }
        );
        assert!(parse("credential readable\nfetch ok\nport ok\n").is_none());
        assert!(parse("credential readable\ntoken ok\nfetch ok\nport ok\n").is_none());
        assert!(parse("credential readable\ntoken ok\nfetch ok\n").is_none());
        assert!(parse("").is_none());
        assert!(parse("sudo: a password is required\n").is_none());
    }
}
