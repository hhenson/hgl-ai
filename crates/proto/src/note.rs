use super::*;

/// UTC timestamp in the protocol's compact form, `YYYYMMDDTHHMMSSZ`.
pub fn utc_stamp(t: chrono::DateTime<chrono::Utc>) -> String {
    t.format("%Y%m%dT%H%M%SZ").to_string()
}

pub fn utc_now_stamp() -> String {
    utc_stamp(chrono::Utc::now())
}

/// A compact stamp read back: exactly `YYYYMMDDTHHMMSSZ`, ASCII digits, a real time.
pub fn parse_stamp(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let b = s.as_bytes();
    let shape = b.len() == 16
        && b[8] == b'T'
        && b[15] == b'Z'
        && b[..8].iter().chain(&b[9..15]).all(u8::is_ascii_digit);
    if !shape {
        return None;
    }
    chrono::NaiveDateTime::parse_from_str(s, "%Y%m%dT%H%M%SZ")
        .ok()
        .map(|n| n.and_utc())
}

/// Validate a compact stamp (`created_at`, an event's `at`).
pub fn check_stamp(s: &str) -> Result<(), ProtoError> {
    parse_stamp(s)
        .map(drop)
        .ok_or_else(|| ProtoError::Note(format!("time {s:?}: expected YYYYMMDDTHHMMSSZ")))
}

/// Resolved by the bridge for this member, never supplied in a receipt draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewCheckout {
    /// Exact-head owner approval the bridge observed when issuing the clean.
    /// Historical review scheduling only. Never supplies live sign-off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_approval: Option<u64>,
    /// Creation time of the Notes stream that delivered this member.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stream: Option<String>,
    pub request: u64,
    pub base: String,
    pub main: String,
}

/// The note envelope (§4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    pub v: u32,
    pub created_at: String,
    pub sender: Seat,
    pub recipient: Seat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// Issue or pull request number; 0 where there is none.
    #[serde(default)]
    pub issue: u64,
    #[serde(deserialize_with = "delivery_kind")]
    pub kind: Kind,
    /// Missing on older notes means normal priority.
    #[serde(default, skip_serializing_if = "NotePriority::is_normal")]
    pub priority: NotePriority,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// The PR's head branch on origin, for a verdict or landing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Pull request number for a landed note, when its task is an issue.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pr: Option<u64>,
    /// Base branch or commit for `assign`; merge commit for `landed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    /// For a note from `owner`: the handle of the signed-in owner who wrote it (OWN-10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// Receipt sender's role, family and model stamped by the bridge, outside the body.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_identity: Option<(Role, String, String)>,
    /// Resolved reviewer effort, stamped by the bridge and signed with the receipt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt_checkout: Option<Box<ReviewCheckout>>,
    /// An implementor Ready's `task.json` authorship at send time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ready_authors: Option<ReadyAuthors>,
    /// The task's class (docs/roles.md §3): set on `assign`, and on a `sendback` that moves
    /// the task up a class (ROLE-15).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<TaskClass>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sendback_class: Option<SendbackClass>,
    /// A `review` request's round, earlier head and findings to check, stamped by code at
    /// send (hgl-ai#1798): never the sender's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<ReviewStamp>,
    pub body: String,
}

// Keep newer wire kinds distinguishable from malformed envelopes. Only controller
// intake opts into delivery; publishers and other consumers keep strict validation.
fn delivery_kind<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Kind, D::Error> {
    let name = String::deserialize(d)?;
    Ok(name.parse().unwrap_or(Kind::Unknown))
}

/// An owner's handle (OWN-10): the name they choose to sign with, 1 to 31 characters of
/// letters, digits, spaces and `-_.'`, without leading or trailing space.
pub fn check_handle(h: &str) -> Result<(), ProtoError> {
    let n = h.chars().count();
    let ok = (1..=31).contains(&n)
        && h.trim() == h
        && h.chars()
            .all(|c| c.is_alphanumeric() || " -_.'".contains(c));
    if ok {
        Ok(())
    } else {
        Err(ProtoError::Note(format!(
            "handle {h:?}: 1 to 31 letters, digits, spaces or -_.' with no space at either end"
        )))
    }
}

/// Handles are the same when they match ignoring case and runs of spaces.
pub fn handle_key(h: &str) -> String {
    h.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// Cumulative review worktrees have no forge PR to end their lifetime.
pub const WIDE_REVIEW_BIT: u64 = 1 << 52;

impl Note {
    pub fn is_wide_review(&self) -> bool {
        self.kind == Kind::Review
            && self.issue & WIDE_REVIEW_BIT != 0
            && self.body.starts_with("[coord] Wide Astra review ")
    }

    pub fn new(sender: Seat, recipient: Seat, kind: Kind, body: impl Into<String>) -> Self {
        let mut body = body.into();
        if !body.ends_with('\n') {
            body.push('\n');
        }
        Note {
            v: NOTE_VERSION,
            created_at: utc_now_stamp(),
            sender,
            recipient,
            repo: None,
            issue: 0,
            kind,
            priority: NotePriority::Normal,
            head: None,
            branch: None,
            pr: None,
            base: None,
            by: None,
            ready_authors: None,
            receipt_identity: None,
            receipt_effort: None,
            receipt_checkout: None,
            class: None,
            sendback_class: None,
            review: None,
            body,
        }
    }

    /// Check the envelope against the protocol's rules before sending.
    pub fn validate(&self) -> Result<(), ProtoError> {
        self.validate_delivery(false)
    }

    pub fn validate_delivery(&self, allow_unknown: bool) -> Result<(), ProtoError> {
        if self.kind == Kind::Unknown && !allow_unknown {
            return Err(ProtoError::Note("unknown note kind".into()));
        }
        if self.v != NOTE_VERSION {
            return Err(ProtoError::Note(format!("unsupported version {}", self.v)));
        }
        if self.sender.is_broadcast() {
            return Err(ProtoError::Note("sender cannot be `all`".into()));
        }
        check_stamp(&self.created_at)?;
        if self.recipient.is_owner() || self.recipient.as_str() == CONSOLE {
            return Err(ProtoError::Note(format!(
                "`{}` has no inbox; ask the owner with `hgl-ai ask`",
                self.recipient
            )));
        }
        if self.sender.is_owner() && self.recipient.is_broadcast() {
            return Err(ProtoError::Note(
                "owner notes go to one seat, not `all`".into(),
            ));
        }
        if self.sender.is_screen()
            && (self.recipient.is_broadcast() || !matches!(self.kind, Kind::Answer | Kind::Note))
        {
            return Err(ProtoError::Note(
                "screen notes must be an answer or note to one seat".into(),
            ));
        }
        if let Some(h) = &self.head {
            check_head(h)?;
        } else if self.kind.needs_head() {
            return Err(ProtoError::Note(format!(
                "a `{}` note needs a full head",
                self.kind
            )));
        }
        if let Some(pr) = self.pr
            && (pr == 0 || self.kind != Kind::Landed || self.repo.is_none() || self.issue == 0)
        {
            return Err(ProtoError::Note("a PR number needs a landed task".into()));
        }
        if self.receipt_identity.is_some() && self.kind != Kind::Receipt {
            return Err(ProtoError::Note(
                "receipt identity requires a receipt".into(),
            ));
        }
        if self.receipt_effort.is_some() && self.receipt_identity.is_none() {
            return Err(ProtoError::Note(
                "receipt effort requires an identity".into(),
            ));
        }
        if let Some(c) = &self.receipt_checkout {
            if !matches!(self.receipt_identity, Some((Role::Reviewer, _, _)))
                || c.request == 0
                || c.owner_approval == Some(0)
                || c.base.is_empty()
            {
                return Err(ProtoError::Note("invalid review checkout".into()));
            }
            check_head(&c.main)?;
        }
        if let Some(authors) = &self.ready_authors
            && (self.kind != Kind::Ready
                || self.issue == 0
                || authors.task.issue == 0
                || self.repo.as_ref() != Some(&authors.task.repo))
        {
            return Err(ProtoError::Note(
                "Ready authorship needs a matching repository and task".into(),
            ));
        }
        if let Some(branch) = &self.branch {
            if !matches!(self.kind, Kind::Sendback | Kind::Approved | Kind::Landed)
                || self.repo.is_none()
                || self.issue == 0
            {
                return Err(ProtoError::Note(
                    "a PR branch needs a verdict or landing on a task".into(),
                ));
            }
            check_branch(branch)?;
        }
        if (self.kind.starts_task() || self.kind.ends_task())
            && (self.repo.is_none() || self.issue == 0)
        {
            return Err(ProtoError::Note(format!(
                "a `{}` note needs repo and issue",
                self.kind
            )));
        }
        if let Some(h) = &self.by {
            if !self.sender.is_owner() {
                return Err(ProtoError::Note(
                    "only an owner note names its writer (`by`)".into(),
                ));
            }
            check_handle(h)?;
        }
        if self.sendback_class.is_some() && (self.kind != Kind::Sendback || self.class.is_some()) {
            return Err(ProtoError::Note(
                "pre-check classification requires a sendback without reclassification".into(),
            ));
        }
        if self.class.is_some() && !matches!(self.kind, Kind::Assign | Kind::Sendback) {
            return Err(ProtoError::Note(format!(
                "a `{}` note carries no class; only `assign` and `sendback` do",
                self.kind
            )));
        }
        if let Some(stamp) = &self.review {
            if self.kind != Kind::Review {
                return Err(ProtoError::Note(
                    "only a `review` request carries a round".into(),
                ));
            }
            stamp.validate()?;
            if let Some(set) = &stamp.set
                && !self
                    .head
                    .as_deref()
                    .is_some_and(|head| set.has(self.issue, head))
            {
                return Err(ProtoError::Note(
                    "a review set lists its own request's pull request and head".into(),
                ));
            }
        }
        if self.body.trim().is_empty() {
            return Err(ProtoError::Note("empty body".into()));
        }
        Ok(())
    }

    /// The send-time refusals that protect the bus without breaking delivery of retained
    /// notes:
    ///
    /// - An invalid task repository name (hgl-ai#2225).
    /// - A prose review request (hgl-ai#1709): only a `review` note binds the reviewer's
    ///   task to its head, so a `note` opening with `Review request` is refused.
    /// - A `Land:` ask to `operator` whose first line disagrees with the stamped envelope
    ///   (hgl-ai#1944): `land pending` drops a mismatched ask silently, so refuse at send.
    ///
    /// Not part of [`Note::validate`]: retained notes are still delivered.
    pub fn check_send(&self) -> Result<(), ProtoError> {
        if let Some(repo) = &self.repo {
            check_task_repo(repo)?;
        }
        if self.kind == Kind::Note && is_review_request(&self.body) {
            return Err(ProtoError::Note(
                "a review request is a `review` note: send it with --kind review and the full \
                 head, so the reviewer's task is bound to that head and its receipt is accepted"
                    .into(),
            ));
        }
        if self.kind == Kind::Note && self.recipient.as_str() == "operator" {
            self.check_land_ask()?;
        }
        Ok(())
    }

    fn check_land_ask(&self) -> Result<(), ProtoError> {
        if !self.body.trim_start().starts_with("Land:") {
            return Ok(());
        }
        if !self.body.starts_with("Land:") {
            return Err(ProtoError::Note(
                "Land: must open on the first line without leading whitespace, matching \
                 `Land: REPO#PR head SHA` and the note target"
                    .into(),
            ));
        }
        let Some((repo, pr, head)) = parse_land_ask_line(&self.body) else {
            return Err(ProtoError::Note(
                "Land: expected `Land: REPO#PR head SHA` (full 40-hex commit) matching the note \
                 target, or `land pending` will ignore it"
                    .into(),
            ));
        };
        let stamped_repo = self.repo.as_deref().map(repo_key);
        if stamped_repo.as_deref() != Some(repo.as_str()) {
            return Err(ProtoError::Note(format!(
                "Land: names repository {repo:?}, which disagrees with the note's stamped \
                 repository {:?}",
                stamped_repo.as_deref().unwrap_or("<none>")
            )));
        }
        if self.issue != pr {
            return Err(ProtoError::Note(format!(
                "Land: names PR #{pr}, which disagrees with the note's stamped issue #{}",
                self.issue
            )));
        }
        if let Some(envelope) = self.head.as_deref()
            && !envelope.eq_ignore_ascii_case(&head)
        {
            return Err(ProtoError::Note(format!(
                "Land: names head {head}, which disagrees with the note's stamped head {envelope}"
            )));
        }
        Ok(())
    }

    /// High priority is reserved for the controller and triage assignments, never self-sent.
    pub fn may_prioritize(&self, controller: &Seat, is_triage: bool, seat: &Seat) -> bool {
        self.sender != *seat
            && (self.sender == *controller || (is_triage && self.kind == Kind::Assign))
    }

    /// The ordinary recipient subject or a dedicated owner or screen subject (PROTO-20).
    pub fn subject(&self) -> String {
        if self.sender.is_owner() {
            self.recipient.owner_subject()
        } else if self.sender.is_screen() {
            self.recipient.screen_subject()
        } else {
            self.recipient.subject()
        }
    }

    /// `Nats-Msg-Id` for deduplication (PROTO-9): `<sender>-<created_at>-<digest>`, the
    /// digest over the rest of the envelope, so a retry of this note gets the same id and
    /// a note to another recipient or task does not.
    pub fn msg_id(&self) -> String {
        let mut h = Sha256::new();
        let issue = self.issue.to_string();
        // `class=` cannot be a handle (no `=` in one), so it never reads as `by`.
        let class = self.class.map(|c| format!("class={c}"));
        let priority =
            (self.priority != NotePriority::Normal).then(|| format!("priority={}", self.priority));
        let branch = self.branch.as_ref().map(|b| format!("branch={b}"));
        let pr = self.pr.map(|n| format!("pr={n}"));
        let review = self
            .review
            .as_ref()
            .map(|r| format!("review={}", serde_json::to_string(r).unwrap_or_default()));
        let identity = self.receipt_identity.as_ref().map(|id| {
            format!(
                "receipt-identity={}",
                serde_json::to_string(id).expect("identity encodes")
            )
        });
        let effort = self
            .receipt_effort
            .as_ref()
            .map(|e| format!("receipt-effort={e}"));
        let checkout = self.receipt_checkout.as_ref().map(|c| {
            format!(
                "receipt-checkout={}",
                serde_json::to_string(c).expect("checkout encodes")
            )
        });
        let ready_authors = self.ready_authors.as_ref().map(|authors| {
            format!(
                "ready-authors={}:{}",
                authors.task,
                authors
                    .families
                    .iter()
                    .map(|family| family.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            )
        });
        for field in [
            Some(self.recipient.as_str()),
            Some(self.kind.as_str()),
            self.repo.as_deref(),
            Some(issue.as_str()),
            self.head.as_deref(),
            self.base.as_deref(),
            Some(self.body.as_str()),
        ]
        .into_iter()
        // `by` only when set, so notes without it keep the ids they always had.
        .chain(self.by.as_deref().map(Some))
        .chain(class.as_deref().map(Some))
        .chain(priority.as_deref().map(Some))
        .chain(branch.as_deref().map(Some))
        .chain(pr.as_deref().map(Some))
        .chain(self.sendback_class.map(|c| Some(c.as_str())))
        .chain(identity.as_deref().map(Some))
        .chain(effort.as_deref().map(Some))
        .chain(checkout.as_deref().map(Some))
        .chain(ready_authors.as_deref().map(Some))
        .chain(review.as_deref().map(Some))
        {
            // Tagged and length-prefixed: no two envelopes encode alike.
            match field {
                None => h.update([0u8]),
                Some(s) => {
                    h.update([1u8]);
                    h.update((s.len() as u64).to_be_bytes());
                    h.update(s.as_bytes());
                }
            }
        }
        format!(
            "{}-{}-{}",
            self.sender,
            self.created_at,
            &hex::encode(h.finalize())[..12]
        )
    }

    /// The task this note belongs to, if it names one.
    pub fn task(&self) -> Option<TaskKey> {
        match (&self.repo, self.issue) {
            (Some(r), n) if n > 0 => Some(TaskKey {
                repo: r.clone(),
                issue: n,
            }),
            _ => None,
        }
    }
}

/// Whether a body's first non-blank line asks for a review: the words `Review request` or
/// `Re-review request`, in any case, after Markdown emphasis or heading marks and an
/// optional `[runtime]` tag (`[codex] Review request: ...`).
fn is_review_request(body: &str) -> bool {
    let Some(line) = body.lines().find(|line| !line.trim().is_empty()) else {
        return false;
    };
    let marks = |s: &str| {
        s.trim_start_matches(|c: char| c.is_whitespace() || "#*_>`".contains(c))
            .to_string()
    };
    let mut line = marks(line);
    if let Some(rest) = line.strip_prefix('[')
        && let Some(end) = rest.find(']')
    {
        line = marks(&rest[end + 1..]);
    }
    let line = line.to_lowercase();
    // The phrase ends at a word boundary: `Review requested by ...` and `Review requests
    // are queued` are status, not a request (hgl-ai#1713 r24).
    ["review request", "re-review request"].iter().any(|ask| {
        line.strip_prefix(ask)
            .is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
    })
}

/// Parse the opening `Land: REPO#PR head SHA` line of a Land ask (hgl-ai#1944).
/// Shared between send-time validation and `land pending` so a Land ask that passes send
/// is never dropped silently for a header mismatch.
pub fn parse_land_ask_line(body: &str) -> Option<(String, u64, String)> {
    let rest = body
        .lines()
        .next()?
        .trim_end()
        .strip_prefix("Land:")?
        .trim_start();
    let (reference, rest) = rest.split_once(char::is_whitespace)?;
    let (repo, pr) = reference.rsplit_once('#')?;
    let pr = pr
        .trim_end_matches([',', ';', '.'])
        .parse()
        .ok()
        .filter(|pr| *pr > 0)?;
    let repo = repo_key(repo);
    build::check_repo(&repo).ok()?;
    let head = rest
        .strip_prefix("head ")?
        .split_whitespace()
        .next()?
        .trim_matches([',', ';', '.', '(', ')', '[', ']']);
    check_head(head).ok()?;
    Some((repo, pr, head.to_ascii_lowercase()))
}

/// A bounded, unambiguous Git branch name. Never echo the input on failure.
pub fn check_branch(branch: &str) -> Result<(), ProtoError> {
    if branch.is_empty()
        || branch.len() > 255
        || branch.starts_with('-')
        || branch == "HEAD"
        || branch == "@"
        || branch.ends_with('.')
        || branch.contains("..")
        || branch.contains("@{")
        || branch
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c))
        || branch
            .split('/')
            .any(|part| part.is_empty() || part.starts_with('.') || part.ends_with(".lock"))
    {
        return Err(ProtoError::Note("invalid PR head branch".into()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reviewer_effort_is_optional_and_part_of_receipt_identity() {
        let mut note = Note::new(
            Seat::new("r1").unwrap(),
            Seat::new("controller").unwrap(),
            Kind::Receipt,
            "review",
        );
        note.head = Some("a".repeat(40));
        note.receipt_identity = Some((Role::Reviewer, "gpt".into(), "model".into()));
        let legacy = serde_json::to_value(&note).unwrap();
        assert!(legacy.get("receipt_effort").is_none());
        assert!(legacy.get("receipt_checkout").is_none());
        assert_eq!(serde_json::from_value::<Note>(legacy).unwrap(), note);
        let original = note.msg_id();
        note.receipt_effort = Some("low".into());
        let low = note.msg_id();
        assert_ne!(low, original);
        note.receipt_effort = Some("high".into());
        assert_ne!(low, note.msg_id());
        let before = note.msg_id();
        note.receipt_checkout = Some(Box::new(ReviewCheckout {
            owner_approval: None,
            stream: None,
            request: 1,
            base: "origin/main".into(),
            main: "c".repeat(40),
        }));
        assert_ne!(before, note.msg_id());
        let stamped = note.msg_id();
        note.receipt_checkout.as_mut().unwrap().owner_approval = Some(8);
        assert_ne!(stamped, note.msg_id());
        note.receipt_checkout.as_mut().unwrap().owner_approval = None;
        assert_eq!(stamped, note.msg_id());
        note.receipt_checkout.as_mut().unwrap().request = 2;
        assert_ne!(stamped, note.msg_id());
        note.validate().unwrap();
        note.receipt_identity = None;
        assert!(note.validate().is_err());
    }

    #[test]
    fn pr_branch_is_optional_bounded_and_in_verdict_identity() {
        let mut note = Note::new(
            Seat::new("controller").unwrap(),
            Seat::new("w1").unwrap(),
            Kind::Sendback,
            "findings",
        );
        note.repo = Some("alpha".into());
        note.issue = 254;
        note.head = Some("a".repeat(40));
        note.validate().unwrap();
        let original = note.msg_id();
        assert!(
            !serde_json::to_value(&note)
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("branch")
        );
        note.branch = Some("codex/q241b-landing-fence".into());
        note.validate().unwrap();
        assert_ne!(note.msg_id(), original);
        for bad in [
            "--flag",
            "topic\nsecret",
            "refs/*",
            "topic..escape",
            &"x".repeat(256),
        ] {
            note.branch = Some(bad.into());
            assert_eq!(
                note.validate().unwrap_err().to_string(),
                check_branch("").unwrap_err().to_string()
            );
        }
        note.branch = Some("codex/q241b-landing-fence".into());
        note.kind = Kind::Review;
        assert!(note.validate().is_err());
    }

    #[test]
    fn sends_require_bare_repositories_but_retained_notes_still_decode() {
        let mut note = Note::new(
            Seat::new("controller").unwrap(),
            Seat::new("worker").unwrap(),
            Kind::Closed,
            "closed",
        );
        note.issue = 1;
        for repo in ["owner/demo", ".demo", "demo.", "demo..test"] {
            note.repo = Some(repo.into());
            note.validate().unwrap();
            assert!(
                note.check_send()
                    .unwrap_err()
                    .to_string()
                    .contains("bare repository")
            );
        }
        note.repo = Some("demo.test".into());
        note.check_send().unwrap();
    }

    /// hgl-ai#1709: a review request sent as a prose note leaves the reviewer's task at its
    /// old head, and the typed receipt at the requested head is refused. The send names
    /// `--kind review`; other notes and the `review` note itself go out.
    #[test]
    fn a_prose_review_request_is_refused_at_send_and_names_kind_review() {
        let head = "8b11bd1d".repeat(5);
        let note = |kind: Kind, body: &str| {
            let mut n = Note::new(
                Seat::new("controller").unwrap(),
                Seat::new("r22").unwrap(),
                kind,
                body,
            );
            n.repo = Some("hgl-ai".into());
            n.issue = 1696;
            n.head = Some(head.clone());
            n
        };
        for body in [
            format!("Review request: hgl-ai#1696 at {head}"),
            format!("[claude] Review request: hgl-ai#1696 head {head}"),
            "\n  **Re-review request** for the new head".to_string(),
            "## review REQUEST\nplease look again".to_string(),
            "Review request".to_string(),
            "Re-review request - hgl-ai#1696".to_string(),
        ] {
            let n = note(Kind::Note, &body);
            n.validate().unwrap();
            let err = n.check_send().unwrap_err().to_string();
            assert!(err.contains("--kind review"), "{body:?}: {err}");
        }
        for body in [
            "Shadow review of hgl-ai#1696; no receipt",
            "Receipt: hgl-ai#1696 clean",
            "FYI\nReview request: on a later line",
            "[codex] Ready: hgl-ai#1696",
            "[codex] Review requested by the controller; awaiting a reviewer",
            "Review requests are queued",
            "Re-review requested at the new head",
            "Review requester: r5",
        ] {
            note(Kind::Note, body).check_send().unwrap();
        }
        note(
            Kind::Review,
            &format!("Review request: hgl-ai#1696 at {head}"),
        )
        .check_send()
        .unwrap();
    }

    /// hgl-ai#1944: a `Land:` ask to `operator` whose first line disagrees with its stamped
    /// repository, issue or head would be dropped silently by `land pending`; refuse it at send.
    #[test]
    fn a_land_ask_disagreeing_with_its_stamp_is_refused_at_send() {
        let stale = "6d027623".repeat(5);
        let fresh = "4e888802".repeat(5);
        let make = |repo: Option<&str>, issue: u64, head: Option<&str>, body: String| {
            let mut n = Note::new(
                Seat::new("controller").unwrap(),
                Seat::new("operator").unwrap(),
                Kind::Note,
                body,
            );
            n.repo = repo.map(String::from);
            n.issue = issue;
            n.head = head.map(String::from);
            n
        };
        let body = format!("Land: hgl-ai#1872 head {fresh}, clean receipt\n");
        // Matching target and head (or no envelope head) passes.
        make(Some("hgl-ai"), 1872, Some(&fresh), body.clone())
            .check_send()
            .unwrap();
        make(Some("hgl-ai"), 1872, None, body.clone())
            .check_send()
            .unwrap();
        // Stale head on the envelope is refused and names both heads.
        let err = make(Some("hgl-ai"), 1872, Some(&stale), body.clone())
            .check_send()
            .unwrap_err()
            .to_string();
        assert!(
            err.contains(&fresh) && err.contains(&stale),
            "should name both heads: {err}"
        );
        // Mismatched repository or PR number is refused.
        let err = make(Some("other"), 1872, Some(&fresh), body.clone())
            .check_send()
            .unwrap_err()
            .to_string();
        assert!(err.contains("repository"), "{err}");
        let err = make(Some("hgl-ai"), 9999, Some(&fresh), body)
            .check_send()
            .unwrap_err()
            .to_string();
        assert!(err.contains("PR #1872") && err.contains("#9999"), "{err}");
        // Malformed or indented Land: line is refused.
        for bad in [
            format!(" Land: hgl-ai#1872 head {fresh}"),
            "Land: hgl-ai#1872 head 4e888802".into(),
            format!("Land: hgl-ai#1872 at {fresh}"),
        ] {
            let err = make(Some("hgl-ai"), 1872, Some(&fresh), bad.clone())
                .check_send()
                .unwrap_err()
                .to_string();
            assert!(err.contains("Land:"), "{bad:?}: {err}");
        }
        // A note to another seat (not operator) is untouched.
        let mut other = Note::new(
            Seat::new("controller").unwrap(),
            Seat::new("w1").unwrap(),
            Kind::Note,
            format!("Land: hgl-ai#1872 head {fresh}"),
        );
        other.repo = Some("hgl-ai".into());
        other.issue = 1872;
        other.head = Some(stale);
        other.check_send().unwrap();
    }
}
