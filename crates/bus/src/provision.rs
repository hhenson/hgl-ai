use async_nats::jetstream::context::{
    CreateKeyValueError, UpdateKeyValueError, UpdateKeyValueErrorKind,
};

use super::*;

impl Bus {
    /// Create the stream and buckets, or update them to match §3 (idempotent).
    pub async fn provision(&self) -> Result<()> {
        self.provision_with(ProvisionOptions::default()).await
    }

    /// [`Bus::provision`] with explicit settings.
    pub async fn provision_with(&self, opts: ProvisionOptions) -> Result<()> {
        self.provision_for(opts, None).await
    }

    /// Provision the hub and its optional shadow subscription in one pass.
    pub async fn provision_for(
        &self,
        opts: ProvisionOptions,
        screen_controller: Option<&Seat>,
    ) -> Result<()> {
        self.provision_reporting(opts, screen_controller, |_| {})
            .await
    }

    /// Report each newly provisioned role-accessible bucket, even if a later step fails.
    pub async fn provision_reporting(
        &self,
        opts: ProvisionOptions,
        screen_controller: Option<&Seat>,
        mut created: impl FnMut(&'static str),
    ) -> Result<()> {
        self.js
            .create_or_update_stream(stream::Config {
                name: STREAM_NOTES.to_string(),
                description: Some("hgl-ai notes".to_string()),
                subjects: vec![format!("{SUBJECT_PREFIX}.>")],
                retention: stream::RetentionPolicy::Limits,
                discard: stream::DiscardPolicy::Old,
                storage: stream::StorageType::File,
                max_age: NOTES_MAX_AGE,
                allow_direct: true,
                duplicate_window: NOTES_DUPLICATE_WINDOW,
                // Room for the headers on top of the largest payload.
                max_message_size: (MAX_NOTE_BYTES + (64 << 10)) as i32,
                ..Default::default()
            })
            .await
            .map_err(|e| nats(&format!("provisioning stream {STREAM_NOTES}"), e))?;
        self.js
            .create_or_update_stream(stream::Config {
                name: hgl_ai_proto::STREAM_ROUTING.into(),
                description: Some("hgl-ai routing decisions".into()),
                subjects: vec![format!("{}.>", hgl_ai_proto::ROUTING_PREFIX)],
                // Retain decisions longer than their source notes for replay recovery.
                max_age: Duration::from_secs(30 * 24 * 60 * 60),
                retention: stream::RetentionPolicy::Limits,
                discard: stream::DiscardPolicy::Old,
                storage: stream::StorageType::File,
                duplicate_window: NOTES_DUPLICATE_WINDOW,
                max_message_size: (MAX_VALUE_BYTES + (64 << 10)) as i32,
                ..Default::default()
            })
            .await
            .map_err(|e| nats("provisioning stream HGL_ROUTING", e))?;
        self.js
            .create_or_update_stream(stream::Config {
                name: hgl_ai_proto::STREAM_EVENTS.into(),
                description: Some("hgl-ai events".into()),
                subjects: vec![format!("{}.>", hgl_ai_proto::EVENTS_PREFIX)],
                // Transport, not record (hub.md §5): kept as long as a note.
                retention: stream::RetentionPolicy::Limits,
                discard: stream::DiscardPolicy::Old,
                storage: stream::StorageType::File,
                max_age: hgl_ai_proto::EVENTS_MAX_AGE,
                duplicate_window: hgl_ai_proto::EVENTS_DUPLICATE_WINDOW,
                max_message_size: (MAX_VALUE_BYTES + (64 << 10)) as i32,
                ..Default::default()
            })
            .await
            .map_err(|e| nats("provisioning stream HGL_EVENTS", e))?;
        // The responders' durables (hub.md §6): one per responder, made by the admin
        // only (the access table grants no create), so an event published while a
        // responder is away waits there and is delivered once when the responder pulls.
        // Each durable takes every kind until its responder needs a narrower feed.
        let events = self
            .js
            .get_stream(hgl_ai_proto::STREAM_EVENTS)
            .await
            .map_err(|e| nats("provisioning stream HGL_EVENTS", e))?;
        for responder in hgl_ai_proto::EVENT_RESPONDERS {
            let serial_ticks = matches!(
                responder,
                hgl_ai_proto::timer::SCHEDULE_RELEASE_BACK
                    | hgl_ai_proto::host::DEPLOY_SCHEDULE
                    | hgl_ai_proto::timer::SCHEDULE_FLEET_HEALTH
                    | hgl_ai_proto::timer::SCHEDULE_NIGHTLY
                    | hgl_ai_proto::timer::SCHEDULE_GATE_SPEED
            );
            let forge_doctor = responder == hgl_ai_proto::timer::SCHEDULE_FORGE_DOCTOR;
            let filter =
                if responder == hgl_ai_proto::FORGE_BACKUP_SCHEDULE || serial_ticks || forge_doctor
                {
                    hgl_ai_proto::EventKind::Tick.subject()
                } else {
                    format!("{}.>", hgl_ai_proto::EVENTS_PREFIX)
                };
            events
                .create_consumer(pull::Config {
                    durable_name: Some(hgl_ai_proto::responder_consumer(responder)),
                    description: Some(format!("events for the {responder} responder")),
                    deliver_policy: DeliverPolicy::All,
                    ack_policy: AckPolicy::Explicit,
                    ack_wait: if responder == hgl_ai_proto::timer::SCHEDULE_GATE_SPEED {
                        Duration::from_secs(300)
                    } else if serial_ticks {
                        Duration::from_secs(30)
                    } else {
                        INBOX_ACK_WAIT
                    },
                    // A later tick cannot replace the persisted pass for an unacked one.
                    max_ack_pending: if serial_ticks { 1 } else { 0 },
                    filter_subjects: vec![filter],
                    ..Default::default()
                })
                .await
                .map_err(|e| {
                    nats(
                        &format!("provisioning the consumer HGL_EVENTS/ev-{responder}"),
                        e,
                    )
                })?;
        }
        self.provision_screen_inbox(screen_controller).await?;
        self.js
            .create_or_update_stream(stream::Config {
                name: STREAM_OWNER.to_string(),
                description: Some("hgl-ai owner channel".to_string()),
                subjects: vec![
                    format!("{OWNER_PREFIX}.>"),
                    format!("{CONSOLE_PREFIX}.>"),
                    hgl_ai_proto::GATE_SPEED_PAGE.into(),
                ],
                retention: stream::RetentionPolicy::Limits,
                discard: stream::DiscardPolicy::Old,
                storage: stream::StorageType::File,
                duplicate_window: OWNER_DUPLICATE_WINDOW,
                max_message_size: (MAX_NOTE_BYTES + (64 << 10)) as i32,
                ..Default::default()
            })
            .await
            .map_err(|e| nats(&format!("provisioning stream {STREAM_OWNER}"), e))?;
        self.js
            .get_stream(STREAM_OWNER)
            .await
            .map_err(|e| nats("opening the owner stream for gate-speed provisioning", e))?
            .create_consumer(pull::Config {
                durable_name: Some(hgl_ai_proto::GATE_SPEED_FEED.into()),
                filter_subject: hgl_ai_proto::GATE_SPEED_PAGE.into(),
                deliver_policy: DeliverPolicy::All,
                ack_policy: AckPolicy::Explicit,
                max_ack_pending: 1,
                ack_wait: Duration::from_secs(60),
                ..Default::default()
            })
            .await
            .map_err(|e| nats("provisioning the protected gate-speed page feed", e))?;
        self.js
            .create_or_update_stream(stream::Config {
                name: STREAM_USAGE.to_string(),
                description: Some("hgl-ai subscription usage history".to_string()),
                subjects: vec![format!("{USAGE_PREFIX}.>")],
                retention: stream::RetentionPolicy::Limits,
                discard: stream::DiscardPolicy::Old,
                storage: stream::StorageType::File,
                max_age: USAGE_MAX_AGE,
                duplicate_window: NOTES_DUPLICATE_WINDOW,
                max_message_size: (MAX_VALUE_BYTES + (64 << 10)) as i32,
                ..Default::default()
            })
            .await
            .map_err(|e| nats(&format!("provisioning stream {STREAM_USAGE}"), e))?;
        self.js
            .create_or_update_stream(stream::Config {
                name: STREAM_TURNS.to_string(),
                description: Some("hgl-ai turn records".to_string()),
                subjects: vec![format!("{}.>", hgl_ai_proto::turns::TURNS_PREFIX)],
                retention: stream::RetentionPolicy::Limits,
                discard: stream::DiscardPolicy::Old,
                storage: stream::StorageType::File,
                max_age: hgl_ai_proto::turns::TURNS_MAX_AGE,
                max_bytes: hgl_ai_proto::turns::TURNS_MAX_BYTES,
                duplicate_window: hgl_ai_proto::turns::TURNS_DUPLICATE_WINDOW,
                max_message_size: (hgl_ai_proto::turns::RECORD_MAX + (64 << 10)) as i32,
                ..Default::default()
            })
            .await
            .map_err(|e| nats(&format!("provisioning stream {STREAM_TURNS}"), e))?;
        self.js
            .create_or_update_stream(stream::Config {
                name: hgl_ai_proto::host::ORDERS.into(),
                subjects: [false, true]
                    .map(|restart| hgl_ai_proto::host::subject("*", restart))
                    .into(),
                storage: stream::StorageType::File,
                max_age: NOTES_MAX_AGE,
                max_message_size: 16 * 1024,
                ..Default::default()
            })
            .await
            .map_err(|e| nats("provisioning host orders", e))?;
        let buckets = [
            (
                hgl_ai_proto::host::BUCKET,
                "hgl-ai host management",
                stream::StorageType::File,
                1,
                Duration::ZERO,
            ),
            (
                KV_STATE,
                "hgl-ai shared state",
                stream::StorageType::File,
                STATE_HISTORY,
                Duration::ZERO,
            ),
            (
                KV_HOSTS,
                "hgl-ai live hosts",
                stream::StorageType::Memory,
                1,
                HOSTS_TTL,
            ),
            (
                KV_TREES,
                "hgl-ai task worktrees",
                stream::StorageType::File,
                TREES_HISTORY,
                Duration::ZERO,
            ),
            (
                KV_LOCKS,
                "hgl-ai leases",
                stream::StorageType::File,
                1,
                opts.locks_max_age,
            ),
            (
                KV_ENDED,
                "hgl-ai tasks ended per seat",
                stream::StorageType::File,
                1,
                ENDED_MAX_AGE,
            ),
            (
                KV_THREADS,
                "hgl-ai owner threads",
                stream::StorageType::File,
                THREADS_HISTORY,
                Duration::ZERO,
            ),
            (
                KV_METRICS,
                "hgl-ai daily metrics",
                stream::StorageType::File,
                1,
                Duration::ZERO,
            ),
            (
                KV_CONSOLE,
                "hgl-ai console state",
                stream::StorageType::File,
                1,
                Duration::ZERO,
            ),
            (
                KV_SLACK,
                "hgl-ai Slack delivery state",
                stream::StorageType::File,
                1,
                Duration::ZERO,
            ),
            (
                KV_SCREEN,
                "hgl-ai screen rules and log",
                stream::StorageType::File,
                STATE_HISTORY,
                Duration::ZERO,
            ),
            (
                KV_CAPS,
                "hgl-ai capability rows",
                stream::StorageType::File,
                STATE_HISTORY,
                Duration::ZERO,
            ),
            (
                KV_USAGE,
                "hgl-ai subscription usage per login",
                stream::StorageType::File,
                1,
                Duration::ZERO,
            ),
            (
                KV_PRECHECK,
                "hgl-ai pre-check rules and counters",
                stream::StorageType::File,
                STATE_HISTORY,
                Duration::ZERO,
            ),
            (
                KV_VERDICTS,
                "hgl-ai local build verdicts",
                stream::StorageType::File,
                STATE_HISTORY,
                Duration::ZERO,
            ),
            build::BUCKET,
        ];
        for (bucket, description, storage, history, max_age) in buckets {
            let config = kv::Config {
                bucket: bucket.to_string(),
                description: description.to_string(),
                storage,
                history,
                max_age,
                max_value_size: MAX_VALUE_BYTES as i32,
                // Enable explicit message TTLs for lander purge markers. Zero
                // disables automatic markers on expiry. State has no max age.
                limit_markers: (bucket == KV_STATE).then_some(Duration::ZERO),
                ..Default::default()
            };
            let update = self.js.update_key_value(config.clone()).await.map(drop);
            if create_missing_bucket(bucket, update, async {
                self.js.create_key_value(config).await.map(drop)
            })
            .await?
            {
                created(bucket);
            }
        }
        // Reject even headerless overwrites and rollups in the judgement mailbox.
        for (bucket, subjects, max_age) in [
            (
                KV_PRECHECK_REQUESTS,
                "precheck.request.*.*",
                hgl_ai_proto::precheck::RUN_RETENTION,
            ),
            (KV_PRECHECK_RUNS, "precheck.>", Duration::ZERO),
        ] {
            let name = format!("KV_{bucket}");
            let absent = self.js.get_stream(&name).await.is_err();
            self.js
                .create_or_update_stream(stream::Config {
                    name,
                    description: Some("hgl-ai immutable judgement run mailbox".into()),
                    subjects: vec![format!("$KV.{bucket}.{subjects}")],
                    storage: stream::StorageType::File,
                    discard: stream::DiscardPolicy::New,
                    discard_new_per_subject: true,
                    max_messages_per_subject: 1,
                    max_age,
                    max_message_size: MAX_VALUE_BYTES as i32,
                    allow_direct: true,
                    deny_delete: true,
                    deny_purge: true,
                    ..Default::default()
                })
                .await
                .map_err(|e| nats("provisioning pre-check run mailbox", e))?;
            if absent {
                created(bucket);
            }
        }
        self.provision_timer(&mut created).await?;
        self.provision_canary().await?;
        Ok(())
    }

    /// Only the hub administrator creates or updates these filtered durables.
    pub async fn provision_host(&self, label: &str) -> Result<()> {
        use hgl_ai_proto::host::{ORDERS, consumer, subject};
        let stream = self
            .js
            .get_stream(ORDERS)
            .await
            .map_err(|e| nats("opening host orders", e))?;
        stream
            .create_consumer(pull::Config {
                durable_name: Some(consumer(label)),
                // Verification and activation can outlast JetStream's default.
                ack_wait: INBOX_ACK_WAIT,
                filter_subjects: [false, true].map(|restart| subject(label, restart)).into(),
                ack_policy: AckPolicy::Explicit,
                max_ack_pending: 1,
                ..Default::default()
            })
            .await
            .map_err(|e| nats("provisioning host order consumer", e))?;
        Ok(())
    }

    /// `HGL_CANARY` (`doctor`, `hub boundary`): a bucket no role writes, which stays empty
    /// while the hub holds role boundaries. A forbidden write that arrives is evidence: no
    /// age limit, no rollup and no purge, so nothing but the admin's stream delete takes
    /// it away (r6 on #192). Created as a bucket, then its stream set so, on creation and
    /// on upgrade alike (a bucket update would turn rollups back on).
    async fn provision_canary(&self) -> Result<()> {
        let name = format!("KV_{KV_CANARY}");
        let config = match self.js.get_stream(&name).await {
            Ok(s) => s.cached_info().config.clone(),
            Err(_) => {
                // Another provision may have made it meanwhile, and set it so: a create
                // that fails on a stream that is there is that one's (r6 on #192).
                let created = self
                    .js
                    .create_key_value(kv::Config {
                        bucket: KV_CANARY.to_string(),
                        storage: stream::StorageType::File,
                        history: 1,
                        ..Default::default()
                    })
                    .await;
                match (self.js.get_stream(&name).await, created) {
                    (Ok(s), _) => s.cached_info().config.clone(),
                    (Err(_), Err(e)) => {
                        return Err(nats(&format!("provisioning bucket {KV_CANARY}"), e));
                    }
                    (Err(e), Ok(_)) => return Err(missing(&format!("stream {name}"), e)),
                }
            }
        };
        let mut want = config.clone();
        want.description = Some("hgl-ai role boundary canary; no role writes it".to_string());
        want.max_messages_per_subject = 1;
        want.max_age = Duration::ZERO;
        want.max_message_size = MAX_VALUE_BYTES as i32;
        want.allow_rollup = false;
        want.deny_purge = true;
        want.deny_delete = true;
        if want != config {
            self.js
                .update_stream(want)
                .await
                .map_err(|e| nats(&format!("provisioning bucket {KV_CANARY}"), e))?;
        }
        // No role makes a consumer here any more: retire any left from before (an earlier
        // probe's, or anyone's), so none reads on unseen (r6 on #192).
        let stream = self
            .js
            .get_stream(&name)
            .await
            .map_err(|e| missing(&format!("stream {name}"), e))?;
        let mut names = stream.consumer_names();
        let mut stale = Vec::new();
        while let Some(n) = names.next().await {
            stale.push(n.map_err(|e| nats(&format!("listing the consumers of {name}"), e))?);
        }
        // One another provision retired meanwhile is retired (r6 on #192).
        for n in stale {
            match stream.delete_consumer(&n).await {
                Ok(_) => {}
                Err(e) if consumer_gone(&e) => {}
                Err(e) => return Err(nats(&format!("retiring the consumer {name}/{n}"), e)),
            }
        }
        Ok(())
    }

    /// A second durable consumer of the controller's original notes. The two inboxes
    /// consume the same stored message independently, including during a screen outage.
    pub async fn provision_screen_inbox(&self, controller: Option<&Seat>) -> Result<()> {
        self.configure_inbox(&Seat::screen(), InboxOptions::default(), controller)
            .await
            .map(drop)
    }
}

/// JetStream's update distinguishes a missing bucket from a failed update.
async fn create_missing_bucket(
    bucket: &str,
    update: std::result::Result<(), UpdateKeyValueError>,
    create: impl Future<Output = std::result::Result<(), CreateKeyValueError>>,
) -> Result<bool> {
    match update {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == UpdateKeyValueErrorKind::NotFound => {
            create
                .await
                .map_err(|e| nats(&format!("creating bucket {bucket}"), e))?;
            Ok(true)
        }
        Err(e) => Err(nats(&format!("updating bucket {bucket}"), e)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_missing_bucket_is_created_and_reported() {
        let missing = Err(UpdateKeyValueErrorKind::NotFound.into());
        assert!(
            create_missing_bucket(KV_VERDICTS, missing, async { Ok(()) })
                .await
                .unwrap()
        );

        let unexpected = || async { panic!("only a missing bucket may be created") };
        assert!(
            !create_missing_bucket(KV_VERDICTS, Ok(()), unexpected())
                .await
                .unwrap()
        );
        let timed_out = Err(UpdateKeyValueErrorKind::TimedOut.into());
        assert!(
            create_missing_bucket(KV_VERDICTS, timed_out, unexpected())
                .await
                .is_err()
        );
    }
}
