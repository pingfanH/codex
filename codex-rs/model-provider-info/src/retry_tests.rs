use crate::ModelProviderInfo;
use codex_client::Request;
use codex_client::RequestTelemetry;
use codex_client::RetryPolicy;
use codex_client::run_with_retry;
use codex_client::run_with_retry_with_telemetry;
use codex_http_client::RetryAfter;
use codex_http_client::TransportError;
use http::Method;
use http::StatusCode;
use pretty_assertions::assert_eq;
use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;

fn policy(retries: u64, max_cycles: u64, cooldown_ms: u64, base_delay_ms: u64) -> RetryPolicy {
    ModelProviderInfo {
        retry_429: Some(true),
        request_max_retries: Some(retries),
        request_retry_delay_ms: Some(base_delay_ms),
        retry_429_cooldown_ms: Some(cooldown_ms),
        retry_429_max_cycles: Some(max_cycles),
        ..Default::default()
    }
    .to_api_provider(/*auth_mode*/ None)
    .unwrap()
    .retry
    .to_policy()
}

fn request() -> Request {
    Request::new(Method::POST, "http://localhost/v1/responses".into())
}

fn http_error(status: StatusCode, retry_after: Option<Duration>) -> TransportError {
    TransportError::Http {
        status,
        url: None,
        headers: None,
        body: Some("upstream error".into()),
        retry_after: retry_after.and_then(RetryAfter::from_delay),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct CooldownNotice {
    cycle: u64,
    max_cycles: u64,
    retries_per_cycle: u64,
    remaining: Duration,
}

#[derive(Default)]
struct CooldownTelemetry {
    notices: Mutex<Vec<CooldownNotice>>,
    retries: Mutex<Vec<(u64, u64, Duration)>>,
}

impl RequestTelemetry for CooldownTelemetry {
    fn on_retry_429(&self, attempt: u64, max_attempts: u64, remaining: Duration) {
        self.retries
            .lock()
            .unwrap()
            .push((attempt, max_attempts, remaining));
    }

    fn on_request(
        &self,
        _attempt: u64,
        _status: Option<StatusCode>,
        _error: Option<&TransportError>,
        _duration: Duration,
    ) {
    }

    fn on_retry_cooldown(
        &self,
        cycle: u64,
        max_cycles: u64,
        retries_per_cycle: u64,
        remaining: Duration,
    ) {
        self.notices.lock().unwrap().push(CooldownNotice {
            cycle,
            max_cycles,
            retries_per_cycle,
            remaining,
        });
    }
}

#[tokio::test(start_paused = true)]
async fn ordinary_429_retries_report_countdown_and_respect_the_server_deadline() {
    let telemetry = Arc::new(CooldownTelemetry::default());
    let started = Instant::now();
    run_with_retry_with_telemetry(
        policy(1, 0, 0, 30_000),
        Some(telemetry.clone()),
        request,
        |_, attempt| {
            std::future::ready(if attempt == 0 {
                Err(http_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    Some(Duration::from_secs(3)),
                ))
            } else {
                assert_eq!(attempt, 1);
                assert_eq!(Instant::now() - started, Duration::from_secs(3));
                assert_eq!(
                    telemetry.retries.lock().unwrap().last().unwrap().2,
                    Duration::ZERO
                );
                Ok(())
            })
        },
    )
    .await
    .unwrap();
    assert_eq!(
        *telemetry.retries.lock().unwrap(),
        (0..=3)
            .rev()
            .map(|seconds| (1, 1, Duration::from_secs(seconds)))
            .collect::<Vec<_>>(),
    );
    assert!(telemetry.notices.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn disabled_or_exhausted_429_retries_do_not_report_another_retry() {
    for (enabled, budget, expected_requests) in [(false, 2, 1), (true, 0, 1), (true, 2, 3)] {
        let telemetry = Arc::new(CooldownTelemetry::default());
        let attempts = Mutex::new(0);
        let mut retry_policy = policy(budget, 0, 0, 0);
        retry_policy.retry_on.retry_429 = enabled;
        let error = run_with_retry_with_telemetry(
            retry_policy,
            Some(telemetry.clone()),
            request,
            |_, _| {
                *attempts.lock().unwrap() += 1;
                std::future::ready(Err::<(), _>(http_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    None,
                )))
            },
        )
        .await
        .unwrap_err();
        assert!(
            matches!(error, TransportError::Http { status, .. } if status == StatusCode::TOO_MANY_REQUESTS)
        );
        assert_eq!(*attempts.lock().unwrap(), expected_requests);
        assert_eq!(
            telemetry.retries.lock().unwrap().len() as u64,
            expected_requests - 1
        );
    }
}

#[tokio::test(start_paused = true)]
async fn cancelling_an_ordinary_429_retry_stops_the_countdown_and_requests() {
    let telemetry = Arc::new(CooldownTelemetry::default());
    let attempts = Mutex::new(0);
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        run_with_retry_with_telemetry(
            policy(1, 0, 0, 60_000),
            Some(telemetry.clone()),
            request,
            |_, _| {
                *attempts.lock().unwrap() += 1;
                std::future::ready(Err::<(), _>(http_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    None,
                )))
            },
        ),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(*attempts.lock().unwrap(), 1);
    let notice_count = telemetry.retries.lock().unwrap().len();
    assert!(notice_count > 0);
    tokio::time::advance(Duration::from_secs(120)).await;
    tokio::task::yield_now().await;
    assert_eq!(*attempts.lock().unwrap(), 1);
    assert_eq!(telemetry.retries.lock().unwrap().len(), notice_count);
}

#[test]
fn cooldown_defaults_to_sixty_seconds_when_cycles_are_enabled() {
    let provider = ModelProviderInfo {
        retry_429: Some(true),
        retry_429_max_cycles: Some(2),
        ..Default::default()
    };
    let cooldown = provider
        .to_api_provider(/*auth_mode*/ None)
        .unwrap()
        .retry
        .retry_429_cooldown
        .unwrap();
    assert_eq!(cooldown.max_cycles, 2);
    assert_eq!(cooldown.delay, Duration::from_secs(60));
}

#[tokio::test(start_paused = true)]
async fn cooldown_cycles_restore_the_same_retry_budget_and_restart_backoff() {
    let attempts = Mutex::new(Vec::new());
    let error = run_with_retry(policy(2, 2, 10_000, 1_000), request, |_, attempt| {
        attempts.lock().unwrap().push((attempt, Instant::now()));
        std::future::ready(Err::<(), _>(http_error(
            StatusCode::TOO_MANY_REQUESTS,
            None,
        )))
    })
    .await
    .unwrap_err();
    assert!(matches!(error, TransportError::Http { status, body, .. }
        if status == StatusCode::TOO_MANY_REQUESTS && body.as_deref() == Some("upstream error")));
    let attempts = attempts.into_inner().unwrap();
    assert_eq!(attempts.len(), 9);
    assert_eq!(
        attempts
            .iter()
            .map(|(attempt, _)| *attempt)
            .collect::<Vec<_>>(),
        (0..9).collect::<Vec<_>>()
    );
    for index in 1..attempts.len() {
        let elapsed = attempts[index].1 - attempts[index - 1].1;
        match index % 3 {
            0 => assert_eq!(elapsed, Duration::from_secs(10)),
            1 => assert!(
                (Duration::from_millis(900)..=Duration::from_millis(1_100)).contains(&elapsed)
            ),
            _ => assert!(
                (Duration::from_millis(1_800)..=Duration::from_millis(2_200)).contains(&elapsed)
            ),
        }
    }
    assert_eq!(Instant::now(), attempts.last().unwrap().1);
}

#[tokio::test(start_paused = true)]
async fn cooldown_only_restarts_enabled_429_requests_with_a_nonzero_retry_budget() {
    for (status, retry_429, retries, cycles, expected) in [
        (429, false, 1, 2, 1),
        (429, true, 0, 2, 1),
        (429, true, 1, 0, 2),
        (429, true, 1, 2, 6),
        (503, true, 1, 2, 2),
        (400, true, 1, 2, 1),
    ] {
        let mut policy = policy(retries, cycles, 0, 0);
        policy.retry_on.retry_429 = retry_429;
        let attempts = Mutex::new(0);
        let error = run_with_retry(policy, request, |_, _| {
            *attempts.lock().unwrap() += 1;
            std::future::ready(Err::<(), _>(http_error(
                StatusCode::from_u16(status).unwrap(),
                None,
            )))
        })
        .await
        .unwrap_err();
        assert!(matches!(error, TransportError::Http { .. }));
        assert_eq!(attempts.into_inner().unwrap(), expected);
    }
}

#[tokio::test(start_paused = true)]
async fn cooldown_waits_for_the_longer_of_server_advice_and_configured_delay() {
    for (server_delay, expected) in [(2, 5), (7, 7)] {
        let started = Instant::now();
        let result = run_with_retry(policy(1, 3, 5_000, 0), request, |_, attempt| {
            std::future::ready(match attempt {
                0 => Err(http_error(StatusCode::TOO_MANY_REQUESTS, None)),
                1 => Err(http_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    Some(Duration::from_secs(server_delay)),
                )),
                2 => Ok(()),
                _ => panic!("retried after recovery"),
            })
        })
        .await;
        assert!(result.is_ok());
        assert_eq!(Instant::now() - started, Duration::from_secs(expected));
    }
}

#[tokio::test(start_paused = true)]
async fn cooldown_reports_the_countdown_and_resumption_before_retrying() {
    let telemetry = Arc::new(CooldownTelemetry::default());
    let started = Instant::now();
    let result = run_with_retry_with_telemetry(
        policy(1, 2, 3_000, 0),
        Some(telemetry.clone()),
        request,
        |_, attempt| {
            std::future::ready(if attempt < 2 {
                Err(http_error(StatusCode::TOO_MANY_REQUESTS, None))
            } else {
                assert_eq!(attempt, 2);
                assert_eq!(
                    telemetry.notices.lock().unwrap().last().unwrap().remaining,
                    Duration::ZERO
                );
                Ok(())
            })
        },
    )
    .await;
    assert!(result.is_ok());
    assert_eq!(Instant::now() - started, Duration::from_secs(3));
    assert_eq!(
        *telemetry.notices.lock().unwrap(),
        (0..=3)
            .rev()
            .map(|seconds| CooldownNotice {
                cycle: 1,
                max_cycles: 2,
                retries_per_cycle: 1,
                remaining: Duration::from_secs(seconds),
            })
            .collect::<Vec<_>>(),
    );
}

#[tokio::test(start_paused = true)]
async fn cancelling_a_cooldown_stops_both_the_countdown_and_further_requests() {
    let telemetry = Arc::new(CooldownTelemetry::default());
    let attempts = Mutex::new(0);
    let result = tokio::time::timeout(
        Duration::from_secs(2),
        run_with_retry_with_telemetry(
            policy(1, 2, 60_000, 0),
            Some(telemetry.clone()),
            request,
            |_, _| {
                *attempts.lock().unwrap() += 1;
                std::future::ready(Err::<(), _>(http_error(
                    StatusCode::TOO_MANY_REQUESTS,
                    None,
                )))
            },
        ),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(*attempts.lock().unwrap(), 2);
    let notice_count = telemetry.notices.lock().unwrap().len();
    assert!(notice_count > 0);
    assert!(
        telemetry
            .notices
            .lock()
            .unwrap()
            .iter()
            .all(|notice| !notice.remaining.is_zero())
    );
    tokio::time::advance(Duration::from_secs(120)).await;
    tokio::task::yield_now().await;
    assert_eq!(*attempts.lock().unwrap(), 2);
    assert_eq!(telemetry.notices.lock().unwrap().len(), notice_count);
}
