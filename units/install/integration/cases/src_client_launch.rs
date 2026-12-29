#[cfg(all(test, feature = "integration"))]
pub(crate) mod fixtures {
    use super::*;
    use hgl_ai_kit::testing::hub_process::OwnedDir;
    use std::process::{Command, ExitStatus};

    /// Runs a fixture program to its exit status. A program exec'd while any process
    /// holds it open for writing fails with ETXTBSY before it runs: a sibling test's
    /// fork can inherit the descriptor these fixtures or `Bundle::install` used to
    /// write it, until that child execs (hgl-ai#1083, #1961). Nothing ran, so a retry
    /// is side-effect-free; the failed exec and a yield are the pacing, not a clock.
    pub(in crate::client) trait Run {
        fn run(&mut self) -> std::io::Result<ExitStatus>;
    }

    impl Run for Command {
        fn run(&mut self) -> std::io::Result<ExitStatus> {
            let mut busy = None;
            for _ in 0..200 {
                match self.status() {
                    Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                        busy = Some(e);
                        std::thread::yield_now();
                    }
                    other => return other,
                }
            }
            Err(busy.unwrap_or_else(|| std::io::Error::other("busy")))
        }
    }

    fn shared_host(dir: &OwnedDir) -> Result<Host> {
        let home = dir.path().canonicalize()?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        for sub in ["bin", "logins", "queue-bridge"] {
            files::directory(&home.join(sub), true)?;
        }
        let mut host = Host::open_at(home.clone(), true)?;
        host.tables = toml::from_str(&format!("[tree]\nwork_root='{}'", crate::places::ROOT))?;
        Ok(host)
    }

    #[test]
    fn mac_worker_commands_follow_the_selected_live_image() -> Result<()> {
        let dir = OwnedDir::new("worker-client")?;
        let pair = dir.path();
        let image = |file: &str, version: &str| -> Result<()> {
            let path = pair.join(file);
            fs::write(
                &path,
                format!("#!/bin/sh\nprintf '%s %s\\n' {version} \"$*\"\n"),
            )?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
            Ok(())
        };
        image("builder", "new")?;
        image("client-a", "old")?;
        fs::write(pair.join("client-a.pid"), "boot 101\n")?;
        let source = MAC_WORKER_CLIENT
            .replace("/bin/launchctl", "launchctl")
            .replace("/usr/sbin/sysctl", "sysctl");
        let script = format!(
            r#"
set -eu
pair={}
unit=builder
bootstrap=
boot_plist="$pair/boot.plist"
launchctl() {{
    case "$1" in print) shift ;; *) return 1 ;; esac
    case "$1" in
        *-a) pid=101 ;;
        *-b) pid=102 ;;
        *) return 1 ;;
    esac
    [ "$live" = yes ] || return 1
    printf '%s\n' 'job = {{' "program = $pair/builder" "pid = $pid" '}}'
}}
sysctl() {{ echo boot; }}
{source}
exec "$program" "$@"
"#,
            arg(pair)?
        );
        for (selected, live, version) in
            [("a", "yes", "old"), ("b", "yes", "new"), ("b", "no", "new")]
        {
            fs::write(pair.join("client-slot"), selected)?;
            let out = Command::new("/bin/sh")
                .args(["-c", &script, "hgl-ai", "build", "status", "ID"])
                .env("live", live)
                .output()?;
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(
                String::from_utf8(out.stdout)?,
                format!("{version} build status ID\n")
            );
            assert_eq!(out.stderr.is_empty(), live == "yes");
        }
        Ok(())
    }

    #[test]
    fn shared_turns_exchange_nested_sources_and_keep_private_commands_private() -> Result<()> {
        let dir = OwnedDir::new("handoff")?;
        let host = shared_host(&dir)?;
        let mut bundle = Bundle::default();
        for (name, script) in [
            (
                "roles",
                "#!/bin/sh\nset -eu\nmkdir \"$1\"\nprintf bridge > \"$1/source\"\n",
            ),
            (
                "bridge",
                "#!/bin/sh\nset -eu\n[ \"$(cat nested/source)\" = turn ]\nprintf resumed >> nested/source\n: > \"$PRIVATE\"\n",
            ),
        ] {
            let path = host.home.join(name);
            fs::write(&path, script)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            bundle.role(
                &host,
                name,
                name,
                &Program {
                    includes: vec![],
                    replace: false,
                    path,
                    manifest: "unit.toml".into(),
                    sha256: digest(script.as_bytes()),
                    settings: toml::Table::new(),
                },
            )?;
        }
        bundle.install(&host, &mut Settings::default())?;
        // Keep the checkout outside both homes. With one test UID, check
        // inherited group and modes independently of owner access.
        let places = OwnedDir::new("places")?;
        let root = places.path().canonicalize()?;
        let gid = unsafe { libc::getegid() };
        std::os::unix::fs::chown(&root, None, Some(gid))?;
        fs::set_permissions(
            &root,
            fs::Permissions::from_mode(crate::places::REGISTRY_MODE),
        )?;
        let checkout = root.join("checkout");
        assert!(
            Command::new(host.base.join("bin/roles"))
                .arg(&checkout)
                .run()?
                .success()
        );
        let further = OwnedDir::new("further")?;
        let peer = further.path().canonicalize()?;
        fs::set_permissions(&peer, fs::Permissions::from_mode(0o700))?;
        files::directory(&peer.join("bin"), true)?;
        for (name, data, mode) in [
            ("host.toml", "fixture", 0o600),
            ("bin/seat-claude", "#!/bin/sh\n: > private\n", 0o700),
            (
                "bin/confined-turn",
                "#!/bin/sh\nset -eu\ncd \"$3\"\n[ \"$(cat source)\" = bridge ]\nprintf changed >> source\nmkdir nested\nprintf turn > nested/source\n",
                0o700,
            ),
        ] {
            fs::write(peer.join(name), data)?;
            fs::set_permissions(peer.join(name), fs::Permissions::from_mode(mode))?;
        }
        assert!(
            crate::further::target(&peer, "claude", true)?
                .arg("run")
                .arg(&checkout)
                .run()?
                .success()
        );
        assert!(
            crate::further::target(&peer, "claude", false)?
                .arg("usage")
                .run()?
                .success()
        );
        assert!(
            Command::new(host.base.join("bin/bridge"))
                .current_dir(&checkout)
                .env("PRIVATE", host.home.join("private"))
                .run()?
                .success()
        );
        for home in [&host.home, &peer] {
            assert_eq!(home.join("private").metadata()?.mode() & 0o777, 0o600);
        }
        let nested = File::open(checkout.join("nested"))?;
        crate::places::check_source(&File::open(&checkout)?, gid, b"bridgechanged")?;
        crate::places::check_source(&nested, gid, b"turnresumed")?;
        fs::set_permissions(
            checkout.join("nested/source"),
            fs::Permissions::from_mode(0o600),
        )?;
        assert!(crate::places::check_source(&nested, gid, b"turnresumed").is_err());
        Ok(())
    }

    #[test]
    fn shared_tree_launchers_create_group_writable_places() -> Result<()> {
        let dir = OwnedDir::new("shared-tree")?;
        let host = shared_host(&dir)?;
        let home = &host.home;
        let code = "#!/bin/sh\nset -eu\n[ \"$1\" = tree ]\nmkdir \"$2\"\n: > \"$2/file\"\n";
        let path = home.join("played-tree");
        fs::write(&path, code)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let p = Program {
            includes: vec![],
            replace: false,
            path,
            manifest: "unit.toml".into(),
            sha256: digest(code.as_bytes()),
            settings: toml::Table::new(),
        };
        let mut bundle = Bundle::default();
        bundle.command(&host, "tree", "name='tree'".into(), &p)?;
        bundle.install(&host, &mut Settings::default())?;
        for (name, path) in [
            ("direct", "bin/tree"),
            ("cli", "units/tree/bin/hgl-ai-tree"),
        ] {
            let mut cmd = Command::new(host.commands().join(path));
            if name == "cli" {
                cmd.arg("tree");
            }
            let place = home.join(name);
            assert!(cmd.arg(&place).run()?.success());
            assert_eq!(place.metadata()?.mode() & 0o777, 0o770);
            assert_eq!(place.join("file").metadata()?.mode() & 0o777, 0o660);
        }
        Ok(())
    }

    #[test]
    fn zero_arg_workers_get_distinct_hub_settings_and_direct_tools() -> Result<()> {
        stage_workers(&crate::hub::contracts()?)?;
        Ok(())
    }

    fn fixture_key() -> String {
        Credential::generate("deploy").unwrap().public_key()
    }

    // Every field deploy requires of an agent (units/deploy/src/local.rs).
    fn agent_profile(platform: &str) -> String {
        format!(
            "repo='example'\n[keys]\ninstall=['{key}']\nrestart=[]\n[agent]\nplatform='{platform}'\nlock='/fixture/lock'\nreboot='/fixture/reboot'\n[agent.units.tree]\nhelper='/fixture/helper'\nstage='/fixture/stage'\nbinary='/fixture/tree'\nartifact='compile/hgl-ai-tree'\nservice=false\n",
            key = fixture_key(),
        )
    }

    // An archive batch that would make the host file unreadable is refused
    // before any of it is published. The last good generation still opens.
    #[test]
    fn a_host_record_over_its_read_limit_is_refused_before_publication() -> Result<()> {
        let dir = OwnedDir::new("record-limit")?;
        let host = shared_host(&dir)?;
        let home = host.home.clone();
        drop(host);
        let text = format!("name='tree'\njob='x'\nplatforms=['{}']\n", platform());
        let path = home.join("reviewed");
        fs::write(&path, &text)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let versions = |range: std::ops::Range<u32>| {
            range
                .map(|n| {
                    let files = BTreeMap::from([(
                        "tree/unit.toml".to_owned(),
                        Policy {
                            path: path.clone(),
                            sha256: digest(text.as_bytes()),
                        },
                    )]);
                    (format!("{n:040x}"), files)
                })
                .collect::<BTreeMap<_, _>>()
        };
        let stage = |range, limit: Option<usize>| -> Result<()> {
            let mut host = Host::open_at(home.clone(), true)?;
            if let Some(limit) = limit {
                host.record_limit = limit;
            }
            let mut settings: Settings = match host.tables.get("install") {
                Some(v) => v.clone().try_into()?,
                None => Settings::default(),
            };
            let mut bundle = Bundle::default();
            bundle.manifests(&host, &versions(range))?;
            bundle.reconcile(&host, &settings)?;
            let ready = bundle.check(&host, &mut settings)?;
            host.preflight(&settings)?;
            ready.publish(&host)?;
            host.save(&settings)
        };
        stage(0..2, None)?;
        let file = home.join("host.toml");
        let good = fs::read_to_string(&file)?;
        let e = stage(2..40, Some(good.len() + 1024)).unwrap_err();
        assert!(e.to_string().contains("host file would exceed"), "{e}");
        assert_eq!(fs::read_to_string(&file)?, good);
        let archive = home.join(MANIFESTS);
        let published = fs::read_dir(&archive)?
            .filter(|v| v.as_ref().unwrap().path().join("tree/unit.toml").exists())
            .count();
        assert_eq!(published, 2);
        let host = Host::open_at(home.clone(), true)?;
        let settings: Settings = host.tables["install"].clone().try_into()?;
        host.check_manifests(&settings)?;
        drop(host);
        // The same versions in smaller batches.
        stage(2..20, None)?;
        stage(20..40, None)?;
        assert_eq!(fs::read_dir(&archive)?.count(), 40);
        Ok(())
    }

    // Stop a reader's move after each durable step and open the host again.
    #[test]
    fn readers_without_a_location_move_across_restarts() -> Result<()> {
        let s: Stage = toml::from_str(
            "host='two'\nmachine='test'\nuser='worker'\nendpoint='nats://127.0.0.1:4222'\n",
        )?;
        for app in READERS {
            let dir = OwnedDir::new("reader-move")?;
            let mut host = shared_host(&dir)?;
            let home = host.home.clone();
            let write = |name: &str, text: &str| -> Result<PathBuf> {
                let path = home.join(name);
                fs::write(&path, text)?;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
                Ok(path)
            };
            let code = "#!/bin/sh\nexit 0\n";
            let text = format!("name='tree'\njob='x'\nplatforms=['{}']\n", platform());
            let versions = BTreeMap::from([(
                "a".repeat(40),
                BTreeMap::from([(
                    "tree/unit.toml".to_owned(),
                    Policy {
                        path: write("reviewed", &text)?,
                        sha256: digest(text.as_bytes()),
                    },
                )]),
            )]);
            let program = Program {
                includes: vec![],
                replace: false,
                path: write("entry", code)?,
                manifest: "unit.toml".into(),
                sha256: digest(code.as_bytes()),
                settings: {
                    let signer = if app == "deploy" {
                        "signer='/fixture/signer'\n"
                    } else {
                        ""
                    };
                    toml::from_str(&format!("{signer}{}", agent_profile(platform())))?
                },
            };
            // The file as staged before the archive existed.
            let file = reader_file(&host, app);
            let mut settings = Settings::default();
            let mut bundle = Bundle::default();
            bundle.manifests(&host, &versions)?;
            bundle.service(&host, &s, app, "deploy", &program, &mut settings)?;
            bundle
                .0
                .retain(|path, _| !path.starts_with(home.join(MANIFESTS)));
            let Some(Input::Text(old)) = bundle.0.get_mut(&file) else {
                anyhow::bail!("missing service text")
            };
            let mut cfg: toml::Table = toml::from_str(old)?;
            let wanted = old.clone();
            cfg["deploy"].as_table_mut().unwrap().remove(MANIFESTS);
            *old = toml::to_string(&cfg)?;
            let old = old.clone();
            bundle.install(&host, &mut settings)?;
            host.save(&settings)?;
            drop(host);

            let open = || Host::open_at(home.clone(), true);
            for step in ["announced", "published", "saved", "repeated"] {
                let mut host = open()?;
                let mut settings: Settings = host.tables["install"].clone().try_into()?;
                settle(&host, &mut settings)?;
                let prior = (host.tables.clone(), settings.clone());
                let mut bundle = Bundle::default();
                bundle.manifests(&host, &versions)?;
                bundle.reconcile(&host, &settings)?;
                bundle.locate_readers(&host, &settings)?;
                let ready = bundle.check(&host, &mut settings)?;
                host.announce(prior, &ready)?;
                if step == "announced" {
                    assert_eq!(fs::read_to_string(&file)?, old);
                    drop(host);
                    // Only the announced replacement is accepted.
                    write(file.strip_prefix(&home)?.to_str().unwrap(), "changed")?;
                    assert!(open().is_err());
                    write(file.strip_prefix(&home)?.to_str().unwrap(), &old)?;
                    continue;
                }
                ready.publish(&host)?;
                assert_eq!(fs::read_to_string(&file)?, wanted);
                if step != "published" {
                    host.save(&settings)?;
                    host.check_manifests(&settings)?;
                }
            }
            let host = open()?;
            let settings: Settings = host.tables["install"].clone().try_into()?;
            assert!(settings.files.values().all(|pin| pin.next.is_none()));
            drop(host);
            write(file.strip_prefix(&home)?.to_str().unwrap(), &old)?;
            assert!(open().is_err());
        }
        Ok(())
    }

    // A seat home without a hub, as on a remote host. Resolve the version as
    // deploy does. tests/integration.rs starts a played agent from its launcher.
    #[test]
    fn remote_agent_settings_resolve_the_manifest_of_an_exact_version() -> Result<()> {
        let dir = OwnedDir::new("remote-agent")?;
        let host = shared_host(&dir)?;
        let home = &host.home;
        let input = |name: &str, text: &str| -> Result<Policy> {
            let path = home.join(name);
            fs::write(&path, text)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            Ok(Policy {
                path,
                sha256: digest(text.as_bytes()),
            })
        };
        let manifest = |platform: &str| format!("name='tree'\njob='x'\nplatforms=['{platform}']\n");
        let code = "#!/bin/sh\nexit 0\n";
        let entry = input("played-agent", code)?;
        let agent = |settings: &str| -> Result<Program> {
            Ok(Program {
                includes: vec![],
                replace: false,
                path: entry.path.clone(),
                manifest: "unit.toml".into(),
                sha256: entry.sha256.clone(),
                settings: toml::from_str(settings)?,
            })
        };
        let s: Stage = toml::from_str(
            "host='two'\nmachine='test'\nuser='worker'\nendpoint='nats://127.0.0.1:4222'\n",
        )?;
        let good = input("good", &manifest(platform()))?;
        let foreign = input("foreign", &manifest("windows-x86_64"))?;
        let version = "a".repeat(40);
        let archive = |policy: &Policy| {
            BTreeMap::from([(
                version.clone(),
                BTreeMap::from([("tree/unit.toml".to_owned(), policy.clone())]),
            )])
        };
        let profile = agent_profile(platform());
        let profile = profile.as_str();
        let mut settings = Settings::default();
        let mut stage = |bundle: &mut Bundle, text: &str| -> Result<()> {
            bundle.service(
                &host,
                &s,
                "deploy-agent",
                "deploy",
                &agent(text)?,
                &mut settings,
            )
        };
        // Neither a missing manifest nor one for another platform will do.
        let mut refused = |bundle: &mut Bundle, text: &str, reason: &str| {
            let e = stage(bundle, text).expect_err(text).to_string();
            assert!(e.contains(reason), "{reason}: {e}");
        };
        refused(&mut Bundle::default(), profile, "manifest for tree");
        let mut bundle = Bundle::default();
        bundle.manifests(&host, &archive(&foreign))?;
        refused(&mut bundle, profile, "manifest for tree");
        // The archive holds this platform, which is not what deploy would report.
        let key = profile.split("install=['").nth(1).unwrap()[..56].to_owned();
        let other = agent_profile("linux-riscv");
        for (text, reason) in [
            (other.as_str(), "agent platform is not"),
            (
                profile.split("[agent]").next().unwrap(),
                "missing agent settings",
            ),
            (
                &profile.replace("repo='example'\n", ""),
                "missing deploy setting repo",
            ),
            (
                &profile.replace("install=", "# "),
                "missing deploy setting keys.install",
            ),
            (
                &profile.replace("install=['U", "install=['S"),
                "needs public user keys",
            ),
            (
                // One character changed, so only the checksum differs.
                &{
                    let last = if key.ends_with('A') { "B" } else { "A" };
                    profile.replace(&key, &format!("{}{last}", &key[..55]))
                },
                "needs public user keys",
            ),
            (
                &profile.replace("restart=[]", "restart=[]\nrestarts=[]"),
                "install and restart only",
            ),
            (
                &profile.replace("restart=[]", &format!("restart=['{key}']")),
                "keys overlap",
            ),
            (
                profile.split("[agent.units").next().unwrap(),
                "missing agent units",
            ),
            (
                &profile.replace("/fixture/helper", "helper"),
                "helper must be absolute",
            ),
            (
                &profile.replace("service=false\n", ""),
                "deploy setting service",
            ),
        ] {
            let mut bundle = Bundle::default();
            bundle.manifests(&host, &archive(&good))?;
            refused(&mut bundle, text, reason);
        }
        for (setting, reason) in [
            ("signer='/key'\n", "agent cannot sign"),
            ("manifests='/elsewhere'\n", "reserved service setting"),
        ] {
            let mut bundle = Bundle::default();
            bundle.manifests(&host, &archive(&good))?;
            refused(&mut bundle, &format!("{setting}{profile}"), reason);
        }
        let mut bundle = Bundle::default();
        bundle.manifests(&host, &archive(&good))?;
        stage(&mut bundle, profile)?;
        bundle.install(&host, &mut settings)?;

        let cfg: toml::Table = toml::from_str(&fs::read_to_string(
            home.join("services/deploy-agent.toml"),
        )?)?;
        assert_eq!(cfg["deploy"]["host"].as_str(), Some("two"));
        assert_eq!(
            cfg["deploy"]["credential"].as_str(),
            home.join("credentials/deploy-agent.cred").to_str()
        );
        assert!(fs::read_to_string(home.join("bin/deploy-agent"))?.ends_with(" agent\n"));
        let read = |version: &str| {
            let root = Path::new(cfg["deploy"]["manifests"].as_str().unwrap());
            fs::read_to_string(root.join(version).join("tree/unit.toml"))
        };
        assert_eq!(read(&version)?, manifest(platform()));
        assert!(read(&"b".repeat(40)).is_err());
        // A later stage finds versions already in place.
        assert!(Bundle::default().archived(&host, &settings, "tree")?);
        assert!(!Bundle::default().archived(&host, &settings, "cap")?);
        Ok(())
    }

    pub(crate) fn stage_workers(layout: &hgl_ai_kit::testing::layout::Layout) -> Result<Settings> {
        let dir = OwnedDir::new("worker-entry")?;
        let home = dir.path().canonicalize()?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        let base = home.join("service");
        for p in ["", "build", "test", "bin", "nats"] {
            files::directory(&base.join(p), true)?;
        }
        let conf = base.join("nats/nats.conf");
        fs::write(&conf, "http: \"127.0.0.1:8323\"\n")?;
        fs::set_permissions(&conf, fs::Permissions::from_mode(0o600))?;
        let host = Host {
            file: base.join("host.toml"),
            base: base.clone(),
            role: Role::Hub,
            home: home.clone(),
            managed: Managed::new(&home, home.metadata()?.uid()),
            _lock: files::DirectoryLock::acquire(File::open(&base)?)?,
            previous: None,
            tables: toml::Table::new(),
            record_limit: crate::managed::READ_LIMIT,
            expired: Default::default(),
        };
        let settings = install_workers(host, layout)?;
        let file = base.join("host.toml");
        let seat = fs::read_to_string(file)?;
        let managed = Managed::new(&home, home.metadata()?.uid());
        fs::write(base.join("services/tester.toml"), "unexpected")?;
        assert!(verify_host(&managed, &base, &home, Some(&seat)).is_err());
        Ok(settings)
    }

    pub(crate) fn install_workers(
        mut host: Host,
        layout: &hgl_ai_kit::testing::layout::Layout,
    ) -> Result<Settings> {
        let home = host.home.clone();
        let base = host.base.clone();
        let principal = |unit: &str| {
            if layout
                .units
                .iter()
                .find(|u| u.unit == unit)
                .unwrap()
                .per_host
            {
                format!("{unit}.one")
            } else {
                unit.to_string()
            }
        };
        let s: Stage = toml::from_str(
            "host='one'\nmachine='test'\nuser='worker'\nendpoint='nats://127.0.0.1:4222'\n[program]\n[tree]\nclone_url='https://example.invalid/{repo}'\n",
        )?;
        let mut settings = Settings {
            host: s.host.clone(),
            ..Settings::default()
        };
        let mut bundle = Bundle::default();
        let input = |unit: &str, code: &str| -> Result<Program> {
            let path = home.join(unit);
            fs::write(&path, code)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            Ok(Program {
                includes: vec![],
                replace: false,
                path,
                manifest: "unit.toml".into(),
                sha256: digest(code.as_bytes()),
                settings: toml::Table::new(),
            })
        };
        for (tool, words) in [
            ("cap", "cap 2G -- true"),
            ("tree", "tree list --json"),
            ("checks", "change"),
        ] {
            let p = input(tool, &format!("#!/bin/sh\n[ \"$*\" = '{words}' ]\n"))?;
            bundle.command(&host, tool, format!("name='{tool}'"), &p)?;
        }
        for (unit, group) in [("builder", "builder"), ("tester", "test")] {
            let code = format!(
                r#"#!/bin/sh
set -eu
[ "$#" = 2 ] && [ "$1" = {group} ] && [ "$2" = serve ] || exit 1
[ "$HGL_AI_HOST_FILE" = "$EXPECTED_FILE" ]
"$HGL_AI_CAP" 2G -- true
tree list --json
if [ "$1" = builder ]; then checks change; fi
"#
            );
            let mut p = input(unit, &code)?;
            if unit == "builder" {
                p.settings.insert("toolchain".into(), "fixture".into());
            }
            let principal = principal(unit);
            bundle.service(&host, &s, &principal, unit, &p, &mut settings)?;
        }
        bundle.install(&host, &mut settings)?;
        host.save(&settings)?;
        let seat = fs::read_to_string(&host.file)?;
        assert!(!seat.contains(".cred") && !seat.contains("clone_url"));
        verify_host(&host.managed, &base, &home, Some(&seat))?;
        for unit in ["builder", "tester"] {
            let principal = principal(unit);
            let file = base.join(format!("services/{unit}.toml"));
            assert_eq!(file.metadata()?.mode() & 0o777, 0o600);
            let cfg: toml::Table = toml::from_str(&fs::read_to_string(&file)?)?;
            assert_eq!(
                cfg["hub"]["credential"].as_str().unwrap(),
                host.credentials()
                    .join(format!("{principal}.cred"))
                    .to_str()
                    .unwrap()
            );
            assert_eq!(cfg["hub"]["url"].as_str(), Some(s.endpoint.as_str()));
            assert_eq!(cfg[unit]["host"].as_str(), Some("one"));
            assert_eq!(cfg["tree"]["host"], cfg[unit]["host"]);
            assert_eq!(
                cfg[unit]["tree"].as_str(),
                host.commands().join("bin/tree").to_str()
            );
            if unit == "builder" {
                assert_eq!(
                    cfg[unit]["checks"].as_str(),
                    host.commands().join("bin/checks").to_str()
                );
            }
            let launch = host.command(&settings, unit)?;
            assert_eq!(Path::new(&launch.program), base.join("bin").join(unit));
            let mut cmd = Command::new(launch.program);
            cmd.env_clear()
                .env("HOME", &home)
                .env("EXPECTED_FILE", &file);
            assert!(cmd.run()?.success());
            assert!(!cmd.arg("other").run()?.success());
        }
        Ok(settings)
    }

    #[test]
    fn linux_tester_launcher_omits_macos_ramdisk_commands() -> Result<()> {
        let dir = OwnedDir::new("linux-scratch")?;
        let home = dir.path().canonicalize()?;
        fs::set_permissions(&home, fs::Permissions::from_mode(0o700))?;
        let base = home.join("service");
        for p in ["", "test", "bin", "nats"] {
            files::directory(&base.join(p), true)?;
        }
        let host = Host {
            file: base.join("host.toml"),
            base: base.clone(),
            role: Role::Hub,
            home: home.clone(),
            managed: Managed::new(&home, home.metadata()?.uid()),
            _lock: files::DirectoryLock::acquire(File::open(&base)?)?,
            previous: None,
            tables: toml::Table::new(),
            record_limit: crate::managed::READ_LIMIT,
            expired: Default::default(),
        };
        let s: Stage = toml::from_str(
            "host='one'\nmachine='test'\nuser='worker'\nendpoint='nats://127.0.0.1:4222'\n[program]\n[tree]\nclone_url='https://example.invalid/{repo}'\n",
        )?;
        let code = "#!/bin/sh\nexit 0\n";
        let path = home.join("tester");
        fs::write(&path, code)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let mut settings_table = toml::Table::new();
        settings_table.insert("scratch".into(), "/srv/scratch".into());
        settings_table.insert("scratch_memory_gib".into(), toml::Value::Integer(16));
        let program = Program {
            includes: vec![],
            replace: false,
            path,
            manifest: "unit.toml".into(),
            sha256: digest(code.as_bytes()),
            settings: settings_table,
        };
        let mut bundle = Bundle::default();
        let mut settings = Settings::default();
        bundle.service(&host, &s, "tester", "tester", &program, &mut settings)?;
        bundle.install(&host, &mut settings)?;
        let cfg_text = fs::read_to_string(base.join("services/tester.toml"))?;
        let cfg: toml::Table = toml::from_str(&cfg_text)?;
        assert_eq!(cfg["tester"]["scratch"].as_str(), Some("/srv/scratch"));
        assert_eq!(cfg["tester"]["scratch_memory_gib"].as_integer(), Some(16));
        let launcher = fs::read_to_string(base.join("bin/tester"))?;
        assert!(!launcher.contains("hdiutil"), "{launcher}");
        assert!(!launcher.contains("diskutil"), "{launcher}");
        Ok(())
    }
}
