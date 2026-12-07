//! The provider's probe (FORGE-19): in one context, can the credential be read, can a fleet
//! repository be fetched, and can the forge's port be read. `hgl-ai forge probe` runs it and
//! prints three words per line; `doctor` runs that command in each context that consumes the
//! forge on the host (the bridge's own, and a turn's through `[forge_install] seat_launcher`)
//! and reads the lines back. Nothing the forge or Git said is repeated.

use std::time::Duration;

use hgl_ai_config::ForgeInstall;

use super::api::{Client, Req};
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
    /// No endpoint connected, and at least one is of a kind this probe cannot test: whether
    /// this context has a route is not known. A confined host cannot pass on that.
    pub route_unknown: bool,
}

/// The host and port of an `http(s)://`, `ssh://` or `git://` address (user and port as given,
/// else the scheme's own), or of an scp-style `[user@]host:path` Git address (port 22). `None`
/// for anything else: the address is of a kind this probe cannot test.
pub fn host_port(url: &str) -> Option<(String, u16)> {
    let Some((scheme, rest)) = url.split_once("://") else {
        // `[user@]host:path`: no scheme, a host, a colon, a path; not a path or a drive, and not
        // a remote-helper address (`<transport>::<address>`), whose destination is the helper's.
        let (host, path) = url.split_once(':')?;
        let host = host.rsplit_once('@').map_or(host, |(_, h)| h);
        let plain = !host.is_empty()
            && !path.is_empty()
            && !path.starts_with(':')
            && host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
        return plain.then(|| (host.to_string(), 22));
    };
    let authority = rest.split('/').next()?;
    let authority = authority.rsplit_once('@').map_or(authority, |(_, a)| a);
    let default = match scheme {
        "https" => 443,
        "http" => 80,
        "ssh" => 22,
        "git" => 9418,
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

/// The user, host, explicit port and path of an SSH Git address (`ssh://` or scp-style). `None`
/// when Git would read it differently from this: Git percent-decodes an `ssh://` URL before it
/// splits it, so one with a `%` is not read here, and a `/~user` path is Git's to expand.
fn ssh_parts(url: &str) -> Option<(Option<&str>, String, Option<u16>, &str)> {
    // Git percent-decodes an `ssh://` URL and nothing else: the scp form is read as it stands.
    if url.starts_with("ssh://") && url.contains('%') {
        return None;
    }
    let (authority, scp, path) = match url.split_once("://") {
        Some(("ssh", rest)) => match rest.split_once('/') {
            Some((a, p)) => (a, false, &url[url.len() - p.len() - 1..]),
            None => (rest, false, ""),
        },
        Some(_) => return None,
        None => {
            let (a, p) = url.split_once(':')?;
            // `host:/~user/x` is `~user/x` to the remote shell.
            (
                a,
                true,
                p.strip_prefix('/')
                    .filter(|r| r.starts_with('~'))
                    .unwrap_or(p),
            )
        }
    };
    if path.is_empty() || path.starts_with("/~") {
        return None;
    }
    let (user, hostport) = match authority.rsplit_once('@') {
        Some((u, h)) => (Some(u), h),
        None => (None, authority),
    };
    let (host, port) = if scp {
        (hostport.to_string(), None)
    } else if let Some(inner) = hostport.strip_prefix('[') {
        let (h, tail) = inner.split_once(']')?;
        (
            h.to_string(),
            tail.strip_prefix(':')
                .map(|p| p.parse::<u16>())
                .transpose()
                .ok()?,
        )
    } else {
        match hostport.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), Some(p.parse().ok()?)),
            None => (hostport.to_string(), None),
        }
    };
    // A host that starts with a dash would be read by ssh as an option.
    (!host.is_empty() && !host.starts_with('-') && user.is_none_or(|u| !u.starts_with('-')))
        .then_some((user, host, port, path))
}

/// `s` as a shell word the way Git quotes the remote path it hands to the remote shell.
fn sq_quote(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        match c {
            '\'' => out.push_str("'\\''"),
            '!' => out.push_str("'\\!'"),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// Where SSH would connect for an SSH Git address in this context: its own configuration decides
/// the host and port (`HostName`, `Port`), read with `ssh -G` given what Git gives ssh: the port,
/// the target and the remote command (`git-upload-pack '<path>'`), so a `Match` on the command
/// reads as it will in the fetch. `None` when that cannot be established: an address Git would
/// read differently (see `ssh_parts`), the ssh program replaced (`GIT_SSH`, `GIT_SSH_COMMAND`,
/// `core.sshCommand`), a jump host or proxy command between, or `ssh -G` not answering.
fn ssh_destination(sys: &dyn System, url: &str) -> Option<(String, u16)> {
    let (user, host, port, path) = ssh_parts(url)?;
    if ["GIT_SSH", "GIT_SSH_COMMAND"]
        .iter()
        .any(|v| std::env::var_os(v).is_some_and(|x| !x.is_empty()))
    {
        return None;
    }
    let o = sys
        .query(&Cmd::new("git").args(["config", "--get", "core.sshCommand"]))
        .ok()?;
    let unset = (o.ok() || o.code == Some(1)) && o.stdout.trim().is_empty();
    if !unset {
        return None;
    }
    let mut cmd = Cmd::new("ssh").arg("-G");
    if let Some(p) = port {
        cmd = cmd.args(["-p".to_string(), p.to_string()]);
    }
    let target = user.map_or(host.clone(), |u| format!("{u}@{host}"));
    let remote = format!("git-upload-pack {}", sq_quote(path));
    let o = sys.query(&cmd.arg(target).arg(remote)).ok()?;
    if !o.ok() || o.stdout_invalid {
        return None;
    }
    let (mut hostname, mut dport) = (None, None);
    for l in o.stdout.lines() {
        let (k, v) = l.split_once(' ').unwrap_or((l, ""));
        let v = v.trim();
        match k.to_ascii_lowercase().as_str() {
            "hostname" => hostname = Some(v.to_string()),
            "port" => dport = v.parse::<u16>().ok(),
            "proxycommand" | "proxyjump" if !v.is_empty() && !v.eq_ignore_ascii_case("none") => {
                return None;
            }
            _ => {}
        }
    }
    Some((hostname.filter(|h| !h.is_empty())?, dport?))
}

/// The host and port a connection to `url` would reach in this context, or `None`: an HTTP(S) or
/// `git://` address is its own; an SSH one is wherever SSH's configuration takes it.
fn destination(sys: &dyn System, url: &str) -> Option<(String, u16)> {
    let own = host_port(url)?;
    // An scp-style address is SSH, and is never taken at its literal host: when the destination
    // cannot be established it is unknown.
    if url.starts_with("ssh://") || !url.contains("://") {
        return ssh_destination(sys, url);
    }
    Some(own)
}

/// The URL Git would use for `url` in this context: its `url.<base>.insteadOf` rewrites applied
/// (`git ls-remote --get-url`). `None` when Git does not say, so the destination is not known.
fn effective_git_url(sys: &dyn System, url: &str) -> Option<String> {
    let o = sys
        .query(&Cmd::new("git").args(["ls-remote", "--get-url"]).arg(url))
        .ok()?;
    let line = o.stdout.trim();
    (o.ok() && !o.stdout_invalid && !line.is_empty() && !line.contains('\n'))
        .then(|| line.to_string())
}

/// The probe's output for this process's own context.
pub async fn run(sys: &dyn System, f: &ForgeInstall, http: &Client) -> String {
    let file = f.credential.as_ref().map(|c| sys.env().expand(&c.file));
    // Reachability first, with no token and below HTTP: can a connection be made to the forge's
    // address at all. A TLS or protocol failure after the connection is a different failure and
    // does not count as "no route"; a context that can connect but cannot log in is not a
    // context with no route.
    let repo = f.repos.first().map(String::as_str).unwrap_or_default();
    // The web, the API and each repository's Git route (HTTP or SSH) are separate addresses; a
    // connection to any one of them is a route (a confined turn must have none). An address of a
    // kind that cannot be tested leaves the answer unknown unless another connects.
    // A Git address is measured where Git would go: this context's own URL rewrites applied,
    // and, for SSH, where its configuration takes the connection. When Git or SSH does not say,
    // or the destination is a remote helper's, it is unknown.
    let mut endpoints = vec![Some(f.service_url().to_string()), Some(f.api_url())];
    endpoints.extend(
        f.repos
            .iter()
            .map(|r| effective_git_url(sys, &f.clone_url(r))),
    );
    let mut unknown = false;
    let mut connected = false;
    for u in &endpoints {
        match u.as_deref().and_then(|u| destination(sys, u)) {
            Some((host, port)) => connected |= sys.port_open(&host, port),
            None => unknown = true,
        }
    }
    let route = if connected {
        "route ok"
    } else if unknown {
        "route UNKNOWN"
    } else {
        "route FAIL"
    };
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
        "credential {}\ntoken {}\nfetch {}\nport {}\n{route}\n",
        word(credential, "readable", "unreadable"),
        word(token.is_some(), "ok", "invalid"),
        word(fetch, "ok", "FAIL"),
        word(port, "ok", "FAIL"),
    )
}

/// Read a probe's output back. Anything else is not an outcome.
pub fn parse(stdout: &str) -> Option<Outcome> {
    let mut credential = None;
    let mut token = None;
    let mut fetch = None;
    let mut port = None;
    let mut route = None;
    let mut unknown = false;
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
            "route UNKNOWN" => unknown = true,
            _ => {}
        }
    }
    Some(Outcome {
        credential_readable: credential?,
        token_valid: token?,
        fetch_ok: fetch?,
        port_ok: port?,
        route_ok: if unknown { false } else { route? },
        route_unknown: unknown,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Output;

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
        // Git over SSH, with its user and port or in scp form, and the git protocol.
        assert_eq!(
            host_port("ssh://git@git.example/g/one.git"),
            Some(("git.example".into(), 22))
        );
        assert_eq!(
            host_port("ssh://git@git.example:2222/g/one.git"),
            Some(("git.example".into(), 2222))
        );
        assert_eq!(
            host_port("git@git.example:g/one.git"),
            Some(("git.example".into(), 22))
        );
        assert_eq!(
            host_port("git://g.example/x"),
            Some(("g.example".into(), 9418))
        );
        assert_eq!(
            host_port("https://u:p@f.example/x"),
            Some(("f.example".into(), 443))
        );
        // A remote helper's address is the helper's, not an SSH host.
        assert_eq!(host_port("ext::ssh git@x.example/g/one.git"), None);
        assert_eq!(host_port("foo::bar"), None);
        assert_eq!(host_port("ftp://x"), None);
        assert_eq!(host_port("/srv/git/one.git"), None);
        assert_eq!(host_port("nonsense"), None);
    }

    #[test]
    fn the_probes_lines_read_back_and_nothing_else_does() {
        let o =
            parse("credential readable\ntoken invalid\nfetch ok\nport FAIL\nroute ok\n").unwrap();
        // A route of a kind that cannot be tested is its own word, and no word is not an outcome.
        let u = parse("credential readable\ntoken ok\nfetch ok\nport ok\nroute UNKNOWN\n").unwrap();
        assert!(!u.route_ok && u.route_unknown);
        assert!(parse("credential readable\ntoken ok\nfetch ok\nport ok\n").is_none());
        assert_eq!(
            o,
            Outcome {
                credential_readable: true,
                token_valid: false,
                fetch_ok: true,
                port_ok: false,
                route_ok: true,
                route_unknown: false,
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
        use crate::forge::api::testutil::scripted;
        let dir = tempfile::tempdir().unwrap();
        let sys = crate::sys::fake::Fake::new(dir.path(), crate::Os::Linux);
        // Git expands a URL to itself unless the host rewrites it, and ssh connects where the
        // address says unless its configuration says otherwise.
        sys.on(|c| {
            let line = c.line();
            if line.contains("ls-remote --get-url") {
                Output::success(format!("{}\n", c.args.last().unwrap()))
            } else if line.starts_with("ssh -G") {
                // `ssh -G [-p port] target remote-command`
                let target = &c.args[c.args.len() - 2];
                let host = target.rsplit_once('@').map_or(target.as_str(), |(_, h)| h);
                let port = c
                    .args
                    .iter()
                    .position(|a| a == "-p")
                    .map_or("22", |i| c.args[i + 1].as_str());
                Output::success(format!("user git\nhostname {host}\nport {port}\n"))
            } else {
                Output::success("")
            }
        });
        // The address accepts a connection; TLS and the HTTP exchange then fail.
        let (broken, _) = scripted(|_| Err("request failed".into()));
        sys.ports_open.set(true);
        let out = run(&sys, &forge(), &broken).await;
        assert!(out.contains("route ok"), "{out}");
        assert!(out.contains("port FAIL"), "{out}");
        // Nothing accepts a connection: no route.
        sys.ports_open.set(false);
        let out = run(&sys, &forge(), &broken).await;
        assert!(out.contains("route FAIL"), "{out}");
        // A profile keeps the web, the API and the Git routes on different hosts: a connection
        // to any is a route, and none is none.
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
            (vec!["forge.example"], "route ok"),
            (vec!["elsewhere.example"], "route FAIL"),
        ] {
            *sys.only_hosts.borrow_mut() = Some(open.iter().map(|h| h.to_string()).collect());
            let out = run(&sys, &f, &broken).await;
            assert!(out.contains(want), "{open:?}: {out}");
        }
        // Git over SSH is a route too, and an address of a kind that cannot be tested makes the
        // answer unknown rather than "no route".
        f.clone_urls = [(
            "one".to_string(),
            "ssh://git@ssh.example/fleet/one.git".to_string(),
        )]
        .into();
        *sys.only_hosts.borrow_mut() = Some(vec!["ssh.example".to_string()]);
        assert!(run(&sys, &f, &broken).await.contains("route ok"));
        *sys.only_hosts.borrow_mut() = Some(vec!["elsewhere.example".to_string()]);
        f.clone_urls = [("one".to_string(), "/srv/git/fleet/one.git".to_string())].into();
        let out = run(&sys, &f, &broken).await;
        assert!(out.contains("route UNKNOWN"), "{out}");
        // ... unless another endpoint connects, which is a route.
        *sys.only_hosts.borrow_mut() = Some(vec!["api.example".to_string()]);
        assert!(run(&sys, &f, &broken).await.contains("route ok"));
        // This context's URL rewrites decide where Git goes: the address measured is the
        // rewritten one, so a closed mirror is closed however open the original is.
        sys.on(|c| {
            if c.line().contains("ls-remote --get-url") {
                Output::success("https://mirror.example/fleet/one.git\n")
            } else {
                Output::success("")
            }
        });
        f.clone_urls = [(
            "one".to_string(),
            "https://git.example/fleet/one.git".to_string(),
        )]
        .into();
        *sys.only_hosts.borrow_mut() = Some(vec!["git.example".to_string()]);
        let out = run(&sys, &f, &broken).await;
        assert!(
            out.contains("route FAIL"),
            "the original is not where Git goes: {out}"
        );
        *sys.only_hosts.borrow_mut() = Some(vec!["mirror.example".to_string()]);
        assert!(run(&sys, &f, &broken).await.contains("route ok"));
        // A remote-helper address, and a URL Git will not expand, have no known destination.
        for effective in ["ext::ssh git@x.example/g/one.git\n", ""] {
            sys.on(move |c| {
                if c.line().contains("ls-remote --get-url") {
                    Output::success(effective)
                } else {
                    Output::success("")
                }
            });
            *sys.only_hosts.borrow_mut() = Some(vec!["elsewhere.example".to_string()]);
            let out = run(&sys, &f, &broken).await;
            assert!(out.contains("route UNKNOWN"), "{effective:?}: {out}");
        }
        sys.on(|c| {
            if c.line().contains("ls-remote --get-url") {
                Output::failure(128, "fatal")
            } else {
                Output::success("")
            }
        });
        assert!(run(&sys, &f, &broken).await.contains("route UNKNOWN"));
        // SSH's own configuration decides where an SSH address goes: a `HostName` that differs
        // is the one measured, not the name in the URL; a jump host, a proxy command, a replaced
        // ssh program or an `ssh -G` that does not answer leave it unknown.
        f.clone_urls = [(
            "one".to_string(),
            "ssh://git@alias.example:2222/fleet/one.git".to_string(),
        )]
        .into();
        sys.on(|c| {
            let line = c.line();
            if line.contains("ls-remote --get-url") {
                Output::success(format!("{}\n", c.args.last().unwrap()))
            } else if line.starts_with("ssh -G") {
                assert!(
                    line.contains("-p 2222 git@alias.example git-upload-pack '/fleet/one.git'"),
                    "{line}"
                );
                // A `Match` on the command: only the fetch's own command lands on real.example.
                if line.ends_with("git-upload-pack '/fleet/one.git'") {
                    Output::success("hostname real.example\nport 2200\n")
                } else {
                    Output::success("hostname other.example\nport 22\n")
                }
            } else {
                Output::success("")
            }
        });
        *sys.only_hosts.borrow_mut() = Some(vec!["alias.example".to_string()]);
        let out = run(&sys, &f, &broken).await;
        assert!(
            out.contains("route FAIL"),
            "the alias is not where ssh goes: {out}"
        );
        *sys.only_hosts.borrow_mut() = Some(vec!["real.example".to_string()]);
        assert!(run(&sys, &f, &broken).await.contains("route ok"));
        for said in [
            Output::success("hostname real.example\nport 22\nproxyjump bastion.example\n"),
            Output::success("hostname real.example\nport 22\nproxycommand nc %h %p\n"),
            Output::success("hostname real.example\n"),
            Output::failure(255, "ssh: unknown option"),
        ] {
            let said = std::cell::RefCell::new(said);
            sys.on(move |c| {
                if c.line().starts_with("ssh -G") {
                    said.borrow().clone()
                } else if c.line().contains("ls-remote --get-url") {
                    Output::success(format!("{}\n", c.args.last().unwrap()))
                } else {
                    Output::success("")
                }
            });
            *sys.only_hosts.borrow_mut() = Some(vec!["real.example".to_string()]);
            let out = run(&sys, &f, &broken).await;
            assert!(out.contains("route UNKNOWN"), "{out}");
        }
        // Git percent-decodes an ssh:// URL, and expands /~user paths: neither is read here.
        for url in [
            "ssh://git@alias%2eexample/fleet/one.git",
            "ssh://git@alias.example/~user/one.git",
            "ssh://git@alias.example",
        ] {
            f.clone_urls = [("one".to_string(), url.to_string())].into();
            sys.on(|c| {
                if c.line().contains("ls-remote --get-url") {
                    Output::success(format!("{}\n", c.args.last().unwrap()))
                } else if c.line().starts_with("ssh -G") {
                    Output::success("hostname real.example\nport 22\n")
                } else {
                    Output::success("")
                }
            });
            *sys.only_hosts.borrow_mut() = Some(vec!["real.example".to_string()]);
            let out = run(&sys, &f, &broken).await;
            assert!(out.contains("route UNKNOWN"), "{url}: {out}");
        }
        // scp-style is SSH wherever ssh_parts declines it: never measured at its literal host.
        // Git reads `%` in it literally and strips the slash of `/~user`; a host ssh would take
        // for an option, and one whose configuration cannot be read, are unknown.
        for (url, remote) in [
            (
                "forge-alias:repos%2Fone/two.git",
                "git-upload-pack 'repos%2Fone/two.git'",
            ),
            (
                "git@forge-alias:/~user/one.git",
                "git-upload-pack '~user/one.git'",
            ),
        ] {
            f.clone_urls = [("one".to_string(), url.to_string())].into();
            sys.on(move |c| {
                if c.line().contains("ls-remote --get-url") {
                    Output::success(format!("{}\n", c.args.last().unwrap()))
                } else if c.line().starts_with("ssh -G") {
                    assert!(c.line().ends_with(remote), "{}", c.line());
                    Output::success("hostname real.example\nport 2222\n")
                } else {
                    Output::success("")
                }
            });
            *sys.only_hosts.borrow_mut() = Some(vec!["forge-alias".to_string()]);
            let out = run(&sys, &f, &broken).await;
            assert!(
                out.contains("route FAIL"),
                "{url}: the alias is not where ssh goes: {out}"
            );
            *sys.only_hosts.borrow_mut() = Some(vec!["real.example".to_string()]);
            assert!(run(&sys, &f, &broken).await.contains("route ok"), "{url}");
        }
        for url in ["-x.example:one.git", "forge-alias:", "git@forge-alias:/~"] {
            f.clone_urls = [("one".to_string(), url.to_string())].into();
            sys.on(|c| {
                if c.line().contains("ls-remote --get-url") {
                    Output::success(format!("{}\n", c.args.last().unwrap()))
                } else if c.line().starts_with("ssh -G") {
                    Output::failure(255, "ssh: bad address")
                } else {
                    Output::success("")
                }
            });
            *sys.only_hosts.borrow_mut() =
                Some(vec!["forge-alias".to_string(), "-x.example".to_string()]);
            let out = run(&sys, &f, &broken).await;
            assert!(out.contains("route UNKNOWN"), "{url}: {out}");
        }
        // scp-style: the path after the colon is the command's path; quotes in it are Git's.
        assert_eq!(sq_quote("a'b!c"), "'a'\\''b'\\!'c'");
        assert_eq!(
            ssh_parts("git@h.example:fleet/one.git").map(|p| p.3),
            Some("fleet/one.git")
        );
        assert_eq!(
            ssh_parts("ssh://git@h.example:2222/fleet/one.git").map(|p| (p.2, p.3)),
            Some((Some(2222), "/fleet/one.git"))
        );
        // A replaced ssh program decides the destination, not ssh's configuration.
        sys.on(|c| {
            let line = c.line();
            if line.contains("ls-remote --get-url") {
                Output::success(format!("{}\n", c.args.last().unwrap()))
            } else if line.contains("core.sshCommand") {
                Output::success("/opt/wrapper -F /x\n")
            } else if line.starts_with("ssh -G") {
                Output::success("hostname real.example\nport 22\n")
            } else {
                Output::success("")
            }
        });
        let out = run(&sys, &f, &broken).await;
        assert!(out.contains("route UNKNOWN"), "{out}");
        // The connection was made to the forge's own host and port, not to a proxy's.
        assert!(sys.queries().iter().all(|q| !q.contains("curl")));
    }
}
