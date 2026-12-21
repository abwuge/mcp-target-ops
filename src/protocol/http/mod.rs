mod auth;
mod dashboard;
mod form;
mod oauth;
mod response;

pub(crate) use self::response::respond_json;
use self::response::{
    respond_bytes, respond_bytes_with_headers, respond_download, respond_empty,
    respond_empty_with_allow, respond_icon,
};
use crate::{
    core::{
        activity::Caller,
        config::{is_trusted_proxy, Config},
        error::{Error, Result},
        state::AppState,
    },
    protocol::mcp,
};
use base64::Engine as _;
use rand::{rngs::OsRng, RngCore};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    io::{self, Read},
    net::{IpAddr, Ipv4Addr, Ipv6Addr},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    thread,
};
use tiny_http::{Method, Request, Server};

const MCP_PATH: &str = "/mcp";
const FAVICON_PATH: &str = "/favicon.ico";
const PROTECTED_RESOURCE_METADATA_PATH: &str = "/.well-known/oauth-protected-resource";
const AUTHORIZATION_SERVER_METADATA_PATH: &str = "/.well-known/oauth-authorization-server";
const AUTHORIZE_PATH: &str = "/oauth/authorize";
const TOKEN_PATH: &str = "/oauth/token";
const REGISTER_PATH: &str = "/oauth/register";
const DOWNLOAD_PREFIX: &str = "/downloads/";
const APP_ICON: &[u8] = include_bytes!("../../../assets/mcp-target-ops.ico");
const MAX_CONCURRENT_HTTP_REQUESTS: usize = 128;

struct ConcurrencyLimiter {
    active: Arc<AtomicUsize>,
    max: usize,
}

struct ConcurrencyPermit {
    active: Arc<AtomicUsize>,
}

impl ConcurrencyLimiter {
    fn new(max: usize) -> Self {
        Self {
            active: Arc::new(AtomicUsize::new(0)),
            max,
        }
    }

    fn try_acquire(&self) -> Option<ConcurrencyPermit> {
        let mut current = self.active.load(Ordering::Acquire);
        while current < self.max {
            match self.active.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    return Some(ConcurrencyPermit {
                        active: Arc::clone(&self.active),
                    });
                }
                Err(actual) => current = actual,
            }
        }
        None
    }

    #[cfg(test)]
    fn in_flight(&self) -> usize {
        self.active.load(Ordering::Acquire)
    }
}

impl Drop for ConcurrencyPermit {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn respond_service_unavailable(request: Request) -> Result<()> {
    respond_bytes_with_headers(
        request,
        503,
        serde_json::to_vec(&json!({
            "error": "service unavailable",
            "message": "server is busy; too many concurrent HTTP requests"
        }))?,
        vec![("Retry-After", "1")],
    )
}

fn dispatch_request<F>(
    state: Arc<AppState>,
    request: Request,
    limiter: &ConcurrencyLimiter,
    spawn_worker: F,
) where
    F: FnOnce(Box<dyn FnOnce() + Send + 'static>) -> io::Result<()>,
{
    let Some(permit) = limiter.try_acquire() else {
        if let Err(err) = respond_service_unavailable(request) {
            eprintln!("mcp-target-ops HTTP 503 response failed: {err}");
        }
        return;
    };

    let slot = Arc::new(Mutex::new(Some(request)));
    let worker_slot = Arc::clone(&slot);
    let task: Box<dyn FnOnce() + Send + 'static> = Box::new(move || {
        let _permit = permit;
        let Some(request) = worker_slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        else {
            return;
        };
        if let Err(err) = handle_request(state, request) {
            eprintln!("mcp-target-ops HTTP request failed: {err}");
        }
    });

    if let Err(err) = spawn_worker(task) {
        eprintln!("mcp-target-ops failed to spawn HTTP worker thread: {err}");
        if let Some(request) = slot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            if let Err(resp_err) = respond_service_unavailable(request) {
                eprintln!("mcp-target-ops HTTP 503 response failed: {resp_err}");
            }
        }
    }
}

pub(super) type Params = BTreeMap<String, String>;

#[derive(Debug)]
pub(super) enum BodyReadError {
    TooLarge { limit: usize },
    Io(io::Error),
}

pub(super) fn read_bounded_body<R: Read>(
    reader: R,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, BodyReadError> {
    let mut body = Vec::new();
    reader
        .take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut body)
        .map_err(BodyReadError::Io)?;
    if body.len() > max_bytes {
        return Err(BodyReadError::TooLarge { limit: max_bytes });
    }
    Ok(body)
}

pub(super) fn read_request_body(
    request: &mut Request,
    max_bytes: usize,
) -> std::result::Result<Vec<u8>, BodyReadError> {
    if request.body_length().is_some_and(|len| len > max_bytes) {
        return Err(BodyReadError::TooLarge { limit: max_bytes });
    }
    read_bounded_body(request.as_reader(), max_bytes)
}

fn max_mcp_body_bytes(config: &Config) -> usize {
    mcp::max_mcp_message_bytes(config)
}

fn is_modern_http_request(parsed: Option<&Value>, protocol_header: Option<&str>) -> bool {
    parsed.is_some_and(mcp::contains_modern_request)
        || protocol_header == Some(mcp::MODERN_PROTOCOL)
}

pub fn serve_http(state: Arc<AppState>, addr: &str) -> Result<()> {
    let server = Server::http(addr)
        .map_err(|err| Error::Config(format!("failed to bind HTTP server on {addr}: {err}")))?;
    let limiter = ConcurrencyLimiter::new(MAX_CONCURRENT_HTTP_REQUESTS);

    eprintln!("mcp-target-ops listening on http://{addr}/mcp");
    for request in server.incoming_requests() {
        dispatch_request(Arc::clone(&state), request, &limiter, |task| {
            thread::Builder::new()
                .name("mcp-http-worker".to_string())
                .spawn(task)
                .map(|_| ())
        });
    }

    Ok(())
}

fn handle_request(state: Arc<AppState>, mut request: Request) -> Result<()> {
    let method = request.method().clone();
    let path = request_path(request.url());

    if path == "/dashboard" || path.starts_with("/dashboard/") {
        return dashboard::handle(state, request, method, &path);
    }

    if method == Method::Options {
        return respond_empty_with_allow(request, 204);
    }

    if is_public_endpoint(&method, path.as_str()) {
        return handle_public_request(state, request, method, path);
    }

    if !auth::request_authorized(&state, &request) {
        return response::respond_unauthorized(&state, request);
    }

    match (method, path.as_str()) {
        (Method::Post, MCP_PATH) => {
            let user_agent = header_value(&request, "user-agent").map(str::to_string);
            let (oauth_client_id, oauth_client_name) =
                auth::oauth_client_metadata(&state, &request);
            let body = match read_request_body(&mut request, max_mcp_body_bytes(&state.config)) {
                Ok(body) => body,
                Err(BodyReadError::TooLarge { limit }) => {
                    return respond_mcp_error(
                        request,
                        None,
                        413,
                        -32600,
                        &format!("request body exceeds maximum size of {limit} bytes"),
                    );
                }
                Err(BodyReadError::Io(err)) => return Err(Error::Io(err)),
            };
            let parsed = serde_json::from_slice::<Value>(&body).ok();
            let modern = is_modern_http_request(
                parsed.as_ref(),
                header_value(&request, "MCP-Protocol-Version"),
            );

            if modern {
                let header_error = validate_modern_headers(
                    parsed.as_ref(),
                    header_value(&request, "MCP-Protocol-Version"),
                    header_value(&request, "Mcp-Method"),
                    header_value(&request, "Mcp-Name"),
                );
                if let Err(message) = header_error {
                    return respond_mcp_error(request, parsed.as_ref(), 400, -32020, &message);
                }
            }

            // Modern requests have no protocol session. Stable application ownership
            // (e.g. jobs and terminals) is derived from the authenticated grant.
            let incoming_session = (!modern).then(|| auth::mcp_session_id(&request)).flatten();
            let grant_key = auth::job_owner_key(&state, &request);
            if let Some(session_id) = incoming_session.as_deref() {
                if state
                    .mcp_sessions
                    .check_owner(session_id, &grant_key)
                    .is_err()
                {
                    return respond_mcp_error(
                        request,
                        parsed.as_ref(),
                        403,
                        -32003,
                        "Mcp-Session-Id does not belong to the authenticated principal",
                    );
                }
            }
            let fallback_caller_key = if modern {
                // Same principal across access-token refresh and per-tool transports.
                grant_key.clone()
            } else {
                auth::credential_caller_key(&request)
            };
            let new_session = (!modern && incoming_session.is_none() && is_initialize_body(&body))
                .then(new_mcp_session_id);
            if let Some(session_id) = new_session.as_ref() {
                state
                    .mcp_sessions
                    .bind(session_id.clone(), grant_key.clone());
            }
            let mut caller =
                if let Some(session_id) = new_session.as_deref().or(incoming_session.as_deref()) {
                    Caller::from_scoped_session(session_id, &grant_key)
                } else {
                    let mut caller = Caller::from_key(&fallback_caller_key, "http");
                    caller.job_owner_key = grant_key;
                    caller
                };
            caller.user_agent = user_agent;
            caller.oauth_client_id = oauth_client_id;
            caller.oauth_client_name = oauth_client_name;
            match mcp::handle_json_bytes_for_context(state, &body, &caller)? {
                Some(response) => {
                    let status = if modern {
                        let value: Value = serde_json::from_slice(&response)?;
                        match value.pointer("/error/code").and_then(Value::as_i64) {
                            Some(-32601) => 404,
                            Some(-32022 | -32020 | -32602 | -32600 | -32700) => 400,
                            _ => 200,
                        }
                    } else {
                        200
                    };
                    if let Some(session_id) = new_session.as_deref() {
                        respond_bytes_with_headers(
                            request,
                            status,
                            response,
                            vec![("Mcp-Session-Id", session_id)],
                        )
                    } else {
                        respond_bytes(request, status, response)
                    }
                }
                None => respond_empty(request, 202),
            }
        }
        (Method::Delete, MCP_PATH) => {
            if let Some(session_id) = auth::mcp_session_id(&request) {
                let grant_key = auth::job_owner_key(&state, &request);
                if state
                    .mcp_sessions
                    .remove_for_owner(&session_id, &grant_key)
                    .is_err()
                {
                    return respond_json(
                        request,
                        403,
                        json!({
                            "error": "forbidden",
                            "message": "Mcp-Session-Id does not belong to the authenticated principal"
                        }),
                    );
                }
                if let Some(store) = state.activity.as_ref() {
                    if let Err(err) =
                        store.end_session(&Caller::scoped_session_key(&grant_key, &session_id))
                    {
                        eprintln!("mcp-target-ops activity session close failed: {err}");
                    }
                }
            }
            respond_empty(request, 204)
        }
        (Method::Get, MCP_PATH) => respond_json(
            request,
            405,
            json!({
                "error": "method not allowed",
                "endpoints": ["POST /mcp"]
            }),
        ),
        _ => respond_json(
            request,
            404,
            json!({
                "error": "not found",
                "endpoints": [
                    "GET /health",
                    "POST /mcp"
                ]
            }),
        ),
    }
}

/// The HTTP envelope is routing metadata. Verify it against the JSON-RPC body
/// before executing anything, so a proxy and Target Ops cannot disagree.
fn validate_modern_headers(
    value: Option<&Value>,
    protocol: Option<&str>,
    method: Option<&str>,
    name: Option<&str>,
) -> std::result::Result<(), String> {
    let value = value.ok_or("invalid modern JSON-RPC body")?;
    if !value.is_object() {
        return Err("modern MCP requires one JSON-RPC request per POST".into());
    }
    let body_version = value
        .pointer("/params/_meta/io.modelcontextprotocol~1protocolVersion")
        .and_then(Value::as_str)
        .ok_or("missing params._meta protocolVersion")?;
    if protocol != Some(body_version) {
        return Err("MCP-Protocol-Version header does not match params._meta".into());
    }
    let body_method = value
        .get("method")
        .and_then(Value::as_str)
        .ok_or("missing JSON-RPC method")?;
    if method != Some(body_method) {
        return Err("Mcp-Method header does not match method".into());
    }
    if body_method == "tools/call"
        || body_method == "prompts/get"
        || body_method == "resources/read"
    {
        let body_name = value
            .pointer(if body_method == "resources/read" {
                "/params/uri"
            } else {
                "/params/name"
            })
            .and_then(Value::as_str)
            .ok_or("missing MCP name in request parameters")?;
        let header_name = name
            .ok_or_else(|| "missing Mcp-Name header".to_string())
            .and_then(decode_header_value)?;
        if header_name != body_name {
            return Err("Mcp-Name header does not match request parameters".into());
        }
    }
    Ok(())
}

fn decode_header_value(value: &str) -> std::result::Result<String, String> {
    if let Some(encoded) = value
        .strip_prefix("=?base64?")
        .and_then(|encoded| encoded.strip_suffix("?="))
    {
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(encoded)
            .map_err(|_| "invalid Base64 Mcp-Name header")?;
        String::from_utf8(bytes).map_err(|_| "invalid UTF-8 Mcp-Name header".into())
    } else {
        Ok(value.to_owned())
    }
}

fn respond_mcp_error(
    request: Request,
    body: Option<&Value>,
    status: u16,
    code: i64,
    message: &str,
) -> Result<()> {
    let id = body
        .and_then(|body| body.get("id"))
        .cloned()
        .unwrap_or(Value::Null);
    respond_bytes(
        request,
        status,
        serde_json::to_vec(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": code, "message": message},
        }))?,
    )
}

fn is_initialize_body(body: &[u8]) -> bool {
    serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|value| {
            value
                .get("method")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .as_deref()
        == Some("initialize")
}

fn new_mcp_session_id() -> String {
    let mut bytes = [0_u8; 24];
    OsRng.fill_bytes(&mut bytes);
    let mut value = String::with_capacity(8 + bytes.len() * 2);
    value.push_str("session_");
    for byte in bytes {
        value.push_str(&format!("{byte:02x}"));
    }
    value
}

fn is_public_endpoint(method: &Method, path: &str) -> bool {
    if method == &Method::Get && path.starts_with(DOWNLOAD_PREFIX) {
        return true;
    }
    matches!(
        (method, path),
        (Method::Get, "/")
            | (Method::Get, FAVICON_PATH)
            | (Method::Get, "/health")
            | (Method::Get, PROTECTED_RESOURCE_METADATA_PATH)
            | (Method::Get, AUTHORIZATION_SERVER_METADATA_PATH)
            | (Method::Get, AUTHORIZE_PATH)
            | (Method::Post, AUTHORIZE_PATH)
            | (Method::Post, TOKEN_PATH)
            | (Method::Post, REGISTER_PATH)
    )
}

fn handle_public_request(
    state: Arc<AppState>,
    request: Request,
    method: Method,
    path: String,
) -> Result<()> {
    if method == Method::Get {
        if let Some(token) = path.strip_prefix(DOWNLOAD_PREFIX) {
            return match state.downloads.open(token)? {
                Some(download) => respond_download(request, download),
                None => respond_json(request, 404, json!({ "error": "download not found" })),
            };
        }
    }

    match (method.clone(), path.as_str()) {
        (Method::Get, FAVICON_PATH) => respond_icon(request),
        (Method::Get, "/") => {
            let base_url = public_base_url(&state, &request);
            respond_json(
                request,
                200,
                json!({
                    "name": state.config.server.name.clone(),
                    "version": state.config.server.version.clone(),
                    "endpoints": {
                        "health": endpoint(&base_url, "/health"),
                        "favicon": endpoint(&base_url, FAVICON_PATH),
                        "mcp": endpoint(&base_url, MCP_PATH),
                        "oauth_protected_resource": endpoint(&base_url, PROTECTED_RESOURCE_METADATA_PATH),
                        "oauth_authorization_server": endpoint(&base_url, AUTHORIZATION_SERVER_METADATA_PATH)
                    }
                }),
            )
        }
        (Method::Get, "/health") => respond_json(
            request,
            200,
            json!({
                "ok": true,
                "name": state.config.server.name.clone(),
                "version": state.config.server.version.clone(),
                "oauth_enabled": state.config.server.oauth_enabled,
            }),
        ),
        (Method::Get, PROTECTED_RESOURCE_METADATA_PATH)
        | (Method::Get, AUTHORIZATION_SERVER_METADATA_PATH)
        | (Method::Get, AUTHORIZE_PATH)
        | (Method::Post, AUTHORIZE_PATH)
        | (Method::Post, TOKEN_PATH)
        | (Method::Post, REGISTER_PATH) => {
            if !state.config.server.oauth_enabled {
                return respond_json(
                    request,
                    404,
                    json!({
                        "error": "not found",
                        "message": "OAuth is not enabled for this server"
                    }),
                );
            }

            oauth::handle_request(state, request, method, path)
        }
        _ => respond_json(request, 404, json!({ "error": "not found" })),
    }
}

pub(super) fn request_from_trusted_proxy(state: &AppState, request: &Request) -> bool {
    if state.config.server.trusted_proxies.is_empty() {
        return false;
    }
    request
        .remote_addr()
        .is_some_and(|addr| is_trusted_proxy(&state.config.server.trusted_proxies, addr.ip()))
}

pub(super) fn client_ip(state: &AppState, request: &Request) -> String {
    let peer_ip = request.remote_addr().map(|addr| addr.ip());
    if let Some(peer) = peer_ip {
        if is_trusted_proxy(&state.config.server.trusted_proxies, peer) {
            if let Some(forwarded_for) = header_value(request, "x-forwarded-for") {
                if let Some(resolved) =
                    resolve_forwarded_client_ip(forwarded_for, &state.config.server.trusted_proxies)
                {
                    return resolved.to_canonical().to_string();
                }
            }
            if let Some(real_ip) = header_value(request, "x-real-ip")
                .and_then(|value| value.trim().parse::<IpAddr>().ok())
            {
                return real_ip.to_canonical().to_string();
            }
        }
        return peer.to_canonical().to_string();
    }
    "unknown".to_string()
}

fn resolve_forwarded_client_ip(header: &str, trusted_proxies: &[String]) -> Option<IpAddr> {
    let mut leftmost_valid = None;
    for part in header.rsplit(',') {
        let trimmed = part.trim();
        let Ok(ip) = trimmed.parse::<IpAddr>() else {
            break;
        };
        leftmost_valid = Some(ip);
        if !is_trusted_proxy(trusted_proxies, ip) {
            return Some(ip);
        }
    }
    leftmost_valid
}

pub(crate) fn public_base_url(state: &AppState, request: &Request) -> String {
    if let Some(base_url) = &state.config.server.public_base_url {
        return base_url.trim_end_matches('/').to_string();
    }

    let trust_forwarded = request_from_trusted_proxy(state, request);
    let host = if trust_forwarded {
        header_value(request, "x-forwarded-host").and_then(valid_http_host)
    } else {
        None
    }
    .or_else(|| header_value(request, "host").and_then(valid_http_host))
    .unwrap_or("localhost");

    let proto = if trust_forwarded {
        header_value(request, "x-forwarded-proto").and_then(valid_forwarded_proto)
    } else {
        None
    }
    .unwrap_or_else(|| {
        if host_is_loopback(host) {
            "http"
        } else {
            "https"
        }
    });

    format!("{proto}://{host}")
}

fn valid_forwarded_proto(raw: &str) -> Option<&'static str> {
    if raw.eq_ignore_ascii_case("http") {
        Some("http")
    } else if raw.eq_ignore_ascii_case("https") {
        Some("https")
    } else {
        None
    }
}

fn valid_http_host(raw: &str) -> Option<&str> {
    if raw.is_empty()
        || raw.len() > 260
        || raw.bytes().any(|b| {
            !b.is_ascii_graphic() || matches!(b, b',' | b'@' | b'/' | b'\\' | b'?' | b'#' | b'%')
        })
    {
        return None;
    }

    if let Some(rest) = raw.strip_prefix('[') {
        let (addr_part, suffix) = rest.split_once(']')?;
        addr_part.parse::<Ipv6Addr>().ok()?;
        if !suffix.is_empty() {
            let port_str = suffix.strip_prefix(':')?;
            valid_port(port_str)?;
        }
        return Some(raw);
    }

    let (host_part, port_part) = match raw.split_once(':') {
        Some((host, port)) => (host, Some(port)),
        None => (raw, None),
    };
    if let Some(port) = port_part {
        if port.contains(':') {
            return None;
        }
        valid_port(port)?;
    }

    if host_part.is_empty() || host_part.len() > 253 {
        return None;
    }

    if host_part.parse::<Ipv4Addr>().is_ok() {
        return Some(raw);
    }

    if host_part.starts_with('.') || host_part.ends_with('.') {
        return None;
    }
    for label in host_part.split('.') {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return None;
        }
    }

    Some(raw)
}

fn valid_port(port: &str) -> Option<u16> {
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    port.parse::<u16>().ok().filter(|p| *p > 0)
}

fn host_is_loopback(host: &str) -> bool {
    if let Some(rest) = host.strip_prefix('[') {
        return rest
            .split_once(']')
            .and_then(|(addr, _)| addr.parse::<Ipv6Addr>().ok())
            .is_some_and(|ip| ip.is_loopback());
    }
    let bare = host.split(':').next().unwrap_or(host);
    bare.eq_ignore_ascii_case("localhost") || bare == "127.0.0.1"
}

fn endpoint(base_url: &str, path: &str) -> String {
    format!("{}{}", base_url.trim_end_matches('/'), path)
}

pub(super) fn header_value<'a>(request: &'a Request, name: &'static str) -> Option<&'a str> {
    request.headers().iter().find_map(|header| {
        if header.field.equiv(name) {
            Some(header.value.as_str())
        } else {
            None
        }
    })
}

fn request_path(url: &str) -> String {
    url.split('?').next().unwrap_or("/").to_string()
}

#[cfg(test)]
mod tests {
    use super::{is_public_endpoint, APP_ICON, DOWNLOAD_PREFIX, FAVICON_PATH};
    use tiny_http::Method;

    #[test]
    fn public_http_surface_is_limited_to_mcp_support_endpoints() {
        assert!(is_public_endpoint(&Method::Get, FAVICON_PATH));
        assert!(is_public_endpoint(
            &Method::Get,
            &format!("{DOWNLOAD_PREFIX}{}", "a".repeat(64))
        ));
        assert!(!is_public_endpoint(&Method::Get, "/openapi.json"));
        assert!(!is_public_endpoint(&Method::Get, "/actions/v1/targets"));
    }

    #[test]
    fn modern_http_routing_headers_must_match_request_body() {
        use super::{decode_header_value, validate_modern_headers};
        use serde_json::json;
        let body = json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{
            "name":"target_list","arguments":{},"_meta":{
                "io.modelcontextprotocol/protocolVersion":"2026-07-28",
                "io.modelcontextprotocol/clientCapabilities":{}
            }
        }});
        let check =
            |protocol, method, name| validate_modern_headers(Some(&body), protocol, method, name);
        assert!(check(Some("2026-07-28"), Some("tools/call"), Some("target_list")).is_ok());
        assert!(check(None, Some("tools/call"), Some("target_list")).is_err());
        assert!(check(Some("2025-06-18"), Some("tools/call"), Some("target_list")).is_err());
        assert!(check(Some("2026-07-28"), Some("tools/list"), Some("target_list")).is_err());
        assert!(check(Some("2026-07-28"), Some("tools/call"), None).is_err());
        assert!(check(Some("2026-07-28"), Some("tools/call"), Some("other")).is_err());

        let encoded = "=?base64?dGFyZ2V0X2xpc3Q=?=";
        assert_eq!(decode_header_value(encoded).unwrap(), "target_list");
        assert!(check(Some("2026-07-28"), Some("tools/call"), Some(encoded)).is_ok());
        assert!(decode_header_value("=?base64?not-base64?=").is_err());
    }

    #[test]
    fn embedded_icon_is_an_ico_file() {
        assert_eq!(&APP_ICON[..4], &[0, 0, 1, 0]);
    }

    #[test]
    fn bounded_body_reader_enforces_limit_without_unbounded_reads() {
        use super::{read_bounded_body, BodyReadError};
        use std::io::Read;

        assert_eq!(read_bounded_body(&b"hello"[..], 5).unwrap(), b"hello");
        assert_eq!(read_bounded_body(&b"hello"[..], 16).unwrap(), b"hello");

        match read_bounded_body(&b"hello!"[..], 5) {
            Err(BodyReadError::TooLarge { limit }) => assert_eq!(limit, 5),
            other => panic!("expected TooLarge, got {other:?}"),
        }

        // Verify an infinite stream stops after reading limit + 1 bytes.
        let mut repeated = std::io::repeat(b'x');
        match read_bounded_body(repeated.by_ref(), 1024) {
            Err(BodyReadError::TooLarge { limit }) => assert_eq!(limit, 1024),
            other => panic!("expected TooLarge on infinite stream, got {other:?}"),
        }
    }

    #[test]
    fn mcp_body_limit_scales_with_file_transfer_limit_and_keeps_floor() {
        use super::max_mcp_body_bytes;
        use crate::{core::config::Config, protocol::mcp::MIN_MCP_MESSAGE_BYTES};

        let mut config = Config::default();
        // Default 25 MiB * 2 = 50 MiB, clamped up to 64 MiB floor.
        assert_eq!(max_mcp_body_bytes(&config), MIN_MCP_MESSAGE_BYTES);

        config.runtime.file_transfer_default_max_bytes = 50 * 1024 * 1024;
        assert_eq!(max_mcp_body_bytes(&config), 100 * 1024 * 1024);
    }

    #[test]
    fn modern_batch_requests_cannot_bypass_modern_header_validation() {
        use super::{is_modern_http_request, validate_modern_headers};
        use serde_json::json;

        let discover_batch = json!([
            {"jsonrpc": "2.0", "id": 1, "method": "ping"},
            {"jsonrpc": "2.0", "id": 2, "method": "server/discover"}
        ]);
        assert!(is_modern_http_request(Some(&discover_batch), None));
        let err = validate_modern_headers(
            Some(&discover_batch),
            Some("2026-07-28"),
            Some("server/discover"),
            None,
        )
        .unwrap_err();
        assert!(err.contains("one JSON-RPC request per POST"));

        let meta_batch = json!([
            {"jsonrpc": "2.0", "id": 1, "method": "ping"},
            {
                "jsonrpc": "2.0",
                "id": 2,
                "method": "tools/list",
                "params": {
                    "_meta": {
                        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                        "io.modelcontextprotocol/clientCapabilities": {}
                    }
                }
            }
        ]);
        assert!(is_modern_http_request(Some(&meta_batch), None));
        assert!(validate_modern_headers(
            Some(&meta_batch),
            Some("2026-07-28"),
            Some("tools/list"),
            None,
        )
        .is_err());

        let legacy_batch = json!([
            {"jsonrpc": "2.0", "id": 1, "method": "ping"},
            {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}
        ]);
        assert!(!is_modern_http_request(Some(&legacy_batch), None));
        assert!(is_modern_http_request(
            Some(&legacy_batch),
            Some("2026-07-28")
        ));
        assert!(validate_modern_headers(
            Some(&legacy_batch),
            Some("2026-07-28"),
            Some("ping"),
            None,
        )
        .is_err());
    }

    #[test]
    fn http_post_rejects_modern_batch_with_400_and_minus_32020() {
        use super::handle_request;
        use crate::core::{config::Config, state::AppState};
        use serde_json::{json, Value};
        use std::{sync::Arc, thread};
        use tiny_http::Server;

        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.server.oauth_enabled = false;
        config.server.http_bearer_token = None;
        config.server.runtime_dir = temp.path().join("runtime");
        config.activity.enabled = false;
        let state = Arc::new(AppState::new(config).unwrap());

        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let handle = thread::spawn(move || {
            let req = server.recv().unwrap();
            handle_request(state, req).unwrap();
        });

        let client = reqwest::blocking::Client::new();
        let response = client
            .post(format!("http://{addr}/mcp"))
            .json(&json!([
                {"jsonrpc": "2.0", "id": 1, "method": "ping"},
                {"jsonrpc": "2.0", "id": 2, "method": "server/discover"}
            ]))
            .send()
            .unwrap();
        assert_eq!(response.status().as_u16(), 400);
        let body: Value = response.json().unwrap();
        assert_eq!(body["error"]["code"], -32020);
        assert!(body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("one JSON-RPC request per POST"));

        handle.join().unwrap();
    }

    #[test]
    fn host_and_proto_validators_reject_injection_and_multi_hop_values() {
        use super::{host_is_loopback, valid_forwarded_proto, valid_http_host};

        for good in [
            "localhost",
            "localhost:8080",
            "127.0.0.1",
            "127.0.0.1:9000",
            "[::1]",
            "[::1]:8443",
            "mcp.example.com",
            "mcp.example.com:443",
        ] {
            assert_eq!(valid_http_host(good), Some(good), "expected valid: {good}");
        }

        for bad in [
            "",
            "a.com, b.com",
            "evil.com@good.com",
            "good.com/path",
            "good.com\\path",
            "good.com?q=1",
            "good.com#frag",
            "good.com ",
            " good.com",
            "good.com:0",
            "good.com:99999",
            "good.com:abc",
            "good.com:80:80",
            "-bad.example.com",
            "bad-.example.com",
            ".example.com",
            "example.com.",
            "[::1]:0",
            "[not-ipv6]",
        ] {
            assert_eq!(valid_http_host(bad), None, "expected invalid: {bad:?}");
        }

        assert!(host_is_loopback("localhost"));
        assert!(host_is_loopback("localhost:8080"));
        assert!(host_is_loopback("127.0.0.1:8080"));
        assert!(host_is_loopback("[::1]:8080"));
        assert!(!host_is_loopback("localhost.evil.com"));

        assert_eq!(valid_forwarded_proto("http"), Some("http"));
        assert_eq!(valid_forwarded_proto("HTTPS"), Some("https"));
        assert_eq!(valid_forwarded_proto("https, http"), None);
        assert_eq!(valid_forwarded_proto(" http"), None);
        assert_eq!(valid_forwarded_proto("javascript"), None);
    }

    #[test]
    fn public_base_url_ignores_untrusted_forwarded_headers_and_validates_trusted_proxy_headers() {
        use super::{client_ip, public_base_url};
        use crate::core::{config::Config, state::AppState};
        use std::{
            io::{Read, Write},
            net::TcpStream,
            sync::Arc,
            thread,
        };
        use tempfile::tempdir;
        use tiny_http::{Response, Server};

        let temp = tempdir().expect("tempdir");

        // 1. Default (empty trusted_proxies): X-Forwarded-Host / X-Forwarded-Proto / X-Forwarded-For MUST be ignored.
        let mut untrusted_cfg = Config::default();
        untrusted_cfg.server.runtime_dir = temp.path().join("r1");
        untrusted_cfg.server.oauth_state_file = None;
        untrusted_cfg.activity.enabled = false;
        let untrusted_state = Arc::new(AppState::new(untrusted_cfg).unwrap());

        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let s1 = Arc::clone(&untrusted_state);
        let t1 = thread::spawn(move || {
            let req = server.recv().unwrap();
            let base = public_base_url(&s1, &req);
            let ip = client_ip(&s1, &req);
            req.respond(Response::from_string(format!("{base}|{ip}")))
                .unwrap();
        });
        let mut stream = TcpStream::connect(addr).unwrap();
        let raw = format!(
            "GET /health HTTP/1.1\r\nHost: {addr}\r\nX-Forwarded-Host: evil.example\r\nX-Forwarded-Proto: https\r\nX-Forwarded-For: 203.0.113.5\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(raw.as_bytes()).unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        t1.join().unwrap();
        assert!(
            resp.ends_with(&format!("http://{addr}|127.0.0.1")),
            "untrusted forwarded headers must be ignored, got: {resp}"
        );

        // 2. Trusted proxy configured: valid X-Forwarded-* honored, invalid rejected cleanly.
        let mut trusted_cfg = Config::default();
        trusted_cfg.server.runtime_dir = temp.path().join("r2");
        trusted_cfg.server.oauth_state_file = None;
        trusted_cfg.server.trusted_proxies = vec!["127.0.0.0/8".to_string()];
        trusted_cfg.activity.enabled = false;
        let trusted_state = Arc::new(AppState::new(trusted_cfg).unwrap());

        let server2 = Server::http("127.0.0.1:0").unwrap();
        let addr2 = server2.server_addr().to_ip().unwrap();
        let s2 = Arc::clone(&trusted_state);
        let t2 = thread::spawn(move || {
            for _ in 0..2 {
                let req = server2.recv().unwrap();
                let base = public_base_url(&s2, &req);
                let ip = client_ip(&s2, &req);
                req.respond(Response::from_string(format!("{base}|{ip}")))
                    .unwrap();
            }
        });
        let send = |headers: &str| -> String {
            let mut stream = TcpStream::connect(addr2).unwrap();
            let raw = format!("GET /health HTTP/1.1\r\n{headers}Connection: close\r\n\r\n");
            stream.write_all(raw.as_bytes()).unwrap();
            let mut out = String::new();
            stream.read_to_string(&mut out).unwrap();
            out
        };
        let good = send(&format!(
            "Host: {addr2}\r\nX-Forwarded-Host: api.example.com\r\nX-Forwarded-Proto: https\r\nX-Forwarded-For: 198.51.100.1, 203.0.113.9, 127.0.0.2\r\n"
        ));
        assert!(
            good.ends_with("https://api.example.com|203.0.113.9"),
            "trusted proxy valid headers failed, got: {good}"
        );
        let poisoned = send(&format!(
            "Host: {addr2}\r\nX-Forwarded-Host: evil.com, other.com\r\nX-Forwarded-Proto: https, http\r\n"
        ));
        assert!(
            poisoned.ends_with(&format!("http://{addr2}|127.0.0.1")),
            "multi-hop/invalid forwarded headers must fall back cleanly, got: {poisoned}"
        );
        t2.join().unwrap();
    }

    #[test]
    fn dispatch_request_returns_503_when_concurrency_cap_or_spawn_fails() {
        use super::{dispatch_request, ConcurrencyLimiter};
        use crate::core::{config::Config, state::AppState};
        use std::{
            io::{self, Read, Write},
            net::TcpStream,
            sync::Arc,
            thread,
        };
        use tempfile::tempdir;
        use tiny_http::Server;

        let temp = tempdir().unwrap();
        let mut config = Config::default();
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = false;
        let state = Arc::new(AppState::new(config).unwrap());

        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let limiter = Arc::new(ConcurrencyLimiter::new(1));

        let server_state = Arc::clone(&state);
        let server_limiter = Arc::clone(&limiter);
        let worker = thread::spawn(move || {
            // 1. Concurrency cap saturated -> 503 without spawning.
            let held_permit = server_limiter.try_acquire().expect("hold sole permit");
            let req1 = server.recv().unwrap();
            dispatch_request(Arc::clone(&server_state), req1, &server_limiter, |_task| {
                panic!("must not spawn when limiter is full")
            });
            drop(held_permit);
            assert_eq!(server_limiter.in_flight(), 0);

            // 2. Thread spawn failure -> 503 and permit is released.
            let req2 = server.recv().unwrap();
            dispatch_request(Arc::clone(&server_state), req2, &server_limiter, |_task| {
                Err(io::Error::new(io::ErrorKind::WouldBlock, "thread limit"))
            });
            assert_eq!(server_limiter.in_flight(), 0);
        });

        for label in ["saturated", "spawn_error"] {
            let mut stream = TcpStream::connect(addr).unwrap();
            let req = format!("GET /health HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
            stream.write_all(req.as_bytes()).unwrap();
            let mut resp = String::new();
            stream.read_to_string(&mut resp).unwrap();
            assert!(
                resp.starts_with("HTTP/1.1 503"),
                "{label}: expected 503, got: {resp}"
            );
            assert!(
                resp.to_ascii_lowercase().contains("retry-after: 1"),
                "{label}: expected Retry-After header, got: {resp}"
            );
        }

        worker.join().unwrap();
    }

    #[test]
    fn non_modern_mcp_session_is_bound_to_principal_across_post_and_delete() {
        use super::handle_request;
        use crate::core::{
            config::Config,
            oauth::{AuthorizationCodeRequest, TokenLifetimes},
            state::AppState,
        };
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        use sha2::{Digest, Sha256};
        use std::{
            io::{Read, Write},
            net::TcpStream,
            sync::Arc,
            thread,
        };
        use tempfile::tempdir;
        use tiny_http::Server;

        let temp = tempdir().unwrap();
        let mut config = Config::default();
        config.server.oauth_enabled = true;
        config.server.oauth_authorization_password = Some("test-oauth-pass".into());
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = true;
        config.activity.database_path = temp.path().join("activity/calls.sqlite3");
        let state = Arc::new(AppState::new(config).unwrap());

        // Mint two distinct OAuth grants (Principal A and Principal B).
        let (token_a, token_b) = {
            let mut oauth = state.oauth.lock().unwrap();
            let client = oauth
                .register_client(Some("Test".into()), vec!["https://example.com/cb".into()])
                .unwrap();
            let verifier = "verifier-123";
            let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
            let lifetimes = TokenLifetimes {
                access_token_secs: 600,
                refresh_token_secs: 1200,
            };
            let mut mint = || {
                let code = oauth
                    .issue_authorization_code(
                        AuthorizationCodeRequest {
                            client_id: client.client_id.clone(),
                            redirect_uri: "https://example.com/cb".into(),
                            code_challenge: challenge.clone(),
                            code_challenge_method: "S256".into(),
                            scopes: vec!["mcp:tools".into()],
                            resource: "https://mcp.example.com".into(),
                        },
                        600,
                    )
                    .unwrap();
                oauth
                    .exchange_authorization_code(
                        &code,
                        &client.client_id,
                        "https://example.com/cb",
                        verifier,
                        Some("https://mcp.example.com"),
                        lifetimes,
                    )
                    .unwrap()
                    .access_token
            };
            (mint(), mint())
        };

        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let server_state = Arc::clone(&state);
        let worker = thread::spawn(move || {
            for _ in 0..5 {
                let req = server.recv().unwrap();
                handle_request(Arc::clone(&server_state), req).unwrap();
            }
        });

        let send = |raw: String| -> String {
            let mut stream = TcpStream::connect(addr).unwrap();
            stream.write_all(raw.as_bytes()).unwrap();
            let mut out = String::new();
            stream.read_to_string(&mut out).unwrap();
            out
        };

        // 1. Principal A initializes a legacy MCP session.
        let init_body = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#;
        let init_resp = send(format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token_a}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{init_body}",
            init_body.len()
        ));
        assert!(init_resp.starts_with("HTTP/1.1 200"), "got: {init_resp}");
        let session_id = init_resp
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.eq_ignore_ascii_case("mcp-session-id")
                    .then(|| v.trim().to_string())
            })
            .expect("Mcp-Session-Id returned");

        // 2. Principal B tries to hijack Principal A's session via POST -> 403.
        let list_body = r#"{"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}"#;
        let hijack_post = send(format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token_b}\r\nMcp-Session-Id: {session_id}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{list_body}",
            list_body.len()
        ));
        assert!(
            hijack_post.starts_with("HTTP/1.1 403"),
            "cross-principal POST must return 403, got: {hijack_post}"
        );

        // 3. Principal B tries to close Principal A's session via DELETE -> 403.
        let hijack_delete = send(format!(
            "DELETE /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token_b}\r\nMcp-Session-Id: {session_id}\r\nConnection: close\r\n\r\n"
        ));
        assert!(
            hijack_delete.starts_with("HTTP/1.1 403"),
            "cross-principal DELETE must return 403, got: {hijack_delete}"
        );

        // 4. Principal A can still use its own session -> 200.
        let owner_post = send(format!(
            "POST /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token_a}\r\nMcp-Session-Id: {session_id}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{list_body}",
            list_body.len()
        ));
        assert!(
            owner_post.starts_with("HTTP/1.1 200"),
            "owner POST must succeed, got: {owner_post}"
        );

        // 5. Principal A can close its own session via DELETE -> 204.
        let owner_delete = send(format!(
            "DELETE /mcp HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {token_a}\r\nMcp-Session-Id: {session_id}\r\nConnection: close\r\n\r\n"
        ));
        assert!(
            owner_delete.starts_with("HTTP/1.1 204"),
            "owner DELETE must succeed, got: {owner_delete}"
        );

        worker.join().unwrap();
    }
}
