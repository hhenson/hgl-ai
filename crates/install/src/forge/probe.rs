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

/// The host and port of an `http(s)://host[:port]/...` address.
pub fn host_port(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split('/').next()?;
    let default = match scheme {
        "https" => 443,
        "http" => 80,
        _ => return None,
    };
    if let Some(inner) = authority.strip_prefix('[') {
        let (host, tail) = inner.split_once(']')?;
        let port = tail
            .strip_prefix(':')
            .map_or(Some(default), |p| p.parse().ok())?;
        return Some((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => Some((h.to_string(), p.parse().ok()?)),
        None => Some((authority.to_string(), default)),
    }
}

/// The probe's output for this process's own context.
pub async fn run(sys: &dyn System, f: &ForgeInstall, http: &dyn Http) -> String {
    let file = f.credential.as_ref().map(|c| sys.env().expand(&c.file));
    // Reachability first, with no token and below HTTP: can a connection be made to the forge's
    // address at all. A TLS or protocol failure after the connection is a different failure and
    // does not count as "no route"; a context that can connect but cannot log in is not a
    // context with no route.
    let repo = f.repos.first().map(String::as_str).unwrap_or_default();
    // The API and each repository's Git route are separate addresses; a connection to any one of
    // them is a route (a confined turn must have none).
    let route = std::iter::once(f.api_url())
        .chain(f.repos.iter().map(|r| f.clone_url(r)))
        .any(|u| host_port(&u).is_some_and(|(host, port)| sys.port_open(&host, port)));
    let credential = file.as_deref().is_some_and(|p| sys.can_read(p));
    let token = file.as_deref().and_then(|p| read_token(sys, p).ok());
    // One fetch: the repository's head by Git, with the host's own configuration.
    let fetch = sys
        .query(
            &Cmd::new("git")
                .args(["ls-remote", "--exit-code"])
                .arg(f.clone_url(repo))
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
    fn the_forges_host_and_port_come_from_its_address() {
        assert_eq!(
            host_port("https://f.example/forge"),
            Some(("f.example".into(), 443))
        );
        assert_eq!(
            host_port("http://10.0.0.1:3000"),
            Some(("10.0.0.1".into(), 3000))
        );
        assert_eq!(
            host_port("https://[::1]:8443/x"),
            Some(("::1".into(), 8443))
        );
        assert_eq!(host_port("ftp://x"), None);
        assert_eq!(host_port("nonsense"), None);
    }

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

    fn forge() -> ForgeInstall {
        toml::from_str(
            r#"
product = "forgejo"
lts_line = "15"
version = "15.0.12"
url = "https://forge.example/forge"
owner = "fleet"
repos = ["one"]
binary = "/usr/local/bin/forgejo"
"#,
        )
        .unwrap()
    }

    #[tokio::test]
    async fn the_route_is_a_connection_and_a_failure_above_it_does_not_unmake_it() {
        use crate::forge::api::fake::Scripted;
        let dir = tempfile::tempdir().unwrap();
        let sys = crate::sys::fake::Fake::new(dir.path(), crate::Os::Linux);
        // The address accepts a connection; TLS and the HTTP exchange then fail.
        let broken = Scripted::new(|_| Err("request failed".into()));
        sys.ports_open.set(true);
        let out = run(&sys, &forge(), &broken).await;
        assert!(out.contains("route ok"), "{out}");
        assert!(out.contains("port FAIL"), "{out}");
        // Nothing accepts a connection: no route.
        sys.ports_open.set(false);
        let out = run(&sys, &forge(), &broken).await;
        assert!(out.contains("route FAIL"), "{out}");
        // A profile keeps the API and the Git routes on different hosts: a connection to either
        // is a route, and neither is none.
        let mut f = forge();
        f.api_base = "https://api.example/v1".into();
        f.clone_urls = [(
            "one".to_string(),
            "https://git.example/fleet/one.git".to_string(),
        )]
        .into();
        sys.ports_open.set(true);
        for (open, want) in [
            (vec!["api.example"], "route ok"),
            (vec!["git.example"], "route ok"),
            (vec!["elsewhere.example"], "route FAIL"),
        ] {
            *sys.only_hosts.borrow_mut() = Some(open.iter().map(|h| h.to_string()).collect());
            let out = run(&sys, &f, &broken).await;
            assert!(out.contains(want), "{open:?}: {out}");
        }
        // The connection was made to the forge's own host and port, not to a proxy's.
        assert!(sys.queries().iter().all(|q| !q.contains("curl")));
    }
}
