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

string_enum!(
    /// Model vendor families (ROLE-11).
    Family, "family", { Claude => "claude", Gpt => "gpt", Gemini => "gemini", Kimi => "kimi" });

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
