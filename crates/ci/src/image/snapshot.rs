//! Check the lock's apt pins against the dated Ubuntu snapshot's package indexes
//! (hgl-ai#1554).
//!
//! The mirrors drop superseded versions, so a pin only stays installable while the
//! snapshot serves it. This reads the same indexes apt would, offline of any container.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::Path,
    process::{Command, Stdio},
};

use anyhow::{Context, Result, bail};

use super::artifacts::{self, Lock};

const POCKETS: [&str; 3] = ["", "-updates", "-security"];
const COMPONENTS: [&str; 4] = ["main", "restricted", "universe", "multiverse"];

/// Every version an architecture's indexes offer for each package.
pub(crate) type Index = BTreeMap<String, BTreeSet<String>>;

/// Add the `Package`/`Version` pairs of one `Packages` file built for `arch` or `all`.
pub(crate) fn parse(text: &str, arch: &str, index: &mut Index) {
    for stanza in text.split("\n\n") {
        let (mut name, mut version, mut built) = (None, None, None);
        for line in stanza.lines() {
            if let Some((field, value)) = line.split_once(':') {
                match field {
                    "Package" => name = Some(value.trim()),
                    "Version" => version = Some(value.trim()),
                    "Architecture" => built = Some(value.trim()),
                    _ => {}
                }
            }
        }
        if let (Some(name), Some(version), Some(built)) = (name, version, built)
            && (built == arch || built == "all")
        {
            index
                .entry(name.to_owned())
                .or_default()
                .insert(version.to_owned());
        }
    }
}

/// dpkg's order of one character in a version part: `~` first, then the end of the
/// part, then letters, then everything else.
fn order(c: Option<u8>) -> i32 {
    match c {
        None => 0,
        Some(c) if c.is_ascii_digit() => 0,
        Some(c) if c.is_ascii_alphabetic() => i32::from(c),
        Some(b'~') => -1,
        Some(c) => i32::from(c) + 256,
    }
}

/// dpkg's `verrevcmp` for an upstream version or a Debian revision.
fn verrevcmp(a: &str, b: &str) -> Ordering {
    let (a, b) = (a.as_bytes(), b.as_bytes());
    let (mut i, mut j) = (0, 0);
    let digit = |s: &[u8], k: usize| s.get(k).is_some_and(u8::is_ascii_digit);
    while i < a.len() || j < b.len() {
        while (i < a.len() && !digit(a, i)) || (j < b.len() && !digit(b, j)) {
            let (x, y) = (order(a.get(i).copied()), order(b.get(j).copied()));
            if x != y {
                return x.cmp(&y);
            }
            i += 1;
            j += 1;
        }
        while a.get(i) == Some(&b'0') {
            i += 1;
        }
        while b.get(j) == Some(&b'0') {
            j += 1;
        }
        let mut first = Ordering::Equal;
        while digit(a, i) && digit(b, j) {
            if first == Ordering::Equal {
                first = a[i].cmp(&b[j]);
            }
            i += 1;
            j += 1;
        }
        if digit(a, i) {
            return Ordering::Greater;
        }
        if digit(b, j) {
            return Ordering::Less;
        }
        if first != Ordering::Equal {
            return first;
        }
    }
    Ordering::Equal
}

/// Compare two Debian versions (`[epoch:]upstream[-revision]`) as dpkg does.
pub(crate) fn compare(a: &str, b: &str) -> Ordering {
    fn split(v: &str) -> (u64, &str, &str) {
        let (epoch, rest) = match v.split_once(':') {
            Some((e, rest)) => (e.parse().unwrap_or(0), rest),
            None => (0, v),
        };
        let (upstream, revision) = rest.rsplit_once('-').unwrap_or((rest, ""));
        (epoch, upstream, revision)
    }
    let (ea, ua, ra) = split(a);
    let (eb, ub, rb) = split(b);
    ea.cmp(&eb)
        .then_with(|| verrevcmp(ua, ub))
        .then_with(|| verrevcmp(ra, rb))
}

/// The lock's pins for one architecture: the requested packages and both plans.
fn pins(lock: &Lock, arch: &str) -> Result<BTreeSet<(String, String)>> {
    let plan = lock
        .apt_plan
        .get(arch)
        .with_context(|| format!("no apt plan for {arch}"))?;
    Ok([&lock.apt, &lock.build_apt, &plan.tools, &plan.build]
        .into_iter()
        .flat_map(|packages| packages.0.iter().cloned())
        .collect())
}

/// A pin the snapshot does not serve as locked.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Drift {
    pub arch: String,
    pub name: String,
    pub locked: String,
    /// The newest version the snapshot offers, if any.
    pub newest: Option<String>,
    /// Whether the snapshot still serves the locked version.
    pub served: bool,
}

/// Each pin that is missing from the snapshot or has a newer version there.
pub(crate) fn drift(lock: &Lock, arch: &str, index: &Index) -> Result<Vec<Drift>> {
    let mut found = Vec::new();
    for (name, locked) in pins(lock, arch)? {
        let versions = index.get(&name);
        let newest = versions.and_then(|v| v.iter().max_by(|a, b| compare(a, b)).cloned());
        let served = versions.is_some_and(|v| v.contains(&locked));
        if !served || newest.as_ref().is_some_and(|n| compare(n, &locked).is_gt()) {
            found.push(Drift {
                arch: arch.to_owned(),
                name,
                locked,
                newest,
                served,
            });
        }
    }
    Ok(found)
}

/// The decompressed `Packages` file at a URL.
pub(crate) type Fetch<'a> = dyn FnMut(&str) -> Result<String> + 'a;

/// Read every pocket and component of the snapshot for `arch`.
fn index(base: &str, suite: &str, arch: &str, fetch: &mut Fetch) -> Result<Index> {
    let mut index = Index::new();
    for pocket in POCKETS {
        for component in COMPONENTS {
            let url = format!("{base}/dists/{suite}{pocket}/{component}/binary-{arch}/Packages.gz");
            let text = fetch(&url).with_context(|| format!("fetch {url}"))?;
            parse(&text, arch, &mut index);
        }
    }
    Ok(index)
}

/// Check the lock against its snapshot, or against `snapshot` before moving the lock
/// there. Exit 0: every pin served; 1: a pin is missing; 2: the snapshot was
/// unreachable (infrastructure). A newer snapshot also needs the plan's dependency
/// closure, which only apt in the pinned base image can compute.
pub(crate) fn run(lock_path: &Path, snapshot: Option<&str>, fetch: &mut Fetch) -> Result<u8> {
    let (lock, sources) = artifacts::load(lock_path)?;
    let snapshot = snapshot.unwrap_or(&lock.ubuntu_snapshot);
    if !re!(r"^[0-9]{8}T[0-9]{6}Z$").is_match(snapshot) {
        bail!("the snapshot must be a UTC snapshot timestamp");
    }
    let suite = lock
        .ubuntu_suite
        .as_deref()
        .context("the lock names no ubuntu_suite")?;
    let base = format!(
        "{}/{snapshot}",
        artifacts::url(&sources.ubuntu.snapshot, &["https"])?.trim_end_matches('/')
    );
    let mut drifts = Vec::new();
    for platform in &lock.platforms {
        let arch = platform
            .strip_prefix("linux/")
            .with_context(|| format!("unsupported platform {platform}"))?;
        let index = match index(&base, suite, arch, fetch) {
            Ok(index) => index,
            Err(e) => {
                eprintln!("Snapshot {base} unreachable (infrastructure): {e:#}");
                return Ok(2);
            }
        };
        let found = drift(&lock, arch, &index)?;
        println!(
            "{base} {suite} {arch}: {} pins, {} drifted",
            pins(&lock, arch)?.len(),
            found.len()
        );
        drifts.extend(found);
    }
    for d in &drifts {
        println!(
            "{} {} {}={} (snapshot newest: {})",
            if d.served { "newer" } else { "missing" },
            d.arch,
            d.name,
            d.locked,
            d.newest.as_deref().unwrap_or("none")
        );
    }
    Ok(u8::from(drifts.iter().any(|d| !d.served)))
}

/// Download with curl's retries and backoff, then decompress with gzip.
pub(crate) fn curl(url: &str) -> Result<String> {
    let download = Command::new("curl")
        .args([
            "--fail",
            "--silent",
            "--show-error",
            "--location",
            "--proto",
            "=https",
            "--retry",
            "6",
            "--retry-all-errors",
            "--connect-timeout",
            "15",
            "--max-time",
            "300",
            url,
        ])
        .stderr(Stdio::inherit())
        .output()
        .context("start curl")?;
    if !download.status.success() {
        bail!("curl failed: {}", download.status);
    }
    let mut gzip = Command::new("gzip")
        .arg("-dc")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("start gzip")?;
    let mut pipe = gzip.stdin.take().context("gzip stdin")?;
    let writer = std::thread::spawn(move || pipe.write_all(&download.stdout));
    let output = gzip.wait_with_output().context("wait for gzip")?;
    writer
        .join()
        .map_err(|_| anyhow::anyhow!("gzip stdin writer panicked"))?
        .context("write gzip stdin")?;
    if !output.status.success() {
        bail!("gzip failed: {}", output.status);
    }
    String::from_utf8(output.stdout).context("Packages is not UTF-8")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image::build::LOCK;
    use std::fs;

    fn repo() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    #[test]
    fn versions_order_as_dpkg_does() {
        for (a, b) in [
            ("1:2.53.0-1ubuntu1.1", "1:2.53.0-1ubuntu1.2"),
            ("3.5.5-1ubuntu3.7", "3.5.5-1ubuntu3.8"),
            ("3.5.5-1ubuntu3.9", "3.5.5-1ubuntu3.10"),
            ("1.0~rc1-1", "1.0-1"),
            ("1.0-1", "1.0+dfsg-1"),
            ("1.0-1", "1.0a-1"),
            ("9.9-9", "1:0.1-1"),
            ("2.41.3-3ubuntu2.2", "2.41.3-3ubuntu2.2.1"),
            ("12.12ubuntu2.26.04.2", "12.12ubuntu2.26.04.10"),
            ("1.0", "1.0-0.1"),
        ] {
            assert_eq!(compare(a, b), Ordering::Less, "{a} < {b}");
            assert_eq!(compare(b, a), Ordering::Greater, "{b} > {a}");
        }
        for (a, b) in [("1.0-1", "1.0-1"), ("0:1.0-1", "1.0-1"), ("1.00", "1.0")] {
            assert_eq!(compare(a, b), Ordering::Equal, "{a} = {b}");
        }
    }

    const PACKAGES: &str = "Package: git\nArchitecture: amd64\nVersion: 1:2.53.0-1ubuntu1.2\n\
Depends: libc6\n\nPackage: git-man\nArchitecture: all\nVersion: 1:2.53.0-1ubuntu1.2\n\n\
Package: git\nArchitecture: arm64\nVersion: 1:9.9-1\n\n";

    #[test]
    fn indexes_keep_the_architecture_and_all() {
        let mut index = Index::new();
        parse(PACKAGES, "amd64", &mut index);
        parse(
            "Package: git\nArchitecture: amd64\nVersion: 1:2.53.0-1ubuntu1.1\n",
            "amd64",
            &mut index,
        );
        assert_eq!(
            index,
            Index::from([
                (
                    "git".to_owned(),
                    BTreeSet::from([
                        "1:2.53.0-1ubuntu1.1".to_owned(),
                        "1:2.53.0-1ubuntu1.2".to_owned()
                    ])
                ),
                (
                    "git-man".to_owned(),
                    BTreeSet::from(["1:2.53.0-1ubuntu1.2".to_owned()])
                ),
            ])
        );
    }

    /// The real lock, its sources beside it, and a snapshot serving each amd64 pin
    /// except those `change` replaces with another version (or drops for `None`).
    fn fixture(
        change: &[(&str, Option<&str>)],
    ) -> (
        tempfile::TempDir,
        std::path::PathBuf,
        BTreeMap<String, String>,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let lock = tmp.path().join("versions.toml");
        let text = fs::read_to_string(repo().join(LOCK)).unwrap();
        fs::write(
            &lock,
            text.replace("../examples/artifact-sources.toml", "sources.toml"),
        )
        .unwrap();
        fs::copy(
            repo().join("examples/artifact-sources.toml"),
            tmp.path().join("sources.toml"),
        )
        .unwrap();
        let (parsed, _) = artifacts::load(&lock).unwrap();
        let mut served: BTreeMap<String, String> =
            pins(&parsed, "amd64").unwrap().into_iter().collect();
        for (name, version) in change {
            match version {
                Some(v) => served.insert((*name).to_owned(), (*v).to_owned()),
                None => served.remove(*name),
            };
        }
        (tmp, lock, served)
    }

    /// Serve the packages from `-updates/main` and empty indexes elsewhere.
    fn serving<'a>(
        served: &'a BTreeMap<String, String>,
        urls: &'a mut Vec<String>,
    ) -> impl FnMut(&str) -> Result<String> + 'a {
        move |url: &str| {
            urls.push(url.to_owned());
            if !url.contains("-updates/main/binary-amd64/") {
                return Ok(String::new());
            }
            Ok(served
                .iter()
                .map(|(n, v)| format!("Package: {n}\nArchitecture: amd64\nVersion: {v}\n\n"))
                .collect())
        }
    }

    #[test]
    fn the_lock_passes_when_the_snapshot_serves_every_pin() {
        let (_tmp, lock, served) = fixture(&[]);
        let mut urls = Vec::new();
        let code = run(&lock, None, &mut serving(&served, &mut urls)).unwrap();
        assert_eq!(code, 0);
        let (parsed, _) = artifacts::load(&lock).unwrap();
        assert_eq!(urls.len(), POCKETS.len() * COMPONENTS.len());
        assert!(urls.contains(&format!(
            "https://snapshot.ubuntu.com/ubuntu/{}/dists/resolute-security/universe/binary-amd64/Packages.gz",
            parsed.ubuntu_snapshot
        )));
    }

    #[test]
    fn a_superseded_or_absent_pin_fails_and_an_unreachable_snapshot_is_infrastructure() {
        let (_tmp, lock, served) = fixture(&[("git", Some("1:99-1"))]);
        let mut urls = Vec::new();
        assert_eq!(
            run(&lock, None, &mut serving(&served, &mut urls)).unwrap(),
            1
        );
        let (_tmp, lock, served) = fixture(&[("libssl-dev", None)]);
        let mut urls = Vec::new();
        assert_eq!(
            run(&lock, None, &mut serving(&served, &mut urls)).unwrap(),
            1
        );
        let mut down = |_: &str| -> Result<String> { bail!("503 Service Unavailable") };
        assert_eq!(run(&lock, None, &mut down).unwrap(), 2);
        assert!(run(&lock, Some("20261210"), &mut down).is_err());
        let mut urls = Vec::new();
        run(
            &lock,
            Some("20261210T000000Z"),
            &mut serving(&served, &mut urls),
        )
        .unwrap();
        assert!(
            urls.iter()
                .all(|u| u.starts_with("https://snapshot.ubuntu.com/ubuntu/20261210T000000Z/"))
        );
    }
}
