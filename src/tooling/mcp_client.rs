use crate::{
    core::{
        config::Config,
        error::{Error, Result},
        secret::SecretRef,
        state::AppState,
        target::{TargetId, TargetSource},
    },
    tooling::secret,
};
use reqwest::{
    blocking::{Client, Response},
    header::{HeaderMap, HeaderName, HeaderValue, ACCEPT, CONTENT_TYPE},
    redirect::Policy,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap, fs::OpenOptions, io::Read, path::Path, str::FromStr, time::Duration,
};

#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const SESSION_HEADER: &str = "mcp-session-id";
const PROTOCOL_VERSION_HEADER: &str = "MCP-Protocol-Version";
const MAX_MCP_FILE_CONFIG_BYTES: usize = 1024 * 1024;
const MAX_ERROR_BODY_CHARS: usize = 512;
const MAX_ERROR_BODY_READ_BYTES: usize = 4096;
const SESSION_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Serialize)]
pub struct McpServerSummary {
    pub name: String,
    pub description: Option<String>,
    pub enabled: bool,
    pub config_source: String,
    pub secret_target: Option<String>,
    pub static_header_names: Vec<String>,
    pub secret_header_names: Vec<String>,
    pub timeout_ms: u64,
    pub max_response_bytes: usize,
}

pub fn list_servers(state: &AppState) -> Vec<McpServerSummary> {
    state
        .config
        .mcp_servers
        .iter()
        .map(|(name, config)| McpServerSummary {
            name: name.clone(),
            description: config.description.clone(),
            enabled: config.enabled,
            config_source: if config.config_file.is_some() {
                "file".to_string()
            } else if config.url_secret.is_some() {
                "secret_ref".to_string()
            } else {
                "inline".to_string()
            },
            secret_target: if config.url_secret.is_some() || !config.secret_headers.is_empty() {
                Some(
                    config
                        .secret_target
                        .clone()
                        .unwrap_or_else(|| "local".to_string()),
                )
            } else {
                config.secret_target.clone()
            },
            static_header_names: config.headers.keys().cloned().collect(),
            secret_header_names: config.secret_headers.keys().cloned().collect(),
            timeout_ms: config.timeout_ms,
            max_response_bytes: config.max_response_bytes,
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdvertisedMcpServer {
    pub name: String,
    pub description: Option<String>,
}

pub fn enabled_servers(config: &Config) -> Vec<AdvertisedMcpServer> {
    config
        .mcp_servers
        .iter()
        .filter(|(_, server)| server.enabled)
        .map(|(name, server)| AdvertisedMcpServer {
            name: name.clone(),
            description: server.description.clone(),
        })
        .collect()
}

pub fn describe_enabled_servers(servers: &[AdvertisedMcpServer]) -> String {
    if servers.is_empty() {
        return "none".to_string();
    }
    servers
        .iter()
        .map(|server| match &server.description {
            Some(description) => format!("{} ({description})", server.name),
            None => server.name.clone(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn discovery_instructions(servers: &[AdvertisedMcpServer]) -> String {
    format!(
        "Target Ops enabled downstream MCP servers: {}. These services are accessed through the Target Ops gateway, not exposed as separate top-level tools. Call mcp_tools_list(server) to discover exact downstream tool names and input schemas, then mcp_tool_call(server, tool, arguments) to invoke them. mcp_server_list also shows disabled configured services; disabled services cannot be invoked.",
        describe_enabled_servers(servers)
    )
}

pub fn tools_list(state: &AppState, server: &str) -> Result<Value> {
    let mut client = DownstreamMcpClient::connect(state, server)?;
    client.initialize()?;
    client.request("tools/list", json!({}))
}

pub fn tool_call(state: &AppState, server: &str, tool: &str, arguments: Value) -> Result<Value> {
    if tool.trim().is_empty() {
        return Err(Error::Tool(
            "downstream MCP tool name must not be empty".to_string(),
        ));
    }
    if !arguments.is_object() {
        return Err(Error::Tool(
            "downstream MCP tool arguments must be a JSON object".to_string(),
        ));
    }

    let mut client = DownstreamMcpClient::connect(state, server)?;
    client.initialize()?;
    client.request(
        "tools/call",
        json!({
            "name": tool,
            "arguments": arguments,
        }),
    )
}

#[derive(Debug, Deserialize)]
struct McpFileConfig {
    url: String,
    #[serde(default)]
    headers: BTreeMap<String, String>,
}

struct DownstreamMcpClient {
    name: String,
    url: String,
    http: Client,
    timeout: Duration,
    headers: HeaderMap,
    session_id: Option<String>,
    protocol_version: Option<String>,
    max_response_bytes: usize,
    next_id: u64,
}

impl DownstreamMcpClient {
    fn connect(state: &AppState, name: &str) -> Result<Self> {
        let config = state.config.mcp_servers.get(name).ok_or_else(|| {
            Error::Tool(format!("downstream MCP server {name:?} is not configured"))
        })?;
        if !config.enabled {
            return Err(Error::Policy(format!(
                "downstream MCP server {name:?} is disabled"
            )));
        }

        let timeout = Duration::from_millis(config.timeout_ms);
        let needs_secret_target = config.url_secret.is_some() || !config.secret_headers.is_empty();
        let resolved_secret_target = if needs_secret_target {
            let secret_target = config.secret_target.as_deref().unwrap_or("local");
            let target = TargetId::from_str(secret_target)?;
            let target_config = state.get_target_config(&target)?;
            Some((target, target_config))
        } else {
            None
        };

        let (url, file_headers) = match (&config.config_file, &config.url, &config.url_secret) {
            (Some(path), None, None) => {
                let file_config = load_file_config(path, name)?;
                (file_config.url, file_config.headers)
            }
            (None, Some(url), None) => (url.clone(), BTreeMap::new()),
            (None, None, Some(secret_ref)) => {
                let (target, target_config) = resolved_secret_target
                    .as_ref()
                    .expect("secret target resolved for url_secret");
                let url = resolve_secret(state, target, target_config, secret_ref, timeout)?;
                (url, BTreeMap::new())
            }
            _ => {
                return Err(Error::Config(format!(
                    "mcp_servers.{name} must configure exactly one endpoint source"
                )))
            }
        };
        validate_url(&url, name)?;

        let mut headers = HeaderMap::new();
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        for (header_name, value) in &file_headers {
            insert_header(
                &mut headers,
                header_name,
                value,
                &format!("mcp_servers.{name}.config_file"),
            )?;
        }
        for (header_name, value) in &config.headers {
            insert_header(
                &mut headers,
                header_name,
                value,
                &format!("mcp_servers.{name}.headers"),
            )?;
        }
        if !config.secret_headers.is_empty() {
            let (target, target_config) = resolved_secret_target
                .as_ref()
                .expect("secret target resolved for secret_headers");
            for (header_name, secret_ref) in &config.secret_headers {
                let value = resolve_secret(state, target, target_config, secret_ref, timeout)?;
                insert_header(
                    &mut headers,
                    header_name,
                    &value,
                    &format!("mcp_servers.{name}.secret_headers"),
                )?;
            }
        }

        let http = Client::builder()
            .timeout(timeout)
            .redirect(Policy::none())
            .build()
            .map_err(|err| Error::Tool(format!("failed to build downstream MCP client: {err}")))?;

        Ok(Self {
            name: name.to_string(),
            url,
            http,
            timeout,
            headers,
            session_id: None,
            protocol_version: None,
            max_response_bytes: config.max_response_bytes,
            next_id: 1,
        })
    }

    fn initialize(&mut self) -> Result<()> {
        let result = self.request(
            "initialize",
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {
                    "name": "mcp-target-ops",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )?;

        let selected = result
            .get("protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or(MCP_PROTOCOL_VERSION);
        if selected.trim().is_empty() || selected.trim() != selected {
            return Err(Error::Tool(format!(
                "downstream MCP server {:?} returned an invalid protocol version",
                self.name
            )));
        }
        HeaderValue::from_str(selected).map_err(|_| {
            Error::Tool(format!(
                "downstream MCP server {:?} returned an invalid protocol version header value",
                self.name
            ))
        })?;
        self.protocol_version = Some(selected.to_string());

        self.notify("notifications/initialized", json!({}))
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let response = self.post(
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "method": method,
                "params": params,
            }),
            Some(id),
        )?;

        let message = response.ok_or_else(|| {
            Error::Tool(format!(
                "downstream MCP server {:?} returned no JSON-RPC response for {method}",
                self.name
            ))
        })?;
        if !json_rpc_id_matches(&message, id) {
            return Err(Error::Tool(format!(
                "downstream MCP server {:?} returned mismatched JSON-RPC id for {method}: expected {id}, got {}",
                self.name,
                compact_json(message.get("id").unwrap_or(&Value::Null))
            )));
        }
        if let Some(error) = message.get("error") {
            return Err(Error::Tool(format!(
                "downstream MCP server {:?} returned an error for {method}: {}",
                self.name,
                compact_json(error)
            )));
        }
        message.get("result").cloned().ok_or_else(|| {
            Error::Tool(format!(
                "downstream MCP server {:?} response for {method} has no result",
                self.name
            ))
        })
    }

    fn notify(&mut self, method: &str, params: Value) -> Result<()> {
        self.post(
            json!({
                "jsonrpc": "2.0",
                "method": method,
                "params": params,
            }),
            None,
        )?;
        Ok(())
    }

    fn post(&mut self, payload: Value, expected_id: Option<u64>) -> Result<Option<Value>> {
        let mut request = self
            .http
            .post(&self.url)
            .headers(self.headers.clone())
            .json(&payload);
        if let Some(session_id) = &self.session_id {
            request = request.header(SESSION_HEADER, session_id);
        }
        if let Some(protocol_version) = &self.protocol_version {
            request = request.header(PROTOCOL_VERSION_HEADER, protocol_version);
        }

        let response = request.send().map_err(|err| {
            Error::Tool(format!(
                "downstream MCP request to {:?} failed: {}",
                self.name,
                err.without_url()
            ))
        })?;
        self.handle_response(response, expected_id)
    }

    fn close_session(&mut self) {
        let Some(session_id) = self.session_id.take() else {
            return;
        };
        let mut headers = self.headers.clone();
        headers.remove(CONTENT_TYPE);
        let mut request = self
            .http
            .delete(&self.url)
            .timeout(self.timeout.min(SESSION_CLOSE_TIMEOUT))
            .headers(headers)
            .header(SESSION_HEADER, session_id);
        if let Some(protocol_version) = &self.protocol_version {
            request = request.header(PROTOCOL_VERSION_HEADER, protocol_version);
        }
        let _ = request.send();
    }

    fn handle_response(
        &mut self,
        response: Response,
        expected_id: Option<u64>,
    ) -> Result<Option<Value>> {
        let status = response.status();
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        if let Some(session_id) = response
            .headers()
            .get(SESSION_HEADER)
            .and_then(|value| value.to_str().ok())
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            self.session_id = Some(session_id.to_string());
        }

        if !status.is_success() {
            let mut preview = Vec::new();
            let limit = self.max_response_bytes.min(MAX_ERROR_BODY_READ_BYTES);
            let _ = response
                .take(limit.saturating_add(1) as u64)
                .read_to_end(&mut preview);
            let truncated_on_read = preview.len() > limit;
            if truncated_on_read {
                preview.truncate(limit);
            }
            return Err(Error::Tool(format!(
                "downstream MCP server {:?} returned HTTP {}: {}",
                self.name,
                status.as_u16(),
                truncate_error_body(&preview, truncated_on_read)
            )));
        }

        let Some(expected_id) = expected_id else {
            return Ok(None);
        };

        let media_type = content_type.split(';').next().unwrap_or("").trim();
        if media_type == "application/json" {
            let body = read_bounded(response, self.max_response_bytes, &self.name)?;
            if body.is_empty() {
                return Ok(None);
            }
            let message: Value = serde_json::from_slice(&body)
                .map_err(|err| Error::Tool(format!("invalid downstream MCP JSON: {err}")))?;
            if !message.is_object() || !json_rpc_id_matches(&message, expected_id) {
                return Err(Error::Tool(format!(
                    "downstream MCP server {:?} returned mismatched JSON-RPC id: expected {expected_id}, got {}",
                    self.name,
                    compact_json(message.get("id").unwrap_or(&Value::Null))
                )));
            }
            return Ok(Some(message));
        }
        if media_type == "text/event-stream" {
            return read_sse_message(response, expected_id, self.max_response_bytes, &self.name)
                .map(Some);
        }

        Err(Error::Tool(format!(
            "downstream MCP server {:?} returned unsupported content-type {:?}",
            self.name, content_type
        )))
    }
}

impl Drop for DownstreamMcpClient {
    fn drop(&mut self) {
        self.close_session();
    }
}

fn resolve_secret(
    state: &AppState,
    target: &TargetId,
    target_config: &crate::core::config::TargetConfig,
    secret_ref: &SecretRef,
    timeout: Duration,
) -> Result<String> {
    secret::resolve_ref(
        state,
        target,
        target_config,
        TargetSource::Explicit,
        secret_ref,
        timeout,
    )
}

fn load_file_config(path: &Path, name: &str) -> Result<McpFileConfig> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    options.custom_flags(libc::O_NONBLOCK);

    let file = options.open(path).map_err(|err| {
        Error::Config(format!(
            "failed to open downstream MCP config {} for {name:?}: {err}",
            path.display()
        ))
    })?;
    let metadata = file.metadata().map_err(|err| {
        Error::Config(format!(
            "failed to inspect downstream MCP config {} for {name:?}: {err}",
            path.display()
        ))
    })?;
    if !metadata.is_file() {
        return Err(Error::Policy(format!(
            "downstream MCP config {} for {name:?} must be a regular file",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(Error::Policy(format!(
                "downstream MCP config {} for {name:?} must not be group/world accessible; use mode 0600",
                path.display()
            )));
        }
    }
    if metadata.len() > MAX_MCP_FILE_CONFIG_BYTES as u64 {
        return Err(Error::Config(format!(
            "downstream MCP config {} for {name:?} exceeds maximum size of {MAX_MCP_FILE_CONFIG_BYTES} bytes",
            path.display()
        )));
    }

    let mut raw = Vec::new();
    file.take((MAX_MCP_FILE_CONFIG_BYTES as u64).saturating_add(1))
        .read_to_end(&mut raw)
        .map_err(|err| {
            Error::Config(format!(
                "failed to read downstream MCP config {} for {name:?}: {err}",
                path.display()
            ))
        })?;
    if raw.len() > MAX_MCP_FILE_CONFIG_BYTES {
        return Err(Error::Config(format!(
            "downstream MCP config {} for {name:?} exceeds maximum size of {MAX_MCP_FILE_CONFIG_BYTES} bytes",
            path.display()
        )));
    }

    let text = String::from_utf8(raw).map_err(|err| {
        Error::Config(format!(
            "downstream MCP config {} for {name:?} is not valid UTF-8: {err}",
            path.display()
        ))
    })?;
    let config: McpFileConfig = toml::from_str(&text).map_err(|err| {
        let location = err
            .span()
            .map(|span| {
                let (line, col) = line_column_for_offset(&text, span.start);
                format!(" at line {line}, column {col}")
            })
            .unwrap_or_default();
        Error::Config(format!(
            "failed to parse downstream MCP config {} for {name:?}: invalid TOML syntax or schema{location} (details redacted)",
            path.display()
        ))
    })?;
    if config.url.trim().is_empty() || config.url.trim() != config.url {
        return Err(Error::Config(format!(
            "downstream MCP config {} for {name:?} has an empty or padded url",
            path.display()
        )));
    }
    validate_url(&config.url, name)?;
    let context = format!("mcp_servers.{name}.config_file");
    for (header_name, value) in &config.headers {
        validate_custom_header(header_name, Some(value), &context)?;
    }
    Ok(config)
}

pub(crate) fn is_reserved_header_name(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "host"
            | "content-length"
            | "transfer-encoding"
            | "connection"
            | "keep-alive"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "upgrade"
            | "content-type"
            | "accept"
            | "mcp-session-id"
            | "mcp-protocol-version"
    )
}

pub(crate) fn validate_custom_header(
    name: &str,
    value: Option<&str>,
    context: &str,
) -> Result<(HeaderName, Option<HeaderValue>)> {
    let header_name = HeaderName::from_bytes(name.as_bytes()).map_err(|err| {
        Error::Config(format!(
            "invalid downstream MCP header name {name:?} in {context}: {err}"
        ))
    })?;
    if is_reserved_header_name(header_name.as_str()) {
        return Err(Error::Config(format!(
            "reserved downstream MCP header {name:?} in {context} cannot be overridden"
        )));
    }
    let header_value = match value {
        Some(value) => Some(HeaderValue::from_str(value).map_err(|err| {
            Error::Config(format!(
                "invalid downstream MCP header value for {name:?} in {context}: {err}"
            ))
        })?),
        None => None,
    };
    Ok((header_name, header_value))
}

fn insert_header(headers: &mut HeaderMap, name: &str, value: &str, context: &str) -> Result<()> {
    let (header_name, header_value) = validate_custom_header(name, Some(value), context)?;
    headers.insert(header_name, header_value.expect("header value validated"));
    Ok(())
}

pub(crate) fn validate_url(url: &str, name: &str) -> Result<()> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|err| Error::Config(format!("mcp_servers.{name} has invalid URL: {err}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return Err(Error::Config(format!(
            "mcp_servers.{name} URL must use http or https"
        )));
    }
    if parsed.host_str().is_none() {
        return Err(Error::Config(format!(
            "mcp_servers.{name} URL must include a host"
        )));
    }
    if parsed.username() != "" || parsed.password().is_some() {
        return Err(Error::Config(format!(
            "mcp_servers.{name} URL must not contain userinfo credentials"
        )));
    }
    Ok(())
}

fn sanitize_response_read_error(err: std::io::Error, server_name: &str) -> Error {
    if err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<reqwest::Error>())
        .is_some()
    {
        if let Some(inner) = err.into_inner() {
            if let Ok(req_err) = inner.downcast::<reqwest::Error>() {
                return Error::Tool(format!(
                    "failed to read downstream MCP response from {server_name:?}: {}",
                    req_err.without_url()
                ));
            }
        }
        return Error::Tool(format!(
            "failed to read downstream MCP response from {server_name:?}"
        ));
    }
    Error::Io(err)
}

fn line_column_for_offset(text: &str, byte_offset: usize) -> (usize, usize) {
    let clamped = byte_offset.min(text.len());
    let mut line = 1usize;
    let mut col = 1usize;
    for (idx, ch) in text.char_indices() {
        if idx >= clamped {
            break;
        }
        if ch == '\n' {
            line += 1;
            col = 1;
        } else if ch != '\r' {
            col += 1;
        }
    }
    (line, col)
}

fn read_bounded(mut response: Response, max_bytes: usize, server_name: &str) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    let mut limited = response.by_ref().take(max_bytes.saturating_add(1) as u64);
    limited
        .read_to_end(&mut body)
        .map_err(|err| sanitize_response_read_error(err, server_name))?;
    if body.len() > max_bytes {
        return Err(Error::Tool(format!(
            "downstream MCP response exceeded max_response_bytes ({max_bytes})"
        )));
    }
    Ok(body)
}

fn truncate_error_body(body: &[u8], truncated_on_read: bool) -> String {
    let text = String::from_utf8_lossy(body);
    let trimmed = text.trim();
    let mut chars = trimmed.chars();
    let prefix: String = chars.by_ref().take(MAX_ERROR_BODY_CHARS).collect();
    if truncated_on_read || chars.next().is_some() {
        format!("{prefix}... (truncated)")
    } else {
        prefix
    }
}

fn json_rpc_id_matches(message: &Value, expected_id: u64) -> bool {
    message
        .get("id")
        .and_then(Value::as_u64)
        .is_some_and(|id| id == expected_id)
}

enum SseEventOutcome {
    Matched(Value),
    MismatchedId(Value),
    Ignored,
}

fn process_sse_event(
    event_data: &mut Vec<u8>,
    has_data: &mut bool,
    expected_id: u64,
) -> SseEventOutcome {
    if !*has_data {
        return SseEventOutcome::Ignored;
    }
    *has_data = false;
    let payload = std::mem::take(event_data);
    if payload.iter().all(u8::is_ascii_whitespace) {
        return SseEventOutcome::Ignored;
    }
    let Ok(message) = serde_json::from_slice::<Value>(&payload) else {
        // Ignore non-JSON keepalive / priming / heartbeat frames.
        return SseEventOutcome::Ignored;
    };
    if message.is_object() && (message.get("result").is_some() || message.get("error").is_some()) {
        if json_rpc_id_matches(&message, expected_id) {
            return SseEventOutcome::Matched(message);
        }
        return SseEventOutcome::MismatchedId(message.get("id").cloned().unwrap_or(Value::Null));
    }
    SseEventOutcome::Ignored
}

fn process_sse_line(
    line_buf: &mut Vec<u8>,
    first_line: &mut bool,
    event_data: &mut Vec<u8>,
    has_data: &mut bool,
) {
    let mut line = line_buf.as_slice();
    if *first_line {
        *first_line = false;
        if let Some(stripped) = line.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
            line = stripped;
        }
    }
    if let Some(rest) = line.strip_prefix(b"data:") {
        let value = rest.strip_prefix(b" ").unwrap_or(rest);
        if *has_data {
            event_data.push(b'\n');
        }
        event_data.extend_from_slice(value);
        *has_data = true;
    }
    line_buf.clear();
}

fn read_sse_message<R: Read>(
    mut reader: R,
    expected_id: u64,
    max_bytes: usize,
    server_name: &str,
) -> Result<Value> {
    let mut chunk = [0u8; 4096];
    let mut total_bytes = 0usize;
    let mut line_buf = Vec::new();
    let mut event_data = Vec::new();
    let mut has_data = false;
    let mut first_line = true;
    let mut pending_lf = false;
    let mut mismatched_id: Option<Value> = None;

    loop {
        let read_limit = chunk
            .len()
            .min(max_bytes.saturating_sub(total_bytes).saturating_add(1));
        let n = match reader.read(&mut chunk[..read_limit]) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(sanitize_response_read_error(err, server_name)),
        };

        for &byte in &chunk[..n] {
            total_bytes += 1;
            if total_bytes > max_bytes {
                return Err(Error::Tool(format!(
                    "downstream MCP response exceeded max_response_bytes ({max_bytes})"
                )));
            }

            if pending_lf {
                pending_lf = false;
                if byte == b'\n' {
                    continue;
                }
            }

            if byte == b'\n' || byte == b'\r' {
                if byte == b'\r' {
                    pending_lf = true;
                }
                if line_buf.is_empty() {
                    first_line = false;
                    match process_sse_event(&mut event_data, &mut has_data, expected_id) {
                        SseEventOutcome::Matched(message) => return Ok(message),
                        SseEventOutcome::MismatchedId(actual_id) => {
                            mismatched_id.get_or_insert(actual_id);
                        }
                        SseEventOutcome::Ignored => {}
                    }
                } else {
                    process_sse_line(
                        &mut line_buf,
                        &mut first_line,
                        &mut event_data,
                        &mut has_data,
                    );
                }
            } else {
                line_buf.push(byte);
            }
        }
    }

    if !line_buf.is_empty() {
        process_sse_line(
            &mut line_buf,
            &mut first_line,
            &mut event_data,
            &mut has_data,
        );
    }
    match process_sse_event(&mut event_data, &mut has_data, expected_id) {
        SseEventOutcome::Matched(message) => return Ok(message),
        SseEventOutcome::MismatchedId(actual_id) => {
            mismatched_id.get_or_insert(actual_id);
        }
        SseEventOutcome::Ignored => {}
    }

    if let Some(actual_id) = mismatched_id {
        return Err(Error::Tool(format!(
            "downstream MCP SSE response JSON-RPC id mismatch: expected {expected_id}, got {}",
            compact_json(&actual_id)
        )));
    }
    Err(Error::Tool(format!(
        "downstream MCP SSE response contained no JSON-RPC result for id {expected_id}"
    )))
}

#[cfg(test)]
fn parse_sse_message(text: &str, expected_id: u64) -> Result<Value> {
    read_sse_message(text.as_bytes(), expected_id, text.len(), "sse")
}

fn compact_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "<unserializable error>".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovery_stays_local_and_filters_disabled_servers() {
        let mut config = Config::default();
        config.mcp_servers.insert(
            "memory".into(),
            toml::from_str("enabled = true\ndescription = 'Private memory'\nurl = 'https://hidden.invalid/mcp'").unwrap(),
        );
        config.mcp_servers.insert(
            "unlisted_service".into(),
            toml::from_str("enabled = false\nurl = 'https://hidden2.invalid/mcp'").unwrap(),
        );
        let enabled = enabled_servers(&config);
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].name, "memory");
        let instructions = discovery_instructions(&enabled);
        assert!(instructions.contains("memory (Private memory)"));
        assert!(!instructions.contains("unlisted_service"));
        assert!(!instructions.contains("hidden.invalid"));
        assert!(discovery_instructions(&[]).contains("servers: none"));
    }

    #[test]
    fn parses_sse_json_rpc_response_with_priming_and_id_matching() {
        let value = parse_sse_message(
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\n",
            1,
        )
        .unwrap();
        assert_eq!(value["result"]["ok"], true);

        // Skips empty data priming events, comments, notifications, and unrelated response IDs.
        let sse = concat!(
            "id: prime-1\r\ndata:\r\n\r\n",
            ": keepalive\r\n\r\n",
            "id: prime-2\ndata:   \n\n",
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":1}}\n\n",
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":99,\"result\":{\"wrong\":true}}\n\n",
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[\"a\"]}}\n\n",
        );
        let matched = parse_sse_message(sse, 2).unwrap();
        assert_eq!(matched["id"], 2);
        assert_eq!(matched["result"]["tools"], json!(["a"]));

        // Mismatched ID without a matching message fails cleanly.
        let mismatch = parse_sse_message(
            "id: 1\ndata:\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":7,\"result\":{}}\n\n",
            2,
        )
        .unwrap_err()
        .to_string();
        assert!(mismatch.contains("id mismatch"));
        assert!(mismatch.contains("expected 2"));

        // Only priming events fails cleanly.
        let priming_only = parse_sse_message("id: 1\ndata:\n\n", 1)
            .unwrap_err()
            .to_string();
        assert!(priming_only.contains("no JSON-RPC result"));
    }

    #[test]
    fn rejects_non_http_urls() {
        assert!(validate_url("file:///tmp/x", "bad").is_err());
        assert!(validate_url("https://user:pass@example.com/mcp", "bad").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn file_config_requires_private_regular_file_size_limit_and_safe_headers() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("memory.toml");
        fs::write(
            &path,
            "url = \"https://example.com/mcp\"\n[headers]\nAuthorization = \"Bearer hidden\"\n",
        )
        .unwrap();

        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let loaded = load_file_config(&path, "memory").unwrap();
        assert_eq!(loaded.url, "https://example.com/mcp");
        assert!(loaded.headers.contains_key("Authorization"));

        // Group/world-readable file is rejected.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(load_file_config(&path, "memory").is_err());

        // Directory (non-regular file) is rejected via fstat.
        let subdir = dir.path().join("not-a-file");
        fs::create_dir(&subdir).unwrap();
        fs::set_permissions(&subdir, fs::Permissions::from_mode(0o700)).unwrap();
        let err = load_file_config(&subdir, "memory").unwrap_err().to_string();
        assert!(err.contains("regular file"));

        // Oversized config file (> 1 MiB) is rejected.
        let oversized = dir.path().join("oversized.toml");
        let mut content = String::from("url = \"https://example.com/mcp\"\n# ");
        content.push_str(&"a".repeat(MAX_MCP_FILE_CONFIG_BYTES + 16));
        fs::write(&oversized, content).unwrap();
        fs::set_permissions(&oversized, fs::Permissions::from_mode(0o600)).unwrap();
        let err = load_file_config(&oversized, "memory")
            .unwrap_err()
            .to_string();
        assert!(err.contains("exceeds maximum size"));

        // Reserved header in file config is rejected.
        let reserved = dir.path().join("reserved.toml");
        fs::write(
            &reserved,
            "url = \"https://example.com/mcp\"\n[headers]\nMCP-Protocol-Version = \"2099-01-01\"\n",
        )
        .unwrap();
        fs::set_permissions(&reserved, fs::Permissions::from_mode(0o600)).unwrap();
        let err = load_file_config(&reserved, "memory")
            .unwrap_err()
            .to_string();
        assert!(err.contains("reserved downstream MCP header"));
    }

    #[test]
    fn connect_does_not_require_local_target_for_static_url_and_blocks_reserved_headers() {
        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.activity.enabled = false;
        config.server.runtime_dir = temp.path().join("runtime");
        config.targets.clear();
        config.mcp_servers.insert(
            "static_srv".into(),
            toml::from_str("enabled = true\nurl = 'http://127.0.0.1:1/mcp'").unwrap(),
        );
        config.mcp_servers.insert(
            "bad_hdr".into(),
            toml::from_str(
                "enabled = true\nurl = 'http://127.0.0.1:1/mcp'\n[headers]\nHost = 'evil.example'\n",
            )
            .unwrap(),
        );
        let state = AppState::new(config).unwrap();

        assert!(DownstreamMcpClient::connect(&state, "static_srv").is_ok());
        let listed = list_servers(&state);
        let summary = listed.iter().find(|s| s.name == "static_srv").unwrap();
        assert_eq!(summary.secret_target, None);

        let err = DownstreamMcpClient::connect(&state, "bad_hdr")
            .err()
            .expect("reserved header must be rejected")
            .to_string();
        assert!(err.contains("reserved downstream MCP header"));
    }

    fn state_with_mock_server(url: String) -> (tempfile::TempDir, AppState) {
        let temp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.activity.enabled = false;
        config.server.runtime_dir = temp.path().join("runtime");
        config.targets.clear();
        config.mcp_servers.insert(
            "mock".into(),
            toml::from_str(&format!(
                "enabled = true\nurl = {:?}\ntimeout_ms = 5000\n",
                url
            ))
            .unwrap(),
        );
        let state = AppState::new(config).unwrap();
        (temp, state)
    }

    fn req_header<'a>(request: &'a tiny_http::Request, name: &'static str) -> Option<&'a str> {
        request.headers().iter().find_map(|header| {
            if header.field.equiv(name) {
                Some(header.value.as_str())
            } else {
                None
            }
        })
    }

    #[test]
    fn mock_downstream_negotiates_protocol_version_preserves_session_and_handles_sse_priming() {
        use std::{sync::Arc, sync::Mutex, thread};
        use tiny_http::{Header, Method, Response as HttpResponse, Server};

        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let observed = Arc::new(Mutex::new(
            Vec::<(String, Option<String>, Option<String>)>::new(),
        ));
        let observed_bg = Arc::clone(&observed);

        let handle = thread::spawn(move || {
            for step in 0..4 {
                let mut req = server.recv().unwrap();
                let proto = req_header(&req, "MCP-Protocol-Version").map(str::to_string);
                let session = req_header(&req, "Mcp-Session-Id").map(str::to_string);

                if step == 3 {
                    assert_eq!(*req.method(), Method::Delete);
                    observed_bg
                        .lock()
                        .unwrap()
                        .push(("DELETE".to_string(), proto, session));
                    req.respond(HttpResponse::empty(204)).unwrap();
                    continue;
                }

                let mut body = String::new();
                req.as_reader().read_to_string(&mut body).unwrap();
                let payload: Value = serde_json::from_str(&body).unwrap();
                let method = payload["method"].as_str().unwrap().to_string();
                observed_bg.lock().unwrap().push((method, proto, session));

                match step {
                    0 => {
                        let resp = HttpResponse::from_string(
                            json!({
                                "jsonrpc": "2.0",
                                "id": 1,
                                "result": {
                                    "protocolVersion": "2025-03-26",
                                    "capabilities": {}
                                }
                            })
                            .to_string(),
                        )
                        .with_header(
                            Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                                .unwrap(),
                        )
                        .with_header(
                            Header::from_bytes(&b"Mcp-Session-Id"[..], &b"sess-abc"[..]).unwrap(),
                        );
                        req.respond(resp).unwrap();
                    }
                    1 => {
                        // Return blank Mcp-Session-Id to verify client keeps existing "sess-abc".
                        let resp = HttpResponse::empty(202).with_header(
                            Header::from_bytes(&b"Mcp-Session-Id"[..], &b"   "[..]).unwrap(),
                        );
                        req.respond(resp).unwrap();
                    }
                    2 => {
                        let sse = concat!(
                            "id: 1\ndata:\n\n",
                            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/message\",\"params\":{}}\n\n",
                            "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"ping_tool\"}]}}\n\n",
                        );
                        let resp = HttpResponse::from_string(sse).with_header(
                            Header::from_bytes(
                                &b"Content-Type"[..],
                                &b"text/event-stream; charset=utf-8"[..],
                            )
                            .unwrap(),
                        );
                        req.respond(resp).unwrap();
                    }
                    _ => unreachable!(),
                }
            }
        });

        let (_temp, state) = state_with_mock_server(format!("http://{addr}/mcp"));
        let result = tools_list(&state, "mock").unwrap();
        assert_eq!(result["tools"][0]["name"], "ping_tool");
        handle.join().unwrap();

        let recorded = observed.lock().unwrap();
        assert_eq!(recorded.len(), 4);
        // initialize: no MCP-Protocol-Version or Mcp-Session-Id yet.
        assert_eq!(recorded[0], ("initialize".into(), None, None));
        // notifications/initialized: includes negotiated version & session ID.
        assert_eq!(
            recorded[1],
            (
                "notifications/initialized".into(),
                Some("2025-03-26".into()),
                Some("sess-abc".into())
            )
        );
        // tools/list: keeps negotiated version & session ID despite blank header on 202.
        assert_eq!(
            recorded[2],
            (
                "tools/list".into(),
                Some("2025-03-26".into()),
                Some("sess-abc".into())
            )
        );
        // Drop sends HTTP DELETE with session ID and negotiated protocol version.
        assert_eq!(
            recorded[3],
            (
                "DELETE".into(),
                Some("2025-03-26".into()),
                Some("sess-abc".into())
            )
        );
    }

    #[test]
    fn mock_downstream_rejects_mismatched_json_and_sse_ids() {
        use std::thread;
        use tiny_http::{Header, Response as HttpResponse, Server};

        for (content_type, body) in [
            (
                "application/json",
                json!({"jsonrpc": "2.0", "id": 999, "result": {"protocolVersion": "2025-06-18"}})
                    .to_string(),
            ),
            (
                "text/event-stream",
                "id: 1\ndata:\n\nevent: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":999,\"result\":{\"protocolVersion\":\"2025-06-18\"}}\n\n"
                    .to_string(),
            ),
        ] {
            let server = Server::http("127.0.0.1:0").unwrap();
            let addr = server.server_addr().to_ip().unwrap();
            let ct = content_type.to_string();
            let resp_body = body.clone();
            let handle = thread::spawn(move || {
                let req = server.recv().unwrap();
                let resp = HttpResponse::from_string(resp_body).with_header(
                    Header::from_bytes(&b"Content-Type"[..], ct.as_bytes()).unwrap(),
                );
                req.respond(resp).unwrap();
            });

            let (_temp, state) = state_with_mock_server(format!("http://{addr}/mcp"));
            let err = tools_list(&state, "mock").unwrap_err().to_string();
            handle.join().unwrap();
            assert!(
                err.contains("id mismatch") || err.contains("mismatched JSON-RPC id"),
                "expected id mismatch for {content_type}, got: {err}"
            );
        }
    }

    #[test]
    fn mock_downstream_truncates_large_non_2xx_error_body() {
        use std::thread;
        use tiny_http::{Response as HttpResponse, Server};

        let server = Server::http("127.0.0.1:0").unwrap();
        let addr = server.server_addr().to_ip().unwrap();
        let handle = thread::spawn(move || {
            let req = server.recv().unwrap();
            let huge_error = "E".repeat(10_000);
            let resp = HttpResponse::from_string(huge_error).with_status_code(502);
            req.respond(resp).unwrap();
        });

        let (_temp, state) = state_with_mock_server(format!("http://{addr}/mcp"));
        let err = tools_list(&state, "mock").unwrap_err().to_string();
        handle.join().unwrap();

        assert!(err.contains("HTTP 502"), "got: {err}");
        assert!(err.contains("... (truncated)"), "got: {err}");
        assert!(
            err.len() < 700,
            "error message should be truncated, got {} bytes",
            err.len()
        );
    }

    #[test]
    fn post_redacts_secret_query_url_from_transport_errors() {
        use std::net::TcpListener;

        let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);

        let secret_url = format!(
            "http://{closed_addr}/mcp?api_key=SUPER_SECRET_QUERY_TOKEN_999&token=TOP_SECRET_2"
        );
        let (_temp, state) = state_with_mock_server(secret_url);
        let err = tools_list(&state, "mock").unwrap_err().to_string();

        assert!(
            err.contains("downstream MCP request to \"mock\" failed:"),
            "unexpected error: {err}"
        );
        assert!(
            !err.contains("SUPER_SECRET_QUERY_TOKEN_999"),
            "query secret leaked into error: {err}"
        );
        assert!(
            !err.contains("TOP_SECRET_2"),
            "secondary query secret leaked into error: {err}"
        );
        assert!(
            !err.contains("api_key="),
            "query parameter name leaked into error: {err}"
        );

        #[cfg(unix)]
        {
            use std::{fs, os::unix::fs::PermissionsExt};

            let temp = tempfile::tempdir().unwrap();
            let cfg_path = temp.path().join("secret_mcp.toml");
            fs::write(
                &cfg_path,
                format!("url = \"http://{closed_addr}/mcp?key=FILE_URL_SECRET_777\"\n"),
            )
            .unwrap();
            fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o600)).unwrap();

            let mut config = Config::default();
            config.activity.enabled = false;
            config.server.runtime_dir = temp.path().join("runtime");
            config.targets.clear();
            config.mcp_servers.insert(
                "file_secret_srv".into(),
                toml::from_str(&format!(
                    "enabled = true\nconfig_file = {:?}\ntimeout_ms = 2000\n",
                    cfg_path
                ))
                .unwrap(),
            );
            let state = AppState::new(config).unwrap();
            let err = tools_list(&state, "file_secret_srv")
                .unwrap_err()
                .to_string();
            assert!(
                !err.contains("FILE_URL_SECRET_777"),
                "0600 file URL secret leaked into error: {err}"
            );
            assert!(
                !err.contains("key="),
                "0600 file URL query leaked into error: {err}"
            );
        }
    }

    #[test]
    fn drop_closes_session_with_delete_on_success_and_error() {
        use std::{sync::Arc, sync::Mutex, thread};
        use tiny_http::{Header, Method, Response as HttpResponse, Server};

        #[derive(Debug, PartialEq, Eq)]
        struct DeleteObservation {
            session: Option<String>,
            proto: Option<String>,
            auth: Option<String>,
            content_type: Option<String>,
        }

        // Case 1: Successful tools_list sends DELETE with session, negotiated version, and auth header.
        {
            let server = Server::http("127.0.0.1:0").unwrap();
            let addr = server.server_addr().to_ip().unwrap();
            let deleted = Arc::new(Mutex::new(None::<DeleteObservation>));
            let deleted_bg = Arc::clone(&deleted);

            let handle = thread::spawn(move || {
                for step in 0..4 {
                    let req = server.recv().unwrap();
                    match step {
                        0 => {
                            let resp = HttpResponse::from_string(
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 1,
                                    "result": {"protocolVersion": "2025-03-26", "capabilities": {}}
                                })
                                .to_string(),
                            )
                            .with_header(
                                Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                                    .unwrap(),
                            )
                            .with_header(
                                Header::from_bytes(&b"Mcp-Session-Id"[..], &b"sess-cleanup-1"[..])
                                    .unwrap(),
                            );
                            req.respond(resp).unwrap();
                        }
                        1 => {
                            req.respond(HttpResponse::empty(202)).unwrap();
                        }
                        2 => {
                            let resp = HttpResponse::from_string(
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 2,
                                    "result": {"tools": []}
                                })
                                .to_string(),
                            )
                            .with_header(
                                Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                                    .unwrap(),
                            );
                            req.respond(resp).unwrap();
                        }
                        3 => {
                            assert_eq!(*req.method(), Method::Delete);
                            *deleted_bg.lock().unwrap() = Some(DeleteObservation {
                                session: req_header(&req, "Mcp-Session-Id").map(str::to_string),
                                proto: req_header(&req, "MCP-Protocol-Version").map(str::to_string),
                                auth: req_header(&req, "Authorization").map(str::to_string),
                                content_type: req_header(&req, "Content-Type").map(str::to_string),
                            });
                            req.respond(HttpResponse::empty(204)).unwrap();
                        }
                        _ => unreachable!(),
                    }
                }
            });

            let temp = tempfile::tempdir().unwrap();
            let mut config = Config::default();
            config.activity.enabled = false;
            config.server.runtime_dir = temp.path().join("runtime");
            config.targets.clear();
            config.mcp_servers.insert(
                "mock".into(),
                toml::from_str(&format!(
                    "enabled = true\nurl = {:?}\ntimeout_ms = 5000\n[headers]\nAuthorization = \"Bearer mock-secret-token\"\n",
                    format!("http://{addr}/mcp")
                ))
                .unwrap(),
            );
            let state = AppState::new(config).unwrap();

            tools_list(&state, "mock").unwrap();
            handle.join().unwrap();

            assert_eq!(
                *deleted.lock().unwrap(),
                Some(DeleteObservation {
                    session: Some("sess-cleanup-1".to_string()),
                    proto: Some("2025-03-26".to_string()),
                    auth: Some("Bearer mock-secret-token".to_string()),
                    content_type: None,
                })
            );
        }

        // Case 2: Mid-flight error during tool_call still triggers DELETE session cleanup.
        {
            let server = Server::http("127.0.0.1:0").unwrap();
            let addr = server.server_addr().to_ip().unwrap();
            let deleted = Arc::new(Mutex::new(None::<DeleteObservation>));
            let deleted_bg = Arc::clone(&deleted);

            let handle = thread::spawn(move || {
                for step in 0..4 {
                    let req = server.recv().unwrap();
                    match step {
                        0 => {
                            let resp = HttpResponse::from_string(
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": 1,
                                    "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
                                })
                                .to_string(),
                            )
                            .with_header(
                                Header::from_bytes(&b"Content-Type"[..], &b"application/json"[..])
                                    .unwrap(),
                            )
                            .with_header(
                                Header::from_bytes(
                                    &b"Mcp-Session-Id"[..],
                                    &b"sess-cleanup-err"[..],
                                )
                                .unwrap(),
                            );
                            req.respond(resp).unwrap();
                        }
                        1 => {
                            req.respond(HttpResponse::empty(202)).unwrap();
                        }
                        2 => {
                            let resp =
                                HttpResponse::from_string("downstream error").with_status_code(500);
                            req.respond(resp).unwrap();
                        }
                        3 => {
                            assert_eq!(*req.method(), Method::Delete);
                            *deleted_bg.lock().unwrap() = Some(DeleteObservation {
                                session: req_header(&req, "Mcp-Session-Id").map(str::to_string),
                                proto: req_header(&req, "MCP-Protocol-Version").map(str::to_string),
                                auth: req_header(&req, "Authorization").map(str::to_string),
                                content_type: req_header(&req, "Content-Type").map(str::to_string),
                            });
                            req.respond(HttpResponse::empty(204)).unwrap();
                        }
                        _ => unreachable!(),
                    }
                }
            });

            let (_temp, state) = state_with_mock_server(format!("http://{addr}/mcp"));
            let err = tool_call(&state, "mock", "boom", json!({}))
                .unwrap_err()
                .to_string();
            assert!(err.contains("HTTP 500"), "got: {err}");
            handle.join().unwrap();

            assert_eq!(
                *deleted.lock().unwrap(),
                Some(DeleteObservation {
                    session: Some("sess-cleanup-err".to_string()),
                    proto: Some("2025-06-18".to_string()),
                    auth: None,
                    content_type: None,
                })
            );
        }
    }

    fn read_http_request(stream: &mut std::net::TcpStream) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        let header_end = loop {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "unexpected EOF while reading HTTP request headers");
            buf.extend_from_slice(&tmp[..n]);
            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let headers_str = String::from_utf8_lossy(&buf[..header_end]);
        let content_length = headers_str
            .lines()
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            })
            .unwrap_or(0);
        let mut body_read = buf.len() - header_end;
        while body_read < content_length {
            let n = stream.read(&mut tmp).unwrap();
            assert!(n > 0, "unexpected EOF while reading HTTP request body");
            body_read += n;
        }
    }

    fn write_http_chunk(stream: &mut std::net::TcpStream, payload: &[u8]) {
        use std::io::Write;
        write!(stream, "{:x}\r\n", payload.len()).unwrap();
        stream.write_all(payload).unwrap();
        stream.write_all(b"\r\n").unwrap();
        stream.flush().unwrap();
    }

    #[test]
    fn sse_incremental_parser_ignores_non_json_keepalives_and_returns_without_eof() {
        use std::{io::Write, net::TcpListener, sync::mpsc, thread, time::Instant};

        // Unit check: ignores non-JSON keepalives, supports BOM + multi-line data, and enforces max_bytes.
        let sse_with_keepalives = concat!(
            "\u{feff}event: ping\r\ndata: keepalive-not-json\r\n\r\n",
            "event: endpoint\ndata: /messages?session=1\n\n",
            "data: heartbeat\r\r",
            "event: message\ndata: {\"jsonrpc\":\"2.0\",\ndata: \"id\":5,\ndata: \"result\":{\"ok\":true}}\n\n",
        );
        let parsed = parse_sse_message(sse_with_keepalives, 5).unwrap();
        assert_eq!(parsed["result"]["ok"], true);

        let repeated_keepalives = "event: ping\ndata: keepalive\n\n".repeat(20);
        let over_limit = read_sse_message(repeated_keepalives.as_bytes(), 1, 64, "mock")
            .unwrap_err()
            .to_string();
        assert!(
            over_limit.contains("exceeded max_response_bytes (64)"),
            "got: {over_limit}"
        );

        // Live-connection mock HTTP server: keeps SSE TCP socket open until after client returns.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (release_tx, release_rx) = mpsc::channel::<()>();

            let handle = thread::spawn(move || {
                // 1. initialize
                let (mut s1, _) = listener.accept().unwrap();
                read_http_request(&mut s1);
                let init_body = json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "result": {"protocolVersion": "2025-06-18", "capabilities": {}}
                })
                .to_string();
                write!(
                    s1,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    init_body.len(),
                    init_body
                )
                .unwrap();
                s1.flush().unwrap();

                // 2. notifications/initialized
                let (mut s2, _) = listener.accept().unwrap();
                read_http_request(&mut s2);
                s2.write_all(
                    b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
                s2.flush().unwrap();

                // 3. tools/list over live chunked SSE stream (never sends EOF before release_rx)
                let (mut s3, _) = listener.accept().unwrap();
                read_http_request(&mut s3);
                s3.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nTransfer-Encoding: chunked\r\n\r\n",
                )
                .unwrap();
                s3.flush().unwrap();

                write_http_chunk(&mut s3, b": keepalive comment\n\n");
                write_http_chunk(&mut s3, b"event: ping\ndata: keepalive-plain-text\n\n");
                write_http_chunk(
                    &mut s3,
                    b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{\"progress\":1}}\n\n",
                );
                write_http_chunk(
                    &mut s3,
                    b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"live_sse_tool\"}]}}\n\n",
                );

                // Hold the TCP connection open without sending terminating 0-chunk until client finishes!
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            });

            let (_temp, state) = state_with_mock_server(format!("http://{addr}/mcp"));
            let started = Instant::now();
            let result = tools_list(&state, "mock").unwrap();
            let elapsed = started.elapsed();

            assert_eq!(result["tools"][0]["name"], "live_sse_tool");
            assert!(
                elapsed < Duration::from_secs(2),
                "incremental SSE should return immediately without waiting for EOF/timeout (took {elapsed:?})"
            );

            let _ = release_tx.send(());
            handle.join().unwrap();
        }

        // Live-connection oversized SSE stream must abort immediately at max_response_bytes without EOF.
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (release_tx, release_rx) = mpsc::channel::<()>();

            let handle = thread::spawn(move || {
                let (mut s1, _) = listener.accept().unwrap();
                read_http_request(&mut s1);
                s1.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
                )
                .unwrap();
                s1.flush().unwrap();
                let oversized = ": keepalive padding\n\n".repeat(16);
                write_http_chunk(&mut s1, oversized.as_bytes());
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
            });

            let temp = tempfile::tempdir().unwrap();
            let mut config = Config::default();
            config.activity.enabled = false;
            config.server.runtime_dir = temp.path().join("runtime");
            config.targets.clear();
            config.mcp_servers.insert(
                "mock".into(),
                toml::from_str(&format!(
                    "enabled = true\nurl = {:?}\ntimeout_ms = 5000\nmax_response_bytes = 128\n",
                    format!("http://{addr}/mcp")
                ))
                .unwrap(),
            );
            let state = AppState::new(config).unwrap();

            let started = Instant::now();
            let err = tools_list(&state, "mock").unwrap_err().to_string();
            let elapsed = started.elapsed();

            assert!(
                err.contains("exceeded max_response_bytes (128)"),
                "got: {err}"
            );
            assert!(
                elapsed < Duration::from_secs(2),
                "oversized SSE should fail immediately without waiting for EOF (took {elapsed:?})"
            );

            let _ = release_tx.send(());
            handle.join().unwrap();
        }
    }

    #[cfg(unix)]
    #[test]
    fn file_config_redacts_toml_parse_and_schema_errors() {
        use std::{fs, os::unix::fs::PermissionsExt};

        let dir = tempfile::tempdir().unwrap();

        // Syntax error on a line containing a Bearer token and adjacent secret URL.
        let syntax_path = dir.path().join("bad_syntax.toml");
        fs::write(
            &syntax_path,
            "url = \"https://secret.example/mcp?api_key=RAW_URL_SECRET_111\"\n[headers]\nAuthorization = Bearer RAW_BEARER_SECRET_222\n",
        )
        .unwrap();
        fs::set_permissions(&syntax_path, fs::Permissions::from_mode(0o600)).unwrap();

        let err = load_file_config(&syntax_path, "secret_srv")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("failed to parse downstream MCP config"),
            "got: {err}"
        );
        assert!(err.contains("line 3"), "expected line number, got: {err}");
        assert!(err.contains("details redacted"), "got: {err}");
        assert!(
            !err.contains("RAW_URL_SECRET_111"),
            "URL secret leaked in TOML error: {err}"
        );
        assert!(
            !err.contains("RAW_BEARER_SECRET_222"),
            "Bearer secret leaked in TOML error: {err}"
        );
        assert!(
            !err.contains("Bearer"),
            "raw token prefix leaked in TOML error: {err}"
        );
        assert!(
            !err.contains("secret.example"),
            "raw host leaked in TOML error: {err}"
        );

        // Serde type error where toml::de::Error::message() would otherwise echo the raw string value.
        let schema_path = dir.path().join("bad_schema.toml");
        fs::write(
            &schema_path,
            "url = \"https://secret.example/mcp?token=URL_TOKEN_333\"\nheaders = \"Authorization: Bearer SERDE_LEAK_SECRET_444\"\n",
        )
        .unwrap();
        fs::set_permissions(&schema_path, fs::Permissions::from_mode(0o600)).unwrap();

        let err = load_file_config(&schema_path, "secret_srv")
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("failed to parse downstream MCP config"),
            "got: {err}"
        );
        assert!(err.contains("details redacted"), "got: {err}");
        assert!(
            !err.contains("SERDE_LEAK_SECRET_444"),
            "serde value leaked in TOML error: {err}"
        );
        assert!(
            !err.contains("URL_TOKEN_333"),
            "URL token leaked in TOML error: {err}"
        );
        assert!(
            !err.contains("Authorization"),
            "header string leaked in TOML error: {err}"
        );
    }
}
