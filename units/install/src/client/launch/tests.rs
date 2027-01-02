use super::*;
use crate::sys::{Input as Stdin, Output};
use crate::test_dirs::{linux_host_dirs, private_dir};
use hgl_ai_kit::testing::hub_process::OwnedDir;

fn hub(dir: &OwnedDir) -> Host {
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let home = dir.path().canonicalize().unwrap();
    let base = linux_host_dirs(&home).unwrap();
    private_dir(&base.join("services")).unwrap();
    Host::open_at(home, false).unwrap()
}

fn agent(observed: &str) -> toml::Table {
    let key = nkeys::KeyPair::new_user().public_key();
    toml::from_str(&format!(
        "repo='demo'\nkeys={{install=['{key}']}}\n[agent]\nplatform='{}'\nlock='/l'\nreboot='/r'\n\
         [agent.units.lander]\nhelper='/h'\nstage='/s'\nbinary='/b'\nartifact='a'\nservice=true\n\
         {observed}",
        platform()
    ))
    .unwrap()
}

fn program(settings: toml::Table) -> Program {
    Program {
        settings,
        includes: vec![],
        replace: false,
        manifest: "/m".into(),
        path: "/p".into(),
        sha256: String::new(),
    }
}

#[test]
fn an_observed_unit_needs_an_absolute_path_and_is_not_rolled_too() {
    let units = |observed: &str| agent_units(&agent(observed), platform());
    assert_eq!(units("").unwrap(), ["lander"]);
    let good = "[agent.observed.roles]\nbinary='/roles'";
    assert_eq!(units(good).unwrap(), ["lander"]);
    for (observed, part) in [
        ("[agent.observed.roles]\nbinary='roles'", "absolute path"),
        ("[agent.observed.roles]\nprogram='/roles'", "absolute path"),
        ("[agent.observed]\nroles='/roles'", "absolute path"),
        ("[agent.observed.lander]\nbinary='/b'", "in agent.units too"),
    ] {
        let why = units(observed).unwrap_err().to_string();
        assert!(why.contains(part), "{observed}: {why}");
    }
}

#[test]
fn an_observed_path_without_a_program_is_refused() {
    let dir = OwnedDir::new("observed").unwrap();
    let host = hub(&dir);
    let file = host.home.join("no-program");
    fs::write(&file, "text").unwrap();
    // Another login could run it, and this one, its owner, cannot.
    fs::set_permissions(&file, fs::Permissions::from_mode(0o611)).unwrap();
    for path in [&file, &host.home, &host.home.join("absent")] {
        let observed = format!("[agent.observed.roles]\nbinary='{}'", path.display());
        let program = program(agent(&observed));
        let why = check_observed(&host, "deploy-agent", &program).unwrap_err();
        let part = "agent.observed.roles: no program that this login can run at";
        assert!(why.to_string().contains(part), "{why}");
    }
    // Nothing observed: no program is asked.
    check_observed(&host, "deploy-agent", &program(agent(""))).unwrap();
}

#[test]
fn only_a_deploy_that_names_the_unit_knows_the_setting() {
    /// Deploy, with or without hgl-ai#7281. It reads the settings that it is given.
    struct Played(bool);
    impl System for Played {
        fn run(&self, cmd: &Cmd) -> std::io::Result<Output> {
            let argv = cmd.argv();
            assert_eq!(argv[0], "/deploy");
            assert!(argv.ends_with(&["deploy".into(), "health".into()]));
            let Stdin::Secret(text) = &cmd.input else {
                panic!("no settings")
            };
            let file: toml::Table = toml::from_str(std::str::from_utf8(text).unwrap()).unwrap();
            let observed = file["deploy"]["agent"]["observed"].as_table().unwrap();
            let names: Vec<_> = observed.keys().filter(|_| self.0).collect();
            // A failed check ends the command with an error, and its answer counts.
            Ok(Output {
                stdout: format!("agent.lock is not a file; {names:?}"),
                ..Output::failure(1, "")
            })
        }
    }
    assert!(knows_observed(&Played(true), Path::new("/deploy")).unwrap());
    assert!(!knows_observed(&Played(false), Path::new("/deploy")).unwrap());
}

#[test]
fn the_agent_of_a_pair_is_asked_and_not_its_staged_copy() {
    let dir = OwnedDir::new("agent-program").unwrap();
    let host = hub(&dir);
    let staged = host.home.join("deploy");
    fs::write(&staged, "staged").unwrap();
    fs::set_permissions(&staged, fs::Permissions::from_mode(0o700)).unwrap();
    let mut given = program(agent(""));
    given.path = staged.clone();
    given.sha256 = digest(b"another");
    assert!(agent_program(&host, "deploy-agent", &given).is_err());
    given.sha256 = digest(b"staged");
    let asked = agent_program(&host, "deploy-agent", &given).unwrap();
    assert_eq!(asked, staged);

    let services = host.home.join(".config/systemd/user");
    for dir in [
        ".config",
        ".config/systemd",
        ".config/systemd/user",
        ".config/systemd/user/default.target.wants",
    ] {
        private_dir(&host.home.join(dir)).unwrap();
    }
    let slot = "hgl-v3-deploy-agent-a.service";
    let text = "[Service]\nExecStart=/units/deploy/bin/deploy agent\n";
    host.managed
        .write(&services.join(slot), text, None)
        .unwrap();
    let link = services.join("default.target.wants").join(slot);
    std::os::unix::fs::symlink("x", link).unwrap();
    let asked = agent_program(&host, "deploy-agent", &given).unwrap();
    assert_eq!(asked, Path::new("/units/deploy/bin/deploy"));
}

#[test]
fn the_operators_file_gets_deploy_and_follows_it() {
    let dir = OwnedDir::new("operator").unwrap();
    let host = hub(&dir);
    let path = host.base.join(OPERATOR);
    let base = host.base.display();
    let mut settings = Settings::bootstrap("one", "svc", "nats://127.0.0.1:4222");
    // `text`: what the stage gives deploy.
    let stage = |settings: &mut Settings, text: Option<&str>| {
        let mut bundle = Bundle::default();
        if let Some(text) = text {
            bundle.replacing(true);
            bundle.add(reader_file(&host, "deploy"), Input::Text(text.into()))?;
            bundle.replacing(false);
        }
        bundle.operator(&host, settings)?;
        bundle.check(&host, settings)?.publish(&host)?;
        let text = fs::read_to_string(&path)?;
        anyhow::Ok(toml::from_str::<toml::Table>(&text)?)
    };
    let first = stage(&mut settings, None).unwrap();
    assert!(!first.contains_key("deploy"));

    settings.program.insert("deploy".into(), "x".into());
    let default = format!("{base}/manifests");
    let beside = format!("{base}/services/manifests-taken");
    for (given, wanted) in [
        (
            format!("manifests='{default}'"),
            format!("manifests='{default}'"),
        ),
        // Its own archive, with the copies beside it as deploy finds them.
        (
            "manifests='/own/archive'".into(),
            "manifests='/own/archive'".into(),
        ),
        (
            "manifests='/own/archive'\ntaken='/copies'".into(),
            "manifests='/own/archive'\ntaken='/copies'".into(),
        ),
        // From before the archive: the copies are beside the service's file.
        (String::new(), format!("taken='{beside}'")),
    ] {
        let common = "repo='demo'\nhost='one'\nhub='nats://127.0.0.1:4222'\n";
        let text = format!("[deploy]\n{common}signer='/secret'\ncredential='/deploy'\n{given}\n");
        let wanted: toml::Table = toml::from_str(&format!(
            "{common}credential='{base}/nats/credentials/operator.cred'\n{wanted}"
        ))
        .unwrap();
        // With deploy in the stage, and in a later one without it.
        for text in [Some(text.as_str()), None] {
            let mut file = stage(&mut settings, text).unwrap();
            let deploy = file.remove("deploy").unwrap();
            assert_eq!(deploy.as_table(), Some(&wanted));
            assert_eq!(file, first);
        }
    }

    // Any other file is no work of a stage, and stays.
    let before = fs::read_to_string(&path).unwrap();
    let foreign = "[hub]\nurl='elsewhere'\n";
    host.managed.write(&path, foreign, Some(&before)).unwrap();
    let key = path.strip_prefix(&host.home).unwrap().to_str().unwrap();
    settings.files.get_mut(key).unwrap().sha = digest(foreign.as_bytes());
    let why = stage(&mut settings, None).unwrap_err().to_string();
    assert!(why.contains("staged artifact changed"), "{why}");
}

#[test]
fn a_program_waits_for_an_agent_that_has_not_read_its_settings() {
    let dir = OwnedDir::new("stale").unwrap();
    let host = hub(&dir);
    // The settings were written at 07:00:00 and got their name at 07:00:05.
    let at = |stamp| hgl_ai_kit::clock::parse_stamp(stamp).unwrap().into();
    let times = [at("20261218T070000Z"), at("20261218T070005Z")];
    let asked = |state: &'static str, since: &'static str| {
        let control = move |args: &[&str]| {
            let start = args.contains(&"ExecMainStartTimestamp");
            Ok(if start { since } else { state }.to_owned())
        };
        host.agent_knows_its_units(control, |_| Ok(times))
    };
    let before = "Fri 2026-12-18 06:59:59.000000 UTC";
    // No agent is staged.
    asked("active", before).unwrap();
    let path = host.base.join("services/deploy-agent.toml");
    host.managed.write(&path, "", None).unwrap();
    asked("inactive", before).unwrap();
    asked("active", "Fri 2026-12-18 07:00:05.010001 UTC").unwrap();
    for since in [
        before,
        // It read the file that had the name then.
        "Fri 2026-12-18 07:00:03.000000 UTC",
        // The clock of a file can be a tick behind.
        "Fri 2026-12-18 07:00:05.010000 UTC",
    ] {
        let why = asked("active", since).unwrap_err().to_string();
        assert!(
            why.contains("systemctl --user restart hgl-v3-deploy-agent"),
            "{since}: {why}"
        );
    }
}

#[test]
fn the_units_of_the_staged_agent_are_known_with_their_programs() {
    let dir = OwnedDir::new("rolled").unwrap();
    let host = hub(&dir);
    let mut settings = Settings::default();
    assert!(rolled_here(&host, &settings).unwrap().is_empty());
    let file = toml::Table::from_iter([("deploy".to_owned(), agent("").into())]);
    let path = host.base.join("services/deploy-agent.toml");
    let text = toml::to_string(&file).unwrap();
    host.managed.write(&path, &text, None).unwrap();
    settings.program.insert("deploy-agent".into(), "x".into());
    let wanted = BTreeMap::from([("lander".to_owned(), PathBuf::from("/b"))]);
    assert_eq!(rolled_here(&host, &settings).unwrap(), wanted);
    assert!(way_to_roll("lander").contains("deploy override roll lander@"));
}

#[test]
fn a_refused_manifest_or_artifact_is_named_with_what_is_wrong() {
    use crate::refusal::tests::why;
    let (version, sha256) = ("a".repeat(40), "b".repeat(64));
    let policy = Policy {
        path: "rules/unit.toml".into(),
        sha256,
    };
    let files = BTreeMap::from([("rules/unit.toml".to_owned(), policy)]);
    let versions = BTreeMap::from([(version.clone(), files)]);
    assert_eq!(
        why(manifest_inputs(&versions)),
        "absolute path required: rules/unit.toml"
    );

    let dir = OwnedDir::new("archive").unwrap();
    let host = hub(&dir);
    let mut settings = Settings::default();
    let archive = host.base.join(MANIFESTS);
    private_dir(&archive).unwrap();
    let version = archive.join(version);
    private_dir(&version).unwrap();
    host.check_manifests(&settings).unwrap();
    fs::set_permissions(&version, fs::Permissions::from_mode(0o770)).unwrap();
    let said = format!(
        "unsafe manifest archive entry {at}: unsafe directory {at}: its mode 0770 lets others \
         write it",
        at = version.display()
    );
    assert_eq!(why(host.check_manifests(&settings)), said);
    // Doctor shows the cause too.
    let row = crate::doctor::manifests_row(host.check_manifests(&settings));
    assert_eq!(row.detail, said);

    let path = host.base.join("services/rules.toml");
    fs::write(&path, "new").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    let pin = |text: &str| Pin {
        sha: digest(text.as_bytes()),
        executable: false,
        next: None,
    };
    let key = path.strip_prefix(&host.home).unwrap().to_str().unwrap();
    settings.files.insert(key.into(), pin("new"));
    let check = || verify(&host.managed, &host.base, &host.home, &settings);
    check().unwrap();
    fs::write(&path, "other").unwrap();
    assert_eq!(
        why(check()),
        format!("staged artifact drift: {}", path.display())
    );
    fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();
    assert_eq!(
        why(check()),
        format!(
            "unsafe managed file {}: its mode is 0640, not 0600",
            path.display()
        )
    );
}

#[test]
fn worker_cap_forwards_shares_dir_on_macos_and_leaves_linux_untouched() {
    let empty = toml::Table::new();
    for role in [Role::Hub, Role::Build, Role::Single, Role::Seat] {
        assert_eq!(worker_cap_for(role, &empty), None);
    }

    let cap: toml::Table = toml::from_str(
        "[cap]\nshares_dir = '/Library/hgl-v3/cap-shares'\ntotal_gib = 96\nunit_places = '/opt/units'\n",
    )
    .unwrap();
    // Linux (Hub) keeps only unit_places, untouched.
    let linux = worker_cap_for(Role::Hub, &cap).unwrap();
    assert_eq!(linux.len(), 1);
    assert_eq!(linux["unit_places"].as_str(), Some("/opt/units"));

    // macOS worker roles forward the full [cap] table including shares_dir.
    for role in [Role::Build, Role::Single] {
        let forwarded = worker_cap_for(role, &cap).unwrap();
        assert_eq!(
            forwarded["shares_dir"].as_str(),
            Some("/Library/hgl-v3/cap-shares")
        );
        assert_eq!(forwarded["total_gib"].as_integer(), Some(96));
    }
    assert_eq!(worker_cap_for(Role::Seat, &cap), None);

    // Without unit_places, Linux still gets none while macOS forwards shares_dir.
    let mac_only: toml::Table =
        toml::from_str("[cap]\nshares_dir = '/Library/hgl-v3/cap-shares'\n").unwrap();
    assert_eq!(worker_cap_for(Role::Hub, &mac_only), None);
    assert_eq!(
        worker_cap_for(Role::Build, &mac_only).unwrap()["shares_dir"].as_str(),
        Some("/Library/hgl-v3/cap-shares")
    );
    let blank: toml::Table = toml::from_str("[cap]\n").unwrap();
    assert_eq!(worker_cap_for(Role::Build, &blank), None);
}
