use super::*;

static SEAT_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,31}$").unwrap());

static KEY_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[a-zA-Z0-9_./=-]{1,64}$").unwrap());

static HEAD_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[0-9a-f]{40}$").unwrap());

/// A logical address on the bus (PROTO-7).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Seat(String);

impl Seat {
    pub fn new(s: impl Into<String>) -> Result<Self, ProtoError> {
        let s = s.into();
        if SEAT_RE.is_match(&s) {
            Ok(Seat(s))
        } else {
            Err(ProtoError::Seat(s))
        }
    }
    pub fn broadcast() -> Self {
        Seat(BROADCAST.to_string())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
    pub fn is_broadcast(&self) -> bool {
        self.0 == BROADCAST
    }
    /// The owner's sender name (OWN-5).
    pub fn owner() -> Self {
        Seat(OWNER.to_string())
    }
    /// The console's sender name.
    pub fn console() -> Self {
        Seat(CONSOLE.to_string())
    }
    pub fn is_owner(&self) -> bool {
        self.0 == OWNER
    }
    pub fn screen() -> Self {
        Seat(SCREEN.to_string())
    }
    pub fn is_screen(&self) -> bool {
        self.0 == SCREEN
    }
    pub fn precheck() -> Self {
        Seat(PRECHECK.to_string())
    }
    pub fn is_precheck(&self) -> bool {
        self.0 == PRECHECK
    }
    /// An address or sender reserved by the protocol.
    pub fn is_reserved(&self) -> bool {
        RESERVED_SEATS.contains(&self.0.as_str())
    }
    /// `hgl.notes.<seat>`
    pub fn subject(&self) -> String {
        format!("{SUBJECT_PREFIX}.{}", self.0)
    }
    /// `hgl.notes.owner.<seat>`: the owner's notes to this seat (OWN-5).
    pub fn owner_subject(&self) -> String {
        format!("{OWNER_NOTES_PREFIX}.{}", self.0)
    }
    /// `hgl.notes.screen.<seat>`: the screen's replies and digests (PROTO-20).
    pub fn screen_subject(&self) -> String {
        format!("{SCREEN_NOTES_PREFIX}.{}", self.0)
    }
    /// `hgl.notes.builder.<seat>`: builder execution receipts and refusal alerts (hgl-ai#1362).
    pub fn builder_subject(&self) -> String {
        format!("{BUILDER_NOTES_PREFIX}.{}", self.0)
    }
    /// `hgl.notes.build-recovery.<seat>`: coordinator build-recovery notices (hgl-ai#1362).
    pub fn build_recovery_subject(&self) -> String {
        format!("{BUILD_RECOVERY_NOTES_PREFIX}.{}", self.0)
    }
    /// Deployment failure alerts addressed to this controller.
    pub fn deploy_subject(&self) -> String {
        format!("{SUBJECT_PREFIX}.deploy.{}", self.0)
    }
    /// Durable consumer name `inbox-<seat>`.
    pub fn consumer(&self) -> String {
        format!("inbox-{}", self.0)
    }
}

impl TryFrom<String> for Seat {
    type Error = ProtoError;
    fn try_from(s: String) -> Result<Self, ProtoError> {
        Seat::new(s)
    }
}

impl From<Seat> for String {
    fn from(s: Seat) -> String {
        s.0
    }
}

impl FromStr for Seat {
    type Err = ProtoError;
    fn from_str(s: &str) -> Result<Self, ProtoError> {
        Seat::new(s)
    }
}

impl fmt::Display for Seat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validate an `HGL_STATE` key (§8).
pub fn check_state_key(k: &str) -> Result<(), ProtoError> {
    if KEY_RE.is_match(k) {
        Ok(())
    } else {
        Err(ProtoError::StateKey(k.to_string()))
    }
}

/// Validate a full commit id (PROTO-10).
pub fn check_head(h: &str) -> Result<(), ProtoError> {
    if HEAD_RE.is_match(h) {
        Ok(())
    } else {
        Err(ProtoError::Head(h.to_string()))
    }
}
