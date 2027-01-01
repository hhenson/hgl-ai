//! The files of a release in the directory of a run.

use std::{collections::BTreeMap, fs, io, path::Path};

use anyhow::{Context as _, Result, ensure};
use sha2::{Digest as _, Sha256};

use crate::assets::{Files, Manifest};

/// The checksum of a file, which is read and not held.
pub(super) fn sum(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut hash)?;
    let hash = hash.finalize();
    Ok(hash.iter().map(|b| format!("{b:02x}")).collect())
}

/// Each file of the release as it is there now.
pub(super) fn manifest(dir: &Path, files: &Files) -> Result<Manifest> {
    let mut manifest = Manifest::new();
    for name in files.names() {
        let path = dir.join(&name);
        let has = path.metadata().is_ok_and(|held| held.len() > 0);
        ensure!(has, "{name} is missing or empty");
        manifest.insert(name, sum(&path)?);
    }
    Ok(manifest)
}

/// As `sha256sum` prints it.
pub(super) fn shown(manifest: &Manifest) -> String {
    let lines = manifest
        .iter()
        .map(|(name, sum)| format!("{sum}  {name}\n"));
    lines.collect()
}

pub(super) fn parsed(text: &str) -> Result<Manifest> {
    let lines = text.lines().filter(|line| !line.is_empty());
    let lines = lines.map(|line| {
        let (sum, name) = line.split_once("  ")?;
        Some((name.to_owned(), sum.to_owned()))
    });
    let manifest: Option<Manifest> = lines.collect();
    manifest.context("VERIFIED_MANIFEST is no list of checksums")
}

/// The checksum of each archive by its target, from the file beside it, which has to name it.
pub(super) fn sums(dir: &Path, files: &Files) -> Result<BTreeMap<String, String>> {
    let mut sums = BTreeMap::new();
    for (target, archive) in &files.archives {
        let side = format!("{archive}.sha256");
        let text = fs::read_to_string(dir.join(&side));
        let text = text.with_context(|| format!("no checksum of {archive}"))?;
        let mut words = text.split_whitespace();
        let sum = words.next().unwrap_or_default();
        let plain = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        ensure!(
            sum.len() == 64 && sum.bytes().all(plain),
            "{side} holds no SHA-256"
        );
        // A `*` before the name marks a file that was read as binary.
        let of = words.next().unwrap_or_default();
        let of = of.strip_prefix('*').unwrap_or(of);
        ensure!(of == archive, "{side} is of '{of}'");
        sums.insert(target.clone(), sum.to_owned());
    }
    Ok(sums)
}
