//! Ephemeral stream readers: how long an unused one holds its consumer slot, and opening
//! one while the hub has no slot free (hgl-ai#1873).

use std::future::Future;
use std::time::Duration;

use async_nats::jetstream::{
    ErrorCode,
    consumer::{PullConsumer, pull},
    stream::{ConsumerError, ConsumerErrorKind, Stream},
};

/// How long an ephemeral reader outlives its last use, should it not be deleted. Seat
/// grants omit `CONSUMER.DELETE` (a subject cannot limit it to a seat's own readers), so
/// on most hubs this is how long every read holds a consumer slot.
pub(crate) const READER_IDLE: Duration = Duration::from_secs(5);

/// Pauses, in milliseconds, between attempts to open a reader at the consumer limit.
/// Together they outlast [`READER_IDLE`], so a finished reader's slot comes free.
const LIMIT_PAUSES_MS: [u64; 8] = [100, 200, 400, 800, 1600, 2000, 2000, 2000];

/// Create a reader on `stream`, waiting out the consumer limit (JetStream 10026).
pub(crate) async fn open<I>(
    stream: &Stream<I>,
    config: pull::Config,
) -> Result<PullConsumer, ConsumerError> {
    // Boxed: callers' futures are deep, and unboxed this overflows a test thread's stack.
    Box::pin(past_the_limit(|| stream.create_consumer(config.clone()))).await
}

/// `create` again after each pause while it is refused at the consumer limit; any other
/// answer, and the last refusal, is returned.
async fn past_the_limit<T, F>(mut create: impl FnMut() -> F) -> Result<T, ConsumerError>
where
    F: Future<Output = Result<T, ConsumerError>>,
{
    for pause in LIMIT_PAUSES_MS {
        match create().await {
            Err(e) if at_limit(&e) => {
                tracing::debug!("no consumer slot for a reader, retrying in {pause} ms: {e}");
                tokio::time::sleep(Duration::from_millis(pause)).await;
            }
            answer => return answer,
        }
    }
    create().await
}

fn at_limit(e: &ConsumerError) -> bool {
    matches!(
        e.kind(),
        ConsumerErrorKind::JetStream(api) if api.error_code() == ErrorCode::MAXIMUM_CONSUMERS_LIMIT
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(code: u64) -> ConsumerError {
        let api = serde_json::from_value(serde_json::json!({
            "code": 400, "err_code": code, "description": "refused"
        }))
        .unwrap();
        ConsumerErrorKind::JetStream(api).into()
    }

    /// Run `past_the_limit` against a hub that refuses `refusals` times with `code`.
    async fn run(code: u64, refusals: usize) -> (bool, usize, Duration) {
        let started = tokio::time::Instant::now();
        let mut calls = 0;
        let answer = past_the_limit(|| {
            calls += 1;
            let refused = calls <= refusals;
            async move { if refused { Err(refusal(code)) } else { Ok(()) } }
        })
        .await;
        (answer.is_ok(), calls, started.elapsed())
    }

    #[tokio::test(start_paused = true)]
    async fn a_reader_refused_at_the_limit_is_retried_until_a_slot_is_free() {
        let (ok, calls, waited) = run(10026, 3).await;
        assert_eq!((ok, calls), (true, 4));
        assert_eq!(waited, Duration::from_millis(100 + 200 + 400));
    }

    #[tokio::test(start_paused = true)]
    async fn the_retries_end_after_outlasting_an_idle_reader() {
        let (ok, calls, waited) = run(10026, usize::MAX).await;
        assert_eq!((ok, calls), (false, LIMIT_PAUSES_MS.len() + 1));
        assert!(waited > READER_IDLE, "{waited:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn another_refusal_is_not_retried() {
        let (ok, calls, waited) = run(10059, 1).await;
        assert_eq!((ok, calls, waited), (false, 1, Duration::ZERO));
    }
}
