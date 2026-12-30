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
        && msg.body.get("repo").is_none_or(|r| r == repo)
        && msg.body.get("pr").is_none_or(|pr| pr == &m["pr"])
        && (msg.env.kind != RECEIPT
            || msg
                .body
                .get("members")
                .is_none_or(|members| list(members).iter().any(|member| member["pr"] == m["pr"])))
}

mod history;
use history::{current, snapshots};

async fn events(
    source: &Reader,
    bounds: &[Bound],
    schemas: &mut Contracts,
    land: &Value,
    history_file: &Path,
    risks: &[Value],
) -> Result<()> {
    let members = list(&land["members"]);
    let repo = land["repo"].as_str().context("missing repo")?;
    let (truncated, history) = if members.iter().any(|m| needs(m, "no-finding")) {
        snapshots(source, bounds, schemas, repo, members, history_file).await?
    } else {
        (false, BTreeMap::new())
    };
    ensure!(members.len() == risks.len(), "missing member risk");
    for (m, risk) in members.iter().zip(risks) {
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
                current(
                    &history,
                    repo,
                    m,
                    &places,
                    truncated.then_some(&risk["read"]["visit"]),
                )
                .with_context(|| format!("PR {pr} {name}"))?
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

pub(in crate::receiver) fn identity(repo: &str, n: u64) -> (String, u64) {
    (
        repo.rsplit('/')
            .next()
            .unwrap_or_default()
            .to_ascii_lowercase(),
        n,
    )
}

fn issue(row: &Value) -> Result<(String, u64)> {
    Ok((
        row["full_repo"]
            .as_str()
            .context("missing full_repo")?
            .to_ascii_lowercase(),
        row["number"].as_u64().context("missing issue")?,
    ))
}

fn labels(read: &Value, land: &Value, questions: &[String]) -> Result<BTreeSet<(String, u64)>> {
    let pr = (
        read["read"]["full_repo"]
            .as_str()
            .context("missing repository")?
            .to_ascii_lowercase(),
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
            let name = v.as_str().context("invalid label")?;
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
    Ok(wanted
        .into_iter()
        .map(|(repo, n)| identity(&repo, n))
        .collect())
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
        clear_question(&key, &row, wanted)?;
    }
    Ok(())
}

fn clear_question(key: &str, row: &Value, wanted: &BTreeSet<(String, u64)>) -> Result<()> {
    let id = key
        .strip_prefix("$KV.doc_owner.thread.")
        .context("invalid owner key")?;
    ensure!(
        row["id"] == id && id.starts_with("q-") == (row["kind"] == "question"),
        "invalid owner thread identity {key}"
    );
    if row["kind"] == "question"
        && row["state"] == "open"
        && let Some((repo, n)) = row["issue"].as_str().and_then(|s| s.rsplit_once('#'))
        && let Ok(n) = n.parse::<u64>()
    {
        ensure!(
            !wanted.contains(&identity(repo, n)),
            "open owner question on {repo}#{n}"
        );
    }
    Ok(())
}

pub(in crate::receiver) async fn verify(
    source: &Reader,
    tasks: &Tasks,
    bounds: &[Bound],
    risks: &[Value],
    dir: &Path,
    cfg: &Config,
    schemas: &mut Contracts,
) -> Result<()> {
    let land = tasks.flow.as_ref().context("missing flow")?;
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
    events(source, bounds, schemas, land, &tasks.history, risks).await?;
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
    fn questions_have_consistent_keys_but_can_use_other_identifiers() {
        let wanted = BTreeSet::from([identity("acme/demo", 12)]);
        let key = "$KV.doc_owner.thread.q-0123abcd";
        let mut row = json!({"id":"q-0123abcd","kind":"question","state":"open"});
        for issue in ["maintenance", "demo#later", "demo#13"] {
            row["issue"] = json!(issue);
            clear_question(key, &row, &wanted).unwrap();
        }
        row["issue"] = json!("org/DEMO#012");
        assert!(clear_question(key, &row, &wanted).is_err());
        row["state"] = json!("answered");
        clear_question(key, &row, &wanted).unwrap();
        assert!(clear_question("$KV.doc_owner.thread.q-11111111", &row, &wanted).is_err());
        row["kind"] = json!("conversation");
        assert!(clear_question(key, &row, &wanted).is_err());
    }

    #[test]
    fn labels_use_full_repository_names_and_preserve_spaces() {
        let mut doc: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/forge/doc.forge.risk.v1.examples/ok/closes-nothing.json"
        ))
        .unwrap();
        let other = json!({"full_repo":"another/demo","number":12});
        doc["read"]["closing"]["references"] = json!([{"named":other,"is":"issue","to":other}]);
        let land = json!({"hold_labels":["hold"]});
        assert!(labels(&doc, &land, &[]).is_err());
        doc["read"]["subjects"].as_array_mut().unwrap().push(json!({"full_repo":"another/demo","number":12,"labels":{"state":"known","names":[" OWNER "]}}));
        labels(&doc, &land, &["owner".into()]).unwrap();
        assert!(labels(&doc, &land, &[" owner ".into()]).is_err());
    }

    #[test]
    fn role_citations_require_the_body_and_envelope_to_agree() {
        for bytes in [
            include_bytes!(
                "../../../../../contracts/roles/evt.roles.receipt.v2.examples/ok/findings.json"
            )
            .as_slice(),
            include_bytes!(
                "../../../../../contracts/roles/evt.roles.signoff.v2.examples/ok/signoff.json"
            )
            .as_slice(),
        ] {
            let mut msg = Message::decode(bytes, Place::new(EVENTS, 1)).unwrap();
            let m = json!({"pr":40});
            assert!(addressed(&msg, "demo", &m));
            msg.body["pr"] = json!(41);
            assert!(!addressed(&msg, "demo", &m));
            msg.body["pr"] = json!(40);
            msg.body["repo"] = json!("elsewhere");
            assert!(!addressed(&msg, "demo", &m));
        }
    }

    #[test]
    fn supplements_late_pushes_and_reopening_follow_the_visit() {
        let bytes = include_bytes!(
            "../../../../../contracts/forge/evt.forge.review.v1.examples/ok/threads-resolved.json"
        );
        let review = Message::decode(bytes, Place::new(EVENTS, 2)).unwrap();
        let m = review.to_json()["env"]["about"].clone();
        let pr = |kind: &str, push: u64| {
            let mut msg = review.clone();
            msg.env.kind = PR.into();
            msg.body = json!({"kind":format!("pull-request-{kind}"),"push":push});
            msg
        };
        let retired = |kind, push| {
            let mut msg = pr(kind, push);
            msg.env.about.as_mut().unwrap().head = Some("a".repeat(40));
            msg
        };
        let mut comparison = pr("opened", 0);
        comparison.body["files"] = json!(["README.md"]);
        comparison.body["whole"] = json!(true);
        let mut history = BTreeMap::from([
            (1, retired("opened", 0)),
            (2, pr("synchronized", 11)),
            (3, review.clone()),
            (4, pr("synchronized", 11)),
            (5, retired("synchronized", 10)),
            (6, retired("synchronized", 11)),
            (7, retired("read", 0)),
            (8, comparison),
        ]);
        current(&history, "hgl-ai", &m, &[3], None).unwrap();
        history.insert(9, pr("synchronized", 12));
        assert!(current(&history, "hgl-ai", &m, &[3], None).is_err());
        history.insert(10, pr("closed", 0));
        history.insert(11, pr("read", 0));
        history.insert(12, review.clone());
        history.insert(13, pr("opened", 0));
        assert!(current(&history, "hgl-ai", &m, &[12], None).is_err());
        history.insert(14, review.clone());
        current(&history, "hgl-ai", &m, &[14], None).unwrap();
        history.insert(15, pr("merged", 0));
        history.insert(16, pr("opened", 0));
        history.insert(17, review.clone());
        let err = current(&history, "hgl-ai", &m, &[17], None).unwrap_err();
        assert_eq!(err.to_string(), "PR already merged");
    }

    #[test]
    fn reopening_keeps_the_verified_push_but_requires_a_new_snapshot() {
        let bytes = include_bytes!(
            "../../../../../contracts/forge/evt.forge.review.v1.examples/ok/threads-resolved.json"
        );
        let review = Message::decode(bytes, Place::new(EVENTS, 52)).unwrap();
        let m = review.to_json()["env"]["about"].clone();
        let visit = json!({"by":"push","push":19});
        let pr = |kind: &str| {
            let mut msg = review.clone();
            msg.env.kind = PR.into();
            msg.body = json!({"kind":format!("pull-request-{kind}")});
            msg
        };
        let mut push = pr("synchronized");
        push.body["push"] = json!(19);
        let mut history = BTreeMap::from([
            (51, push),
            (52, review.clone()),
            (53, pr("closed")),
            (54, pr("opened")),
        ]);
        let check = |events: &BTreeMap<u64, Message>, seq| {
            current(events, "hgl-ai", &m, &[seq], Some(&visit))
        };
        assert!(check(&history, 52).is_err());
        history.insert(55, review);
        check(&history, 55).unwrap();
        history.remove(&51);
        assert!(check(&history, 55).is_err());
    }

    #[test]
    fn truncated_history_requires_the_current_boundary_before_the_snapshot() {
        let bytes = include_bytes!(
            "../../../../../contracts/forge/evt.forge.review.v1.examples/ok/threads-resolved.json"
        );
        let review = Message::decode(bytes, Place::new(EVENTS, 52)).unwrap();
        let m = review.to_json()["env"]["about"].clone();
        let mut push = review.clone();
        push.env.kind = PR.into();
        push.body = json!({"kind":"pull-request-synchronized","push":8});
        let visit = json!({"by":"push","push":8});
        let mut history = BTreeMap::from([(52, review.clone())]);
        assert!(current(&history, "hgl-ai", &m, &[52], Some(&visit)).is_err());
        history.insert(51, push.clone());
        current(&history, "hgl-ai", &m, &[52], Some(&visit)).unwrap();
        assert!(
            current(
                &history,
                "hgl-ai",
                &m,
                &[52],
                Some(&json!({"by":"push","push":9}))
            )
            .is_err()
        );

        push.env.about.as_mut().unwrap().head = None;
        push.body["push"] = json!(9);
        history.insert(53, push);
        let mut read = review;
        read.env.kind = PR.into();
        read.body = json!({"kind":"pull-request-read"});
        history.insert(54, read);
        for required in [None, Some(&visit)] {
            let err = current(&history, "hgl-ai", &m, &[52], required).unwrap_err();
            assert!(err.to_string().contains("missing synchronized head"));
        }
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
        current(&events, "hgl-ai", &m, &[1], None).unwrap();
        wire["body"]["blocking"] = json!(1);
        events.insert(
            2,
            decode(&serde_json::to_vec(&wire).unwrap(), 2, REVIEW, &mut schemas).unwrap(),
        );
        assert!(current(&events, "hgl-ai", &m, &[1], None).is_err());
        assert!(current(&events, "hgl-ai", &m, &[2], None).is_err());
        wire["env"]["kind"] = json!(PR);
        wire["body"] = json!({"kind":"pull-request-synchronized","push":10});
        let moved =
            Message::decode(&serde_json::to_vec(&wire).unwrap(), Place::new(EVENTS, 2)).unwrap();
        events.insert(2, moved);
        assert!(current(&events, "hgl-ai", &m, &[1], None).is_err());
    }
}
