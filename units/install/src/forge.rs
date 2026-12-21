//! Offline side of v2's Forgejo and hub backup. Retain the existing forge.
//! Accept an operator-supplied dump and a cold snapshot, never stop a live
//! process or import into an installed instance.
pub mod rights;
mod store;
use crate::files;
use anyhow::{Result, ensure};
use rights::{ForgeRole, PROBES};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::Path,
};
use store::Inventory;

pub(crate) fn check_established(store: &Path) -> Result<()> {
    let root = store.join("jetstream/HUB/streams");
    for stream in store::required_streams()? {
        for file in ["meta.inf", "meta.sum"] {
            ensure!(
                root.join(&stream)
                    .join(file)
                    .symlink_metadata()
                    .is_ok_and(|m| m.is_file() && m.len() > 0),
                "missing established stream {stream}, restore the hub store"
            );
        }
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Report {
    role: ForgeRole,
    statuses: std::collections::BTreeMap<String, u16>,
}

pub fn check(report: Report) -> Result<()> {
    ensure!(
        report.statuses.len() == PROBES.len(),
        "incomplete rights report"
    );
    let mut seen = vec![];
    for p in PROBES {
        let code = report
            .statuses
            .get(p.scope)
            .ok_or_else(|| anyhow::anyhow!("missing {}", p.scope))?;
        seen.push((*p, rights::classify(p, *code)));
    }
    let d = rights::compare(report.role, &seen);
    ensure!(d.is_clean(), "scope drift for {}: {d:?}", report.role);
    report!(
        "{} scope observations match, unprobed: {}",
        report.role,
        rights::UNPROBED.join(", ")
    );
    Ok(())
}

fn source(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.nlink() == 1 && m.uid() == unsafe { libc::geteuid() },
        "unsafe snapshot file"
    );
    Ok(file)
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut source(path)?, &mut hash)?;
    Ok(format!("{:x}", hash.finalize()))
}

// Capture and recovery use the same verified, no-overwrite copy. The source
// is a frozen, private directory containing forge.zip and store/, never an
// application root. A partial copy is not a confirmed backup.
pub fn backup(src: &Path, dst: &Path, expected: Option<&str>) -> Result<()> {
    let from = files::directory(src, false)?;
    let to = files::directory(dst, false)?;
    let from = files::DirectoryLock::acquire(from)?;
    let to = files::DirectoryLock::acquire(to)?;
    let src = src.canonicalize()?;
    let dst = dst.canonicalize()?;
    ensure!(
        !src.starts_with(&dst) && !dst.starts_with(&src) && fs::read_dir(&dst)?.next().is_none(),
        "need a separate empty private destination"
    );
    let store = src.join("store");
    files::directory(&store, false)?;
    let inventory = Inventory::read(&store)?;
    inventory.verify_hub(&store)?;
    let mut sums = std::collections::BTreeMap::new();
    let dump = source(&src.join("forge.zip"))?.metadata()?;
    ensure!(
        dump.len() > 0 && dump.mode() & 0o7777 == 0o600,
        "need a private Forgejo dump"
    );
    for name in std::iter::once(std::path::PathBuf::from("forge.zip"))
        .chain(inventory.0.keys().map(|n| Path::new("store").join(n)))
    {
        sums.insert(name.clone(), sha256_file(&src.join(&name))?);
    }
    let bytes = serde_json::to_vec(&sums)?;
    let digest = crate::client::digest(&bytes);
    if let Some(pin) = expected {
        ensure!(
            digest == pin && files::read_at(&from, "manifest.json", 64 << 20)? == bytes,
            "backup verification failed"
        );
    }
    for (name, sha) in &sums {
        let origin = src.join(name);
        let target = dst.join(name);
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(target.parent().unwrap())?;
        let mut out = File::options()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .open(&target)?;
        io::copy(&mut source(&origin)?, &mut out)?;
        out.sync_all()?;
        ensure!(
            sha256_file(&target)? == *sha && sha256_file(&origin)? == *sha,
            "snapshot changed"
        );
    }
    fs::set_permissions(dst.join("store"), fs::Permissions::from_mode(0o700))?;
    inventory.verify_capture("copy", &Inventory::read(&dst.join("store"))?)?;
    inventory.verify_capture("source", &Inventory::read(&store)?)?;
    let mut out = File::options()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(dst.join("manifest.json"))?;
    io::Write::write_all(&mut out, &bytes)?;
    out.sync_all()?;
    to.sync_all()?;
    report!("verified manifest {digest}");
    Ok(())
}
use std::os::unix::fs::PermissionsExt;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn missing_unclear_and_excess_rights_are_refused() {
        let mut statuses = std::collections::BTreeMap::new();
        for p in PROBES {
            statuses.insert(
                p.scope.to_string(),
                if rights::row(ForgeRole::Builder).grants(p.scope) {
                    p.allowed[0]
                } else {
                    403
                },
            );
        }
        let report = |s| Report {
            role: ForgeRole::Builder,
            statuses: s,
        };
        check(report(statuses.clone())).unwrap();
        for status in [422, 503] {
            statuses.insert("write:issue".into(), status);
            assert!(check(report(statuses.clone())).is_err());
        }
        statuses.remove("write:issue");
        assert!(check(report(statuses)).is_err());
    }
    #[cfg(feature = "integration")]
    #[test]
    fn backup_copies_forge_dump_and_hub_store_off_host_and_verifies_restore() -> Result<()> {
        let root = hgl_ai_kit::testing::hub_process::OwnedDir::new("cold")?;
        let dir = |name: &str| -> Result<_> {
            let p = root.path().join(name);
            files::directory(&p, true)?;
            Ok(p)
        };
        let src = dir("source")?;
        let off = dir("mounted")?;
        let restored = dir("restored")?;
        let store = dir("source/store")?;
        let streams = store.join("jetstream/HUB/streams");
        for name in store::required_streams()? {
            let d = streams.join(name);
            fs::create_dir_all(&d)?;
            for meta in ["meta.inf", "meta.sum"] {
                fs::write(d.join(meta), "header")?;
            }
        }
        let dump = src.join("forge.zip");
        fs::write(&dump, "dump")?;
        fs::set_permissions(dump, fs::Permissions::from_mode(0o600))?;
        assert!(backup(&src, &off, None).is_err());
        let records = streams.join("KV_doc_state/msgs");
        fs::create_dir(&records)?;
        fs::write(records.join("1.blk"), "records")?;
        backup(&src, &off, None)?;
        let sha = sha256_file(&off.join("manifest.json"))?;
        backup(&off, &restored, Some(&sha))?;
        crate::managed::Managed::new(&restored, restored.metadata()?.uid())
            .check_store(&restored)?;
        assert_eq!(fs::read(restored.join("forge.zip"))?, b"dump");
        fs::write(off.join("forge.zip"), "lost")?;
        let bad = dir("bad")?;
        assert!(backup(&off, &bad, Some(&sha)).is_err());
        assert!(fs::read_dir(&bad)?.next().is_none());
        Ok(())
    }
}
