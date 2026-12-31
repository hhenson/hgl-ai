//! `[load]` of a stage: the volumes that the bridge reports (hgl-ai#4118, #4151). The bridge
//! reads the table of the same name in the host file again at each sample.
use super::*;

/// How many volumes the bridge takes where its host file does not say, and the most that the
/// file can say (units/bridge, `load_volumes` of `[bridge.tuning]`).
pub(super) const DEFAULT: usize = 8;
pub(super) const MOST: usize = 64;

/// How many volumes this host's bridge takes, by its `[bridge.tuning]`. For a wrong
/// figure the bridge keeps its last good one, which install does not know: that is refused.
fn most(tuning: Option<&toml::Table>) -> Result<usize> {
    let Some(set) = tuning.and_then(|t| t.get("load_volumes")) else {
        return Ok(DEFAULT);
    };
    set.as_integer()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| (1..=MOST).contains(n))
        .with_context(|| {
            format!("load_volumes of [bridge.tuning] in the host file is not from 1 to {MOST}")
        })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Load {
    volumes: Vec<Volume>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Volume {
    name: String,
    path: String,
}

impl Load {
    /// The table, by the bridge's own rules (units/bridge, `now.volumes`). It would keep its
    /// last good list for a bad one, so a bad one does not get there. `tuning` is
    /// `[bridge.tuning]` as this stage leaves it.
    pub(super) fn table(&self, tuning: Option<&toml::Table>) -> Result<toml::Value> {
        let all = &self.volumes;
        let most = most(tuning)?;
        ensure!(
            all.len() <= most,
            "load.volumes has more than {most} volumes, by load_volumes of [bridge.tuning]"
        );
        for (i, Volume { name, path }) in all.iter().enumerate() {
            let plain = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
            ensure!(
                name.len() <= 32
                    && name.bytes().next().is_some_and(plain)
                    && name.bytes().all(|c| plain(c) || c == b'-'),
                "the name {name:?} in load.volumes is not 1 to 32 of a-z, 0-9 and -, with no - \
                 first"
            );
            ensure!(
                path.starts_with('/') || path.starts_with("~/"),
                "the path of {name} in load.volumes must be absolute or start with ~/"
            );
            ensure!(
                all[..i].iter().all(|other| other.name != *name),
                "load.volumes has {name} twice"
            );
        }
        Ok(toml::Value::try_from(self)?)
    }

    /// The list in force, for the operator.
    pub(super) fn shown(&self) -> String {
        let one = |v: &Volume| format!("{} ({})", v.name, v.path);
        match self.volumes.is_empty() {
            true => "none".into(),
            false => self.volumes.iter().map(one).collect::<Vec<_>>().join(", "),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_volumes_hold_the_bridges_rules() {
        let read = |volumes: &str| -> Result<toml::Value> {
            toml::from_str::<Load>(&format!("volumes = [{volumes}]"))?.table(None)
        };
        let row = |name: &str, path: &str| format!("{{ name = '{name}', path = '{path}' }}");
        let many = |n| {
            (0..n)
                .map(|i| row(&format!("v{i}"), "/"))
                .collect::<Vec<_>>()
        };
        for good in [
            String::new(),
            row("system", "/"),
            row(&"a".repeat(32), "~/builds"),
            row("0-b", "/srv/b"),
            many(8).join(","),
        ] {
            read(&good).unwrap();
        }
        for (bad, why) in [
            (row("", "/"), "1 to 32"),
            (row(&"a".repeat(33), "/"), "1 to 32"),
            (row("-a", "/"), "1 to 32"),
            (row("A", "/"), "1 to 32"),
            (row("a_b", "/"), "1 to 32"),
            (row("a", "srv"), "absolute"),
            (row("a", "~other/x"), "absolute"),
            (row("a", ""), "absolute"),
            ([row("a", "/"), row("a", "/b")].join(","), "twice"),
            (many(9).join(","), "more than 8"),
            ("{ name = 'a' }".into(), "path"),
            ("{ name = 'a', path = '/', size = 1 }".into(), "size"),
        ] {
            let said = read(&bad).unwrap_err().to_string();
            assert!(said.contains(why), "{bad}: {said}");
        }
    }

    #[test]
    fn a_list_is_as_long_as_the_hosts_bridge_takes() {
        let table = |count: usize, host: &str| {
            let one = |i| Volume {
                name: format!("v{i}"),
                path: "/".into(),
            };
            let volumes = (0..count).map(one).collect();
            let host: toml::Table = toml::from_str(host).unwrap();
            let tuning = host.get("bridge").and_then(|b| b.get("tuning"));
            Load { volumes }.table(tuning.and_then(|t| t.as_table()))
        };
        let set = |figure: &str| format!("[bridge.tuning]\nload_volumes = {figure}");
        for (host, most) in [
            (String::new(), 8),
            ("[bridge]\nhost = 'one'".into(), 8),
            ("[bridge.tuning]\nquiet_beats = 3".into(), 8),
            (set("1"), 1),
            (set("3"), 3),
            (set("9"), 9),
            (set("64"), 64),
        ] {
            let taken = table(most, &host).unwrap();
            assert_eq!(taken["volumes"].as_array().unwrap().len(), most, "{host}");
            let said = table(most + 1, &host).unwrap_err().to_string();
            let why = format!("more than {most} volumes");
            assert!(said.contains(&why), "{host}: {said}");
        }
        for wrong in ["0", "65", "-1", "9.0", "'9'"] {
            let said = table(1, &set(wrong)).unwrap_err().to_string();
            assert!(said.contains("not from 1 to 64"), "{wrong}: {said}");
        }
    }
}
