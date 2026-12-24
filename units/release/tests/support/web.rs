//! A forge of one's own on the loopback address: Git's files as they lie there, and the
//! title of one pull request. Each answer wants the token, which is no real one.
use std::{
    fs,
    io::{BufRead as _, BufReader, Write as _},
    net::{SocketAddr, TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::Command,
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

pub fn git(dir: &Path, args: &[&str]) -> String {
    let mut command = Command::new("git");
    for who in ["AUTHOR", "COMMITTER"] {
        command
            .env(format!("GIT_{who}_NAME"), "Test")
            .env(format!("GIT_{who}_EMAIL"), "test@example.invalid");
    }
    let out = command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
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
        git(&bare, &["init", "--quiet", "--bare"]);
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

fn answer(mut stream: TcpStream, root: &Path) {
    let mut lines = BufReader::new(stream.try_clone().unwrap()).lines();
    let Some(Ok(first)) = lines.next() else {
        return;
    };
    let headers: Vec<_> = lines
        .map_while(Result::ok)
        .take_while(|line| !line.is_empty())
        .collect();
    let wanted = format!("authorization: token {TOKEN}");
    let known = headers.iter().any(|h| h.eq_ignore_ascii_case(&wanted));
    let path = first.split(' ').nth(1).unwrap_or_default();
    let path = path.split('?').next().unwrap_or_default();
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
