//! The GitHub of `github.rs` behind HTTP on the loopback address, with a real repository
//! that Git's own server program serves.
use std::{
    collections::BTreeMap,
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    net::{SocketAddr, TcpListener, TcpStream},
    os::unix::fs::PermissionsExt as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Arc,
};

use hgl_ai_kit::{Clock as _, ScriptedClock, UtcClock};
use hgl_ai_release::github::http::{Method, Reply};

use super::{
    github::{GitHub, OWNER, Store},
    web::git,
};

/// What a token, or its pair for Git, begins with.
pub fn marks_of_a_token() -> [String; 2] {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    let pair = STANDARD.encode("x-access-token:scripted");
    ["scripted-installation-token".into(), pair[..28].into()]
}

struct Bare(PathBuf);

impl Bare {
    fn has(&self, args: &[&str]) -> bool {
        let mut command = Command::new("git");
        command.current_dir(&self.0).args(args);
        command.stderr(Stdio::null()).status().unwrap().success()
    }
}

impl Store for Bare {
    fn refs(&self) -> BTreeMap<String, String> {
        let refs = git(
            &self.0,
            &["for-each-ref", "--format=%(refname) %(objectname)"],
        );
        let pair = |line: &str| line.split_once(' ').map(|(a, b)| (a.into(), b.into()));
        refs.lines().filter_map(pair).collect()
    }

    fn set(&mut self, name: &str, commit: Option<&str>) {
        match commit {
            Some(commit) => git(&self.0, &["update-ref", name, commit]),
            None => git(&self.0, &["update-ref", "-d", name]),
        };
    }

    fn holds(&self, of: &str, commit: &str) -> Option<bool> {
        self.has(&["cat-file", "-e", commit])
            .then(|| self.has(&["merge-base", "--is-ancestor", commit, of]))
    }

    fn merge(&mut self, head: &str) -> String {
        let tree = git(&self.0, &["merge-tree", "--write-tree", "main", head]);
        let made = [
            "commit-tree",
            &tree,
            "-p",
            "main",
            "-p",
            head,
            "-m",
            "Merge",
        ];
        let made = git(&self.0, &made);
        self.set("refs/heads/main", Some(&made));
        made
    }
}

pub struct Pages {
    bare: PathBuf,
    address: SocketAddr,
}

struct Served {
    hub: GitHub<Bare>,
    root: PathBuf,
    /// Where the API is.
    api: String,
}

impl Pages {
    pub fn start(dir: &Path, repo: &str) -> Self {
        let root = dir.join("github");
        let bare = root.join(OWNER).join(format!("{repo}.git"));
        fs::create_dir_all(&bare).unwrap();
        git(
            &bare,
            &["init", "--quiet", "--bare", "--initial-branch=main"],
        );
        let tree = git(&bare, &["mktree"]);
        let first = git(&bare, &["commit-tree", &tree, "-m", "First"]);
        git(&bare, &["update-ref", "refs/heads/main", &first]);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let api = format!("http://{address}/v3");
        let clock = ScriptedClock::new(UtcClock.now());
        let hub = GitHub::with(&api, clock, Bare(bare.clone()));
        let served = Arc::new(Served { hub, root, api });
        // It ends with the test's process.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let served = served.clone();
                std::thread::spawn(move || served.serve(stream));
            }
        });
        Self { bare, address }
    }

    pub fn api(&self) -> String {
        format!("http://{}/v3", self.address)
    }

    pub fn web(&self) -> String {
        format!("http://{}/web", self.address)
    }

    pub fn git(&self, args: &[&str]) -> String {
        git(&self.bare, args)
    }

    /// Let nobody move `main`.
    pub fn close(&self) {
        let hook = self.bare.join("hooks/update");
        fs::create_dir_all(hook.parent().unwrap()).unwrap();
        fs::write(&hook, "#!/bin/sh\n[ \"$1\" != refs/heads/main ]\n").unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

impl Served {
    fn serve(&self, mut stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = || {
            let mut line = String::new();
            reader.read_line(&mut line).ok()?;
            Some(line.trim_end().to_owned())
        };
        let Some(first) = line() else { return };
        let mut headers = BTreeMap::new();
        while let Some(field) = line().filter(|l| !l.is_empty()) {
            let (name, value) = field.split_once(':').unwrap();
            headers.insert(name.to_ascii_lowercase(), value.trim().to_owned());
        }
        let header = |name: &str| headers.get(name).cloned().unwrap_or_default();
        let mut body = vec![0; header("content-length").parse().unwrap_or(0)];
        reader.read_exact(&mut body).unwrap();
        let mut words = first.split(' ');
        let (Some(method), Some(target)) = (words.next(), words.next()) else {
            return;
        };
        let (status, fields, body) = match target.strip_prefix("/web") {
            Some(path) => self.git(method, path, &header, &body),
            None => self.api(method, target, &header("authorization"), &body),
        };
        let head = format!(
            "HTTP/1.1 {status} X\r\n{fields}content-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        // The caller may have gone away.
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&body);
    }

    fn api(&self, method: &str, target: &str, who: &str, body: &[u8]) -> (u16, String, Vec<u8>) {
        let method = Method::from_bytes(method.as_bytes()).unwrap();
        let url = format!("{}{}", self.api.trim_end_matches("/v3"), target);
        let body = serde_json::from_slice(body).ok();
        let reply = self.hub.answer(&method, &url, who, body.as_ref());
        let Reply {
            status,
            links,
            body,
            ..
        } = reply.unwrap();
        let links = links.iter().flatten();
        let links = links.map(|link| format!("link: {link}\r\n")).collect();
        (status, links, body.into_bytes())
    }

    /// `git http-backend`, for a token with the right to the contents.
    fn git(
        &self,
        method: &str,
        target: &str,
        header: &dyn Fn(&str) -> String,
        body: &[u8],
    ) -> (u16, String, Vec<u8>) {
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let writes = query.contains("receive-pack") || path.ends_with("receive-pack");
        let may = if writes { "write" } else { "read" };
        let repo = path.split('/').nth(2).unwrap().trim_end_matches(".git");
        if !self
            .hub
            .may(&header("authorization"), repo, "contents", may)
        {
            return (403, String::new(), Vec::new());
        }
        let mut child = Command::new("git")
            .arg("http-backend")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_PROJECT_ROOT", &self.root)
            .env("GIT_HTTP_EXPORT_ALL", "1")
            .env("REMOTE_USER", "app")
            .env("REQUEST_METHOD", method)
            .env("PATH_INFO", path)
            .env("QUERY_STRING", query)
            .env("CONTENT_TYPE", header("content-type"))
            .env("CONTENT_LENGTH", body.len().to_string())
            .env("HTTP_CONTENT_ENCODING", header("content-encoding"))
            .env("GIT_PROTOCOL", header("git-protocol"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(body).unwrap();
        let out = child.wait_with_output().unwrap().stdout;
        let end = out.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8(out[..end + 2].to_vec()).unwrap();
        let status = head.lines().find_map(|l| l.strip_prefix("Status: "));
        let status = status.map_or(200, |s| s[..3].parse().unwrap());
        (status, head, out[end + 4..].to_vec())
    }
}
