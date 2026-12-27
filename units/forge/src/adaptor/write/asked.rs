//! What a `req.forge.write` asks, and who may ask it.
use crate::fact::digest;
use hgl_ai_kit::{Message, Time, hub::is_host, redact::redact};
use serde_json::{Value, json};

pub(super) enum Op {
    /// The labels as asked, and the texts masked.
    Issue {
        title: String,
        body: String,
        labels: Vec<String>,
        first_attempt: Time,
    },
    Comment {
        number: u64,
        body: String,
    },
    Label {
        number: u64,
        label: String,
        add: bool,
    },
    Rename {
        from: String,
        to: String,
    },
    /// Whether `number` waits on the other issue.
    Wait {
        number: u64,
        on: (String, u64),
        set: bool,
    },
    /// The reason goes on the issue as a comment, and then it is closed.
    Close {
        number: u64,
        comment: String,
    },
}

pub(super) struct Asked {
    /// The request's id.
    pub request: String,
    /// As the hub proved it.
    pub sender: String,
    /// As the bridge stamped it.
    role: Option<String>,
    pub op: Op,
    pub key: String,
    /// Where it is written.
    pub repo: String,
    /// The owner's thread is named, and not by blanks alone, which the schema takes.
    thread: bool,
    /// The sender, the op and the whole body.
    pub bound: String,
    body: Value,
}

/// Added, or given to what is renamed, it lowers the risk.
fn lowers_there(label: &str) -> bool {
    label.eq_ignore_ascii_case("risk:low")
}

/// Taken off, it lowers the risk: the floors of the coordinator and the lander.
fn lowers_gone(label: &str) -> bool {
    const FLOORS: [&str; 5] = ["risk-high", "risk:sensitive", "tier-1", "tier-2", "tier-3"];
    FLOORS.iter().any(|floor| label.eq_ignore_ascii_case(floor))
}

/// v2's `label_name`: one safe path segment.
fn label_name(label: &str) -> Result<String, String> {
    let bad = |c: char| c.is_control() || "/?#%\\".contains(c);
    if label.is_empty()
        || label.len() > 255
        || label.chars().any(bad)
        || [".", ".."].contains(&label)
    {
        return Err("the label is no valid label name".into());
    }
    Ok(label.to_owned())
}

impl Asked {
    pub fn read(msg: &Message) -> Result<Self, String> {
        let (env, body) = (&msg.env, &msg.body);
        if !matches!(env.v, 1..=3) {
            return Err(format!("{} is read here in version 1 to 3 only", env.kind));
        }
        if !crate::schema::accepts(&format!("{}.v{}", super::KIND, env.v), body) {
            return Err(format!("not a valid {} of version {}", env.kind, env.v));
        }
        // The schema holds each field that is read here.
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let number = |value: &Value| value.as_u64().unwrap_or_default();
        let name = |field: &str| label_name(&text(&body[field]));
        let mut repo = text(&body["repo"]);
        let op = match body["op"].as_str().unwrap_or_default() {
            "create_issue" => Op::Issue {
                title: redact(&text(&body["title"])),
                body: redact(&text(&body["body"])),
                labels: body["labels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(text)
                    .collect(),
                first_attempt: text(&body["first_attempt"])
                    .parse()
                    .map_err(|_| "first_attempt is no time")?,
            },
            "post_comment" => Op::Comment {
                number: number(&body["number"]),
                body: redact(&text(&body["body"])),
            },
            op @ ("add_label" | "remove_label") => Op::Label {
                number: number(&body["number"]),
                label: name("label")?,
                add: op == "add_label",
            },
            "rename_label" => Op::Rename {
                from: name("from")?,
                to: name("to")?,
            },
            "close_issue" => Op::Close {
                number: number(&body["number"]),
                comment: redact(&text(&body["comment"])),
            },
            op => {
                let (issue, on) = (&body["issue"], &body["waits_on"]);
                repo = text(&issue["repo"]);
                let (number, on) = (
                    number(&issue["number"]),
                    (text(&on["repo"]), number(&on["number"])),
                );
                if number == on.1 && repo.eq_ignore_ascii_case(&on.0) {
                    return Err("an issue does not wait on itself".into());
                }
                let set = op == "set_dependency";
                Op::Wait { number, on, set }
            }
        };
        if let Op::Rename { to, .. } = &op
            && redact(to) != *to
        {
            return Err("the new name of the label looks like a secret".into());
        }
        Ok(Self {
            request: env.id.clone(),
            sender: env.sender.clone(),
            role: env.role.clone(),
            op,
            key: text(&body["key"]),
            repo,
            thread: !text(&body["thread"]).trim().is_empty(),
            bound: digest(&(&env.sender, &body["op"], body)),
            body: body.clone(),
        })
    }

    /// What the sender may ask. The hub's grant is of the subject alone.
    pub fn allowed(&self) -> Result<(), String> {
        let sender = self.sender.as_str();
        let bridge = sender.strip_prefix("bridge.").is_some_and(is_host);
        if !bridge && !matches!(sender, "release" | "owner" | "integration" | "operator") {
            return Err(format!("{sender} may write nothing on the forge"));
        }
        if matches!(self.op, Op::Wait { .. }) && sender != "operator" {
            return Err(format!(
                "only the operator sets or removes a dependency, and not {sender}"
            ));
        }
        if matches!(self.op, Op::Close { .. })
            && sender != "operator"
            && !(bridge && self.role.as_deref() == Some("triage"))
        {
            return Err(format!(
                "only the operator, and a bridge for its role triage, closes an issue, and not {sender} for {}",
                self.role.as_deref().unwrap_or("no role")
            ));
        }
        if sender == "owner" {
            self.allowed_to_owner()?;
        }
        if sender == "integration" {
            self.allowed_to_integration()?;
        }
        match &self.op {
            Op::Issue { labels, .. } => match labels.iter().find(|label| lowers_there(label)) {
                Some(label) => Err(format!(
                    "{label} lowers the risk, and a new issue names no thread of the owner: add it with add_label and that thread"
                )),
                None => Ok(()),
            },
            Op::Label { label, add, .. } => {
                let lowers = if *add { lowers_there } else { lowers_gone };
                if lowers(label) && !self.thread {
                    return Err(format!(
                        "this change of {label} lowers the risk: name the thread of the owner's direction"
                    ));
                }
                Ok(())
            }
            Op::Rename { from, to } => {
                let same = from.eq_ignore_ascii_case(to);
                if !same && (lowers_gone(from) || lowers_there(to)) {
                    return Err(format!(
                        "to rename {from} to {to} lowers the risk of what carries it"
                    ));
                }
                Ok(())
            }
            Op::Comment { .. } | Op::Wait { .. } | Op::Close { .. } => Ok(()),
        }
    }

    // Page 3, "With the chat": three writes, and no other.
    fn allowed_to_owner(&self) -> Result<(), String> {
        let is = |label: &str, name: &str| label.eq_ignore_ascii_case(name);
        match &self.op {
            Op::Comment { .. } => Ok(()),
            Op::Issue { labels, .. } => {
                match labels.iter().find(|l| is(l, "ready") || is(l, "priority")) {
                    Some(label) => Err(format!("owner may not give a new issue the label {label}")),
                    None => Ok(()),
                }
            }
            Op::Label { label, .. } if is(label, "priority") => Ok(()),
            _ => Err(
                "owner may ask for a new issue, a comment, and priority set or taken off".into(),
            ),
        }
    }

    // #5153: only a new issue without labels.
    fn allowed_to_integration(&self) -> Result<(), String> {
        match &self.op {
            Op::Issue { labels, .. } if labels.is_empty() => Ok(()),
            Op::Issue { .. } => Err("integration may not give a new issue a label".into()),
            _ => Err("integration may ask for a new issue only".into()),
        }
    }

    /// The writes that wait for one another: those on one issue, or on the labels of one
    /// repository. A new issue waits for none but its own key's.
    pub fn lane(&self) -> String {
        match (self.number(), &self.op) {
            (Some(number), _) => format!("{}#{number}", self.repo),
            (None, Op::Rename { .. }) => format!("{} labels", self.repo),
            (None, _) => format!("{} {}", self.repo, self.document()),
        }
    }

    /// The issue that it is on. None: a new one, or the labels of the repository.
    pub fn number(&self) -> Option<u64> {
        match &self.op {
            Op::Issue { .. } | Op::Rename { .. } => None,
            Op::Comment { number, .. }
            | Op::Label { number, .. }
            | Op::Wait { number, .. }
            | Op::Close { number, .. } => Some(*number),
        }
    }

    /// For the log and the health check.
    pub fn name(&self) -> String {
        let place = match &self.op {
            Op::Issue { .. } => self.repo.clone(),
            _ => self.lane(),
        };
        format!("{} on {place}", self.op_name())
    }

    pub fn op_name(&self) -> &str {
        self.body["op"].as_str().unwrap_or_default()
    }

    pub fn document(&self) -> String {
        format!("{}{}", super::PREFIX, digest(&self.key))
    }

    /// v2's marker line, by which a repeat finds the write. The key stands in public
    /// text, so one that looks like a secret is named by its digest, in a form that no key
    /// as it stands can have. So is one that reads as such a name in [`Self::old_marker`].
    pub fn marker(&self) -> String {
        let key = &self.key;
        if redact(key) == *key && !key.starts_with("sha256:") {
            format!("<!-- hgl-ai-key:{key} -->")
        } else {
            format!("<!-- hgl-ai-key-sha256:{} -->", digest(key))
        }
    }

    /// The line until #4633. One key's could be another's: see [`Self::clash`].
    pub fn old_marker(&self) -> String {
        let key = &self.key;
        if redact(key) == *key {
            format!("<!-- hgl-ai-key:{key} -->")
        } else {
            format!("<!-- hgl-ai-key:sha256:{} -->", digest(key))
        }
    }

    /// The document of the one other key that can have had the same old marker: of a masked
    /// key the literal one that reads as its digest, and the other way round.
    pub fn clash(&self) -> Option<String> {
        let key = &self.key;
        if redact(key) != *key {
            let literal = format!("sha256:{}", digest(key));
            return Some(format!("{}{}", super::PREFIX, digest(&literal)));
        }
        let named = key.strip_prefix("sha256:")?;
        let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
        let digest = named.len() == 64 && named.bytes().all(hex);
        digest.then(|| format!("{}{named}", super::PREFIX))
    }

    /// `forge-write-result.v1`, or v2, which differs only in the close, with what is of this op.
    pub fn value(&self, own: &Value) -> Value {
        let mut value = json!({"op":self.op_name(),"key":self.key});
        for (field, own) in own.as_object().into_iter().flatten() {
            value[field] = own.clone();
        }
        if matches!(self.op, Op::Wait { .. }) {
            value["issue"] = self.body["issue"].clone();
            value["waits_on"] = self.body["waits_on"].clone();
        }
        value
    }
}
