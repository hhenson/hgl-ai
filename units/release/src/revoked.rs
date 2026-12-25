//! The bridges that the owner has revoked (hgl-ai#4639), from the lander's own settings:
//! `landing.revoked` of the file that `[release] landing` names. The unit reads nothing else
//! of that file. It is read again at each look, so a new row needs no restart. Where it cannot
//! be read it is not known whom it revokes, so no receipt counts until it can be.

use std::path::PathBuf;

use anyhow::{Context as _, Result, anyhow, ensure};
use hgl_ai_kit::way::Check;

use crate::{installed::named, schema};

const CONTRACT: &str = "file.lander.landing.v1";
const NAME: &str = "landing";

/// Where the file is named: the service's host file.
pub struct Rules(Option<PathBuf>);

/// A bridge, and the last place among the events up to which it does not count.
pub type Row = (String, u64);

/// Whose receipts do not count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Revoked {
    Rows(Vec<Row>),
    /// The file cannot be read.
    Unknown,
}

impl Revoked {
    /// The lander's rule: any row of the sender covers what it sent up to `through_seq`, or
    /// all of it where the row has none.
    pub fn covers(&self, sender: &str, seq: u64) -> bool {
        match self {
            Self::Rows(rows) => rows.iter().any(|(who, to)| who == sender && seq <= *to),
            Self::Unknown => true,
        }
    }
}

/// Read the text of the lander's settings. No error shows what it holds.
pub fn read(text: &str) -> Result<Vec<Row>> {
    let table: toml::Table = toml::from_str(text).map_err(|_| anyhow!("it is no TOML"))?;
    let landing = table.get(NAME).and_then(|landing| landing.get("revoked"));
    let rows = landing.and_then(toml::Value::as_array);
    let mut out = Vec::new();
    for row in rows.into_iter().flatten() {
        // As JSON a float such as 48210.0 would pass the contract.
        let through = match row.get("through_seq") {
            None => u64::MAX,
            Some(seq) => {
                let seq = seq.as_integer().and_then(|seq| u64::try_from(seq).ok());
                seq.filter(|seq| *seq > 0)
                    .context("a `through_seq` is no place of an event")?
            }
        };
        let who = row.get("identity").and_then(toml::Value::as_str);
        out.push((who.unwrap_or_default().to_owned(), through));
    }
    ensure!(
        schema::accepts(CONTRACT, &serde_json::to_value(&table)?),
        "it does not match {CONTRACT}"
    );
    Ok(out)
}

impl Rules {
    /// `None`: there is no host file, so none is named.
    pub fn new(host_file: Option<PathBuf>) -> Self {
        Self(host_file)
    }

    /// What is in force. An error says why that is not known.
    pub fn now(&self) -> Result<Vec<Row>> {
        let path = named(self.0.as_deref(), NAME)?;
        let path = path.context("[release] landing does not name the lander's settings")?;
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow!("the lander's settings cannot be read: {}", e.kind()))?;
        read(&text).context("the lander's settings cannot be read")
    }

    pub fn check(&self) -> Check {
        match self.now() {
            Ok(rows) => {
                let who = |(who, to): &Row| match *to {
                    u64::MAX => who.clone(),
                    to => format!("{who} through {to}"),
                };
                let detail = match rows.is_empty() {
                    true => "no bridge is revoked".into(),
                    false => rows.iter().map(who).collect::<Vec<_>>().join(", "),
                };
                Check::ok(NAME, detail)
            }
            Err(why) => Check::warn(
                NAME,
                format!("{why:#}: no receipt for a landing counts until they can be"),
                "name the file of the landing rules in `landing` of [release], such as \
                 /etc/hgl-v3/landing.toml; it needs no restart",
            ),
        }
    }
}
