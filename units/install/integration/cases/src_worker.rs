/// The user on a real Forgejo, with real Git.
#[cfg(all(test, feature = "integration", target_os = "linux"))]
mod fixtures {
    use super::*;
    use crate::{
        access::{Hook, Request, Step, User},
        sys::RealSystem,
    };
    use hgl_ai_kit::{Level, testing::hub_process::OwnedDir};
    use std::{
        fs,
        net::{Ipv4Addr, TcpListener},
        os::{fd::AsRawFd, unix::fs::PermissionsExt, unix::net::UnixDatagram},
        process::{Command, Stdio},
        thread::JoinHandle,
    };

    struct Forge {
        dir: OwnedDir,
        site: String,
        server: u32,
        ended: Option<JoinHandle<()>>,
    }
    impl Drop for Forge {
        fn drop(&mut self) {
            unsafe { libc::kill(self.server as i32, libc::SIGTERM) };
            let _ = self.ended.take().unwrap().join();
        }
    }

    fn ok(cmd: &mut Command) -> String {
        let out = cmd.output().unwrap();
        let said = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{cmd:?}: {said}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn admin(dir: &Path, args: &[&str]) -> Command {
        let mut cmd = Command::new("forgejo");
        cmd.arg("--config").arg(dir.join("app.ini")).args(args);
        cmd.env("HOME", dir).env("GIT_CONFIG_NOSYSTEM", "1");
        cmd.env("GIT_CONFIG_GLOBAL", dir.join("forge.gitconfig"));
        cmd
    }

    impl Forge {
        fn start() -> Self {
            let dir = OwnedDir::new("worker-forge").unwrap();
            let root = dir.path();
            let [.., high, low] = std::process::id().to_be_bytes();
            let free = TcpListener::bind((Ipv4Addr::new(127, 3, high, low), 0)).unwrap();
            let at = free.local_addr().unwrap();
            drop(free);
            let user = ok(Command::new("id").arg("-un"));
            let secret = |kind| ok(Command::new("forgejo").args(["generate", "secret", kind]));
            let place = root.display();
            let ini = format!(
                "RUN_USER = {user}\nRUN_MODE = prod\nWORK_PATH = {place}\n[server]\n\
                 HTTP_ADDR = {}\nHTTP_PORT = {}\nROOT_URL = http://{at}/\nDISABLE_SSH = true\n\
                 OFFLINE_MODE = true\nAPP_DATA_PATH = {place}/data\n[database]\n\
                 DB_TYPE = sqlite3\nPATH = {place}/forge.db\nSQLITE_JOURNAL_MODE = WAL\n\
                 [repository]\nROOT = {place}/repos\n[security]\nINSTALL_LOCK = true\n\
                 SECRET_KEY = {}\nINTERNAL_TOKEN = {}\n[oauth2]\nJWT_SECRET = {}\n[service]\n\
                 DISABLE_REGISTRATION = true\nREQUIRE_SIGNIN_VIEW = true\n[mailer]\n\
                 ENABLED = false\n[actions]\nENABLED = false\n[log]\nMODE = console\n\
                 LEVEL = warn\n",
                at.ip(),
                at.port(),
                secret("SECRET_KEY"),
                secret("INTERNAL_TOKEN"),
                secret("JWT_SECRET"),
            );
            fs::write(root.join("app.ini"), ini).unwrap();
            ok(&mut admin(root, &["migrate"]));
            // It says when it is ready, and its end is told on the same socket.
            // The short name is for the limit of a socket's address. The tester's sandbox
            // takes only a process's own `self/fd`, so the forge inherits this descriptor:
            // a duplicate stays open across exec.
            let open = rustix::io::dup(fs::File::open(root).unwrap()).unwrap();
            let name = format!("/proc/self/fd/{}/ready", open.as_raw_fd());
            let ready = UnixDatagram::bind(&name).unwrap();
            let teller = UnixDatagram::unbound().unwrap();
            teller.connect(&name).unwrap();
            let mut web = admin(root, &["web"]);
            web.env("NOTIFY_SOCKET", &name)
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            let mut child = web.spawn().unwrap();
            let server = child.id();
            let ended = std::thread::spawn(move || {
                child.wait().unwrap();
                let _ = teller.send(b"ENDED");
            });
            let mut buf = [0; 512];
            loop {
                let n = ready.recv(&mut buf).unwrap();
                let said = String::from_utf8_lossy(&buf[..n]);
                assert!(!said.contains("ENDED"), "the forge ended");
                if said.contains("READY=1") {
                    break;
                }
            }
            Self {
                site: format!("http://{at}"),
                dir,
                server,
                ended: Some(ended),
            }
        }

        fn user(&self, name: &str, more: &[&str]) {
            let mail = format!("{name}@lab.invalid");
            let mut args = vec!["admin", "user", "create", "--username", name];
            args.extend(["--email", &mail, "--random-password"]);
            args.push("--must-change-password=false");
            args.extend(more);
            ok(&mut admin(self.dir.path(), &args));
        }

        fn token(&self, user: &str, name: &str, scopes: &str) -> String {
            let args = ["admin", "user", "generate-access-token", "--raw"];
            let mut cmd = admin(self.dir.path(), &args);
            ok(cmd.args(["--username", user, "--token-name", name, "--scopes", scopes]))
        }

        fn api(&self) -> String {
            format!("{}/api/v1", self.site)
        }
    }

    #[test]
    fn upgrading_and_rotating_remote_credentials_keeps_one_redirect_per_pin() {
        let dir = OwnedDir::new("worker-upgrade").unwrap();
        let home = dir.path().canonicalize().unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        let path = home.join(".config/hgl-v3/forge-read.gitconfig");
        let header = "[http \"https://forge.invalid/\"]\n\textraHeader = X-Test: fixture\n";
        keep_secret(&home, &path, header, false).unwrap();
        let redirects = Redirects::new("https://forge.invalid/prefix/mirror/{repo}.git");
        let git = |args: &[&str]| {
            RealSystem
                .run(&super::git(&home).unwrap().args(args.iter().copied()))
                .unwrap()
        };
        assert!(
            git(&[
                "config",
                "--global",
                "--add",
                "include.path",
                path.to_str().unwrap()
            ])
            .ok()
        );
        let unrelated = "https://unrelated.invalid/other.git";
        for (source, destination) in redirects.entries() {
            for key in [
                format!("url.{destination}.insteadOf"),
                "url.https://old.invalid/pin.git.insteadOf".into(),
            ] {
                assert!(git(&["config", "--global", "--add", &key, source]).ok());
            }
        }
        let other_key = "url.https://old.invalid/pin.git.insteadOf";
        assert!(git(&["config", "--global", "--add", other_key, unrelated]).ok());

        for _ in 0..2 {
            keep_staged_redirects(&RealSystem, &super::git(&home).unwrap(), &home, &redirects)
                .unwrap();
            let all = git(&[
                "config",
                "--includes",
                "--get-regexp",
                r"^url\..*\.insteadof$",
            ]);
            assert!(all.ok());
            for (source, _) in redirects.entries() {
                assert_eq!(
                    all.stdout
                        .lines()
                        .filter(|line| line.ends_with(source))
                        .count(),
                    1
                );
            }
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), header);
        // The credential writer replaces the file wholesale.
        keep_secret(&home, &path, &header.replace("fixture", "rotated"), true).unwrap();
        assert!(
            redirects
                .check(
                    &RealSystem,
                    &super::git(&home).unwrap(),
                    "worker",
                    "stage again"
                )
                .iter()
                .all(|row| row.level == Level::Ok)
        );
        assert_eq!(
            git(&["ls-remote", "--get-url", "--", unrelated])
                .stdout
                .trim(),
            "https://old.invalid/pin.git"
        );
    }

    #[test]
    fn the_workers_push_branches_as_their_own_user_and_the_earlier_token_is_gone() {
        let forge = Forge::start();
        forge.user("own", &["--admin"]);
        forge.user("hgl-bot", &[]);
        let base = forge.api();
        let owner_token = forge.token("own", "t", "all");
        let owner = Api::of(&RealSystem, &base, &owner_token, Default::default());
        let send = |method: &str, path: &str, body: serde_json::Value| {
            owner.send(method, path, &body).unwrap();
        };
        for name in ["std", "core", "other"] {
            let body = serde_json::json!({"name": name, "private": true, "auto_init": true,
                "default_branch": "main"});
            send("POST", "/user/repos", body);
            let bot = format!("/repos/own/{name}/collaborators/hgl-bot");
            send("PUT", &bot, serde_json::json!({"permission": "write"}));
        }
        let rule = serde_json::json!({"rule_name": "main", "enable_push": true,
            "enable_push_whitelist": true, "push_whitelist_usernames": ["own"],
            "enable_merge_whitelist": true, "merge_whitelist_usernames": ["own"]});
        send("POST", "/repos/own/std/branch_protections", rule);

        // The v3 user's home as the go-live left it.
        let home = OwnedDir::new("worker-home").unwrap();
        let home = home.path().canonicalize().unwrap();
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        let sys = RealSystem;
        let file = home.join(".config/hgl-v3/worker.git");
        let old = forge.token(
            "hgl-bot",
            "hgl-v3-worker-20261223040506",
            "write:repository",
        );
        let kept = forge.token("hgl-bot", "another", "write:repository");
        let login = |user: &str, token: Option<&str>| Login {
            api: base.clone(),
            owner: "own".into(),
            user: user.into(),
            token: token.map(str::to_owned),
        };
        keep(&sys, &home, &file, &login("hgl-bot", Some(&old))).unwrap();
        let git = |args: &[&str]| {
            let cmd = super::git(&home).unwrap().args(args.iter().copied());
            let cmd = cmd.env("GIT_TERMINAL_PROMPT", "0").cwd(&home);
            sys.run(&cmd).unwrap().ok()
        };
        let url = |repo: &str| format!("{}/own/{repo}.git", forge.site);
        assert!(git(&["clone", "-q", &url("std"), "work"]));
        for (key, value) in [("user.name", "w"), ("user.email", "w@lab.invalid")] {
            assert!(git(&["config", "--global", key, value]));
        }
        assert!(git(&[
            "-C",
            "work",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "x"
        ]));

        let user = |name: &str, repositories: &[&str], writes: &[&str]| User {
            name: name.into(),
            repositories: repositories.iter().map(|r| r.to_string()).collect(),
            writes: writes.iter().map(|r| r.to_string()).collect(),
            scopes: "write:repository".into(),
            has_token: false,
        };
        let dir = forge.dir.path();
        let program = ok(Command::new("sh").args(["-c", "command -v forgejo"]));
        let request = Request {
            step: Step::Open,
            door: access::Door {
                forge: program.into(),
                config: dir.join("app.ini"),
                work: dir.into(),
                admin_token: dir.join(".admin"),
                administrator: "hgl-v3-tmp-1".into(),
                api: base.clone(),
                limits: Default::default(),
            },
            wait: 60,
            main: "main".into(),
            lander: user("v3-lander", &["own/std"], &["own/std"]),
            adaptor: user("v3-forge", &["own/std"], &["own/std"]),
            worker: user("v3-worker", &["own/std", "own/core"], &["own/std"]),
            database: dir.join("forge.db"),
            feed_rows: 10,
            retires: true,
            hook: Hook {
                url: "http://127.0.0.1:9/h".into(),
                events: vec!["issues".into()],
                secret: None,
            },
        };
        let step = |step: Step| {
            crate::MESSAGES.set(Some(vec![]));
            let done = Request {
                step,
                ..request.clone()
            }
            .run(&RealSystem);
            let said = crate::MESSAGES.take().unwrap().join("\n");
            done.unwrap_or_else(|e| panic!("{step:?}: {e:#}\n{said}"));
            said
        };
        step(Step::Open);
        assert!(step(Step::Check).contains("of hgl-bot will be removed"));
        step(Step::Users);
        let new = request.issue(&RealSystem, "v3-worker", "hgl-v3-1").unwrap();
        keep(&sys, &home, &file, &login("v3-worker", Some(&new))).unwrap();
        let lacks = request
            .door
            .lacks(&RealSystem, &request.worker, &new)
            .unwrap();
        assert_eq!(lacks, Vec::<&str>::new());
        // It may not ask who it is, and still another user's is told from it.
        let other = forge.token("v3-lander", "t", "write:repository");
        let why = request.door.lacks(&RealSystem, &request.worker, &other);
        let why = why.unwrap_err().to_string();
        assert!(why.contains("another user's token"), "{why}");

        // The forge keeps a webhook's secret whatever it answers, so a new one takes its
        // place. The adaptor would refuse every delivery else.
        let hook = |secret: &str| {
            crate::MESSAGES.set(Some(vec![]));
            let mut r = request.clone();
            (r.step, r.hook.secret) = (Step::Hook, Some(secret.into()));
            r.run(&RealSystem).unwrap();
            let said = crate::MESSAGES.take().unwrap().join("\n");
            assert!(!said.contains(secret), "{said}");
            let kept = "select id, secret from webhook";
            crate::receiver::sql(&RealSystem, &request.database, kept, 1 << 20).unwrap()
        };
        let first = hook("firstsecret");
        assert_eq!((first.len(), first[0][1].as_str()), (1, "firstsecret"));
        assert_eq!(hook("firstsecret"), first);
        let second = hook("secondsecret");
        assert_eq!((second.len(), second[0][1].as_str()), (1, "secondsecret"));
        assert!(step(Step::Retire).contains("removed the token hgl-v3-worker-20261223040506"));

        // Exactly that token went.
        let works = |token: &str| {
            let all = Api::of(&RealSystem, &base, token, Default::default())
                .visible()
                .unwrap();
            all.map(|all| all.len())
        };
        assert_eq!((works(&old), works(&kept)), (None, Some(3)));
        assert_eq!(works(&new), Some(2));

        let push = |repo: &str, to: &str| {
            let to = format!("HEAD:refs/heads/{to}");
            git(&["-C", "work", "push", "-q", &url(repo), &to])
        };
        assert!(push("std", "v3/q1-work"));
        assert!(!push("std", "main"), "main is the lander's");
        assert!(!push("core", "v3/q1-work"), "builds only read");
        assert!(git(&["ls-remote", "-q", &url("core"), "main"]));
        assert!(!git(&["ls-remote", "-q", &url("other"), "main"]));

        // This forge answers as the adaptor's user, which sees each row that is there, and
        // shows the settings of who has none. The push above may get its row only later.
        let feed = step(Step::Feed);
        assert!(
            feed.contains("v3-forge sees all of the newest 10"),
            "{feed}"
        );
        assert!(!feed.contains(access::WARNING), "{feed}");

        let worker = Worker {
            user: "v3-worker".into(),
            file: file.clone(),
            api: base.clone(),
            main: "main".into(),
            writes: vec!["own/std".into()],
            reads: vec!["own/core".into()],
        };
        let levels = || {
            let token = super::token(&home, &file, &base, "v3-worker").unwrap();
            let rows = rights(&RealSystem, &worker, &token, Default::default());
            rows.into_iter().map(|c| c.level).collect::<Vec<_>>()
        };
        assert_eq!(levels(), [Level::Ok; 4]);
        // A second run changes nothing.
        for again in [Step::Users, Step::Retire] {
            assert_eq!(step(again), "", "{again:?}");
        }
        keep(&sys, &home, &file, &login("v3-worker", None)).unwrap();
        assert_eq!(levels(), [Level::Ok; 4]);
        // One of an earlier version stays, unless a protection lets it make tags.
        let bare = serde_json::json!({"email": "v3-worker@v3.invalid", "login_name": "",
            "source_id": 0});
        send("PATCH", "/admin/users/v3-worker", bare);
        step(Step::Check);
        let tags = "/repos/own/std/tag_protections";
        let rule = serde_json::json!({"name_pattern": "v*", "whitelist_usernames": ["own"]});
        send("POST", tags, rule);
        step(Step::Check);
        // One that names nobody any more.
        let nobody = serde_json::json!({"whitelist_usernames": []});
        send("PATCH", &format!("{tags}/1"), nobody);
        step(Step::Check);
        let rule = serde_json::json!({"name_pattern": "/^[0-9]/",
            "whitelist_usernames": ["v3-worker"]});
        send("POST", tags, rule);
        let check = Request {
            step: Step::Check,
            ..request.clone()
        };
        let why = check.run(&RealSystem).unwrap_err().to_string();
        assert!(why.contains("of own/std names v3-worker"), "{why}");
        send("DELETE", &format!("{tags}/2"), serde_json::json!({}));
        step(Step::Check);
        // A user that sees more than it is given is refused.
        let seen = serde_json::json!({"restricted": false, "login_name": "", "source_id": 0});
        let restrict = |seen| send("PATCH", "/admin/users/v3-worker", seen);
        restrict(seen);
        let check = Request {
            step: Step::Check,
            ..request.clone()
        };
        let why = format!("{:#}", check.run(&RealSystem).unwrap_err());
        assert!(
            why.contains("v3-worker is not restricted any more"),
            "{why}"
        );
        let seen = serde_json::json!({"restricted": true, "login_name": "", "source_id": 0});
        restrict(seen);
        step(Step::Close);

        // What somebody grants later is found.
        let more = "/repos/own/other/collaborators/v3-worker";
        send("PUT", more, serde_json::json!({"permission": "read"}));
        let open = serde_json::json!({"push_whitelist_usernames": ["own", "v3-worker"]});
        send("PATCH", "/repos/own/std/branch_protections/main", open);
        assert_eq!(levels(), [Level::Ok, Level::Fail, Level::Ok, Level::Fail]);
    }
}
