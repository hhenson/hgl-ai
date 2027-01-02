#[cfg(all(test, feature = "integration"))]
mod fixtures {
    use super::home::*;
    use super::*;
    use crate::client::launch::{INTERRUPT, fixtures::Run};
    use crate::sys::Output;
    use hgl_ai_kit::testing::layout::Layout;
    use std::process::Command;

    const BUILDER: &str = r#"#!/bin/sh
set -eu
[ "$*" = "builder serve" ]
[ "$HGL_AI_HOST_FILE" = "$HOME/services/builder.toml" ]
"$HGL_AI_CAP" 2G -- true
tree list --json
checks change
"#;
    const TESTER: &str = r#"#!/bin/sh
set -eu
[ "$*" = "test serve" ]
[ "$HGL_AI_HOST_FILE" = "$HOME/services/tester.toml" ]
"$HGL_AI_CAP" 2G -- true
tree list --json
"#;
    // What a launcher's program finds, for the test to compare.
    const FOUND: &str =
        "echo \"$(command -v git) $(command -v cargo) $(command -v rustc) $CARGO_HOME\"\n";
    const CAP: &str = r#"#!/bin/sh
set -eu
if [ "$*" = "cap 2G -- true" ]; then exit 0; fi
[ "$5" = --profile ] && [ "$7" = --writable ] && [ -d "$8" ] && [ "$9" = -- ]
shift 13
[ -f "$1" ] && [ -f "$2" ]
echo confined
"#;

    struct Fixture {
        home: Home,
        contracts: PathBuf,
    }

    impl Fixture {
        fn new(dirs: &str) -> Result<Self> {
            let home = Home::new(dirs)?;
            for role in [
                "builder.one",
                "tester.one",
                "builder",
                "tester",
                "bridge.one",
            ] {
                let key = Credential::generate(role)?.render();
                put(
                    &home.path.join(format!("credentials/{role}.cred")),
                    &key,
                    0o600,
                )?;
            }
            let contracts = home.dir.path().canonicalize()?.join("contracts");
            fs::create_dir_all(contracts.join("common"))?;
            put(&contracts.join("common/a.json"), "{}\n", 0o644)?;
            Ok(Self { home, contracts })
        }

        fn table(&self, role: &str, code: &str, more: &str) -> Result<String> {
            let unit = match role.split('.').next().unwrap() {
                "deploy-agent" => "deploy",
                unit => unit,
            };
            let at = |name: String| self.home.dir.path().join(name);
            let (sha, manifest) = (digest(code.as_bytes()), at(format!("{unit}.toml")));
            let path = at(format!("{unit}-{}", &sha[..12]));
            put(&path, code, 0o600)?;
            let commands = match unit {
                "cap" | "tree" | "checks" => format!("commands=['{unit}']\n"),
                "builder" if role == unit => "commands=['build']\n".into(),
                "tester" if role == unit => "commands=['test']\n".into(),
                "forge" => "commands=['forge','issues']\n".into(),
                _ => String::new(),
            };
            let platforms = "platforms=['linux-x86_64','linux-arm64','macos-arm64']";
            put(
                &manifest,
                &format!("name='{unit}'\njob='x'\n{platforms}\n{commands}"),
                0o600,
            )?;
            Ok(format!(
                "[program.'{role}']\npath='{}'\nsha256='{sha}'\nmanifest='{}'\n{more}",
                path.display(),
                manifest.display()
            ))
        }

        fn tools(&self) -> Result<String> {
            let tree = "#!/bin/sh\n[ \"$*\" = 'tree list --json' ]\n";
            Ok(self.table("cap", CAP, "")?
                + &self.table("tree", tree, "")?
                + &self.table("checks", "#!/bin/sh\n[ \"$*\" = change ]\n", "")?)
        }

        fn workers(&self, end: &str, replace: &str) -> Result<String> {
            let builder = format!("{replace}[program.'builder.one'.settings]\ntoolchain='rust'\n");
            let tester = format!("includes=['hgl-ai#3193']\n{replace}");
            Ok(
                self.table("builder.one", &format!("{BUILDER}{end}"), &builder)?
                    + &self.table("tester.one", &format!("{TESTER}{end}"), &tester)?
                    + &self.shared()?,
            )
        }

        fn shared(&self) -> Result<String> {
            Ok(format!(
                "[tree]\nclone_url='https://example.invalid/{{repo}}'\n[contracts]\npath='{}'\nsha256='{}'\n",
                self.contracts.display(),
                tree_digest(&tree(&self.contracts, false)?)
            ))
        }

        fn stage(&self, layout: &Layout, tables: &str, stopped: bool) -> Result<()> {
            self.stage_by(layout, tables, |_, _| stopped)
        }

        fn stage_by(
            &self,
            layout: &Layout,
            tables: &str,
            stopped: impl Fn(&Host, &str) -> bool,
        ) -> Result<()> {
            self.home
                .open()?
                .stage_on(layout, self.input(tables)?, stopped)
        }

        fn input(&self, tables: &str) -> Result<Stage> {
            Ok(toml::from_str(&format!(
                "host='one'\nmachine='{}'\nuser='{}'\nendpoint='nats://127.0.0.1:0'\n{tables}",
                identity("uname", "-n")?,
                identity("id", "-un")?
            ))?)
        }

        fn refused(&self, layout: &Layout, tables: &str, why: &str) -> Result<()> {
            let e = self.stage(layout, tables, true).err();
            let e = format!("{:#}", e.with_context(|| format!("not refused: {why}"))?);
            assert!(e.contains(why), "{why}: {e}");
            Ok(())
        }

        /// Each file of the home, with its content and inode.
        fn state(&self) -> Result<BTreeMap<PathBuf, (u64, Vec<u8>)>> {
            let (mut out, mut dirs) = (BTreeMap::new(), vec![self.home.path.clone()]);
            while let Some(dir) = dirs.pop() {
                for entry in fs::read_dir(dir)? {
                    let path = entry?.path();
                    let m = path.symlink_metadata()?;
                    if m.is_dir() {
                        dirs.push(path);
                    } else {
                        out.insert(path.clone(), (m.ino(), fs::read(path)?));
                    }
                }
            }
            Ok(out)
        }

        fn launch(&self, app: &str, path: &str) -> Result<String> {
            let mut cmd = Command::new(self.home.path.join("bin").join(app));
            let out = self.home.dir.path().join("out");
            cmd.env_clear()
                .env("HOME", &self.home.path)
                .env("PATH", path)
                .stdout(File::create(&out)?);
            ensure!(cmd.run()?.success(), "{app} failed");
            ensure!(!cmd.arg("extra").run()?.success(), "{app} took a word");
            Ok(fs::read_to_string(out)?)
        }
    }

    /// The Git that the bootstrap provides: the system's, with a record of each call.
    struct OwnGit {
        log: PathBuf,
    }

    impl OwnGit {
        fn new(f: &Fixture) -> Result<Self> {
            let dir = f.home.git_tools(crate::client::build_home::FIXTURE_GIT)?;
            let git = dir.join("git");
            let script = format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> \"$0.log\"\nPATH={SYSTEM_PATH}\nexec git \"$@\"\n"
            );
            put(&git, &script, 0o755)?;
            // The installer does not retry a program that a sibling test's fork still holds
            // open for writing. Once it ran, none does.
            assert!(Command::new(&git).arg("--version").run()?.success());
            let own = Self {
                log: dir.join("git.log"),
            };
            assert_eq!(own.calls("--version")?.len(), 1);
            Ok(own)
        }

        /// The calls since the last time that start with `what`.
        fn calls(&self, what: &str) -> Result<Vec<String>> {
            let text = if self.log.try_exists()? {
                fs::read_to_string(&self.log)?
            } else {
                String::new()
            };
            fs::write(&self.log, "")?;
            let calls = text.lines().filter(|line| line.starts_with(what));
            Ok(calls.map(str::to_owned).collect())
        }
    }

    #[tokio::test]
    async fn fresh_build_account_checks_both_ssh_submodule_redirects() -> Result<()> {
        both_ssh_redirects(false).await
    }

    #[tokio::test]
    async fn stage_and_doctor_ask_the_git_of_the_bootstrap_for_both_redirects() -> Result<()> {
        let case = "stage_and_doctor_ask_the_git_of_the_bootstrap_for_both_redirects";
        if crate::scratch_child(module_path!(), case)? {
            both_ssh_redirects(true).await?;
        }
        Ok(())
    }

    /// With `provided`, each question about a redirect goes to the bootstrap's Git. Without
    /// it the system's answers.
    async fn both_ssh_redirects(provided: bool) -> Result<()> {
        let f = Fixture::new(BUILD_DIRS)?;
        let own = provided.then(|| OwnGit::new(&f)).transpose()?;
        let layout = crate::hub::workers(true)?;
        let all = (f.tools()? + &f.workers(FOUND, "")?).replace(
            "https://example.invalid/{repo}",
            "ssh://git@127.0.0.1:1/mirror/{repo}.git",
        );
        let path = f
            .home
            .path
            .join(".config/hgl-v3/submodule-redirects.gitconfig");
        assert!(!path.exists());
        let reads = [
            r"config --includes --show-origin -z --get-regexp ^url\..*\.insteadof$".to_owned(),
            "config --global --includes --path --get-all include.path".to_owned(),
        ];
        let add = format!("config --global --add include.path {}", path.display());
        // A stage that is refused since it cannot hold a queue asks Git nothing, as the calls
        // below show, and writes nothing.
        let before = f.state()?;
        INTERRUPT.set(Some("tester"));
        let refused = f.stage(&layout, &all, false);
        INTERRUPT.set(None);
        let e = refused.unwrap_err().to_string();
        assert!(e.contains("queue-tester cannot be held"), "{e}");
        assert_eq!(f.state()?, before);
        for app in WORKERS {
            let queue = f.home.path.join(format!("queue-{app}"));
            assert_eq!(queue.metadata()?.mode() & 0o777, 0o700, "{app}");
        }
        f.stage(&layout, &all, false)?;
        if let Some(own) = &own {
            assert_eq!(own.calls("config ")?, [&reads[..], &[add]].concat());
        }
        let text = fs::read_to_string(&path)?;
        // Again: it asks the same Git and has nothing to add.
        f.stage(&layout, &all, false)?;
        if let Some(own) = &own {
            assert_eq!(own.calls("config ")?, reads);
        }
        assert_eq!(fs::read_to_string(&path)?, text);
        let spec = "https://github.com/hhenson/hgl_spec.git";
        let core = "https://github.com/hhenson/hgl_core.git";
        assert!(text.contains("ssh://git@127.0.0.1:1/mirror/hgl_spec.git"));
        assert!(text.contains("ssh://git@127.0.0.1:1/mirror/hgl_core.git"));
        let asked = || -> Result<()> {
            if let Some(own) = &own {
                let mut calls = own.calls("ls-remote --get-url ")?;
                calls.sort();
                let both = [core, spec].map(|url| format!("ls-remote --get-url -- {url}"));
                assert_eq!(calls, both);
            }
            Ok(())
        };
        let host = f.home.open()?;
        let level = |rows: &[Check], source| {
            rows.iter()
                .find(|row| row.name == format!("one submodule {source}"))
                .map(|row| row.level)
        };
        let (rows, _) = crate::doctor::run(&host).await?;
        assert_eq!(level(&rows, spec), Some(hgl_ai_kit::Level::Ok));
        assert_eq!(level(&rows, core), Some(hgl_ai_kit::Level::Ok));
        asked()?;

        fs::write(&path, text.replace(&format!("\tinsteadOf = {core}\n"), ""))?;
        let (rows, _) = crate::doctor::run(&host).await?;
        assert_eq!(level(&rows, spec), Some(hgl_ai_kit::Level::Ok));
        assert_eq!(level(&rows, core), Some(hgl_ai_kit::Level::Fail));
        asked()
    }

    #[test]
    fn both_workers_are_staged_in_the_bootstrap_home_and_find_their_tools() -> Result<()> {
        let f = Fixture::new(BUILD_DIRS)?;
        let layout = crate::hub::workers(true)?;
        let home = &f.home.path;
        let all = f.tools()? + &f.workers(FOUND, "")?;
        f.refused(&crate::hub::workers(false)?, &all, "hgl-ai#2680")?;
        f.refused(
            &layout,
            &all.replace("includes=['hgl-ai#3193']", ""),
            "hgl-ai#3193",
        )?;
        let mut invalid = f.input(&all)?;
        invalid.endpoint = "wrong://example".into();
        let err = f
            .home
            .open()?
            .stage_on(&layout, invalid, |_, _| true)
            .unwrap_err();
        assert!(err.to_string().contains("invalid hub endpoint"));
        assert!(!home.join("host.toml").exists() && !home.join("services").exists());
        f.stage(&layout, &all, false)?;
        let first = f.state()?;
        f.stage(&layout, &all, false)?;
        assert_eq!(f.state()?, first);

        // Nothing of a seat, no request, and no secret in what a step may read.
        for name in ["logins", "queue-bridge", "queue-deploy", "bridge"] {
            assert!(!home.join(name).exists(), "{name}");
        }
        for app in WORKERS {
            assert_eq!(fs::read_dir(home.join(format!("queue-{app}")))?.count(), 0);
        }
        let text = fs::read_to_string(home.join("host.toml"))?;
        assert!(
            !text.contains("[bridge") && !text.contains(".cred") && !text.contains("hub_store"),
            "{text}"
        );
        for (app, root) in [("builder", "build"), ("tester", "test")] {
            let file = fs::read_to_string(home.join(format!("services/{app}.toml")))?;
            assert_eq!(
                digest(file.as_bytes()),
                crate::client::mac_host::worker_digest(&f.input(&all)?, home, app)?
            );
            let cfg: toml::Table = toml::from_str(&file)?;
            let at = |table: &str, key: &str| PathBuf::from(cfg[table][key].as_str().unwrap());
            let key = format!("credentials/{app}.one.cred");
            assert_eq!(at("hub", "credential"), home.join(key));
            assert_eq!(at(app, "root"), home.join(root));
            assert_eq!(home.join(root).metadata()?.mode() & 0o777, 0o700);
            assert!(at(app, "contracts").join("common/a.json").is_file());
            assert_eq!(at("tree", "work_root"), home.join("work"));
        }

        // The bootstrap's launchd job gives this path.
        let git = f.home.dir.path().canonicalize()?.join("git-tools");
        let v2 = f.home.dir.path().canonicalize()?.join("v2");
        for (dir, tool) in [(&git, "git"), (&v2, "git"), (&v2, "cargo")] {
            fs::create_dir_all(dir)?;
            put(&dir.join(tool), "#!/bin/sh\nexit 1\n", 0o755)?;
        }
        let own = home.join("toolchain/bin");
        let [own, git, v2] = [&own, &git, &v2].map(|p| p.display().to_string());
        let tools = format!("{own}/cargo {own}/rustc {}/cargo\n", home.display());
        for app in WORKERS {
            let found = f.launch(app, &format!("{own}:{git}:{SYSTEM_PATH}"))?;
            assert_eq!(found, format!("{git}/git {tools}"));
            // A caller's own path brings in neither its Git nor its Cargo.
            let found = f.launch(app, &format!("{v2}:{SYSTEM_PATH}"))?;
            assert!(found.ends_with(&tools) && !found.contains(&v2), "{found}");
        }

        // Doctor's runner does not retry a program that a sibling test's fork
        // still holds open for writing (hgl-ai#3306). Once it ran, none does.
        let mut cap = Command::new(home.join("bin/cap"));
        assert!(cap.args(["cap", "2G", "--", "true"]).run()?.success());
        let host = f.home.open()?;
        let checks = crate::isolation::worker_checks(&host, &host.settings()?);
        assert_eq!(checks.len(), 2);
        assert!(!hgl_ai_kit::way::any_fail(&checks), "{checks:?}");
        drop(host);
        // Only the credential of this host counts.
        fs::rename(home.join("credentials/builder.one.cred"), home.join("kept"))?;
        let host = f.home.open()?;
        let checks = crate::isolation::worker_checks(&host, &host.settings()?);
        assert!(hgl_ai_kit::way::any_fail(&checks), "{checks:?}");
        drop(host);
        fs::rename(home.join("kept"), home.join("credentials/builder.one.cred"))?;

        let tree = home
            .join("contracts")
            .join(tree_digest(&tree(&f.contracts, false)?));
        for path in [
            home.join("bin/builder"),
            home.join("services/bin/tester"),
            home.join("services/tester.toml"),
            tree.join("common/a.json"),
        ] {
            let (text, mode) = (fs::read_to_string(&path)?, path.metadata()?.mode());
            put(&path, "changed\n", mode)?;
            assert!(f.home.open().is_err(), "{path:?}");
            put(&path, &text, mode)?;
            f.home.open()?;
        }
        fs::remove_file(home.join("toolchain/bin/cargo"))?;
        f.refused(&layout, &all, "no cargo in toolchain/bin")
    }

    #[test]
    fn a_missing_tool_is_a_warning_of_the_stage_and_its_list_is_a_setting() -> Result<()> {
        let f = Fixture::new(BUILD_DIRS)?;
        let layout = crate::hub::workers(true)?;
        let stage = |tables: &str| -> Result<String> {
            crate::MESSAGES.set(Some(vec![]));
            let done = f.stage(&layout, tables, true);
            let said = crate::MESSAGES.take().unwrap_or_default().join("\n");
            done.map(|()| said)
        };
        let own = "[build_home]\ntools=['cargo','hgl-absent']\n";
        let said = stage(&(f.tools()? + own))?;
        assert!(
            said.contains("WARNING: build tools: no hgl-absent on the workers' PATH"),
            "{said}"
        );
        // A bad value is refused and leaves the last one, which a later stage keeps.
        let state = f.state()?;
        f.refused(&layout, "[build_home]\ntools=[]\n", "build_home.tools")?;
        f.refused(
            &layout,
            "[build_home]\nread_seconds=0\n",
            "build_home.read_seconds",
        )?;
        f.refused(&layout, "[build_home]\n", "no reviewed programs")?;
        assert_eq!(f.state()?, state);
        assert!(stage(&f.tools()?)?.contains("hgl-absent"));
        // It can be staged alone.
        let said = stage("[build_home]\ntools=['cargo']\n")?;
        assert!(!said.contains("WARNING"), "{said}");
        Ok(())
    }

    #[test]
    fn a_seat_stages_the_build_and_test_commands_without_worker_services() -> Result<()> {
        let seat = Fixture::new(SEAT_DIRS)?;
        let layout = crate::hub::workers(true)?;
        let code = "#!/bin/sh\nprintf '%s\\n' \"$@\"\n";
        let tables = seat.table("builder", code, "")? + &seat.table("tester", code, "")?;
        seat.refused(
            &layout,
            &format!("{tables}includes=['hgl-ai#3193']\n"),
            "without service settings or changes",
        )?;
        seat.stage(&layout, &tables, false)?;

        let host = seat.home.open()?;
        let settings = host.settings()?;
        let groups = settings.command_groups(&host)?;
        for (group, unit) in [("build", "builder"), ("test", "tester")] {
            assert_eq!(groups.get(group).map(String::as_str), Some(unit));
            let command = settings
                .staged_command(&host, unit)
                .context("missing CLI")?;
            for operation in ["status", "log"] {
                for args in [
                    vec![group, operation, "example"],
                    vec!["--json", group, operation, "example"],
                    vec![group, "--json", operation, "example"],
                    vec![group, operation, "example", "--json"],
                    vec![
                        "--host-file",
                        "serve",
                        group,
                        "--request=-",
                        operation,
                        "example",
                    ],
                ] {
                    let out = Command::new(&command).args(&args).output()?;
                    assert!(out.status.success(), "{args:?}");
                    assert_eq!(String::from_utf8(out.stdout)?, args.join("\n") + "\n");
                }
            }
            for operation in ["serve", "run", "again", "override", "list"] {
                assert_eq!(
                    Command::new(&command)
                        .args([group, "--json", "--host-file", "status", operation])
                        .run()?
                        .code(),
                    Some(2),
                    "{group} {operation}"
                );
            }
            assert!(!settings.program.contains_key(unit));
            assert!(!host.base.join("services/bin").join(unit).exists());
        }
        Ok(())
    }

    #[test]
    fn a_seat_stages_the_issues_command_without_the_forge_service() -> Result<()> {
        let seat = Fixture::new(SEAT_DIRS)?;
        let layout = crate::hub::contracts()?;
        let code = "#!/bin/sh\nprintf '%s\\n' \"$@\"\n";
        let why = "without service settings or changes";
        for more in [
            "includes=['hgl-ai#3193']\n",
            "[program.forge.settings]\nurl='https://example.invalid'\n",
        ] {
            seat.refused(&layout, &seat.table("forge", code, more)?, why)?;
        }
        let named = seat.table("forge.one", code, "")?;
        seat.refused(&layout, &named, "need host-specific issuance")?;
        let table = seat.table("forge", code, "")?;
        let manifest = seat.home.dir.path().join("forge.toml");
        let text = fs::read_to_string(&manifest)?;
        put(&manifest, &text.replace(",'issues'", ""), 0o600)?;
        seat.refused(&layout, &table, "missing command group")?;
        put(&manifest, &text, 0o600)?;
        assert!(!seat.home.path.join("host.toml").exists());

        // With an adaptor, as a seat's first stage has it.
        let adaptor = seat.table("seat-claude", "#!/bin/sh\nexit 0\n", "")?;
        let tables = table + &adaptor;
        seat.stage(&layout, &tables, false)?;
        let state = seat.state()?;
        seat.stage(&layout, &tables, false)?;
        assert_eq!(seat.state()?, state);

        let host = seat.home.open()?;
        let settings = host.settings()?;
        let groups = settings.command_groups(&host)?;
        assert_eq!(groups.get("issues").map(String::as_str), Some("forge"));
        let command = settings.staged_command(&host, "forge");
        let command = command.context("missing CLI")?;
        // The program itself, with no launcher before it.
        assert_eq!(fs::read_to_string(&command)?, code);
        assert!(settings.program.contains_key("seat-claude"));
        assert!(!settings.program.contains_key("forge"));
        for path in [
            "bin/forge",
            "services/bin/forge",
            "services/forge.toml",
            "credentials/forge.cred",
        ] {
            assert!(!host.base.join(path).exists(), "{path}");
        }
        assert!(!fs::read_to_string(&host.file)?.contains("forge.cred"));
        Ok(())
    }

    #[test]
    fn a_host_file_way_back_can_be_repaired_and_staged_again() -> Result<()> {
        let f = Fixture::new(SEAT_DIRS)?;
        let layout = crate::hub::contracts()?;
        let adaptor = f.table("seat-claude", "#!/bin/sh\nexit 0\n", "")?;
        f.stage(&layout, &adaptor, true)?;
        let file = f.home.path.join("host.toml");
        let first = fs::read_to_string(&file)?;
        let replacement = f.table("seat-claude", "#!/bin/sh\nexit 1\n", "replace=true\n")?;
        f.stage(&layout, &replacement, true)?;
        let second = fs::read_to_string(&file)?;
        let recorded = f.home.path.join(".host-recorded");
        assert_eq!(fs::read_to_string(&recorded)?, second);
        assert!(!second.contains("next ="), "{second}");

        // Play a way back that puts the old host file there without its generation.
        put(&file, &first, 0o600)?;
        let why = f
            .home
            .open()
            .err()
            .context("drift was accepted")?
            .to_string();
        assert!(why.contains("unexplained host file drift"), "{why}");
        let mut repair = Host::repair_at(f.home.path.clone(), true)?;
        crate::MESSAGES.set(Some(vec![]));
        repair.show_host_file()?;
        assert_eq!(
            crate::MESSAGES.take().unwrap().last().unwrap(),
            "host file drift: use --accept REASON or --restore REASON"
        );
        repair.repair_host_file(HostRepair::Restore, "restore the recorded stage")?;
        crate::MESSAGES.set(Some(vec![]));
        repair.show_host_file()?;
        assert_eq!(
            crate::MESSAGES.take().unwrap().last().unwrap(),
            "host file matches its generation"
        );
        drop(repair);
        assert_eq!(fs::read_to_string(&file)?, second);
        f.home.open()?;
        f.stage(&layout, "[bridge.tuning]\nquiet_beats=4\n", true)?;

        let journal = f.home.path.join(".host-generation");
        let before = fs::read_to_string(&journal)?;
        put(&file, "not = [\n", 0o600)?;
        let mut repair = Host::repair_at(f.home.path.clone(), true)?;
        assert!(
            repair
                .repair_host_file(HostRepair::Accept, "accept malformed input")
                .is_err()
        );
        assert_eq!(fs::read_to_string(&journal)?, before);
        repair.repair_host_file(HostRepair::Restore, "restore valid recorded input")?;
        drop(repair);
        f.home.open()?;

        let current = fs::read_to_string(&file)? + "# Reviewed by the operator.\n";
        put(&file, &current, 0o600)?;
        let mut repair = Host::repair_at(f.home.path.clone(), true)?;
        repair.repair_host_file(HostRepair::Accept, "keep the reviewed comment")?;
        crate::MESSAGES.set(Some(vec![]));
        repair.show_host_file()?;
        assert_eq!(
            crate::MESSAGES.take().unwrap().last().unwrap(),
            "host file matches its generation"
        );
        drop(repair);
        assert_eq!(fs::read_to_string(&recorded)?, current);
        assert_eq!(fs::read_to_string(&journal)?, digest(current.as_bytes()));
        f.home.open()?;
        f.stage(&layout, "[bridge.tuning]\nquiet_beats=5\n", true)
    }

    #[test]
    fn neither_home_takes_what_belongs_to_the_other() -> Result<()> {
        let (build, seat) = (Fixture::new(BUILD_DIRS)?, Fixture::new(SEAT_DIRS)?);
        let layout = crate::hub::workers(true)?;
        let code = "#!/bin/sh\nexit 0\n";
        for unit in [
            "bridge.one",
            "roles",
            "seat-claude",
            "deploy",
            "rules",
            "release",
        ] {
            let table = build.table(unit, code, "")? + "[tree]\nclone_url='https://e/{repo}'\n";
            build.refused(&layout, &table, "not belong in the home of the build role")?;
        }
        let tools = build.tools()?;
        for more in [
            "[limits]\nadaptor_seconds=600\n",
            "[bridge.tuning]\nquiet_beats=3\n",
            "[worker]\nuser='w'\nfile='/w'\napi='a'\nmain='m'\nwrites=[]\nreads=[]\n",
            "[landing]\npath='/p'\nsha256='0'\n",
            "[skills.a]\npath='/p'\nsha256='0'\n",
            "[tree]\nclone_url='https://e/{repo}'\nshared_places=true\n",
        ] {
            build.refused(&layout, &format!("{tools}{more}"), "do not belong")?;
        }
        build.refused(
            &layout,
            &(tools.clone() + &build.shared()?),
            "together with",
        )?;
        // The workers need their commands, and one identity is not another's.
        let workers = build.workers("", "")?;
        build.refused(&layout, &workers, "missing worker command cap")?;
        let other = workers.replace("builder.one", "builder.two");
        build.refused(&layout, &(tools.clone() + &other), "role does not match")?;
        assert!(!build.home.path.join("host.toml").exists());

        for role in ["builder.one", "tester.one"] {
            let table = seat.table(role, code, "includes=['hgl-ai#3193']\n")?;
            seat.refused(&layout, &table, "belongs in the home of the build role")?;
        }
        // Not the command alone either: only the hub's login has the operator's key.
        let table = seat.table("release", code, "")?;
        seat.refused(&layout, &table, "need host-specific issuance")?;
        assert!(!seat.home.path.join("host.toml").exists());
        let shared = seat.tools()? + &seat.shared()?;
        seat.refused(&layout, &shared, "are for the home of the build role")?;
        let own = seat.tools()? + "[build_home]\ntools=['jq']\n";
        seat.refused(&layout, &own, "are for the home of the build role")?;

        // A staged home does not change its role.
        build.stage(&layout, &(tools + &workers), true)?;
        let home = &build.home.path;
        for app in WORKERS {
            fs::remove_dir(home.join(format!("queue-{app}")))?;
        }
        for dir in ["logins", "queue-bridge"] {
            files::directory(&home.join(dir), true)?;
        }
        let e = build.home.open().err().context("another role")?;
        assert!(e.to_string().contains("another role"), "{e}");
        Ok(())
    }

    #[test]
    fn staging_starts_no_worker_and_replaces_only_a_stopped_one() -> Result<()> {
        let f = Fixture::new(BUILD_DIRS)?;
        let layout = crate::hub::workers(true)?;
        let ready = f.home.path.join("queue-tester/ready");
        // As the start script of the bootstrap does.
        let start = |app: &str| -> Result<bool> {
            let queue = f.home.path.join(format!("queue-{app}"));
            let takes = queue.metadata()?.mode() & 0o777 == 0o700;
            if takes {
                put(&queue.join("ready"), "", 0o600)?;
            }
            Ok(takes)
        };
        let first = f.tools()? + &f.workers("", "")?;
        put(&ready, "", 0o600)?;
        f.refused(&layout, &first, "queue-tester holds a request")?;
        assert!(!f.home.path.join("bin/tester").exists());
        fs::remove_file(&ready)?;
        f.stage(&layout, &first, false)?;
        // The same table does not disturb a tester that was started since.
        put(&ready, "", 0o600)?;
        f.stage(&layout, &first, false)?;
        fs::remove_file(&ready)?;

        // A newer build comes with its contracts. The older tree stays, so a
        // cut-off replacement leaves each settings file with the tree it names.
        put(&f.contracts.join("common/a.json"), "{\"v\":2}\n", 0o644)?;
        let next = f.workers("exit 0\n", "replace=true\n")?;
        f.refused(&layout, &f.workers("exit 0\n", "")?, "say replace = true")?;
        // No start comes after the look at a service.
        let look = |_: &Host, app: &str| {
            assert!(!start(app).unwrap(), "{app}");
            false
        };
        let e = f.stage_by(&layout, &next, look).unwrap_err().to_string();
        assert!(
            e.contains("builder is not seen stopped") && e.contains("queue-builder"),
            "{e}"
        );
        // A request that goes before that look: its queue was never held. The refused stage
        // above holds none any more.
        assert!(start("tester")?);
        let before = f.state()?;
        let look = |_: &Host, app: &str| {
            if app == "tester" {
                fs::remove_file(&ready).unwrap();
            }
            true
        };
        let e = f.stage_by(&layout, &next, look).unwrap_err().to_string();
        assert!(e.contains("queue-tester held a request"), "{e}");
        assert!(start("tester")?);
        assert!(f.state()?.keys().eq(before.keys()));
        fs::remove_file(&ready)?;

        INTERRUPT.set(Some("services/tester.toml"));
        let cut = f.stage(&layout, &next, true);
        INTERRUPT.set(None);
        assert!(cut.is_err());
        f.refused(&layout, &f.tools()?, "Repeat its stage first")?;
        for app in WORKERS {
            assert!(!start(app)?, "{app}");
        }
        f.stage(&layout, &next, true)?;
        let state = f.state()?;
        f.stage(&layout, &next, false)?;
        assert_eq!(f.state()?, state);
        assert_eq!(fs::read_dir(f.home.path.join("contracts"))?.count(), 2);
        for app in WORKERS {
            let file = fs::read_to_string(f.home.path.join(format!("services/{app}.toml")))?;
            assert!(
                file.contains(&tree_digest(&tree(&f.contracts, false)?)),
                "{file}"
            );
            f.launch(app, SYSTEM_PATH)?;
            assert!(start(app)?, "{app}");
        }
        Ok(())
    }

    #[test]
    fn the_scheduler_runs_from_either_mac_home_with_the_fleet_key() -> Result<()> {
        use single_user::tests::{Mac, login};
        let layout = crate::hub::contracts()?;
        let code = r#"#!/bin/sh
set -eu
[ "$*" = serve ]
[ "$HGL_AI_HOST_FILE" = "$HOME/services/scheduler.toml" ]
echo serving
"#;
        for dirs in [SEAT_DIRS, SINGLE_DIRS] {
            let f = Fixture::new(dirs)?;
            let home = &f.home.path;
            let key = home.join("credentials/scheduler.cred");
            let table = f.table("scheduler", code, "")?;
            let named = f.table("scheduler.one", code, "")?;
            f.refused(&layout, &named, "role does not match")?;
            put(&key, &Credential::generate("bridge.one")?.render(), 0o600)?;
            f.refused(&layout, &table, "wrong credential")?;
            put(&key, &Credential::generate("scheduler")?.render(), 0o600)?;
            let queue = home.join("queue-scheduler");
            if dirs == SEAT_DIRS {
                put(&queue.join("ready"), "", 0o600)?;
                f.refused(&layout, &table, "would start it")?;
                assert!(!home.join("bin/scheduler").exists());
                fs::remove_file(queue.join("ready"))?;
            }
            f.stage(&layout, &table, false)?;
            let state = f.state()?;
            f.stage(&layout, &table, false)?;
            assert_eq!(state, f.state()?);
            let file = fs::read_to_string(home.join("services/scheduler.toml"))?;
            let settings: toml::Value = toml::from_str(&file)?;
            let hub = &settings["scheduler"]["hub"];
            assert_eq!(hub["credential"].as_str(), key.to_str());
            assert_eq!(hub["url"].as_str(), Some("nats://127.0.0.1:0"));
            assert_eq!(f.launch("scheduler", SYSTEM_PATH)?, "serving\n");
            if dirs == SINGLE_DIRS {
                let person = home.parent().context("home")?;
                files::directory(&person.join("Library"), true)?;
                let mac = Mac::new(person);
                let host = f.home.open()?;
                let login = login(&host)?;
                let s = host.settings()?;
                login.apply(&mac, &host, &s, None)?;
                let rows = single_user::rows(&mac, &host, &s);
                assert!(rows.iter().any(|row| row.name == "scheduler LaunchAgent"
                    && row.level == hgl_ai_kit::Level::Ok
                    && row.detail.contains("running")));
                let plist =
                    person.join("Library/LaunchAgents/org.hgl-ai.v3.single.scheduler.plist");
                assert!(fs::read_to_string(&plist)?.contains("/bin/scheduler</string>"));
                #[cfg(target_os = "macos")]
                {
                    // Run the actual property list, including the private log opener.
                    let out = Command::new("/usr/bin/plutil")
                        .args(["-convert", "json", "-o", "-"])
                        .arg(&plist)
                        .output()?;
                    ensure!(out.status.success(), "invalid LaunchAgent");
                    let job: serde_json::Value = serde_json::from_slice(&out.stdout)?;
                    let args: Vec<String> =
                        serde_json::from_value(job["ProgramArguments"].clone())?;
                    ensure!(Command::new(&args[0]).args(&args[1..]).run()?.success());
                    assert_eq!(
                        fs::read_to_string(home.join("logs/scheduler.log"))?,
                        "serving\n"
                    );
                }
                drop(host);
                login.stop(&mac, &["scheduler"])?;
                assert!(!plist.exists());
            }
        }
        Ok(())
    }

    #[test]
    fn one_persons_stack_takes_the_bridge_and_both_workers() -> Result<()> {
        use single_user::tests::{Mac, login};
        let f = Fixture::new(SINGLE_DIRS)?;
        let layout = crate::hub::workers(true)?;
        let home = &f.home.path;
        assert_eq!(f.home.open()?.role, Role::Single);
        let tools = f.tools()?;
        for (more, why) in [
            (f.table("deploy", "x", "")?, "does not run on a single-user"),
            (f.table("rules", "x", "")?, "does not run on a single-user"),
            (
                "[landing]\npath='/p'\nsha256='0'\n".into(),
                "do not belong on a single-user Mac",
            ),
        ] {
            f.refused(&layout, &format!("{tools}{more}"), why)?;
        }
        assert!(!home.join("host.toml").exists());

        // The bridge alone needs no toolchain, and the workers do.
        let cargo = home.join("toolchain/bin/cargo");
        fs::remove_file(&cargo)?;
        let code = "#!/bin/sh\necho \"$PATH ${CARGO_HOME-none}\"\ncommand -v vendor\n\
                    command -v own || echo none\ncommand -v made\n";
        f.stage(&layout, &f.table("bridge.one", code, "")?, false)?;
        // A seat has the same tools at its sign-in, in doctor and in a turn of the bridge.
        for (dir, tool) in [
            (".cargo", "vendor"),
            ("cargo", "own"),
            ("toolchain", "made"),
        ] {
            fs::create_dir_all(home.join(dir).join("bin"))?;
            put(&home.join(dir).join("bin").join(tool), "#!/bin/sh\n", 0o755)?;
        }
        let host = f.home.open()?;
        let cmd = host.command(&host.settings()?, "bridge")?;
        drop(host);
        let path = cmd.env.iter().find(|(name, _)| name == "PATH");
        let path = &path.context("no PATH")?.1;
        assert!(cmd.env.iter().all(|(name, _)| name != "CARGO_HOME"));
        let at = home.display();
        assert_eq!(
            f.launch("bridge", SYSTEM_PATH)?,
            format!("{path} none\n{at}/.cargo/bin/vendor\nnone\n{at}/toolchain/bin/made\n")
        );
        let all = tools + &f.workers("", "")?;
        f.refused(&layout, &all, "no cargo in toolchain/bin")?;
        put(&cargo, "#!/bin/sh\n", 0o755)?;
        f.stage(&layout, &all, false)?;
        let state = f.state()?;
        f.stage(&layout, &all, false)?;
        assert_eq!(f.state()?, state);
        assert!(fs::read_to_string(home.join("host.toml"))?.contains("[bridge.hub]"));
        for app in single_user::CAP_USERS {
            f.launch(app, SYSTEM_PATH)?;
        }

        // Stage starts nothing. Apply does, and adds only the empty logs to the stack.
        let person = home.parent().context("home")?;
        files::directory(&person.join("Library"), true)?;
        let mac = Mac::new(person);
        let login = login(&f.home.open()?)?;
        let apply = || -> Result<()> {
            let host = f.home.open()?;
            login.apply(&mac, &host, &host.settings()?, None)
        };
        apply()?;
        let applied = f.state()?;
        let (logs, rest): (BTreeMap<_, _>, BTreeMap<_, _>) = applied
            .clone()
            .into_iter()
            .partition(|(path, _)| path.starts_with(home.join("logs")));
        assert_eq!(rest, state);
        let empty = |app: &str| logs[&home.join(format!("logs/{app}.log"))].1.is_empty();
        assert!(logs.len() == 3 && single_user::CAP_USERS.into_iter().all(empty));
        let state = applied;
        let agents = person.join("Library/LaunchAgents");
        assert_eq!(fs::read_dir(&agents)?.count(), 3);

        // A program is replaced once its service is stopped.
        let new = f.table("bridge.one", "#!/bin/sh\necho new\n", "replace=true\n")?;
        let replace = || f.stage_by(&layout, &new, |h, app| single_user::stopped(&mac, h, app));
        let e = replace().err().context("it runs")?.to_string();
        assert!(e.contains("install stop bridge --single-user"), "{e}");
        assert_eq!(f.state()?, state);
        login.stop(&mac, &["bridge"])?;
        replace()?;
        assert_eq!(fs::read_dir(&agents)?.count(), 2);
        apply()?;
        assert_eq!(fs::read_dir(&agents)?.count(), 3);

        // cap holds what all of them run, so none may be there while it is replaced.
        let new = f.table("cap", &format!("{CAP}# new\n"), "replace=true\n")?;
        let replace = || f.stage_by(&layout, &new, |h, app| single_user::stopped(&mac, h, app));
        for left in single_user::CAP_USERS {
            let state = f.state()?;
            let e = replace().err().context("one runs")?.to_string();
            assert!(e.contains(left) && e.contains("cap is replaced"), "{e}");
            assert_eq!(f.state()?, state);
            login.stop(&mac, &[left])?;
        }
        replace()?;
        apply()?;
        assert_eq!(fs::read_dir(&agents)?.count(), 3);
        Ok(())
    }

    /// The shell of a LaunchAgent, with this system's `stat`.
    #[test]
    fn a_service_writes_to_no_log_but_a_private_file_of_its_own() -> Result<()> {
        let script = if cfg!(target_os = "macos") {
            single_user::LOGGED.to_owned()
        } else {
            // There %h is the number of links, and %A the mode in letters.
            let look = "look() {\nform=$(echo \"$1\" | sed 's/%l/%h/; s/%Sp/%A/')\n\
                        stat -c \"$form\" \"${2:--}\"\n}\n";
            look.to_owned() + &single_user::LOGGED.replace("/usr/bin/stat -f", "look")
        };
        let dir = Home::new(SINGLE_DIRS)?;
        let (log, own) = (dir.path.join("logs/x.log"), dir.path.join("own"));
        let run = || -> Result<()> {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script.as_str(), "service"]).arg(&dir.path);
            // It runs in the stack, not in its logs.
            cmd.args([
                "x",
                "/bin/sh",
                "-c",
                "[ -d logs ] && echo out; echo err >&2",
            ]);
            // A refusal is no failure, or launchd would try again.
            ensure!(cmd.run()?.success(), "it failed");
            Ok(())
        };
        run()?;
        run()?;
        assert_eq!(fs::read_to_string(&log)?, "out\nerr\nout\nerr\n");
        assert_eq!(log.metadata()?.mode() & 0o777, 0o600);
        fs::remove_file(&log)?;

        std::os::unix::fs::symlink(&own, &log)?;
        run()?;
        assert!(!own.exists());
        put(&own, "mine", 0o600)?;
        run()?;
        fs::remove_file(&log)?;
        fs::hard_link(&own, &log)?;
        run()?;
        assert_eq!(fs::read_to_string(&own)?, "mine");
        fs::remove_file(&log)?;
        for mode in [0o644, 0o4600] {
            put(&log, "", 0o600)?;
            let kept = keeps(&log, mode)?;
            assert!(kept || mode > 0o777, "{mode:o}");
            if kept {
                run()?;
                assert_eq!(fs::read_to_string(&log)?, "", "{mode:o}");
            }
            fs::remove_file(&log)?;
        }

        // A directory in the place of `logs`, or of the stack, that is a link or not private.
        let (logs, kept) = (dir.path.join("logs"), dir.path.join("kept"));
        fs::rename(&logs, &kept)?;
        std::os::unix::fs::symlink(&kept, &logs)?;
        run()?;
        fs::remove_file(&logs)?;
        fs::rename(&kept, &logs)?;
        fs::set_permissions(&logs, fs::Permissions::from_mode(0o755))?;
        run()?;
        fs::set_permissions(&logs, fs::Permissions::from_mode(0o700))?;
        // A restore can leave out the empty directory that cap knows the stack by.
        let mark = dir.path.join(single_user::MARK);
        fs::remove_dir(&mark)?;
        run()?;
        files::directory(&mark, true)?;
        let moved = dir.path.with_extension("moved");
        fs::rename(&dir.path, &moved)?;
        std::os::unix::fs::symlink(&moved, &dir.path)?;
        run()?;
        fs::remove_file(&dir.path)?;
        fs::rename(&moved, &dir.path)?;
        assert_eq!(fs::read_dir(&logs)?.count(), 0);
        run()?;
        assert_eq!(fs::read_to_string(&log)?, "out\nerr\n");
        Ok(())
    }

    const AGENT: &str = "#!/bin/sh\n[ \"$*\" = agent ] && \
                         [ \"$HGL_AI_HOST_FILE\" = \"$HOME/services/deploy.toml\" ]\n";

    /// A home with the key that the hub issued for the agent of host `one`.
    fn agent_home() -> Result<Fixture> {
        let f = Fixture::new(SEAT_DIRS)?;
        for role in ["deploy-agent.one", "deploy"] {
            let key = Credential::generate("deploy")?.render();
            let file = f.home.path.join(format!("credentials/{role}.cred"));
            put(&file, &format!("# issued by A for {role}\n{key}"), 0o600)?;
        }
        Ok(f)
    }

    /// The program table of `role`, with the places that root makes for its two units.
    fn agent_table(f: &Fixture, role: &str, code: &str, replace: &str) -> Result<String> {
        let platform = platform();
        let key = nkeys::KeyPair::new_user().public_key();
        let at = format!("program.'{role}'.settings");
        let lock = f.home.path.join("work/agent.lock");
        let mut more = format!(
            "{replace}[{at}]\nrepo='example'\n[{at}.keys]\ninstall=['{key}']\n\
             [{at}.agent]\nplatform='{platform}'\nlock='{}'\nreboot='/fixture/reboot'\n",
            lock.display()
        );
        let mut archive = format!("[manifests.{}]\n", "a".repeat(40));
        for unit in ["bridge", "deploy"] {
            let dir = units(&f.home.path)?.join(unit);
            let (dir, service) = (dir.display(), unit == "bridge");
            more += &format!(
                "[{at}.agent.units.{unit}]\nhelper='{dir}/hgl-ai-deploy'\nstage='{dir}/stage'\n\
                 binary='{dir}/bin/{unit}'\nartifact='bin/{unit}'\nservice={service}\n"
            );
            let text = format!("name='{unit}'\njob='x'\nplatforms=['{platform}']\n");
            let manifest = f.home.dir.path().join(format!("archived-{unit}"));
            put(&manifest, &text, 0o600)?;
            archive += &format!(
                "'{unit}/unit.toml'={{path='{}',sha256='{}'}}\n",
                manifest.display(),
                digest(text.as_bytes())
            );
        }
        f.table(role, code, &(more + &archive))
    }

    #[test]
    fn a_seat_home_takes_the_agent_of_its_own_host_and_no_other_part_of_deploy() -> Result<()> {
        let f = agent_home()?;
        let layout = crate::hub::workers(true)?;
        let table = agent_table(&f, "deploy-agent.one", AGENT, "")?;
        f.refused(
            &layout,
            &table.replace(&format!("manifests.{}", "a".repeat(40)), "manifests.bad"),
            "invalid manifest version",
        )?;
        f.refused(
            &layout,
            &format!("{table}\n[limits]\nprogram_mib=0\n"),
            "limits.program_mib",
        )?;
        for role in ["deploy", "deploy-agent", "deploy-agent.two"] {
            let other = table.replace("deploy-agent.one", role);
            f.refused(
                &layout,
                &other,
                "runs the agent of deploy and not its service",
            )?;
        }
        let signer = table.replace("repo='example'", "repo='example'\nsigner='/fixture/signer'");
        f.refused(&layout, &signer, "agent cannot sign")?;
        // Another key of deploy has the same identity, and is not this agent's.
        let creds = f.home.path.join("credentials");
        let own = creds.join("deploy-agent.one.cred");
        let kept = fs::read_to_string(&own)?;
        let service = fs::read_to_string(creds.join("deploy.cred"))?;
        put(&own, &service, 0o600)?;
        f.refused(&layout, &table, "issued for deploy-agent.one")?;
        fs::remove_file(&own)?;
        assert!(f.stage(&layout, &table, true).is_err());
        put(&own, &kept, 0o600)?;
        assert!(!f.home.path.join("bin/deploy").exists());

        // The build home of the same Mac has none.
        let build = Fixture::new(BUILD_DIRS)?;
        let table = agent_table(&build, "deploy-agent.one", AGENT, "")?;
        let why = "not belong in the home of the build role";
        build.refused(&layout, &table, why)
    }

    #[test]
    fn staging_the_agent_starts_nothing_and_root_takes_it_over_once() -> Result<()> {
        let f = agent_home()?;
        let layout = crate::hub::workers(true)?;
        let home = &f.home.path;
        let first = agent_table(&f, "deploy-agent.one", AGENT, "")?;
        let ready = home.join("queue-deploy/ready");
        put(&ready, "", 0o600)?;
        f.refused(&layout, &first, "queue-deploy holds a request")?;
        for file in ["bin/deploy", "services/bin/deploy", "services/deploy.toml"] {
            assert!(!home.join(file).exists(), "{file}");
        }
        fs::remove_file(&ready)?;
        // Nor does the bridge start, if both come in one stage.
        let ready = home.join("queue-bridge/ready");
        put(&ready, "", 0o600)?;
        let both = f.table("bridge.one", "#!/bin/sh\nexit 0\n", "")? + &first;
        f.refused(&layout, &both, "queue-bridge holds a request")?;
        for file in ["bin/bridge", "bin/deploy", "host.toml"] {
            assert!(!home.join(file).exists(), "{file}");
        }
        fs::remove_file(&ready)?;

        f.stage(&layout, &first, false)?;
        let state = f.state()?;
        f.stage(&layout, &first, false)?;
        assert_eq!(f.state()?, state);
        for queue in ["queue-bridge", "queue-deploy"] {
            assert_eq!(fs::read_dir(home.join(queue))?.count(), 0, "{queue}");
        }
        // The bootstrap's job calls this without arguments.
        f.launch("deploy", SYSTEM_PATH)?;
        assert!(!home.join("bin/deploy-agent").exists());
        let file = fs::read_to_string(home.join("services/deploy.toml"))?;
        let cfg: toml::Table = toml::from_str(&file)?;
        let set = |key: &str| cfg["deploy"][key].as_str().unwrap().to_owned();
        let key = home.join("credentials/deploy-agent.one.cred");
        assert_eq!(set("credential"), key.display().to_string());
        assert_eq!(set("host"), "one");
        assert!(cfg["deploy"].get("signer").is_none());
        // No path to the bridge's key, and no seed.
        assert!(
            !file.contains("bridge.one") && !file.contains("seed"),
            "{file}"
        );

        let next = agent_table(
            &f,
            "deploy-agent.one",
            &format!("{AGENT}exit 0\n"),
            "replace=true\n",
        )?;
        let e = f.stage(&layout, &next, false).unwrap_err().to_string();
        assert!(
            e.contains("empty queue-deploy") && e.contains("org.hgl-ai.v3.deploy"),
            "{e}"
        );
        assert_eq!(f.state()?, state);
        // Between its files the new program has the old settings. Root gets no such pair.
        INTERRUPT.set(Some("services/deploy.toml"));
        let cut = f.stage(&layout, &next, true);
        INTERRUPT.set(None);
        assert!(cut.is_err());
        let whole = || {
            let host = f.home.open()?;
            host.whole(&host.settings()?)
        };
        let e = whole().unwrap_err().to_string();
        assert!(e.contains("a replacement was interrupted"), "{e}");
        f.stage(&layout, &next, true)?;
        whole()?;
        // Once root has it, only a roll replaces the program.
        fs::create_dir_all(units(home)?.join("deploy"))?;
        let state = f.state()?;
        let last = agent_table(
            &f,
            "deploy-agent.one",
            &format!("{AGENT}exit 1\n"),
            "replace=true\n",
        )?;
        f.refused(&layout, &last, "runs from its protected directory")?;
        // Settings alone may change, but for what root's guard and helpers rest on.
        for (from, to, why) in [
            ("work/agent.lock", "work/other.lock", "agent.lock stays"),
            ("/deploy/stage", "/deploy/other", "agent.units.deploy.stage"),
        ] {
            assert!(next.contains(from));
            f.refused(&layout, &next.replace(from, to), why)?;
        }
        // Nor does a service come or go: root made no helper and no right for another one.
        let at = "[program.'deploy-agent.one'.settings.agent.units.";
        let (head, rest) = next.split_once(&format!("{at}bridge]")).unwrap();
        let (bridge, rest) = rest.split_once(at).unwrap();
        let builder = bridge.replace("bridge", "builder");
        for text in [
            format!("{head}{at}{rest}"),
            format!("{head}{at}bridge]{bridge}{at}builder]{builder}{at}{rest}"),
        ] {
            f.refused(&layout, &text, "agent.units stays")?;
        }
        assert_eq!(f.state()?, state);
        let other = next.replace("/fixture/reboot", "/fixture/other");
        f.stage(&layout, &other, false)?;
        let file = fs::read_to_string(home.join("services/deploy.toml"))?;
        assert!(file.contains("/fixture/other"), "{file}");
        Ok(())
    }

    /// hgl-ai#7292. The printed step takes what the login starts, and a stage replaces that until
    /// the launchers are there.
    #[test]
    fn a_command_that_root_gave_a_place_is_the_logins_until_its_launchers_are_there() -> Result<()>
    {
        let f = agent_home()?;
        let layout = crate::hub::workers(true)?;
        let program =
            |text: &str, more: &str| f.table("checks", &format!("#!/bin/sh\n{text}\n"), more);
        f.stage(&layout, &program("exit 1", "")?, true)?;
        let agent = agent_table(&f, "deploy-agent.one", AGENT, "")?;
        let dir = units(&f.home.path)?;
        let at = "[program.'deploy-agent.one'.settings.agent.units.";
        let (head, rest) = agent.split_once(&format!("{at}bridge]")).unwrap();
        let (_, rest) = rest.split_once(at).unwrap();
        let place = dir.join("checks");
        let place = place.display();
        let reboot = dir.join("deploy/hgl-ai-reboot");
        let agent = format!(
            "{head}{at}checks]\nhelper='{place}/hgl-ai-deploy'\nstage='{place}/stage'\n\
             binary='{place}/bin/checks'\nartifact='x'\nservice=false\n{at}{rest}"
        )
        .replace("/fixture/reboot", reboot.to_str().unwrap());
        f.stage(&layout, &agent, true)?;

        let release = "0a".repeat(20) + ".20261218-161000-2b3c4d";
        let sha = digest(b"helper");
        let plan = format!(
            "git_dir='/opt/git/bin'\ndeploy='{release}'\n[commands]\nchecks='{release}'\n\
             [helper]\npath='/srv/helper'\nsha256='{sha}'\n[reboot]\npath='/srv/reboot'\nsha256='{sha}'\n"
        );
        let print = |plan: &str| crate::mac_pairs::script(&f.home.open()?, &toml::from_str(plan)?);
        let held = |code: &str| {
            let sha = digest(format!("#!/bin/sh\n{code}\n").as_bytes());
            format!("checks) sha={sha} release={release} held='bin/checks ")
        };
        let script = print(&plan)?;
        assert!(script.contains(&held("exit 1")), "{script}");
        let other = plan.replace("checks=", "tree=");
        let e = print(&other).unwrap_err().to_string();
        assert!(e.contains("stage tree here first"), "{e}");

        // Root has made the places. What the agent rolls there is not what the login starts.
        for name in ["checks", "deploy"] {
            fs::create_dir_all(dir.join(name).join("bin"))?;
        }
        f.stage(&layout, &program("exit 2", "replace=true\n")?, true)?;
        assert!(print(&plan)?.contains(&held("exit 2")));

        let program_there = dir.join("checks/bin/checks");
        put(&program_there, "#!/bin/sh\nexit 3\n", 0o755)?;
        let mut host = f.home.open()?;
        let copies = host.settings()?.copies(&host, "checks");
        let launcher = format!(
            "#!/bin/sh\n# Written by hgl-ai install pair\nset -eu\nexec {} \"$@\"\n",
            crate::sys::shell_quote(program_there.to_str().unwrap())
        );
        host.put_launchers(&copies[..1], &launcher)?;
        drop(host);
        let e = print(&plan).unwrap_err().to_string();
        assert!(e.contains("First: install pair checks"), "{e}");
        f.home.open()?.put_launchers(&copies, &launcher)?;
        // For the way back, which may come after a roll.
        assert!(print(&plan)?.contains(&held("exit 3")));
        let next = program("exit 4", "replace=true\n")?;
        f.refused(&layout, &next, "checks runs from its place")
    }

    /// Its program is in no directory of a unit or of the base.
    #[test]
    fn a_stage_does_not_take_the_front_command_from_its_place() -> Result<()> {
        let f = Fixture::new(SEAT_DIRS)?;
        let layout = crate::hub::workers(true)?;
        let program = |code: &str, more: &str| f.table("cli", code, more);
        f.stage(&layout, &program("#!/bin/sh\nexit 1\n", "")?, true)?;
        let launcher = "#!/bin/sh\n# Written by hgl-ai install pair\nset -eu\nexec /x/cli \"$@\"\n";
        let mut host = f.home.open()?;
        let copies = host.settings()?.copies(&host, "cli");
        assert_eq!(copies, [host.commands().join("bin/hgl-ai")]);
        host.put_launchers(&copies, launcher)?;
        drop(host);
        let state = f.state()?;
        let next = program("#!/bin/sh\nexit 2\n", "replace=true\n")?;
        f.refused(&layout, &next, "cli runs from its place")?;
        assert_eq!(f.state()?, state);
        // The launcher itself is no other program.
        f.stage(&layout, &program(launcher, "replace=true\n")?, true)
    }

    // Before root has made a directory, with the services in two homes and no signer here.
    #[test]
    fn the_agent_table_of_deploy_setup_passes_the_stage_of_a_mac() -> Result<()> {
        use crate::client::deploy_setup::{Given, render};
        let f = agent_home()?;
        let layout = crate::hub::workers(true)?;
        let home = &f.home.path;
        f.stage(
            &layout,
            &f.table("bridge.one", "#!/bin/sh\nexit 0\n", "")?,
            true,
        )?;

        let beside = |name: &str| home.with_file_name(name);
        let release = beside("release/units/deploy");
        fs::create_dir_all(release.join("bin"))?;
        let platforms = format!("platforms=['{}']", platform());
        let manifest = format!("name='deploy'\njob='x'\n{platforms}\ncommands=['deploy']\n");
        put(&release.join("unit.toml"), &manifest, 0o644)?;
        put(&release.join("bin/hgl-ai-deploy"), AGENT, 0o755)?;
        let sha = digest(b"x");
        let part = format!(
            "[build]\nuser='_build'\nuid={}\nhome='{}'\n[build.programs]\nbuilder='{sha}'\ntester='{sha}'\n",
            unsafe { libc::geteuid() } + 1,
            beside("build").display()
        );
        put(&beside("build.toml"), &part, 0o644)?;
        let print = |args: &[&str]| -> Result<String> {
            let host = f.home.open()?;
            let machine = identity("uname", "-n")?;
            render(&host, &host.settings()?, &machine, &Given::read(args)?)
        };
        let (root, build) = (beside("release"), beside("build.toml"));
        let key = nkeys::KeyPair::new_user().public_key();
        let root = ["--root", root.to_str().unwrap()];
        let first = [
            &["--repo", "example", "--key", &key][..],
            &["--build", build.to_str().unwrap()],
            &root,
        ]
        .concat();
        let table = print(&first)?;
        assert!(
            !units(home)?.exists() && !table.contains("signer"),
            "{table}"
        );
        let stage = |table: &str| {
            f.home
                .open()?
                .stage_on(&layout, toml::from_str(table)?, |_, _| false)
        };
        stage(&table)?;
        f.launch("deploy", SYSTEM_PATH)?;
        let host = f.home.open()?;
        let file = fs::read_to_string(home.join("services/deploy.toml"))?;
        let (_, services) = crate::mac_pairs::places(&host, &toml::from_str(&file)?)?;
        assert_eq!(services, ["bridge", "builder", "tester"]);
        host.check_manifests(&host.settings()?)?;
        drop(host);

        // Again, also once root has its directories.
        let state = f.state()?;
        stage(&print(&root)?)?;
        fs::create_dir_all(units(home)?.join("deploy"))?;
        stage(&print(&root)?)?;
        assert_eq!(f.state()?, state);
        Ok(())
    }

    /// launchd with one answer for the bridge's job.
    struct Launchd(Output);
    impl System for Launchd {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            assert_eq!(
                cmd.line(),
                "/bin/launchctl print system/org.hgl-ai.v3.bridge"
            );
            Ok(self.0.clone())
        }
    }

    #[test]
    fn the_bridge_of_a_seat_home_is_replaced_only_where_its_job_is_stopped() -> Result<()> {
        let f = Fixture::new(SEAT_DIRS)?;
        let layout = crate::hub::workers(true)?;
        let (old, new) = ("#!/bin/sh\necho old\n", "#!/bin/sh\necho new\n");
        let stage = |code: &str, says: &Output| -> Result<()> {
            let table = f.table("bridge.one", code, "replace=true\n")?;
            let launchd = Launchd(says.clone());
            f.stage_by(&layout, &table, |host, app| stopped(&launchd, host, app))
        };
        let parent = f.home.path.parent().context("parent")?.display();
        let user = identity("id", "-un")?;
        let job = |state: &str| {
            Output::success(format!(
                "system/org.hgl-ai.v3.bridge = {{\n\tstate = {state}\n\tprogram = \
                 {parent}/launch-bridge\n\tusername = {user}\n}}\n"
            ))
        };
        let (dormant, running) = (job("not running"), job("running\n\tpid = 41"));
        let program = || fs::read_to_string(f.home.path.join("services/bin/bridge"));
        // The first stage replaces nothing, so nothing has to be stopped.
        stage(old, &Output::failure(1, ""))?;
        assert_eq!(program()?, old);

        let ready = f.home.path.join("queue-bridge/ready");
        for (what, asked, says) in [
            ("it runs", true, running.clone()),
            ("it runs on after its request went", false, running),
            ("launchd is about to start it", true, dormant.clone()),
            ("launchd gives no answer", false, Output::failure(1, "")),
            ("launchd says nothing of it", false, Output::success("")),
        ] {
            if asked {
                put(&ready, "", 0o600)?;
            }
            let before = f.state()?;
            let e = stage(new, &says).err().context(what)?.to_string();
            assert!(e.contains("bridge is not seen stopped"), "{what}: {e}");
            assert!(
                e.contains("empty queue-bridge and stop the launchd job org.hgl-ai.v3.bridge")
                    && !e.contains("systemctl"),
                "{what}: {e}"
            );
            assert_eq!(f.state()?, before, "{what}");
            if asked {
                fs::remove_file(&ready)?;
            }
        }
        stage(new, &dormant)?;
        assert_eq!(program()?, new);
        // Nor does a job run that launchd does not know.
        stage(old, &Output::failure(113, ""))?;
        assert_eq!(program()?, old);
        Ok(())
    }

    #[test]
    fn tester_launcher_makes_the_scratch_disk_and_never_stops_on_failure() -> Result<()> {
        let dir = hgl_ai_kit::testing::hub_process::OwnedDir::new("scratch-disk")?;
        let root = dir.path().canonicalize()?;
        let bin = root.join("bin");
        let state = root.join("state");
        let vols = root.join("Volumes");
        let target = vols.join("hgl-scratch");
        let df_stub = r#"#!/bin/sh
set -eu
state=${0%/bin/*}/state
[ "$1" = -P ] && [ "$#" = 2 ]
if [ -f "$state/mounted" ]; then
    dev=$(awk 'NR == 1 { print $1 }' "$state/mounted")
    mp=$(awk 'NR == 1 { sub(/^[^ ]+ /, ""); print }' "$state/mounted")
    if [ "$mp" = "$2" ]; then
        printf 'Filesystem 512-blocks Used Available Capacity Mounted on\n'
        printf '%s 67108864 1234 67096519 1%% %s\n' "$dev" "$2"
        exit 0
    fi
fi
printf 'Filesystem 512-blocks Used Available Capacity Mounted on\n'
printf '/dev/disk3s1s1 965595304 21474832 412345678 5%% /\n'
"#;
        let hdiutil_stub = r#"#!/bin/sh
set -eu
state=${0%/bin/*}/state
printf 'hdiutil %s\n' "$*" >> "$state/calls"
case "$1" in
attach)
    if [ -e "$state/hdiutil_fail" ]; then exit 1; fi
    if [ -e "$state/attach_orphan" ]; then
        printf '/dev/disk9 (disk image)\n' > "$state/extra_disk"
    fi
    if [ -f "$state/hdiutil_out" ]; then
        cat "$state/hdiutil_out"
    else
        printf '/dev/disk9          \n'
    fi ;;
detach)
    if [ -e "$state/detach_first_fail" ] && [ "$2" != -force ]; then exit 1; fi
    rm -f "$state/extra_disk"
    if [ ! -e "$state/keep_foreign_mount" ]; then
        rm -f "$state/mounted"
    fi ;;
*) exit 1 ;;
esac
"#;
        let diskutil_stub = r#"#!/bin/sh
set -eu
state=${0%/bin/*}/state
vols=${0%/bin/*}/Volumes
case "$1" in
list)
    if [ -e "$state/diskutil_list_fail" ]; then exit 1; fi
    printf '/dev/disk0 (internal, physical):\n'
    if [ -f "$state/preexisting_disk" ]; then
        cat "$state/preexisting_disk"
    fi
    if [ -f "$state/extra_disk" ]; then
        cat "$state/extra_disk"
    fi ;;
info)
    case "$2" in
    /dev/disk10s1)
        printf '   Device Identifier:         disk10s1\n'
        printf '   APFS Container:            disk10\n'
        if [ ! -e "$state/container_only_store" ]; then
            printf '   APFS Physical Store:       disk9s1\n'
        fi ;;
    /dev/disk10)
        printf '   Device Identifier:         disk10\n'
        printf '   APFS Physical Store:       disk9s1\n' ;;
    /dev/disk4s1)
        printf '   Device Identifier:         disk4s1\n'
        printf '   APFS Container:            disk4\n'
        printf '   APFS Physical Store:       disk0s2\n' ;;
    /dev/disk9)
        printf '   Device Identifier:         disk9\n'
        printf '   Whole:                     Yes\n'
        printf '   Protocol:                  Disk Image\n'
        printf '   Disk Size:                 34.4 GB (34359738368 Bytes)\n'
        if [ ! -e "$state/omit_mounted" ]; then
            printf '   Mounted:                   Not applicable (no file system)\n'
        fi ;;
    /dev/disk7|/dev/disk8)
        printf '   Device Identifier:         %s\n' "${2#/dev/}"
        printf '   Whole:                     Yes\n'
        printf '   Protocol:                  Disk Image\n'
        printf '   Disk Size:                 34.4 GB (34359738368 Bytes)\n'
        printf '   Mounted:                   No\n' ;;
    *) exit 1 ;;
    esac ;;
apfs)
    [ "$2" = list ]
    printf 'APFS Containers (1 found)\n'
    printf '+-- Container disk10\n'
    printf '    APFS Physical Store Disk:   disk9s1\n'
    printf '    APFS Volume Disk (Role):   disk10s1 (No specific role)\n' ;;
erasevolume)
    printf 'diskutil %s\n' "$*" >> "$state/calls"
    [ "$2" = APFS ] && [ "$#" = 4 ]
    if [ -e "$state/diskutil_fail" ]; then exit 1; fi
    if [ -e "$state/diskutil_nomount" ]; then
        echo 'Mounted elsewhere'
        exit 0
    fi
    if [ -e "$state/race_foreign" ]; then
        mkdir -m 755 "$vols/$3"
        printf '/dev/disk4s1 %s\n' "$vols/$3" > "$state/mounted"
        echo 'Formatting disk10s1 as APFS with name' "$3"
        exit 0
    fi
    if [ -d "$vols/$3" ]; then
        echo 'Formatting disk10s1 as APFS with name' "$3"
        exit 0
    fi
    mkdir -m 755 "$vols/$3"
    printf '/dev/disk10s1 %s\n' "$vols/$3" > "$state/mounted"
    echo 'Formatting disk10s1 as APFS with name' "$3" ;;
unmount)
    printf 'diskutil %s\n' "$*" >> "$state/calls"
    [ "$#" = 2 ] ;;
mount)
    printf 'diskutil %s\n' "$*" >> "$state/calls"
    [ "$2" = -mountPoint ] && [ "$#" = 4 ]
    printf '%s %s\n' "$4" "$3" > "$state/mounted" ;;
*) exit 1 ;;
esac
"#;
        let chmod_stub = r#"#!/bin/sh
set -eu
state=${0%/bin/*}/state
if [ -e "$state/chmod_fail" ]; then exit 1; fi
if [ -x /bin/chmod ]; then exec /bin/chmod "$@"; fi
exec /usr/bin/chmod "$@"
"#;
        let rmdir_stub = r#"#!/bin/sh
set -eu
state=${0%/bin/*}/state
if [ -e "$state/rmdir_fail" ]; then exit 1; fi
if [ -x /bin/rmdir ]; then exec /bin/rmdir "$@"; fi
exec /usr/bin/rmdir "$@"
"#;
        let setup = r#"cd "$1"
umask 022
mkdir bin state Volumes
printf %s "$2" > bin/df
printf %s "$3" > bin/hdiutil
printf %s "$4" > bin/diskutil
printf %s "$5" > bin/chmod
printf %s "$6" > bin/rmdir
chmod 755 bin/df bin/hdiutil bin/diskutil bin/chmod bin/rmdir
"#;
        let made = Command::new("/bin/sh")
            .args(["-euc", setup, "setup"])
            .arg(&root)
            .args([df_stub, hdiutil_stub, diskutil_stub, chmod_stub, rmdir_stub])
            .run()?;
        assert!(made.success());

        let target_str = target.to_str().context("target")?;
        let step = render_scratch_disk(target_str, "hgl-scratch", 32 << 21, 32 << 30);
        let script = format!(
            "set -eu\nexport PATH={}:{SYSTEM_PATH}\n{step}echo started\n",
            shell_quote(bin.to_str().context("bin")?)
        );
        let run = || -> Result<(String, String, Vec<String>)> {
            let _ = fs::remove_file(state.join("calls"));
            let out = Command::new("/bin/sh")
                .env_clear()
                .args(["-c", &script])
                .output()?;
            ensure!(out.status.success(), "launcher stopped the tester");
            let stdout = String::from_utf8(out.stdout)?;
            let stderr = String::from_utf8(out.stderr)?;
            let calls = fs::read_to_string(state.join("calls")).unwrap_or_default();
            let calls = calls.lines().map(str::to_owned).collect();
            Ok((stdout, stderr, calls))
        };

        // 1. Nothing mounted: creates the APFS disk in memory with mode 700.
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert_eq!(stderr, "");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
            ]
        );
        assert_eq!(target.metadata()?.mode() & 0o777, 0o700);

        // 2. Already mounted: does nothing.
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert_eq!(stderr, "");
        assert!(calls.is_empty(), "{calls:?}");

        // 3. Stale empty unmounted directory: removed and replaced with a mounted RAM disk.
        fs::remove_file(state.join("mounted"))?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert_eq!(stderr, "");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
            ]
        );
        assert_eq!(target.metadata()?.mode() & 0o777, 0o700);

        // 4. Stale empty directory whose parent denies rmdir: mounts onto it directly.
        fs::remove_file(state.join("mounted"))?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
        fs::write(state.join("rmdir_fail"), "")?;
        fs::write(state.join("container_only_store"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert_eq!(stderr, "");
        let mount_call = format!("diskutil mount -mountPoint {target_str} /dev/disk10s1");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
                "diskutil unmount /dev/disk10s1",
                mount_call.as_str(),
            ]
        );
        assert_eq!(target.metadata()?.mode() & 0o777, 0o700);
        fs::remove_file(state.join("rmdir_fail"))?;
        fs::remove_file(state.join("container_only_store"))?;

        // 5. Non-empty unmounted directory: warns, preserves contents, does nothing.
        fs::remove_file(state.join("mounted"))?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755))?;
        fs::write(target.join("keep"), "data")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(
            stderr.contains("exists, is not empty, and nothing is mounted there"),
            "{stderr}"
        );
        assert!(calls.is_empty(), "{calls:?}");
        assert_eq!(target.metadata()?.mode() & 0o777, 0o755);
        assert_eq!(fs::read_to_string(target.join("keep"))?, "data");
        fs::remove_file(target.join("keep"))?;
        fs::remove_dir(&target)?;

        // 6. Exists as a symlink: warns and does nothing.
        let other = vols.join("other");
        fs::create_dir(&other)?;
        let mounted = format!("/dev/disk10s1 {target_str}");
        fs::write(state.join("mounted"), mounted)?;
        std::os::unix::fs::symlink(&other, &target)?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(
            stderr.contains("exists and nothing is mounted there"),
            "{stderr}"
        );
        assert!(calls.is_empty(), "{calls:?}");
        fs::remove_file(&target)?;
        fs::remove_file(state.join("mounted"))?;

        // 7. Another volume takes scratch during setup: detaches RAM disk, skips chmod.
        fs::write(state.join("race_foreign"), "")?;
        fs::write(state.join("keep_foreign_mount"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(
            stderr.contains("volume at scratch does not belong to the new memory disk"),
            "{stderr}"
        );
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
                "hdiutil detach /dev/disk9",
            ]
        );
        assert_eq!(target.metadata()?.mode() & 0o777, 0o755);
        fs::remove_dir(&target)?;
        fs::remove_file(state.join("race_foreign"))?;
        fs::remove_file(state.join("keep_foreign_mount"))?;
        fs::remove_file(state.join("mounted"))?;

        // 8. hdiutil attach fails: warns, skips diskutil, starts the tester.
        fs::write(state.join("hdiutil_fail"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("hdiutil attach failed"), "{stderr}");
        assert_eq!(calls, ["hdiutil attach -nomount ram://67108864"]);
        fs::remove_file(state.join("hdiutil_fail"))?;

        // 9. Unexpected hdiutil output naming one newly attached disk: non-forced detach,
        //    reporting either clean release or the failed detach with the device name.
        let remain = "memory disk may remain attached";
        fs::write(state.join("hdiutil_out"), "notice\n/dev/disk9s1\n")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("detached /dev/disk9"), "{stderr}");
        assert!(!stderr.contains(remain), "{stderr}");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "hdiutil detach /dev/disk9",
            ]
        );
        fs::write(state.join("detach_first_fail"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("failed to detach /dev/disk9"), "{stderr}");
        assert!(stderr.contains(remain), "{stderr}");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "hdiutil detach /dev/disk9",
            ]
        );
        fs::remove_file(state.join("detach_first_fail"))?;

        // 10. Ambiguous output naming two disks: detaches neither and warns disk may remain.
        let both = "notice /dev/disk8\n/dev/disk9s1\n";
        fs::write(state.join("hdiutil_out"), both)?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("unexpected hdiutil output"), "{stderr}");
        assert!(stderr.contains(remain), "{stderr}");
        assert_eq!(calls, ["hdiutil attach -nomount ram://67108864"]);

        // 11. Unexpected output naming a pre-existing same-size disk image: detaches nothing.
        let old = "/dev/disk7 (disk image)\n";
        fs::write(state.join("preexisting_disk"), old)?;
        fs::write(state.join("hdiutil_out"), "notice /dev/disk7\n")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("unexpected hdiutil output"), "{stderr}");
        assert!(stderr.contains(remain), "{stderr}");
        assert_eq!(calls, ["hdiutil attach -nomount ram://67108864"]);
        fs::remove_file(state.join("preexisting_disk"))?;

        // 12. Failed baseline diskutil list: refuses to guess or detach on unexpected output.
        fs::write(state.join("diskutil_list_fail"), "")?;
        fs::write(state.join("hdiutil_out"), "notice\n/dev/disk9s1\n")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("unexpected hdiutil output"), "{stderr}");
        assert!(stderr.contains(remain), "{stderr}");
        assert_eq!(calls, ["hdiutil attach -nomount ram://67108864"]);
        fs::remove_file(state.join("diskutil_list_fail"))?;

        // 13. Missing Mounted field in diskutil info: refuses to detach on unexpected output.
        fs::write(state.join("omit_mounted"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("unexpected hdiutil output"), "{stderr}");
        assert!(stderr.contains(remain), "{stderr}");
        assert_eq!(calls, ["hdiutil attach -nomount ram://67108864"]);
        fs::remove_file(state.join("omit_mounted"))?;

        // 14. Unrecognized stdout with no device token: never detaches concurrent disk images,
        //     and warns that a memory disk may remain attached.
        fs::write(state.join("hdiutil_out"), "not-a-device\n")?;
        fs::write(state.join("attach_orphan"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("unexpected hdiutil output"), "{stderr}");
        assert!(stderr.contains(remain), "{stderr}");
        assert_eq!(calls, ["hdiutil attach -nomount ram://67108864"]);
        fs::remove_file(state.join("hdiutil_out"))?;
        fs::remove_file(state.join("attach_orphan"))?;
        let _ = fs::remove_file(state.join("extra_disk"));

        // 15. diskutil erasevolume fails: detaches (with -force fallback), warns, starts tester.
        fs::write(state.join("diskutil_fail"), "")?;
        fs::write(state.join("detach_first_fail"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("diskutil erasevolume failed"), "{stderr}");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
                "hdiutil detach /dev/disk9",
                "hdiutil detach -force /dev/disk9",
            ]
        );
        fs::remove_file(state.join("diskutil_fail"))?;
        fs::remove_file(state.join("detach_first_fail"))?;

        // 16. Volume did not mount at scratch: detaches, warns, starts the tester.
        fs::write(state.join("diskutil_nomount"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("volume did not mount there"), "{stderr}");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
                "hdiutil detach /dev/disk9",
            ]
        );
        fs::remove_file(state.join("diskutil_nomount"))?;

        // 17. chmod 700 fails: detaches, warns, starts the tester.
        fs::write(state.join("chmod_fail"), "")?;
        let (stdout, stderr, calls) = run()?;
        assert_eq!(stdout, "started\n");
        assert!(stderr.contains("chmod 700 failed"), "{stderr}");
        assert_eq!(
            calls,
            [
                "hdiutil attach -nomount ram://67108864",
                "diskutil erasevolume APFS hgl-scratch /dev/disk9",
                "hdiutil detach /dev/disk9",
            ]
        );
        Ok(())
    }

    #[test]
    fn staging_a_mac_tester_with_memory_scratch_writes_the_disk_step() -> Result<()> {
        let layout = crate::hub::workers(true)?;
        let vol = "/Volumes/hgl-v3-test-scratch-5563";
        for dirs in [BUILD_DIRS, SINGLE_DIRS] {
            let f = Fixture::new(dirs)?;
            let home = &f.home.path;
            let tester = |settings: &str, replace: &str| -> Result<String> {
                let head = format!("includes=['hgl-ai#3193']\n{replace}");
                let more = format!("{head}[program.'tester.one'.settings]\n{settings}");
                Ok(f.tools()? + &f.table("tester.one", TESTER, &more)? + &f.shared()?)
            };
            // Relative scratch path is refused, as the tester itself refuses it.
            let bad = tester("scratch='relative/scratch'\nscratch_memory_gib=16\n", "")?;
            f.refused(&layout, &bad, "absolute path")?;
            assert!(!home.join("bin/tester").exists());

            // Unsupported disk layout stages cleanly, warns at launch, and starts tester.
            let nested = tester(
                "scratch='/Volumes/build/scratch'\nscratch_memory_gib=16\n",
                "",
            )?;
            f.stage(&layout, &nested, true)?;
            let err_file = f.home.dir.path().join("err");
            let mut cmd = Command::new(home.join("bin/tester"));
            cmd.env_clear()
                .env("HOME", home)
                .env("PATH", SYSTEM_PATH)
                .stderr(File::create(&err_file)?);
            assert!(cmd.run()?.success());
            let stderr = fs::read_to_string(&err_file)?;
            assert!(
                stderr.contains("automatic memory disk requires /Volumes/<name>"),
                "{stderr}"
            );

            // Volume name with a space stages cleanly and quotes the volume name.
            let spaced = tester(
                "scratch='/Volumes/Build Scratch'\nscratch_memory_gib=16\n",
                "replace=true\n",
            )?;
            f.stage(&layout, &spaced, true)?;
            let launcher = fs::read_to_string(home.join("bin/tester"))?;
            assert!(launcher.contains("ram://33554432"), "{launcher}");
            let erase = "diskutil erasevolume APFS 'Build Scratch'";
            assert!(launcher.contains(erase), "{launcher}");

            let with = tester(
                &format!("scratch='{vol}'\nscratch_memory_gib=32\n"),
                "replace=true\n",
            )?;
            f.stage(&layout, &with, true)?;
            let cfg_text = fs::read_to_string(home.join("services/tester.toml"))?;
            let cfg: toml::Table = toml::from_str(&cfg_text)?;
            assert_eq!(cfg["tester"]["scratch"].as_str(), Some(vol));
            assert_eq!(cfg["tester"]["scratch_memory_gib"].as_integer(), Some(32));
            let launcher = fs::read_to_string(home.join("bin/tester"))?;
            assert!(launcher.contains("ram://67108864"), "{launcher}");
            let erase = "diskutil erasevolume APFS hgl-v3-test-scratch-5563";
            assert!(launcher.contains(erase), "{launcher}");

            // A failing hdiutil warns on stderr and still executes the tester.
            let fail = "printf '#!/bin/sh\nexit 1\n' > \"$1\"\nchmod 755 \"$1\"\n";
            let made = Command::new("/bin/sh")
                .args(["-euc", fail, "setup"])
                .arg(home.join("toolchain/bin/hdiutil"))
                .run()?;
            assert!(made.success());
            let mut cmd = Command::new(home.join("bin/tester"));
            cmd.env_clear()
                .env("HOME", home)
                .env("PATH", SYSTEM_PATH)
                .stderr(File::create(&err_file)?);
            assert!(cmd.run()?.success());
            let stderr = fs::read_to_string(&err_file)?;
            assert!(stderr.contains("hdiutil attach failed"), "{stderr}");

            // Setting scratch_memory_gib to 0 removes the disk step from the launcher.
            let off_cfg = format!("scratch='{vol}'\nscratch_memory_gib=0\n");
            let off = tester(&off_cfg, "replace=true\n")?;
            f.stage(&layout, &off, true)?;
            let launcher = fs::read_to_string(home.join("bin/tester"))?;
            assert!(!launcher.contains("hdiutil"), "{launcher}");
        }
        Ok(())
    }
}
