use super::bound_plugin_list_response;
use codex_app_server_protocol::PluginListResponse;
use pretty_assertions::assert_eq;
use serde_json::json;

fn catalog() -> PluginListResponse {
    let remote = json!({
        "id": "remote@catalog",
        "name": "remote",
        "source": { "type": "remote" },
        "installed": false,
        "enabled": false,
        "installPolicy": "AVAILABLE",
        "authPolicy": "ON_INSTALL",
        "interface": {
            "shortDescription": "Find this plugin",
            "longDescription": "A".repeat(4096),
            "capabilities": [],
            "defaultPrompt": ["Try this"],
            "screenshots": [],
            "screenshotUrls": ["https://example.com/preview.png"]
        },
        "keywords": ["tag"]
    });
    let mut installed = remote.clone();
    installed["id"] = json!("installed@catalog");
    installed["name"] = json!("installed");
    installed["installed"] = json!(true);
    installed["enabled"] = json!(true);
    serde_json::from_value(json!({
        "marketplaces": [{ "name": "catalog", "plugins": [remote, installed] }],
        "marketplaceLoadErrors": [],
        "featuredPluginIds": ["remote@catalog"]
    }))
    .expect("valid plugin list fixture")
}

#[test]
fn catalog_preserves_full_metadata_when_it_fits() {
    let response = catalog();
    let bytes = serde_json::to_vec(&response)
        .expect("serialize catalog")
        .len();
    assert_eq!(
        bound_plugin_list_response(response.clone(), bytes),
        Ok(response)
    );
}

#[test]
fn oversized_catalog_preserves_entries_and_installed_details() {
    let response = catalog();
    let bytes = serde_json::to_vec(&response)
        .expect("serialize catalog")
        .len();
    let projected =
        bound_plugin_list_response(response.clone(), bytes - 1).expect("projected catalog fits");
    assert_eq!(projected.featured_plugin_ids, response.featured_plugin_ids);
    let plugins = &projected.marketplaces[0].plugins;
    assert_eq!(plugins.len(), 2);
    assert_eq!(plugins[1], response.marketplaces[0].plugins[1]);
    assert_eq!(plugins[0].id, "remote@catalog");
    assert!(!plugins[0].installed);
    assert!(plugins[0].keywords.is_empty());
    let interface = plugins[0].interface.as_ref().expect("retained interface");
    assert_eq!(
        interface.short_description.as_deref(),
        Some("Find this plugin")
    );
    assert_eq!(interface.long_description, None);
    assert_eq!(interface.default_prompt, None);
    assert!(interface.screenshot_urls.is_empty());
}

#[test]
fn oversized_catalog_returns_rpc_error_when_projection_cannot_fit() {
    let error =
        bound_plugin_list_response(catalog(), /*budget*/ 32).expect_err("neither catalog fits");
    assert!(error.message.contains("plugin/search"));
}
