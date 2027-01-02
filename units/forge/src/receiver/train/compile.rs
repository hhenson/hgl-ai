//! v8 replaces only the full gate of a scoped train.
use super::{Bound, Train};
use crate::receiver::{
    Config,
    facts::Database,
    flow,
    hub::{EvtCoverage, Reader},
    index, unique,
};
use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use hgl_ai_kit::{
    Message, Place,
    hub::{EVENTS, is_host},
    testing::player::Contracts,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
    time::Duration,
};

const EVENT: &str = "evt.builder.compiled";
const DOCUMENT: &str = "$KV.doc_builder.compile.";
const RECEIPT: &str = "$KV.doc_builder.compile-receipt.";
const BUILDER_STREAM: &str = "KV_doc_builder";

#[derive(Serialize, Deserialize)]
pub(in crate::receiver) struct Compile {
    pub rules_rev: u64,
    #[serde(skip)]
    pub(super) nightly: Option<bool>,
    /// The repository as the protected settings spell it.
    #[serde(skip)]
    pub(super) repo: String,
    mode: String,
    gate: Vec<Job>,
}

/// One delivery of a compilation in the index. All but the place is in hex.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct Entry {
    seq: u64,
    id: String,
    job: String,
    /// The repository, the head, the unit and the platform.
    scope: String,
    digest: String,
}

const COMPILED: &str = "CREATE TABLE IF NOT EXISTS compiled(stream TEXT, seq INTEGER, id TEXT, job TEXT, scope TEXT, digest TEXT, PRIMARY KEY(stream,seq))";

impl Entry {
    fn read(msg: &Message) -> Result<Self> {
        let seq = msg.place.seq;
        let job = &msg.body["job"];
        let text = |key: &str| {
            job[key]
                .as_str()
                .with_context(|| format!("compiled job without {key} at {seq}"))
        };
        let repo = text("repo")?.to_ascii_lowercase();
        let scope = [
            repo.as_str(),
            text("head")?,
            text("unit")?,
            text("platform")?,
            text("arch")?,
        ];
        Ok(Self {
            seq,
            id: hex::encode(&msg.env.id),
            job: hex::encode(text("id")?),
            scope: hex::encode(Sha256::digest(serde_json::to_vec(&scope)?)),
            digest: index::digest(msg)?,
        })
    }

    fn row(stream: &str, msg: &Message) -> Result<String> {
        let Self {
            seq,
            id,
            job,
            scope,
            digest,
        } = Self::read(msg)?;
        Ok(format!(
            "INSERT OR IGNORE INTO compiled VALUES('{stream}',{seq},'{id}','{job}','{scope}','{digest}');"
        ))
    }

    /// Every delivery that can bear on the cited ones.
    fn query(cited: &[Self], stream: &str, after: u64) -> String {
        let any = |field: fn(&Self) -> &String| {
            let all: Vec<_> = cited.iter().map(|e| format!("'{}'", field(e))).collect();
            all.join(",")
        };
        format!(
            "SELECT seq, id, job, scope, digest FROM compiled
             WHERE stream='{stream}' AND seq<={after}
             AND (id IN ({}) OR job IN ({}) OR scope IN ({})) ORDER BY seq;",
            any(|e| &e.id),
            any(|e| &e.job),
            any(|e| &e.scope)
        )
    }

    fn by_identity_query(id: &str, job: &str, stream: &str, after: u64) -> String {
        format!(
            "SELECT seq, id, job, scope, digest FROM compiled
             WHERE stream='{stream}' AND seq<={after}
             AND (id='{id}' OR job='{job}') ORDER BY seq;"
        )
    }

    fn event_id(&self) -> Result<String> {
        String::from_utf8(hex::decode(&self.id).context("invalid indexed event id")?)
            .context("non-utf8 indexed event id")
    }

    fn job_id(&self) -> Result<String> {
        String::from_utf8(hex::decode(&self.job).context("invalid indexed job id")?)
            .context("non-utf8 indexed job id")
    }
}

fn check_token(token: &str, what: &str) -> Result<()> {
    ensure!(
        !token.is_empty()
            && !token.contains(['*', '>', '.'])
            && !token.contains(char::is_whitespace),
        "invalid {what}"
    );
    Ok(())
}

fn parse_rfc3339(value: &Value, what: &str) -> Result<DateTime<Utc>> {
    value
        .as_str()
        .and_then(|s| s.parse().ok())
        .with_context(|| format!("invalid {what}"))
}

fn check_publish_bound(doc: &Value, evt_created: DateTime<Utc>, receipt_seq: u64) -> Result<()> {
    let pb = doc
        .get("publish_bound")
        .context("missing compile publish_bound")?;
    let pb_created = parse_rfc3339(&pb["created"], "publish_bound.created")?;
    let pb_after = pb["after"]
        .as_u64()
        .context("missing publish_bound.after")?;
    ensure!(
        pb_created == evt_created && receipt_seq > pb_after,
        "compile publish_bound disagrees with receipt"
    );
    Ok(())
}

fn verify_receipt(
    schemas: &mut Contracts,
    receipt: &Value,
    expected_job: &str,
    expected_event: &str,
    expected_host: Option<&str>,
    expected_rev: Option<u64>,
    evt_created: DateTime<Utc>,
) -> Result<(u64, u64, String)> {
    ensure!(
        schemas
            .check_value("doc.builder.compile-receipt.v1", receipt)
            .is_empty(),
        "invalid compile receipt"
    );
    ensure!(receipt["status"] == "proved", "unproved compile receipt");
    let compile_rev = receipt["compile_rev"]
        .as_u64()
        .filter(|n| *n > 0)
        .context("missing compile receipt revision")?;
    let seq = receipt["seq"]
        .as_u64()
        .filter(|n| *n > 0)
        .context("missing compile receipt sequence")?;
    let receipt_created = parse_rfc3339(&receipt["evt_created"], "receipt.evt_created")?;
    let host = receipt["host"]
        .as_str()
        .filter(|h| is_host(h))
        .context("invalid compile receipt host")?;
    ensure!(
        receipt["job_id"] == expected_job
            && receipt["event_id"] == expected_event
            && expected_host.is_none_or(|h| h == host)
            && expected_rev.is_none_or(|rev| compile_rev == rev)
            && receipt_created == evt_created,
        "compile receipt disagrees with job or stream"
    );
    Ok((seq, compile_rev, host.to_owned()))
}

fn push_doc_bound(docs: &mut Vec<Bound>, bound: Bound) -> Result<()> {
    if let Some(existing) = docs
        .iter()
        .find(|b| b.stream == bound.stream && b.subject == bound.subject)
    {
        ensure!(*existing == bound, "conflicting compile document bound");
    } else {
        docs.push(bound);
    }
    Ok(())
}

/// Hub reads required to verify compile gate proof and receipts.
trait CompileHub {
    async fn exact(&self, stream: &str, subject: &str, seq: u64) -> Result<Vec<u8>>;
    async fn immutable_kv(
        &self,
        stream: &str,
        subject: &str,
        created: DateTime<Utc>,
        expected_rev: Option<u64>,
    ) -> Result<(u64, Vec<u8>)>;
    async fn evt_info(&self, b: &Bound, min_retained: u64) -> Result<EvtCoverage>;
    async fn event_at(&self, seq: u64) -> Result<(String, Vec<u8>)>;
    async fn next_value(&self, b: &Bound, start: u64) -> Result<Option<(u64, String, Vec<u8>)>>;
}

impl CompileHub for Reader {
    async fn exact(&self, stream: &str, subject: &str, seq: u64) -> Result<Vec<u8>> {
        Reader::exact(self, stream, subject, seq).await
    }

    async fn immutable_kv(
        &self,
        stream: &str,
        subject: &str,
        created: DateTime<Utc>,
        expected_rev: Option<u64>,
    ) -> Result<(u64, Vec<u8>)> {
        Reader::immutable_kv(self, stream, subject, created, expected_rev).await
    }

    async fn evt_info(&self, b: &Bound, min_retained: u64) -> Result<EvtCoverage> {
        Reader::evt_info(self, b, min_retained).await
    }

    async fn event_at(&self, seq: u64) -> Result<(String, Vec<u8>)> {
        Reader::event_at(self, seq).await
    }

    async fn next_value(&self, b: &Bound, start: u64) -> Result<Option<(u64, String, Vec<u8>)>> {
        Reader::next_value(self, b, start).await
    }
}

/// Verify the `doc.builder.compile.v1` request/event envelopes and sender/host
/// pairing shared by cited compile proofs and prior-replay checks.
fn check_compile_record_envelopes<'a>(
    doc: &'a Value,
    event: &'a Value,
    seq: u64,
) -> Result<&'a str> {
    let host = event["body"]["host"]
        .as_str()
        .context("missing compile host")?;
    let request = &doc["request"];
    for wire in [event, request] {
        let message = Message::decode(&serde_json::to_vec(wire)?, Place::new(EVENTS, seq))
            .map_err(anyhow::Error::msg)?;
        ensure!(
            message.env.from_seat().is_none() && message.env.v == 1,
            "wrong compile envelope"
        );
    }
    ensure!(
        doc["event"] == *event
            && request["body"] == event["body"]["job"]
            && request["env"]["sender"] == "lander"
            && request["env"]["kind"] == "req.builder.compile"
            && request["env"]["about"] == event["env"]["about"]
            && event["env"]["kind"] == EVENT
            && is_host(host)
            && event["env"]["sender"] == format!("builder.{host}"),
        "wrong compile routing"
    );
    Ok(host)
}

/// Indexed compile history backed by SQLite in production or memory in tests.
trait CompileIndex {
    /// Extend through `b.after` and return `(gap, rows)` relevant to `cited`.
    /// `Ok(None)` asks the caller to scan `[first_seq, b.after]` directly.
    async fn extend_and_query(
        &mut self,
        b: &Bound,
        cited: &[Entry],
    ) -> Result<Option<(u64, Vec<Entry>)>>;
    fn by_identity(&mut self, id: &str, job: &str, stream: &str, after: u64) -> Result<Vec<Entry>>;
}

struct SqliteIndex<'a> {
    source: &'a Reader,
    path: &'a Path,
    db: Option<Database>,
}

impl CompileIndex for SqliteIndex<'_> {
    async fn extend_and_query(
        &mut self,
        b: &Bound,
        cited: &[Entry],
    ) -> Result<Option<(u64, Vec<Entry>)>> {
        let tables = format!("{}{COMPILED}", index::COVERAGE);
        let mut db = Database::at(self.path, &tables, Duration::from_millis(250))?;
        let Ok(gap) = index::extend_checked(self.source, b, &mut db, Entry::row).await else {
            return Ok(None);
        };
        let rows = db.rows(&Entry::query(cited, &b.created.to_rfc3339(), b.after))?;
        self.db = Some(db);
        Ok(Some((gap, rows)))
    }

    fn by_identity(&mut self, id: &str, job: &str, stream: &str, after: u64) -> Result<Vec<Entry>> {
        let db = self.db.as_mut().context("missing compile history index")?;
        db.rows(&Entry::by_identity_query(id, job, stream, after))
    }
}

/// Scan all retained `evt.builder.compiled` in `[first_seq, min_cited)` and
/// every sequence in `[min_cited, b.after]` directly from EVT, refusing any
/// deleted or unreadable sequence in `[min_cited, b.after]`.
async fn scan_direct(
    source: &impl CompileHub,
    b: &Bound,
    first_seq: u64,
    min_cited: u64,
) -> Result<Vec<Entry>> {
    let mut all = Vec::new();
    let mut start = first_seq.max(1);
    while start < min_cited {
        let Some((seq, subject, data)) = source.next_value(b, start).await? else {
            break;
        };
        if seq >= min_cited {
            break;
        }
        let msg = Message::decode(&data, Place::new(EVENTS, seq))
            .ok()
            .with_context(|| format!("invalid envelope at {seq}"))?;
        ensure!(msg.env.kind == subject, "wrong event subject at {seq}");
        all.push(Entry::read(&msg)?);
        start = seq.checked_add(1).context("invalid EVT place")?;
    }
    for seq in min_cited..=b.after {
        let (subject, data) = source.event_at(seq).await.with_context(|| {
            format!("missing or deleted EVT sequence {seq} in compile coverage interval")
        })?;
        if subject == EVENT {
            let msg = Message::decode(&data, Place::new(EVENTS, seq))
                .ok()
                .with_context(|| format!("invalid envelope at {seq}"))?;
            ensure!(msg.env.kind == EVENT, "wrong event subject at {seq}");
            all.push(Entry::read(&msg)?);
        }
    }
    Ok(all)
}

/// Verify that a later `evt.builder.compiled` event in `(cited_seq, bound.after]`
/// is an exact identical replay of an event originally published strictly before
/// `cited_seq` on the same EVT stream, proved by an immutable `proved` receipt
/// and matching immutable `doc.builder.compile.<job_id>`.
#[allow(clippy::too_many_arguments)]
async fn verify_prior_replay(
    source: &impl CompileHub,
    schemas: &mut Contracts,
    evt_bound: &Bound,
    builder_created: DateTime<Utc>,
    cited_seq: u64,
    candidate: &Entry,
    identity_rows: &[Entry],
    verified: &mut BTreeMap<(String, String), (u64, String)>,
    compile_docs: &mut Vec<Bound>,
) -> Result<()> {
    let key = (candidate.id.clone(), candidate.job.clone());
    if let Some((orig_seq, digest)) = verified.get(&key) {
        ensure!(
            *orig_seq < cited_seq && *digest == candidate.digest,
            "superseded compilation"
        );
        return Ok(());
    }
    let event_id = candidate.event_id()?;
    let job_id = candidate.job_id()?;
    check_token(&event_id, "compile event id")?;
    check_token(&job_id, "compile job id")?;
    let receipt_subject = format!("{RECEIPT}{event_id}");
    let (receipt_rev, receipt_bytes) = source
        .immutable_kv(BUILDER_STREAM, &receipt_subject, builder_created, None)
        .await
        .context("superseded compilation")?;
    let receipt = decode(&receipt_bytes).context("superseded compilation")?;
    let (orig_seq, compile_rev, host) = verify_receipt(
        schemas,
        &receipt,
        &job_id,
        &event_id,
        None,
        None,
        evt_bound.created,
    )
    .context("superseded compilation")?;
    ensure!(orig_seq < cited_seq, "superseded compilation");
    let doc_subject = format!("{DOCUMENT}{job_id}");
    let (_, doc_bytes) = source
        .immutable_kv(
            BUILDER_STREAM,
            &doc_subject,
            builder_created,
            Some(compile_rev),
        )
        .await
        .context("superseded compilation")?;
    let doc = decode(&doc_bytes).context("superseded compilation")?;
    ensure!(
        schemas
            .check_value("doc.builder.compile.v1", &doc)
            .is_empty(),
        "superseded compilation"
    );
    check_publish_bound(&doc, evt_bound.created, orig_seq).context("superseded compilation")?;
    let event = &doc["event"];
    let record_host =
        check_compile_record_envelopes(&doc, event, orig_seq).context("superseded compilation")?;
    ensure!(
        event["env"]["id"] == event_id
            && event["body"]["job"]["id"] == job_id
            && record_host == host,
        "superseded compilation"
    );
    let stored = Message::from_value(event.clone(), Place::new(EVENTS, orig_seq))
        .map_err(anyhow::Error::msg)
        .context("superseded compilation")?;
    ensure!(
        index::digest(&stored)? == candidate.digest,
        "superseded compilation"
    );
    ensure!(
        identity_rows
            .iter()
            .all(|e| e.seq >= orig_seq && e.digest == candidate.digest),
        "superseded compilation"
    );
    push_doc_bound(
        compile_docs,
        Bound {
            stream: BUILDER_STREAM.into(),
            subject: receipt_subject,
            after: receipt_rev,
            created: builder_created,
        },
    )?;
    push_doc_bound(
        compile_docs,
        Bound {
            stream: BUILDER_STREAM.into(),
            subject: doc_subject,
            after: compile_rev,
            created: builder_created,
        },
    )?;
    verified.insert(key, (orig_seq, candidate.digest.clone()));
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct Job {
    unit: String,
    platform: String,
    compiled: u64,
}

fn bound<'a>(bounds: &'a [Bound], subject: &str) -> Result<&'a Bound> {
    let mut found = bounds.iter().filter(|b| b.subject == subject);
    let first = found.next().context("missing compile bound")?;
    ensure!(
        first.after > 0 && found.all(|b| b == first),
        "ambiguous compile bound"
    );
    Ok(first)
}

fn decode(bytes: &[u8]) -> Result<Value> {
    unique::check(bytes)?;
    serde_json::from_slice(bytes).context("invalid compile evidence")
}

impl Compile {
    pub(in crate::receiver) fn units(&self) -> bool {
        self.mode == "units"
    }

    pub(in crate::receiver) fn min_compiled(&self) -> Option<u64> {
        self.gate.iter().map(|j| j.compiled).min()
    }

    pub(super) fn has_repository(&self) -> bool {
        self.gate.iter().any(|j| j.unit == "repository")
    }

    pub(super) fn targets(&self, mut required: BTreeSet<(String, String)>) -> Result<()> {
        ensure!(
            self.gate.len() == required.len()
                && self
                    .gate
                    .iter()
                    .all(|j| required.remove(&(j.unit.clone(), j.platform.clone()))),
            "wrong compile targets"
        );
        Ok(())
    }

    pub(in crate::receiver) fn check(&self, bounds: &[Bound]) -> Result<()> {
        ensure!(
            bound(bounds, flow::RULES)?.after == self.rules_rev,
            "wrong compile rules revision"
        );
        let through = bound(bounds, EVENT)?.after;
        let mut pairs = BTreeSet::new();
        let mut places = BTreeSet::new();
        for job in &self.gate {
            ensure!(
                (self.units() || job.unit == "repository")
                    && pairs.insert((&job.unit, &job.platform))
                    && job.compiled <= through
                    && places.insert(job.compiled),
                "invalid or repeated compilation"
            );
        }
        let mut docs = BTreeSet::new();
        for b in bounds {
            ensure!(
                !b.subject.starts_with("$KV.doc_builder.build.")
                    && !b.subject.starts_with("$KV.doc_tester.run."),
                "mixed compile and full evidence"
            );
            if let Some(id) = b.subject.strip_prefix(DOCUMENT) {
                ensure!(
                    !id.contains(['*', '>', '.']) && bound(bounds, &b.subject)?.after > 0,
                    "invalid compile record"
                );
                docs.insert(id);
            }
        }
        ensure!(
            !docs.is_empty() && docs.len() == self.gate.len(),
            "wrong compile record count"
        );
        Ok(())
    }

    fn rules(cfg: &Config, repo: &str, rules: &Value) -> Result<()> {
        flow::legacy(rules, repo)?;
        let lander = &rules["lander"];
        for key in ["train_repositories", "group_proof"] {
            if let Some(map) = lander.get(key) {
                ensure!(
                    map.as_object()
                        .context("invalid lander settings")?
                        .keys()
                        .all(|name| hgl_ai_kit::hub::is_repo(name)
                            && (name == repo || !name.eq_ignore_ascii_case(repo))),
                    "ambiguous lander settings"
                );
            }
        }
        ensure!(
            cfg.train_repositories
                .iter()
                .chain(cfg.group_proof.keys())
                .all(|name| name == repo || !name.eq_ignore_ascii_case(repo)),
            "ambiguous train defaults"
        );
        let train = match lander["train_repositories"].get(repo) {
            Some(v) => v.as_bool().context("invalid train setting")?,
            None => cfg.train_repositories.iter().any(|name| name == repo),
        };
        let proof = match lander["group_proof"].get(repo) {
            Some(v) => v.as_str().context("invalid group proof")?,
            None => cfg.group_proof.get(repo).map_or("full", String::as_str),
        };
        ensure!(train && proof == "compile", "compile train is not enabled");
        Ok(())
    }

    pub(super) async fn verify(
        &self,
        source: &Reader,
        cfg: &Config,
        train: &Train,
        schemas: &mut Contracts,
        history: &Path,
    ) -> Result<(BTreeSet<String>, Vec<Bound>)> {
        let repo = self.repo.as_str();
        let mut index = SqliteIndex {
            source,
            path: history,
            db: None,
        };
        self.verify_with(source, &mut index, cfg, train, schemas, |body, nightly| {
            super::plan::compile::check(cfg, repo, train, body, nightly)
        })
        .await
    }

    async fn verify_with(
        &self,
        source: &impl CompileHub,
        index: &mut impl CompileIndex,
        cfg: &Config,
        train: &Train,
        schemas: &mut Contracts,
        mut check_plan: impl FnMut(&Value, bool) -> Result<()>,
    ) -> Result<(BTreeSet<String>, Vec<Bound>)> {
        let repo = self.repo.as_str();
        ensure!(!repo.is_empty(), "missing compile repository");
        let bounds = &train.evidence.hub;
        let rules = decode(
            &source
                .exact("KV_doc_rules", flow::RULES, self.rules_rev)
                .await?,
        )?;
        ensure!(
            schemas.check_value("doc.rules.v2", &rules).is_empty(),
            "invalid compile rules"
        );
        Self::rules(cfg, repo, &rules)?;
        let evt_bound = bound(bounds, EVENT)?;
        ensure!(evt_bound.stream == EVENTS, "wrong compile event stream");
        let mut cited = Vec::new();
        let mut event_ids = BTreeSet::new();
        let mut job_ids = BTreeSet::new();
        let mut compile_docs = Vec::new();
        let mut builder_created = None;
        for job in &self.gate {
            let event = decode(&source.exact(EVENTS, EVENT, job.compiled).await?)?;
            let id = event["body"]["job"]["id"]
                .as_str()
                .context("missing compile id")?
                .to_owned();
            let event_id = event["env"]["id"]
                .as_str()
                .context("missing compile event id")?
                .to_owned();
            let host = event["body"]["host"]
                .as_str()
                .context("missing compile host")?
                .to_owned();
            check_token(&id, "compile job id")?;
            check_token(&event_id, "compile event id")?;
            let doc_bound = bound(bounds, &format!("{DOCUMENT}{id}"))?;
            ensure!(
                doc_bound.stream == BUILDER_STREAM,
                "wrong compile document stream"
            );
            ensure!(
                builder_created
                    .replace(doc_bound.created)
                    .is_none_or(|old| old == doc_bound.created),
                "inconsistent builder stream creation"
            );
            let (_, doc_bytes) = source
                .immutable_kv(
                    &doc_bound.stream,
                    &doc_bound.subject,
                    doc_bound.created,
                    Some(doc_bound.after),
                )
                .await?;
            let doc = decode(&doc_bytes)?;
            ensure!(
                schemas
                    .check_value("doc.builder.compile.v1", &doc)
                    .is_empty(),
                "invalid compile document"
            );
            job.matches(repo, train, self.rules_rev, &event, &doc)?;
            let receipt_subject = format!("{RECEIPT}{event_id}");
            let (receipt_rev, receipt_bytes) = source
                .immutable_kv(&doc_bound.stream, &receipt_subject, doc_bound.created, None)
                .await?;
            let receipt = decode(&receipt_bytes)?;
            let (receipt_seq, _, _) = verify_receipt(
                schemas,
                &receipt,
                &id,
                &event_id,
                Some(&host),
                Some(doc_bound.after),
                evt_bound.created,
            )?;
            ensure!(
                receipt_seq == job.compiled,
                "compile receipt sequence {receipt_seq} differs from cited place {}",
                job.compiled
            );
            check_publish_bound(&doc, evt_bound.created, receipt_seq)?;
            push_doc_bound(
                &mut compile_docs,
                Bound {
                    stream: doc_bound.stream.clone(),
                    subject: receipt_subject,
                    after: receipt_rev,
                    created: doc_bound.created,
                },
            )?;
            let nightly =
                job.unit == "repository" && self.nightly.context("missing compile trigger")?;
            check_plan(&event["body"], nightly)?;
            let msg = Message::from_value(event, Place::new(EVENTS, job.compiled))
                .map_err(anyhow::Error::msg)?;
            ensure!(
                event_ids.insert(msg.env.id.clone()) && job_ids.insert(id),
                "duplicate compile identity"
            );
            cited.push(Entry::read(&msg)?);
        }
        let builder_created = builder_created.context("missing compile document bound")?;
        let min_cited = cited
            .iter()
            .map(|e| e.seq)
            .min()
            .context("missing compile gate")?;
        let before = source.evt_info(evt_bound, min_cited).await?;
        let indexed = if before.intact {
            match index.extend_and_query(evt_bound, &cited).await? {
                Some((gap, rows)) => {
                    let after = source.evt_info(evt_bound, min_cited).await?;
                    (after.intact && gap < after.first_seq).then_some(rows)
                }
                None => None,
            }
        } else {
            None
        };
        let (all, from_index) = match indexed {
            Some(rows) => (rows, true),
            None => {
                let rows = scan_direct(source, evt_bound, before.first_seq, min_cited).await?;
                source.evt_info(evt_bound, min_cited).await?;
                (rows, false)
            }
        };
        let stream_key = evt_bound.created.to_rfc3339();
        let mut verified_replays = BTreeMap::new();
        for entry in &cited {
            let seq = entry.seq;
            ensure!(
                all.iter().any(|e| e == entry),
                "cited compile event missing from EVT coverage"
            );
            for e in all
                .iter()
                .filter(|e| e.id == entry.id || e.job == entry.job)
            {
                ensure!(
                    e.seq >= seq,
                    "compilation {seq} is not its first publication"
                );
                ensure!(
                    e.digest == entry.digest,
                    "conflicting compile publications under the identity of {seq}"
                );
            }
            for e in all
                .iter()
                .filter(|e| e.seq > seq && e.scope == entry.scope && e.digest != entry.digest)
            {
                let identity_rows = if from_index {
                    index.by_identity(&e.id, &e.job, &stream_key, evt_bound.after)?
                } else {
                    all.iter()
                        .filter(|x| x.id == e.id || x.job == e.job)
                        .cloned()
                        .collect()
                };
                verify_prior_replay(
                    source,
                    schemas,
                    evt_bound,
                    builder_created,
                    seq,
                    e,
                    &identity_rows,
                    &mut verified_replays,
                    &mut compile_docs,
                )
                .await?;
            }
        }
        // Confirm no expiry past any cited place or stream recreation during checks.
        source.evt_info(evt_bound, min_cited).await?;
        Ok((event_ids, compile_docs))
    }
}

impl Job {
    fn pair(&self, job: &Value) -> bool {
        let Some((os, cpu)) = self.platform.split_once('-') else {
            return false;
        };
        job["unit"] == self.unit
            && job["platform"] == os
            && job["arch"] == if cpu == "arm64" { "aarch64" } else { cpu }
    }

    fn matches(
        &self,
        repo: &str,
        train: &Train,
        rev: u64,
        event: &Value,
        doc: &Value,
    ) -> Result<()> {
        let last = train.members.last().context("missing train member")?;
        let body = &event["body"];
        let job = &body["job"];
        let about = &event["env"]["about"];
        check_compile_record_envelopes(doc, event, self.compiled)?;
        ensure!(
            about["repo"] == repo
                && about["head"] == train.tip
                && about["pr"] == last.pr
                && about["issue"] == last.issue.context("missing task")?,
            "wrong compile routing"
        );
        ensure!(
            body["status"] == "pass"
                && body["proof"] == "compile"
                && job["issue"] == last.pr
                && job["repo"] == repo
                && job["head"] == train.tip
                && job["tree"] == train.tree
                && job["base_sha"] == train.base
                && job["purpose"] == "gate"
                && job["group_proof"] == "compile"
                && self.pair(job)
                && job["rules_rev"].as_u64().is_some_and(|n| n > 0 && n <= rev)
                && [job, body, doc].iter().all(|v| [
                    "reused",
                    "replaces",
                    "superseded",
                    "superseded_by",
                    "replaced",
                    "for",
                    "verdict",
                    "gate",
                    "compile_only"
                ]
                .iter()
                .all(|k| v.get(*k).is_none())),
            "wrong compile job"
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::receiver::{tests::config, train::Mark};
    use serde_json::json;

    fn mark() -> Value {
        serde_json::from_str(include_str!(
            "../../../../../contracts/lander/landing-attempt.v8.examples/ok/later-rules.json"
        ))
        .unwrap()
    }

    #[test]
    fn compile_scope_needs_each_member_and_the_final_merge() {
        let read = |body: &Value| Mark::read(&format!("lander mark\n\n{body}"), |_, _| {});
        let body = mark();
        // The evidence keeps the spelling of the settings.
        let mut cased = body.clone();
        cased["land"]["repo"] = json!("Demo");
        let parsed_cased = read(&cased).unwrap();
        let cased_bounds: Vec<Bound> =
            serde_json::from_value(cased["land"]["evidence"]["hub"].clone()).unwrap();
        // Resolving evidence requires the exact canonical settings key.
        parsed_cased
            .tasks
            .as_ref()
            .unwrap()
            .risk_for(&cased_bounds, "demo", 12)
            .unwrap();
        assert!(
            parsed_cased
                .tasks
                .as_ref()
                .unwrap()
                .risk_for(&cased_bounds, "Demo", 12)
                .is_err()
        );
        // Folded prefix or non-canonical escape is rejected even before settings.
        let mut bad_prefix = body.clone();
        for b in bad_prefix["land"]["evidence"]["hub"]
            .as_array_mut()
            .unwrap()
        {
            if b["subject"] == "$KV.doc_forge.risk.demo.12" {
                b["subject"] = json!("$kv.doc_forge.risk.demo.12");
            }
        }
        assert!(read(&bad_prefix).is_err());
        let mut bad_escape = body.clone();
        bad_escape["land"]["repo"] = json!("demo.one");
        for b in bad_escape["land"]["evidence"]["hub"]
            .as_array_mut()
            .unwrap()
        {
            if b["subject"] == "$KV.doc_forge.risk.demo.12" {
                b["subject"] = json!("$KV.doc_forge.risk.demo_2Eone.12");
            } else if b["subject"] == "$KV.doc_forge.risk.demo.14" {
                b["subject"] = json!("$KV.doc_forge.risk.demo_2eone.14");
            }
        }
        assert!(read(&bad_escape).is_err());
        // Older scoped versions keep exact case-sensitive risk subjects.
        let mut v7: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/lander/landing-attempt.v7.examples/ok/units.json"
        ))
        .unwrap();
        v7["land"]["repo"] = json!("Demo");
        assert!(read(&v7).is_err());
        let hub = cased["land"]["evidence"]["hub"].as_array_mut().unwrap();
        let mut second = hub
            .iter()
            .find(|b| b["subject"] == "$KV.doc_forge.risk.demo.12")
            .unwrap()
            .clone();
        second["subject"] = json!("$KV.doc_forge.risk.Demo.12");
        hub.push(second);
        assert!(read(&cased).is_err());
        let parsed = read(&body).unwrap();
        assert_eq!(parsed.land.unwrap().inputs().len(), 2);
        let proof = parsed.tasks.unwrap().compile.unwrap();
        assert!(proof.targets(BTreeSet::new()).is_err());
        assert!(
            proof
                .targets(BTreeSet::from([(
                    "repository".into(),
                    "macos-arm64".into()
                )]))
                .is_err()
        );
        for pointer in ["/land/tip", "/land/members/1/merge"] {
            let mut bad = body.clone();
            *bad.pointer_mut(pointer).unwrap() = body["land"]["base"].clone();
            assert!(read(&bad).is_err());
        }
        let mut bad = body.clone();
        bad["land"]["members"].as_array_mut().unwrap().remove(0);
        assert!(read(&bad).is_err());
        bad["land"]["mode"] = json!("units");
        bad["land"]["gate"][0]["unit"] = json!("demo");
        let unit = read(&bad).unwrap().tasks.unwrap().compile.unwrap();
        assert!(unit.units());
        unit.targets(BTreeSet::from([("demo".into(), "linux-x86_64".into())]))
            .unwrap();
        let mut bad = body.clone();
        bad["land"]["gate"][0]["compiled"] = json!(4101);
        assert!(read(&bad).is_err());
        for subject in [
            "evt.builder.compiled",
            "$KV.doc_forge.risk.demo.12",
            "$KV.doc_rules.rules",
            "$KV.doc_builder.compile.20261231-120000-ab7606",
        ] {
            let mut bad = body.clone();
            bad["land"]["evidence"]["hub"]
                .as_array_mut()
                .unwrap()
                .retain(|b| b["subject"] != subject);
            assert!(read(&bad).is_err(), "{subject}");
        }
    }

    fn delivery(seq: u64, change: impl Fn(&mut Value)) -> Entry {
        let mut event: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/builder/evt.builder.compiled.v1.examples/ok/build-only.json"
        ))
        .unwrap();
        change(&mut event);
        Entry::read(&Message::from_value(event, Place::new(EVENTS, seq)).unwrap()).unwrap()
    }

    #[derive(Clone)]
    struct KvEntry {
        revs: Vec<(u64, Vec<u8>)>,
        deleted: bool,
    }

    struct FakeHub {
        evt_created: DateTime<Utc>,
        builder_created: DateTime<Utc>,
        first_seq: u64,
        last_seq: u64,
        deleted_seqs: BTreeSet<u64>,
        events: BTreeMap<u64, (String, Vec<u8>)>,
        rules: BTreeMap<u64, Vec<u8>>,
        kv: BTreeMap<String, KvEntry>,
    }

    impl FakeHub {
        fn new(evt_created: DateTime<Utc>, builder_created: DateTime<Utc>) -> Self {
            Self {
                evt_created,
                builder_created,
                first_seq: 1,
                last_seq: 0,
                deleted_seqs: BTreeSet::new(),
                events: BTreeMap::new(),
                rules: BTreeMap::new(),
                kv: BTreeMap::new(),
            }
        }

        fn put_evt(&mut self, seq: u64, subject: &str, value: &Value) {
            self.events.insert(
                seq,
                (subject.to_owned(), serde_json::to_vec(value).unwrap()),
            );
            self.last_seq = self.last_seq.max(seq);
        }

        fn put_kv(&mut self, subject: &str, rev: u64, value: &Value) {
            let entry = self
                .kv
                .entry(subject.to_owned())
                .or_insert_with(|| KvEntry {
                    revs: Vec::new(),
                    deleted: false,
                });
            entry.revs.push((rev, serde_json::to_vec(value).unwrap()));
            entry.deleted = false;
        }

        fn delete_kv(&mut self, subject: &str) {
            if let Some(entry) = self.kv.get_mut(subject) {
                entry.deleted = true;
            }
        }
    }

    impl CompileHub for FakeHub {
        async fn exact(&self, stream: &str, subject: &str, seq: u64) -> Result<Vec<u8>> {
            match stream {
                "KV_doc_rules" => {
                    ensure!(subject == flow::RULES, "wrong rules subject");
                    self.rules.get(&seq).cloned().context("missing rules")
                }
                EVENTS => {
                    ensure!(
                        seq >= self.first_seq
                            && seq <= self.last_seq
                            && !self.deleted_seqs.contains(&seq),
                        "event {seq} expired or deleted"
                    );
                    let (found, data) = self.events.get(&seq).context("missing event")?;
                    ensure!(found == subject, "wrong event subject");
                    Ok(data.clone())
                }
                _ => anyhow::bail!("unexpected exact stream {stream}"),
            }
        }

        async fn immutable_kv(
            &self,
            stream: &str,
            subject: &str,
            created: DateTime<Utc>,
            expected_rev: Option<u64>,
        ) -> Result<(u64, Vec<u8>)> {
            ensure!(
                stream == BUILDER_STREAM && created == self.builder_created,
                "wrong KV stream or created"
            );
            let entry = self
                .kv
                .get(subject)
                .context("missing immutable KV record")?;
            ensure!(!entry.deleted, "deleted immutable KV record");
            ensure!(
                entry.revs.len() == 1,
                "immutable KV record has multiple revisions"
            );
            let (rev, bytes) = &entry.revs[0];
            ensure!(
                expected_rev.is_none_or(|want| *rev == want),
                "unexpected immutable KV revision"
            );
            Ok((*rev, bytes.clone()))
        }

        async fn evt_info(&self, b: &Bound, min_retained: u64) -> Result<EvtCoverage> {
            ensure!(
                b.created == self.evt_created
                    && self.last_seq >= b.after
                    && self.first_seq > 0
                    && self.first_seq <= min_retained
                    && self.first_seq <= b.after.saturating_add(1),
                "EVT changed or lost coverage"
            );
            let deleted_in_range = self
                .deleted_seqs
                .range(self.first_seq..=self.last_seq)
                .count();
            Ok(EvtCoverage {
                first_seq: self.first_seq,
                last_seq: self.last_seq,
                intact: deleted_in_range == 0,
            })
        }

        async fn event_at(&self, seq: u64) -> Result<(String, Vec<u8>)> {
            ensure!(
                seq >= self.first_seq && seq <= self.last_seq && !self.deleted_seqs.contains(&seq),
                "deleted or missing EVT sequence {seq}"
            );
            Ok(self
                .events
                .get(&seq)
                .cloned()
                .unwrap_or_else(|| ("evt.other.noop".into(), b"{}".to_vec())))
        }

        async fn next_value(
            &self,
            b: &Bound,
            start: u64,
        ) -> Result<Option<(u64, String, Vec<u8>)>> {
            let start = start.max(self.first_seq);
            for (&seq, (subj, data)) in self.events.range(start..=self.last_seq) {
                if !self.deleted_seqs.contains(&seq) && subj == &b.subject {
                    return Ok(Some((seq, subj.clone(), data.clone())));
                }
            }
            Ok(None)
        }
    }

    struct MemIndex<'a> {
        hub: &'a FakeHub,
        saved: u64,
        gap: Option<u64>,
        rows: Vec<Entry>,
    }

    impl<'a> MemIndex<'a> {
        fn new(hub: &'a FakeHub) -> Self {
            Self {
                hub,
                saved: 0,
                gap: None,
                rows: Vec::new(),
            }
        }
    }

    impl CompileIndex for MemIndex<'_> {
        async fn extend_and_query(
            &mut self,
            b: &Bound,
            cited: &[Entry],
        ) -> Result<Option<(u64, Vec<Entry>)>> {
            let min_cited = cited.iter().map(|e| e.seq).min().unwrap_or(1);
            let info = self.hub.evt_info(b, min_cited).await?;
            if !info.intact {
                return Ok(None);
            }
            let gap = index::gap_after(self.saved, self.gap, info.first_seq);
            let mut after = self.saved.max(info.first_seq - 1);
            if after < b.after {
                let mut start = after + 1;
                while start <= b.after {
                    let Some((seq, subject, data)) = self.hub.next_value(b, start).await? else {
                        break;
                    };
                    if seq > b.after {
                        break;
                    }
                    let msg = Message::decode(&data, Place::new(EVENTS, seq))
                        .ok()
                        .context("invalid envelope")?;
                    ensure!(msg.env.kind == subject, "wrong subject");
                    let entry = Entry::read(&msg)?;
                    if !self.rows.iter().any(|r| r.seq == entry.seq) {
                        self.rows.push(entry);
                    }
                    start = seq + 1;
                }
                after = b.after;
            }
            self.saved = self.saved.max(after);
            self.gap = Some(gap);
            let rows = self
                .rows
                .iter()
                .filter(|e| {
                    e.seq <= b.after
                        && cited
                            .iter()
                            .any(|c| e.id == c.id || e.job == c.job || e.scope == c.scope)
                })
                .cloned()
                .collect();
            Ok(Some((gap, rows)))
        }

        fn by_identity(
            &mut self,
            id: &str,
            job: &str,
            _stream: &str,
            after: u64,
        ) -> Result<Vec<Entry>> {
            Ok(self
                .rows
                .iter()
                .filter(|e| e.seq <= after && (e.id == id || e.job == job))
                .cloned()
                .collect())
        }
    }

    fn parse_land(land: Value, doc_subject: &str) -> (Train, Compile, FakeHub) {
        let train: Train = serde_json::from_value(land.clone()).unwrap();
        let mut proof: Compile = serde_json::from_value(land).unwrap();
        proof.repo = "demo".into();
        proof.nightly = Some(false);
        let evt_created = bound(&train.evidence.hub, EVENT).unwrap().created;
        let builder_created = bound(&train.evidence.hub, doc_subject).unwrap().created;
        let mut hub = FakeHub::new(evt_created, builder_created);
        hub.rules.insert(
            32,
            serde_json::to_vec(&json!({
                "lander": {
                    "train_repositories": {"demo": true},
                    "group_proof": {"demo": "compile"}
                }
            }))
            .unwrap(),
        );
        (train, proof, hub)
    }

    fn base_fixture() -> (Train, Compile, FakeHub, Value, Value) {
        let (train, proof, mut hub) = parse_land(
            mark()["land"].take(),
            "$KV.doc_builder.compile.20261231-120000-ab7606",
        );
        let doc: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/builder/doc.builder.compile.v1.examples/ok/with-publish-bound.json"
        ))
        .unwrap();
        let receipt: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/builder/doc.builder.compile-receipt.v1.examples/ok/build-only.json"
        ))
        .unwrap();
        hub.put_evt(4001, EVENT, &doc["event"]);
        hub.last_seq = 4100;
        hub.put_kv("$KV.doc_builder.compile.20261231-120000-ab7606", 870, &doc);
        hub.put_kv(
            "$KV.doc_builder.compile-receipt.compiled-train-14",
            901,
            &receipt,
        );
        (train, proof, hub, doc, receipt)
    }

    async fn run_verify(
        proof: &Compile,
        train: &Train,
        hub: &FakeHub,
        idx: &mut MemIndex<'_>,
    ) -> Result<(BTreeSet<String>, Vec<Bound>)> {
        let cfg = config("").unwrap();
        let mut schemas = Contracts::built().unwrap();
        proof
            .verify_with(hub, idx, &cfg, train, &mut schemas, |_, _| Ok(()))
            .await
    }

    #[tokio::test]
    async fn fresh_index_past_aged_out_evt_prefix_passes_with_proved_receipt() {
        let (train, proof, mut hub, mut doc100, mut receipt100) = base_fixture();
        // Established hub whose earlier events aged out (first_seq = 7), fresh index.
        hub.first_seq = 7;
        let mut idx = MemIndex::new(&hub);
        let (ids, docs) = run_verify(&proof, &train, &hub, &mut idx).await.unwrap();
        assert_eq!(ids, BTreeSet::from(["compiled-train-14".to_owned()]));
        assert_eq!(idx.gap, Some(6));
        assert_eq!(docs.len(), 1);
        assert_eq!(
            docs[0].subject,
            "$KV.doc_builder.compile-receipt.compiled-train-14"
        );
        assert_eq!(docs[0].after, 901);

        // First ever compile at sequence 100 on a hub starting at sequence 7 also passes.
        let mut body = mark();
        body["land"]["gate"][0]["compiled"] = json!(100);
        for b in body["land"]["evidence"]["hub"].as_array_mut().unwrap() {
            if b["subject"] == EVENT {
                b["after"] = json!(105);
            }
        }
        let (train100, proof100, mut hub100) = parse_land(
            body["land"].take(),
            "$KV.doc_builder.compile.20261231-120000-ab7606",
        );
        hub100.first_seq = 7;
        hub100.last_seq = 105;
        doc100["publish_bound"]["after"] = json!(99);
        receipt100["seq"] = json!(100);
        hub100.put_evt(100, EVENT, &doc100["event"]);
        hub100.put_kv(
            "$KV.doc_builder.compile.20261231-120000-ab7606",
            870,
            &doc100,
        );
        hub100.put_kv(
            "$KV.doc_builder.compile-receipt.compiled-train-14",
            901,
            &receipt100,
        );
        let mut idx100 = MemIndex::new(&hub100);
        run_verify(&proof100, &train100, &hub100, &mut idx100)
            .await
            .unwrap();
        assert_eq!(idx100.gap, Some(6));
    }

    #[tokio::test]
    async fn expired_original_replay_and_unproved_or_missing_receipts_refuse() {
        // Contracts README scenario: expired pass at 5 (expired-original.json),
        // failure at 7, identical replay at 9; first_seq = 7, bound after = 10.
        let expired_receipt: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/builder/doc.builder.compile-receipt.v1.examples/ok/expired-original.json"
        ))
        .unwrap();
        let unproved_shape: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/builder/doc.builder.compile-receipt.v1.examples/ok/unproved-coverage-lost.json"
        ))
        .unwrap();
        let mut doc5: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/builder/doc.builder.compile.v1.examples/ok/with-publish-bound.json"
        ))
        .unwrap();
        doc5["request"]["body"]["id"] = json!("20261231-120000-aa0005");
        doc5["event"]["env"]["id"] = json!("compiled-train-14-pass-5");
        doc5["event"]["body"]["job"]["id"] = json!("20261231-120000-aa0005");
        doc5["publish_bound"]["after"] = json!(4);

        let mut fail7 = doc5["event"].clone();
        fail7["env"]["id"] = json!("compiled-train-14-fail-7");
        fail7["body"]["job"]["id"] = json!("20261231-120000-aa0007");
        fail7["body"]["status"] = json!("fail");

        let setup = |cited_seq: u64| {
            let mut body = mark();
            body["land"]["gate"][0]["compiled"] = json!(cited_seq);
            for b in body["land"]["evidence"]["hub"].as_array_mut().unwrap() {
                if b["subject"] == EVENT {
                    b["after"] = json!(10);
                } else if b["subject"] == "$KV.doc_builder.compile.20261231-120000-ab7606" {
                    b["subject"] = json!("$KV.doc_builder.compile.20261231-120000-aa0005");
                    b["after"] = json!(865);
                }
            }
            let (train, proof, mut hub) = parse_land(
                body["land"].take(),
                "$KV.doc_builder.compile.20261231-120000-aa0005",
            );
            hub.first_seq = 7;
            hub.put_evt(7, EVENT, &fail7);
            hub.put_evt(9, EVENT, &doc5["event"]);
            hub.last_seq = 10;
            hub.put_kv("$KV.doc_builder.compile.20261231-120000-aa0005", 865, &doc5);
            (train, proof, hub)
        };

        // 1. Citing replay at 9 with proved receipt fixing original at 5 refuses.
        let (train, proof, mut hub) = setup(9);
        hub.put_kv(
            "$KV.doc_builder.compile-receipt.compiled-train-14-pass-5",
            866,
            &expired_receipt,
        );
        let mut idx = MemIndex::new(&hub);
        assert!(
            run_verify(&proof, &train, &hub, &mut idx)
                .await
                .unwrap_err()
                .to_string()
                .contains("differs from cited place 9")
        );

        // 2. Citing replay at 9 with absent receipt refuses.
        let (train, proof, hub) = setup(9);
        let mut idx = MemIndex::new(&hub);
        assert!(run_verify(&proof, &train, &hub, &mut idx).await.is_err());

        // 3. Citing replay at 9 with matching unproved receipt refuses.
        let (train, proof, mut hub) = setup(9);
        let unproved = json!({
            "status": "unproved",
            "job_id": "20261231-120000-aa0005",
            "event_id": "compiled-train-14-pass-5",
            "host": "lab1",
            "compile_rev": 865,
            "reason": unproved_shape["reason"]
        });
        hub.put_kv(
            "$KV.doc_builder.compile-receipt.compiled-train-14-pass-5",
            866,
            &unproved,
        );
        let mut idx = MemIndex::new(&hub);
        assert!(
            run_verify(&proof, &train, &hub, &mut idx)
                .await
                .unwrap_err()
                .to_string()
                .contains("unproved compile receipt")
        );

        // 4. Citing 5 refuses (expired; and even if retained, 7 supersedes it).
        let (train, proof, mut hub) = setup(5);
        hub.put_kv(
            "$KV.doc_builder.compile-receipt.compiled-train-14-pass-5",
            866,
            &expired_receipt,
        );
        let mut idx = MemIndex::new(&hub);
        assert!(run_verify(&proof, &train, &hub, &mut idx).await.is_err());
        hub.first_seq = 1;
        hub.put_evt(5, EVENT, &doc5["event"]);
        let mut idx = MemIndex::new(&hub);
        assert!(
            run_verify(&proof, &train, &hub, &mut idx)
                .await
                .unwrap_err()
                .to_string()
                .contains("superseded compilation")
        );
    }

    #[tokio::test]
    async fn legacy_doc_without_publish_bound_and_reader_bad_receipts_refuse() {
        // Legacy doc.builder.compile.v1 without publish_bound cannot prove a compile gate.
        let (train, proof, mut hub, _, _) = base_fixture();
        let legacy: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/builder/doc.builder.compile.v1.examples/ok/build-only.json"
        ))
        .unwrap();
        hub.kv
            .remove("$KV.doc_builder.compile.20261231-120000-ab7606");
        hub.put_kv(
            "$KV.doc_builder.compile.20261231-120000-ab7606",
            870,
            &legacy,
        );
        let mut idx = MemIndex::new(&hub);
        assert!(
            run_verify(&proof, &train, &hub, &mut idx)
                .await
                .unwrap_err()
                .to_string()
                .contains("missing compile publish_bound")
        );

        // Every reader-bad receipt example refuses.
        for (name, text) in [
            (
                "recreated-evt-stream",
                include_str!(
                    "../../../../../contracts/builder/doc.builder.compile-receipt.v1.examples/reader-bad/recreated-evt-stream.json"
                ),
            ),
            (
                "seq-not-after-publish-bound",
                include_str!(
                    "../../../../../contracts/builder/doc.builder.compile-receipt.v1.examples/reader-bad/seq-not-after-publish-bound.json"
                ),
            ),
            (
                "wrong-compile-rev",
                include_str!(
                    "../../../../../contracts/builder/doc.builder.compile-receipt.v1.examples/reader-bad/wrong-compile-rev.json"
                ),
            ),
            (
                "wrong-host",
                include_str!(
                    "../../../../../contracts/builder/doc.builder.compile-receipt.v1.examples/reader-bad/wrong-host.json"
                ),
            ),
        ] {
            let (_, _, mut hub, doc, _) = base_fixture();
            let bad: Value = serde_json::from_str(text).unwrap();
            let bad_seq = bad["seq"].as_u64().unwrap();
            if bad_seq != 4001 {
                // Keep cited seq aligned with receipt seq for seq-not-after-publish-bound so
                // the publish_bound check itself is exercised.
                hub.put_evt(bad_seq, EVENT, &doc["event"]);
            }
            hub.kv
                .remove("$KV.doc_builder.compile-receipt.compiled-train-14");
            hub.put_kv(
                "$KV.doc_builder.compile-receipt.compiled-train-14",
                901,
                &bad,
            );
            let mut body = mark();
            if name == "seq-not-after-publish-bound" {
                body["land"]["gate"][0]["compiled"] = json!(bad_seq);
            }
            let land = body["land"].take();
            let t: Train = serde_json::from_value(land.clone()).unwrap();
            let mut p: Compile = serde_json::from_value(land).unwrap();
            p.repo = "demo".into();
            p.nightly = Some(false);
            let mut idx = MemIndex::new(&hub);
            assert!(run_verify(&p, &t, &hub, &mut idx).await.is_err(), "{name}");
        }

        // Deleted or overwritten receipt refuses.
        let (train, proof, mut hub, _, receipt) = base_fixture();
        hub.delete_kv("$KV.doc_builder.compile-receipt.compiled-train-14");
        let mut idx = MemIndex::new(&hub);
        assert!(run_verify(&proof, &train, &hub, &mut idx).await.is_err());

        let (train, proof, mut hub, _, _) = base_fixture();
        hub.put_kv(
            "$KV.doc_builder.compile-receipt.compiled-train-14",
            902,
            &receipt,
        );
        let mut idx = MemIndex::new(&hub);
        assert!(run_verify(&proof, &train, &hub, &mut idx).await.is_err());
    }

    fn older_fail_fixture(doc: &Value, evt_created: DateTime<Utc>) -> (Value, Value) {
        let mut older_doc = doc.clone();
        older_doc["request"]["body"]["id"] = json!("20261231-120000-aa0001");
        older_doc["event"]["env"]["id"] = json!("compiled-train-14-old");
        older_doc["event"]["body"]["job"]["id"] = json!("20261231-120000-aa0001");
        older_doc["event"]["body"]["status"] = json!("fail");
        older_doc["event"]["body"]["reason"] = json!("build failed");
        older_doc["event"]["body"]
            .as_object_mut()
            .unwrap()
            .remove("proof");
        older_doc["publish_bound"]["after"] = json!(100);
        let older_receipt = json!({
            "status": "proved",
            "job_id": "20261231-120000-aa0001",
            "event_id": "compiled-train-14-old",
            "host": "lab1",
            "compile_rev": 800,
            "evt_created": evt_created.to_rfc3339_opts(chrono::SecondsFormat::Nanos, true),
            "seq": 150
        });
        (older_doc, older_receipt)
    }

    #[tokio::test]
    async fn replays_and_interior_deletions_follow_interval_rules() {
        // Exact identical replay of cited pass in (C, bound.after] passes.
        let (train, proof, mut hub, doc, _) = base_fixture();
        hub.put_evt(4050, EVENT, &doc["event"]);
        let mut idx = MemIndex::new(&hub);
        run_verify(&proof, &train, &hub, &mut idx).await.unwrap();

        // Conflicting event under same event_id or job_id in (C, bound.after] refuses.
        for (pointer, value) in [
            ("/env/id", "other"),
            ("/body/job/id", "20261231-120000-ab7607"),
            ("/body/status", "fail"),
        ] {
            let (_, _, mut hub, doc, _) = base_fixture();
            let mut conflict = doc["event"].clone();
            *conflict.pointer_mut(pointer).unwrap() = json!(value);
            hub.put_evt(4050, EVENT, &conflict);
            let mut idx = MemIndex::new(&hub);
            assert!(
                run_verify(&proof, &train, &hub, &mut idx)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("conflicting compile publications"),
                "{pointer}"
            );
        }

        // Any retained event in [first_seq, C) sharing event_id or job_id refuses,
        // even if identical and even with a proved receipt claiming C.
        let (train, proof, mut hub, doc, _) = base_fixture();
        hub.put_evt(3990, EVENT, &doc["event"]);
        let mut idx = MemIndex::new(&hub);
        assert!(
            run_verify(&proof, &train, &hub, &mut idx)
                .await
                .unwrap_err()
                .to_string()
                .contains("is not its first publication")
        );

        // A later compilation on the same pair supersedes unless proved to be an
        // exact replay of an event originally published strictly before C.
        let (train, proof, mut hub, doc, _) = base_fixture();
        let (older_doc, older_receipt) = older_fail_fixture(&doc, hub.evt_created);
        hub.put_evt(4050, EVENT, &older_doc["event"]);
        // Without a receipt, 4050 supersedes 4001.
        let mut idx = MemIndex::new(&hub);
        assert!(
            run_verify(&proof, &train, &hub, &mut idx)
                .await
                .unwrap_err()
                .to_string()
                .contains("superseded compilation")
        );
        // With an immutable proved receipt fixing original at 150 < 4001 and
        // matching immutable compile doc, the replay at 4050 is allowed and both
        // its receipt and doc are returned for locked rechecking.
        hub.put_kv(
            "$KV.doc_builder.compile.20261231-120000-aa0001",
            800,
            &older_doc,
        );
        hub.put_kv(
            "$KV.doc_builder.compile-receipt.compiled-train-14-old",
            801,
            &older_receipt,
        );
        let mut idx = MemIndex::new(&hub);
        let (_, docs) = run_verify(&proof, &train, &hub, &mut idx).await.unwrap();
        let subjects: BTreeSet<_> = docs.iter().map(|b| b.subject.as_str()).collect();
        assert!(subjects.contains("$KV.doc_builder.compile-receipt.compiled-train-14"));
        assert!(subjects.contains("$KV.doc_builder.compile-receipt.compiled-train-14-old"));
        assert!(subjects.contains("$KV.doc_builder.compile.20261231-120000-aa0001"));

        // Interior deletion strictly before C does not refuse; interior deletion
        // inside [C, bound.after] refuses.
        let (train, proof, mut hub, _, _) = base_fixture();
        hub.deleted_seqs.insert(50);
        let mut idx = MemIndex::new(&hub);
        run_verify(&proof, &train, &hub, &mut idx).await.unwrap();

        hub.deleted_seqs.insert(4050);
        let mut idx = MemIndex::new(&hub);
        assert!(run_verify(&proof, &train, &hub, &mut idx).await.is_err());

        // Different repo/head/unit/platform/arch at 4050 does not supersede.
        for (key, value) in [
            ("repo", "other"),
            ("head", "other"),
            ("unit", "other"),
            ("platform", "macos"),
            ("arch", "aarch64"),
        ] {
            let (_, _, mut hub, doc, _) = base_fixture();
            let mut unrelated = doc["event"].clone();
            unrelated["env"]["id"] = json!("compiled-unrelated");
            unrelated["body"]["job"]["id"] = json!("20261231-120000-ab7607");
            unrelated["body"]["job"][key] = json!(value);
            hub.put_evt(4050, EVENT, &unrelated);
            let mut idx = MemIndex::new(&hub);
            run_verify(&proof, &train, &hub, &mut idx).await.unwrap();
        }
        // Case-insensitive repo match on the same pair DOES supersede.
        let (train, proof, mut hub, doc, _) = base_fixture();
        let mut cased = doc["event"].clone();
        cased["env"]["id"] = json!("compiled-cased");
        cased["body"]["job"]["id"] = json!("20261231-120000-ab7607");
        cased["body"]["job"]["repo"] = json!("Demo");
        hub.put_evt(4050, EVENT, &cased);
        let mut idx = MemIndex::new(&hub);
        assert!(
            run_verify(&proof, &train, &hub, &mut idx)
                .await
                .unwrap_err()
                .to_string()
                .contains("superseded compilation")
        );
        // Ensure delivery helper stays exercised for scope digest coverage.
        assert_eq!(delivery(5, |_| {}).seq, 5);
    }

    #[tokio::test]
    async fn legacy_index_without_gap_tracking_falls_back_to_direct_evt_scan() {
        // Legacy coverage row (saved = 2000, gap = None) with first_seq = 7 and
        // cited C = 4001: index::gap_after returns gap = 2000 >= first_seq (7),
        // even though 2000 < min_cited (4001). Because continuous coverage of
        // [7, 2000] is unproved, verify_with must fall back to scan_direct so a
        // retained event at seq 500 (absent from the unverified index) is found.
        let (train, proof, mut hub, doc, _) = base_fixture();
        hub.first_seq = 7;
        hub.put_evt(500, EVENT, &doc["event"]);
        let mut legacy = MemIndex::new(&hub);
        legacy.saved = 2000;
        assert!(
            run_verify(&proof, &train, &hub, &mut legacy)
                .await
                .unwrap_err()
                .to_string()
                .contains("is not its first publication")
        );

        // Without an earlier duplicate in [first_seq, saved], the direct scan passes.
        hub.events.remove(&500);
        let mut legacy = MemIndex::new(&hub);
        legacy.saved = 2000;
        run_verify(&proof, &train, &hub, &mut legacy).await.unwrap();

        // A conflicting retained event at seq 500 for an older job replayed at 4050
        // (absent from the unverified index) must also be caught via scan_direct.
        let (older_doc, older_receipt) = older_fail_fixture(&doc, hub.evt_created);
        hub.put_kv(
            "$KV.doc_builder.compile.20261231-120000-aa0001",
            800,
            &older_doc,
        );
        hub.put_kv(
            "$KV.doc_builder.compile-receipt.compiled-train-14-old",
            801,
            &older_receipt,
        );
        let mut conflict500 = older_doc["event"].clone();
        conflict500["body"]["reason"] = json!("different failure");
        hub.put_evt(500, EVENT, &conflict500);
        hub.put_evt(4050, EVENT, &older_doc["event"]);
        let mut legacy = MemIndex::new(&hub);
        legacy.saved = 2000;
        assert!(
            run_verify(&proof, &train, &hub, &mut legacy)
                .await
                .unwrap_err()
                .to_string()
                .contains("superseded compilation")
        );
    }

    #[test]
    fn manifest_declares_v8_compile_contracts_loaded_by_id() {
        let manifest: toml::Table = include_str!("../../../unit.toml").parse().unwrap();
        let consumes: BTreeSet<&str> = manifest["consumes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let schemas = Contracts::built().unwrap();
        for id in [
            "landing-attempt.v8",
            "doc.rules.v2",
            "doc.builder.compile.v1",
            "doc.builder.compile-receipt.v1",
            super::super::plan::BUILD,
        ] {
            assert!(consumes.contains(id), "unit.toml omits {id}");
            assert!(schemas.schema(id).is_some(), "built contracts omit {id}");
        }
    }

    #[test]
    fn a_later_revision_can_retain_the_same_job_only_for_this_train() {
        let land = mark()["land"].take();
        let train: Train = serde_json::from_value(land.clone()).unwrap();
        let proof: Compile = serde_json::from_value(land).unwrap();
        let doc: Value = serde_json::from_str(include_str!(
            "../../../../../contracts/builder/doc.builder.compile.v1.examples/ok/build-only.json"
        ))
        .unwrap();
        let check =
            |doc: &Value, rev| proof.gate[0].matches("demo", &train, rev, &doc["event"], doc);
        check(&doc, 31).unwrap();
        check(&doc, 32).unwrap();
        assert!(check(&doc, 30).is_err());
        for (field, value) in [
            ("head", json!(train.members[0].merge)),
            ("tree", json!(train.tip)),
            ("base_sha", json!(train.tip)),
            ("issue", json!(12)),
            ("unit", json!("other")),
            ("arch", json!("aarch64")),
            ("reused", json!(true)),
        ] {
            let mut bad = doc.clone();
            bad["event"]["body"]["job"][field] = value.clone();
            bad["request"]["body"][field] = value;
            assert!(check(&bad, 32).is_err(), "{field}");
        }
        for pointer in [
            "/request/env/sender",
            "/event/env/sender",
            "/event/env/about/issue",
            "/request/body/tree",
            "/event/body/status",
        ] {
            let mut bad = doc.clone();
            *bad.pointer_mut(pointer).unwrap() = json!("other");
            assert!(check(&bad, 32).is_err(), "{pointer}");
        }
    }

    #[test]
    fn compile_needs_train_membership_and_effective_rules() {
        let defaults = config("train_repositories=['demo']\ngroup_proof.demo='compile'").unwrap();
        let empty = config("").unwrap();
        Compile::rules(&defaults, "demo", &json!({})).unwrap();
        assert!(Compile::rules(&empty, "demo", &json!({})).is_err());
        Compile::rules(&empty, "demo", &json!({"lander":{"group_proof":{"demo":"compile"},"train_repositories":{"demo":true}}})).unwrap();
        for rules in [
            json!({"lander":{"group_proof":{"demo":"full"}}}),
            json!({"lander":{"train_repositories":{"demo":false}}}),
            json!({"lander":{"group_proof":{"Demo":"compile"}}}),
            json!({"flow":[{"steps":{"land":{}}}]}),
        ] {
            assert!(Compile::rules(&defaults, "demo", &rules).is_err());
        }
    }
}
