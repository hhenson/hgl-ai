//! `[load]` of a stage: the volumes that the bridge reports (hgl-ai#4118, #4151). The bridge
//! reads the table of the same name in the host file again at each sample.
use super::*;

/// The most volumes that the bridge takes.
const MOST: usize = 8;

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
    /// last good list for a bad one, so a bad one does not get there.
    pub(super) fn table(&self) -> Result<toml::Value> {
        let all = &self.volumes;
        ensure!(
            all.len() <= MOST,
            "load.volumes has more than {MOST} volumes"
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
            toml::from_str::<Load>(&format!("volumes = [{volumes}]"))?.table()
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
}
