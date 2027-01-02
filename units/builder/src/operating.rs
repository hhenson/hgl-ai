//! Operating overrides shared by the service lane and its executors.
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
};

use crate::exec::source::{LIMITS, Limits};

pub(crate) const NAMES: [&str; 10] = [
    "waits",
    "peer_slots",
    "probe_ms",
    "source_cache_bytes",
    "cxx_history_rows",
    "cargo_incremental",
    "rust_seed_gib",
    "author_steps",
    "author_step_slots",
    SOURCE,
];
pub(crate) const SOURCE: &str = "source";
const MAX_SEED_GIB: u32 = 4096;

#[derive(Clone, Debug, Default)]
pub(crate) struct Live(Arc<RwLock<Rules>>);

#[derive(Debug, Default)]
pub(crate) struct Rules {
    pub peer_slots: BTreeMap<String, u32>,
    pub probe_ms: Option<u64>,
    pub source_cache_bytes: Option<u64>,
    pub cxx_history_rows: Option<u16>,
    /// Two trials by repository (hgl-ai#8244). One that is absent is off.
    pub cargo_incremental: BTreeMap<String, bool>,
    pub rust_seed_gib: BTreeMap<String, u32>,
    /// The steps that an implementor may name, by repository. Without an entry: each that
    /// main runs (hgl-ai#7868).
    pub author_steps: BTreeMap<String, Vec<String>>,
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
        let cargo_incremental = match for_host("cargo_incremental")? {
            Some(value) => serde_json::from_value(value.clone())
                .map_err(|_| "builder.cargo_incremental needs true or false by repository")?,
            None => BTreeMap::new(),
        };
        let rust_seed_gib = match for_host("rust_seed_gib")? {
            Some(value) => serde_json::from_value::<BTreeMap<String, u32>>(value.clone())
                .ok()
                .filter(|repos| repos.values().all(|gib| *gib <= MAX_SEED_GIB))
                .ok_or_else(|| {
                    format!("builder.rust_seed_gib needs 0 to {MAX_SEED_GIB} by repository")
                })?,
            None => BTreeMap::new(),
        };
        let author_steps = match for_host("author_steps")? {
            Some(value) => serde_json::from_value(value.clone())
                .map_err(|_| "builder.author_steps needs a list of steps by repository")?,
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
            cargo_incremental,
            rust_seed_gib,
            author_steps,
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

    #[test]
    fn the_trials_are_by_repository_and_off_without_a_rule() {
        let parse = |section| Rules::parse(&section, "host-a").map(|(rules, _)| rules);
        let off = parse(json!({"rust_seed_gib":{"host-b":{"demo":1}}})).unwrap();
        assert!(off.rust_seed_gib.is_empty() && off.cargo_incremental.is_empty());
        let on = json!({"rust_seed_gib":{"host-a":{"demo":40}},
            "cargo_incremental":{"host-a":{"demo":true,"other":false}}});
        let on = parse(on).unwrap();
        assert_eq!(on.rust_seed_gib["demo"], 40);
        assert!(on.cargo_incremental["demo"] && !on.cargo_incremental["other"]);
        for (name, bad) in [
            ("rust_seed_gib", json!({"demo":MAX_SEED_GIB + 1})),
            ("rust_seed_gib", json!(40)),
            ("cargo_incremental", json!({"demo":1})),
            ("cargo_incremental", json!(true)),
        ] {
            let error = parse(json!({name:{"host-a":bad}})).unwrap_err();
            assert!(error.contains(name), "{error}");
        }
    }
}
