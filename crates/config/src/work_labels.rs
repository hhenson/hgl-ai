//! Repository work labels. Legacy spellings are read aliases for one release.
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorkLabel {
    Ready,
    Priority,
    Claimed,
    Blocked,
    PrReady,
}

impl WorkLabel {
    pub const ALL: [Self; 5] = [
        Self::Ready,
        Self::Priority,
        Self::Claimed,
        Self::Blocked,
        Self::PrReady,
    ];

    pub fn default_name(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Priority => "priority",
            Self::Claimed => "claimed",
            Self::Blocked => "blocked",
            Self::PrReady => "pr-ready",
        }
    }

    pub fn legacy(self) -> &'static str {
        match self {
            Self::Ready => "codex",
            Self::Priority => "codex-priority",
            Self::Claimed => "codex-claimed",
            Self::Blocked => "codex-blocked",
            Self::PrReady => "codex-ready",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkLabels(BTreeMap<WorkLabel, String>);

impl WorkLabels {
    pub fn defaults() -> &'static Self {
        static DEFAULT: WorkLabels = WorkLabels(BTreeMap::new());
        &DEFAULT
    }

    pub fn name(&self, kind: WorkLabel) -> &str {
        self.0
            .get(&kind)
            .map(String::as_str)
            .unwrap_or(kind.default_name())
    }

    pub fn kind(&self, name: &str) -> Option<WorkLabel> {
        WorkLabel::ALL.into_iter().find(|&kind| {
            self.name(kind).eq_ignore_ascii_case(name) || kind.legacy().eq_ignore_ascii_case(name)
        })
    }

    /// The highest claimable class. A blocking label takes precedence over both classes.
    pub fn queue_class<'a>(&self, names: impl Iterator<Item = &'a str>) -> Option<WorkLabel> {
        let mut class = None;
        for name in names {
            match self.kind(name) {
                Some(WorkLabel::Priority) => class = Some(WorkLabel::Priority),
                Some(WorkLabel::Ready) => {
                    class.get_or_insert(WorkLabel::Ready);
                }
                None if !name.eq_ignore_ascii_case("needs-owner") => {}
                _ => return None,
            }
        }
        class
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        for kind in WorkLabel::ALL {
            let name = self.name(kind);
            if name.trim() != name
                || name.is_empty()
                || name.chars().count() > 50
                || name.chars().any(char::is_control)
                || name.eq_ignore_ascii_case("needs-owner")
                || WorkLabel::ALL.into_iter().any(|other| {
                    name.eq_ignore_ascii_case(other.legacy())
                        || (kind != other && name.eq_ignore_ascii_case(self.name(other)))
                })
            {
                return Err(format!(
                    "invalid or conflicting {} work label",
                    kind.default_name()
                ));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repository_overrides_keep_legacy_reads_and_cannot_overlap() {
        let labels: WorkLabels =
            toml::from_str("ready = 'Up next'\npr-ready = 'Review me'").unwrap();
        labels.validate().unwrap();
        assert_eq!(labels.name(WorkLabel::Priority), "priority");
        for name in ["UP NEXT", "codex"] {
            assert_eq!(
                labels.queue_class([name].into_iter()),
                Some(WorkLabel::Ready)
            );
            for blocking in [
                "needs-owner",
                "claimed",
                "codex-claimed",
                "blocked",
                "codex-blocked",
                "Review me",
                "codex-ready",
            ] {
                assert_eq!(
                    labels.queue_class([name, blocking, "priority"].into_iter()),
                    None
                );
            }
        }
        assert_eq!(labels.kind("ready"), None);
        for name in ["", "needs-owner", "codex", "CODEX-READY", "PRIORITY"] {
            let invalid: WorkLabels = toml::from_str(&format!("ready = '{name}'")).unwrap();
            assert!(invalid.validate().is_err());
        }
    }
}
