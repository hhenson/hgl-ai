//! Resolve pinned image and CI downloads from the selected version lock.

use std::{collections::BTreeMap, fmt, fs, path::Path};

use anyhow::{Context, Result, bail};
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};

/// Package pins in the lock's order, which the build arguments keep.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Packages(pub Vec<(String, String)>);

impl Packages {
    pub(crate) fn names(&self) -> impl Iterator<Item = &String> {
        self.0.iter().map(|(name, _)| name)
    }

    pub(crate) fn to_map(&self) -> BTreeMap<String, String> {
        self.0.iter().cloned().collect()
    }

    /// `name=version` words for apt-install.sh.
    pub(crate) fn args(&self) -> String {
        let pins: Vec<_> = self.0.iter().map(|(n, v)| format!("{n}={v}")).collect();
        pins.join(" ")
    }
}

impl<'de> Deserialize<'de> for Packages {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Ordered;
        impl<'de> Visitor<'de> for Ordered {
            type Value = Packages;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a table of package versions")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Packages, A::Error> {
                let mut pins = Vec::new();
                while let Some(pin) = map.next_entry()? {
                    pins.push(pin);
                }
                Ok(Packages(pins))
            }
        }
        deserializer.deserialize_map(Ordered)
    }
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Lock {
    pub artifact_sources: String,
    pub platforms: Vec<String>,
    pub ubuntu_snapshot: String,
    /// The base image's suite, for `image check-snapshot`.
    #[serde(default)]
    pub ubuntu_suite: Option<String>,
    pub base: String,
    /// The default toolchain first, then those selected by downstream repositories.
    pub rust: Vec<String>,
    pub hgl_ai: String,
    pub nats: String,
    pub claude: String,
    pub codex: String,
    pub agy: String,
    pub apt: Packages,
    pub build_apt: Packages,
    pub apt_plan: BTreeMap<String, AptPlan>,
    pub nats_sha256: BTreeMap<String, String>,
    pub assets: BTreeMap<String, Assets>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct AptPlan {
    pub tools: Packages,
    pub build: Packages,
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
    pub snapshot: String,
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

/// The apt-install.sh environment: the snapshot base and each source family.
pub(crate) fn ubuntu_args(sources: &Sources) -> Result<Vec<(String, String)>> {
    let ubuntu = &sources.ubuntu;
    let mut args = vec![(
        "APT_SNAPSHOT_BASE".to_owned(),
        url(&ubuntu.snapshot, &["https"])?.to_owned(),
    )];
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

    #[test]
    fn package_pins_keep_the_lock_order() {
        let lock: Lock = toml::from_str(
            &fs::read_to_string(
                Path::new(env!("CARGO_MANIFEST_DIR")).join("../../containers/versions.toml"),
            )
            .unwrap(),
        )
        .unwrap();
        let names: Vec<_> = lock.apt.names().map(String::as_str).collect();
        let dev = names.iter().position(|&n| n == "libarrow-dev").unwrap();
        assert_eq!(names[dev + 1], "libarrow-acero-dev");
        let pins: Packages = toml::from_str("b = \"1\"\na = \"2\"\n").unwrap();
        assert_eq!(pins.args(), "b=1 a=2");
        assert_eq!(pins.to_map().into_iter().next().unwrap().0, "a");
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
