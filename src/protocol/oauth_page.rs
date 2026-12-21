use crate::core::state::AppState;
use std::collections::BTreeMap;

use super::html::{escape, render_template};

const TEMPLATE: &str = include_str!("../../assets/oauth-authorize.html");
const UNKNOWN_CLIENT: &str = "MCP client";
const ALLOWED_HIDDEN_OAUTH_PARAMS: &[&str] = &[
    "client_id",
    "code_challenge",
    "code_challenge_method",
    "redirect_uri",
    "resource",
    "response_type",
    "scope",
    "state",
];

/// Shared stylesheet for the OAuth consent page and password-only Dashboard login.
/// Keep a single source for both experiences so their visual design cannot drift.
pub(super) fn shared_auth_styles() -> &'static str {
    TEMPLATE
        .split_once("<style>")
        .expect("authorization stylesheet")
        .1
        .split_once("</style>")
        .expect("authorization stylesheet end")
        .0
}

pub(super) fn render(
    state: &AppState,
    params: &BTreeMap<String, String>,
    error: Option<&str>,
    favicon_path: &str,
    authorize_path: &str,
) -> String {
    let hidden_inputs = params
        .iter()
        .filter(|(key, _)| ALLOWED_HIDDEN_OAUTH_PARAMS.contains(&key.as_str()))
        .map(|(key, value)| {
            format!(
                r#"<input type="hidden" name="{}" value="{}">"#,
                escape(key),
                escape(value)
            )
        })
        .collect::<Vec<_>>()
        .join("\n");

    let client_id = params
        .get("client_id")
        .map(String::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("Client ID not provided");
    let client_name = {
        let oauth = state
            .oauth
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        oauth
            .client_name(client_id)
            .filter(|value| !value.trim().is_empty())
            .map(ToOwned::to_owned)
    }
    .unwrap_or_else(|| UNKNOWN_CLIENT.to_string());
    let redirect_uri = params
        .get("redirect_uri")
        .map(String::as_str)
        .filter(|value| !value.is_empty())
        .unwrap_or("Redirect URI not provided");
    let scope = params
        .get("scope")
        .cloned()
        .unwrap_or_else(|| state.config.server.oauth_scopes.join(" "));
    let scope_chips = render_scope_chips(&scope);
    let error_block = error
        .map(|message| {
            format!(
                r#"<div class="error" role="alert">{}</div>"#,
                escape(message)
            )
        })
        .unwrap_or_default();

    let server_name = escape(&state.config.server.name);
    let client_name_escaped = escape(&client_name);
    let client_id_escaped = escape(client_id);
    let redirect_uri_escaped = escape(redirect_uri);
    let favicon_path_escaped = escape(favicon_path);
    let authorize_path_escaped = escape(authorize_path);
    let aria_invalid = if error.is_some() { "true" } else { "false" };

    render_template(
        TEMPLATE,
        &[
            ("@@SERVER_NAME@@", &server_name),
            ("@@CLIENT_NAME@@", &client_name_escaped),
            ("@@CLIENT_ID@@", &client_id_escaped),
            ("@@REDIRECT_URI@@", &redirect_uri_escaped),
            ("@@FAVICON_PATH@@", &favicon_path_escaped),
            ("@@SCOPE_CHIPS@@", &scope_chips),
            ("@@AUTHORIZE_PATH@@", &authorize_path_escaped),
            ("@@HIDDEN_INPUTS@@", &hidden_inputs),
            ("@@ERROR_BLOCK@@", &error_block),
            ("@@ARIA_INVALID@@", aria_invalid),
        ],
    )
}

fn render_scope_chips(scope: &str) -> String {
    let chips = scope
        .split_whitespace()
        .map(|item| format!(r#"<span class="scope-chip">{}</span>"#, escape(item)))
        .collect::<Vec<_>>();

    if chips.is_empty() {
        r#"<span class="scope-chip">No scopes requested</span>"#.to_string()
    } else {
        chips.join("")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::Config;
    use tempfile::tempdir;

    #[test]
    fn renders_registered_client_and_error_without_echoing_secrets() {
        let temp = tempdir().expect("temporary directory");
        let mut config = Config::default();
        config.server.name = "Target <Ops>".to_string();
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = false;
        let state = AppState::new(config).expect("state initializes");
        let client = state
            .oauth
            .lock()
            .unwrap()
            .register_client(
                Some("ChatGPT <Desktop>".to_string()),
                vec!["https://chatgpt.com/connector/oauth/callback".to_string()],
            )
            .expect("client registers");

        let mut params = BTreeMap::new();
        params.insert("client_id".to_string(), client.client_id);
        params.insert("scope".to_string(), "mcp:tools files:read".to_string());
        params.insert(
            "redirect_uri".to_string(),
            "https://chatgpt.com/connector/oauth/callback".to_string(),
        );
        params.insert("password".to_string(), "do-not-render".to_string());
        params.insert("decision".to_string(), "approve".to_string());

        let page = render(
            &state,
            &params,
            Some("Invalid <password>. Please try again."),
            "/favicon.ico",
            "/oauth/authorize",
        );

        assert!(page.contains("Connect ChatGPT &lt;Desktop&gt;"));
        assert!(page.contains("Target &lt;Ops&gt;"));
        assert!(page.contains("class=\"scope-chip\">mcp:tools"));
        assert!(page.contains("class=\"scope-chip\">files:read"));
        assert!(page.contains("https://chatgpt.com/connector/oauth/callback"));
        assert!(page.contains("role=\"alert\">Invalid &lt;password&gt;. Please try again."));
        assert!(page.contains("aria-invalid=\"true\""));
        assert!(page.contains("name=\"decision\" value=\"deny\""));
        assert!(page.contains("name=\"decision\" value=\"approve\""));
        assert!(!page.contains("do-not-render"));
        assert!(!page.contains("type=\"hidden\" name=\"decision\""));
        assert!(!page.contains("@@"));
    }

    #[test]
    fn prevents_second_order_template_injection_escapes_paths_and_whitelists_hidden_inputs() {
        let temp = tempdir().expect("temporary directory");
        let mut config = Config::default();
        config.server.name = "Srv @@ERROR_BLOCK@@".to_string();
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = false;
        let state = AppState::new(config).expect("state initializes");
        let client = state
            .oauth
            .lock()
            .unwrap()
            .register_client(
                Some("App @@HIDDEN_INPUTS@@ @@SCOPE_CHIPS@@".to_string()),
                vec!["https://example.com/cb".to_string()],
            )
            .expect("client registers");

        let mut params = BTreeMap::new();
        params.insert("client_id".to_string(), client.client_id);
        params.insert(
            "redirect_uri".to_string(),
            "https://example.com/cb".to_string(),
        );
        params.insert("response_type".to_string(), "code".to_string());
        params.insert("state".to_string(), "st-1".to_string());
        params.insert("injected_extra".to_string(), "should-drop".to_string());
        params.insert("password".to_string(), "secret".to_string());

        let page = render(
            &state,
            &params,
            Some("Auth failed"),
            "/favicon.ico\" onload=\"x",
            "/oauth/authorize\"><script>",
        );

        // Placeholders inside user/client values remain literal text, not expanded HTML.
        assert!(page.contains("Connect App @@HIDDEN_INPUTS@@ @@SCOPE_CHIPS@@"));
        assert!(page.contains("Srv @@ERROR_BLOCK@@"));
        assert_eq!(page.matches(r#"role="alert""#).count(), 1);
        assert_eq!(page.matches(r#"name="state""#).count(), 1);
        // Paths are HTML-escaped.
        assert!(page.contains("/favicon.ico&quot; onload=&quot;x"));
        assert!(page.contains("/oauth/authorize&quot;&gt;&lt;script&gt;"));
        // Non-whitelisted parameters are excluded from hidden inputs.
        assert!(!page.contains("injected_extra"));
        assert!(!page.contains("should-drop"));
    }
}
