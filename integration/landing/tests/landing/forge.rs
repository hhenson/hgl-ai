//! A Forgejo of its own, its users and one repository.
use crate::{ok, output, private};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    io::{Seek, Write},
    net::{Ipv4Addr, SocketAddr, TcpListener},
    os::fd::AsRawFd,
    path::{Path, PathBuf},
    process::Stdio,
};
use tokio::process::{Child, Command};

pub const MAIN: &str = "refs/heads/main";
pub const MARK: &str = "refs/lander/mark";

/// A free port on a loopback address of this process: no other test takes it
/// between this call and the server's start.
pub fn address(own: u8) -> SocketAddr {
    let [.., high, low] = std::process::id().to_be_bytes();
    let free = TcpListener::bind((Ipv4Addr::new(127, own, high, low), 0)).unwrap();
    free.local_addr().unwrap()
}

pub struct Forge {
    root: PathBuf,
    pub at: SocketAddr,
    client: reqwest::Client,
}

fn admin(root: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("forgejo");
    cmd.arg("--config").arg(root.join("app.ini")).args(args);
    // The hooks find the receiver on this path, as on a forge's host.
    let path = std::env::var("PATH").unwrap();
    // Forgejo writes Git's global configuration: this file, never one of the caller's.
    cmd.env("HOME", root)
        .env("GIT_CONFIG_GLOBAL", root.join("forgejo.gitconfig"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("PATH", format!("{}/bin:{path}", root.display()));
    cmd
}

impl Forge {
    /// The users are `owner` (1), `lander` (2) and `writer` (3).
    pub async fn start(root: &Path) -> (Self, Child) {
        let at = address(1);
        let dir = root.display();
        let user = ok(Command::new("id").arg("-un")).await;
        let secret =
            async |kind| ok(Command::new("forgejo").args(["generate", "secret", kind])).await;
        let ini = format!(
            "RUN_USER = {user}\nRUN_MODE = prod\nWORK_PATH = {dir}\n\
             [server]\nHTTP_ADDR = {}\nHTTP_PORT = {}\nROOT_URL = http://{at}/\n\
             DISABLE_SSH = true\nOFFLINE_MODE = true\nAPP_DATA_PATH = {dir}/data\n\
             [database]\nDB_TYPE = sqlite3\nPATH = {dir}/forge.db\nSQLITE_JOURNAL_MODE = WAL\n\
             SQLITE_TIMEOUT = 30000\n[repository]\nROOT = {dir}/repos\n\
             [security]\nINSTALL_LOCK = true\nSECRET_KEY = {}\nINTERNAL_TOKEN = {}\n\
             [oauth2]\nJWT_SECRET = {}\n[service]\nDISABLE_REGISTRATION = true\n\
             REQUIRE_SIGNIN_VIEW = true\n[webhook]\nALLOWED_HOST_LIST = loopback\n\
             [mailer]\nENABLED = false\n[actions]\nENABLED = false\n\
             [log]\nMODE = console\nLEVEL = warn\n",
            at.ip(),
            at.port(),
            secret("SECRET_KEY").await,
            secret("INTERNAL_TOKEN").await,
            secret("JWT_SECRET").await,
        );
        private(&root.join("app.ini"), &ini);
        ok(&mut admin(root, &["migrate"])).await;
        for name in ["owner", "lander", "writer"] {
            let mut create = admin(root, &["admin", "user", "create", "--username", name]);
            create.args(["--email", &format!("{name}@lab.invalid")]);
            create.args(["--random-password", "--must-change-password=false"]);
            if name == "owner" {
                create.arg("--admin");
            }
            ok(&mut create).await;
            let mut token = admin(root, &["admin", "user", "generate-access-token"]);
            token.args(["--username", name, "--token-name", "t", "--scopes", "all"]);
            let token = ok(token.arg("--raw")).await;
            private(&root.join(format!("{name}.token")), &token);
            private(
                &root.join(format!("{name}.auth")),
                &format!("token {token}"),
            );
            // Git reads the header from this file: it is on no command line.
            let git = format!(
                "[http]\n\textraHeader = Authorization: token {token}\n\
                 [user]\n\tname = {name}\n\temail = {name}@lab.invalid\n"
            );
            private(&root.join(format!("{name}.gitconfig")), &git);
        }
        // A socket's address has room for about 100 bytes and the path of a step's
        // directory can be longer, so it goes through a descriptor of the directory. The
        // tester's sandbox takes only a process's own `self/fd`, so the forge inherits
        // this descriptor: a duplicate stays open across exec.
        let open = rustix::io::dup(std::fs::File::open(root).unwrap()).unwrap();
        let at_ready = format!("/proc/self/fd/{}/ready", open.as_raw_fd());
        let ready = tokio::net::UnixDatagram::bind(&at_ready).unwrap();
        let log = std::fs::File::create(root.join("forgejo.log")).unwrap();
        let mut web = admin(root, &["web"]);
        web.env("NOTIFY_SOCKET", &at_ready)
            .stdout(log.try_clone().unwrap())
            .stderr(log);
        let mut server = web.kill_on_drop(true).spawn().unwrap();
        let mut buf = [0; 512];
        loop {
            tokio::select! {
                ended = server.wait() => panic!("Forgejo ended: {ended:?}"),
                n = ready.recv(&mut buf) => {
                    if String::from_utf8_lossy(&buf[..n.unwrap()]).contains("READY=1") {
                        break;
                    }
                }
            }
        }
        let provider = std::sync::Arc::new(rustls::crypto::ring::default_provider());
        let tls = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let client = reqwest::Client::builder().tls_backend_preconfigured(tls);
        let forge = Self {
            root: root.into(),
            at,
            client: client.build().unwrap(),
        };
        (forge, server)
    }

    pub async fn api(&self, who: &str, method: &str, path: &str, body: Value) -> Value {
        let auth = std::fs::read_to_string(self.root.join(format!("{who}.auth"))).unwrap();
        let url = format!("http://{}/api/v1/{path}", self.at);
        let ask = self.client.request(method.parse().unwrap(), url);
        let ask = ask
            .header("authorization", auth)
            .header("content-type", "application/json");
        let reply = ask.body(body.to_string()).send().await.unwrap();
        let status = reply.status();
        let text = reply.text().await.unwrap();
        assert!(status.is_success(), "{method} {path}: {status} {text}");
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }

    /// Git in a work repository beside the forge, as this user.
    pub async fn git(&self, who: &str, args: &[&str]) -> String {
        self.git_with(who, args, "").await
    }

    pub async fn git_with(&self, who: &str, args: &[&str], input: &str) -> String {
        let work = self.root.join("work");
        if !work.exists() {
            ok(Command::new("git").args(["init", "-q"]).arg(&work)).await;
        }
        // From a file: no writer can block on a full pipe. Its own: the played builder
        // runs Git at the same time as a task.
        let mut stdin = tempfile::tempfile_in(&self.root).unwrap();
        stdin.write_all(input.as_bytes()).unwrap();
        stdin.rewind().unwrap();
        let config = self.root.join(format!("{who}.gitconfig"));
        output(
            Command::new("git")
                .args(args)
                .current_dir(work)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", config)
                .stdin(Stdio::from(stdin)),
        )
        .await
    }

    /// A commit that sets these files, by their whole paths, on top of `parent`.
    pub async fn commit(&self, who: &str, parent: Option<&str>, files: &[(&str, &str)]) -> String {
        self.git(who, &["read-tree", parent.unwrap_or("--empty")])
            .await;
        for (path, text) in files {
            let blob = self
                .git_with(who, &["hash-object", "-w", "--stdin"], text)
                .await;
            let entry = format!("100644,{blob},{path}");
            self.git(who, &["update-index", "--add", "--cacheinfo", &entry])
                .await;
        }
        let tree = self.git(who, &["write-tree"]).await;
        let mut args = vec!["commit-tree", &tree, "-m", "work"];
        args.extend(parent.iter().flat_map(|p| ["-p", p]));
        self.git(who, &args).await
    }

    pub async fn tree(&self, commit: &str) -> String {
        self.git("writer", &["rev-parse", &format!("{commit}^{{tree}}")])
            .await
    }

    /// Git in the repository as Forgejo stores it.
    pub async fn stored(&self, args: &[&str]) -> String {
        let mut git = Command::new("git");
        ok(git.arg("--git-dir").arg(self.bare()).args(args)).await
    }

    /// What a gate at `head` reads: the tree, and the revision of the target's
    /// `tests.toml`, as the lander has it. The lander keeps the tip of a train on the
    /// forge for its gate, and no task has that commit.
    pub async fn gated(&self, head: &str, target: &str) -> (String, u64) {
        let tree = format!("{head}^{{tree}}");
        let tree = self.stored(&["rev-parse", &tree]).await;
        let file = match target {
            "repository" => format!("{head}:tests.toml"),
            unit => format!("{head}:units/{unit}/tests.toml"),
        };
        // The end of the last line is not in the output.
        let blob = self.stored(&["show", &file]).await + "\n";
        let digest = Sha256::digest(blob);
        let revision = u64::from_be_bytes(digest[..8].try_into().unwrap()) >> 1;
        (tree, revision)
    }

    /// Bring a ref of the forge into the work repository.
    pub async fn fetch(&self, who: &str, name: &str) {
        let url = format!("http://{}/owner/demo.git", self.at);
        self.git(who, &["fetch", "-q", &url, name]).await;
    }

    pub async fn push(&self, who: &str, commit: &str, name: &str) {
        let url = format!("http://{}/owner/demo.git", self.at);
        self.git(who, &["push", "-q", &url, &format!("{commit}:{name}")])
            .await;
    }

    /// Wait until the forge has recorded every push. It does so from a queue. A
    /// branch recorded after its pull request never binds (hgl-ai#2980), and
    /// between a task's push and its Ready there are minutes, not a second.
    pub async fn recorded(&self) {
        ok(&mut admin(&self.root, &["manager", "flush-queues"])).await;
    }

    /// The repository as Forgejo stores it.
    pub fn bare(&self) -> PathBuf {
        self.root.join("repos/owner/demo.git")
    }

    /// The lander's second host: a bare repository.
    pub fn second(&self) -> PathBuf {
        self.root.join("second/demo.git")
    }
}
