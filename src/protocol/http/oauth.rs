use super::{
    endpoint,
    form::{parse_query, parse_urlencoded, required_param},
    public_base_url, read_request_body,
    response::{
        redirect_with_params, respond_authorization_html, respond_html, respond_json,
        respond_json_with_cache_headers, respond_oauth_error,
    },
    BodyReadError, Params, AUTHORIZATION_SERVER_METADATA_PATH, AUTHORIZE_PATH, FAVICON_PATH,
    PROTECTED_RESOURCE_METADATA_PATH, REGISTER_PATH, TOKEN_PATH,
};
use crate::{
    core::{
        error::{Error, Result},
        oauth::{AuthorizationCodeRequest, OAuthError, TokenLifetimes, TokenResponse},
        state::AppState,
        util::constant_time_eq,
    },
    protocol::{html::escape, oauth_page},
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};
use tiny_http::{Method, Request};

const MAX_OAUTH_BODY_BYTES: usize = 64 * 1024;
const MAX_FAILED_AUTHORIZE_PER_WINDOW: usize = 12;
const AUTHORIZE_FAILURE_WINDOW: Duration = Duration::from_secs(5 * 60);
const MAX_TRACKED_AUTHORIZE_IPS: usize = 4096;

static FAILED_AUTHORIZATIONS: OnceLock<Mutex<HashMap<String, VecDeque<Instant>>>> = OnceLock::new();

pub(super) fn handle_request(
    state: Arc<AppState>,
    request: Request,
    method: Method,
    path: String,
) -> Result<()> {
    match (method.clone(), path.as_str()) {
        (Method::Get, PROTECTED_RESOURCE_METADATA_PATH) => {
            let base_url = public_base_url(&state, &request);
            respond_json(request, 200, protected_resource_metadata(&state, &base_url))
        }
        (Method::Get, AUTHORIZATION_SERVER_METADATA_PATH) => {
            let base_url = public_base_url(&state, &request);
            respond_json(
                request,
                200,
                authorization_server_metadata(&state, &base_url),
            )
        }
        (Method::Get, AUTHORIZE_PATH) | (Method::Post, AUTHORIZE_PATH) => {
            handle_authorize(state, request, method)
        }
        (Method::Post, TOKEN_PATH) => handle_token(state, request),
        (Method::Post, REGISTER_PATH) => handle_register(state, request),
        _ => respond_json(request, 404, json!({ "error": "not found" })),
    }
}

fn protected_resource_metadata(state: &AppState, base_url: &str) -> Value {
    json!({
        "resource": base_url,
        "authorization_servers": [base_url],
        "scopes_supported": state.config.server.oauth_scopes.clone(),
        "resource_documentation": base_url,
        "token_endpoint_auth_methods_supported": ["none"],
    })
}

fn authorization_server_metadata(state: &AppState, base_url: &str) -> Value {
    let mut value = json!({
        "issuer": base_url,
        "authorization_endpoint": endpoint(base_url, AUTHORIZE_PATH),
        "token_endpoint": endpoint(base_url, TOKEN_PATH),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "token_endpoint_auth_methods_supported": ["none"],
        "scopes_supported": state.config.server.oauth_scopes.clone(),
    });

    if state.config.server.oauth_allow_dynamic_client_registration {
        value
            .as_object_mut()
            .expect("metadata is an object")
            .insert(
                "registration_endpoint".to_string(),
                json!(endpoint(base_url, REGISTER_PATH)),
            );
    }

    value
}

fn handle_register(state: Arc<AppState>, mut request: Request) -> Result<()> {
    if !state.config.server.oauth_allow_dynamic_client_registration {
        return respond_oauth_error(
            request,
            404,
            OAuthError::new("invalid_request", "dynamic client registration is disabled"),
        );
    }

    #[derive(Debug, Deserialize)]
    struct RegisterRequest {
        #[serde(default)]
        client_name: Option<String>,
        #[serde(default)]
        redirect_uris: Vec<String>,
        #[serde(default)]
        token_endpoint_auth_method: Option<String>,
        #[serde(default)]
        grant_types: Vec<String>,
        #[serde(default)]
        response_types: Vec<String>,
    }

    let body = match read_request_body(&mut request, MAX_OAUTH_BODY_BYTES) {
        Ok(body) => body,
        Err(BodyReadError::TooLarge { limit }) => {
            return respond_oauth_error(request, 413, oauth_body_too_large_error(limit));
        }
        Err(BodyReadError::Io(err)) => return Err(Error::Io(err)),
    };
    let registration = match serde_json::from_slice::<RegisterRequest>(&body) {
        Ok(value) => value,
        Err(err) => {
            return respond_oauth_error(
                request,
                400,
                OAuthError::new("invalid_client_metadata", err.to_string()),
            )
        }
    };

    if registration.redirect_uris.is_empty() {
        return respond_oauth_error(
            request,
            400,
            OAuthError::new("invalid_client_metadata", "redirect_uris is required"),
        );
    }

    if let Some(method) = registration.token_endpoint_auth_method.as_deref() {
        if method != "none" {
            return respond_oauth_error(
                request,
                400,
                OAuthError::new(
                    "invalid_client_metadata",
                    "only token_endpoint_auth_method=none is supported",
                ),
            );
        }
    }

    if !registration.grant_types.is_empty()
        && !registration
            .grant_types
            .iter()
            .any(|grant_type| grant_type == "authorization_code")
    {
        return respond_oauth_error(
            request,
            400,
            OAuthError::new(
                "invalid_client_metadata",
                "grant_types must include authorization_code",
            ),
        );
    }

    if !registration.response_types.is_empty()
        && !registration
            .response_types
            .iter()
            .any(|response_type| response_type == "code")
    {
        return respond_oauth_error(
            request,
            400,
            OAuthError::new(
                "invalid_client_metadata",
                "response_types must include code",
            ),
        );
    }

    if let Some(redirect_uri) = registration
        .redirect_uris
        .iter()
        .find(|uri| !redirect_uri_allowed(uri))
    {
        return respond_oauth_error(
            request,
            400,
            OAuthError::new(
                "invalid_redirect_uri",
                format!("redirect_uri is not allowed: {redirect_uri}"),
            ),
        );
    }

    let client = match state
        .oauth
        .lock()
        .unwrap()
        .register_client(registration.client_name, registration.redirect_uris)
    {
        Ok(client) => client,
        Err(err) => {
            let status = if err.error == "temporarily_unavailable" {
                503
            } else {
                500
            };
            return respond_oauth_error(request, status, err);
        }
    };

    respond_json_with_cache_headers(
        request,
        201,
        json!({
            "client_id": client.client_id,
            "client_name": client.client_name,
            "client_id_issued_at": client.issued_at_unix,
            "redirect_uris": client.redirect_uris,
            "token_endpoint_auth_method": "none",
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "scope": state.config.server.oauth_scopes.join(" "),
        }),
    )
}

fn handle_authorize(state: Arc<AppState>, mut request: Request, method: Method) -> Result<()> {
    let base_url = public_base_url(&state, &request);
    let params = match method {
        Method::Get => match parse_query(request.url()) {
            Ok(params) => params,
            Err(err) => return respond_oauth_error(request, 400, err),
        },
        Method::Post => {
            let body = match read_request_body(&mut request, MAX_OAUTH_BODY_BYTES) {
                Ok(body) => body,
                Err(BodyReadError::TooLarge { limit }) => {
                    return respond_oauth_error(request, 413, oauth_body_too_large_error(limit));
                }
                Err(BodyReadError::Io(err)) => return Err(Error::Io(err)),
            };
            match parse_urlencoded(std::str::from_utf8(&body).unwrap_or_default()) {
                Ok(params) => params,
                Err(err) => return respond_oauth_error(request, 400, err),
            }
        }
        _ => Params::new(),
    };

    let client_id = match required_param(&params, "client_id") {
        Ok(value) => value,
        Err(err) => return respond_oauth_error(request, 400, err),
    };
    let redirect_uri = match required_param(&params, "redirect_uri") {
        Ok(value) => value,
        Err(err) => return respond_oauth_error(request, 400, err),
    };
    if !client_redirect_allowed(&state, client_id, redirect_uri) {
        return respond_html(
            request,
            400,
            "<!doctype html><title>Invalid redirect_uri</title><h1>Invalid redirect_uri</h1>"
                .to_string(),
        );
    }

    let response_type = match required_param(&params, "response_type") {
        Ok(value) => value,
        Err(err) => return respond_oauth_error(request, 400, err),
    };
    if response_type != "code" {
        return redirect_authorize_error(request, &params, "unsupported_response_type");
    }

    let code_challenge = match required_param(&params, "code_challenge") {
        Ok(value) => value,
        Err(err) => return redirect_authorize_error(request, &params, err.error),
    };
    let code_challenge_method = params
        .get("code_challenge_method")
        .map(String::as_str)
        .unwrap_or("plain");
    if code_challenge_method != "S256" {
        return redirect_authorize_error(request, &params, "invalid_request");
    }

    let resource = params
        .get("resource")
        .map(String::as_str)
        .unwrap_or(base_url.as_str());
    if resource != base_url {
        return redirect_authorize_error(request, &params, "invalid_target");
    }

    let scopes = match requested_scopes(&state, params.get("scope").map(String::as_str)) {
        Ok(scopes) => scopes,
        Err(err) => return redirect_authorize_error(request, &params, err.error),
    };

    let Some(expected_password) = state
        .config
        .server
        .oauth_authorization_password
        .as_deref()
        .filter(|password| !password.trim().is_empty())
    else {
        return respond_oauth_error(
            request,
            503,
            OAuthError::new(
                "server_error",
                "OAuth authorization requires server.oauth_authorization_password to be configured",
            ),
        );
    };

    if method != Method::Post {
        return respond_authorization_html(
            request,
            200,
            oauth_page::render(&state, &params, None, FAVICON_PATH, AUTHORIZE_PATH),
            redirect_uri,
        );
    }

    if params.get("decision").map(String::as_str) == Some("deny") {
        return redirect_authorize_error(request, &params, "access_denied");
    }

    let ip = super::client_ip(&state, &request);
    if is_authorize_rate_limited(&ip) {
        return respond_authorization_html(
            request,
            429,
            oauth_page::render(
                &state,
                &params,
                Some("Too many failed authorization attempts. Please try again later."),
                FAVICON_PATH,
                AUTHORIZE_PATH,
            ),
            redirect_uri,
        );
    }

    if !authorization_password_matches(
        params.get("password").map(String::as_str),
        expected_password,
    ) {
        let limited = record_failed_authorize(&ip);
        let message = if limited {
            "Too many failed authorization attempts. Please try again later."
        } else {
            "Incorrect authorization password. Please try again."
        };
        return respond_authorization_html(
            request,
            if limited { 429 } else { 401 },
            oauth_page::render(&state, &params, Some(message), FAVICON_PATH, AUTHORIZE_PATH),
            redirect_uri,
        );
    }

    clear_failed_authorize_attempts(&ip);
    let code = match state.oauth.lock().unwrap().issue_authorization_code(
        AuthorizationCodeRequest {
            client_id: client_id.to_string(),
            redirect_uri: redirect_uri.to_string(),
            code_challenge: code_challenge.to_string(),
            code_challenge_method: code_challenge_method.to_string(),
            scopes,
            resource: resource.to_string(),
        },
        state.config.server.oauth_authorization_code_ttl_secs,
    ) {
        Ok(code) => code,
        Err(err) => return redirect_authorize_error(request, &params, err.error),
    };

    redirect_with_params(
        request,
        redirect_uri,
        vec![
            ("code", code.as_str()),
            (
                "state",
                params.get("state").map(String::as_str).unwrap_or(""),
            ),
        ],
    )
}

fn handle_token(state: Arc<AppState>, mut request: Request) -> Result<()> {
    let body = match read_request_body(&mut request, MAX_OAUTH_BODY_BYTES) {
        Ok(body) => body,
        Err(BodyReadError::TooLarge { limit }) => {
            return respond_oauth_error(request, 413, oauth_body_too_large_error(limit));
        }
        Err(BodyReadError::Io(err)) => return Err(Error::Io(err)),
    };
    let params = match parse_urlencoded(std::str::from_utf8(&body).unwrap_or_default()) {
        Ok(params) => params,
        Err(err) => return respond_oauth_error(request, 400, err),
    };

    let grant_type = match required_param(&params, "grant_type") {
        Ok(value) => value,
        Err(err) => return respond_oauth_error(request, 400, err),
    };
    let client_id = match required_param(&params, "client_id") {
        Ok(value) => value,
        Err(err) => return respond_oauth_error(request, 400, err),
    };

    let exchange = match grant_type {
        "authorization_code" => {
            let code = match required_param(&params, "code") {
                Ok(value) => value,
                Err(err) => return respond_oauth_error(request, 400, err),
            };
            let redirect_uri = match required_param(&params, "redirect_uri") {
                Ok(value) => value,
                Err(err) => return respond_oauth_error(request, 400, err),
            };
            let code_verifier = match required_param(&params, "code_verifier") {
                Ok(value) => value,
                Err(err) => return respond_oauth_error(request, 400, err),
            };

            state.oauth.lock().unwrap().exchange_authorization_code(
                code,
                client_id,
                redirect_uri,
                code_verifier,
                params.get("resource").map(String::as_str),
                token_lifetimes(&state),
            )
        }
        "refresh_token" => {
            let refresh_token = match required_param(&params, "refresh_token") {
                Ok(value) => value,
                Err(err) => return respond_oauth_error(request, 400, err),
            };

            state.oauth.lock().unwrap().exchange_refresh_token(
                refresh_token,
                client_id,
                params.get("resource").map(String::as_str),
                params.get("scope").map(String::as_str),
                token_lifetimes(&state),
            )
        }
        _ => {
            return respond_oauth_error(
                request,
                400,
                OAuthError::new(
                    "unsupported_grant_type",
                    "only authorization_code and refresh_token are supported",
                ),
            )
        }
    };

    respond_token_exchange(request, exchange)
}

fn token_lifetimes(state: &AppState) -> TokenLifetimes {
    TokenLifetimes {
        access_token_secs: state.config.server.oauth_access_token_ttl_secs,
        refresh_token_secs: state.config.server.oauth_refresh_token_ttl_secs,
    }
}

fn respond_token_exchange(
    request: Request,
    exchange: std::result::Result<TokenResponse, OAuthError>,
) -> Result<()> {
    match exchange {
        Ok(token) => respond_json_with_cache_headers(
            request,
            200,
            json!({
                "access_token": token.access_token,
                "refresh_token": token.refresh_token,
                "token_type": "Bearer",
                "expires_in": token.expires_in,
                "scope": token.scope,
            }),
        ),
        Err(err) => {
            let status = match err.error {
                "temporarily_unavailable" => 503,
                "server_error" => 500,
                _ => 400,
            };
            respond_oauth_error(request, status, err)
        }
    }
}

fn requested_scopes(
    state: &AppState,
    requested: Option<&str>,
) -> std::result::Result<Vec<String>, OAuthError> {
    let scopes = requested
        .map(|scope| {
            scope
                .split_whitespace()
                .filter(|scope| !scope.is_empty())
                .map(ToString::to_string)
                .collect::<Vec<_>>()
        })
        .filter(|scopes| !scopes.is_empty())
        .unwrap_or_else(|| state.config.server.oauth_scopes.clone());

    for scope in &scopes {
        if !state.config.server.oauth_scopes.contains(scope) {
            return Err(OAuthError::new(
                "invalid_scope",
                format!("unsupported scope: {scope}"),
            ));
        }
    }

    Ok(scopes)
}

fn client_redirect_allowed(state: &AppState, client_id: &str, redirect_uri: &str) -> bool {
    if !redirect_uri_allowed(redirect_uri) {
        return false;
    }

    let oauth = state
        .oauth
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    oauth.client_allows_redirect(client_id, redirect_uri)
}

fn redirect_uri_allowed(uri: &str) -> bool {
    if uri.is_empty() || !uri.bytes().all(|byte| (0x21..=0x7e).contains(&byte)) {
        return false;
    }
    let Some((_, rest)) = uri.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() || authority.contains('@') || authority.contains('\\') {
        return false;
    }

    let Ok(parsed) = reqwest::Url::parse(uri) else {
        return false;
    };
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.fragment().is_some() {
        return false;
    }

    let Some(host) = parsed.host_str() else {
        return false;
    };
    if host.is_empty() {
        return false;
    }

    match parsed.scheme() {
        "https" => true,
        "http" => matches!(host, "localhost" | "127.0.0.1" | "[::1]"),
        _ => false,
    }
}

fn redirect_authorize_error(request: Request, params: &Params, error: &str) -> Result<()> {
    let Some(redirect_uri) = params.get("redirect_uri").map(String::as_str) else {
        return respond_html(
            request,
            400,
            format!(
                "<!doctype html><title>OAuth error</title><h1>OAuth error</h1><p>{}</p>",
                escape(error)
            ),
        );
    };

    if !redirect_uri_allowed(redirect_uri) {
        return respond_html(
            request,
            400,
            "<!doctype html><title>OAuth error</title><h1>Invalid redirect_uri</h1>".to_string(),
        );
    }

    redirect_with_params(
        request,
        redirect_uri,
        vec![
            ("error", error),
            (
                "state",
                params.get("state").map(String::as_str).unwrap_or(""),
            ),
        ],
    )
}

fn authorization_password_matches(submitted: Option<&str>, expected: &str) -> bool {
    submitted.is_some_and(|candidate| constant_time_eq(candidate.as_bytes(), expected.as_bytes()))
}

fn failed_authorizations() -> &'static Mutex<HashMap<String, VecDeque<Instant>>> {
    FAILED_AUTHORIZATIONS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn prune_authorize_attempts(attempts: &mut HashMap<String, VecDeque<Instant>>, now: Instant) {
    attempts.retain(|_, timestamps| {
        while let Some(&oldest) = timestamps.front() {
            if now.saturating_duration_since(oldest) >= AUTHORIZE_FAILURE_WINDOW {
                timestamps.pop_front();
            } else {
                break;
            }
        }
        !timestamps.is_empty()
    });
}

fn is_authorize_rate_limited(ip: &str) -> bool {
    let mut attempts = failed_authorizations()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    is_authorize_rate_limited_at(&mut attempts, ip, Instant::now())
}

fn is_authorize_rate_limited_at(
    attempts: &mut HashMap<String, VecDeque<Instant>>,
    ip: &str,
    now: Instant,
) -> bool {
    prune_authorize_attempts(attempts, now);
    attempts
        .get(ip)
        .is_some_and(|timestamps| timestamps.len() >= MAX_FAILED_AUTHORIZE_PER_WINDOW)
}

fn record_failed_authorize(ip: &str) -> bool {
    let mut attempts = failed_authorizations()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    record_failed_authorize_at(&mut attempts, ip, Instant::now(), MAX_TRACKED_AUTHORIZE_IPS)
}

fn record_failed_authorize_at(
    attempts: &mut HashMap<String, VecDeque<Instant>>,
    ip: &str,
    now: Instant,
    max_tracked_ips: usize,
) -> bool {
    prune_authorize_attempts(attempts, now);
    if !attempts.contains_key(ip) && attempts.len() >= max_tracked_ips {
        if let Some(evict_ip) = attempts
            .iter()
            .min_by_key(|(_, timestamps)| timestamps.back().copied())
            .map(|(tracked_ip, _)| tracked_ip.clone())
        {
            attempts.remove(&evict_ip);
        }
    }
    let entry = attempts.entry(ip.to_string()).or_default();
    entry.push_back(now);
    entry.len() >= MAX_FAILED_AUTHORIZE_PER_WINDOW
}

fn clear_failed_authorize_attempts(ip: &str) {
    failed_authorizations()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(ip);
}

fn oauth_body_too_large_error(limit: usize) -> OAuthError {
    OAuthError::new(
        "invalid_request",
        format!("request body exceeds maximum size of {limit} bytes"),
    )
}

impl From<OAuthError> for Error {
    fn from(err: OAuthError) -> Self {
        Error::Tool(format!("{}: {}", err.error, err.description))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        authorization_password_matches, oauth_body_too_large_error, redirect_uri_allowed,
        MAX_OAUTH_BODY_BYTES,
    };
    use crate::protocol::http::{read_bounded_body, BodyReadError};

    #[test]
    fn redirect_uri_policy_allows_https_and_loopback() {
        for allowed in [
            "https://chatgpt.com/connector/oauth/abc",
            "https://example.com/cb?foo=bar",
            "https://example.com/@user/cb",
            "http://localhost/callback",
            "http://localhost:3000/callback",
            "http://127.0.0.1/callback",
            "http://127.0.0.1:3000/callback",
            "http://[::1]/callback",
            "http://[::1]:3000/callback",
        ] {
            assert!(
                redirect_uri_allowed(allowed),
                "expected redirect_uri to be allowed: {allowed:?}"
            );
        }

        for rejected in [
            "",
            "http://example.com/callback",
            "http://localhost.evil.com/cb",
            "http://localhost:@evil.com/cb",
            "http://127.0.0.1:@evil.com/cb",
            "http://[::1]:@evil.com/cb",
            "https://user:pass@example.com/cb",
            "https://@example.com/cb",
            "http://localhost\\@evil.com/cb",
            "https://",
            "https:///path",
            "https:example.com/cb",
            "https://example.com/cb#frag",
            "https://example.com/cb#",
            "https://example.com/cb\r\nX-Injected: 1",
            "https://example.com/cb\nfoo",
            "https://example.com/cb\tfoo",
            "https://example.com/cb with space",
            "https://example.com/回调",
            "javascript:alert(1)",
        ] {
            assert!(
                !redirect_uri_allowed(rejected),
                "expected redirect_uri to be rejected: {rejected:?}"
            );
        }
    }

    #[test]
    fn authorization_password_comparison_requires_exact_match() {
        assert!(authorization_password_matches(
            Some("correct-horse"),
            "correct-horse"
        ));
        assert!(!authorization_password_matches(
            Some("correct-hors"),
            "correct-horse"
        ));
        assert!(!authorization_password_matches(
            Some("correct-horse!"),
            "correct-horse"
        ));
        assert!(!authorization_password_matches(None, "correct-horse"));
    }

    #[test]
    fn oauth_body_limit_accepts_exact_cap_and_rejects_oversized_payloads() {
        let ok = vec![b'a'; MAX_OAUTH_BODY_BYTES];
        assert_eq!(
            read_bounded_body(&ok[..], MAX_OAUTH_BODY_BYTES)
                .unwrap()
                .len(),
            MAX_OAUTH_BODY_BYTES
        );

        let too_big = vec![b'a'; MAX_OAUTH_BODY_BYTES + 1];
        match read_bounded_body(&too_big[..], MAX_OAUTH_BODY_BYTES) {
            Err(BodyReadError::TooLarge { limit }) => {
                assert_eq!(limit, MAX_OAUTH_BODY_BYTES);
                let err = oauth_body_too_large_error(limit);
                assert_eq!(err.error, "invalid_request");
                assert!(err.description.contains(&limit.to_string()));
            }
            other => panic!("expected TooLarge error, got {other:?}"),
        }
    }

    #[test]
    fn oauth_post_endpoints_return_413_when_body_exceeds_limit() {
        use super::handle_request;
        use crate::{
            core::{config::Config, state::AppState},
            protocol::http::{AUTHORIZE_PATH, REGISTER_PATH, TOKEN_PATH},
        };
        use std::{
            io::{Read, Write},
            net::TcpStream,
            sync::Arc,
            thread,
        };
        use tempfile::tempdir;
        use tiny_http::{Method, Server};

        let temp = tempdir().expect("temporary directory");
        let mut config = Config::default();
        config.server.oauth_enabled = true;
        config.server.oauth_allow_dynamic_client_registration = true;
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = false;
        let state = Arc::new(AppState::new(config).expect("state initializes"));

        let server = Server::http("127.0.0.1:0").expect("bind ephemeral port");
        let addr = server.server_addr().to_ip().expect("tcp address");
        let endpoints = [REGISTER_PATH, AUTHORIZE_PATH, TOKEN_PATH];

        let server_state = Arc::clone(&state);
        let worker = thread::spawn(move || {
            for expected_path in endpoints {
                let request = server.recv().expect("incoming request");
                handle_request(
                    Arc::clone(&server_state),
                    request,
                    Method::Post,
                    expected_path.to_string(),
                )
                .expect("handler responds");
            }
        });

        let oversized_len = MAX_OAUTH_BODY_BYTES + 1;
        for path in endpoints {
            let mut stream = TcpStream::connect(addr).expect("connect to test server");
            let req = format!(
                "POST {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {oversized_len}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).expect("write headers");
            stream.flush().expect("flush headers");

            let mut response = String::new();
            stream.read_to_string(&mut response).expect("read response");
            assert!(
                response.starts_with("HTTP/1.1 413"),
                "expected 413 for {path}, got: {response}"
            );
            assert!(
                response.contains("\"error\":\"invalid_request\""),
                "expected OAuth error JSON for {path}, got: {response}"
            );
        }

        worker.join().expect("server thread finished");
    }

    #[test]
    fn oauth_authorize_rejects_malicious_redirect_uris_without_panicking() {
        use super::handle_request;
        use crate::{
            core::{config::Config, state::AppState},
            protocol::http::{form::percent_encode, AUTHORIZE_PATH},
        };
        use std::{
            io::{Read, Write},
            net::TcpStream,
            sync::Arc,
            thread,
        };
        use tempfile::tempdir;
        use tiny_http::{Method, Server};

        let temp = tempdir().expect("temporary directory");
        let mut config = Config::default();
        config.server.oauth_enabled = true;
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = false;
        let state = Arc::new(AppState::new(config).expect("state initializes"));

        let bad_uris = [
            "http://localhost:@evil.com/cb",
            "http://127.0.0.1:@evil.com/cb",
            "http://example.com/cb",
            "https://",
            "https://example.com/cb#frag",
            "https://example.com/cb\r\nX-Injected: 1",
            "https://example.com/cb with space",
            "https://example.com/回调",
        ];

        let server = Server::http("127.0.0.1:0").expect("bind ephemeral port");
        let addr = server.server_addr().to_ip().expect("tcp address");
        let server_state = Arc::clone(&state);
        let expected_count = bad_uris.len();

        let worker = thread::spawn(move || {
            for _ in 0..expected_count {
                let request = server.recv().expect("incoming request");
                handle_request(
                    Arc::clone(&server_state),
                    request,
                    Method::Get,
                    AUTHORIZE_PATH.to_string(),
                )
                .expect("handler responds without panicking");
            }
        });

        for uri in bad_uris {
            let mut stream = TcpStream::connect(addr).expect("connect to test server");
            let query = format!(
                "client_id=test-client&response_type=code&code_challenge=abc123&code_challenge_method=S256&redirect_uri={}",
                percent_encode(uri)
            );
            let req = format!(
                "GET {AUTHORIZE_PATH}?{query} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(req.as_bytes()).expect("write request");
            stream.flush().expect("flush request");

            let mut response = String::new();
            stream.read_to_string(&mut response).expect("read response");
            assert!(
                response.starts_with("HTTP/1.1 400"),
                "expected 400 for malicious redirect_uri {uri:?}, got: {response}"
            );
            assert!(
                !response.to_ascii_lowercase().contains("\r\nlocation:"),
                "must not redirect for malicious redirect_uri {uri:?}: {response}"
            );
        }

        worker.join().expect("server thread finished cleanly");
    }

    #[test]
    fn oauth_authorize_requires_post_for_password_submission() {
        use super::handle_request;
        use crate::{
            core::{config::Config, state::AppState},
            protocol::http::{form::percent_encode, AUTHORIZE_PATH},
        };
        use std::{
            io::{Read, Write},
            net::TcpStream,
            sync::Arc,
            thread,
        };
        use tempfile::tempdir;
        use tiny_http::{Method, Server};

        let _test_lock = authorize_http_test_lock();
        let _guard = FailedAuthorizeGuard(&["127.0.0.1"]);
        super::clear_failed_authorize_attempts("127.0.0.1");

        let temp = tempdir().expect("temporary directory");
        let mut config = Config::default();
        config.server.oauth_enabled = true;
        config.server.oauth_authorization_password = Some("s3cr3t-oauth-pass".to_string());
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = false;
        let state = Arc::new(AppState::new(config).expect("state initializes"));
        let redirect_uri = "http://127.0.0.1:43123/cb";
        let client = state
            .oauth
            .lock()
            .unwrap()
            .register_client(
                Some("Test Client".to_string()),
                vec![redirect_uri.to_string()],
            )
            .expect("client registers");

        let server = Server::http("127.0.0.1:0").expect("bind ephemeral port");
        let addr = server.server_addr().to_ip().expect("tcp address");
        let server_state = Arc::clone(&state);

        let worker = thread::spawn(move || {
            for expected_method in [
                Method::Get,
                Method::Get,
                Method::Get,
                Method::Post,
                Method::Post,
                Method::Post,
            ] {
                let request = server.recv().expect("incoming request");
                assert_eq!(request.method(), &expected_method);
                handle_request(
                    Arc::clone(&server_state),
                    request,
                    expected_method,
                    AUTHORIZE_PATH.to_string(),
                )
                .expect("handler responds");
            }
        });

        let base_params = format!(
            "client_id={}&response_type=code&code_challenge=abc123&code_challenge_method=S256&state=xyz&redirect_uri={}",
            percent_encode(&client.client_id),
            percent_encode(redirect_uri)
        );

        let send_raw = |raw: String| -> String {
            let mut stream = TcpStream::connect(addr).expect("connect to test server");
            stream.write_all(raw.as_bytes()).expect("write request");
            stream.flush().expect("flush request");
            let mut response = String::new();
            stream.read_to_string(&mut response).expect("read response");
            response
        };

        // 0. Unregistered client_id must be rejected with 400 and never redirect.
        let unregistered_resp = send_raw(format!(
            "GET {AUTHORIZE_PATH}?client_id=unregistered-client&response_type=code&code_challenge=abc123&code_challenge_method=S256&state=xyz&redirect_uri={} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n",
            percent_encode(redirect_uri)
        ));
        assert!(
            unregistered_resp.starts_with("HTTP/1.1 400"),
            "expected 400 for unregistered client_id, got: {unregistered_resp}"
        );
        assert!(
            !unregistered_resp
                .to_ascii_lowercase()
                .contains("\r\nlocation:"),
            "unregistered client_id must not redirect: {unregistered_resp}"
        );

        // 1. GET with correct password in query must render 200 consent page, NOT issue code or echo password.
        let get_with_password = send_raw(format!(
            "GET {AUTHORIZE_PATH}?{base_params}&password=s3cr3t-oauth-pass HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        ));
        assert!(
            get_with_password.starts_with("HTTP/1.1 200"),
            "expected 200 consent page for GET with password, got: {get_with_password}"
        );
        assert!(
            !get_with_password
                .to_ascii_lowercase()
                .contains("\r\nlocation:"),
            "GET with password must not redirect: {get_with_password}"
        );
        assert!(
            get_with_password.contains("<form method=\"post\""),
            "expected POST consent form: {get_with_password}"
        );
        assert!(
            !get_with_password.contains("s3cr3t-oauth-pass"),
            "consent page must not echo query password into HTML: {get_with_password}"
        );

        // 2. GET with decision=deny must also render 200 consent page when password is configured.
        let get_with_deny = send_raw(format!(
            "GET {AUTHORIZE_PATH}?{base_params}&decision=deny HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n"
        ));
        assert!(
            get_with_deny.starts_with("HTTP/1.1 200"),
            "expected 200 consent page for GET with decision=deny, got: {get_with_deny}"
        );

        // 3. POST with wrong password returns 401.
        let wrong_body = format!("{base_params}&password=wrong-pass");
        let post_wrong = send_raw(format!(
            "POST {AUTHORIZE_PATH} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{wrong_body}",
            wrong_body.len()
        ));
        assert!(
            post_wrong.starts_with("HTTP/1.1 401"),
            "expected 401 for POST with wrong password, got: {post_wrong}"
        );
        assert!(
            post_wrong.contains("Incorrect authorization password"),
            "expected error alert in 401 body, got: {post_wrong}"
        );

        // 4. POST with decision=deny redirects with access_denied.
        let deny_body = format!("{base_params}&decision=deny");
        let post_deny = send_raw(format!(
            "POST {AUTHORIZE_PATH} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{deny_body}",
            deny_body.len()
        ));
        assert!(
            post_deny.starts_with("HTTP/1.1 302"),
            "expected 302 for POST deny, got: {post_deny}"
        );
        assert!(
            post_deny.contains("Location: http://127.0.0.1:43123/cb?error=access_denied&state=xyz"),
            "expected access_denied redirect, got: {post_deny}"
        );

        // 5. POST with correct password returns 302 with authorization code.
        let ok_body = format!("{base_params}&password=s3cr3t-oauth-pass");
        let post_ok = send_raw(format!(
            "POST {AUTHORIZE_PATH} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{ok_body}",
            ok_body.len()
        ));
        assert!(
            post_ok.starts_with("HTTP/1.1 302"),
            "expected 302 for POST with valid password, got: {post_ok}"
        );
        assert!(
            post_ok.contains("Location: http://127.0.0.1:43123/cb?code=")
                && post_ok.contains("&state=xyz"),
            "expected authorization code redirect, got: {post_ok}"
        );

        worker.join().expect("server thread finished cleanly");

        // 6. Without oauth_authorization_password configured, GET must fail closed (503) and never issue a code.
        let mut no_pw_config = Config::default();
        no_pw_config.server.oauth_enabled = true;
        no_pw_config.server.oauth_authorization_password = None;
        no_pw_config.server.runtime_dir = temp.path().join("runtime-nopw");
        no_pw_config.server.oauth_state_file = None;
        no_pw_config.activity.enabled = false;
        let no_pw_state = Arc::new(AppState::new(no_pw_config).expect("state initializes"));
        let no_pw_client = no_pw_state
            .oauth
            .lock()
            .unwrap()
            .register_client(
                Some("NoPw Client".to_string()),
                vec![redirect_uri.to_string()],
            )
            .expect("client registers");
        let no_pw_params = format!(
            "client_id={}&response_type=code&code_challenge=abc123&code_challenge_method=S256&state=xyz&redirect_uri={}",
            percent_encode(&no_pw_client.client_id),
            percent_encode(redirect_uri)
        );

        let no_pw_server = Server::http("127.0.0.1:0").expect("bind ephemeral port");
        let no_pw_addr = no_pw_server.server_addr().to_ip().expect("tcp address");
        let no_pw_worker = thread::spawn(move || {
            let request = no_pw_server.recv().expect("incoming request");
            handle_request(
                no_pw_state,
                request,
                Method::Get,
                AUTHORIZE_PATH.to_string(),
            )
            .expect("handler responds");
        });

        let mut stream = TcpStream::connect(no_pw_addr).expect("connect to test server");
        let req = format!(
            "GET {AUTHORIZE_PATH}?{no_pw_params} HTTP/1.1\r\nHost: {no_pw_addr}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).expect("write request");
        stream.flush().expect("flush request");
        let mut no_pw_resp = String::new();
        stream
            .read_to_string(&mut no_pw_resp)
            .expect("read response");
        assert!(
            no_pw_resp.starts_with("HTTP/1.1 503"),
            "expected 503 when authorization password is not configured, got: {no_pw_resp}"
        );
        assert!(
            !no_pw_resp.to_ascii_lowercase().contains("\r\nlocation:"),
            "must not silently redirect or issue code without password: {no_pw_resp}"
        );
        no_pw_worker.join().expect("no-pw server thread finished");
    }

    fn authorize_http_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    struct FailedAuthorizeGuard(&'static [&'static str]);
    impl Drop for FailedAuthorizeGuard {
        fn drop(&mut self) {
            for ip in self.0 {
                super::clear_failed_authorize_attempts(ip);
            }
        }
    }

    #[test]
    fn authorize_rate_limit_sliding_window_isolates_ips_and_bounds_table() {
        use super::{
            is_authorize_rate_limited_at, record_failed_authorize_at, AUTHORIZE_FAILURE_WINDOW,
            MAX_FAILED_AUTHORIZE_PER_WINDOW,
        };
        use std::{
            collections::{HashMap, VecDeque},
            time::{Duration, Instant},
        };

        let mut attempts: HashMap<String, VecDeque<Instant>> = HashMap::new();
        let start = Instant::now();

        for i in 0..(MAX_FAILED_AUTHORIZE_PER_WINDOW - 1) {
            assert!(
                !record_failed_authorize_at(
                    &mut attempts,
                    "192.0.2.1",
                    start + Duration::from_secs(i as u64),
                    100
                ),
                "attempt {i} should not reach threshold yet"
            );
            assert!(!is_authorize_rate_limited_at(
                &mut attempts,
                "192.0.2.1",
                start + Duration::from_secs(i as u64)
            ));
        }

        // Reaching the threshold triggers rate limiting for 192.0.2.1 only.
        assert!(record_failed_authorize_at(
            &mut attempts,
            "192.0.2.1",
            start + Duration::from_secs(20),
            100
        ));
        assert!(is_authorize_rate_limited_at(
            &mut attempts,
            "192.0.2.1",
            start + Duration::from_secs(20)
        ));
        assert!(!is_authorize_rate_limited_at(
            &mut attempts,
            "192.0.2.2",
            start + Duration::from_secs(20)
        ));

        // Sliding window: once the earliest failure ages out, the IP drops below threshold.
        assert!(!is_authorize_rate_limited_at(
            &mut attempts,
            "192.0.2.1",
            start + AUTHORIZE_FAILURE_WINDOW
        ));

        // Tracking table enforces max_tracked_ips by evicting the oldest active entry.
        let mut bounded: HashMap<String, VecDeque<Instant>> = HashMap::new();
        record_failed_authorize_at(&mut bounded, "198.51.100.1", start, 2);
        record_failed_authorize_at(
            &mut bounded,
            "198.51.100.2",
            start + Duration::from_secs(1),
            2,
        );
        record_failed_authorize_at(
            &mut bounded,
            "198.51.100.3",
            start + Duration::from_secs(2),
            2,
        );
        assert_eq!(bounded.len(), 2);
        assert!(!bounded.contains_key("198.51.100.1"));
        assert!(bounded.contains_key("198.51.100.2"));
        assert!(bounded.contains_key("198.51.100.3"));
    }

    #[test]
    fn authorize_post_rate_limit_blocks_valid_password_and_clears_on_success() {
        use super::{
            clear_failed_authorize_attempts, failed_authorizations, handle_request,
            is_authorize_rate_limited, record_failed_authorize, MAX_FAILED_AUTHORIZE_PER_WINDOW,
        };
        use crate::{
            core::{config::Config, state::AppState},
            protocol::http::{form::percent_encode, AUTHORIZE_PATH},
        };
        use std::{
            io::{Read, Write},
            net::TcpStream,
            sync::Arc,
            thread,
        };
        use tempfile::tempdir;
        use tiny_http::{Method, Server};

        let _test_lock = authorize_http_test_lock();
        let _guard = FailedAuthorizeGuard(&["127.0.0.1", "203.0.113.9"]);
        clear_failed_authorize_attempts("127.0.0.1");
        clear_failed_authorize_attempts("203.0.113.9");

        let temp = tempdir().expect("temporary directory");
        let mut config = Config::default();
        config.server.oauth_enabled = true;
        config.server.oauth_authorization_password = Some("s3cr3t-oauth-pass".to_string());
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = false;
        let state = Arc::new(AppState::new(config).expect("state initializes"));
        let redirect_uri = "http://127.0.0.1:43123/cb";
        let client = state
            .oauth
            .lock()
            .unwrap()
            .register_client(
                Some("Rate Limit Client".to_string()),
                vec![redirect_uri.to_string()],
            )
            .expect("client registers");

        let server = Server::http("127.0.0.1:0").expect("bind ephemeral port");
        let addr = server.server_addr().to_ip().expect("tcp address");
        // 1 wrong + 1 valid (clears failures) + MAX_FAILED wrong + 1 valid (blocked with 429)
        let total_requests = 2 + MAX_FAILED_AUTHORIZE_PER_WINDOW + 1;
        let server_state = Arc::clone(&state);
        let worker = thread::spawn(move || {
            for _ in 0..total_requests {
                let request = server.recv().expect("incoming request");
                handle_request(
                    Arc::clone(&server_state),
                    request,
                    Method::Post,
                    AUTHORIZE_PATH.to_string(),
                )
                .expect("handler responds");
            }
        });

        let base_params = format!(
            "client_id={}&response_type=code&code_challenge=abc123&code_challenge_method=S256&state=xyz&redirect_uri={}",
            percent_encode(&client.client_id),
            percent_encode(redirect_uri)
        );
        let post_authorize = |password: &str| -> String {
            let body = format!("{base_params}&password={password}");
            let mut stream = TcpStream::connect(addr).expect("connect to oauth test server");
            let req = format!(
                "POST {AUTHORIZE_PATH} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(req.as_bytes()).expect("write request");
            stream.flush().expect("flush request");
            let mut response = String::new();
            stream.read_to_string(&mut response).expect("read response");
            response
        };

        // Block an unrelated IP first; 127.0.0.1 must remain unaffected.
        for _ in 0..MAX_FAILED_AUTHORIZE_PER_WINDOW {
            record_failed_authorize("203.0.113.9");
        }
        assert!(is_authorize_rate_limited("203.0.113.9"));

        let first_wrong = post_authorize("wrong-pass");
        assert!(
            first_wrong.starts_with("HTTP/1.1 401"),
            "expected 401, got: {first_wrong}"
        );

        let ok_resp = post_authorize("s3cr3t-oauth-pass");
        assert!(
            ok_resp.starts_with("HTTP/1.1 302")
                && ok_resp.contains("Location: http://127.0.0.1:43123/cb?code="),
            "expected 302 with code, got: {ok_resp}"
        );
        assert!(!failed_authorizations()
            .lock()
            .unwrap()
            .contains_key("127.0.0.1"));
        assert!(is_authorize_rate_limited("203.0.113.9"));

        for attempt in 1..=MAX_FAILED_AUTHORIZE_PER_WINDOW {
            let resp = post_authorize("wrong-pass");
            let expected = if attempt < MAX_FAILED_AUTHORIZE_PER_WINDOW {
                "HTTP/1.1 401"
            } else {
                "HTTP/1.1 429"
            };
            assert!(
                resp.starts_with(expected),
                "attempt {attempt}: expected {expected}, got: {resp}"
            );
        }

        // Once rate-limited, even the correct password must be rejected with 429 and no code redirect.
        let blocked_valid = post_authorize("s3cr3t-oauth-pass");
        assert!(
            blocked_valid.starts_with("HTTP/1.1 429"),
            "expected 429 for rate-limited correct password, got: {blocked_valid}"
        );
        assert!(
            blocked_valid.contains("Too many failed authorization attempts"),
            "expected rate limit message in body, got: {blocked_valid}"
        );
        assert!(
            !blocked_valid.contains("Location:"),
            "must not issue authorization code when rate-limited: {blocked_valid}"
        );

        worker.join().expect("server thread finished cleanly");
    }
}
