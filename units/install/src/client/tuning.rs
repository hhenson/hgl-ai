//! `[bridge.tuning]` of a stage: figures of the bridge (hgl-ai#7210). The bridge reads the table
//! of the same name in the host file again at each beat. The figures and their rules are the
//! kit's. Here is how a stage's table goes over the one of the host file.
use super::*;
use hgl_ai_kit::tuning::Tuning;

/// The figures of this host's bridge, by `[bridge]` of its host file. For a wrong table the
/// bridge keeps its last good figures, which install does not know: that is refused.
pub(super) fn of(bridge: Option<&toml::Value>) -> Result<Tuning> {
    Ok(Tuning::from_table(bridge.and_then(|b| b.get("tuning")))?)
}

/// `[bridge]` of a stage. The rest of that table is install's own.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bridge {
    tuning: toml::Table,
}

impl Bridge {
    /// The table for the host file, and what it sets: these figures over those that it has. The
    /// bridge would keep its last good ones for a bad table, and would not start with it, so a
    /// bad one does not get there. `bridge` is that table of the host file.
    pub(super) fn over(&self, bridge: Option<&toml::Value>) -> Result<(toml::Value, Tuning)> {
        ensure!(!self.tuning.is_empty(), "[bridge.tuning] names no figure");
        // The kit takes it from an older host file alone, where it stays.
        ensure!(
            !self.tuning.contains_key("held_notes"),
            "held_notes of [bridge.tuning] has no effect any more: leave it out"
        );
        let mut all = match bridge.and_then(|b| b.get("tuning")) {
            Some(now) => now
                .as_table()
                .context("[bridge.tuning] in the host file is no table")?
                .clone(),
            None => toml::Table::new(),
        };
        all.extend(self.tuning.clone());
        let all = toml::Value::Table(all);
        let set = Tuning::from_table(Some(&all))?;
        Ok((all, set))
    }

    /// Whether this stage says how many volumes `[load]` may name.
    pub(super) fn sets_volumes(&self) -> bool {
        self.tuning.contains_key("load_volumes")
    }

    /// The figures of this stage, for the operator.
    pub(super) fn shown(&self) -> String {
        let one = |(key, value): (&String, &toml::Value)| format!("{key} {value}");
        self.tuning.iter().map(one).collect::<Vec<_>>().join(", ")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> toml::Table {
        toml::from_str(text).unwrap()
    }

    fn over(given: &str, now: &str) -> Result<toml::Table> {
        let stage: Bridge = toml::from_str(&format!("[tuning]\n{given}"))?;
        let (all, set) = stage.over(table(now).get("bridge"))?;
        assert_eq!(Tuning::from_table(Some(&all))?, set);
        Ok(all.try_into()?)
    }

    #[test]
    fn a_stage_sets_the_figures_that_it_names_and_keeps_the_others() {
        for before in ["", "[bridge]\nhost='one'"] {
            let set = over("load_volumes=9", before).unwrap();
            assert_eq!(set, table("load_volumes=9"));
        }
        let before = "[bridge.tuning]\nquiet_beats=3\nload_volumes=9\nheld_notes=1";
        assert_eq!(
            over("load_volumes=8\nusage_min_s=90", before).unwrap(),
            table("quiet_beats=3\nload_volumes=8\nheld_notes=1\nusage_min_s=90")
        );
        // A wrong figure that is there is refused, unless this stage corrects it.
        let wrong = "[bridge.tuning]\nquiet_beats=0";
        let why = over("load_volumes=9", wrong).unwrap_err().to_string();
        assert!(why.contains("quiet_beats"), "{why}");
        over("quiet_beats=1", wrong).unwrap();
        for wrong in ["[bridge]\ntuning=1", "[bridge.tuning]\nother=1"] {
            assert!(over("load_volumes=9", wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn the_figures_hold_the_kits_rules_beside_those_of_the_host() {
        for (bad, why) in [
            ("load_volumes=65", "load_volumes"),
            ("quiet_beats=0", "quiet_beats"),
            ("quiet_beats='1'", "quiet_beats"),
            ("quite_beats=3", "quite_beats"),
            ("held_notes=1", "no effect"),
            ("quiet_beats=3\nheld_notes=1", "no effect"),
            ("", "names no figure"),
        ] {
            let said = over(bad, "").unwrap_err().to_string();
            assert!(said.contains(why), "{bad}: {said}");
        }
        // Good beside the defaults, and not beside what the host has.
        let host = "[bridge.tuning]\nload_history_every_s=60\nload_history_s=60";
        over("load_every_s=61", "").unwrap();
        assert!(over("load_every_s=61", host).is_err());
        assert!(toml::from_str::<Bridge>("").is_err());
        assert!(toml::from_str::<Bridge>("host='one'\n[tuning]\nquiet_beats=3").is_err());
    }

    #[test]
    fn a_stages_volumes_and_their_most_go_together() {
        let head = "host='one'\nmachine='m'\nuser='u'\nendpoint='nats://h:1'\n";
        let list = |n: usize| {
            let rows: Vec<_> = (0..n)
                .map(|i| format!("{{ name = 'v{i}', path = '/' }}"))
                .collect();
            format!("[load]\nvolumes = [{}]\n", rows.join(", "))
        };
        let set = |most: usize| format!("[bridge.tuning]\nload_volumes = {most}\n");
        let configure = |tables: &str, host: &str| {
            let stage: Stage = toml::from_str(&format!("{head}{tables}")).unwrap();
            stage.configure(
                Role::Seat,
                &mut Settings::default(),
                (&table(host), Path::new("host.toml")),
            )
        };
        // The list goes by the figure of its own stage, before that of the host.
        for host in [String::new(), set(3)] {
            let new = configure(&(set(9) + &list(9)), &host).unwrap();
            assert_eq!(new.load.unwrap()["volumes"].as_array().unwrap().len(), 9);
            assert_eq!(new.tuning.unwrap(), table("load_volumes = 9").into());
            assert!(configure(&(set(9) + &list(10)), &host).is_err());
        }
        // A figure alone is not below the list that is there.
        let host = set(9) + &list(9);
        let why = format!("{:#}", configure(&set(8), &host).err().unwrap());
        assert!(why.contains("more than 8 volumes"), "{why}");
        configure(&(set(8) + &list(8)), &host).unwrap();
        configure("[bridge.tuning]\nquiet_beats = 3\n", &host).unwrap();
        // The bridge takes an empty table for no volumes, and refuses these others.
        configure(&set(1), "[load]\n").unwrap();
        for wrong in [
            "load = 1\n",
            "[load]\nvolume = []\n",
            "[load]\nvolumes = 1\n",
        ] {
            let why = configure(&set(9), wrong).err().unwrap().to_string();
            assert!(why.contains("invalid [load]"), "{wrong}: {why}");
        }
        // Without the tables nothing changes.
        let none = configure("", &host).unwrap();
        assert!(none.load.is_none() && none.tuning.is_none());
        // The build home has no bridge.
        let stage: Stage = toml::from_str(&format!("{head}{}", set(9))).unwrap();
        assert!(Role::Build.inputs(&stage).is_err());
        Role::Seat.inputs(&stage).unwrap();
    }
}
