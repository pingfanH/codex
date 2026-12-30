# Configuration

For basic configuration instructions, see [this documentation](https://developers.openai.com/codex/config-basic).

For advanced configuration instructions, see [this documentation](https://developers.openai.com/codex/config-advanced).

For a full configuration reference, see [this documentation](https://developers.openai.com/codex/config-reference).

## HTTP request retries

Configure HTTP request retries for a custom provider in `config.toml`:

```toml
model_provider = "openai-custom"

[model_providers.openai-custom]
name = "OpenAI with HTTP retries"
base_url = "https://api.openai.com/v1"
env_key = "OPENAI_API_KEY"
request_max_retries = 8
retry_429 = true
request_retry_delay_ms = 1000
retry_429_cooldown_ms = 60000
retry_429_max_cycles = 3
```

For the built-in OpenAI provider, set the same retry fields under
`[model_providers.openai]`. This preserves the existing login, provider ID, and
the endpoint selected by `openai_base_url`.

`retry_429` enables retries for HTTP 429 (Too Many Requests) responses and
defaults to `true`. Set it to `false` to disable automatic HTTP 429 retries.
`request_max_retries` limits the number of retries after
the initial request (default: 4, maximum: 100); setting it to `0` disables
HTTP request retries, including 429 retries.

`request_retry_delay_ms` sets the base delay for HTTP request retries in
milliseconds (default: 200). The delay doubles for each subsequent retry and
includes jitter of up to 10%. A valid server `Retry-After` header takes
precedence over this delay. These settings apply to HTTP request retries;
`stream_max_retries` controls stream reconnection attempts separately.

During a conversation request, HTTP 429 retries display the remaining wait
and retry count, including waits requested by `Retry-After`. The countdown
updates once per second, and the turn can be cancelled while waiting.
With the default settings and no server advice, the four retry delays are
approximately 200 ms, 400 ms, 800 ms, and 1600 ms. After the configured retry
budget is exhausted, a persistent 429 still ends the turn unless additional
cooldown cycles are enabled below.

WebSocket 429 error frames without `Retry-After` also retry when `retry_429`
is enabled, using `request_retry_delay_ms` for backoff and `stream_max_retries`
for their retry budget. These retries display the wait and attempt count too.
Explicit quota, billing, usage-limit, and Flex errors remain terminal.
An HTTP response with `x-should-retry: false` also stops automatic retries, even
when it carries `Retry-After`. If a proxy reports `upstream_reset_replay_refused`
as HTTP 429, Codex reports the dropped upstream connection and does not resend
the request, which the upstream may already have processed.

For Responses streams that report an upstream disconnect (`upstream_reset`
or `adapter_eof`), Codex shows the retry delay and attempt number. When the
provider gives no retry timing, the delay starts at about one second, doubles
with jitter, and stops growing at 30 seconds. `stream_max_retries` still limits
the number of retries.

If a round exhausts `request_max_retries` and the last response is HTTP 429,
`retry_429_max_cycles` allows additional rounds after a cooldown. It defaults
to `0`, which disables cooldown cycles. Each additional round starts with a
fresh request and the same `request_max_retries` limit; its exponential
backoff restarts from `request_retry_delay_ms`.

`retry_429_cooldown_ms` sets the cooldown in milliseconds (default: 60000).
The client waits for the longer of this cooldown and the server's
`Retry-After`. Other failures do not start a cooldown cycle. Setting
`retry_429 = false` or `request_max_retries = 0` disables these cycles.

For example, `request_max_retries = 10` and `retry_429_max_cycles = 3`
allow one initial round and three additional rounds, each with at most
11 requests, for at most 44 HTTP requests in one request retry operation.
The normal stream retry budget remains separate.

During conversation and compaction requests, the UI displays the remaining
cooldown time, the current retry cycle and its configured limit. The
countdown updates once per second and changes to a retrying status when
the next round starts. The turn can be cancelled while waiting.

## Lifecycle hooks

Admins can set top-level `allow_managed_hooks_only = true` in
`requirements.toml` to ignore user, project, and session hook configs while
still allowing managed hooks from requirements and managed config layers. This
setting is only supported in `requirements.toml`; putting it in `config.toml`
does not enable managed-hooks-only mode.
