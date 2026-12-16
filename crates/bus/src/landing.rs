//! Non-consuming landing wakeups. Ephemeral pulls work through role accounts'
//! imports, including where a KV push watch would deliver to the hub's inbox.
use super::*;

impl Bus {
    /// Live per-PR intent keys under this repository's landing fence.
    pub async fn landing_prs(&self, repo: &str) -> Result<Vec<u64>> {
        hgl_ai_proto::build::check_repo(repo)
            .map_err(|_| nats("listing landing intents", "invalid repository"))?;
        let store = self.store(&self.state, KV_STATE).await?;
        let prefix = format!("landing.{repo}.");
        let keys = kv_read::filtered_keys(self, store, &format!("{prefix}*"), |_| true).await?;
        Ok(keys
            .into_iter()
            .filter_map(|k| k.strip_prefix(&prefix)?.parse().ok())
            .collect())
    }

    /// Roll up the observed inactive ask and expire the purge marker too.
    /// LastPerSubject would otherwise deliver it on every subsequent round.
    pub async fn retire_landing_record(&self, key: &str, revision: u64) -> Result<()> {
        if !key.starts_with(hgl_ai_proto::LANDER_ASK_PREFIX) || revision == 0 {
            return Err(nats("retiring lander record", "expected an ask revision"));
        }
        let store = self.store(&self.state, KV_STATE).await?;
        self.guarded(&self.kv_subject(KV_STATE, key), async {
            store
                .purge_expect_revision_with_ttl(key, revision, Duration::from_secs(1))
                .await
                .map_err(|e| match e.kind() {
                    kv::UpdateErrorKind::WrongLastRevision => BusError::Conflict {
                        key: key.to_owned(),
                        expected: revision,
                    },
                    _ => nats("retiring lander record", e),
                })
        })
        .await
    }

    /// Subscribe before taking the snapshot. These are hints only, never evidence.
    pub async fn landing_changes(
        &self,
        inboxes: &[Seat],
    ) -> Result<impl futures::Stream<Item = Result<()>> + use<>> {
        let notes = self
            .js
            .get_stream(STREAM_NOTES)
            .await
            .map_err(|e| missing(STREAM_NOTES, e))?;
        let state = self.store(&self.state, KV_STATE).await?;
        let verdicts = self.store(&self.verdicts, KV_VERDICTS).await?;
        let mut subjects: Vec<_> = inboxes.iter().map(Seat::subject).collect();
        subjects.push(Seat::new("operator").expect("operator").subject());
        subjects.push(Seat::new("lander").expect("lander").owner_subject());
        subjects.push(Seat::broadcast().subject());
        subjects.sort();
        subjects.dedup();
        let mut streams = Vec::new();
        for (stream, filters) in [
            (&notes, subjects),
            (&state.stream, vec![format!("{}main", state.prefix)]),
            (&verdicts.stream, vec![format!("{}>", verdicts.prefix)]),
        ] {
            let consumer = reader::open(
                stream,
                pull::Config {
                    filter_subjects: filters,
                    deliver_policy: DeliverPolicy::New,
                    ack_policy: AckPolicy::None,
                    headers_only: true,
                    inactive_threshold: Duration::from_secs(120),
                    memory_storage: true,
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| nats("opening landing watch", e))?;
            streams.push(
                consumer
                    .stream()
                    .max_messages_per_batch(64)
                    .heartbeat(Duration::from_secs(5))
                    .expires(Duration::from_secs(20))
                    .messages()
                    .await
                    .map_err(|e| nats("watching landing inputs", e))?,
            );
        }
        Ok(futures::stream::select_all(streams).map(|m| {
            m.map(|_| ())
                .map_err(|e| nats("watching landing inputs", e))
        }))
    }

    /// Read the last service record for each ask in one bounded pass. The writer
    /// re-reads its individual key and uses CAS before acting.
    pub async fn landing_records(&self) -> Result<Vec<(String, u64, Vec<u8>)>> {
        let store = self.store(&self.state, KV_STATE).await?;
        let mut records = Vec::new();
        kv_read::read(
            self,
            store,
            &format!("{}>", hgl_ai_proto::LANDER_ASK_PREFIX),
            DeliverPolicy::LastPerSubject,
            false,
            |msg| {
                if kv_read::is_put(msg.headers.as_ref()) {
                    let key = msg
                        .subject
                        .strip_prefix(&store.prefix)
                        .ok_or_else(|| nats("reading lander records", "unexpected subject"))?;
                    let revision = msg
                        .info()
                        .map_err(|e| nats("reading lander revision", e))?
                        .stream_sequence;
                    records.push((key.to_owned(), revision, msg.payload.to_vec()));
                }
                Ok(())
            },
        )
        .await?;
        Ok(records)
    }
}
