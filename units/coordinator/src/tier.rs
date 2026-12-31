//! tier::for_routing and the landing requirements at the assessed tier.
use crate::{Requirement, Risk};
use hgl_ai_kit::hub::is_host;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{Error, IgnoredAny, MapAccess, Visitor},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    num::NonZeroU64,
};

#[derive(Clone, Debug, Deserialize)]
pub struct LandingSettings {
    github: Github,
    #[serde(rename = "landing")]
    _landing: Landing,
}

#[derive(Clone, Debug, Deserialize)]
struct Landing {
    #[serde(default)]
    revoked: Vec<Revocation>,
    #[serde(rename = "overriders")]
    _overriders: Vec<String>,
}

/// A row of `landing.revoked`, refused unless it is exact. A row read loosely
/// would revoke nothing, or all that its host ever sent.
#[derive(Clone, Debug)]
struct Revocation {
    identity: String,
    through_seq: Option<NonZeroU64>,
}

// A derived reader also takes a positional row and reads null as an omitted
// cutoff. Unknown members are skipped unread, whatever they hold.
impl<'de> Deserialize<'de> for Revocation {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        struct Row;
        impl<'de> Visitor<'de> for Row {
            type Value = Revocation;
            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a revoked row with named members")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut row: A) -> Result<Revocation, A::Error> {
                let (mut identity, mut through_seq) = (None, None);
                while let Some(name) = row.next_key::<String>()? {
                    match name.as_str() {
                        "identity" if identity.is_none() => {
                            identity = Some(row.next_value::<String>()?);
                        }
                        // Only an omitted cutoff leaves out everything. TOML's
                        // own integers end at i64::MAX, so JSON's do here too.
                        "through_seq" if through_seq.is_none() => {
                            let n = u64::try_from(row.next_value::<i64>()?).ok();
                            through_seq =
                                Some(n.and_then(NonZeroU64::new).ok_or_else(|| {
                                    A::Error::custom("a revoked cutoff is below 1")
                                })?);
                        }
                        "identity" | "through_seq" => {
                            return Err(A::Error::custom("a revoked row repeats a member"));
                        }
                        _ => {
                            row.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                let identity = identity
                    .filter(|id| id.strip_prefix("bridge.").is_some_and(is_host))
                    .ok_or_else(|| A::Error::custom("a revoked identity is not bridge.<host>"))?;
                Ok(Revocation {
                    identity,
                    through_seq,
                })
            }
        }
        input.deserialize_map(Row)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct Github {
    gate: BTreeMap<String, Gate>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
struct Gate {
    #[serde(deserialize_with = "tier3_paths")]
    tier3_paths: Option<Vec<String>>,
    review_receipt: Option<bool>,
    tiers: BTreeMap<String, Tier>,
    owner_bar: bool,
    bar: Bar,
    signoff_paths: Vec<String>,
    /// Prefixes whose change the designer reads, as one of `contracts/`.
    #[serde(deserialize_with = "read_paths")]
    read_paths: Vec<String>,
    /// Another lander lands there, so nothing is started or asked for.
    followed: bool,
    #[serde(rename = "gpt_review_waiver")]
    _waiver: Option<Disabled>,
    #[serde(rename = "train_wait_minutes")]
    _wait: Option<NonZeroU64>,
    #[serde(rename = "hosted")]
    _hosted: Option<Hosted>,
    units: BTreeMap<String, Unit>,
}

// Only an omitted field leaves the defaults unresolved. An explicit
// array replaces them, including when it has no entries.
fn tier3_paths<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<Option<Vec<String>>, D::Error> {
    prefixes(input, "empty tier3_paths prefix").map(Some)
}

fn read_paths<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<String>, D::Error> {
    prefixes(input, "empty read_paths prefix")
}

// An empty prefix would match every path.
fn prefixes<'de, D: Deserializer<'de>>(input: D, empty: &str) -> Result<Vec<String>, D::Error> {
    let paths = Vec::<String>::deserialize(input)?;
    if paths.iter().any(String::is_empty) {
        return Err(D::Error::custom(empty));
    }
    Ok(paths)
}

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "bool")]
struct Disabled;
impl TryFrom<bool> for Disabled {
    type Error = &'static str;
    fn try_from(value: bool) -> Result<Self, Self::Error> {
        (!value).then_some(Self).ok_or("unsupported review waiver")
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Hosted {
    Required,
    Advisory,
}

#[derive(Clone, Debug, Deserialize)]
struct Unit {
    verdicts: Vec<Platform>,
    #[serde(default, rename = "left_out")]
    _left_out: Vec<Platform>,
    /// The prefixes that the row `repository` covers. Absent: every path that
    /// no other target owns.
    #[serde(default)]
    paths: Option<Vec<String>>,
}

/// The reserved targets, whose names no directory under `units/` has
/// (contracts/README.md).
const REPOSITORY: &str = "repository";
const KIT: &str = "kit";
const CONTRACTS: &str = "contracts";

fn kit_dependency(path: &str) -> bool {
    matches!(path, "kit/Cargo.toml" | "kit/Cargo.lock")
}

fn unit_lock(path: &str) -> bool {
    path.strip_prefix("units/")
        .and_then(|rest| rest.strip_suffix("/Cargo.lock"))
        .is_some_and(|unit| !unit.is_empty() && !unit.contains('/'))
}

/// The kit's dependencies, with the locks of the units that have them
/// (`refresh` in units/lander/src/plan.rs).
fn refresh(files: &[String]) -> bool {
    files.iter().any(|p| kit_dependency(p))
        && files.iter().all(|p| kit_dependency(p) || unit_lock(p))
}

impl Gate {
    /// The settings say that the repository has no `units/`.
    fn whole(&self) -> bool {
        self.units.len() == 1 && self.units.contains_key(REPOSITORY)
    }

    fn covers(&self, path: &str) -> bool {
        self.units.get(REPOSITORY).is_some_and(|row| {
            row.paths.as_ref().is_none_or(|listed| {
                listed
                    .iter()
                    .any(|p| !p.is_empty() && path.starts_with(p.as_str()))
            })
        })
    }

    /// The target that owns a path, as the lander chooses the gate (`unit_of`
    /// in units/lander/src/plan.rs).
    fn target<'a>(&self, path: &'a str, refresh: bool) -> Result<&'a str, String> {
        if !self.whole() {
            match path.split_once('/') {
                Some(("units", rest)) => {
                    if let Some((unit, _)) = rest.split_once('/') {
                        if matches!(unit, REPOSITORY | KIT | CONTRACTS) {
                            return Err(format!("a reserved name under units/: {path}"));
                        }
                        return Ok(if refresh { KIT } else { unit });
                    }
                }
                Some((top @ (KIT | CONTRACTS), _)) => return Ok(top),
                _ => (),
            }
        }
        if self.covers(path) {
            Ok(REPOSITORY)
        } else {
            Err(format!("no gate covers {path}"))
        }
    }

    /// Whether one row serves all these paths.
    fn serves(&self, files: &[String]) -> Result<(), String> {
        let refresh = refresh(files);
        let mut targets = BTreeSet::new();
        for path in files {
            targets.insert(self.target(path, refresh)?);
        }
        let mut targets = targets.into_iter();
        let target = targets.next().ok_or("the change touches no path")?;
        if let Some(other) = targets.next() {
            return Err(format!("the change needs two gates, {target} and {other}"));
        }
        let row = self.units.get(target);
        if row.is_none_or(|row| row.verdicts.is_empty()) {
            return Err(format!("the landing settings have no gate for {target}"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(try_from = "String")]
struct Platform;
impl TryFrom<String> for Platform {
    type Error = &'static str;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.split_once('-') {
            Some(("linux" | "macos" | "windows", "arm64" | "x86_64")) => Ok(Self),
            _ => Err("invalid unit platform"),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
struct Tier {
    review_receipt: Option<bool>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Bar {
    #[default]
    Architect,
    Owner,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Assessment {
    pub tier: u8,
    pub review_receipt: bool,
    pub bar: Option<Bar>,
}

/// What the change's paths and the owner's rows say of its gate.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub struct Area {
    /// It touches `contracts/`, so the designer reads it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub contracts: bool,
    /// It touches one of `read_paths`, so the designer reads it too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub read: bool,
    /// Why no single gate serves it. Then nothing asks for its landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unserved: Option<String>,
}

impl Area {
    pub(crate) fn plain(&self) -> bool {
        *self == Self::default()
    }

    /// Whether the designer reads it before its last review.
    pub(crate) fn needs_read(&self) -> bool {
        self.contracts || self.read
    }
}

const NO_SETTINGS: &str = "missing landing settings";
const NO_PATHS: &str = "unresolved tier3_paths defaults";

/// Whether a change waits for the landing settings alone to name its tier.
pub(crate) fn unsettled(why: &str) -> bool {
    matches!(why, NO_SETTINGS | NO_PATHS)
}

const TIER_LABELS: [(u8, &str); 3] = [(3, "tier-3"), (2, "tier-2"), (1, "tier-1")];

pub(crate) fn has_label(labels: &[String], name: &str) -> bool {
    labels.iter().any(|label| label.eq_ignore_ascii_case(name))
}

// PR history needs only the floors, even for a large label snapshot.
pub(crate) fn pr_floors(labels: &[String]) -> Vec<String> {
    TIER_LABELS
        .into_iter()
        .map(|(_, name)| name)
        .chain(["risk-high"])
        .filter(|name| has_label(labels, name))
        .map(str::to_owned)
        .collect()
}

fn highest_tier(labels: &[String]) -> Option<u8> {
    TIER_LABELS
        .into_iter()
        .find_map(|(tier, name)| has_label(labels, name).then_some(tier))
}

fn touches(files: &[String], prefixes: &[String]) -> bool {
    files
        .iter()
        .any(|path| prefixes.iter().any(|prefix| path.starts_with(prefix)))
}

// The v1 comparison has paths but no line counts. No small-fix discount.
// Path lists belong to the landing file, never to a particular repository here.
fn classify_diff(prefixes: &[String], files: &[String], risk_high: bool) -> u8 {
    if risk_high || touches(files, prefixes) {
        3
    } else {
        2
    }
}

impl LandingSettings {
    /// Whether v3 only follows this repository. One without the line is served.
    pub(crate) fn followed(&self, repo: &str) -> bool {
        self.github.gate.get(repo).is_some_and(|gate| gate.followed)
    }

    pub(crate) fn followed_repos(&self) -> BTreeSet<String> {
        self.github
            .gate
            .keys()
            .filter(|repo| self.followed(repo))
            .cloned()
            .collect()
    }

    /// Each repository of the settings, and whether it is followed.
    pub(crate) fn shown(&self) -> String {
        let each = self.github.gate.iter().map(|(repo, gate)| {
            let how = if gate.followed { "followed" } else { "served" };
            format!("{repo}: {how}")
        });
        each.collect::<Vec<_>>().join("; ")
    }

    pub(crate) fn revoked(&self, sender: &str, seq: u64) -> bool {
        self._landing
            .revoked
            .iter()
            .any(|r| r.identity == sender && r.through_seq.is_none_or(|n| seq <= n.get()))
    }
    /// The newest finite cutoff for this sender below `seq`, unless an
    /// entry already revokes `seq` itself.
    pub(crate) fn cutoff_below(&self, sender: &str, seq: u64) -> Option<u64> {
        if self.revoked(sender, seq) {
            return None;
        }
        self._landing
            .revoked
            .iter()
            .filter(|r| r.identity == sender)
            .filter_map(|r| r.through_seq.map(NonZeroU64::get))
            .max()
    }
    pub(crate) fn area(&self, repo: &str, files: &[String]) -> Area {
        let Some(gate) = self.github.gate.get(repo) else {
            return Area {
                unserved: Some(NO_SETTINGS.into()),
                ..Area::default()
            };
        };
        let contract = |p: &String| p.split_once('/').is_some_and(|(top, _)| top == CONTRACTS);
        Area {
            contracts: !gate.whole() && files.iter().any(contract),
            read: touches(files, &gate.read_paths),
            unserved: gate.serves(files).err(),
        }
    }

    pub(crate) fn for_routing(
        &self,
        repo: &str,
        files: &[String],
        issue: &[String],
        pr: &[String],
        class: Requirement,
    ) -> Result<Assessment, &'static str> {
        let gate = self.github.gate.get(repo).ok_or(NO_SETTINGS)?;
        let risk_high = [issue, pr]
            .iter()
            .any(|labels| has_label(labels, "risk-high"));
        let prefixes = gate.tier3_paths.as_deref().ok_or(NO_PATHS)?;
        let mut tier = classify_diff(prefixes, files, risk_high)
            .max(highest_tier(pr).unwrap_or(0))
            .max(highest_tier(issue).unwrap_or(0));
        if class.risk == Risk::Sensitive {
            tier = tier.max(3);
        }
        let bar = (gate.owner_bar
            && (gate.bar == Bar::Owner
                || gate.signoff_paths.is_empty()
                || touches(files, &gate.signoff_paths)))
        .then_some(gate.bar);
        let review_receipt = bar == Some(Bar::Architect)
            || gate
                .tiers
                .get(&tier.to_string())
                .and_then(|t| t.review_receipt)
                .or(gate.review_receipt)
                .unwrap_or(true);
        Ok(Assessment {
            tier,
            review_receipt,
            bar,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Complexity;

    #[test]
    fn tier_three_prefixes_require_an_array_of_nonempty_strings() {
        use serde_json::json;
        let file = r#"
            [github.gate.demo]
            tier3_paths = [""]
            [landing]
            overriders = []
        "#;
        assert!(toml::from_str::<LandingSettings>(file).is_err());
        for paths in [json!(null), json!("path"), json!([1]), json!(["ok/", ""])] {
            let file = json!({
                "github":{"gate":{"demo":{"tier3_paths":paths}}},
                "landing":{"overriders":[]}
            });
            assert!(
                serde_json::from_value::<LandingSettings>(file).is_err(),
                "{paths}"
            );
        }
    }

    #[test]
    fn read_paths_are_an_optional_array_of_nonempty_strings() {
        use serde_json::json;
        let read = |paths: serde_json::Value| {
            serde_json::from_value::<LandingSettings>(json!({
                "github":{"gate":{"demo":{"read_paths":paths}}},
                "landing":{"overriders":[]}
            }))
        };
        for bad in [
            json!(null),
            json!("path"),
            json!([1]),
            json!([""]),
            json!(["context/core.md", ""]),
        ] {
            assert!(read(bad.clone()).is_err(), "{bad}");
        }
        assert!(read(json!([])).is_ok());
        assert!(read(json!(["context/core.md"])).is_ok());
        let toml = |line: &str| {
            toml::from_str::<LandingSettings>(&format!(
                "[github.gate.demo]\n{line}\n[landing]\noverriders = []"
            ))
        };
        assert!(toml("").unwrap().github.gate["demo"].read_paths.is_empty());
        let why = toml("read_paths = [\"\"]").unwrap_err().to_string();
        assert!(why.contains("empty read_paths prefix"), "{why}");
    }

    #[test]
    fn a_read_path_needs_the_read_in_every_repository() {
        use serde_json::json;
        let row = json!({"verdicts":["linux-x86_64"]});
        let alone = json!({"repository":row});
        let units = json!({"repository":row,"contracts":row,"tree":row});
        let set = json!(["context/core.md", "units/tree/layer/"]);
        let none = json!([]);
        // (rows, read_paths, files, contracts, read)
        for (rows, paths, files, contracts, read) in [
            (&alone, &set, vec!["context/core.md"], false, true),
            (&units, &set, vec!["context/core.md"], false, true),
            (&units, &set, vec!["units/tree/layer/a"], false, true),
            (&alone, &set, vec!["src/a", "context/core.md"], false, true),
            // A prefix, as an entry of signoff_paths is.
            (&alone, &set, vec!["context/core.md.old"], false, true),
            (&alone, &set, vec!["context/other.md"], false, false),
            (&alone, &set, vec!["a/context/core.md"], false, false),
            (&units, &set, vec!["units/tree/a"], false, false),
            (&units, &set, vec!["contracts/a"], true, false),
            (&units, &none, vec!["contracts/a"], true, false),
            (&alone, &none, vec!["contracts/a"], false, false),
            (&alone, &none, vec!["context/core.md"], false, false),
        ] {
            let settings: LandingSettings = serde_json::from_value(json!({
                "github":{"gate":{"demo":{"read_paths":paths,"units":rows}}},
                "landing":{"overriders":[]}
            }))
            .unwrap();
            let files: Vec<String> = files.into_iter().map(str::to_owned).collect();
            let area = settings.area("demo", &files);
            assert_eq!((area.contracts, area.read), (contracts, read), "{files:?}");
            assert_eq!(area.needs_read(), contracts || read, "{files:?}");
            assert_eq!(area.unserved, None, "{files:?}");
        }
    }

    #[test]
    fn an_area_saved_before_read_paths_reads_as_before() {
        use serde_json::json;
        for (saved, needs) in [
            (json!({}), false),
            (json!({"contracts":true}), true),
            (json!({"unserved":"no gate"}), false),
            (json!({"contracts":true,"unserved":"no gate"}), true),
        ] {
            let area: Area = serde_json::from_value(saved.clone()).unwrap();
            assert!(!area.read);
            assert_eq!(area.needs_read(), needs, "{saved}");
            assert_eq!(serde_json::to_value(&area).unwrap(), saved);
        }
        let area = Area {
            read: true,
            ..Area::default()
        };
        assert!(!area.plain());
        assert_eq!(serde_json::to_value(&area).unwrap(), json!({"read":true}));
    }

    #[test]
    fn followed_is_an_optional_boolean() {
        use serde_json::json;
        let read = |followed: Option<serde_json::Value>| {
            let mut row = json!({"tier3_paths":[]});
            if let Some(followed) = followed {
                row["followed"] = followed;
            }
            serde_json::from_value::<LandingSettings>(json!({
                "github":{"gate":{"demo":row}},
                "landing":{"overriders":[]}
            }))
        };
        for (followed, is) in [
            (None, false),
            (Some(json!(false)), false),
            (Some(json!(true)), true),
        ] {
            assert_eq!(read(followed).unwrap().github.gate["demo"].followed, is);
        }
        for bad in [
            json!(null),
            json!("true"),
            json!(1),
            json!([true]),
            json!({}),
        ] {
            assert!(read(Some(bad.clone())).is_err(), "{bad}");
        }
        let toml = |followed: &str| {
            toml::from_str::<LandingSettings>(&format!(
                "[github.gate.demo]\nfollowed = {followed}\n[landing]\noverriders = []"
            ))
        };
        assert!(toml("true").unwrap().github.gate["demo"].followed);
        assert!(toml("\"true\"").is_err());
    }

    fn revoked(rows: &str) -> Result<LandingSettings, toml::de::Error> {
        toml::from_str(&format!(
            "[github.gate.demo]\n[landing]\noverriders = []\n{rows}"
        ))
    }

    #[test]
    fn a_revoked_row_reads_alike_from_toml_and_json() {
        let long = "h".repeat(33);
        let max = i64::MAX;
        for (row, ok) in [
            ("{}".to_string(), false),
            (r#"{"identity":"bridge.host-a"}"#.into(), true),
            (r#"{"identity":"bridge.host-a","later":1.5}"#.into(), true),
            (format!(r#"{{"identity":"bridge.{}"}}"#, &long[1..]), true),
            (format!(r#"{{"identity":"bridge.{long}"}}"#), false),
            (r#"{"identity":"bridge.host_a"}"#.into(), false),
            (r#"{"identity":"bridge.-host"}"#.into(), false),
            (r#"{"identity":"bridge-host-a"}"#.into(), false),
            (r#"{"identity":"bridge."}"#.into(), false),
            (r#"{"identity":"lander"}"#.into(), false),
            (r#"{"identity":7}"#.into(), false),
            (r#"{"through_seq":1}"#.into(), false),
            (r#"["bridge.host-a",48210]"#.into(), false),
            (r#""bridge.host-a""#.into(), false),
        ]
        .into_iter()
        .chain(
            [
                ("1".to_string(), true),
                ("9007199254740993".into(), true),
                (max.to_string(), true),
                ((max as u64 + 1).to_string(), false),
                ("0".into(), false),
                ("-1".into(), false),
                ("48210.0".into(), false),
                ("4.821e4".into(), false),
                ("48210.5".into(), false),
                ("true".into(), false),
                (r#""48210""#.into(), false),
                ("[48210]".into(), false),
            ]
            .map(|(n, ok)| {
                (
                    format!(r#"{{"identity":"bridge.host-a","through_seq":{n}}}"#),
                    ok,
                )
            }),
        ) {
            let json = format!(
                r#"{{"github":{{"gate":{{}}}},"landing":{{"overriders":[],"revoked":[{row}]}}}}"#
            );
            // The typed reader takes both a file's text and a parsed value.
            assert_eq!(
                serde_json::from_str::<LandingSettings>(&json).is_ok(),
                ok,
                "JSON {row}"
            );
            let value: serde_json::Value = serde_json::from_str(&json).unwrap();
            assert_eq!(
                serde_json::from_value::<LandingSettings>(value).is_ok(),
                ok,
                "JSON value {row}"
            );
            let inline = row.replace("\":", "\" = ");
            assert_eq!(
                revoked(&format!("revoked = [{inline}]")).is_ok(),
                ok,
                "TOML {inline}"
            );
        }
        // A repeated member and a number out of f64's range exist only in text.
        let text = |row: &str| {
            serde_json::from_str::<LandingSettings>(&format!(
                r#"{{"github":{{"gate":{{}}}},"landing":{{"overriders":[],"revoked":[{row}]}}}}"#
            ))
        };
        for repeated in [
            r#""through_seq":null,"through_seq":1"#,
            r#""through_seq":1,"through_seq":null"#,
            r#""through_seq":1,"through_seq":1"#,
            r#""identity":"bridge.host-a""#,
        ] {
            let row = format!(r#"{{"identity":"bridge.host-a",{repeated}}}"#);
            assert!(text(&row).is_err(), "{row}");
        }
        assert!(text(r#"{"identity":"bridge.host-a","later":1e400}"#).is_ok());
        assert!(text(r#"{"identity":"bridge.host-a","through_seq":1e400}"#).is_err());
        // JSON alone has null, and TOML alone has these floats.
        let null = serde_json::json!({"github":{"gate":{}},"landing":{"overriders":[],
            "revoked":[{"identity":"bridge.host-a","through_seq":null}]}});
        assert!(serde_json::from_value::<LandingSettings>(null).is_err());
        for n in ["nan", "inf", "-inf", "1979-05-27"] {
            assert!(
                revoked(&format!(
                    "revoked = [{{identity = \"bridge.host-a\", through_seq = {n}}}]"
                ))
                .is_err(),
                "{n}"
            );
        }
    }

    #[test]
    fn revoked_rows_keep_their_exact_cutoffs_and_order() {
        let rows = |list: &str| {
            revoked(list)
                .unwrap()
                ._landing
                .revoked
                .into_iter()
                .map(|r| (r.identity, r.through_seq.map(NonZeroU64::get)))
                .collect::<Vec<_>>()
        };
        assert_eq!(rows(""), []);
        assert_eq!(rows("revoked = []"), []);
        // The first is above 2^53, where a float would round it.
        for n in [9_007_199_254_740_993, i64::MAX as u64] {
            assert_eq!(
                rows(&format!(
                    "revoked = [{{identity = \"bridge.host-a\", through_seq = {n}}}]"
                )),
                [("bridge.host-a".to_string(), Some(n))]
            );
        }
        // A repeated identity keeps each of its rows, and an omitted cutoff
        // stays omitted.
        assert_eq!(
            rows(
                r#"
                [[landing.revoked]]
                identity = "bridge.host-a"
                through_seq = 70
                [[landing.revoked]]
                identity = "bridge.host-a"
                [[landing.revoked]]
                identity = "bridge.host-a"
                through_seq = 40
            "#
            ),
            [Some(70), None, Some(40)].map(|n| ("bridge.host-a".to_string(), n))
        );
    }

    #[test]
    fn a_revoked_row_is_exact() {
        let read = |rows: &str| {
            toml::from_str::<LandingSettings>(&format!(
                "github.gate = {{}}\n[landing]\noverriders = []\nrevoked = [{rows}]"
            ))
        };
        let longest = "a".repeat(32);
        let settings = read(&format!(
            r#"{{ identity = "bridge.host-a", through_seq = 1 }},
            {{ identity = "bridge.host-b", through_seq = 9223372036854775807 }},
            {{ identity = "bridge.{longest}" }}"#
        ))
        .unwrap();
        assert!(settings.revoked("bridge.host-a", 1));
        assert!(!settings.revoked("bridge.host-a", 2));
        assert!(settings.revoked("bridge.host-b", i64::MAX as u64));
        assert!(!settings.revoked("bridge.host-b", i64::MAX as u64 + 1));
        assert!(settings.revoked(&format!("bridge.{longest}"), u64::MAX));
        for row in [
            r#"["bridge.host-a", 48210]"#.into(),
            r#"{ through_seq = 48210 }"#.into(),
            r#"{ identity = 1 }"#.into(),
            r#"{ identity = "bridge-host-a" }"#.into(),
            r#"{ identity = "bridge." }"#.into(),
            r#"{ identity = "bridge.-a" }"#.into(),
            r#"{ identity = "bridge.host_a" }"#.into(),
            r#"{ identity = "bridge.Host" }"#.into(),
            format!(r#"{{ identity = "bridge.{longest}a" }}"#),
            r#"{ identity = "bridge.host-a", through_seq = 0 }"#.into(),
            r#"{ identity = "bridge.host-a", through_seq = -1 }"#.into(),
            r#"{ identity = "bridge.host-a", through_seq = 48210.0 }"#.into(),
            r#"{ identity = "bridge.host-a", through_seq = "48210" }"#.into(),
        ] {
            let row: String = row;
            assert!(read(&row).is_err(), "{row}");
        }
        // JSON alone has null and integers above TOML's.
        for seq in [serde_json::Value::Null, (i64::MAX as u64 + 1).into()] {
            let row = serde_json::json!({"identity":"bridge.host-a","through_seq":seq});
            assert!(serde_json::from_value::<Revocation>(row).is_err(), "{seq}");
        }
    }

    // The lander runs the same table. Mirror changes to its fixture here.
    #[test]
    fn the_review_requirement_follows_the_table() {
        use serde_json::{Value, json};
        let table: Value =
            serde_json::from_str(include_str!("../tests/fixtures/review-receipt.json")).unwrap();
        let cases = table["cases"].as_array().unwrap();
        assert!(!cases.is_empty());
        for case in cases {
            let gate = &table["gates"][case["gate"].as_str().unwrap()];
            let settings: LandingSettings = serde_json::from_value(json!({
                "github": {"gate": {"demo": gate}},
                "landing": {"overriders": []}
            }))
            .unwrap();
            let names =
                |key: &str| serde_json::from_value::<Vec<String>>(case[key].clone()).unwrap();
            let mut issue = names("issue");
            issue.push("complexity:standard".into());
            let assessment = settings
                .for_routing(
                    "demo",
                    &[case["path"].as_str().unwrap().into()],
                    &issue,
                    &names("pr"),
                    Requirement::parse(&issue).unwrap(),
                )
                .unwrap();
            assert_eq!(
                assessment,
                serde_json::from_value::<Assessment>(json!({
                    "tier": case["tier"],
                    "review_receipt": case["review_receipt"],
                    "bar": case["bar"]
                }))
                .unwrap(),
                "{case}"
            );
        }
    }

    #[test]
    fn tier_paths_and_precedence() {
        let settings: LandingSettings = toml::from_str(
            r#"
            [github.gate.demo]
            tier3_paths = ["sensitive/"]
            review_receipt = false
            owner_bar = true
            signoff_paths = ["design/"]
            [github.gate.demo.tiers.3]
            review_receipt = true
            [landing]
            overriders = []
        "#,
        )
        .unwrap();
        let ordinary = Requirement {
            complexity: Complexity::Standard,
            risk: Risk::Ordinary,
        };
        for (path, issue, pr, tier, receipt, bar) in [
            ("src/lib.rs", "", "tier-2", 2, false, None),
            ("sensitive/gate.rs", "", "tier-1", 3, true, None),
            ("src/lib.rs", "", "tier-3", 3, true, None),
            ("src/lib.rs", "risk-high", "", 3, true, None),
            ("design/card", "", "", 2, true, Some(Bar::Architect)),
        ] {
            let assessment = settings
                .for_routing(
                    "demo",
                    &[path.into()],
                    &[issue.into()],
                    &[pr.into()],
                    ordinary,
                )
                .unwrap();
            assert_eq!(
                assessment,
                Assessment {
                    tier,
                    review_receipt: receipt,
                    bar
                },
                "{path}"
            );
        }
        assert!(
            settings
                .for_routing("absent", &[], &[], &[], ordinary)
                .is_err()
        );
    }

    #[test]
    fn an_area_has_one_gate_or_a_reason() {
        use serde_json::{Value, json};
        let row = json!({"verdicts":["linux-x86_64"]});
        let area = |units: &Value, files: &[&str]| {
            let settings: LandingSettings = serde_json::from_value(json!({
                "github":{"gate":{"demo":{"tier3_paths":[],"units":units}}},
                "landing":{"overriders":[]}
            }))
            .unwrap();
            let files: Vec<String> = files.iter().map(|f| f.to_string()).collect();
            settings.area("demo", &files)
        };
        let units = json!({"contracts":row,"tree":row,"release":row,"none":{"verdicts":[]},
            "repository":{"verdicts":["linux-x86_64"],"paths":["docs/"]}});
        let cases: &[(&[&str], bool, Option<&str>)] = &[
            (&["contracts/a", "contracts/b"], true, None),
            (&["units/tree/a"], false, None),
            (&["docs/a"], false, None),
            // The name alone is no directory.
            (&["contracts"], false, Some("no gate covers")),
            (&[], false, Some("touches no path")),
            (&["contracts/a", "units/tree/a"], true, Some("two gates")),
            (&["contracts/a", "docs/a"], true, Some("two gates")),
            (&["kit/a"], false, Some("no gate for kit")),
            (&["units/other/a"], false, Some("no gate for other")),
            (&["units/none/a"], false, Some("no gate for none")),
            (&["units/contracts/a"], false, Some("reserved name")),
            (&["units/release/a"], false, None),
            (&["src/a"], false, Some("no gate covers src/a")),
        ];
        for &(files, contracts, why) in cases {
            let found = area(&units, files);
            assert_eq!(found.contracts, contracts, "{files:?}");
            let text = found.unserved.unwrap_or_default();
            match why {
                None => assert_eq!(text, "", "{files:?}"),
                Some(why) => assert!(text.contains(why), "{files:?}: {text}"),
            }
        }
        // The unit release is judged by its row, as each other unit.
        for units in [
            json!({"tree":row}),
            json!({"tree":row,"release":{"verdicts":[]}}),
        ] {
            let why = area(&units, &["units/release/a"]).unserved.unwrap();
            assert!(why.contains("no gate for release"), "{why}");
        }
        // Without a row for it, a contract change still needs its read.
        for units in [json!({"tree":row}), json!({})] {
            let found = area(&units, &["contracts/a"]);
            assert!(found.contracts && found.unserved.is_some());
        }
        // A repository without units/ has one gate for every path.
        assert!(area(&json!({"repository":row}), &["contracts/a", "src/b"]).plain());
    }

    #[test]
    fn a_kit_refresh_with_unit_locks_is_served_by_kit() {
        use serde_json::{Value, json};
        let row = json!({"verdicts":["linux-x86_64"]});
        let area = |units: &Value, files: &[&str]| {
            let settings: LandingSettings = serde_json::from_value(json!({
                "github":{"gate":{"demo":{"tier3_paths":[],"units":units}}},
                "landing":{"overriders":[]}
            }))
            .unwrap();
            let files: Vec<String> = files.iter().map(|f| f.to_string()).collect();
            settings.area("demo", &files)
        };
        let units = json!({"kit":row,"tree":row,"cap":row,"contracts":row,
            "repository":{"verdicts":["linux-x86_64"],"paths":["docs/"]}});
        for files in [
            &["kit/Cargo.toml", "units/tree/Cargo.lock"][..],
            &["kit/Cargo.lock", "units/tree/Cargo.lock"],
            &[
                "kit/Cargo.toml",
                "kit/Cargo.lock",
                "units/cap/Cargo.lock",
                "units/tree/Cargo.lock",
            ],
            &["kit/Cargo.toml", "kit/src/a"],
            &["units/tree/Cargo.lock"],
        ] {
            assert!(area(&units, files).plain(), "{files:?}");
        }
        for files in [
            &["kit/src/a", "units/tree/Cargo.lock"][..],
            &["kit/Cargo.toml", "kit/src/a", "units/tree/Cargo.lock"],
            &["kit/Cargo.toml", "units/tree/Cargo.toml"],
            &["kit/Cargo.toml", "units/tree/sub/Cargo.lock"],
            &["units/cap/Cargo.lock", "units/tree/Cargo.lock"],
            &["kit/Cargo.toml", "units/tree/Cargo.lock", "docs/a"],
            &["kit/Cargo.toml", "units/tree/Cargo.lock", "contracts/a"],
            &["kit/Cargo.toml", "units//Cargo.lock"],
        ] {
            let found = area(&units, files);
            let contracts = files.contains(&"contracts/a");
            assert_eq!(found.contracts, contracts, "{files:?}");
            let why = found.unserved.unwrap_or_default();
            assert!(why.contains("two gates"), "{files:?}: {why}");
        }
        for files in [
            &["kit/Cargo.lock", "units/kit/Cargo.lock"][..],
            &["kit/Cargo.toml", "units/contracts/Cargo.lock"],
            &["kit/Cargo.toml", "units/repository/Cargo.lock"],
        ] {
            let why = area(&units, files).unserved.unwrap_or_default();
            assert!(why.contains("reserved name"), "{files:?}: {why}");
        }
        let refresh = &["kit/Cargo.toml", "units/tree/Cargo.lock"];
        // Without a kit gate, a refresh fails for kit rather than two gates.
        for no_kit in [
            json!({"tree":row}),
            json!({"tree":row,"kit":{"verdicts":[]}}),
        ] {
            let why = area(&no_kit, refresh).unserved.unwrap();
            assert!(why.contains("no gate for kit"), "{why}");
        }
        // Without a tree gate, a kit refresh still passes while a lone lock fails for tree.
        let kit_only = json!({"kit":row});
        assert!(area(&kit_only, refresh).plain());
        let lock = &["units/tree/Cargo.lock"];
        let why = area(&kit_only, lock).unserved.unwrap();
        assert!(why.contains("no gate for tree"), "{why}");
        // A repository without units/ still serves all paths under repository.
        assert!(area(&json!({"repository":row}), refresh).plain());
    }

    #[test]
    fn owner_approval_does_not_request_architect_signoff() {
        let settings:LandingSettings=serde_json::from_value(serde_json::json!({
            "github":{"gate":{"demo":{"owner_bar":true,"bar":"owner","tier3_paths":[],"signoff_paths":["elsewhere/"]}}},
            "landing":{"overriders":[]}
        })).unwrap();
        let assessment = settings
            .for_routing(
                "demo",
                &["src/lib.rs".into()],
                &[],
                &[],
                Requirement {
                    complexity: Complexity::Simple,
                    risk: Risk::Low,
                },
            )
            .unwrap();
        assert_eq!(assessment.bar, Some(Bar::Owner));
        assert!(assessment.review_receipt);
    }
}
