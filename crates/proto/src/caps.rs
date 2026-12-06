//! Capability rows on the hub (hgl-ai#1069, migration C1b): one cell per seat and
//! role, held as `cap.<seat>.<role>` in [`KV_CAPS`]. A capability is a role made finer
//! (design/components/seats.md): for an implementor or a reviewer the complexity and
//! the risk the seat can take, and, when the controller adds one, a model family as a
//! further rule (design/components/roles.md "Which seat"). The controller or the owner
//! writes the table; every change is recorded in `decisions.log` with its reason.

use super::*;

/// The bucket holding the capability table.
pub const KV_CAPS: &str = "HGL_CAPS";

/// The capability keys' one prefix.
pub const CAPS_PREFIX: &str = "cap.";

/// Current capability cell version.
pub const CAP_VERSION: u32 = 1;

/// The longest reason for one capability change (one line, no control characters).
pub const CAP_REASON_MAX: usize = 200;

string_enum!(
    /// The complexity a capability cell covers; `any` covers every class.
    Complexity, "capability complexity", {
    Simple => "simple", Standard => "standard", Complex => "complex", Any => "any" });

string_enum!(
    /// The risk a capability cell covers; `any` covers every risk.
    Risk, "capability risk", {
    Low => "low", Ordinary => "ordinary", Sensitive => "sensitive", Any => "any" });

/// `cap.<seat>.<role>`: the key of one capability cell.
pub fn cap_key(seat: &Seat, role: Role) -> String {
    format!("{CAPS_PREFIX}{seat}.{role}")
}

/// The seat and role a capability key names, when it is well formed.
pub fn cap_key_parts(key: &str) -> Option<(Seat, Role)> {
    let rest = key.strip_prefix(CAPS_PREFIX)?;
    let (seat, role) = rest.split_once('.')?;
    if role.contains('.') {
        return None;
    }
    Some((seat.parse().ok()?, role.parse().ok()?))
}

/// The prefix of one capability cell's pending-decision keys:
/// `pending.<seat>.<role>.<token>`.
pub const PENDING_PREFIX: &str = "pending.";

/// `pending.<seat>.<role>.<token>`: the durable record of one interrupted decision
/// on the cell, its exact `decisions.log` line. The token is the decision's stable
/// operation identity ([`pending_identity`]), so a retry of the same command finds
/// the same record, and an intervening writer's own decision never collides with it.
pub fn pending_key(seat: &Seat, role: Role, token: &str) -> String {
    format!("{PENDING_PREFIX}{seat}.{role}.{token}")
}

/// `pending.<seat>.<role>.` with `token` appended: the prefix one cell's pending
/// keys share.
pub fn pending_cell_prefix(seat: &Seat, role: Role) -> String {
    format!("{PENDING_PREFIX}{seat}.{role}.")
}

/// The seat and role a pending-decision key names, when it is well formed.
pub fn pending_key_parts(key: &str) -> Option<(Seat, Role)> {
    let rest = key.strip_prefix(PENDING_PREFIX)?;
    let (seat, rest) = rest.split_once('.')?;
    let (role, token) = rest.split_once('.')?;
    if role.contains('.') || token.is_empty() || token.contains('.') {
        return None;
    }
    Some((seat.parse().ok()?, role.parse().ok()?))
}

/// The stable operation identity of one capability decision: the verb, the seat,
/// the role, the reason and, for a set, the wanted cell. Every retry of the same
/// command hashes to the same identity; a different decision does not.
pub fn pending_identity(verb: &str, seat: &Seat, role: Role, reason: &str, want: &str) -> String {
    // FNV-1a, fixed and deterministic, never a seeded hasher: every process
    // retrying the same command must hash to the same identity.
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for part in [verb, seat.as_str(), role.as_str(), reason, want] {
        for b in part.bytes() {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        // The separator byte is no UTF-8 byte, so parts cannot run together.
        h ^= 0xff;
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Current pending-intent version.
pub const PENDING_VERSION: u32 = 1;

/// The durable record of one interrupted capability decision: its exact
/// `decisions.log` line and the cell revision the intent read (the mutation's
/// compare-and-set base). Written before the mutation, so a crash at any point
/// leaves the record a retry needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingIntent {
    pub v: u32,
    pub line: String,
    pub base: u64,
}

impl PendingIntent {
    pub fn check(&self) -> Result<(), ProtoError> {
        if self.v != PENDING_VERSION {
            return Err(ProtoError::Note(format!(
                "pending intent: unsupported version {}",
                self.v
            )));
        }
        if self.line.trim() != self.line
            || self.line.is_empty()
            || self.line.chars().any(char::is_control)
        {
            return Err(ProtoError::Note(
                "pending intent: the line is not one line".to_string(),
            ));
        }
        Ok(())
    }

    pub fn parse(s: &str) -> Result<Self, ProtoError> {
        let intent: Self = serde_json::from_str(s).map_err(|e| ProtoError::Note(e.to_string()))?;
        intent.check()?;
        Ok(intent)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a pending intent serializes")
    }
}

/// Validate the reason of one capability change.
pub fn check_reason(reason: &str) -> Result<(), ProtoError> {
    let ok = !reason.trim().is_empty()
        && reason.len() <= CAP_REASON_MAX
        && !reason.chars().any(char::is_control);
    if ok {
        Ok(())
    } else {
        Err(ProtoError::Note(format!(
            "capability reason: one line of at most {CAP_REASON_MAX} bytes"
        )))
    }
}

/// One capability cell: the seat, the role and, for an implementor or a reviewer, the
/// complexity and the risk the seat can take. A cell may add a model family as a
/// further rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capability {
    pub v: u32,
    pub seat: Seat,
    pub role: Role,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub complexity: Option<Complexity>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub risk: Option<Risk>,
    /// A further rule the controller may add: the model family the capability binds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<Family>,
}

impl Capability {
    /// An implementor or a reviewer cell carries a complexity and a risk; the other
    /// roles carry neither.
    pub fn check(&self) -> Result<(), ProtoError> {
        if self.v != CAP_VERSION {
            return Err(ProtoError::Note(format!(
                "capability {} {}: unsupported version {}",
                self.seat, self.role, self.v
            )));
        }
        let graded = matches!(self.role, Role::Implementor | Role::Reviewer);
        match (graded, self.complexity, self.risk) {
            (true, None, _) | (true, _, None) => Err(ProtoError::Note(format!(
                "capability {} {}: an implementor or reviewer cell names a complexity and a risk",
                self.seat, self.role
            ))),
            (false, Some(_), _) | (false, _, Some(_)) => Err(ProtoError::Note(format!(
                "capability {} {}: only an implementor or reviewer cell carries a complexity or a risk",
                self.seat, self.role
            ))),
            _ => Ok(()),
        }
    }

    /// Parse and check one stored cell.
    pub fn parse(s: &str) -> Result<Self, ProtoError> {
        let cell: Self = serde_json::from_str(s).map_err(|e| ProtoError::Note(e.to_string()))?;
        cell.check()?;
        Ok(cell)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("a capability serializes")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(seat: &str, role: Role) -> Capability {
        Capability {
            v: CAP_VERSION,
            seat: Seat::new(seat).unwrap(),
            role,
            complexity: None,
            risk: None,
            family: None,
        }
    }

    #[test]
    fn keys_round_trip_and_reject_malformed() {
        let key = cap_key(&Seat::new("w5").unwrap(), Role::Implementor);
        assert_eq!(key, "cap.w5.implementor");
        assert_eq!(
            cap_key_parts(&key),
            Some((Seat::new("w5").unwrap(), Role::Implementor))
        );
        for bad in [
            "",
            "cap.",
            "cap.w5",
            "cap.w5.",
            "cap.w5.x.y",
            "cap.W5.implementor",
        ] {
            assert_eq!(cap_key_parts(bad), None, "{bad:?}");
        }
        let pending = pending_key(&Seat::new("w5").unwrap(), Role::Reviewer, "t-1");
        assert_eq!(pending, "pending.w5.reviewer.t-1");
        assert_eq!(
            pending_key_parts(&pending),
            Some((Seat::new("w5").unwrap(), Role::Reviewer))
        );
        assert_eq!(
            pending_cell_prefix(&Seat::new("w5").unwrap(), Role::Reviewer),
            "pending.w5.reviewer."
        );
        for bad in [
            "",
            "pending.w5",
            "pending.w5.reviewer",
            "pending.w5.x.y.z.q",
        ] {
            assert_eq!(pending_key_parts(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn cells_check_their_shape_and_round_trip() {
        let mut graded = cell("w5", Role::Implementor);
        assert!(graded.check().is_err());
        graded.complexity = Some(Complexity::Complex);
        graded.risk = Some(Risk::Any);
        graded.family = Some(Family::Claude);
        graded.check().unwrap();
        let back = Capability::parse(&graded.to_json()).unwrap();
        assert_eq!(back, graded);

        let plain = cell("w1", Role::Architect);
        plain.check().unwrap();
        assert_eq!(Capability::parse(&plain.to_json()).unwrap(), plain);

        let mut over = cell("w1", Role::Architect);
        over.complexity = Some(Complexity::Any);
        assert!(over.check().is_err());
        assert!(cell("w5", Role::Reviewer).check().is_err());

        let old = graded.to_json().replace("\"v\":1", "\"v\":2");
        assert!(Capability::parse(&old).is_err());
    }

    #[test]
    fn identities_are_stable_per_operation_and_intents_round_trip() {
        let seat = Seat::new("w5").unwrap();
        let one = pending_identity("set", &seat, Role::Implementor, "scarcity", r#"{"v":1}"#);
        // The same command hashes to the same identity, however many retries.
        assert_eq!(
            one,
            pending_identity("set", &seat, Role::Implementor, "scarcity", r#"{"v":1}"#)
        );
        // A different wanted cell, reason, verb, seat or role is a different operation.
        assert_ne!(
            one,
            pending_identity("set", &seat, Role::Implementor, "scarcity", r#"{"v":2}"#)
        );
        assert_ne!(
            one,
            pending_identity("set", &seat, Role::Implementor, "other", r#"{"v":1}"#)
        );
        assert_ne!(
            one,
            pending_identity("unset", &seat, Role::Implementor, "scarcity", "")
        );
        assert_ne!(
            one,
            pending_identity(
                "set",
                &Seat::new("r13").unwrap(),
                Role::Implementor,
                "scarcity",
                r#"{"v":1}"#
            )
        );
        // The token fits a pending key.
        assert_eq!(
            pending_key_parts(&pending_key(&seat, Role::Reviewer, &one)),
            Some((seat.clone(), Role::Reviewer))
        );

        let intent = PendingIntent {
            v: PENDING_VERSION,
            line: "20261206T041100Z capability set w5 implementor (revision 0): scarcity".into(),
            base: 0,
        };
        intent.check().unwrap();
        assert_eq!(PendingIntent::parse(&intent.to_json()).unwrap(), intent);
        let mut bad = intent.clone();
        bad.line = "two\nlines".into();
        assert!(bad.check().is_err());
        assert!(PendingIntent::parse("not json").is_err());
    }

    #[test]
    fn complexity_risk_and_reasons_validate() {
        assert_eq!(Complexity::ALL.len(), 4);
        for (s, want) in [
            ("simple", Complexity::Simple),
            ("standard", Complexity::Standard),
            ("complex", Complexity::Complex),
            ("any", Complexity::Any),
        ] {
            assert_eq!(s.parse::<Complexity>().unwrap(), want);
        }
        assert!("huge".parse::<Complexity>().is_err());
        assert!("low".parse::<Risk>().is_ok());
        assert_eq!(Risk::ALL.len(), 4);
        assert!(check_reason("one line").is_ok());
        assert!(check_reason("").is_err());
        assert!(check_reason("  ").is_err());
        assert!(check_reason(&"a".repeat(CAP_REASON_MAX + 1)).is_err());
        assert!(check_reason("two\nlines").is_err());
    }
}
