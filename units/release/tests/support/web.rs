//! A forge of one's own on the loopback address: Git's files as they lie there, and the
//! title of one pull request. It takes a push. Each answer wants the token, which is no real one.
use std::{
    fs,
    io::{BufRead as _, BufReader, Read as _, Write as _},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub const TOKEN: &str = "scripted-token";

pub struct Web {
    root: PathBuf,
    work: PathBuf,
    address: SocketAddr,
}

/// A checkout, whose commits [`Web::publish`] serves.
pub struct Repo {
    work: PathBuf,
    bare: PathBuf,
}

/// Git without the configuration of whoever runs the test.
fn plain_git() -> Command {
    let mut command = Command::new("git");
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1");
    command
}

/// The answer of a command that says yes or no by its status. Any other status is no answer.
pub fn asks(dir: &Path, args: &[&str]) -> bool {
    let out = plain_git().current_dir(dir).args(args).output().unwrap();
    match out.status.code() {
        Some(0) => true,
        Some(1) => false,
        _ => panic!("git {args:?}: {out:?}"),
    }
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let mut command = plain_git();
    for who in ["AUTHOR", "COMMITTER"] {
        command
            .env(format!("GIT_{who}_NAME"), "Test")
            .env(format!("GIT_{who}_EMAIL"), "test@example.invalid");
    }
    let out = command.current_dir(dir).args(args).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

impl Web {
    pub fn start(dir: &Path) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let (root, work) = (dir.join("served"), dir.join("work"));
        let served = root.clone();
        // It ends with the test's process.
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let served = served.clone();
                std::thread::spawn(move || answer(stream, &served));
            }
        });
        Self {
            root,
            work,
            address,
        }
    }

    pub fn address(&self) -> String {
        format!("http://{}", self.address)
    }

    pub fn repository(&self, owner: &str, name: &str) -> Repo {
        let work = self.work.join(name);
        fs::create_dir_all(&work).unwrap();
        git(&work, &["init", "--quiet", "--initial-branch=main"]);
        let bare = self.root.join(owner).join(format!("{name}.git"));
        fs::create_dir_all(&bare).unwrap();
        git(
            &bare,
            &["init", "--quiet", "--bare", "--initial-branch=main"],
        );
        // What is pushed is served as files, as the rest is.
        git(&bare, &["config", "receive.updateServerInfo", "true"]);
        Repo { work, bare }
    }

    pub fn publish(&self, repo: &Repo) {
        let to = repo.bare.to_str().unwrap();
        git(&repo.work, &["push", "--quiet", "--mirror", to]);
        git(&repo.bare, &["update-server-info"]);
    }
}

impl Repo {
    pub fn git(&self, args: &[&str]) -> String {
        git(&self.work, args)
    }

    pub fn commit(&self, files: &[(&str, &str)], message: &str) -> String {
        for (path, text) in files {
            fs::write(self.work.join(path), text).unwrap();
            self.git(&["add", path]);
        }
        self.git(&["commit", "--quiet", "-m", message]);
        self.git(&["rev-parse", "HEAD"])
    }
}

/// `git http-backend` on the repositories below `root`: the status, its headers, the body.
pub fn backend(
    root: &Path,
    method: &str,
    target: &str,
    header: &dyn Fn(&str) -> String,
    body: &[u8],
) -> (u16, String, Vec<u8>) {
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut child = plain_git()
        .arg("http-backend")
        .env("GIT_PROJECT_ROOT", root)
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

fn answer(mut stream: TcpStream, root: &Path) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut lines = reader.by_ref().lines();
    let Some(Ok(first)) = lines.next() else {
        return;
    };
    let headers: Vec<_> = lines
        .map_while(Result::ok)
        .take_while(|line| !line.is_empty())
        .collect();
    let wanted = format!("authorization: token {TOKEN}");
    let known = headers.iter().any(|h| h.eq_ignore_ascii_case(&wanted));
    let mut words = first.split(' ');
    let method = words.next().unwrap_or_default();
    let target = words.next().unwrap_or_default();
    let path = target.split('?').next().unwrap_or_default();
    if known && target.contains("git-receive-pack") {
        let header = |name: &str| {
            let mut pairs = headers.iter().filter_map(|h| h.split_once(':'));
            let pair = pairs.find(|(n, _)| n.eq_ignore_ascii_case(name));
            pair.map_or_else(String::new, |(_, value)| value.trim().to_owned())
        };
        let mut body = vec![0; header("content-length").parse().unwrap_or(0)];
        reader.read_exact(&mut body).unwrap();
        let (status, fields, body) = backend(root, method, target, &header, &body);
        let length = body.len();
        let head = format!(
            "HTTP/1.1 {status} X\r\n{fields}content-length: {length}\r\nconnection: close\r\n\r\n"
        );
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(&body);
        return;
    }
    let (status, body) = if !known {
        ("401 Unauthorized", Vec::new())
    } else if path == "/api/v1/repos/some/hgraph/pulls/7" {
        ("200 OK", br#"{"number":7,"title":"Pin the spec"}"#.to_vec())
    } else {
        match fs::read(root.join(path.trim_start_matches('/'))) {
            Ok(body) => ("200 OK", body),
            Err(_) => ("404 Not Found", Vec::new()),
        }
    };
    let head = format!(
        "HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
        body.len()
    );
    // The caller may have gone away.
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&body);
}
