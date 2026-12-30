//! Shared retry and transport fallback decisions for Responses requests.
//! Content-filter guidance is recorded for sampling requests before retry decisions.
//! Server advice controls timing without extending configured retry limits.

use std::time::Duration;

use crate::client::ModelClientSession;
use crate::context::ContentFilterGuidance;
use crate::context::ContextualUserFragment;
use crate::session::session::Session;
use crate::session::step_context::StepContext;
use crate::session::turn_context::TurnContext;
use codex_client::RetryOperation;
use codex_features::Feature;
use codex_http_client::RetryAfter;
use codex_protocol::error::CodexErr;
use codex_protocol::error::CodexErrorDetails;
use codex_protocol::protocol::CodexErrorInfo;
use codex_protocol::protocol::EventMsg;
use codex_protocol::protocol::StreamErrorEvent;
use codex_protocol::protocol::WarningEvent;
use tokio::time::Instant;
use tracing::warn;

const INITIAL_CONNECTION_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_CONNECTION_RETRY_DELAY: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy)]
pub(crate) enum ResponsesStreamRequest {
    Sampling,
    RemoteCompactionV2,
}

pub(crate) struct ResponsesStreamRetryState {
    retries: u64,
    connection_retries: u64,
    connection_retry_delay: Duration,
}

impl Default for ResponsesStreamRetryState {
    fn default() -> Self {
        Self {
            retries: 0,
            connection_retries: 0,
            connection_retry_delay: INITIAL_CONNECTION_RETRY_DELAY,
        }
    }
}

/// Server retry advice retained after stream retries are exhausted. The turn ID
/// prevents a reused Guardian session from applying advice from an earlier review.
pub(crate) struct ExhaustedResponseRetry {
    pub(crate) turn_id: String,
    pub(crate) retry_at: Option<tokio::time::Instant>,
}

/// Returns `Ok(())` when the caller should retry the request loop, or the original error when
/// it is terminal or the retry budget is exhausted.
#[tracing::instrument(level = "trace", skip_all, fields(request = ?request))]
pub(crate) async fn handle_response_stream_error(
    retry_state: &mut ResponsesStreamRetryState,
    max_retries: u64,
    err: CodexErr,
    client_session: &mut ModelClientSession,
    sess: &Session,
    step_context: &StepContext,
    request: ResponsesStreamRequest,
) -> Result<(), CodexErr> {
    if err.retries_disabled() {
        return Err(err);
    }
    let turn_context = &step_context.turn;
    if matches!(request, ResponsesStreamRequest::Sampling)
        && matches!(err.details(), CodexErrorDetails::ContentFilter)
    {
        let model_info = &step_context.settings.model_info;
        let guidance = ContentFilterGuidance {
            text: codex_prompts::ResolvedModelMessages::from_model(model_info)
                .content_filter_guidance()
                .to_string(),
        };
        sess.record_conversation_items(
            turn_context,
            model_info,
            &[ContextualUserFragment::into(guidance)],
        )
        .await;
    }
    let operation = match request {
        ResponsesStreamRequest::Sampling => RetryOperation::Sampling,
        ResponsesStreamRequest::RemoteCompactionV2 => RetryOperation::RemoteCompactionV2,
    };
    let retry_count = retry_state.retries.saturating_add(1);
    let is_429 = matches!(err.details(), CodexErrorDetails::RetryLimit(error) if error.status == http::StatusCode::TOO_MANY_REQUESTS);
    let disconnect_reason = err.upstream_disconnect_reason();
    let delay = err.retry_delay(retry_count).or_else(|| {
        // WebSocket error frames bypass the HTTP request retry loop. A temporary
        // 429 without server advice still needs a local backoff and a stream retry.
        (is_429
            && matches!(request, ResponsesStreamRequest::Sampling)
            && sess.services.model_client.responses_websocket_enabled()
            && turn_context.provider.info().retry_429.unwrap_or(true))
        .then(|| {
            codex_client::backoff(
                turn_context.provider.info().request_retry_delay(),
                retry_count,
            )
        })
    });
    let Some(delay) = delay else {
        return Err(err);
    };
    let retry_after = err.retry_after();

    if turn_context
        .config
        .features
        .enabled(Feature::UnboundedConnectionRetries)
        && matches!(request, ResponsesStreamRequest::Sampling)
        && matches!(err.details(), CodexErrorDetails::ConnectionFailed(_))
        && !turn_context.session_source.is_internal()
        && !turn_context.provider.info().is_amazon_bedrock()
    {
        let retry_delay = retry_state.connection_retry_delay;
        warn!(
            turn_id = %turn_context.sub_id,
            error = %err,
            ?retry_delay,
            "stream connection failed; waiting to retry"
        );
        sess.notify_stream_error(turn_context, "Reconnecting... waiting for network", err)
            .await;
        retry_state.connection_retries = retry_state.connection_retries.saturating_add(1);
        codex_client::record_retry!(retry_state.connection_retries, retry_delay, operation);
        tokio::time::sleep(retry_delay).await;
        retry_state.connection_retry_delay = retry_delay
            .saturating_mul(2)
            .min(MAX_CONNECTION_RETRY_DELAY);
        return Ok(());
    }

    if retry_state.retries >= max_retries
        && (disconnect_reason.is_none() || max_retries > 0)
        && client_session.try_switch_fallback_transport(
            &turn_context.session_telemetry,
            turn_context.model_info(),
        )
    {
        // Changing transport must not bypass the server's retry deadline.
        if let Some(retry_after) = retry_after {
            tokio::time::sleep_until(retry_after.deadline()).await;
        }
        let message = if disconnect_reason.is_some() && retry_after.is_none() {
            format!(
                "Falling back from WebSockets to HTTPS in {}ms. {err:#}",
                delay.as_millis()
            )
        } else {
            format!("Falling back from WebSockets to HTTPS transport. {err:#}")
        };
        sess.send_event(turn_context, EventMsg::Warning(WarningEvent { message }))
            .await;
        if disconnect_reason.is_some() && retry_after.is_none() {
            tokio::time::sleep(delay).await;
        }
        retry_state.retries = 0;
        return Ok(());
    }

    if retry_state.retries < max_retries {
        retry_state.retries = retry_count;
        log_retry(request, turn_context, &err, retry_count, max_retries, delay);

        if is_429 {
            let now = Instant::now();
            let retry_at = retry_after.map(RetryAfter::deadline).unwrap_or(now + delay);
            codex_client::record_retry!(
                retry_count,
                retry_at.saturating_duration_since(now),
                operation,
            );
            loop {
                let now = Instant::now();
                let remaining = retry_at.saturating_duration_since(now);
                let message = if remaining.is_zero() {
                    format!("HTTP 429: retrying (attempt {retry_count}/{max_retries})")
                } else {
                    let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
                    format!(
                        "HTTP 429: retrying in {seconds}s (attempt {retry_count}/{max_retries})"
                    )
                };
                sess.send_event(
                    turn_context,
                    EventMsg::StreamError(StreamErrorEvent {
                        message,
                        additional_details: Some(err.to_string()),
                        codex_error_info: Some(CodexErrorInfo::ResponseStreamDisconnected {
                            http_status_code: Some(429),
                        }),
                    }),
                )
                .await;
                if remaining.is_zero() {
                    break;
                }
                tokio::time::sleep_until(retry_at.min(now + Duration::from_secs(1))).await;
            }
            return Ok(());
        }

        // In release builds, hide the first websocket retry notification to reduce noisy
        // transient reconnect messages. In debug builds, keep full visibility for diagnosis.
        let report_error = disconnect_reason.is_some()
            || retry_count > 1
            || cfg!(debug_assertions)
            || !sess.services.model_client.responses_websocket_enabled();
        let now = Instant::now();
        let retry_at = retry_after.map(RetryAfter::deadline).unwrap_or(now + delay);
        let delay = retry_at.saturating_duration_since(now);
        if report_error {
            // Surface retry information to any UI/front-end so the user understands what is
            // happening instead of staring at a seemingly frozen screen.
            sess.notify_stream_error(
                turn_context,
                stream_retry_message(disconnect_reason, retry_count, max_retries, delay),
                err,
            )
            .await;
        }
        codex_client::record_retry!(retry_count, delay, operation);
        tokio::time::sleep_until(retry_at).await;
        return Ok(());
    }

    sess.services
        .thread_extension_data
        .insert(ExhaustedResponseRetry {
            turn_id: turn_context.sub_id.clone(),
            retry_at: retry_after.map(RetryAfter::deadline),
        });
    Err(err)
}

pub(crate) fn stream_retry_message(
    disconnect_reason: Option<&str>,
    retry_count: u64,
    max_retries: u64,
    delay: Duration,
) -> String {
    if let Some(reason) = disconnect_reason {
        format!(
            "Connection lost ({reason}): retrying in {}ms (attempt {retry_count}/{max_retries})",
            delay.as_millis()
        )
    } else {
        format!("Reconnecting... {retry_count}/{max_retries}")
    }
}

fn log_retry(
    request: ResponsesStreamRequest,
    turn_context: &TurnContext,
    err: &CodexErr,
    retries: u64,
    max_retries: u64,
    delay: Duration,
) {
    match request {
        ResponsesStreamRequest::Sampling => {
            warn!(
                turn_id = %turn_context.sub_id,
                retries,
                max_retries,
                sampling_error = %err,
                "stream disconnected - retrying sampling request ({retries}/{max_retries} in {delay:?})...",
            );
        }
        ResponsesStreamRequest::RemoteCompactionV2 => {
            warn!(
                turn_id = %turn_context.sub_id,
                retries,
                max_retries,
                compact_error = %err,
                "remote compaction v2 stream failed; retrying request after delay"
            );
        }
    }
}

#[cfg(test)]
#[path = "responses_retry_tests.rs"]
mod tests;
