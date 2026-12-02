use super::*;

string_enum!(
    /// Priority when choosing a seat’s next pending turn.
    #[derive(Default)]
    NotePriority, "note priority", { #[default] Normal => "normal", High => "high" });

string_enum!(
    /// Note kinds (§4).
    Kind, "note kind", {
    Assign => "assign", Ready => "ready", Blocked => "blocked", Question => "question",
    Answer => "answer", Review => "review", Receipt => "receipt", Sendback => "sendback",
    Approved => "approved", Landed => "landed", Closed => "closed", Done => "done", Note => "note",
    Build => "build",
    Tick => "tick",
    Unknown => "unknown",
});

impl Kind {
    /// Kinds that also get one GitHub comment from their sender (PROTO-1).
    pub fn mirrored_on_github(self) -> bool {
        matches!(
            self,
            Kind::Ready | Kind::Blocked | Kind::Sendback | Kind::Approved | Kind::Landed
        )
    }
    /// Kinds that must carry `head` (PROTO-10).
    pub fn needs_head(self) -> bool {
        matches!(
            self,
            Kind::Ready
                | Kind::Review
                | Kind::Receipt
                | Kind::Sendback
                | Kind::Approved
                | Kind::Build
        )
    }
    /// Kinds after which the bridge removes the issue's worktrees (PROTO-14).
    pub fn ends_task(self) -> bool {
        matches!(self, Kind::Landed | Kind::Closed)
    }
    /// Kinds for which the bridge creates a worktree before the turn (PROTO-12).
    pub fn starts_task(self) -> bool {
        matches!(self, Kind::Assign | Kind::Review)
    }
}

string_enum!(
    /// Team roles (docs/roles.md §1).
    Role, "role", {
    Controller => "controller", Architect => "architect", Triage => "triage", Implementor => "implementor", Reviewer => "reviewer",
});

string_enum!(
    /// Agent command-line runtimes.
    Runtime, "runtime", { Claude => "claude", Codex => "codex", Agy => "agy", Kimi => "kimi" });

/// Model vendor family (ROLE-11), held inline to bound untrusted names.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct Family {
    len: u8,
    bytes: [u8; 23],
}

#[allow(non_upper_case_globals)]
impl Family {
    const fn builtin(s: &str) -> Self {
        let input = s.as_bytes();
        let mut bytes = [0; 23];
        let mut i = 0;
        while i < input.len() {
            bytes[i] = input[i];
            i += 1;
        }
        Self {
            len: input.len() as u8,
            bytes,
        }
    }
    pub const Claude: Self = Self::builtin("claude");
    pub const Gpt: Self = Self::builtin("gpt");
    pub const Gemini: Self = Self::builtin("gemini");
    pub const Kimi: Self = Self::builtin("kimi");
    pub const BUILTIN: &'static [Self] = &[Self::Claude, Self::Gpt, Self::Gemini, Self::Kimi];
    pub fn as_str(&self) -> &str {
        std::str::from_utf8(&self.bytes[..self.len as usize]).expect("family is ASCII")
    }
}
impl FromStr for Family {
    type Err = ProtoError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let b = s.as_bytes();
        if b.is_empty()
            || b.len() > 23
            || !b[0].is_ascii_lowercase()
            || !b
                .iter()
                .skip(1)
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'-')
        {
            return Err(ProtoError::Unknown {
                what: "family",
                value: s.to_owned(),
            });
        }
        Ok(Self::builtin(s))
    }
}
impl fmt::Display for Family {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}
impl fmt::Debug for Family {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Family").field(&self.as_str()).finish()
    }
}
impl Ord for Family {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}
impl PartialOrd for Family {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Serialize for Family {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}
impl<'de> Deserialize<'de> for Family {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

string_enum!(
    /// Capability tiers (docs/roles.md §3).
    Tier, "tier", { Frontier => "frontier", Balanced => "balanced", Fast => "fast" });

string_enum!(
    /// Task classes (docs/roles.md §3), in order: ROLE-15 moves a task up one.
    TaskClass, "task class", { Simple => "simple", Standard => "standard", Complex => "complex" });

string_enum!(
    /// A sendback classification independent of the task difficulty.
    SendbackClass, "sendback class", { Precheck => "precheck" });

impl TaskClass {
    /// The next class up (ROLE-15); `complex` stays.
    pub fn up(self) -> Self {
        match self {
            TaskClass::Simple => TaskClass::Standard,
            TaskClass::Standard | TaskClass::Complex => TaskClass::Complex,
        }
    }
}

string_enum!(
    /// Review receipt verdicts (PROTO-19).
    Verdict, "verdict", { Clean => "clean", Findings => "findings" });

string_enum!(
    /// Fleet mode (`HGL_STATE/mode`).
    Mode, "mode", { Normal => "normal", Drain => "drain" });
