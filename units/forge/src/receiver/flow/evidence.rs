use super::*;
use crate::receiver::{Config, hub::Reader, train::scope::Gate, unique};
use hgl_ai_kit::{
    Message, Place,
    hub::{EVENTS, key_token},
    testing::player::Contracts,
};
use std::{collections::BTreeMap, path::Path};

const THREADS: &str = "$KV.doc_owner.thread.>";
const PR: &str = "evt.forge.pr";
const REVIEW: &str = "evt.forge.review";
const ISSUE: &str = "evt.forge.issue";
const TURN: &str = "evt.bridge.turn";
const RECEIPT: &str = "evt.roles.receipt";
const READY: &str = "evt.roles.ready";
const SIGN: &str = "evt.roles.signoff";
const COMMENT: &str = "evt.forge.comment";

fn numbers(v: &Value) -> Result<Vec<u64>> {
    let ns = v
        .as_array()
        .context("missing proof list")?
        .iter()
        .map(|n| n.as_u64().context("invalid proof index"))
        .collect::<Result<Vec<_>>>()?;
    ensure!(
        ns.windows(2).all(|w| w[0] < w[1]),
        "expected increasing proof list"
    );
    Ok(ns)
}

fn cited<'a>(proof: &Value, bounds: &'a [Bound]) -> Result<Vec<&'a Bound>> {
    numbers(&proof["bounds"])?
        .into_iter()
        .map(|n| {
            bounds
                .get(usize::try_from(n)?)
                .context("unknown bound index")
        })
        .collect()
}

pub(super) fn claims(land: &Value, bounds: &[Bound]) -> Result<()> {
    let token =
        key_token(land["repo"].as_str().context("missing repo")?).map_err(anyhow::Error::msg)?;
    for m in list(&land["members"]) {
        let pr = &m["pr"];
        let risk = format!("$KV.doc_forge.risk.{token}.{pr}");
        ensure!(
            bounds.iter().any(|b| b.subject == risk && b.after > 0),
            "PR {pr} missing risk bound"
        );
        for n in list(&m["judged"]["needs"]) {
            let Some(p) = n.get("proof") else { continue };
            let name = n["name"].as_str().context("missing proof name")?;
            let used = cited(p, bounds).with_context(|| format!("PR {pr} {name}"))?;
            let places = numbers(&p["places"])?;
            let required: &[&str] = match name {
                "merges" => &[],
                "pull-request" => &[PR],
                "reviewed" => &[
                    READY, RECEIPT, TURN, COMMENT, ISSUE, PR, REVIEW, RULES, &risk,
                ],
                "signed" => &[READY, SIGN, TURN, PR, RULES, &risk],
                "no-finding" => &[RECEIPT, TURN, COMMENT, ISSUE, PR, REVIEW],
                "no-hold" => &[ISSUE, PR, RULES, &risk, THREADS],
                "tested" => &[
                    "evt.builder.built",
                    "evt.builder.not_run",
                    "evt.tester.verdict",
                    "evt.tester.not_run",
                ],
                _ => bail!("PR {pr} unknown need {name}"),
            };
            for s in required {
                ensure!(
                    used.iter().any(|b| b.subject == *s),
                    "PR {pr} {name} missing {s}"
                )
            }
            match name {
                "tested" => {
                    for b in bounds
                        .iter()
                        .filter(|b| matches!(b.stream.as_str(), "KV_doc_builder" | "KV_doc_tester"))
                    {
                        ensure!(used.contains(&b), "PR {pr} tested missing {}", b.subject);
                    }
                    ensure!(!places.is_empty(), "PR {pr} missing tested places");
                    if let Some(gate) = land.get("gate") {
                        let mut pairs = Vec::new();
                        for pass in list(gate) {
                            for (key, subject) in [
                                ("build", "evt.builder.built"),
                                ("verdict", "evt.tester.verdict"),
                            ] {
                                let seq = pass[key].as_u64().context("invalid gate place")?;
                                ensure!(
                                    used.iter().any(|b| b.subject == subject && b.after >= seq),
                                    "PR {pr} tested unbound {key} {seq}"
                                );
                                pairs.push(seq);
                            }
                        }
                        pairs.sort_unstable();
                        ensure!(
                            pairs == places,
                            "PR {pr} tested places expected {pairs:?}, received {places:?}"
                        );
                    }
                }
                "no-hold" => {
                    ensure!(places.is_empty(), "PR {pr} unexpected no-hold places");
                    let labels = list(&land["hold_labels"]);
                    ensure!(
                        !labels.is_empty()
                            && labels
                                .iter()
                                .all(|v| v.as_str().is_some_and(|s| !s.trim().is_empty())),
                        "PR {pr} no-hold missing or blank hold_labels"
                    );
                }
                "merges" | "pull-request" => {
                    ensure!(places.is_empty(), "PR {pr} unexpected {name} places")
                }
                "no-finding" => ensure!(!places.is_empty(), "PR {pr} no-finding missing snapshot"),
                _ => {}
            }
        }
    }
    Ok(())
}

fn decode(data: &[u8], seq: u64, subject: &str, schemas: &mut Contracts) -> Result<Message> {
    unique::check(data)?;
    let msg = Message::decode(data, Place::new(EVENTS, seq))
        .ok()
        .context("invalid proof event")?;
    let env = &msg.env;
    ensure!(env.kind == subject, "wrong proof subject at {seq}");
    if subject.starts_with("evt.forge.") {
        ensure!(
            env.sender == "forge" && env.from_seat().is_none() && env.v == 1,
            "invalid Forge sender or version at {seq}"
        );
    }
    let schema = format!("{subject}.v{}", env.v);
    ensure!(
        schemas.check_value(&schema, &msg.body).is_empty(),
        "invalid {schema} at {seq}"
    );
    Ok(msg)
}

fn addressed(msg: &Message, repo: &str, m: &Value) -> bool {
    msg.env
        .about
        .as_ref()
        .is_some_and(|a| a.repo.as_deref() == Some(repo) && a.pr == m["pr"].as_u64())
}

// Read each subject once per train. A repeated delivery cannot supersede
// either a move away from the head or a newer blocking snapshot.
async fn snapshots(
    source: &Reader,
    bounds: &[Bound],
    schemas: &mut Contracts,
    repo: &str,
    members: &[Value],
) -> Result<BTreeMap<u64, Message>> {
    let mut events = BTreeMap::new();
    for b in bounds
        .iter()
        .filter(|b| matches!(b.subject.as_str(), PR | REVIEW))
    {
        let mut start = 1;
        while start <= b.after {
            let Some((seq, subject, data)) = source.next_value(b, start).await? else {
                break;
            };
            if seq > b.after {
                break;
            }
            let msg = decode(&data, seq, &subject, schemas)?;
            ensure!(
                msg.env
                    .about
                    .as_ref()
                    .is_some_and(|a| a.repo.is_some() && a.pr.is_some()),
                "missing Forge address"
            );
            if members
                .iter()
                .any(|m| needs(m, "no-finding") && addressed(&msg, repo, m))
            {
                ensure!(
                    subject != REVIEW || msg.env.about.as_ref().is_some_and(|a| a.head.is_some()),
                    "review at {seq} has no head"
                );
                events.insert(seq, msg);
            }
            start = seq.checked_add(1).context("invalid EVT place")?;
        }
    }
    let mut ids = BTreeMap::new();
    let mut originals = BTreeMap::new();
    for (seq, msg) in events {
        let value = (msg.env.fixed(), msg.body.clone());
        if let Some(old) = ids.insert(msg.env.id.clone(), value.clone()) {
            ensure!(old == value, "conflicting Forge event at {seq}");
        } else {
            originals.insert(seq, msg);
        }
    }
    Ok(originals)
}

fn current(events: &BTreeMap<u64, Message>, repo: &str, m: &Value, places: &[u64]) -> Result<()> {
    let mut latest = None;
    let mut here = true;
    for (&seq, msg) in events.iter().filter(|(_, msg)| addressed(msg, repo, m)) {
        let head = msg.env.about.as_ref().and_then(|a| a.head.as_deref());
        if msg.env.kind == PR {
            if let Some(h) = head {
                here = m["head"] == h
            }
            if matches!(
                msg.body["kind"].as_str(),
                Some("pull-request-closed" | "pull-request-merged")
            ) {
                here = false
            }
            if head.is_some_and(|h| m["head"] != h)
                || matches!(
                    msg.body["kind"].as_str(),
                    Some(
                        "pull-request-synchronized"
                            | "pull-request-opened"
                            | "pull-request-closed"
                            | "pull-request-merged"
                    )
                )
            {
                latest = None;
            }
        } else if here && head == m["head"].as_str() {
            latest = Some((seq, &msg.body));
        }
    }
    let (seq, body) = latest.context("missing review snapshot for this visit")?;
    ensure!(
        places.contains(&seq) && body["blocking"] == 0,
        "expected latest snapshot {seq} with blocking 0, received {} and {places:?}",
        body["blocking"]
    );
    Ok(())
}

async fn events(
    source: &Reader,
    bounds: &[Bound],
    schemas: &mut Contracts,
    land: &Value,
) -> Result<()> {
    let members = list(&land["members"]);
    let repo = land["repo"].as_str().context("missing repo")?;
    let history = if members.iter().any(|m| needs(m, "no-finding")) {
        snapshots(source, bounds, schemas, repo, members).await?
    } else {
        BTreeMap::new()
    };
    for m in members {
        let pr = &m["pr"];
        for n in list(&m["judged"]["needs"]) {
            let Some(p) = n.get("proof") else { continue };
            let name = n["name"].as_str().context("missing need")?;
            let allowed: &[&str] = match name {
                "reviewed" => &[
                    RECEIPT,
                    READY,
                    REVIEW,
                    COMMENT,
                    "evt.roles.done",
                    "evt.coordinator.decision",
                ],
                "signed" => &[SIGN, REVIEW, READY, RECEIPT],
                "no-finding" => &[REVIEW, RECEIPT, COMMENT],
                _ => continue,
            };
            let used = cited(p, bounds)?;
            let places = numbers(&p["places"])?;
            if name == "no-finding" {
                current(&history, repo, m, &places).with_context(|| format!("PR {pr} {name}"))?
            }
            for seq in places {
                let (subject, data) = source.event_at(seq).await?;
                ensure!(
                    allowed.contains(&subject.as_str())
                        && used.iter().any(|b| b.subject == subject && b.after >= seq),
                    "PR {pr} {name} unbound or wrong event at {seq}"
                );
                let msg = decode(&data, seq, &subject, schemas)
                    .with_context(|| format!("PR {pr} {name}"))?;
                ensure!(
                    addressed(&msg, repo, m),
                    "PR {pr} {name} wrong address at {seq}"
                );
            }
        }
    }
    Ok(())
}

fn identity(repo: &str, n: u64) -> (String, u64) {
    (
        repo.rsplit('/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase(),
        n,
    )
}

fn issue(row: &Value) -> Result<(String, u64)> {
    Ok(identity(
        row["full_repo"].as_str().context("missing full_repo")?,
        row["number"].as_u64().context("missing issue")?,
    ))
}

fn labels(read: &Value, land: &Value, questions: &[String]) -> Result<BTreeSet<(String, u64)>> {
    let pr = identity(
        read["read"]["full_repo"]
            .as_str()
            .context("missing repository")?,
        read["pr"].as_u64().context("missing PR")?,
    );
    let mut wanted = BTreeSet::from([pr.clone()]);
    let body = &read["read"];
    ensure!(
        body["closing"]["state"] == "known",
        "unknown closing references"
    );
    let mut targets = wanted.clone();
    for r in list(&body["closing"]["references"])
        .iter()
        .chain(std::iter::once(&body["task"]))
    {
        if r.is_null() || r["is"] == "pull-request" {
            continue;
        }
        ensure!(r["is"] == "issue", "unresolved issue");
        wanted.insert(issue(&r["named"])?);
        let to = issue(&r["to"])?;
        wanted.insert(to.clone());
        targets.insert(to);
    }
    for s in list(&body["subjects"]) {
        let key = issue(s)?;
        ensure!(
            targets.remove(&key) && s["labels"]["state"] == "known",
            "ambiguous or unknown labels"
        );
        for v in s["labels"]["names"].as_array().context("missing labels")? {
            let name = v.as_str().context("invalid label")?.trim();
            if key == pr {
                super::unheld(land, name)?
            }
            ensure!(
                !questions.iter().any(|q| q.eq_ignore_ascii_case(name)),
                "owner question label {name}"
            );
        }
    }
    ensure!(targets.is_empty(), "missing issue labels");
    Ok(wanted)
}

async fn threads(
    source: &Reader,
    b: &Bound,
    schemas: &mut Contracts,
    wanted: &BTreeSet<(String, u64)>,
) -> Result<()> {
    let mut latest = BTreeMap::new();
    let mut start = 1;
    while start <= b.after {
        let Some((seq, key, data)) = source.next_value(b, start).await? else {
            break;
        };
        ensure!(seq <= b.after, "owner thread set changed");
        latest.insert(key, data);
        start = seq.checked_add(1).context("invalid owner sequence")?;
    }
    for (key, data) in latest {
        let row: Value = serde_json::from_slice(&data)?;
        ensure!(
            schemas.check_value("doc.owner.thread.v1", &row).is_empty(),
            "invalid owner thread {key}"
        );
        if row["kind"] == "question" && row["state"] == "open" {
            if let Some(s) = row.get("issue") {
                let (repo, n) = s
                    .as_str()
                    .and_then(|s| s.rsplit_once('#'))
                    .context("invalid owner issue")?;
                ensure!(
                    !wanted.contains(&identity(repo, n.parse()?)),
                    "open owner question on {repo}#{n}"
                );
            }
        }
    }
    Ok(())
}

pub(in crate::receiver) async fn verify(
    source: &Reader,
    land: &Value,
    bounds: &[Bound],
    risks: &[Value],
    dir: &Path,
    cfg: &Config,
    schemas: &mut Contracts,
) -> Result<()> {
    let rev = land["rules_rev"].as_u64().context("missing rules_rev")?;
    let bytes = source
        .exact("KV_doc_rules", RULES, rev)
        .await
        .with_context(|| format!("unreadable rules_rev {rev}"))?;
    unique::check(&bytes)?;
    let rules: Value = serde_json::from_slice(&bytes)?;
    ensure!(
        schemas.check_value("doc.rules.v2", &rules).is_empty(),
        "invalid rules_rev {rev}"
    );
    compare(land, &rules, Utc::now().naive_utc())?;
    events(source, bounds, schemas, land).await?;
    let mut wanted = BTreeSet::new();
    for (m, risk) in list(&land["members"]).iter().zip(risks) {
        if needs(m, "no-hold") {
            let (_, gate) = Gate::settings(
                dir,
                cfg.landing_settings
                    .as_deref()
                    .context("missing settings")?,
                land["evidence"]["settings"]
                    .as_str()
                    .context("missing digest")?,
            )?;
            let questions = gate
                .owner_question_labels
                .unwrap_or_else(|| vec!["needs-owner".into()]);
            wanted.extend(
                labels(risk, land, &questions)
                    .with_context(|| format!("PR {} no-hold", m["pr"]))?,
            );
        }
    }
    if !wanted.is_empty() {
        let b = bounds
            .iter()
            .find(|b| b.subject == THREADS)
            .context("missing thread set")?;
        threads(source, b, schemas, &wanted)
            .await
            .context("no-hold")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn holds_and_owner_labels_are_separate_checks() {
        let mut doc: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/forge/doc.forge.risk.v1.examples/ok/closes-nothing.json"
        ))
        .unwrap();
        let land = json!({"hold_labels":["  HoLd "]});
        let questions = vec!["needs-owner".to_string()];
        let ids = labels(&doc, &land, &questions).unwrap();
        assert!(ids.contains(&identity("DEMO", 12)) && ids.contains(&identity("team/demo", 40)));
        doc["read"]["subjects"][1]["labels"]["names"] = json!(["NEEDS-owner"]);
        assert!(labels(&doc, &land, &questions).is_err());
        labels(&doc, &land, &[]).unwrap();
        doc["read"]["subjects"][0]["labels"]["names"] = json!(["hold "]);
        assert!(labels(&doc, &land, &[]).is_err());
    }

    #[test]
    fn a_snapshot_cannot_outlive_a_newer_count_or_a_move() {
        let mut schemas = Contracts::built().unwrap();
        let data = include_bytes!(
            "../../../../../contracts/forge/evt.forge.review.v1.examples/ok/threads-resolved.json"
        );
        let mut wire: Value = serde_json::from_slice(data).unwrap();
        let m = wire["env"]["about"].clone();
        let mut events = BTreeMap::from([(1, decode(data, 1, REVIEW, &mut schemas).unwrap())]);
        current(&events, "hgl-ai", &m, &[1]).unwrap();
        wire["body"]["blocking"] = json!(1);
        events.insert(
            2,
            decode(&serde_json::to_vec(&wire).unwrap(), 2, REVIEW, &mut schemas).unwrap(),
        );
        assert!(current(&events, "hgl-ai", &m, &[1]).is_err());
        assert!(current(&events, "hgl-ai", &m, &[2]).is_err());
        wire["env"]["kind"] = json!(PR);
        wire["body"] = json!({"kind":"pull-request-synchronized"});
        let moved =
            Message::decode(&serde_json::to_vec(&wire).unwrap(), Place::new(EVENTS, 2)).unwrap();
        events.insert(2, moved);
        assert!(current(&events, "hgl-ai", &m, &[1]).is_err());
    }
}
