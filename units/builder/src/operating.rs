//! Operating overrides shared by the service lane and its executors.
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use crate::exec::source::{LIMITS, Limits};

pub(crate) const NAMES: [&str; 6] = [
    "waits",
    "peer_slots",
    "probe_ms",
    "source_cache_bytes",
    "cxx_history_rows",
    SOURCE,
];
pub(crate) const SOURCE: &str = "source";

#[derive(Clone, Debug, Default)]
pub(crate) struct Live(Arc<RwLock<Rules>>);

#[derive(Debug, Default)]
pub(crate) struct Rules {
    pub peer_slots: BTreeMap<String, u32>,
    pub probe_ms: Option<u64>,
    pub source_cache_bytes: Option<u64>,
    pub cxx_history_rows: Option<u16>,
    pub source: Option<Limits>,
}

impl Live {
    pub fn read(&self) -> std::sync::RwLockReadGuard<'_, Rules> {
        self.0.read().unwrap()
    }

    pub fn set(&self, rules: Rules) {
        *self.0.write().unwrap() = rules;
    }
}

fn host_value<'a>(section: &'a Value, name: &str, host: &str) -> Result<Option<&'a Value>, String> {
    section
        .get(name)
        .map(|hosts| {
            let hosts = hosts
                .as_object()
                .ok_or_else(|| format!("builder.{name} needs a table by host"))?;
            Ok(hosts.get(host))
        })
        .transpose()
        .map(Option::flatten)
}

fn number(value: Option<&Value>, name: &str, min: u64, max: u64) -> Result<Option<u64>, String> {
    value
        .map(|value| {
            value
                .as_u64()
                .filter(|n| (min..=max).contains(n))
                .ok_or_else(|| format!("builder.{name} must be an integer from {min} to {max}"))
        })
        .transpose()
}

impl Rules {
    pub fn parse(section: &Value, host: &str) -> Result<(Self, Value), String> {
        let for_host = |name| host_value(section, name, host);
        let number_for_host = |name, min, max| number(for_host(name)?, name, min, max);
        let peer_slots = match for_host("peer_slots")? {
            Some(value) => serde_json::from_value(value.clone())
                .map_err(|_| "builder.peer_slots needs unsigned slot counts by peer")?,
            None => BTreeMap::new(),
        };
        let source = if let Some(value) = for_host(SOURCE)? {
            let fields = value
                .as_object()
                .ok_or("builder.source needs a table of limits")?;
            let bound = |name, default, max| -> Result<u64, String> {
                let key = format!("source.{name}");
                let value = number(fields.get(name), &key, 1, max)?.unwrap_or(default);
                if value > default {
                    return Err(format!(
                        "builder.{key} exceeds the traversal safety ceiling of {default}"
                    ));
                }
                Ok(value)
            };
            Some(Limits {
                entries: bound("entries", LIMITS.entries as u64, u32::MAX.into())? as usize,
                bytes: bound("bytes", LIMITS.bytes, (1 << 53) - 1)?,
                depth: bound("depth", LIMITS.depth as u64, u32::MAX.into())? as usize,
            })
        } else {
            None
        };
        let rules = Self {
            peer_slots,
            probe_ms: number_for_host("probe_ms", 50, 10_000)?,
            source_cache_bytes: number_for_host("source_cache_bytes", 0, (1 << 53) - 1)?,
            cxx_history_rows: number_for_host("cxx_history_rows", 1, u16::MAX.into())?
                .map(|n| n as u16),
            source,
        };
        Ok((
            rules,
            for_host("waits")?.cloned().unwrap_or_else(|| json!({})),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_rules_refuse_values_above_the_traversal_ceiling() {
        let rules = json!({"source":{"host-a":{"depth":LIMITS.depth + 1}}});
        let error = Rules::parse(&rules, "host-a").unwrap_err();
        assert!(error.contains("builder.source.depth"));
    }
}
