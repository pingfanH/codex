use std::time::Duration;

use codex_model_provider_info::OPENAI_PROVIDER_ID;
use codex_model_provider_info::built_in_model_providers;
use codex_model_provider_info::merge_configured_model_providers;

use super::ConfigToml;

#[test]
fn builtin_openai_retry_settings_keep_the_existing_endpoint_and_auth() {
    let config: ConfigToml = toml::from_str(
        r#"
openai_base_url = "http://127.0.0.1:10100/v1"

[model_providers.openai]
request_max_retries = 4
request_retry_delay_ms = 1000
retry_429 = true
retry_429_cooldown_ms = 30000
retry_429_max_cycles = 1
"#,
    )
    .expect("parse the built-in provider's retry settings");
    let providers = merge_configured_model_providers(
        built_in_model_providers(config.openai_base_url.clone()),
        config.model_providers,
    )
    .expect("apply retry settings");
    let info = &providers[OPENAI_PROVIDER_ID];
    let provider = info.to_api_provider(/*auth_mode*/ None).unwrap();
    assert_eq!(Some(provider.base_url), config.openai_base_url);
    assert!(info.requires_openai_auth);
    assert!(info.supports_websockets);
    assert!(provider.retry.retry_429);
    assert_eq!(provider.retry.max_attempts, 4);
    assert_eq!(provider.retry.base_delay, Duration::from_secs(1));
    let cooldown = provider.retry.retry_429_cooldown.expect("enabled cooldown");
    assert_eq!(cooldown.max_cycles, 1);
    assert_eq!(cooldown.delay, Duration::from_secs(30));
}

#[test]
fn builtin_openai_retry_settings_do_not_allow_auth_overrides() {
    let result = toml::from_str::<ConfigToml>(
        r#"
[model_providers.openai]
retry_429 = true
env_key = "CUSTOM_TOKEN"
"#,
    );
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("reserved built-in provider IDs")
    );
}
