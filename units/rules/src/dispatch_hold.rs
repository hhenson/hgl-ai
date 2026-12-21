use serde::{Deserialize, Serialize};

use crate::Seat;

/// The `HGL_STATE` key holding the [`Holds`] document.
pub const KEY: &str = "dispatch_hold";
/// Longest reason, after escaping.
pub const MAX_REASON: usize = 200;
/// Longest `by`, after escaping.
pub const MAX_BY: usize = 64;
/// Most holds at once: a value stays well under the hub's limit.
pub const MAX_HOLDS: usize = 64;

/// Every hold in force, and the next id to give. Kept (with no holds) after the last
/// clear, so an id is never reused.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holds {
    #[serde(default)]
    pub next: u64,
    #[serde(default)]
    pub holds: Vec<Hold>,
}

/// One hold. A seat is held when the hold's host (if any) is the host serving it, and
/// the hold names the seat or, naming none, every seat but the controller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hold {
    pub id: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub seats: Vec<Seat>,
    pub reason: String,
    pub by: String,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub restart: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub covers: Option<serde_json::Value>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Hold {
    /// Whether this hold covers `seat` served on `host`. The controller is held only
    /// when named.
    pub fn covers(&self, host: &str, seat: &Seat, controller: &Seat) -> bool {
        if self.host.as_deref().is_some_and(|h| h != host) {
            return false;
        }
        if self.restart == Some(true) {
            return true;
        }
        if self.seats.is_empty() {
            seat != controller
        } else {
            self.seats.contains(seat)
        }
    }

    /// Whether the hold's scope is exactly `host` and `seats` (in any order).
    pub fn scoped(&self, host: Option<&str>, seats: &[Seat]) -> bool {
        let mut a = self.seats.clone();
        let mut b = seats.to_vec();
        a.sort();
        a.dedup();
        b.sort();
        b.dedup();
        self.covers.is_none() && self.host.as_deref() == host && a == b
    }

    /// `#3 host h seats w1 w2: reason (by controller at STAMP)`.
    pub fn describe(&self) -> String {
        let mut s = format!("#{}", self.id);
        if let Some(covers) = &self.covers {
            s.push_str(&format!(" {covers}"));
        } else {
            match (&self.host, self.seats.is_empty()) {
                (None, true) => s.push_str(" every seat"),
                (Some(h), true) => s.push_str(&format!(" every seat on {h}")),
                (h, false) => {
                    let names: Vec<&str> = self.seats.iter().map(Seat::as_str).collect();
                    s.push_str(&format!(" seats {}", names.join(" ")));
                    if let Some(h) = h {
                        s.push_str(&format!(" on {h}"));
                    }
                }
            }
        }
        if let Some(until) = &self.until {
            s.push_str(&format!(" until {until}"));
        }
        format!("{s}: {} (by {} at {})", self.reason, self.by, self.at)
    }
}

impl Holds {
    /// Parse the stored value; an absent key is no hold.
    pub fn parse(value: Option<&str>) -> Result<Holds, String> {
        match value {
            None => Ok(Holds::default()),
            Some(v) => serde_json::from_str(v).map_err(|e| format!("{KEY}: {e}")),
        }
    }

    /// The first hold covering `seat` served on `host`, if any.
    pub fn holding(&self, host: &str, seat: &Seat, controller: &Seat) -> Option<&Hold> {
        self.holds.iter().find(|h| h.covers(host, seat, controller))
    }

    /// Add a hold and return its id.
    pub fn add(&mut self, mut hold: Hold) -> Result<u64, String> {
        if self.holds.len() >= MAX_HOLDS {
            return Err(format!(
                "{} holds already; clear one first",
                self.holds.len()
            ));
        }
        let id = self
            .next
            .max(
                self.holds
                    .iter()
                    .map(|h| h.id.saturating_add(1))
                    .max()
                    .unwrap_or(1),
            )
            .max(1);
        hold.id = id;
        self.next = id.checked_add(1).ok_or("hold ids exhausted")?;
        self.holds.push(hold);
        Ok(id)
    }

    /// Remove the holds `gone` picks; returns them.
    pub fn remove(&mut self, mut gone: impl FnMut(&Hold) -> bool) -> Vec<Hold> {
        let (out, keep) = std::mem::take(&mut self.holds)
            .into_iter()
            .partition(|h| gone(h));
        self.holds = keep;
        out
    }
}

/// A host label as the configuration allows it: `[a-z0-9-]`, at most 32, no leading `-`.
pub fn check_host(h: &str) -> Result<(), String> {
    let ok = !h.is_empty()
        && h.len() <= 32
        && h.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !h.starts_with('-');
    if ok {
        Ok(())
    } else {
        Err(format!("host label {h:?}: use [a-z0-9-], at most 32"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seat(s: &str) -> Seat {
        Seat::new(s).unwrap()
    }

    fn hold(host: Option<&str>, seats: &[&str]) -> Hold {
        Hold {
            id: 0,
            host: host.map(String::from),
            seats: seats.iter().map(|s| seat(s)).collect(),
            reason: "cutover".into(),
            by: "controller".into(),
            at: "20261205T140200Z".into(),
            until: None,
            restart: None,
            covers: None,
            extra: Default::default(),
        }
    }

    #[test]
    fn scope_and_the_controller() {
        let c = seat("controller");
        let all = hold(None, &[]);
        assert!(all.covers("h1", &seat("w1"), &c));
        assert!(!all.covers("h1", &c, &c), "the controller is exempt");
        let host = hold(Some("h1"), &[]);
        assert!(host.covers("h1", &seat("w1"), &c));
        assert!(!host.covers("h2", &seat("w1"), &c));
        assert!(!host.covers("h1", &c, &c));
        let named = hold(None, &["w1", "controller"]);
        assert!(named.covers("h2", &seat("w1"), &c));
        assert!(named.covers("h2", &c, &c), "held when named");
        assert!(!named.covers("h2", &seat("w2"), &c));
        let both = hold(Some("h1"), &["w1"]);
        assert!(both.covers("h1", &seat("w1"), &c));
        assert!(!both.covers("h2", &seat("w1"), &c));
    }

    #[test]
    fn ids_are_never_reused() {
        let mut hs = Holds::default();
        assert_eq!(hs.add(hold(None, &["w1"])).unwrap(), 1);
        assert_eq!(hs.add(hold(Some("h1"), &[])).unwrap(), 2);
        assert_eq!(hs.remove(|_| true).len(), 2);
        let text = serde_json::to_string(&hs).unwrap();
        let mut back = Holds::parse(Some(&text)).unwrap();
        assert_eq!(back.add(hold(None, &[])).unwrap(), 3);
        assert_eq!(Holds::parse(None).unwrap(), Holds::default());
        assert!(Holds::parse(Some("not json")).is_err());
    }

    #[test]
    fn exact_scope_and_description() {
        let h = hold(Some("h1"), &["w2", "w1"]);
        assert!(h.scoped(Some("h1"), &[seat("w1"), seat("w2")]));
        assert!(!h.scoped(None, &[seat("w1"), seat("w2")]));
        assert!(!h.scoped(Some("h1"), &[seat("w1")]));
        assert_eq!(
            h.describe(),
            "#0 seats w2 w1 on h1: cutover (by controller at 20261205T140200Z)"
        );
        assert!(hold(None, &[]).describe().starts_with("#0 every seat:"));
        assert!(
            hold(Some("h1"), &[])
                .describe()
                .starts_with("#0 every seat on h1:")
        );
    }

    #[test]
    fn host_labels() {
        assert!(check_host("build-1").is_ok());
        for bad in ["", "-a", "A", "a.b", &"a".repeat(33)] {
            assert!(check_host(bad).is_err(), "{bad}");
        }
    }
}
