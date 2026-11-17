use codex_http_client::TransportError;
use http::StatusCode;
use std::time::Duration;

/// API specific telemetry.
pub trait RequestTelemetry: Send + Sync {
    /// Called before each HTTP 429 retry, once per second while waiting, and with zero
    /// immediately before the next request. Attempts are counted within the current cycle.
    fn on_retry_429(&self, _attempt: u64, _max_attempts: u64, _remaining: Duration) {}

    /// Called at the start of a cooldown, once per second, and with zero when retrying resumes.
    fn on_retry_cooldown(
        &self,
        _cycle: u64,
        _max_cycles: u64,
        _retries_per_cycle: u64,
        _remaining: Duration,
    ) {
    }

    fn on_request(
        &self,
        attempt: u64,
        status: Option<StatusCode>,
        error: Option<&TransportError>,
        duration: Duration,
    );
}
