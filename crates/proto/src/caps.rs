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

/// The staged C1 pool conversion. It is outside `cap.*` so existing routing
/// readers ignore it, including binaries deployed before the migration.
pub const CAPS_POOL_MIGRATION_KEY: &str = "migration.pools";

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

/// The decision a capability change carries on its message: the stamp of the
/// decision and the reason. The `decisions.log` line is built from the message
/// alone, so it is the same line whoever writes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapsDecision {
    pub stamp: String,
    pub reason: String,
}

impl CapsDecision {
    pub fn check(&self) -> Result<(), ProtoError> {
        crate::check_stamp(&self.stamp)?;
        check_reason(&self.reason)?;
        Ok(())
    }
}

/// The `decisions.log` line of one marked capability message, built from the
/// message alone: `<stamp> capability <verb> <seat> <role> (revision N): <reason>`.
pub fn decision_line(
    verb: &str,
    seat: &Seat,
    role: Role,
    revision: u64,
    decision: &CapsDecision,
) -> String {
    format!(
        "{} capability {verb} {seat} {role} (revision {revision}): {}",
        decision.stamp, decision.reason
    )
}

/// The reason as an ASCII message header value: every byte outside letters,
/// digits and ` -_.` percent-encoded, so any reason [`check_reason`] accepts,
/// non-ASCII included, round-trips.
pub fn reason_encode(reason: &str) -> String {
    let mut out = String::with_capacity(reason.len());
    for b in reason.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b' ' | b'-' | b'_' | b'.') {
            out.push(char::from(b));
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// [`reason_encode`]'s inverse; only encoded bytes and ASCII pass through.
pub fn reason_decode(enc: &str) -> Result<String, ProtoError> {
    let mut out = Vec::with_capacity(enc.len());
    let bytes = enc.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = |b: u8| -> Option<u8> { (b as char).to_digit(16).map(|d| d as u8) };
            if i + 2 > bytes.len() {
                return Err(ProtoError::Note(format!(
                    "capability reason: a broken escape in {enc:?}"
                )));
            }
            let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) else {
                return Err(ProtoError::Note(format!(
                    "capability reason: a broken escape in {enc:?}"
                )));
            };
            out.push(hi * 16 + lo);
            i += 3;
        } else if bytes[i].is_ascii() {
            out.push(bytes[i]);
            i += 1;
        } else {
            return Err(ProtoError::Note(format!(
                "capability reason: {enc:?} is not an encoded header value"
            )));
        }
    }
    String::from_utf8(out)
        .map_err(|_| ProtoError::Note(format!("capability reason: {enc:?} is not UTF-8")))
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
    fn decisions_lines_and_reason_headers_round_trip() {
        let seat = Seat::new("w5").unwrap();
        let decision = CapsDecision {
            stamp: "20261206T041100Z".into(),
            reason: "pööl chànge 日本語 ✓".into(),
        };
        decision.check().unwrap();
        assert_eq!(
            decision_line("set", &seat, Role::Implementor, 7, &decision),
            "20261206T041100Z capability set w5 implementor (revision 7): pööl chànge 日本語 ✓"
        );
        assert_eq!(
            decision_line("unset", &seat, Role::Reviewer, 9, &decision),
            "20261206T041100Z capability unset w5 reviewer (revision 9): pööl chànge 日本語 ✓"
        );
        // The reason round-trips through the ASCII header encoding, whatever its
        // bytes; the encoded form is ASCII.
        let enc = reason_encode(&decision.reason);
        assert!(enc.is_ascii(), "{enc}");
        assert_eq!(reason_decode(&enc).unwrap(), decision.reason);
        assert_eq!(reason_decode("plain text").unwrap(), "plain text");
        assert_eq!(reason_decode("100%25").unwrap(), "100%");
        assert!(reason_decode("100%").is_err());
        assert!(reason_decode("100%zz").is_err());
        assert!(reason_decode("naïve").is_err());
        // The longest reason round-trips too.
        let long = "r".repeat(CAP_REASON_MAX);
        assert_eq!(reason_decode(&reason_encode(&long)).unwrap(), long);
        // A decision checks its stamp and its reason.
        let mut bad = decision.clone();
        bad.stamp = "not a stamp".into();
        assert!(bad.check().is_err());
        let mut bad = decision.clone();
        bad.reason = String::new();
        assert!(bad.check().is_err());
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
