use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::Path;

use anyhow::{Context as _, ensure};
use hgl_ai_config::{AccountPaths, Config, HubAuth};
use hgl_ai_gh::Settings;
use hgl_ai_proto::{Seat, dispatch_hold::check_host};
use toml_edit::{Array, DocumentMut, InlineTable, Item, table, value};

use crate::cmd::client::relabel::guard_config_edit;

// Lock a stable sidecar across config replacement. Bridges can keep reading
// and reloading the configuration while seat edits serialize.
pub(super) fn lock_config(path: &Path) -> anyhow::Result<File> {
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("seat.lock"))
        .context("opening the seat configuration lock")?;
    lock.try_lock().context("locking the seat configuration")?;
    Ok(lock)
}

pub(super) fn register(path: &Path, host: &str, seat: &Seat) -> anyhow::Result<()> {
    check_host(host).map_err(anyhow::Error::msg)?;
    let _relabel = guard_config_edit(path).context("guarding the review verifier configuration")?;
    let _lock = lock_config(path)?;
    let text = fs::read_to_string(path).context("reading the review verifier configuration")?;
    let account = AccountPaths::current();
    let mut cfg = Config::parse_at(&text, path, &account).map_err(|_| {
        anyhow::anyhow!("invalid review verifier configuration; run hgl-ai config check")
    })?;
    let mut doc: DocumentMut = text
        .parse()
        .map_err(|_| anyhow::anyhow!("cannot edit [fleet.bridge_hosts] in this configuration"))?;
    // The editor can run under a different account from the verifier.
    // Accept only paths supplied by the file, including for the server fallback.
    if let Some(registry) = &cfg.fleet.review_registry {
        ensure!(
            registry.is_absolute(),
            "set an absolute fleet.review_registry"
        );
    } else if cfg
        .server
        .as_ref()
        .is_some_and(|server| server.auth == HubAuth::Users)
    {
        let absolute = doc
            .get("paths")
            .and_then(|paths| paths.get("data_dir"))
            .and_then(Item::as_str)
            .is_some_and(|dir| Path::new(dir).is_absolute());
        ensure!(
            absolute,
            "set an absolute fleet.review_registry or an explicit absolute paths.data_dir"
        );
    }
    let changed = cfg
        .fleet
        .bridge_hosts
        .entry(host.to_owned())
        .or_default()
        .insert(seat.clone());
    let settings = Settings::from_config(&cfg)?;
    ensure!(
        *seat != settings.controller && *seat != settings.coord_seat,
        "{seat} is a review assigner in this configuration"
    );
    let publishers = &settings.review_publishers;
    ensure!(
        publishers.host(seat) == Some(host),
        "{seat} has conflicting placement in [fleet.bridge_hosts] or the verifier's local seats"
    );
    ensure!(
        publishers
            .keys(&settings.controller, &settings.coord_seat)
            .contains_key(seat),
        "cannot register {seat} on {host}: {}",
        publishers.why_absent(seat)
    );
    if changed {
        add_placement(&mut doc, host, seat)?;
        let updated = doc.to_string();
        let updated_cfg = Config::parse_at(&updated, path, &account).map_err(|_| {
            anyhow::anyhow!("the new bridge placement would produce an invalid configuration")
        })?;
        ensure!(
            updated_cfg.fleet.bridge_hosts == cfg.fleet.bridge_hosts,
            "the new bridge placement would change other registrations"
        );
        save(path, &updated)?;
    }
    println!("registered {seat} on {host} in {}", path.display());
    Ok(())
}

fn add_placement(doc: &mut DocumentMut, host: &str, seat: &Seat) -> anyhow::Result<()> {
    let fleet = doc.entry("fleet").or_insert(table());
    let new_bridges = if fleet.is_inline_table() {
        value(InlineTable::new())
    } else {
        table()
    };
    let bridges = fleet
        .as_table_like_mut()
        .context("fleet is not a table")?
        .entry("bridge_hosts")
        .or_insert(new_bridges)
        .as_table_like_mut()
        .context("fleet.bridge_hosts is not a table")?;
    let seats = bridges
        .entry(host)
        .or_insert(value(Array::new()))
        .as_array_mut()
        .context("bridge seats are not an array")?;
    seats.push(seat.as_str());
    Ok(())
}

fn save(path: &Path, text: &str) -> anyhow::Result<()> {
    let metadata = fs::metadata(path)?;
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(text.as_bytes())?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, fchown};
        let current = temp.as_file().metadata()?;
        if (current.uid(), current.gid()) != (metadata.uid(), metadata.gid()) {
            fchown(temp.as_file(), Some(metadata.uid()), Some(metadata.gid()))
                .context("preserving verifier configuration ownership")?;
        }
    }
    temp.as_file().set_permissions(metadata.permissions())?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser as _;
    use hgl_ai_bus::privilege::Inventory;
    use std::path::PathBuf;

    const BRIDGE_USER: &str = "[[user]]\nname = 'worker'\nrole = 'seat'\nnkey = 'worker-key'\n";
    const ADD_REVIEWER: &[&str] = &[
        "add",
        "r3",
        "--role",
        "reviewer",
        "--runtime",
        "codex",
        "--model",
        "gpt-6.2-sol",
    ];

    fn fixture(verifier: &Path, rows: &str) -> (PathBuf, String) {
        let registry = verifier.join("registry.toml");
        let path = verifier.join("verifier.toml");
        let text = format!(
            "host = 'verifier' # preserve the profile\n[fleet]\nreview_registry = {}\n[fleet.bridge_hosts]\n{rows}",
            toml_edit::Value::from(registry.to_str().unwrap())
        );
        fs::write(&path, &text).unwrap();
        fs::write(registry, BRIDGE_USER).unwrap();
        (path, text)
    }

    fn run_seat(path: &Path, account: &Path, args: &[&str]) -> anyhow::Result<i32> {
        let argv = ["hgl-ai", "--config", path.to_str().unwrap(), "seat"];
        let cli = crate::Cli::try_parse_from(argv.into_iter().chain(args.iter().copied())).unwrap();
        let crate::Command::Seat(args) = cli.command else {
            unreachable!()
        };
        let ctx = crate::cmd::Ctx {
            config_path: cli.config,
            json: false,
        };
        super::super::run_with_seat_check(&ctx, args, |cfg| {
            Inventory::scan(cfg, account, None, |name| Ok(PathBuf::from(name)))?
                .check_bridge(cfg, Path::new(&cfg.hub.token_file))
        })
    }

    #[test]
    fn registration_adds_only_the_new_placement_and_is_repeatable() {
        let root = tempfile::tempdir().unwrap();
        let (path, _) = fixture(root.path(), "worker = ['r1']\nother = ['r2']\n");
        let seat = Seat::new("r3").unwrap();
        let original = Settings::from_config(&Config::load(&path).unwrap()).unwrap();
        assert_eq!(original.review_publishers.host(&seat), None);
        register(&path, "worker", &seat).unwrap();
        let edited = fs::read_to_string(&path).unwrap();
        assert!(edited.contains("# preserve the profile"));
        assert!(edited.contains("other = ['r2']"));
        let settings = Settings::from_config(&Config::load(&path).unwrap()).unwrap();
        let keys = settings
            .review_publishers
            .keys(&settings.controller, &settings.coord_seat);
        assert_eq!(keys[&seat], ["worker-key"]);
        assert_eq!(keys[&Seat::new("r1").unwrap()], ["worker-key"]);
        assert_eq!(settings.review_publishers.host(&seat), Some("worker"));
        register(&path, "worker", &seat).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), edited);
    }

    #[test]
    fn registration_refuses_conflicting_placements_and_missing_or_revoked_users() {
        let root = tempfile::tempdir().unwrap();
        let seat = Seat::new("r3").unwrap();
        let (path, text) = fixture(root.path(), "other = ['r3']\n");
        let error = register(&path, "worker", &seat).unwrap_err().to_string();
        assert!(error.contains("conflicting placement"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), text);

        let (path, text) = fixture(root.path(), "worker = ['r1']\n");
        for registry in [
            "user = []".to_owned(),
            format!("{BRIDGE_USER}[[revoking]]\nname = 'worker'\nnkey = 'worker-key'"),
        ] {
            fs::write(root.path().join("registry.toml"), registry).unwrap();
            let error = register(&path, "worker", &seat).unwrap_err().to_string();
            assert!(
                error.contains("hgl-ai server user add --role seat"),
                "{error}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
    }

    #[test]
    fn first_registration_preserves_inline_fleet() {
        let root = tempfile::tempdir().unwrap();
        let (path, _) = fixture(root.path(), "");
        let registry = toml_edit::Value::from(root.path().join("registry.toml").to_str().unwrap());
        fs::write(
            &path,
            format!(
                "host = 'verifier'\nfleet = {{ review_registry = {registry} }} # keep inline\n"
            ),
        )
        .unwrap();
        let seat = Seat::new("r3").unwrap();
        register(&path, "worker", &seat).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("# keep inline"));
        assert!(Config::load(&path).unwrap().fleet.bridge_hosts["worker"].contains(&seat));
        register(&path, "worker", &seat).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn server_registry_fallback_needs_an_explicit_absolute_path() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("verifier.toml");
        let seat = Seat::new("r3").unwrap();
        let server = hgl_ai_config::Server {
            auth: HubAuth::Users,
            ..Default::default()
        };
        let base = format!(
            "host = 'verifier'\n[server]\n{}",
            toml::to_string(&server).unwrap()
        );
        for text in [
            base.clone(),
            format!("{base}\n[paths]\nwork_root = 'work'\ndata_dir = '~/data'\n"),
            format!("{base}\n[fleet]\nreview_registry = 'registry.toml'\n"),
        ] {
            fs::write(&path, &text).unwrap();
            let error = register(&path, "worker", &seat).unwrap_err().to_string();
            assert!(
                error.contains("set an absolute fleet.review_registry"),
                "{error}"
            );
            assert_eq!(fs::read_to_string(&path).unwrap(), text);
        }
        let dir = toml_edit::Value::from(root.path().to_str().unwrap());
        fs::write(
            &path,
            format!("{base}\n[paths]\nwork_root = 'work'\ndata_dir = {dir}\n"),
        )
        .unwrap();
        fs::write(root.path().join("hub-users.toml"), BRIDGE_USER).unwrap();
        register(&path, "worker", &seat).unwrap();
        assert!(Config::load(&path).unwrap().fleet.bridge_hosts["worker"].contains(&seat));
    }

    #[test]
    fn registration_refuses_an_active_or_interrupted_relabel() {
        let root = tempfile::tempdir().unwrap();
        let (path, before) = fixture(root.path(), "worker = ['r1']\n");
        let seat = Seat::new("r3").unwrap();
        let exclusive = File::open(root.path()).unwrap();
        exclusive.try_lock().unwrap();
        let error = register(&path, "worker", &seat).unwrap_err();
        assert!(format!("{error:#}").contains("client relabel is in progress"));
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        drop(exclusive);

        let journal = root.path().join("verifier.toml.relabel");
        fs::write(&journal, "{}").unwrap();
        let error = register(&path, "worker", &seat).unwrap_err();
        assert!(format!("{error:#}").contains("interrupted client relabel"));
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
        fs::remove_file(&journal).unwrap();
        register(&path, "worker", &seat).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn seat_add_and_remove_keep_the_selected_config_and_its_token_default() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let account = root.path().join("account");
        let selected_dir = root.path().join("selected");
        let target_dir = root.path().join("target");
        fs::create_dir(&selected_dir).unwrap();
        fs::create_dir(&target_dir).unwrap();
        let selected = selected_dir.join("config.toml");
        let target = target_dir.join("base.toml");
        let before = "host = 'worker'\n";
        fs::write(&target, before).unwrap();
        symlink(&target, &selected).unwrap();
        run_seat(&selected, &account, ADD_REVIEWER).unwrap();
        let edited = Config::load(&selected).unwrap();
        assert!(edited.seat("r3").is_some());
        assert_eq!(
            Path::new(&edited.hub.token_file),
            selected_dir.join("hub.token")
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), before);

        fs::remove_file(&selected).unwrap();
        let before = format!(
            "{before}\n[[seat]]\nname = 'r3'\nrole = 'reviewer'\nruntime = 'codex'\nmodel = 'gpt-6.2-sol'\n"
        );
        fs::write(&target, &before).unwrap();
        symlink(&target, &selected).unwrap();
        run_seat(&selected, &account, &["remove", "r3"]).unwrap();
        let edited = Config::load(&selected).unwrap();
        assert!(edited.seat("r3").is_none());
        assert_eq!(
            Path::new(&edited.hub.token_file),
            selected_dir.join("hub.token")
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), before);
    }

    #[tokio::test(start_paused = true)]
    async fn seat_add_retries_registration_after_a_verifier_failure() {
        let root = tempfile::tempdir().unwrap();
        let bridge = root.path().join("worker.toml");
        fs::write(&bridge, "host = 'worker'\n").unwrap();
        let verifier = root.path().join("verifier.toml");
        let account = root.path().join("account");
        let mut args = ADD_REVIEWER.to_vec();
        args.extend(["--review-config", verifier.to_str().unwrap()]);
        let error = run_seat(&bridge, &account, &args).unwrap_err().to_string();
        assert!(error.contains("Retry the same seat add command"), "{error}");
        assert!(Config::load(&bridge).unwrap().seat("r3").is_some());
        fixture(root.path(), "worker = ['r1']\n");
        run_seat(&bridge, &account, &args).unwrap();
        let registered = Config::load(&verifier).unwrap();
        assert!(registered.fleet.bridge_hosts["worker"].contains(&Seat::new("r3").unwrap()));
        assert_eq!(Config::load(&bridge).unwrap().seats.len(), 1);
    }
}
