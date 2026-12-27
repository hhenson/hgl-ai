#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::*;
    use hgl_ai_kit::testing::{hub_process::OwnedDir, layout::LaidOut};

    /// The receiver's command line, played: it notes each call, and like the
    /// real one it takes no settings with an unknown name.
    const PLAYED: &str = r#"#!/bin/sh
[ "$1 $2 $4 $6 $7" = "receive --config --state --push 1" ] || exit 2
grep -q unknown "$3" && exit 1
case $8 in
  show) echo '{"schema":[305]}' ;;
  init|renew) echo "$8 $9" >>"$5/ids"
    (umask 077; echo "0123456789abcdef$8" >"$5/$9.id") ;;
  state)
    [ -s "$5/$9.id" ] || exit 1
    echo "refs/heads/main: now c1, last c1"
    [ -f "$5/stalls" ] && echo "Push 7 has passed its check and has not ended." && exit 0
    echo "Nothing is stalled: the next push goes on." ;;
  pre-receive|prepared|aborted)
    read -r old new ref
    [ -d "$GIT_DIR/objects" ] && [ "$new" != "$old" -o "$ref" = refs/heads/main ] || exit 2
    grep -q "stops = $GITEA_PUSHER_ID" "$3" && exit 1
    case $ref in refs/lander/probe/?*)
      grep -q "^lander = $GITEA_PUSHER_ID$" "$3" && [ -s "$5/$GITEA_REPO_ID.id" ] &&
        echo 'hgl-receiver {"receiver":"0123456789abcdef0123456789abcdef"}' >&2
      exit 1 ;;
    esac
    [ "$ref" = refs/heads/main ] && grep -q "^lander = $GITEA_PUSHER_ID$" "$3" && exit 1
    exit 0 ;;
  *) exit 2 ;;
esac
"#;

    /// As the forge writes it: each hook of the directory gets the push, and one that refuses
    /// it ends it.
    const DISPATCHER: &str = r#"#!/bin/sh
data=$(cat)
hookname=$(basename $0)
GIT_DIR=${GIT_DIR:-$(dirname $0)/..}
for hook in ${GIT_DIR}/hooks/${hookname}.d/*; do
  test -x "${hook}" && test -f "${hook}" || continue
  echo "${data}" | "${hook}" || exit 1
done
"#;

    struct Forge {
        dir: OwnedDir,
        request: Request,
    }

    fn database(file: &Path, query: &str) {
        let made = std::process::Command::new("sqlite3")
            .args([file.to_str().unwrap(), query])
            .status();
        assert!(made.unwrap().success());
    }

    impl Forge {
        fn new(url: &str) -> Self {
            let dir = OwnedDir::new("receiver").unwrap();
            let at = |p: &str| dir.path().join(p);
            database(
                &at("f.db"),
                "create table version (id integer, version integer);
                 insert into version values (1, 305);
                 create table user (id integer, lower_name text, is_active integer,
                   prohibit_login integer);
                 insert into user values (1, 'o', 1, 0), (2, 'v2', 1, 0), (3, 'v3', 1, 0),
                   (4, 'gone', 0, 0);
                 create table repository (id integer, owner_id integer, lower_name text);
                 insert into repository values (11, 1, 'one'), (12, 1, 'two');
                 create table protected_branch (repo_id integer, branch_name text,
                   can_push integer, enable_whitelist integer, whitelist_user_i_ds text);
                 insert into protected_branch values (11, 'main', 1, 1, '[2,3]'),
                   (12, 'main', 1, 1, '[2]');
                 create table action (act_user_id integer, repo_id integer, op_type integer,
                   ref_name text);
                 insert into action values (2, 11, 5, 'refs/heads/main');",
            );
            for name in ["one", "two"] {
                let repo = at(&format!("repos/o/{name}.git"));
                let git = |args: &[&str]| {
                    let out = std::process::Command::new("git")
                        .env("GIT_DIR", &repo)
                        .envs(["AUTHOR", "COMMITTER"].iter().flat_map(|who| {
                            [
                                ("NAME", "a"),
                                ("EMAIL", "a@x"),
                                ("DATE", "1700000000 +0000"),
                            ]
                            .map(|(k, v)| (format!("GIT_{who}_{k}"), v))
                        }))
                        .args(args)
                        .output()
                        .unwrap();
                    assert!(out.status.success(), "{args:?}");
                    String::from_utf8(out.stdout).unwrap().trim().to_owned()
                };
                fs::create_dir_all(&repo).unwrap();
                git(&["init", "--quiet", "--bare", "--template="]);
                let tree = git(&["hash-object", "-w", "-t", "tree", "/dev/null"]);
                let first = git(&["commit-tree", "-m", "first", &tree]);
                git(&["update-ref", "refs/heads/main", &first]);
                let hooks = repo.join("hooks");
                fs::create_dir_all(hooks.join("pre-receive.d")).unwrap();
                fs::write(hooks.join("pre-receive"), DISPATCHER).unwrap();
                fs::write(hooks.join("pre-receive.d/gitea"), "forge").unwrap();
            }
            let program = at("receiver");
            fs::write(&program, PLAYED).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
            let request = Request {
                program,
                sha256: digest(PLAYED.as_bytes()),
                root: at("repos"),
                database: at("f.db"),
                state: at("state"),
                repositories: vec!["o/One".into(), "o/two".into()],
                lander: "V3".into(),
                worker: "Work".into(),
                url: url.into(),
                landing: "/etc/hgl-v3/landing.toml".into(),
                settings: toml::from_str("hub_wait = \"5s\"").unwrap(),
                credential: None,
                undo: false,
                limits: Limits::default(),
                git_home: Some(at("home")),
            };
            Self { dir, request }
        }

        fn hook(&self, name: &str) -> PathBuf {
            self.dir.path().join("repos/o/one.git/hooks").join(name)
        }

        /// Every file here, except the database, with its text and mode.
        fn files(&self) -> Vec<(PathBuf, String, u32)> {
            let mut dirs = vec![self.dir.path().to_owned()];
            let mut out = vec![];
            while let Some(dir) = dirs.pop() {
                for entry in fs::read_dir(dir).unwrap() {
                    let path = entry.unwrap().path();
                    if path.is_dir() {
                        // Git's own objects never change here.
                        if !path.ends_with("objects") {
                            dirs.push(path);
                        }
                    } else if !path.ends_with("f.db") {
                        let mode = path.metadata().unwrap().mode() & 0o777;
                        out.push((path.clone(), fs::read_to_string(&path).unwrap(), mode));
                    }
                }
            }
            out.sort();
            out
        }

        async fn refused(&self, change: impl Fn(&mut Request)) -> String {
            let mut request = self.request.clone();
            change(&mut request);
            let before = self.files();
            let why = format!("{:#}", run(&request).await.unwrap_err());
            assert_eq!(self.files(), before, "{why}");
            why
        }
    }

    #[tokio::test]
    async fn the_forge_gets_the_key_the_settings_and_the_hooks_once() {
        let layout = crate::hub::contracts().unwrap();
        let hub = LaidOut::start(&layout, &[NAME, "forge"]).await;
        let mut forge = Forge::new(hub.url());

        // Without the key it only looks.
        let before = forge.files();
        run(&forge.request).await.unwrap();
        assert_eq!(forge.files(), before);

        let key = hub.credential(NAME).render();
        forge.request.credential = Some(key.clone());
        run(&forge.request).await.unwrap();
        let installed = forge.files();
        assert_eq!(installed.len(), before.len() + 2 * 2 + 5);
        let file = |name: &str| {
            let found = installed.iter().find(|(p, ..)| p.ends_with(name));
            found.unwrap_or_else(|| panic!("{name}")).clone()
        };
        assert_eq!(file("receiver.key").1, key);
        assert_eq!(file("receiver.key").2, 0o600);
        assert_eq!(file("ids").1, "init 11\ninit 12\n");
        let config: toml::Table = toml::from_str(&file("receiver.toml").1).unwrap();
        let config = &config["receiver"];
        assert_eq!(config["lander"].as_integer(), Some(3));
        assert_eq!(config["hub_wait"].as_str(), Some("5s"));
        assert_eq!(config["hub"]["url"].as_str(), Some(hub.url()));
        let (_, text, mode) = file("one.git/hooks/reference-transaction");
        assert!(text.starts_with(MARK) && !text.contains(&key));
        assert!(text.trim_end().ends_with("--push \"$PPID\" \"$1\""));
        assert_eq!(mode, 0o755);
        let (_, text, _) = file("one.git/hooks/pre-receive.d/receiver");
        assert!(text.trim_end().ends_with("--push \"$PPID\" pre-receive"));

        // A second run changes nothing, also once v3 has landed.
        database(
            &forge.request.database,
            "insert into action values (3, 11, 5, 'refs/heads/main')",
        );
        run(&forge.request).await.unwrap();
        assert_eq!(forge.files(), installed);

        // Nor where nobody may push. The forge writes such a list in each of these ways.
        let pushers = |list: &str| {
            let query = format!(
                "update protected_branch set whitelist_user_i_ds = {list} where repo_id = 12"
            );
            database(&forge.request.database, &query);
        };
        for list in ["'[]'", "null", "'null'"] {
            pushers(list);
            run(&forge.request).await.unwrap();
            assert_eq!(forge.files(), installed, "{list}");
        }
        pushers("'x'");
        let why = forge.refused(|_| {}).await;
        assert!(why.contains("names no users who may push main"), "{why}");
        pushers("'null'");

        // hgl-ai#2674: only what this set-up has put there guards the mark.
        let own = forge.hook("pre-receive");
        let before = own.metadata().unwrap().permissions();
        let mode = |mode| fs::set_permissions(&own, fs::Permissions::from_mode(mode)).unwrap();
        mode(0o644);
        let why = guards(&forge.request).unwrap_err().to_string();
        assert!(why.contains("does not run the others"), "{why}");
        // The second repository of the request.
        let two = forge.dir.path().join("repos/o/two.git/hooks/pre-receive");
        let two_before = two.metadata().unwrap().permissions();
        fs::set_permissions(&two, fs::Permissions::from_mode(0o755)).unwrap();
        mode(0o755);
        crate::MESSAGES.set(Some(vec![]));
        guards(&forge.request).unwrap();
        let said = crate::MESSAGES.take().unwrap();
        assert_eq!(said, ["0123456789abcdef0123456789abcdef"; 2]);
        pushers("'[2]'");
        let text = fs::read_to_string(&own).unwrap();
        for other in [
            // It names the directory, and runs nothing of it.
            "#!/bin/sh\n: ${GIT_DIR}/hooks/${hookname}.d/*\n".to_owned(),
            // It lets a push through that a hook refuses, or gives the hook no push.
            text.replace("|| exit 1", "|| true"),
            text.replace("echo \"${data}\"", "true"),
        ] {
            assert!(other != text && other.contains("/hooks/${hookname}.d/"));
            fs::write(&own, other).unwrap();
            guards(&forge.request).unwrap_err();
        }
        fs::write(&own, text).unwrap();
        // The home of the forge's Git can send every hook elsewhere.
        let home = forge.dir.path().join("home");
        fs::create_dir(&home).unwrap();
        fs::write(home.join(".gitconfig"), "[core]\n\thooksPath = /none\n").unwrap();
        let why = guards(&forge.request).unwrap_err().to_string();
        assert!(why.contains("from another place"), "{why}");
        fs::remove_dir_all(&home).unwrap();
        // A push that is not over, or a ref that is not where it was left.
        let stalls = forge.request.state.join("stalls");
        fs::write(&stalls, "").unwrap();
        let why = guards(&forge.request).unwrap_err().to_string();
        assert!(why.contains("Push 7 has passed its check"), "{why}");
        fs::remove_file(&stalls).unwrap();
        let mut other = forge.request.clone();
        other.url = "nats://192.0.2.1:4222".into();
        let why = guards(&other).unwrap_err().to_string();
        assert!(why.contains("not those of this installation"), "{why}");
        let mut other = forge.request.clone();
        other.lander = "v2".into();
        guards(&other).unwrap_err();
        for name in ["pre-receive.d/receiver", "reference-transaction"] {
            let hook = forge.hook(name);
            let text = fs::read_to_string(&hook).unwrap();
            let mode = |mode| fs::set_permissions(&hook, fs::Permissions::from_mode(mode));
            mode(0o644).unwrap();
            let why = guards(&forge.request).unwrap_err().to_string();
            assert!(why.contains(name), "{why}");
            mode(0o755).unwrap();
            for changed in [String::new(), format!("{text}exit 0\n")] {
                fs::write(&hook, changed).unwrap();
                guards(&forge.request).unwrap_err();
            }
            fs::write(&hook, text).unwrap();
        }
        // An identity that is empty is none.
        let id = forge.request.state.join("11.id");
        let seed = fs::read_to_string(&id).unwrap();
        fs::write(&id, "").unwrap();
        let why = guards(&forge.request).unwrap_err().to_string();
        assert!(why.contains("does not say what it is"), "{why}");
        fs::write(&id, seed).unwrap();
        fs::set_permissions(&own, before).unwrap();
        fs::set_permissions(&two, two_before).unwrap();
        assert_eq!(forge.files(), installed);

        // A newer reviewed program replaces only this command's own hooks.
        let newer = forge.dir.path().join("receiver-2");
        fs::copy(&forge.request.program, &newer).unwrap();
        forge.request.program = newer;
        run(&forge.request).await.unwrap();
        let text = fs::read_to_string(forge.hook("reference-transaction")).unwrap();
        assert!(text.contains("receiver-2"));
        let kept = fs::read_to_string(forge.hook("pre-receive.d/gitea")).unwrap();
        assert_eq!(kept, "forge");

        // Off again, twice. The record of where main went starts anew, or the
        // receiver would refuse every push to main once it is back.
        forge.request.credential = None;
        forge.request.undo = true;
        for _ in 0..2 {
            run(&forge.request).await.unwrap();
            for (hook, _) in HOOKS {
                assert!(!forge.hook(hook).exists());
            }
        }
        assert!(forge.hook("pre-receive.d/gitea").exists());
        let ids = fs::read_to_string(forge.request.state.join("ids")).unwrap();
        assert!(ids.ends_with("renew 11\nrenew 12\n"), "{ids}");
        forge.request.credential = Some(key);
        forge.request.undo = false;
        run(&forge.request).await.unwrap();
        assert!(forge.hook("reference-transaction").exists());
    }

    #[tokio::test]
    async fn what_does_not_fit_leaves_the_forge_as_it_was() {
        let layout = crate::hub::contracts().unwrap();
        let hub = LaidOut::start(&layout, &[NAME, "forge"]).await;
        let mut forge = Forge::new(hub.url());
        forge.request.credential = Some(hub.credential(NAME).render());
        let other = hub.credential("forge").render();

        let why = forge.refused(|r| r.lander = "v2".into()).await;
        assert!(why.contains("already pushes to main"), "{why}");
        let why = forge.refused(|r| r.lander = "nobody".into()).await;
        assert!(why.contains("has no user nobody"), "{why}");
        // Before the user is made, only the check may pass.
        let mut early = forge.request.clone();
        (early.lander, early.credential) = ("nobody".into(), None);
        run(&early).await.unwrap();
        // The workers' user, once it is made: its branches pass, and it may
        // never be one of those who push main.
        database(
            &forge.request.database,
            "insert into user values (7, 'work', 1, 0)",
        );
        let stops =
            |id: i64| move |r: &mut Request| drop(r.settings.insert("stops".into(), id.into()));
        let why = forge.refused(stops(7)).await;
        assert!(why.contains("would stop the v3 workers' push"), "{why}");
        let why = forge.refused(|r| r.worker = "v2".into()).await;
        assert!(why.contains("lets the v3 workers' user push main"), "{why}");
        early.worker = "work".into();
        run(&early).await.unwrap();
        // A receiver that would stop v2's own pushes, tried before it is on.
        let why = forge
            .refused(|r| drop(r.settings.insert("stops".into(), 2.into())))
            .await;
        assert!(why.contains("would stop an ordinary push"), "{why}");
        let why = forge
            .refused(|r| drop(r.settings.insert("main".into(), "other".into())))
            .await;
        assert!(why.contains("names no users who may push other"), "{why}");
        // Its main branch may have another name, which the forge's database is asked for.
        let trunk = |name: &'static str| {
            move |r: &mut Request| {
                r.lander = "v2".into();
                r.settings.insert("main".into(), name.into());
            }
        };
        let why = forge.refused(trunk("main' or 1=1 --")).await;
        assert!(why.contains("invalid main branch"), "{why}");
        database(
            &forge.request.database,
            "insert into action values (2, 11, 5, 'refs/heads/trunk')",
        );
        let why = forge.refused(trunk("trunk")).await;
        assert!(why.contains("already pushes to trunk"), "{why}");
        let why = forge.refused(|r| r.lander = "gone".into()).await;
        assert!(why.contains("cannot sign in"), "{why}");
        let why = forge.refused(|r| r.lander = "x' or 1=1 --".into()).await;
        assert!(why.contains("invalid lander"), "{why}");
        let why = forge
            .refused(|r| r.repositories.push("o/three".into()))
            .await;
        assert!(why.contains("no repository o/three"), "{why}");
        let why = forge.refused(|r| r.sha256 = "0".into()).await;
        assert!(why.contains("not the reviewed one"), "{why}");
        let bad = |key: &'static str| {
            move |r: &mut Request| {
                r.settings.insert(key.into(), 1.into());
            }
        };
        let why = forge.refused(bad("unknown")).await;
        assert!(why.contains("does not take the settings"), "{why}");
        let why = forge.refused(bad("lander")).await;
        assert!(why.contains("may not set lander"), "{why}");
        let why = forge.refused(|r| r.credential = Some(other.clone())).await;
        assert!(why.contains("not the receiver's key"), "{why}");
        // A key that the hub does not know, before any hook depends on it.
        let foreign = Credential::generate(NAME).unwrap().render();
        let why = forge
            .refused(|r| r.credential = Some(foreign.clone()))
            .await;
        assert!(why.contains("cannot reach the v3 hub"), "{why}");

        database(&forge.request.database, "update version set version = 306");
        let why = forge.refused(|_| {}).await;
        assert!(why.contains("tables are version 306"), "{why}");
        database(&forge.request.database, "update version set version = 305");
        fs::write(forge.hook("reference-transaction"), "#!/bin/sh\nother\n").unwrap();
        let why = forge.refused(|_| {}).await;
        assert!(why.contains("another program's hook"), "{why}");
        fs::remove_file(forge.hook("reference-transaction")).unwrap();
        fs::write(forge.hook("pre-receive"), "").unwrap();
        let why = forge.refused(|_| {}).await;
        assert!(why.contains("no Forgejo hooks"), "{why}");
    }
}
