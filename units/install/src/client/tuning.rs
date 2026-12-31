//! `[bridge.tuning]` of a stage: figures of the bridge (hgl-ai#7210). The bridge reads the table
//! of the same name in the host file again at each beat.
use super::*;
use hgl_ai_kit::{Alive, hub::nats::ACK_WAIT};

/// The bridge's figures and its defaults (units/bridge, `src/tuning.rs`). `held_notes` is not
/// here: it has no effect any more.
const FIGURES: [(&str, u32); 28] = [
    ("close_again_s", 30),
    ("debt_retry_s", 3600),
    ("quiet_beats", 10),
    ("state_beats", 20),
    ("late_note_s", 30),
    ("hub_retry_s", 2),
    ("seat_lease_s", LEAST_LEASE_S),
    ("usage_every_s", 900),
    ("usage_min_s", 60),
    ("usage_limit_s", 300),
    ("usage_age_s", 3600),
    ("return_after_s", 1),
    ("load_every_s", 30),
    ("load_history_every_s", 600),
    ("load_history_s", 86400),
    ("load_history_rows", 288),
    ("load_volumes", load::DEFAULT as u32),
    ("load_silent_after", Alive::SILENT_AFTER as u32),
    ("host_every_s", 600),
    ("hub_store_wait_s", 5),
    ("hub_store_answer_bytes", 1 << 20),
    ("volume_wait_s", 5),
    ("helper_report_s", 3600),
    ("repositories_every_s", 600),
    ("repositories_wait_s", 30),
    ("tree_limit_s", 600),
    ("override_wait_s", 300),
    ("wait_receipts", 32),
];
const BEAT_S: u32 = 30;
const LEAST_LEASE_S: u32 = 120;
const MOST_RECEIPTS: u32 = 64;
const SILENT_AFTER: std::ops::RangeInclusive<u32> = 2..=100;

/// `[bridge]` of a stage. The rest of that table is install's own.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bridge {
    tuning: toml::Table,
}

impl Bridge {
    /// The table for the host file: these figures over those that it has. The bridge would keep
    /// its last good ones for a bad table, and would not start with it, so a bad one does not
    /// get there. `bridge` is that table of the host file.
    pub(super) fn over(&self, bridge: Option<&toml::Value>) -> Result<toml::Table> {
        ensure!(!self.tuning.is_empty(), "[bridge.tuning] names no figure");
        for key in self.tuning.keys() {
            ensure!(
                FIGURES.iter().any(|(name, _)| name == key),
                "[bridge.tuning] has no figure {key}"
            );
        }
        let mut all = match bridge.and_then(|b| b.get("tuning")) {
            Some(now) => now
                .as_table()
                .context("[bridge.tuning] in the host file is no table")?
                .clone(),
            None => toml::Table::new(),
        };
        all.extend(self.tuning.clone());
        valid(&all)?;
        Ok(all)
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

/// The bridge's own rules (units/bridge, `Tuning::valid`).
fn valid(table: &toml::Table) -> Result<()> {
    let mut set = BTreeMap::from(FIGURES);
    for (key, value) in table {
        // The bridge still takes it from an older host file.
        if key == "held_notes" {
            continue;
        }
        let figure = set
            .get_mut(key.as_str())
            .with_context(|| format!("[bridge.tuning] in the host file has an unknown {key}"))?;
        let given = value.as_integer().and_then(|n| u32::try_from(n).ok());
        *figure = given.filter(|n| *n > 0).with_context(|| {
            let most = u32::MAX;
            format!("{key} of [bridge.tuning] is not a whole number from 1 to {most}")
        })?;
    }
    let ack_wait = ACK_WAIT.as_secs();
    ensure!(
        set["hub_retry_s"] <= BEAT_S,
        "hub_retry_s of [bridge.tuning] is over {BEAT_S}, the bridge's beat"
    );
    ensure!(
        set["seat_lease_s"] >= LEAST_LEASE_S,
        "seat_lease_s of [bridge.tuning] is under {LEAST_LEASE_S}, so a seat could have two bridges"
    );
    ensure!(
        u64::from(set["return_after_s"]) <= ack_wait,
        "return_after_s of [bridge.tuning] is over {ack_wait}, the hub's wait for an acknowledgement"
    );
    let (every, rows) = (set["load_history_every_s"], set["load_history_rows"]);
    ensure!(
        set["load_every_s"] <= every,
        "load_every_s of [bridge.tuning] is over load_history_every_s ({every})"
    );
    ensure!(
        set["load_history_s"].div_ceil(every) <= rows,
        "load_history_s of [bridge.tuning] is over load_history_rows ({rows}) times load_history_every_s ({every})"
    );
    ensure!(
        set["load_volumes"] as usize <= load::MOST,
        "load_volumes of [bridge.tuning] is over {}",
        load::MOST
    );
    ensure!(
        SILENT_AFTER.contains(&set["load_silent_after"]),
        "load_silent_after of [bridge.tuning] is not from {} to {}",
        SILENT_AFTER.start(),
        SILENT_AFTER.end()
    );
    ensure!(
        set["wait_receipts"] <= MOST_RECEIPTS,
        "wait_receipts of [bridge.tuning] is over {MOST_RECEIPTS}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> toml::Table {
        toml::from_str(text).unwrap()
    }

    fn over(given: &str, now: &str) -> Result<toml::Table> {
        let stage: Bridge = toml::from_str(&format!("[tuning]\n{given}"))?;
        stage.over(table(now).get("bridge"))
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
    fn the_figures_hold_the_bridges_rules() {
        // Each default is one that a stage can go back to.
        for (key, default) in FIGURES {
            over(&format!("{key}={default}"), "").unwrap();
            for bad in ["0", "-1", "1.0", "'1'", "4294967296"] {
                let why = over(&format!("{key}={bad}"), "").unwrap_err().to_string();
                assert!(why.contains(key), "{key}={bad}: {why}");
            }
        }
        for good in [
            "hub_retry_s=30",
            "seat_lease_s=121",
            "return_after_s=300",
            "load_every_s=600",
            "load_history_s=172800",
            "load_history_rows=144",
            "load_history_s=600000\nload_history_rows=1000",
            "load_volumes=64",
            "load_silent_after=2",
            "load_silent_after=100",
            "wait_receipts=64",
        ] {
            over(good, "").unwrap();
        }
        for bad in [
            "hub_retry_s=31",
            "seat_lease_s=119",
            "return_after_s=301",
            "load_every_s=601",
            "load_history_every_s=299",
            "load_history_s=172801",
            "load_history_rows=143",
            "load_volumes=65",
            "load_silent_after=1",
            "load_silent_after=101",
            "wait_receipts=65",
            "quite_beats=3",
            "held_notes=1",
            "",
        ] {
            assert!(over(bad, "").is_err(), "{bad}");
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
            stage.configure(Role::Seat, &mut Settings::default(), &table(host))
        };
        // The list goes by the figure of its own stage, before that of the host.
        for host in [String::new(), set(3)] {
            let new = configure(&(set(9) + &list(9)), &host).unwrap();
            assert_eq!(new.load.unwrap()["volumes"].as_array().unwrap().len(), 9);
            assert_eq!(new.tuning.unwrap(), table("load_volumes = 9"));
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
