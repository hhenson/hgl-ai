use super::*;

const ADMISSION_WRITE: &str = "lock.dispatch.commit";
const ADMISSION_WAIT: Duration = Duration::from_secs(3);
const ASSIGNMENT_FENCE: &str = "assignment-fence/";

/// A single use predecessor in the bucket being changed. A dispatcher
/// closes both buckets before trusting its final capacity and end reads.
pub(super) struct AdmissionCommit {
    bucket: &'static str,
    sequence: u64,
    id: String,
}

impl AdmissionCommit {
    pub(super) async fn write(self, bus: &Bus, key: &str, value: &[u8]) -> Result<u64> {
        let write = if value.is_empty() {
            fence::KvWrite::Purge { marker_ttl: None }
        } else {
            fence::KvWrite::Put(value)
        };
        #[cfg(feature = "integration-tests")]
        bus.before_write(&format!("commit:{key}")).await;
        bus.publish_fenced_kv(
            self.bucket,
            key,
            write,
            fence::FenceCondition::Stream {
                stream: self.bucket,
                token: self.sequence,
                incarnation: None,
                expected_last_msg_id: Some(&self.id),
            },
            None,
        )
        .await
    }
}

#[derive(Clone, Copy)]
pub(super) enum NoteFence<'a> {
    Subject(u64),
    Stream(&'a NotePosition),
}

/// A single authorized position immediately following a unique broker marker.
pub struct NotePosition {
    pub stream_created: String,
    pub after: u64,
    pub(super) marker_id: String,
}

/// Retained Notes from one broker snapshot. At a fixed stream identity
/// and tail, a deletion between the endpoints decreases the message count.
#[derive(Debug, PartialEq, Eq)]
pub struct NotesRetention {
    pub stream: String,
    pub first: u64,
    pub last: u64,
    pub messages: u64,
}

fn shadow_inbox_ready(
    filter_subjects: &[String],
    max_ack_pending: i64,
    shadow_start: Option<u64>,
    controller: &Seat,
) -> bool {
    max_ack_pending == 1
        && filter_subjects.contains(&controller.subject())
        && filter_subjects.contains(&controller.owner_subject())
        && filter_subjects.contains(&controller.builder_subject())
        && filter_subjects.contains(&controller.build_recovery_subject())
        && shadow_start.is_some()
}

impl InboxInfo {
    /// Whether this durable meets the same readiness checks as [`Bus::shadow_inbox`].
    pub fn shadow_ready(&self, controller: &Seat) -> bool {
        shadow_inbox_ready(
            &self.filter_subjects,
            self.max_ack_pending,
            self.shadow_start,
            controller,
        )
    }
}

impl Bus {
    /// The durable inbox's contiguous acknowledgement floor and the broker's last
    /// acknowledgement time. Reading this never opens an inbox or spends a delivery.
    pub async fn inbox_ack(
        &self,
        seat: &Seat,
    ) -> Result<(u64, Option<chrono::DateTime<chrono::Utc>>)> {
        let (_, info) = self.inbox_consumer(seat).await?;
        let Some(info) = info else {
            return Ok((0, None));
        };
        let floor = info.ack_floor;
        let at = floor
            .last_active
            .and_then(|t| chrono::DateTime::from_timestamp(t.unix_timestamp(), t.nanosecond()));
        Ok((floor.stream_sequence, at))
    }

    /// A retained note at one exact sequence, signed by a configured user key.
    pub async fn signed_note(&self, seq: u64, trusted: &[String]) -> Result<Option<Note>> {
        let stream = self
            .js
            .get_stream_no_info(STREAM_NOTES)
            .await
            .map_err(|e| nats("opening the notes stream", e))?;
        let Some(stored) = self.stream_raw(STREAM_NOTES, &stream, seq, None).await? else {
            return Ok(None);
        };
        if !trusted.iter().any(|key| {
            note_auth::signed_by(
                key,
                &stored.headers,
                &stored.payload,
                stored.time.unix_timestamp(),
            )
        }) {
            return Ok(None);
        }
        Ok(parse_note(stored.subject.as_str(), &stored.payload, self.coord_seat()).ok())
    }

    /// Validate and publish a note to its subject ([`Note::subject`]) with its message id,
    /// and wait for the hub's acknowledgement.
    pub async fn send(&self, note: &Note) -> Result<SendReceipt> {
        self.send_with_id(note, &note.msg_id()).await
    }

    /// Send a note keyed by its source event when the note contents alone are not unique.
    pub async fn send_with_id(&self, note: &Note, msg_id: &str) -> Result<SendReceipt> {
        self.publish_note(note, msg_id, None, None).await
    }

    /// Establish the predecessor before the caller commits its reservation. A
    /// stalled publisher cannot recreate this marker after losing its lease.
    pub async fn reserve_note_position(&self) -> Result<NotePosition> {
        self.reserve_position("sequence-fence/").await
    }

    /// Reserve before the final capacity and end reads. An overlapping KV writer
    /// either holds the lease here, has finished (visible to those reads), or
    /// must invalidate this predecessor before it can commit. The broker checks
    /// the predecessor even if a sequence publisher stalls after those reads.
    pub async fn reserve_assignment_position(&self) -> Result<NotePosition> {
        #[cfg(feature = "integration-tests")]
        self.before_write(ASSIGNMENT_FENCE).await;
        let position = self.reserve_position(ASSIGNMENT_FENCE).await?;
        // Even if the writer lost its lease or its reply, its KV request
        // cannot arrive after these markers and still satisfy the broker.
        self.commit_position(KV_ENDED).await?;
        self.commit_position(KV_STATE).await?;
        if self.lock_get(ADMISSION_WRITE).await?.is_some() {
            return Err(BusError::Nats("admission state is changing".into()));
        }
        Ok(position)
    }

    async fn commit_position(&self, bucket: &'static str) -> Result<AdmissionCommit> {
        let subject = self.kv_subject(bucket, "_dispatch.commit");
        let id = lease_token();
        let marker = Publish::build()
            .message_id(&id)
            .header("KV-Operation", "PURGE")
            .header("Nats-Rollup", "sub");
        let sequence = self
            .guarded(&subject, async {
                self.js
                    .send_publish(subject.clone(), marker)
                    .await
                    .map_err(|e| publish_error(&subject, e))?
                    .await
                    .map(|ack| ack.sequence)
                    .map_err(|e| publish_error(&subject, e))
            })
            .await?;
        Ok(AdmissionCommit {
            bucket,
            sequence,
            id,
        })
    }

    /// True on lease removal, false on acquisition or refresh. Role-account
    /// imports need pulls, but older single-account grants only allow push.
    async fn admission_changes(&self) -> Result<futures::stream::BoxStream<'static, Result<bool>>> {
        const WHAT: &str = "watching admission lease";
        let store = self.store(&self.locks, KV_LOCKS).await?;
        if self.uses_local_nkey_api() {
            let changes = store
                .watch(ADMISSION_WRITE)
                .await
                .map_err(|e| nats(WHAT, e))?;
            return Ok(changes
                .map(|change| {
                    change
                        .map(|e| e.operation != kv::Operation::Put)
                        .map_err(|e| nats(WHAT, e))
                })
                .boxed());
        }
        let consumer = reader::open(
            &store.stream,
            pull::Config {
                filter_subject: format!("{}{ADMISSION_WRITE}", store.prefix),
                deliver_policy: DeliverPolicy::New,
                ack_policy: AckPolicy::None,
                headers_only: true,
                inactive_threshold: READER_IDLE,
                memory_storage: true,
                ..Default::default()
            },
        )
        .await
        .map_err(|e| nats(WHAT, e))?;
        let changes = consumer
            .batch()
            .max_messages(READ_BATCH)
            .expires(ADMISSION_WAIT)
            .messages()
            .await
            .map_err(|e| nats(WHAT, e))?;
        Ok(changes
            .map(|change| {
                change
                    .map(|m| !kv_read::is_put(m.headers.as_ref()))
                    .map_err(|e| nats(WHAT, e))
            })
            .boxed())
    }

    async fn admission_lease(&self) -> Result<Lease> {
        let acquire = || Box::pin(self.lock_acquire(ADMISSION_WRITE, "admission"));
        match acquire().await {
            Err(BusError::Held { .. }) => {}
            other => return other,
        }

        // Subscribe before trying again so a release during setup cannot
        // strand us. Refreshes do not free the lease. Bound the whole wait
        // in case a holder disappears without writing a release marker.
        #[cfg(feature = "integration-tests")]
        self.before_write("admission:subscribe").await;
        let mut releases = self
            .admission_changes()
            .await?
            .filter(|change| futures::future::ready(!matches!(change, Ok(false))));
        let deadline = tokio::time::Instant::now() + ADMISSION_WAIT;
        loop {
            let held = match acquire().await {
                Err(e @ BusError::Held { .. }) => e,
                other => return other,
            };
            #[cfg(feature = "integration-tests")]
            self.before_write("admission:waiting").await;
            if tokio::time::Instant::now() >= deadline {
                return Err(held);
            }
            let Ok(Some(release)) = tokio::time::timeout_at(deadline, releases.next()).await else {
                return Err(held);
            };
            release?;
        }
    }

    pub(super) async fn admission_write<T, F: Future<Output = Result<T>>>(
        &self,
        bucket: &'static str,
        mut write: impl FnMut(AdmissionCommit) -> F,
    ) -> Result<T> {
        let mut lease = Box::pin(self.admission_lease()).await?;
        let result = async {
            for _ in 0..APPEND_ATTEMPTS {
                // Reserve before checking the lease and invalidating the
                // notes position. Losing either predecessor forces a fresh
                // read, including the original KV precondition.
                let commit = self.commit_position(bucket).await?;
                lease.refresh().await?;
                self.invalidate_assignment().await?;
                match write(commit).await {
                    Err(BusError::Fenced { .. }) => continue,
                    other => return other,
                }
            }
            Err(BusError::Conflict {
                key: bucket.into(),
                expected: 0,
            })
        }
        .await;
        lease.release().await?;
        result
    }

    async fn invalidate_assignment(&self) -> Result<()> {
        let stream = self
            .js
            .get_stream(STREAM_NOTES)
            .await
            .map_err(|e| missing(STREAM_NOTES, e))?;
        let tail = stream.cached_info().state.last_sequence;
        if tail != 0
            && self
                .stream_raw(STREAM_NOTES, &stream, tail, None)
                .await?
                .is_none_or(|m| {
                    m.headers
                        .get(async_nats::header::NATS_MESSAGE_ID)
                        .is_some_and(|id| id.as_str().starts_with(ASSIGNMENT_FENCE))
                })
        {
            self.reserve_note_position().await?;
        }
        Ok(())
    }

    async fn reserve_position(&self, prefix: &str) -> Result<NotePosition> {
        let subject = format!("{SUBJECT_PREFIX}._fence");
        let marker_id = format!("{prefix}{}", lease_token());
        let ack = self
            .js
            .send_publish(subject.clone(), Publish::build().message_id(&marker_id))
            .await
            .map_err(|e| publish_error(&subject, e))?
            .await
            .map_err(|e| publish_error(&subject, e))?;
        let (stream_created, _) = self.notes_tail().await?;
        Ok(NotePosition {
            stream_created,
            after: ack.sequence,
            marker_id,
        })
    }

    /// Broker-enforced single position for a publish, including a delayed request.
    pub async fn send_with_id_after(
        &self,
        note: &Note,
        msg_id: &str,
        position: &NotePosition,
    ) -> Result<SendReceipt> {
        self.publish_note(note, msg_id, Some(NoteFence::Stream(position)), None)
            .await
    }

    /// Stream creation time (nanoseconds) and tail from the same broker snapshot.
    /// Expiry preserves the sequence, but recreating HGL_NOTES can reuse it.
    pub async fn notes_tail(&self) -> Result<(String, u64)> {
        let (created, _, last) = self.notes_window().await?;
        Ok((created, last))
    }

    /// Stream identity and retained sequence bounds for incremental readers.
    pub async fn notes_window(&self) -> Result<(String, u64, u64)> {
        let notes = self.notes_retention().await?;
        Ok((notes.stream, notes.first, notes.last))
    }

    /// Detect selective removal as well as prefix expiry and new messages.
    pub async fn notes_retention(&self) -> Result<NotesRetention> {
        let stream = self
            .js
            .get_stream(STREAM_NOTES)
            .await
            .map_err(|e| missing(STREAM_NOTES, e))?;
        let info = stream.cached_info();
        Ok(NotesRetention {
            stream: info.created.unix_timestamp_nanos().to_string(),
            first: info.state.first_sequence,
            last: info.state.last_sequence,
            messages: info.state.messages,
        })
    }

    /// Close the position for a possibly in-flight send before deciding whether it
    /// committed. Only an idle stream needs a marker. Its leading underscore makes
    /// it impossible for this subject to be a seat or broadcast inbox.
    /// Only return negative evidence for the stream that authorized the send.
    pub async fn close_note_position(
        &self,
        created: Option<&str>,
        after: u64,
        recipient: &Seat,
        msg_id: &str,
    ) -> Result<Option<bool>> {
        let (stream, tail) = self.notes_tail().await?;
        if tail < after {
            return Ok(None);
        }
        if tail == after {
            let subject = format!("{SUBJECT_PREFIX}._fence");
            let ack = self
                .js
                .publish(subject.clone(), bytes::Bytes::new())
                .await
                .map_err(|e| publish_error(&subject, e))?
                .await
                .map_err(|e| publish_error(&subject, e))?;
            if ack.sequence <= after {
                return Ok(None);
            }
        }
        let seq = after
            .checked_add(1)
            .ok_or_else(|| nats("closing note position", "invalid tail"))?;
        let found = self.note_id_at(seq, recipient, msg_id).await?;
        // A positive match identifies even a legacy reservation. Only an
        // unrelated occupant needs proof that this is the original stream.
        if found != Some(false) {
            return Ok(found);
        }
        // Bracket the raw lookup: the stream can change even after the marker.
        if created != Some(stream.as_str()) || self.notes_tail().await?.0 != stream {
            return Ok(None);
        }
        Ok(found)
    }

    /// Only one deployment is in flight. The management record stores
    /// its intent before publication and never replays an ambiguous send.
    pub async fn send_deploy_alert(&self, note: &Note, id: &str) -> Result<SendReceipt> {
        hgl_ai_proto::check_head(id)?;
        let subject = note.recipient.deploy_subject();
        self.publish_tracked(note, subject, &format!("hub-deploy/{id}"), None, None)
            .await
            .map_err(NoteSendError::into_error)
    }

    /// The deploy role has one exact direct-get grant. Missing, replaced
    /// or expired evidence cannot confirm an earlier attempt.
    pub async fn deploy_alert_confirmed(&self, controller: &Seat, id: &str) -> Result<bool> {
        hgl_ai_proto::check_head(id)?;
        let stream = self
            .js
            .get_stream_no_info(STREAM_NOTES)
            .await
            .map_err(|e| missing(STREAM_NOTES, e))?;
        let subject = controller.deploy_subject();
        let msg = match stream.direct_get_last_for_subject(&subject).await {
            Ok(m) => m,
            Err(e) if e.kind() == jetstream::stream::DirectGetErrorKind::NotFound => {
                return Ok(false);
            }
            Err(e) => return Err(nats("reading deploy alert", e)),
        };
        Ok(msg.subject.as_str() == subject
            && msg
                .headers
                .get(async_nats::header::NATS_MESSAGE_ID)
                .is_some_and(|header| header.as_str() == format!("hub-deploy/{id}"))
            && parse_delivery_note(&subject, &msg.payload, false, None).is_ok())
    }

    /// Corroborate a legacy turn cursor without opening an inbox or
    /// comparing a replacement stream's sequence with the original one.
    pub async fn handoff_at(
        &self,
        seat: &Seat,
        task: &TaskKey,
        seq: u64,
        origin: i128,
    ) -> Result<bool> {
        Ok(self
            .retained_handoff(seat, task, seq, origin)
            .await?
            .is_some())
    }

    pub(super) async fn retained_handoff(
        &self,
        seat: &Seat,
        task: &TaskKey,
        seq: u64,
        origin: i128,
    ) -> Result<Option<Note>> {
        if seq == 0 {
            return Ok(None);
        }
        let stream = self
            .js
            .get_stream(STREAM_NOTES)
            .await
            .map_err(|e| missing(STREAM_NOTES, e))?;
        if stream.cached_info().created.unix_timestamp_nanos() != origin {
            return Ok(None);
        }
        let Some(m) = self.stream_raw(STREAM_NOTES, &stream, seq, None).await? else {
            return Ok(None);
        };
        let note = parse_note(m.subject.as_str(), &m.payload, self.coord_seat())
            .ok()
            .filter(|note| {
                note.recipient == *seat
                    && note.task().is_some_and(|t| {
                        t.issue == task.issue && t.repo.eq_ignore_ascii_case(&task.repo)
                    })
                    && matches!(
                        note.kind,
                        hgl_ai_proto::Kind::Assign | hgl_ai_proto::Kind::Sendback
                    )
            });
        if note.is_some() && self.notes_tail().await?.0 != origin.to_string() {
            return Ok(None);
        }
        Ok(note)
    }

    /// Inspect an exact stream position. `None` is missing history, distinct from
    /// evidence that a different message occupied the position.
    pub async fn note_id_at(
        &self,
        seq: u64,
        recipient: &Seat,
        msg_id: &str,
    ) -> Result<Option<bool>> {
        let stream = self
            .js
            .get_stream_no_info(STREAM_NOTES)
            .await
            .map_err(|e| missing(STREAM_NOTES, e))?;
        Ok(self
            .stream_raw(STREAM_NOTES, &stream, seq, None)
            .await?
            .map(|m| {
                m.subject.as_str() == recipient.subject()
                    && m.headers
                        .get(async_nats::header::NATS_MESSAGE_ID)
                        .is_some_and(|id| id.as_str() == msg_id)
            }))
    }

    /// Forward a routing result. For an attributed Ready or Receipt, attest to
    /// the original publisher only after verifying its stored signed envelope.
    pub async fn send_routed(
        &self,
        source: &StreamNote,
        note: &Note,
        msg_id: &str,
    ) -> Result<SendReceipt> {
        self.send_routed_by(&source.note.recipient, source, note, msg_id)
            .await
    }

    /// Sign as the routing coordinator even when the input was addressed to the controller.
    pub async fn send_routed_by(
        &self,
        coordinator: &Seat,
        source: &StreamNote,
        note: &Note,
        msg_id: &str,
    ) -> Result<SendReceipt> {
        use hgl_ai_proto::Kind;
        if self.note_signer.is_none()
            || !matches!(note.kind, Kind::Ready | Kind::Receipt)
            || note.kind != source.note.kind
            || note.sender != source.note.sender
        {
            return self.send_with_id(note, msg_id).await;
        }
        let signer = self.original_signer(source).await?;
        // Legacy publishers still route to unrestricted clients.
        self.publish_note(
            note,
            msg_id,
            None,
            Some((coordinator, signer.as_deref().unwrap_or("unverified"))),
        )
        .await
    }

    /// Check the original publisher signature over the retained handoff.
    /// The signer establishes integrity. Seat authority is checked separately.
    pub async fn original_signer(&self, source: &StreamNote) -> Result<Option<String>> {
        let stream = self
            .js
            .get_stream_no_info(STREAM_NOTES)
            .await
            .map_err(|e| nats("opening the notes stream", e))?;
        let stored = self
            .stream_raw(STREAM_NOTES, &stream, source.seq, None)
            .await?;
        Ok(stored.and_then(|m| {
            if parse_note(m.subject.as_str(), &m.payload, self.coord_seat())
                .ok()
                .as_ref()
                != Some(&source.note)
            {
                return None;
            }
            note_auth::original_signer(&m.headers, &m.payload, m.time.unix_timestamp())
        }))
    }

    /// Read a durable inbox without creating or updating it, spending a delivery,
    /// acknowledging a note, or taking the seat's lease.
    pub async fn inbox_info(&self, seat: &Seat) -> Result<InboxInfo> {
        check_inbox_seat(seat)?;
        let stream = self
            .js
            .get_stream_no_info(STREAM_NOTES)
            .await
            .map_err(|e| missing(&format!("stream {STREAM_NOTES}"), e))?;
        let info = stream.consumer_info(seat.consumer()).await.map_err(|e| {
            if e.kind() == jetstream::context::ConsumerInfoErrorKind::NotFound {
                BusError::ConsumerNotFound(seat.consumer())
            } else {
                nats(&format!("reading the inbox of {seat}"), e)
            }
        })?;
        let shadow_start = shadow_start(&info.config);
        Ok(InboxInfo {
            consumer: seat.consumer(),
            filter_subjects: info.config.filter_subjects,
            ack_floor: info.ack_floor.stream_sequence,
            max_ack_pending: info.config.max_ack_pending,
            shadow_start,
        })
    }

    /// The durable inbox of `seat`, created on first use (at provisioning for the screen).
    /// Only broadcasts published from its creation onward are delivered.
    pub async fn inbox(&self, seat: &Seat) -> Result<Inbox> {
        self.inbox_with(seat, InboxOptions::default()).await
    }

    /// The shadow worker requires the configured controller filters and serial delivery.
    pub async fn shadow_inbox(&self, controller: &Seat) -> Result<Inbox> {
        let inbox = self.inbox(&Seat::screen()).await?;
        let cfg = &inbox.consumer.cached_info().config;
        if !shadow_inbox_ready(
            &cfg.filter_subjects,
            cfg.max_ack_pending,
            shadow_start(cfg),
            controller,
        ) {
            return Err(nats(
                "opening the shadow inbox",
                "provision the hub with github.screen_intake first",
            ));
        }
        Ok(inbox)
    }

    /// The durable inbox of `seat` with explicit consumer settings. The consumer
    /// is created, or updated to these settings if it exists. The screen's consumer
    /// uses the settings installed by provisioning.
    pub async fn inbox_with(&self, seat: &Seat, opts: InboxOptions) -> Result<Inbox> {
        check_inbox_seat(seat)?;
        let mut consumer = if seat.is_screen() {
            self.js
                .get_consumer_from_stream(seat.consumer(), STREAM_NOTES)
                .await
                .map_err(|e| nats("opening the screen inbox (provisioned by hgl-ai init)", e))?
        } else {
            self.create_inbox_consumer(seat, opts).await?
        };
        // After a hub restart, CREATE can report the reload time as `created`.
        // INFO refreshes the cached creation time used to skip old broadcasts.
        let info = consumer
            .info()
            .await
            .map_err(|e| nats(&format!("reading the inbox of {seat}"), e))?;
        let startup = startup::Startup::new(
            info.num_ack_pending,
            info.delivered.stream_sequence,
            info.config.ack_wait,
        );
        let opened_pending = u64::try_from(info.num_ack_pending).unwrap_or(0);
        Ok(Inbox {
            allow_unknown: false,
            bind_releases: false,
            intake: self.intake.clone(),
            seat: seat.clone(),
            consumer,
            client: self.client.clone(),
            js: self.js.clone(),
            startup,
            opened_pending,
        })
    }

    async fn create_inbox_consumer(
        &self,
        seat: &Seat,
        opts: InboxOptions,
    ) -> Result<jetstream::consumer::Consumer<pull::Config>> {
        self.configure_inbox(seat, opts, None).await
    }

    /// The notes for `seats` from stream sequence `from` on, oldest first, at most `max`;
    /// waits up to `wait` for the first when none is there. Read through an ephemeral
    /// consumer without acknowledgements, so no inbox delivery is spent and nothing is
    /// acknowledged (`note peek`, the merge gate's receipts). A message that is not a valid
    /// note is skipped.
    pub async fn read_notes(
        &self,
        seats: &[Seat],
        from: u64,
        max: usize,
        wait: Duration,
    ) -> Result<Vec<StreamNote>> {
        let subjects = seats.iter().map(Seat::subject).collect();
        Ok(self.read(subjects, from, max, wait, None, None).await?.0)
    }

    /// One page of a whole-history read: at most `max` messages for `seats` from stream
    /// sequence `from` on, without waiting, and the sequence of the last message read
    /// (`None`: there was none), so a reader goes on from after it whatever it skipped.
    pub async fn read_page(
        &self,
        seats: &[Seat],
        from: u64,
        max: usize,
    ) -> Result<(Vec<StreamNote>, Option<u64>)> {
        let subjects = seats.iter().map(Seat::subject).collect();
        self.read(subjects, from, max, Duration::ZERO, None, None)
            .await
    }

    /// A page for the specified recipients, retaining message IDs to identify routed outputs.
    pub async fn read_page_with_ids(
        &self,
        seats: &[Seat],
        from: u64,
        max: usize,
    ) -> Result<(Vec<(StreamNote, Option<String>)>, Option<u64>)> {
        let subjects = seats.iter().map(Seat::subject).collect();
        self.read_ids(subjects, from, max, Duration::ZERO, None, None)
            .await
    }

    /// Read note history across ordinary and protected subjects, even for seats absent
    /// from the current configuration.
    pub async fn read_note_history_page(
        &self,
        from: u64,
        max: usize,
    ) -> Result<(Vec<StreamNote>, Option<u64>)> {
        self.read(
            vec![format!("{SUBJECT_PREFIX}.>")],
            from,
            max,
            Duration::ZERO,
            None,
            None,
        )
        .await
    }

    /// [`Bus::read_note_history_page`], with each note's `Nats-Msg-Id` (`None`: none).
    pub async fn read_note_history_page_with_ids(
        &self,
        from: u64,
        max: usize,
    ) -> Result<(Vec<(StreamNote, Option<String>)>, Option<u64>)> {
        self.read_ids(
            vec![format!("{SUBJECT_PREFIX}.>")],
            from,
            max,
            Duration::ZERO,
            None,
            None,
        )
        .await
    }

    /// One page of the notes on `subjects` from stream sequence `from` on, without waiting,
    /// and the sequence of the last message read; with `msg_id`, only the note published
    /// with that `Nats-Msg-Id` (`note resend`, hgl-ai#1084).
    pub async fn read_subjects_page(
        &self,
        subjects: Vec<String>,
        from: u64,
        max: usize,
        msg_id: Option<&str>,
    ) -> Result<(Vec<StreamNote>, Option<u64>)> {
        self.read(subjects, from, max, Duration::ZERO, None, msg_id)
            .await
    }

    /// Recover a publish by its retained ID after the JetStream deduplication window.
    /// A missing recipient searches all note subjects; a named recipient searches its
    /// ordinary and protected subjects. The returned [`StreamNote`] preserves its actual
    /// stored broker `subject` and `msg_id`.
    pub async fn retained_note(
        &self,
        recipient: Option<&Seat>,
        from: u64,
        msg_id: &str,
    ) -> Result<Option<StreamNote>> {
        let subjects = match recipient {
            Some(seat) => vec![
                seat.subject(),
                seat.owner_subject(),
                seat.screen_subject(),
                seat.builder_subject(),
                seat.build_recovery_subject(),
                seat.deploy_subject(),
            ],
            None => vec![format!("{SUBJECT_PREFIX}.>")],
        };
        Box::pin(self.retained_note_subjects(subjects, from, msg_id)).await
    }

    /// Recover a publish by its retained ID on exact `subject` only, so a colliding ID
    /// stored on another subject cannot satisfy an authenticated lookup.
    pub async fn retained_note_on(
        &self,
        subject: &str,
        from: u64,
        msg_id: &str,
    ) -> Result<Option<StreamNote>> {
        Box::pin(self.retained_note_subjects(vec![subject.to_owned()], from, msg_id)).await
    }

    async fn retained_note_subjects(
        &self,
        subjects: Vec<String>,
        mut from: u64,
        msg_id: &str,
    ) -> Result<Option<StreamNote>> {
        loop {
            let (notes, last) = self
                .read(
                    subjects.clone(),
                    from,
                    READ_BATCH,
                    Duration::ZERO,
                    None,
                    Some(msg_id),
                )
                .await?;
            if let Some(note) = notes.into_iter().next() {
                return Ok(Some(note));
            }
            let Some(last) = last else { return Ok(None) };
            from = last + 1;
        }
    }

    /// What `seat`'s inbox has not acknowledged, oldest first, without a delivery: the notes
    /// after its acknowledgement floor (one acknowledged out of order may be among them).
    /// Until the inbox is created, only unicast is eligible.
    pub async fn peek(&self, seat: &Seat, max: usize, wait: Duration) -> Result<Vec<StreamNote>> {
        check_inbox_seat(seat)?;
        let stream = self
            .js
            .get_stream(STREAM_NOTES)
            .await
            .map_err(|e| missing(&format!("stream {STREAM_NOTES}"), e))?;
        let mut subjects = vec![
            seat.subject(),
            seat.owner_subject(),
            seat.screen_subject(),
            seat.builder_subject(),
            seat.build_recovery_subject(),
            seat.deploy_subject(),
        ];
        let (from, broadcast_start) = match stream.consumer_info(seat.consumer()).await {
            Ok(i) => {
                subjects.push(Seat::broadcast().subject());
                (i.ack_floor.stream_sequence + 1, Some(i.created))
            }
            Err(e) if e.kind() == jetstream::context::ConsumerInfoErrorKind::NotFound => (1, None),
            Err(e) => return Err(nats(&format!("reading the inbox of {seat}"), e)),
        };
        Ok(self
            .read(subjects, from, max, wait, broadcast_start, None)
            .await?
            .0)
    }
}

/// How long past its `wait` an [`Inbox::fetch`] may take before it returns what it has.
pub const FETCH_MARGIN: Duration = Duration::from_secs(2);

/// `read` until `hard` (on the runtime's clock), if given; past it, an error.
async fn bounded(
    hard: Option<tokio::time::Instant>,
    seat: &Seat,
    read: impl std::future::Future<Output = Result<()>>,
) -> Result<()> {
    match hard {
        Some(hard) => tokio::time::timeout_at(hard, read)
            .await
            .unwrap_or_else(|_| {
                Err(nats(
                    &format!("reading the inbox of {seat}"),
                    "no answer before the read's deadline",
                ))
            }),
        None => read.await,
    }
}

/// Read the next item from a pull batch, bounding each wait only when `idle_bound` is set.
async fn next_from_batch<S, T>(
    batch: &mut S,
    idle_bound: Option<Duration>,
    seat: &Seat,
) -> Result<Option<T>>
where
    S: futures::Stream<Item = T> + Unpin,
{
    match idle_bound {
        Some(limit) => tokio::time::timeout(limit, batch.next())
            .await
            .map_err(|_| {
                nats(
                    &format!("reading the inbox of {seat}"),
                    "no answer before the read's deadline",
                )
            }),
        None => Ok(batch.next().await),
    }
}

/// What a read collected: on an error, the deliveries already taken are returned and the
/// error only logged; an error with none is the caller's.
fn keep_partial<T>(read: Result<()>, out: Vec<T>, seat: &Seat) -> Result<Vec<T>> {
    match read {
        Ok(()) => Ok(out),
        Err(e) if !out.is_empty() => {
            tracing::warn!(
                target: "hgl_ai_bus",
                seat = %seat, "inbox read stopped after {} notes: {e}", out.len()
            );
            Ok(out)
        }
        Err(e) => Err(e),
    }
}

impl Inbox {
    /// Deliveries this consumer has handed out and not had acknowledged, by any
    /// reader of it, as the hub counts them now (hgl-ai#1530).
    pub async fn ack_pending(&mut self) -> Result<u64> {
        let info = self
            .consumer
            .info()
            .await
            .map_err(|e| nats(&format!("reading the inbox of {}", self.seat), e))?;
        Ok(u64::try_from(info.num_ack_pending).unwrap_or(0))
    }

    /// The lowest stream sequence the notes stream still keeps (hgl-ai#1530). A delivery
    /// below it has aged out (`max_age`, the stream's only limit): the hub no longer counts
    /// it as handed out and never hands it out again.
    pub async fn first_kept(&self) -> Result<u64> {
        let stream = self
            .js
            .get_stream(STREAM_NOTES)
            .await
            .map_err(|e| nats(&format!("reading stream {STREAM_NOTES}"), e))?;
        Ok(stream.cached_info().state.first_sequence)
    }

    /// Deliveries this consumer had handed out and not had acknowledged when it opened:
    /// more than a cap set at the open where a former setting allowed more (hgl-ai#1530).
    pub fn opened_pending(&self) -> u64 {
        self.opened_pending
    }

    /// Deliveries already outstanding when this consumer was opened. They can be
    /// temporarily invisible until their acknowledgement timers expire after a crash.
    pub fn startup_pending(&self) -> usize {
        self.startup.remaining()
    }

    /// Time remaining in the bounded startup window.
    pub fn startup_time_left(&self) -> Duration {
        self.startup.time_left()
    }

    pub fn seat(&self) -> &Seat {
        &self.seat
    }

    /// Wait up to `wait` for at least one note; return at most `max`.
    /// A zero `wait` returns what is pending without waiting; `Duration::MAX`
    /// waits without end. A malformed message is terminated and logged, never
    /// returned.
    ///
    /// A finite `wait` also bounds the whole read, by [`FETCH_MARGIN`] past it: a hub that
    /// stops answering part way ends it then (hgl-ai#1530). What arrived before that, or
    /// before an error, is returned, never dropped: a delivery dropped here waits out its
    /// `ack_wait` unseen by every reader.
    pub async fn fetch(&mut self, max: usize, wait: Duration) -> Result<Vec<Delivery>> {
        let mut out = Vec::new();
        if max == 0 {
            return Ok(out);
        }
        let hard = tokio::time::Instant::now()
            .checked_add(wait)
            .and_then(|d| d.checked_add(FETCH_MARGIN));
        let seat = self.seat.clone();
        let read = bounded(
            hard,
            &seat,
            self.fetch_into(max, wait, hard.is_none(), &mut out),
        )
        .await;
        keep_partial(read, out, &seat)
    }

    async fn fetch_into(
        &mut self,
        max: usize,
        wait: Duration,
        unbounded: bool,
        out: &mut Vec<Delivery>,
    ) -> Result<()> {
        // `None`: no deadline.
        let deadline = Instant::now().checked_add(wait);
        let mut waited = false;
        loop {
            let remaining = match deadline {
                Some(d) => d.saturating_duration_since(Instant::now()),
                None => MAX_PULL,
            };
            if remaining < MIN_PULL {
                break;
            }
            waited = true;
            // Hold one pull request open until a note arrives; a larger batch would
            // keep waiting for more after the first.
            let batch = self
                .consumer
                .batch()
                .max_messages(1)
                .expires(remaining.min(MAX_PULL))
                .messages()
                .await
                .map_err(|e| nats(&format!("waiting on the inbox of {}", self.seat), e))?;
            self.take(batch, out, None).await?;
            if !out.is_empty() {
                break;
            }
        }
        // If we already waited up to `wait` and nothing arrived, stop instead of starting a
        // trailing no-wait pull (at `max_ack_pending` with pending notes JetStream holds a
        // no-wait pull rather than returning 404).
        if waited && out.is_empty() {
            return Ok(());
        }
        // Then whatever else is pending, without waiting.
        // Finite waits are already bounded by `hard` (`wait + FETCH_MARGIN`) in `fetch`:
        // stopping early after a short stall would drop the pull batch and abandon unread
        // deliveries that JetStream already marked `ack_pending` (hgl-ai#2011).
        // Unbounded waits (`Duration::MAX`) have no outer `hard` deadline, so bound each
        // no-wait response by `MAX_PULL` to guard against a lost hub.
        let idle_bound = unbounded.then_some(MAX_PULL);
        while out.len() < max {
            let mut remaining = max - out.len();
            if self.consumer.cached_info().config.max_ack_pending > 0 {
                let info = self
                    .consumer
                    .info()
                    .await
                    .map_err(|e| nats(&format!("reading the inbox of {}", self.seat), e))?;
                let cap = info.config.max_ack_pending;
                if cap > 0 {
                    let ack_pending = i64::try_from(info.num_ack_pending).unwrap_or(i64::MAX);
                    let room = usize::try_from(cap.saturating_sub(ack_pending)).unwrap_or(0);
                    remaining = remaining.min(room);
                    if remaining == 0 {
                        break;
                    }
                }
            }
            let batch = self
                .consumer
                .fetch()
                .max_messages(remaining)
                .messages()
                .await
                .map_err(|e| nats(&format!("reading the inbox of {}", self.seat), e))?;
            if self.take(batch, out, idle_bound).await? < remaining {
                break;
            }
        }
        Ok(())
    }

    async fn take(
        &mut self,
        mut batch: pull::Batch,
        out: &mut Vec<Delivery>,
        idle_bound: Option<Duration>,
    ) -> Result<usize> {
        let mut received = 0;
        let mut generation = None;
        loop {
            let Some(m) = next_from_batch(&mut batch, idle_bound, &self.seat).await? else {
                break;
            };
            let msg = match m {
                Ok(msg) => msg,
                // Keep what already arrived; the caller sees an error only when nothing did.
                Err(e) if !out.is_empty() => {
                    tracing::warn!(
                        target: "hgl_ai_bus",
                        seat = %self.seat, "inbox read stopped early: {e}"
                    );
                    break;
                }
                Err(e) => return Err(nats(&format!("reading the inbox of {}", self.seat), e)),
            };
            received += 1;
            let startup_info = if self.startup.remaining() > 0 {
                let info = msg
                    .info()
                    .map_err(|e| nats("reading message metadata", e))?;
                Some((info.stream_sequence, info.delivered))
            } else {
                None
            };
            if let Some(d) = self.accept(msg, &mut generation).await? {
                out.push(d);
            }
            if let Some((seq, delivered)) = startup_info {
                self.startup.observe(seq, delivered);
            }
        }
        Ok(received)
    }
}

impl Delivery {
    /// Original stream position for task, end and headless controller deliveries.
    pub fn stamp(&self) -> DeliveryStamp {
        DeliveryStamp {
            seq: self.seq,
            stream_created: self.stream_created,
        }
    }

    /// A delivery not bound to the hub, for tests of code that consumes deliveries.
    /// Its `ack`, `nak`, `in_progress` and `term` succeed and do nothing.
    pub fn detached(seq: u64, delivered: u64, note: Note) -> Delivery {
        let subject = note.subject();
        Self::detached_with(seq, delivered, subject, None, note)
    }

    /// A detached delivery with explicit broker `subject` and `msg_id`, for tests of
    /// protected builder and build-recovery deliveries.
    pub fn detached_with(
        seq: u64,
        delivered: u64,
        subject: String,
        msg_id: Option<String>,
        note: Note,
    ) -> Delivery {
        Delivery {
            stream_created: 0,
            seq,
            delivered,
            subject,
            msg_id,
            note,
            published_at: chrono::Utc::now(),
            handle: None,
        }
    }

    /// Acknowledge, and wait for the hub to confirm it.
    pub async fn ack(&self) -> Result<()> {
        if self.note.kind == hgl_ai_proto::Kind::Assign
            && self.stream_created > 0
            && let Some(handle) = &self.handle
            && let Some(task) = self.note.task()
        {
            Box::pin(leases::bind_completion(
                &handle.js,
                &self.note.recipient,
                &task,
                self.stamp(),
            ))
            .await?;
        }
        match &self.handle {
            Some(h) => h
                .msg
                .double_ack()
                .await
                .map_err(|e| nats(&format!("acknowledging note {}", self.seq), e)),
            None => Ok(()),
        }
    }

    /// Ask for redelivery after `delay` (zero: at once). Counts toward `max_deliver`.
    pub async fn nak(&self, delay: Duration) -> Result<()> {
        let kind = if delay.is_zero() {
            AckKind::Nak(None)
        } else {
            AckKind::Nak(Some(delay))
        };
        self.signal(kind, "returning").await
    }

    /// Restart the `ack_wait` timer while work on the note continues (PROTO-8).
    pub async fn in_progress(&self) -> Result<()> {
        self.signal(AckKind::Progress, "extending").await
    }

    /// Stop redelivery without acknowledging, and wait for the hub to confirm it.
    pub async fn term(&self) -> Result<()> {
        let Some(h) = &self.handle else { return Ok(()) };
        let ctx = || format!("terminating note {}", self.seq);
        let reply = h
            .msg
            .reply
            .clone()
            .ok_or_else(|| nats(&ctx(), "no JetStream ack reply subject"))?;
        match tokio::time::timeout(SIGNAL_WAIT, h.client.request(reply, AckKind::Term.into())).await
        {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(e)) => Err(nats(&ctx(), e)),
            Err(_) => Err(BusError::Nats(format!(
                "{}: the hub did not confirm termination within {SIGNAL_WAIT:?}",
                ctx()
            ))),
        }
    }

    async fn signal(&self, kind: AckKind, what: &str) -> Result<()> {
        let Some(h) = &self.handle else { return Ok(()) };
        let ctx = || format!("{what} note {}", self.seq);
        h.msg.ack_with(kind).await.map_err(|e| nats(&ctx(), e))?;
        // Bounded: a hub that does not answer must not hold the caller.
        match tokio::time::timeout(SIGNAL_WAIT, h.client.flush()).await {
            Ok(r) => r.map_err(|e| nats(&ctx(), e)),
            Err(_) => Err(BusError::Nats(format!(
                "{}: the hub did not answer within {SIGNAL_WAIT:?}",
                ctx()
            ))),
        }
    }
}

#[cfg(test)]
mod fetch_tests {
    use super::*;

    /// hgl-ai#1530 r23: a read that took its first delivery and then stalls (a hub that
    /// stops answering mid-pull, during a drain or not) returns that delivery at its
    /// deadline instead of dropping it; one that fails after it returns it too. A read
    /// that took nothing reports the stall or the error.
    #[tokio::test(start_paused = true)]
    async fn a_read_that_stalls_after_its_first_delivery_hands_it_back() {
        let seat = Seat::new("builder-lab1").unwrap();
        let wait = Duration::from_secs(2);

        let start = tokio::time::Instant::now();
        let mut out = Vec::new();
        let read = bounded(Some(start + wait + FETCH_MARGIN), &seat, async {
            out.push("first");
            std::future::pending::<Result<()>>().await
        })
        .await;
        assert_eq!(
            start.elapsed(),
            wait + FETCH_MARGIN,
            "bounded by its deadline"
        );
        assert_eq!(keep_partial(read, out, &seat).unwrap(), ["first"]);

        let mut out = Vec::new();
        let read = bounded(None, &seat, async {
            out.push("first");
            Err(nats("reading", "the rest failed"))
        })
        .await;
        assert_eq!(keep_partial(read, out, &seat).unwrap(), ["first"]);

        let start = tokio::time::Instant::now();
        let read = bounded(
            Some(start + FETCH_MARGIN),
            &seat,
            std::future::pending::<Result<()>>(),
        )
        .await;
        let e = keep_partial(read, Vec::<&str>::new(), &seat).unwrap_err();
        assert!(e.to_string().contains("no answer"), "{e}");
    }

    /// hgl-ai#2011: a stall longer than 1s inside a no-wait pull batch does not drop
    /// already-dispatched deliveries while within the caller's finite wait (or `MAX_PULL`
    /// for an unbounded wait), and an unbounded wait still bounds a permanently lost hub.
    #[tokio::test(start_paused = true)]
    async fn a_slow_batch_keeps_deliveries_past_one_second_and_bounds_a_lost_hub() {
        use std::pin::Pin;
        use std::task::{Context, Poll};

        struct ChannelStream<T>(tokio::sync::mpsc::UnboundedReceiver<T>);

        impl<T> futures::Stream for ChannelStream<T> {
            type Item = T;
            fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<T>> {
                self.0.poll_recv(cx)
            }
        }

        let seat = Seat::new("builder-lab1").unwrap();

        // Finite wait (60s): `idle_bound` is `None`, outer `bounded(hard)` governs.
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut batch = ChannelStream(rx);
        tx.send("first").unwrap();
        let delayed = tokio::spawn(async move {
            tokio::time::advance(Duration::from_millis(1500)).await;
            tx.send("second").unwrap();
        });
        let start = tokio::time::Instant::now();
        let mut out = Vec::new();
        let read = bounded(
            Some(start + Duration::from_secs(60) + FETCH_MARGIN),
            &seat,
            async {
                while let Some(item) = next_from_batch(&mut batch, None, &seat).await? {
                    out.push(item);
                }
                Ok(())
            },
        )
        .await;
        delayed.await.unwrap();
        assert_eq!(keep_partial(read, out, &seat).unwrap(), ["first", "second"]);

        // Unbounded wait (`Duration::MAX`): `idle_bound` is `Some(MAX_PULL)`.
        // A 1.5s stall still delivers everything, while a lost hub stops at `MAX_PULL`.
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let mut batch = ChannelStream(rx);
        tx.send("first").unwrap();
        let start = tokio::time::Instant::now();
        let mut out = Vec::new();
        let read = bounded(None, &seat, async {
            while let Some(item) = next_from_batch(&mut batch, Some(MAX_PULL), &seat).await? {
                out.push(item);
            }
            Ok(())
        })
        .await;
        drop(tx);
        assert_eq!(start.elapsed(), MAX_PULL);
        assert_eq!(keep_partial(read, out, &seat).unwrap(), ["first"]);
    }
}
