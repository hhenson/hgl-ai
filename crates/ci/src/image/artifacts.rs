//! Resolve pinned image and CI downloads from the selected version lock.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Lock {
    pub artifact_sources: String,
    pub platforms: Vec<String>,
    pub base: String,
    /// The default toolchain first, then those selected by downstream repositories.
    pub rust: Vec<String>,
    pub hgl_ai: String,
    pub nats: String,
    pub claude: String,
    pub codex: String,
    pub agy: String,
    /// Ubuntu packages at the live archive's current versions (hgl-ai#1554).
    pub apt: Vec<String>,
    /// Ubuntu packages for the stage that compiles hgl-ai only.
    pub build_apt: Vec<String>,
    /// A minimum version (dpkg `>=`) for a package that needs a real floor.
    #[serde(default)]
    pub apt_minimum: BTreeMap<String, String>,
    pub nats_sha256: BTreeMap<String, String>,
    pub assets: BTreeMap<String, Assets>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Assets {
    pub agy_asset: String,
    pub agy_sha512: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Sources {
    pub nats_url: String,
    pub base_repository: String,
    pub agy_base: String,
    pub local_image_prefix: String,
    pub ubuntu: Ubuntu,
}

#[derive(Debug, Deserialize)]
pub(crate) struct Ubuntu {
    pub archive_origins: Vec<String>,
    pub ports_origins: Vec<String>,
    pub archive_mirrors: Vec<String>,
    pub ports_mirrors: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Release {
    pub name: String,
    pub url: String,
    pub sha256: String,
}

/// The lock and the artifact sources it names, relative to the lock.
pub(crate) fn load(path: &Path) -> Result<(Lock, Sources)> {
    let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let lock: Lock = toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    check_packages(&lock).with_context(|| format!("check {}", path.display()))?;
    let sources_path = path
        .parent()
        .unwrap_or(Path::new(""))
        .join(&lock.artifact_sources);
    let sources = fs::read_to_string(&sources_path)
        .with_context(|| format!("read {}", sources_path.display()))?;
    let sources =
        toml::from_str(&sources).with_context(|| format!("parse {}", sources_path.display()))?;
    Ok((lock, sources))
}

/// Package names are Debian names, each listed once; every floor names a listed
/// package and is a plain Debian version.
fn check_packages(lock: &Lock) -> Result<()> {
    let mut seen = BTreeSet::new();
    for name in lock.apt.iter().chain(&lock.build_apt) {
        if !re!(r"^[a-z0-9][a-z0-9+.-]+$").is_match(name) {
            bail!("invalid Ubuntu package name {name:?}");
        }
        if !seen.insert(name) {
            bail!("Ubuntu package {name} is listed twice");
        }
    }
    for (name, floor) in &lock.apt_minimum {
        if !seen.contains(name) {
            bail!("apt_minimum names {name:?}, which no apt list installs");
        }
        if !re!(r"^([0-9]+:)?[0-9][A-Za-z0-9.+~-]*$").is_match(floor) {
            bail!("invalid minimum version {floor:?} for {name}");
        }
    }
    Ok(())
}

/// apt-install.sh's words for `names`: `name`, or `name>=floor` where the lock sets one.
pub(crate) fn apt_words(lock: &Lock, names: &[String]) -> String {
    let words: Vec<_> = names
        .iter()
        .map(|name| match lock.apt_minimum.get(name) {
            Some(floor) => format!("{name}>={floor}"),
            None => name.clone(),
        })
        .collect();
    words.join(" ")
}

/// A credential-free, printable URL with one of `schemes` and a host.
pub(crate) fn url<'a>(value: &'a str, schemes: &[&str]) -> Result<&'a str> {
    let valid = value.split_once("://").is_some_and(|(scheme, rest)| {
        let netloc = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = match netloc.strip_prefix('[') {
            Some(v6) => v6.split(']').next().unwrap_or(""),
            None => netloc.split(':').next().unwrap_or(""),
        };
        schemes.iter().any(|s| s.eq_ignore_ascii_case(scheme))
            && !host.is_empty()
            && !netloc.contains('@')
    }) && value.bytes().all(|b| (b'!'..=b'~').contains(&b))
        && !value.contains(['{', '}']);
    if !valid {
        bail!("invalid artifact URL");
    }
    Ok(value)
}

pub(crate) fn nats(lock: &Lock, sources: &Sources, platform: &str) -> Result<Release> {
    let version = &lock.nats;
    if version.is_empty()
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".+-".contains(&b))
    {
        bail!("invalid NATS version");
    }
    let name = format!("nats-server-v{version}-{platform}");
    let checksum = lock
        .nats_sha256
        .get(platform)
        .with_context(|| format!("no NATS SHA-256 for {platform}"))?;
    if !is_hex(checksum, 64) {
        bail!("invalid NATS SHA-256 for {platform}");
    }
    let location = sources
        .nats_url
        .replace("{version}", version)
        .replace("{asset}", &format!("{name}.tar.gz"));
    Ok(Release {
        url: url(&location, &["https"])?.to_owned(),
        name,
        sha256: checksum.to_ascii_lowercase(),
    })
}

/// The apt-install.sh environment: each source family's origins and mirrors.
pub(crate) fn ubuntu_args(sources: &Sources) -> Result<Vec<(String, String)>> {
    let ubuntu = &sources.ubuntu;
    let mut args = Vec::new();
    for (family, origins, mirrors) in [
        ("archive", &ubuntu.archive_origins, &ubuntu.archive_mirrors),
        ("ports", &ubuntu.ports_origins, &ubuntu.ports_mirrors),
    ] {
        if origins.is_empty() || mirrors.is_empty() {
            bail!("missing Ubuntu {family} origins or mirrors");
        }
        for origin in origins {
            url(&format!("https://{origin}"), &["https"])?;
        }
        for mirror in mirrors {
            url(mirror, &["https", "http"])?;
        }
        let upper = family.to_ascii_uppercase();
        args.push((format!("APT_{upper}_ORIGINS"), origins.join(" ")));
        args.push((format!("APT_{upper}_MIRRORS"), mirrors.join(" ")));
    }
    Ok(args)
}

pub(crate) fn is_hex(value: &str, len: usize) -> bool {
    value.len() == len && value.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_lock() -> String {
        fs::read_to_string(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../containers/versions.toml"),
        )
        .unwrap()
    }

    #[test]
    fn packages_keep_the_lock_order_and_carry_only_their_floor() {
        let lock: Lock = toml::from_str(&repo_lock()).unwrap();
        check_packages(&lock).unwrap();
        let dev = lock.apt.iter().position(|n| n == "libarrow-dev").unwrap();
        assert_eq!(lock.apt[dev + 1], "libarrow-acero-dev");
        // hgl-ai#1554: no exact version anywhere; a floor only where the lock sets one.
        let words = apt_words(&lock, &lock.apt);
        for word in words.split(' ') {
            match word.split_once(">=") {
                Some((name, floor)) => assert_eq!(lock.apt_minimum[name], floor),
                None => assert!(!word.contains('='), "{word}"),
            }
        }
        let small: Lock = toml::from_str(
            &repo_lock().replace("[apt_minimum]", "[apt_minimum]\ngit = \"1:2.53\""),
        )
        .unwrap();
        assert_eq!(
            apt_words(&small, &["b".into(), "git".into(), "a".into()]),
            "b git>=1:2.53 a"
        );
    }

    #[test]
    fn package_lists_reject_bad_names_repeats_and_stray_floors() {
        let text = repo_lock();
        for (from, to, error) in [
            ("\"git\",", "\"Git\",", "invalid Ubuntu package name"),
            ("\"git\",", "\"git\", \"git\",", "listed twice"),
            ("\"file\"", "\"file\", \"git\"", "listed twice"),
            (
                "[apt_minimum]",
                "[apt_minimum]\nzsh = \"5\"",
                "no apt list installs",
            ),
            (
                "[apt_minimum]",
                "[apt_minimum]\ngit = \"2; rm\"",
                "invalid minimum version",
            ),
        ] {
            assert!(text.contains(from), "{from}");
            let lock: Lock = toml::from_str(&text.replacen(from, to, 1)).unwrap();
            let err = check_packages(&lock).unwrap_err().to_string();
            assert!(err.contains(error), "{to}: {err}");
        }
        let old = format!("ubuntu_snapshot = \"20261201T000000Z\"\n{text}");
        assert!(toml::from_str::<Lock>(&old).is_err());
    }

    #[test]
    fn urls_need_a_scheme_a_host_and_no_credentials_or_templates() {
        for good in [
            "https://example.com/a",
            "https://example.com:8443/a?b#c",
            "HTTPS://example.com",
            "https://[::1]/x",
        ] {
            assert!(url(good, &["https"]).is_ok(), "{good}");
        }
        for bad in [
            "http://example.com/a",
            "https:example.com",
            "https:///path",
            "https://user@example.com/",
            "https://user:pw@example.com/",
            "https://example.com/a b",
            "https://example.com/{asset}",
            "https://example.com/é",
        ] {
            assert!(url(bad, &["https"]).is_err(), "{bad}");
        }
        assert!(url("http://mirror.example", &["https", "http"]).is_ok());
    }
}
