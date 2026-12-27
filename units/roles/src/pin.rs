//! What a `note.pin` asks of the task's tree (hgl-ai#3100). The pin updater runs no model
//! and no seat adaptor: the role sets each submodule's commit in the index, and its round
//! end commits those paths alone. From v2 `crates/gh/src/pins.rs`, whose tool made the
//! commit at the provider and landed it itself; here that goes through the gate.
use crate::{TreeError, Trees, check_head, redact::single_line, work::merge_heads};
use anyhow::{Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use std::{collections::BTreeMap, ffi::OsStr};

/// The parts of a login and a run, which a pin worker's binding never has: it names its
/// host alone (hgl-ai#2408).
pub const REFUSED_BINDING: [&str; 8] = [
    "account", "model", "session", "runtime", "family", "level", "profile", "effort",
];

pub fn host_alone(binding: &Value) -> bool {
    binding.is_object() && REFUSED_BINDING.iter().all(|k| binding.get(*k).is_none())
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Want {
    pub path: String,
    pub sha: String,
    /// `<repo> main` or `<submodule> in <repo>`.
    source: String,
}

#[derive(Deserialize)]
struct Have {
    path: String,
    /// None: the note does not say. Some(None): no submodule was there.
    #[serde(default, deserialize_with = "said")]
    sha: Option<Option<String>>,
}

fn said<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<Option<String>>, D::Error> {
    Deserialize::deserialize(d).map(Some)
}

#[derive(Deserialize)]
pub struct Pin {
    want: Vec<Want>,
    #[serde(default)]
    have: Vec<Have>,
}

/// The commit of each submodule path, as the head commit has it.
pub(crate) type Held = BTreeMap<String, String>;

impl Pin {
    pub fn parse(body: &Value) -> Result<Self> {
        let pin: Self = serde_json::from_value(body.clone())?;
        let mut paths: Vec<_> = pin.want.iter().map(|w| &w.path).collect();
        paths.sort();
        paths.dedup();
        ensure!(
            !pin.want.is_empty()
                && paths.len() == pin.want.len()
                && pin
                    .want
                    .iter()
                    .all(|w| !w.path.is_empty() && check_head(&w.sha).is_ok()),
            "expected one full commit for each pin"
        );
        Ok(pin)
    }

    #[cfg(test)]
    pub fn paths(&self) -> Vec<&str> {
        self.want.iter().map(|w| w.path.as_str()).collect()
    }
}

/// The pins that the head does not hold yet, or why none is set. `pins` are in delivery
/// order, each read against what those before it leave. One that moved since the coordinator
/// read it is left alone: its `want` could take it back.
fn missing(pins: &[Pin], head: &Held) -> Result<Vec<Want>, String> {
    let wants = || pins.iter().flat_map(|p| &p.want);
    let last: BTreeMap<_, _> = wants().map(|w| (&w.path, w)).collect();
    let mut held = head.clone();
    for pin in pins {
        for want in &pin.want {
            let path = single_line(&want.path, 200);
            let Some(now) = held.get_mut(&want.path) else {
                return Err(format!("{path} is no submodule of the tree"));
            };
            // A replay finds what the last of the notes left.
            if *now == want.sha || head.get(&want.path) == Some(&last[&want.path].sha) {
                continue;
            }
            let had = pin.have.iter().find(|h| h.path == want.path);
            if let Some(had) = had.and_then(|h| h.sha.as_ref())
                && had.as_ref() != Some(now)
            {
                let had = had
                    .as_ref()
                    .map_or("absence".into(), |h| single_line(h, 40));
                return Err(format!(
                    "{path} is at {now}, which is neither the {had} that the note found nor the \
                     {} that it wants",
                    want.sha
                ));
            }
            now.clone_from(&want.sha);
        }
    }
    let mut set: Vec<Want> = vec![];
    for want in wants().map(|w| last[&w.path]) {
        if head.get(&want.path) != Some(&want.sha) && !set.contains(want) {
            set.push(want.clone());
        }
    }
    Ok(set)
}

/// The commit's text: v2 `texts`, with a line for each pin that it sets.
pub fn message(set: &[Want]) -> Option<String> {
    let short = |sha: &str| sha[..8].to_owned();
    let first = set.first()?;
    let name = first.source.split_whitespace().next().unwrap_or("a pin");
    let mut text = format!("Pin {} at {}\n", single_line(name, 100), short(&first.sha));
    for want in set {
        text += &format!(
            "\n{} at {} in {}.",
            single_line(&want.source, 200),
            short(&want.sha),
            single_line(&want.path, 200)
        );
    }
    Some(text)
}

impl Trees {
    /// The pins that have to be set, read from the head commit before anything is written.
    /// What a submodule's directory holds says nothing here.
    pub fn pins_to_set(&self, pins: &[Pin]) -> Result<Vec<Want>> {
        let src = &self.checkout;
        let mut args = vec!["ls-tree", "-z", "HEAD", "--"];
        args.extend(pins.iter().flat_map(|p| &p.want).map(|w| w.path.as_str()));
        let held = submodules(&self.git.run(src, args)?);
        let missing = missing(pins, &held).map_err(anyhow::Error::msg)?;
        let status = [
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "-z",
            "--untracked-files=all",
            "--ignore-submodules=all",
        ];
        let merging = match self.git.checkout_git_dir(src)? {
            Some(dir) => merge_heads(&dir)?.is_some(),
            None => false,
        };
        // They are another writer's, and a pin's commit does not take them.
        ensure!(
            !merging && self.git.run_bytes_env(src, status, &[])?.is_empty(),
            "the tree has changes of another writer"
        );
        Ok(missing)
    }

    /// Fill the private index of `env` with the tree of `before` and `pins`. `add --all`
    /// would take each submodule from its directory: its deletion where that is missing, and
    /// the commit that is checked out there.
    pub(crate) fn stage_pins(
        &self,
        before: &str,
        pins: &[Want],
        env: &[(&str, &OsStr)],
    ) -> std::result::Result<(), TreeError> {
        let src = &self.checkout;
        self.git.run_env(src, ["read-tree", before], env)?;
        if pins.is_empty() {
            return Ok(());
        }
        let mut args = vec!["update-index".to_owned()];
        for want in pins {
            args.push("--cacheinfo".into());
            args.push(format!("160000,{},{}", want.sha, want.path));
        }
        self.git.run_env(src, args, env)?;
        Ok(())
    }
}

/// `git ls-tree -z`: `<mode> commit <commit>\t<path>` of each submodule.
pub(crate) fn submodules(listed: &str) -> Held {
    let of = |row: &str| {
        let (meta, path) = row.split_once('\t')?;
        let sha = meta.strip_prefix("160000 commit ")?;
        Some((path.to_owned(), sha.to_owned()))
    };
    listed.split_terminator('\0').filter_map(of).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sha(c: &str) -> String {
        c.repeat(40)
    }

    fn pin(have: Value) -> Pin {
        Pin::parse(&json!({"text":"Pin.","have":have,"want":[
            {"path":"vendor/demo","sha":sha("b"),"source":"demo main"},
            {"path":"vendor/core","sha":sha("d"),"source":"core in demo"}]}))
        .unwrap()
    }

    #[test]
    fn a_pin_is_set_from_where_the_note_found_it_and_no_other_commit() {
        let held = |demo: &str, core: &str| {
            Held::from([
                ("vendor/demo".into(), sha(demo)),
                ("vendor/core".into(), sha(core)),
            ])
        };
        let found =
            json!([{"path":"vendor/demo","sha":sha("a")},{"path":"vendor/core","sha":sha("c")}]);
        let paths = |have: &Value, held: Held| {
            let missing = missing(&[pin(have.clone())], &held)?;
            Ok::<_, String>(missing.into_iter().map(|w| w.path).collect::<Vec<_>>())
        };
        let both = ["vendor/demo", "vendor/core"];
        assert_eq!(paths(&found, held("a", "c")).unwrap(), both);
        // A replay finds what it set, whatever `have` says.
        assert_eq!(paths(&found, held("b", "c")).unwrap(), both[1..]);
        assert!(paths(&found, held("b", "d")).unwrap().is_empty());
        let why = paths(&found, held("e", "c")).unwrap_err();
        for part in ["vendor/demo", &sha("a"), &sha("b"), &sha("e")] {
            assert!(why.contains(part), "{why}");
        }
        // No submodule was there, and now one is.
        let null = json!([{"path":"vendor/demo","sha":null}]);
        assert!(
            paths(&null, held("e", "c"))
                .unwrap_err()
                .contains("absence")
        );
        assert_eq!(paths(&null, held("b", "c")).unwrap(), both[1..]);
        // The coordinator did not say.
        for have in [json!([{"path":"vendor/demo"}]), json!([])] {
            assert_eq!(paths(&have, held("e", "c")).unwrap(), both);
            let none = Held::from([("vendor/demo".into(), sha("a"))]);
            let why = paths(&have, none).unwrap_err();
            assert_eq!(why, "vendor/core is no submodule of the tree");
        }
    }

    #[test]
    fn each_note_is_read_against_what_the_one_before_it_leaves() {
        let step = |from: &str, to: &str| {
            Pin::parse(&json!({"text":"Pin.",
                "have":[{"path":"dep","sha":sha(from)}],
                "want":[{"path":"dep","sha":sha(to),"source":"dep main"}]}))
            .unwrap()
        };
        let at = |c: &str| Held::from([("dep".into(), sha(c))]);
        let set = |pins: &[Pin], held: &str| {
            let set = missing(pins, &at(held))?;
            Ok::<_, String>(set.into_iter().map(|w| w.sha).collect::<Vec<_>>())
        };
        let two = [step("a", "b"), step("b", "c")];
        assert_eq!(set(&two, "a").unwrap(), [sha("c")]);
        assert_eq!(set(&two, "b").unwrap(), [sha("c")]);
        assert!(set(&two, "c").unwrap().is_empty(), "a replay");
        assert!(set(&two, "d").is_err());
        // The second plan was made before the first was carried out.
        assert!(set(&[step("a", "b"), step("a", "c")], "a").is_err());
    }

    #[test]
    fn a_pin_needs_a_full_commit_and_one_for_each_path() {
        let one = json!({"path":"dep","sha":sha("b"),"source":"dep main"});
        let parse = |want: Value| Pin::parse(&json!({"text":"Pin.","want":want}));
        assert!(parse(json!([one])).is_ok());
        let mut short = one.clone();
        short["sha"] = json!("bbbbbbbb");
        let mut nowhere = one.clone();
        nowhere["path"] = json!("");
        for bad in [
            json!([]),
            json!([one, one]),
            json!([short]),
            json!([nowhere]),
        ] {
            assert!(parse(bad.clone()).is_err(), "{bad}");
        }
    }

    #[test]
    fn only_submodules_are_read_and_the_commit_names_each_pin() {
        let (a, b) = (sha("a"), sha("b"));
        let listed = format!(
            "160000 commit {a}\tvendor/a, b\0100644 blob {b}\tfile\0040000 tree {b}\tvendor\0"
        );
        assert_eq!(submodules(&listed), Held::from([("vendor/a, b".into(), a)]));
        assert_eq!(
            message(&pin(json!([])).want).unwrap(),
            "Pin demo at bbbbbbbb\n\ndemo main at bbbbbbbb in vendor/demo.\ncore in demo at dddddddd in vendor/core."
        );
        assert_eq!(message(&[]), None);
    }
}
