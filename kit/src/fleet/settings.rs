//! Live fleet settings from `doc.rules` section `hosts` (`doc.rules.v2`).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Class;
use super::offer::Kind;
use crate::hub::{is_host, is_repo};

const DEFAULT_BUILD_PLACES: u32 = 2;
const DEFAULT_TEST_PLACES: u32 = 2;
const DEFAULT_TURN_PLACES: u32 = 6;
const ABSENT_AGED_MINUTES: u32 = 60;
const PRESENT_AGED_MINUTES: u32 = 20;
const DEFAULT_CLAIM_WAIT_MS: u32 = 1000;

/// Where an author's work is compiled and tested before Ready (`doc.rules.v2` `hosts.author`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Author {
    Turn,
    Builder,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KindPlaces {
    build: u32,
    test: u32,
    turn: u32,
}

impl Default for KindPlaces {
    fn default() -> Self {
        Self {
            build: DEFAULT_BUILD_PLACES,
            test: DEFAULT_TEST_PLACES,
            turn: DEFAULT_TURN_PLACES,
        }
    }
}

impl KindPlaces {
    fn get(&self, kind: Kind) -> u32 {
        match kind {
            Kind::Build => self.build,
            Kind::Test => self.test,
            Kind::Turn => self.turn,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct HostPlaces {
    build: Option<u32>,
    test: Option<u32>,
    turn: Option<u32>,
}

impl HostPlaces {
    fn get(&self, kind: Kind) -> Option<u32> {
        match kind {
            Kind::Build => self.build,
            Kind::Test => self.test,
            Kind::Turn => self.turn,
        }
    }
}

/// Live fleet settings parsed from `doc.rules` section `hosts`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hosts {
    default_places: KindPlaces,
    by_host: BTreeMap<String, HostPlaces>,
    closed: BTreeMap<String, BTreeSet<String>>,
    order: Vec<Class>,
    aged: Duration,
    author: BTreeMap<String, Author>,
    claim_wait: Duration,
}

impl Default for Hosts {
    /// Defaults when the `hosts` section is absent: today's order and age.
    fn default() -> Self {
        Self {
            default_places: KindPlaces::default(),
            by_host: BTreeMap::new(),
            closed: BTreeMap::new(),
            order: vec![Class::Gate, Class::Ready, Class::Artifact, Class::Iterate],
            aged: Duration::from_secs(u64::from(ABSENT_AGED_MINUTES) * 60),
            author: BTreeMap::new(),
            claim_wait: Duration::from_millis(u64::from(DEFAULT_CLAIM_WAIT_MS)),
        }
    }
}

impl Hosts {
    /// Read the `hosts` section of a `doc.rules` document.
    /// Errors name the key at fault and never include a value or map key.
    pub fn read(rules: &Value) -> Result<Hosts, String> {
        let root = rules
            .as_object()
            .ok_or_else(|| "rules is not an object".to_owned())?;
        let Some(section) = root.get("hosts") else {
            return Ok(Hosts::default());
        };
        let hosts = section
            .as_object()
            .ok_or_else(|| "hosts is not an object".to_owned())?;

        let (default_places, by_host) = match hosts.get("places") {
            Some(v) => read_places(v)?,
            None => (KindPlaces::default(), BTreeMap::new()),
        };
        let closed = match hosts.get("closed") {
            Some(v) => read_closed(v)?,
            None => BTreeMap::new(),
        };
        let order = match hosts.get("order") {
            Some(v) => read_order(v)?,
            None => vec![Class::Gate, Class::Ready, Class::Iterate, Class::Artifact],
        };
        let aged_minutes = match hosts.get("aged_minutes") {
            Some(v) => read_u32_range(v, 1, "hosts.aged_minutes")?,
            None => PRESENT_AGED_MINUTES,
        };
        let author = match hosts.get("author") {
            Some(v) => read_author(v)?,
            None => BTreeMap::new(),
        };
        let claim_wait_ms = match hosts.get("claim_wait_ms") {
            Some(v) => read_u32_range(v, 1, "hosts.claim_wait_ms")?,
            None => DEFAULT_CLAIM_WAIT_MS,
        };

        Ok(Hosts {
            default_places,
            by_host,
            closed,
            order,
            aged: Duration::from_secs(u64::from(aged_minutes) * 60),
            author,
            claim_wait: Duration::from_millis(u64::from(claim_wait_ms)),
        })
    }

    /// Places `host` gives `kind`: `by_host`, else `default`; 0 closes the host to `kind`.
    pub fn places(&self, host: &str, kind: Kind) -> u32 {
        self.by_host
            .get(host)
            .and_then(|p| p.get(kind))
            .unwrap_or_else(|| self.default_places.get(kind))
    }

    /// Whether `host` is closed to work for `repo`.
    pub fn closed(&self, host: &str, repo: &str) -> bool {
        self.closed
            .get(host)
            .is_some_and(|repos| repos.contains(repo))
    }

    /// Where an author's work for `repo` is compiled and tested before Ready, if set.
    pub fn author(&self, repo: &str) -> Option<Author> {
        self.author.get(repo).copied()
    }

    /// Priority order of classes, first to start first.
    pub fn order(&self) -> &[Class] {
        &self.order
    }

    /// Wait duration after which an ask goes before every class, oldest first.
    pub fn aged(&self) -> Duration {
        self.aged
    }

    /// Delay a host leaves an automatic test run to each preferred host before claiming it.
    pub fn claim_wait(&self) -> Duration {
        self.claim_wait
    }
}

fn read_u32_range(value: &Value, min: u32, key: &str) -> Result<u32, String> {
    value
        .as_u64()
        .and_then(|n| u32::try_from(n).ok())
        .filter(|n| *n >= min)
        .ok_or_else(|| format!("{key} must be a whole number from {min} to {}", u32::MAX))
}

fn read_places(value: &Value) -> Result<(KindPlaces, BTreeMap<String, HostPlaces>), String> {
    let places = value
        .as_object()
        .ok_or_else(|| "hosts.places is not an object".to_owned())?;
    let mut default_places = KindPlaces::default();
    if let Some(default) = places.get("default") {
        let obj = default
            .as_object()
            .ok_or_else(|| "hosts.places.default is not an object".to_owned())?;
        if let Some(v) = obj.get("build") {
            default_places.build = read_u32_range(v, 0, "hosts.places.default.build")?;
        }
        if let Some(v) = obj.get("test") {
            default_places.test = read_u32_range(v, 0, "hosts.places.default.test")?;
        }
        if let Some(v) = obj.get("turn") {
            default_places.turn = read_u32_range(v, 0, "hosts.places.default.turn")?;
        }
    }
    let mut by_host = BTreeMap::new();
    if let Some(hosts) = places.get("by_host") {
        let obj = hosts
            .as_object()
            .ok_or_else(|| "hosts.places.by_host is not an object".to_owned())?;
        for (host, entry) in obj {
            if !is_host(host) {
                return Err("hosts.places.by_host contains an invalid host name".to_owned());
            }
            let entry = entry
                .as_object()
                .ok_or_else(|| "hosts.places.by_host.* is not an object".to_owned())?;
            let mut hp = HostPlaces::default();
            if let Some(v) = entry.get("build") {
                hp.build = Some(read_u32_range(v, 0, "hosts.places.by_host.*.build")?);
            }
            if let Some(v) = entry.get("test") {
                hp.test = Some(read_u32_range(v, 0, "hosts.places.by_host.*.test")?);
            }
            if let Some(v) = entry.get("turn") {
                hp.turn = Some(read_u32_range(v, 0, "hosts.places.by_host.*.turn")?);
            }
            by_host.insert(host.clone(), hp);
        }
    }
    Ok((default_places, by_host))
}

fn read_closed(value: &Value) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "hosts.closed is not an object".to_owned())?;
    let mut closed = BTreeMap::new();
    for (host, list) in obj {
        if !is_host(host) {
            return Err("hosts.closed contains an invalid host name".to_owned());
        }
        let list = list
            .as_array()
            .ok_or_else(|| "hosts.closed.* is not a list".to_owned())?;
        let mut repos = BTreeSet::new();
        for item in list {
            let repo = item
                .as_str()
                .filter(|s| is_repo(s))
                .ok_or_else(|| "hosts.closed.* must contain valid repository names".to_owned())?;
            repos.insert(repo.to_owned());
        }
        closed.insert(host.clone(), repos);
    }
    Ok(closed)
}

fn read_order(value: &Value) -> Result<Vec<Class>, String> {
    let list = value
        .as_array()
        .ok_or_else(|| "hosts.order is not a list".to_owned())?;
    let mut order = Vec::with_capacity(list.len());
    for item in list {
        let class = match item.as_str() {
            Some("gate") => Class::Gate,
            Some("ready") => Class::Ready,
            Some("iterate") => Class::Iterate,
            Some("artifact") => Class::Artifact,
            _ => return Err("hosts.order contains an unknown class".to_owned()),
        };
        if order.contains(&class) {
            return Err("hosts.order lists a class more than once".to_owned());
        }
        order.push(class);
    }
    Ok(order)
}

fn read_author(value: &Value) -> Result<BTreeMap<String, Author>, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "hosts.author is not an object".to_owned())?;
    let mut author = BTreeMap::new();
    for (repo, val) in obj {
        if !is_repo(repo) {
            return Err("hosts.author contains an invalid repository name".to_owned());
        }
        let mode = match val.as_str() {
            Some("turn") => Author::Turn,
            Some("builder") => Author::Builder,
            Some("none") => Author::None,
            _ => return Err("hosts.author.* must be turn, builder, or none".to_owned()),
        };
        author.insert(repo.clone(), mode);
    }
    Ok(author)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::testing::data;

    fn read_json(path: &std::path::Path) -> Value {
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    }

    #[test]
    fn absent_section_gives_todays_order_and_age() {
        let hosts = Hosts::read(&json!({})).unwrap();
        assert_eq!(hosts, Hosts::default());
        assert_eq!(
            hosts.order(),
            &[Class::Gate, Class::Ready, Class::Artifact, Class::Iterate]
        );
        assert_eq!(hosts.aged(), Duration::from_secs(60 * 60));
        assert_eq!(hosts.places("host-a", Kind::Build), 2);
        assert_eq!(hosts.places("host-a", Kind::Test), 2);
        assert_eq!(hosts.places("host-a", Kind::Turn), 6);
        assert!(!hosts.closed("host-a", "demo"));
        assert_eq!(hosts.author("demo"), None);
        assert_eq!(hosts.claim_wait(), Duration::from_millis(1000));
    }

    #[test]
    fn present_empty_section_gives_new_defaults() {
        let hosts = Hosts::read(&json!({"hosts": {}})).unwrap();
        assert_eq!(
            hosts.order(),
            &[Class::Gate, Class::Ready, Class::Iterate, Class::Artifact]
        );
        assert_eq!(hosts.aged(), Duration::from_secs(20 * 60));
        assert_eq!(hosts.places("host-a", Kind::Build), 2);
        assert_eq!(hosts.places("host-a", Kind::Test), 2);
        assert_eq!(hosts.places("host-a", Kind::Turn), 6);
        assert_eq!(hosts.claim_wait(), Duration::from_millis(1000));
    }

    #[test]
    fn reads_slice_2_hosts_ok_example_and_all_other_ok_rules_examples() {
        let dir = data::contracts().join("rules/doc.rules.v2.examples/ok");
        let hosts = Hosts::read(&read_json(&dir.join("hosts.json"))).unwrap();
        assert_eq!(hosts.places("host-a", Kind::Build), 4);
        assert_eq!(hosts.places("host-a", Kind::Test), 2);
        assert_eq!(hosts.places("host-a", Kind::Turn), 6);
        assert_eq!(hosts.places("host-b", Kind::Build), 2);
        assert_eq!(hosts.places("host-b", Kind::Test), 0);
        assert_eq!(hosts.places("host-b", Kind::Turn), 6);
        assert_eq!(hosts.places("host-c", Kind::Build), 2);
        assert_eq!(hosts.places("host-c", Kind::Test), 2);
        assert_eq!(hosts.places("host-c", Kind::Turn), 6);
        assert!(hosts.closed("host-b", "demo.lib"));
        assert!(!hosts.closed("host-b", "demo"));
        assert!(!hosts.closed("host-a", "demo.lib"));
        assert_eq!(
            hosts.order(),
            &[Class::Gate, Class::Ready, Class::Iterate, Class::Artifact]
        );
        assert_eq!(hosts.aged(), Duration::from_secs(20 * 60));
        assert_eq!(hosts.author("demo"), Some(Author::Turn));
        assert_eq!(hosts.author("demo.lib"), Some(Author::Builder));
        assert_eq!(hosts.author("other"), None);
        assert_eq!(hosts.claim_wait(), Duration::from_millis(1000));

        // Every other ok rules example has no `hosts` section and reads with today's defaults.
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            if path.file_name().and_then(|n| n.to_str()) == Some("hosts.json")
                || path.extension().and_then(|e| e.to_str()) != Some("json")
            {
                continue;
            }
            let value = read_json(&path);
            let parsed = Hosts::read(&value).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
            if value.get("hosts").is_none() {
                assert_eq!(parsed, Hosts::default(), "{}", path.display());
            }
        }
    }

    #[test]
    fn refuses_every_slice_2_bad_hosts_example() {
        let dir = data::contracts().join("rules/doc.rules.v2.examples/bad");
        let expected = [
            ("hosts-aged-minutes-zero.json", "hosts.aged_minutes"),
            ("hosts-author-unknown.json", "hosts.author"),
            (
                "hosts-by-host-place-not-a-number.json",
                "hosts.places.by_host",
            ),
            ("hosts-claim-wait-zero.json", "hosts.claim_wait_ms"),
            ("hosts-closed-not-a-list.json", "hosts.closed"),
            ("hosts-order-class-unknown.json", "hosts.order"),
            ("hosts-places-negative.json", "hosts.places.default.build"),
        ];
        let mut found = 0;
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("hosts-") || !name.ends_with(".json") {
                continue;
            }
            found += 1;
            let err = Hosts::read(&read_json(&path)).unwrap_err();
            if let Some((_, key)) = expected.iter().find(|(n, _)| *n == name) {
                assert!(err.contains(key), "{name}: {err}");
            }
        }
        assert_eq!(found, expected.len());
    }

    #[test]
    fn errors_name_the_key_and_never_a_value_or_map_key() {
        let cases = [
            (json!("SECRETMARK"), "rules"),
            (json!({"hosts": "SECRETMARK"}), "hosts"),
            (json!({"hosts": {"places": "SECRETMARK"}}), "hosts.places"),
            (
                json!({"hosts": {"places": {"default": "SECRETMARK"}}}),
                "hosts.places.default",
            ),
            (
                json!({"hosts": {"places": {"default": {"build": "SECRETMARK"}}}}),
                "hosts.places.default.build",
            ),
            (
                json!({"hosts": {"places": {"by_host": "SECRETMARK"}}}),
                "hosts.places.by_host",
            ),
            (
                json!({"hosts": {"places": {"by_host": {"SECRETMARK": {"build": 1}}}}}),
                "hosts.places.by_host",
            ),
            (
                json!({"hosts": {"places": {"by_host": {"secretmark": "bad"}}}}),
                "hosts.places.by_host.*",
            ),
            (
                json!({"hosts": {"places": {"by_host": {"secretmark": {"test": "VALSECRET"}}}}}),
                "hosts.places.by_host.*.test",
            ),
            (json!({"hosts": {"closed": "SECRETMARK"}}), "hosts.closed"),
            (
                json!({"hosts": {"closed": {"SECRETMARK": ["demo"]}}}),
                "hosts.closed",
            ),
            (
                json!({"hosts": {"closed": {"secretmark": "VALSECRET"}}}),
                "hosts.closed.*",
            ),
            (
                json!({"hosts": {"closed": {"secretmark": ["bad/VALSECRET"]}}}),
                "hosts.closed.*",
            ),
            (json!({"hosts": {"order": "SECRETMARK"}}), "hosts.order"),
            (json!({"hosts": {"order": ["SECRETMARK"]}}), "hosts.order"),
            (json!({"hosts": {"order": ["other"]}}), "hosts.order"),
            (json!({"hosts": {"order": ["gate", "gate"]}}), "hosts.order"),
            (
                json!({"hosts": {"aged_minutes": "SECRETMARK"}}),
                "hosts.aged_minutes",
            ),
            (
                json!({"hosts": {"aged_minutes": 4_294_967_296_u64}}),
                "hosts.aged_minutes",
            ),
            (json!({"hosts": {"author": "SECRETMARK"}}), "hosts.author"),
            (
                json!({"hosts": {"author": {"owner/SECRETMARK": "turn"}}}),
                "hosts.author",
            ),
            (
                json!({"hosts": {"author": {"SECRETMARK": "VALSECRET"}}}),
                "hosts.author.*",
            ),
            (
                json!({"hosts": {"claim_wait_ms": "SECRETMARK"}}),
                "hosts.claim_wait_ms",
            ),
        ];
        for (value, key) in cases {
            let err = Hosts::read(&value).unwrap_err();
            assert!(err.contains(key), "{value}: {err}");
            assert!(!err.contains("SECRETMARK"), "{value}: {err}");
            assert!(!err.contains("secretmark"), "{value}: {err}");
            assert!(!err.contains("VALSECRET"), "{value}: {err}");
        }
    }

    #[test]
    fn refuses_invalid_host_and_repository_map_keys() {
        for bad_host in ["", "Host-A", "host.a", "-host", "host_a", &"a".repeat(33)] {
            let by_host = Hosts::read(&json!({
                "hosts": {"places": {"by_host": {bad_host: {"build": 2}}}}
            }))
            .unwrap_err();
            assert_eq!(
                by_host,
                "hosts.places.by_host contains an invalid host name"
            );

            let closed = Hosts::read(&json!({
                "hosts": {"closed": {bad_host: ["demo"]}}
            }))
            .unwrap_err();
            assert_eq!(closed, "hosts.closed contains an invalid host name");
        }
        for bad_repo in ["", ".demo", "owner/demo", "demo repo", &"r".repeat(101)] {
            let author = Hosts::read(&json!({
                "hosts": {"author": {bad_repo: "turn"}}
            }))
            .unwrap_err();
            assert_eq!(author, "hosts.author contains an invalid repository name");
        }
    }

    #[test]
    fn distinguishes_author_none_from_unset_and_accepts_partial_places() {
        let hosts = Hosts::read(&json!({
            "hosts": {
                "places": {
                    "default": {"build": 3},
                    "by_host": {"host-a": {"build": 0, "turn": 0}, "host-b": {}}
                },
                "author": {"demo": "none"},
                "order": [],
                "extra_future_key": true
            }
        }))
        .unwrap();
        assert_eq!(hosts.places("host-a", Kind::Build), 0);
        assert_eq!(hosts.places("host-a", Kind::Test), 2);
        assert_eq!(hosts.places("host-a", Kind::Turn), 0);
        assert_eq!(hosts.places("host-b", Kind::Build), 3);
        assert_eq!(hosts.places("host-b", Kind::Turn), 6);
        assert_eq!(hosts.author("demo"), Some(Author::None));
        assert_eq!(hosts.author("other"), None);
        assert!(hosts.order().is_empty());
    }
}
