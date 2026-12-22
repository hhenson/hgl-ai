//! Offline side of v2's Forgejo and hub backup. Retain the existing forge.
//! Accept an operator-supplied dump and a cold snapshot, never stop a live
//! process or import into an installed instance.
pub mod adopt;
pub mod backup;
mod ini;
pub mod rights;
mod service;
mod storage;
mod store;
use anyhow::{Result, ensure};
use rights::{ForgeRole, PROBES};
use serde::Deserialize;
use std::path::Path;

// Go's net/url rejects malformed percent escapes in paths. The WHATWG
// URL parser alone preserves them, so check the original spelling.
fn valid_escapes(value: &str) -> bool {
    value.split('%').skip(1).all(|part| {
        part.as_bytes()
            .get(..2)
            .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
    })
}

/// The repositories and the SQLite database that the forge's settings name.
/// Say nothing else of that file: it holds secrets.
pub(crate) fn places(text: &str) -> Result<(std::path::PathBuf, std::path::PathBuf)> {
    let ini = ini::Ini::parse(text)?;
    ensure!(
        ini.get("database", "DB_TYPE") == Some("sqlite3"),
        "the forge does not use SQLite, which the receiver needs"
    );
    let path = |section: &str, key: &str| -> Result<std::path::PathBuf> {
        ini.get(section, key)
            .filter(|p| p.starts_with('/'))
            .map(Into::into)
            .ok_or_else(|| {
                anyhow::anyhow!("the forge's settings give no full path in [{section}] {key}")
            })
    };
    Ok((path("repository", "ROOT")?, path("database", "PATH")?))
}

/// Forgejo sends no webhook to its own host unless its settings allow that.
pub(crate) fn webhook_hosts(text: &str) -> Result<Option<String>> {
    let ini = ini::Ini::parse(text)?;
    Ok(ini.get("webhook", "ALLOWED_HOST_LIST").map(str::to_owned))
}

/// `new` names the units whose bucket this installation has yet to make.
pub(crate) fn check_established(
    store: &Path,
    layout: &hgl_ai_kit::testing::layout::Layout,
    new: &std::collections::BTreeSet<String>,
) -> Result<()> {
    let root = store.join("jetstream/HUB/streams");
    let new: Vec<_> = new.iter().map(|u| store::stream_of(u)).collect();
    for stream in store::streams(layout) {
        if new.contains(&stream) {
            continue;
        }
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
}
