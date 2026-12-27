use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::Path;

use anyhow::{Context as _, ensure};
use hgl_ai_config::{AccountPaths, Config};
use hgl_ai_gh::Settings;
use hgl_ai_proto::{Seat, dispatch_hold::check_host};
use toml_edit::{Array, DocumentMut, table, value};

// Lock a stable sidecar across config replacement. Bridges can keep reading
// and reloading the configuration while seat edits serialize.
pub(super) fn lock_config(path: &Path) -> anyhow::Result<File> {
    let path = fs::canonicalize(path).context("locating the seat configuration")?;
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
    let path = fs::canonicalize(path).context("locating the review verifier configuration")?;
    let _lock = lock_config(&path)?;
    let text = fs::read_to_string(&path).context("reading the review verifier configuration")?;
    let mut cfg = Config::parse_at(&text, &path, &AccountPaths::current()).map_err(|_| {
        anyhow::anyhow!("invalid review verifier configuration; run hgl-ai config check")
    })?;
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
        let updated = add_placement(&text, host, seat)?;
        let updated_cfg =
            Config::parse_at(&updated, &path, &AccountPaths::current()).map_err(|_| {
                anyhow::anyhow!("the new bridge placement would produce an invalid configuration")
            })?;
        ensure!(
            updated_cfg.fleet.bridge_hosts == cfg.fleet.bridge_hosts,
            "the new bridge placement would change other registrations"
        );
        save(&path, &updated)?;
    }
    println!("registered {seat} on {host} in {}", path.display());
    Ok(())
}

fn add_placement(text: &str, host: &str, seat: &Seat) -> anyhow::Result<String> {
    let mut doc: DocumentMut = text
        .parse()
        .map_err(|_| anyhow::anyhow!("cannot edit [fleet.bridge_hosts] in this configuration"))?;
    let fleet = doc
        .entry("fleet")
        .or_insert(table())
        .as_table_like_mut()
        .context("fleet is not a table")?;
    let bridges = fleet
        .entry("bridge_hosts")
        .or_insert(table())
        .as_table_like_mut()
        .context("fleet.bridge_hosts is not a table")?;
    let seats = bridges
        .entry(host)
        .or_insert(value(Array::new()))
        .as_array_mut()
        .context("bridge seats are not an array")?;
    seats.push(seat.as_str());
    Ok(doc.to_string())
}

fn save(path: &Path, text: &str) -> anyhow::Result<()> {
    let metadata = fs::metadata(path)?;
    let mut temp =
        tempfile::NamedTempFile::new_in(path.parent().context("missing config directory")?)?;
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

    const BRIDGE_USER: &str = "[[user]]\nname = 'worker'\nrole = 'seat'\nnkey = 'worker-key'\n";

    fn fixture(verifier: &Path, rows: &str) -> (std::path::PathBuf, String) {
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

    #[tokio::test(start_paused = true)]
    async fn seat_add_retries_registration_after_a_verifier_failure() {
        let root = tempfile::tempdir().unwrap();
        let bridge = root.path().join("worker.toml");
        Config::new("worker").save(&bridge).unwrap();
        let verifier = root.path().join("verifier.toml");
        let run = || async {
            let cli = crate::Cli::try_parse_from([
                "hgl-ai",
                "--config",
                bridge.to_str().unwrap(),
                "seat",
                "add",
                "r3",
                "--role",
                "reviewer",
                "--runtime",
                "codex",
                "--model",
                "gpt-6.2-sol",
                "--review-config",
                verifier.to_str().unwrap(),
            ])
            .unwrap();
            let crate::Command::Seat(args) = cli.command else {
                unreachable!()
            };
            let ctx = crate::cmd::Ctx {
                config_path: cli.config,
                json: false,
            };
            super::super::run(&ctx, args).await
        };
        let error = run().await.unwrap_err().to_string();
        assert!(error.contains("Retry the same seat add command"), "{error}");
        assert!(Config::load(&bridge).unwrap().seat("r3").is_some());
        fixture(root.path(), "worker = ['r1']\n");
        run().await.unwrap();
        let registered = Config::load(&verifier).unwrap();
        assert!(registered.fleet.bridge_hosts["worker"].contains(&Seat::new("r3").unwrap()));
        assert_eq!(Config::load(&bridge).unwrap().seats.len(), 1);
    }
}
