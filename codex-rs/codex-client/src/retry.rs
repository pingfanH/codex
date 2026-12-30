use crate::RequestTelemetry;
use codex_http_client::Request;
use codex_http_client::RetryAfter;
use codex_http_client::TransportError;
use rand::Rng;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct RetryPolicy {
    pub max_attempts: u64,
    pub base_delay: Duration,
    pub retry_on: RetryOn,
    pub retry_429_cooldown: Option<Retry429Cooldown>,
}

/// Additional retry cycles available after HTTP 429 exhausts a request retry budget.
#[derive(Debug, Clone, Copy)]
pub struct Retry429Cooldown {
    pub max_cycles: u64,
    pub delay: Duration,
}

#[derive(Debug, Clone)]
pub struct RetryOn {
    pub retry_429: bool,
    pub retry_5xx: bool,
    pub retry_transport: bool,
}

impl RetryOn {
    pub fn should_retry(&self, err: &TransportError, attempt: u64, max_attempts: u64) -> bool {
        if attempt >= max_attempts {
            return false;
        }
        match err {
            TransportError::Http { status, .. } => {
                (self.retry_429 && status.as_u16() == 429)
                    || (self.retry_5xx && status.is_server_error())
            }
            TransportError::Timeout
            | TransportError::Connection(_)
            | TransportError::Network(_) => self.retry_transport,
            TransportError::Build(_)
            | TransportError::RetryLimit
            | TransportError::Policy(_)
            | TransportError::ResponseTooLarge { .. } => false,
        }
    }
}

pub fn backoff(base: Duration, attempt: u64) -> Duration {
    if attempt == 0 {
        return base;
    }
    let exp = 2u64.saturating_pow(attempt as u32 - 1);
    let millis = base.as_millis() as u64;
    let raw = millis.saturating_mul(exp);
    let jitter: f64 = rand::rng().random_range(0.9..1.1);
    Duration::from_millis((raw as f64 * jitter) as u64)
}

/// Identifies a retry path and its associated trace-event layer.
#[derive(Debug, Clone, Copy)]
pub enum RetryOperation {
    HttpRequest,
    Sampling,
    RemoteCompactionV2,
}

/// Emits retry telemetry at the caller's source location without adding it to normal OTEL logs.
#[macro_export]
macro_rules! record_retry {
    ($attempt:expr, $delay:expr, $operation:expr $(,)?) => {{
        let (layer, operation) = match $operation {
            $crate::RetryOperation::HttpRequest => ("http", "request"),
            $crate::RetryOperation::Sampling => ("stream", "sampling"),
            $crate::RetryOperation::RemoteCompactionV2 => ("stream", "remote_compaction_v2"),
        };

        ::tracing::event!(
            target: "codex_otel.trace_safe",
            ::tracing::Level::TRACE,
            event.name = "codex.retry",
            retry.attempt = $attempt,
            retry.delay_ms = ($delay).as_millis() as u64,
            retry.layer = layer,
            retry.operation = operation,
        );
    }};
}

pub async fn run_with_retry<T, F, Fut>(
    policy: RetryPolicy,
    make_req: impl FnMut() -> Request,
    op: F,
) -> Result<T, TransportError>
where
    F: Fn(Request, u64) -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    run_with_retry_with_telemetry(policy, None, make_req, op).await
}

pub async fn run_with_retry_with_telemetry<T, F, Fut>(
    policy: RetryPolicy,
    telemetry: Option<Arc<dyn RequestTelemetry>>,
    make_req: impl FnMut() -> Request,
    op: F,
) -> Result<T, TransportError>
where
    F: Fn(Request, u64) -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    run_with_retry_if(policy, telemetry, make_req, op, |_| true).await
}

/// Runs request retries while allowing the API layer to exclude terminal provider errors.
pub async fn run_with_retry_if<T, F, Fut>(
    policy: RetryPolicy,
    telemetry: Option<Arc<dyn RequestTelemetry>>,
    mut make_req: impl FnMut() -> Request,
    op: F,
    should_retry: impl Fn(&TransportError) -> bool,
) -> Result<T, TransportError>
where
    F: Fn(Request, u64) -> Fut,
    Fut: Future<Output = Result<T, TransportError>>,
{
    let mut attempt = 0_u64;
    let mut cycle_attempt = 0_u64;
    let mut cooldown_cycles = 0_u64;
    loop {
        let req = make_req();
        let err = match op(req, attempt).await {
            Ok(resp) => return Ok(resp),
            Err(err) => err,
        };
        if err.retries_disabled() || !should_retry(&err) {
            return Err(err);
        }
        let retry_after = err.retry_after();
        let is_429 = matches!(&err, TransportError::Http { status, .. } if status.as_u16() == 429);
        let cooldown = policy.retry_429_cooldown.filter(|cooldown| {
            policy.retry_on.retry_429
                && policy.max_attempts > 0
                && is_429
                && cooldown_cycles < cooldown.max_cycles
        });
        let (delay, active_cooldown) =
            if policy
                .retry_on
                .should_retry(&err, cycle_attempt, policy.max_attempts)
            {
                cycle_attempt += 1;
                (
                    retry_after
                        .map(RetryAfter::remaining_delay)
                        .unwrap_or_else(|| backoff(policy.base_delay, cycle_attempt)),
                    None,
                )
            } else if let Some(cooldown) = cooldown {
                cooldown_cycles += 1;
                cycle_attempt = 0;
                let delay = cooldown.delay.max(
                    retry_after
                        .map(RetryAfter::remaining_delay)
                        .unwrap_or_default(),
                );
                tracing::info!(
                    cooldown_cycle = cooldown_cycles,
                    max_cooldown_cycles = cooldown.max_cycles,
                    ?delay,
                    "HTTP 429 request retries exhausted; cooling down before another retry cycle"
                );
                (delay, Some(cooldown))
            } else {
                return Err(err);
            };
        // Request telemetry keeps a monotonically increasing attempt across cycles.
        attempt = attempt.saturating_add(1);
        crate::record_retry!(attempt, delay, RetryOperation::HttpRequest);
        let deadline = if active_cooldown.is_some() {
            tokio::time::Instant::now() + delay
        } else {
            retry_after
                .map(RetryAfter::deadline)
                .unwrap_or_else(|| tokio::time::Instant::now() + delay)
        };
        if is_429 && let Some(telemetry) = telemetry.as_ref() {
            loop {
                let now = tokio::time::Instant::now();
                let remaining = deadline.saturating_duration_since(now);
                if let Some(cooldown) = active_cooldown {
                    telemetry.on_retry_cooldown(
                        cooldown_cycles,
                        cooldown.max_cycles,
                        policy.max_attempts,
                        remaining,
                    );
                } else {
                    telemetry.on_retry_429(cycle_attempt, policy.max_attempts, remaining);
                }
                if remaining.is_zero() {
                    break;
                }
                tokio::time::sleep_until(deadline.min(now + Duration::from_secs(1))).await;
            }
        } else {
            tokio::time::sleep_until(deadline).await;
        }
    }
}
