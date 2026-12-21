use crate::{
    core::{
        config::{FILE_EXPORT_LINK_MAX_TTL_SECS, FILE_TRANSFER_HARD_MAX_BYTES},
        error::{Error, Result},
        policy::{self, FileAccess},
        state::AppState,
        target::TargetId,
        util::sha256_hex,
    },
    tooling::fs::{self, FileContentEncoding, FileWriteRequest, FileWriteResponse},
};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use reqwest::{blocking::Client, redirect::Policy, Url};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    io::Read,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs},
    path::Path,
    time::Duration,
};

#[derive(Debug, Clone, Deserialize)]
pub struct FileImportRequest {
    #[serde(default)]
    pub target: Option<String>,
    pub path: String,
    pub file: Value,
    #[serde(default)]
    pub expected_revision: Option<String>,
    #[serde(default)]
    pub overwrite: bool,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileImportResponse {
    pub source: FileImportSource,
    #[serde(flatten)]
    pub write: FileWriteResponse,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileImportSource {
    pub kind: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub file_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub bytes: usize,
    pub sha256: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct FileExportRequest {
    #[serde(default)]
    pub target: Option<String>,
    pub path: String,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub link_ttl_secs: Option<u64>,
    #[serde(default)]
    pub single_use: Option<bool>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileExportResponse {
    pub resolved_target: crate::core::target::ResolvedTarget,
    pub path: String,
    pub download: DownloadLink,
}

#[derive(Debug, Clone, Serialize)]
pub struct DownloadLink {
    pub url: String,
    pub file_name: String,
    pub mime_type: String,
    pub bytes: usize,
    pub sha256: String,
    pub expires_at_unix_secs: u64,
    pub single_use: bool,
}

#[derive(Debug)]
enum ImportLocation {
    Url(String),
    LocalPath(String),
}

#[derive(Debug)]
struct ImportDescriptor {
    location: ImportLocation,
    file_name: Option<String>,
    mime_type: Option<String>,
}

pub fn import(state: &AppState, req: FileImportRequest) -> Result<FileImportResponse> {
    let limit = transfer_limit(
        req.max_bytes,
        state.config.runtime.file_transfer_default_max_bytes,
    )?;
    let (target, source) = state.resolve_target(req.target.as_deref())?;
    let config = state.get_target_config(&target)?;
    policy::check_file(&target, config, &req.path, FileAccess::Write, source)?;
    let descriptor = import_descriptor(&req.file)?;
    let timeout_ms = req
        .timeout_ms
        .unwrap_or(state.config.runtime.file_download_timeout_ms);
    let bytes = match &descriptor.location {
        ImportLocation::Url(url) => download_bytes(url, limit, timeout_ms)?,
        ImportLocation::LocalPath(path) => read_local_connector_file(state, path, limit)?,
    };
    let source_sha256 = sha256_hex(&bytes);

    let write = fs::write(
        state,
        FileWriteRequest {
            target: req.target,
            path: req.path,
            content: BASE64.encode(&bytes),
            encoding: FileContentEncoding::Base64,
            expected_revision: req.expected_revision,
            overwrite: req.overwrite,
            mode: req.mode,
            timeout_ms: req.timeout_ms,
        },
    )?;

    Ok(FileImportResponse {
        source: FileImportSource {
            kind: match descriptor.location {
                ImportLocation::Url(_) => "download_url".to_string(),
                ImportLocation::LocalPath(_) => "local_path".to_string(),
            },
            file_name: descriptor.file_name,
            mime_type: descriptor.mime_type,
            bytes: bytes.len(),
            sha256: source_sha256,
        },
        write,
    })
}

pub fn export(state: &AppState, req: FileExportRequest) -> Result<FileExportResponse> {
    let limit = transfer_limit(
        req.max_bytes,
        state.config.runtime.file_transfer_default_max_bytes,
    )?;
    let (target, source) = state.resolve_target(req.target.as_deref())?;
    let config = state.get_target_config(&target)?;
    policy::check_file(&target, config, &req.path, FileAccess::Read, source)?;
    let timeout_ms = req
        .timeout_ms
        .unwrap_or_else(|| policy::target_policy(config).default_timeout_ms);
    let bytes = fs::read_bytes_bounded(
        state,
        &target,
        config,
        &req.path,
        Duration::from_millis(timeout_ms),
        limit,
    )
    .map_err(|err| {
        if err.to_string().contains("exceeds maximum readable size") {
            Error::Tool(format!("file exceeds export limit: > {limit} bytes"))
        } else {
            err
        }
    })?;

    let file_name = Path::new(&req.path)
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("export.bin")
        .to_string();
    let mime_type = req
        .mime_type
        .unwrap_or_else(|| infer_mime_type(&file_name).to_string());
    validate_mime_type(&mime_type)?;
    let sha256 = sha256_hex(&bytes);

    let ttl_secs = req
        .link_ttl_secs
        .unwrap_or(state.config.runtime.file_export_link_ttl_secs);
    if ttl_secs == 0 || ttl_secs > FILE_EXPORT_LINK_MAX_TTL_SECS {
        return Err(Error::Tool(format!(
            "link_ttl_secs must be between 1 and {FILE_EXPORT_LINK_MAX_TTL_SECS}"
        )));
    }
    let single_use = req
        .single_use
        .unwrap_or(state.config.runtime.file_export_link_single_use);
    let base_url = download_base_url(state)?;
    let issued = state.downloads.issue(
        &bytes,
        file_name.clone(),
        mime_type.clone(),
        sha256.clone(),
        Duration::from_secs(ttl_secs),
        single_use,
    )?;
    let download = DownloadLink {
        url: format!("{base_url}/downloads/{}", issued.token),
        file_name,
        mime_type,
        bytes: bytes.len(),
        sha256,
        expires_at_unix_secs: issued.expires_at_unix_secs,
        single_use,
    };

    Ok(FileExportResponse {
        resolved_target: state.resolved_target_value(target, source),
        path: req.path,
        download,
    })
}

fn download_base_url(state: &AppState) -> Result<String> {
    let base_url = state
        .config
        .server
        .public_base_url
        .as_deref()
        .ok_or_else(|| {
            Error::Tool(
                "file_export requires server.public_base_url; configure the public HTTPS origin"
                    .to_string(),
            )
        })?;
    let parsed = Url::parse(base_url)
        .map_err(|err| Error::Tool(format!("invalid server.public_base_url: {err}")))?;
    let local_http = parsed.scheme() == "http"
        && matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "::1"));
    if parsed.scheme() != "https" && !local_http {
        return Err(Error::Tool(
            "link delivery requires an HTTPS public_base_url (plain HTTP is allowed only for localhost testing)"
                .to_string(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(Error::Tool(
            "server.public_base_url must not contain credentials".to_string(),
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(Error::Tool(
            "server.public_base_url must not contain a query or fragment".to_string(),
        ));
    }
    Ok(base_url.trim_end_matches('/').to_string())
}

fn transfer_limit(requested: Option<usize>, default_limit: usize) -> Result<usize> {
    let limit = requested.unwrap_or(default_limit);
    if limit == 0 || limit > FILE_TRANSFER_HARD_MAX_BYTES {
        return Err(Error::Tool(format!(
            "max_bytes must be between 1 and {FILE_TRANSFER_HARD_MAX_BYTES}"
        )));
    }
    Ok(limit)
}

fn import_descriptor(file: &Value) -> Result<ImportDescriptor> {
    if let Some(value) = file
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Ok(ImportDescriptor {
            location: if value.starts_with("https://") {
                ImportLocation::Url(value.to_string())
            } else {
                ImportLocation::LocalPath(value.to_string())
            },
            file_name: None,
            mime_type: None,
        });
    }

    let object = file.as_object().ok_or_else(|| {
        Error::Tool("file must be a connector file reference object or string".to_string())
    })?;
    let string_field = |names: &[&str]| {
        names.iter().find_map(|name| {
            object
                .get(*name)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        })
    };

    let location = if let Some(url) = string_field(&["download_url", "url"]) {
        ImportLocation::Url(url)
    } else if let Some(path) = string_field(&["local_path", "file_path", "mount_path", "path"]) {
        ImportLocation::LocalPath(path)
    } else {
        return Err(Error::Tool(
            "file reference has neither download_url/url nor local_path/file_path/mount_path/path"
                .to_string(),
        ));
    };

    Ok(ImportDescriptor {
        location,
        file_name: string_field(&["file_name", "filename", "name"]),
        mime_type: string_field(&["mime_type", "mimeType"]),
    })
}

fn build_download_client(
    timeout_ms: u64,
    pinned_dns: Option<&(String, Vec<SocketAddr>)>,
) -> Result<Client> {
    let mut builder = Client::builder()
        .no_proxy()
        .redirect(Policy::none())
        .timeout(Duration::from_millis(timeout_ms));
    if let Some((host, addrs)) = pinned_dns {
        builder = builder.resolve_to_addrs(host, addrs);
    }
    builder
        .build()
        .map_err(|err| Error::Tool(format!("build file download client: {err}")))
}

fn download_bytes(url: &str, limit: usize, timeout_ms: u64) -> Result<Vec<u8>> {
    let parsed = validate_download_url(url)?;
    let pinned_dns = resolve_public_download_addrs(&parsed)?;
    let client = build_download_client(timeout_ms, pinned_dns.as_ref())?;
    let mut response = client
        .get(parsed)
        .send()
        .map_err(|err| Error::Tool(format!("download connector file: {err}")))?;
    if !response.status().is_success() {
        return Err(Error::Tool(format!(
            "download connector file returned HTTP {}",
            response.status()
        )));
    }
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(Error::Tool(format!(
            "connector file exceeds import limit of {limit} bytes"
        )));
    }

    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|err| Error::Tool(format!("read connector file download: {err}")))?;
    if bytes.len() > limit {
        return Err(Error::Tool(format!(
            "connector file exceeds import limit of {limit} bytes"
        )));
    }
    Ok(bytes)
}

fn validate_download_url(url: &str) -> Result<Url> {
    let parsed = Url::parse(url).map_err(|err| Error::Tool(format!("invalid file URL: {err}")))?;
    if parsed.scheme() != "https" {
        return Err(Error::Tool("file download URL must use https".to_string()));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(Error::Tool(
            "file download URL must not contain credentials".to_string(),
        ));
    }
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| Error::Tool("file download URL must include a host".to_string()))?;
    if let Some(ip) = parse_host_ip(host) {
        if !is_public_ip(ip) {
            return Err(Error::Tool(format!(
                "file download URL targets non-public IP address {ip}"
            )));
        }
    } else {
        let normalized = host.trim_end_matches('.').to_ascii_lowercase();
        if normalized == "localhost" || normalized.ends_with(".localhost") {
            return Err(Error::Tool(format!(
                "file download URL targets non-public host {host}"
            )));
        }
    }
    Ok(parsed)
}

fn resolve_public_download_addrs(parsed: &Url) -> Result<Option<(String, Vec<SocketAddr>)>> {
    let host = parsed
        .host_str()
        .filter(|host| !host.is_empty())
        .ok_or_else(|| Error::Tool("file download URL must include a host".to_string()))?;
    if let Some(ip) = parse_host_ip(host) {
        if !is_public_ip(ip) {
            return Err(Error::Tool(format!(
                "file download URL targets non-public IP address {ip}"
            )));
        }
        return Ok(None);
    }

    let port = parsed
        .port_or_known_default()
        .ok_or_else(|| Error::Tool("file download URL has no known port".to_string()))?;
    let resolved: Vec<SocketAddr> = (host, port)
        .to_socket_addrs()
        .map_err(|err| Error::Tool(format!("resolve file download host {host}: {err}")))?
        .collect();
    if resolved.is_empty() {
        return Err(Error::Tool(format!(
            "file download host {host} resolved to no addresses"
        )));
    }
    for addr in &resolved {
        if !is_public_ip(addr.ip()) {
            return Err(Error::Tool(format!(
                "file download host {host} resolved to non-public address {}",
                addr.ip()
            )));
        }
    }
    Ok(Some((host.to_string(), resolved)))
}

fn parse_host_ip(host: &str) -> Option<IpAddr> {
    let trimmed = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    trimmed.parse::<IpAddr>().ok()
}

fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_ipv4(v4),
        IpAddr::V6(v6) => is_public_ipv6(v6),
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let is_non_public = a == 0 // 0.0.0.0/8 unspecified / "this network"
        || a == 10 // 10.0.0.0/8 private
        || (a == 100 && (b & 0b1100_0000) == 64) // 100.64.0.0/10 CGNAT
        || a == 127 // 127.0.0.0/8 loopback
        || (a == 169 && b == 254) // 169.254.0.0/16 link-local / cloud metadata
        || (a == 172 && (16..=31).contains(&b)) // 172.16.0.0/12 private
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 IETF protocol assignments
        || (a == 192 && b == 0 && c == 2) // 192.0.2.0/24 TEST-NET-1 documentation
        || (a == 192 && b == 88 && c == 99) // 192.88.99.0/24 deprecated 6to4 relay
        || (a == 192 && b == 168) // 192.168.0.0/16 private
        || (a == 198 && matches!(b, 18 | 19)) // 198.18.0.0/15 benchmarking
        || (a == 198 && b == 51 && c == 100) // 198.51.100.0/24 TEST-NET-2 documentation
        || (a == 203 && b == 0 && c == 113) // 203.0.113.0/24 TEST-NET-3 documentation
        || a >= 224; // 224.0.0.0/4 multicast, 240.0.0.0/4 reserved, 255.255.255.255 broadcast
    !is_non_public
}

fn is_public_ipv6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_ipv4(v4);
    }

    let segments = ip.segments();
    // Only IANA Global Unicast (2000::/3) is globally routable; everything outside it
    // (unspecified ::, loopback ::1, IPv4-compatible ::/96, NAT64 64:ff9b::/96, discard 100::/64,
    // ULA fc00::/7, link-local fe80::/10, site-local fec0::/10, multicast ff00::/8, reserved)
    // is rejected.
    if (segments[0] & 0xe000) != 0x2000 {
        return false;
    }

    let is_special_global = (segments[0] == 0x2001 && segments[1] == 0x0000) // 2001::/32 Teredo
        || (segments[0] == 0x2001 && segments[1] == 0x0002 && segments[2] == 0x0000) // 2001:2::/48 benchmarking
        || (segments[0] == 0x2001 && (segments[1] & 0xfff0) == 0x0010) // 2001:10::/28 ORCHID
        || (segments[0] == 0x2001 && (segments[1] & 0xfff0) == 0x0020) // 2001:20::/28 ORCHIDv2
        || (segments[0] == 0x2001 && segments[1] == 0x0db8) // 2001:db8::/32 documentation
        || segments[0] == 0x2002 // 2002::/16 deprecated 6to4
        || (segments[0] == 0x3fff && (segments[1] & 0xf000) == 0); // 3fff::/20 documentation
    !is_special_global
}

fn read_local_connector_file(state: &AppState, path: &str, limit: usize) -> Result<Vec<u8>> {
    let target = TargetId::Local;
    let config = state.get_target_config(&target)?;
    policy::check_file(
        &target,
        config,
        path,
        FileAccess::Read,
        crate::core::target::TargetSource::Explicit,
    )?;
    fs::read_bytes_bounded(
        state,
        &target,
        config,
        path,
        Duration::from_millis(policy::target_policy(config).default_timeout_ms),
        limit,
    )
    .map_err(|err| {
        if err.to_string().contains("exceeds maximum readable size") {
            Error::Tool(format!(
                "connector file exceeds import limit of {limit} bytes"
            ))
        } else {
            err
        }
    })
}

fn validate_mime_type(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 256
        || value.trim() != value
        || !value.bytes().all(|byte| matches!(byte, 0x21..=0x7e))
        || !value.contains('/')
    {
        return Err(Error::Tool(
            "mime_type must be a non-empty visible ASCII media type without whitespace or control characters"
                .to_string(),
        ));
    }
    Ok(())
}

fn infer_mime_type(file_name: &str) -> &'static str {
    match Path::new(file_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
        .as_str()
    {
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "json" => "application/json",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "svg" => "image/svg+xml",
        "zip" => "application/zip",
        "gz" => "application/gzip",
        "tar" => "application/x-tar",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn accepts_openai_style_file_reference() {
        let descriptor = import_descriptor(&json!({
            "download_url": "https://example.com/input.dat",
            "file_name": "input.dat",
            "mime_type": "application/octet-stream"
        }))
        .unwrap();
        assert!(matches!(descriptor.location, ImportLocation::Url(_)));
        assert_eq!(descriptor.file_name.as_deref(), Some("input.dat"));
    }

    #[test]
    fn transfer_limit_is_bounded() {
        let default_limit = 25 * 1024 * 1024;
        assert_eq!(transfer_limit(None, default_limit).unwrap(), default_limit);
        assert!(transfer_limit(Some(0), default_limit).is_err());
        assert!(transfer_limit(Some(FILE_TRANSFER_HARD_MAX_BYTES + 1), default_limit).is_err());
    }

    #[test]
    fn infers_common_mime_types() {
        assert_eq!(infer_mime_type("report.pdf"), "application/pdf");
        assert_eq!(infer_mime_type("data.bin"), "application/octet-stream");
    }

    #[test]
    fn rejects_unsafe_mime_type_overrides() {
        assert!(validate_mime_type("application/zip").is_ok());
        assert!(validate_mime_type("text/plain;charset=utf-8").is_ok());
        assert!(validate_mime_type("text/plain\r\nX-Evil: 1").is_err());
        assert!(validate_mime_type(" text/plain").is_err());
        assert!(validate_mime_type("not-a-media-type").is_err());
    }

    #[test]
    fn classifies_public_and_non_public_ips() {
        for public in [
            "1.1.1.1",
            "8.8.8.8",
            "93.184.216.34",
            "100.63.255.255",
            "100.128.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "192.167.255.255",
            "198.17.255.255",
            "198.20.0.0",
            "223.255.255.255",
            "2606:2800:220:1:248:1893:25c8:1946",
            "2606:4700:4700::1111",
            "2001:4860:4860::8888",
            "::ffff:93.184.216.34",
        ] {
            let ip: IpAddr = public.parse().unwrap();
            assert!(is_public_ip(ip), "expected {public} to be public");
        }

        for non_public in [
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "100.64.0.1",
            "100.127.255.254",
            "127.0.0.1",
            "127.255.255.254",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.254",
            "192.0.0.1",
            "192.0.2.1",
            "192.88.99.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.19.255.254",
            "198.51.100.1",
            "203.0.113.1",
            "224.0.0.1",
            "239.255.255.255",
            "240.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "fc00::1",
            "fd12:3456:789a::1",
            "fe80::1",
            "fec0::1",
            "ff02::1",
            "100::1",
            "64:ff9b::127.0.0.1",
            "2001:db8::1",
            "2001:2::1",
            "2001::1",
            "2001:10::1",
            "2001:20::1",
            "2002:7f00:1::1",
            "3fff::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "::ffff:169.254.169.254",
            "::ffff:100.64.0.1",
            "::ffff:192.168.1.1",
            "::127.0.0.1",
            "::10.0.0.1",
            "::169.254.169.254",
        ] {
            let ip: IpAddr = non_public.parse().unwrap();
            assert!(!is_public_ip(ip), "expected {non_public} to be non-public");
        }
    }

    #[test]
    fn validates_download_urls_against_ssrf_and_credentials() {
        assert!(validate_download_url("https://example.com/file.bin").is_ok());
        assert!(validate_download_url("https://93.184.216.34/file.bin").is_ok());
        assert!(validate_download_url("https://[2606:2800:220:1:248:1893:25c8:1946]/f").is_ok());

        for bad in [
            "http://example.com/file.bin",
            "https://user:pass@example.com/file.bin",
            "https://user@example.com/file.bin",
            "https://:pass@example.com/file.bin",
            "https://localhost/secret",
            "https://sub.localhost./secret",
            "https://127.0.0.1/secret",
            "https://0x7f000001/secret",
            "https://2130706433/secret",
            "https://169.254.169.254/latest/meta-data/",
            "https://10.0.0.5/internal",
            "https://100.64.0.1/cgnat",
            "https://[::1]/secret",
            "https://[::ffff:127.0.0.1]/secret",
            "https://[::ffff:169.254.169.254]/secret",
            "https://[::127.0.0.1]/secret",
            "https://[fe80::1]/secret",
            "https://[fc00::1]/secret",
        ] {
            assert!(
                validate_download_url(bad).is_err(),
                "expected download URL to be rejected: {bad}"
            );
        }
    }

    #[test]
    fn import_checks_write_policy_before_fetching_source() {
        use crate::core::config::{Config, LocalTargetConfig, PolicyConfig, TargetConfig};
        use tempfile::tempdir;

        let temp = tempdir().unwrap();
        let allowed_dir = temp.path().join("allowed");
        let forbidden_dir = temp.path().join("forbidden");
        std::fs::create_dir_all(&allowed_dir).unwrap();
        std::fs::create_dir_all(&forbidden_dir).unwrap();

        let mut config = Config::default();
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = false;
        let policy = PolicyConfig {
            allow_file_write: true,
            allow_file_read: true,
            allowed_roots: vec![allowed_dir.to_string_lossy().to_string()],
            ..Default::default()
        };
        config.targets.insert(
            "local".to_string(),
            TargetConfig::Local(LocalTargetConfig {
                enabled: true,
                shell: None,
                policy,
            }),
        );
        let state = AppState::new(config).unwrap();

        // 1. Policy-denied destination with an invalid/non-https URL must fail with Policy,
        // proving write policy is checked before URL parsing/downloading.
        let url_err = import(
            &state,
            FileImportRequest {
                target: Some("local".to_string()),
                path: forbidden_dir.join("out.txt").to_string_lossy().to_string(),
                file: json!({ "download_url": "http://127.0.0.1/should-not-fetch" }),
                expected_revision: None,
                overwrite: true,
                mode: None,
                timeout_ms: None,
                max_bytes: None,
            },
        )
        .unwrap_err();
        assert!(
            matches!(url_err, Error::Policy(_)),
            "expected Policy error before URL fetch, got: {url_err:?}"
        );

        // 2. Policy-denied destination with a nonexistent local connector file must also fail
        // with Policy rather than reading the local source.
        let local_err = import(
            &state,
            FileImportRequest {
                target: Some("local".to_string()),
                path: forbidden_dir.join("out2.txt").to_string_lossy().to_string(),
                file: json!({
                    "local_path": allowed_dir.join("missing-source.txt").to_string_lossy().to_string()
                }),
                expected_revision: None,
                overwrite: true,
                mode: None,
                timeout_ms: None,
                max_bytes: None,
            },
        )
        .unwrap_err();
        assert!(
            matches!(local_err, Error::Policy(_)),
            "expected Policy error before local read, got: {local_err:?}"
        );
    }

    #[test]
    fn export_and_local_connector_enforce_bounded_regular_file_reads() {
        use crate::core::config::{Config, LocalTargetConfig, PolicyConfig, TargetConfig};
        use tempfile::tempdir;

        let temp = tempdir().unwrap();
        let allowed_dir = temp.path().join("allowed");
        std::fs::create_dir_all(&allowed_dir).unwrap();
        let big_file = allowed_dir.join("big.bin");
        std::fs::write(&big_file, vec![b'a'; 64]).unwrap();

        let mut config = Config::default();
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.public_base_url = Some("http://127.0.0.1:8080".to_string());
        config.server.oauth_state_file = None;
        config.activity.enabled = false;
        config.targets.insert(
            "local".to_string(),
            TargetConfig::Local(LocalTargetConfig {
                enabled: true,
                shell: None,
                policy: PolicyConfig {
                    allow_file_read: true,
                    allow_file_write: true,
                    allowed_roots: vec![allowed_dir.to_string_lossy().to_string()],
                    ..Default::default()
                },
            }),
        );
        let state = AppState::new(config).unwrap();

        let export_err = export(
            &state,
            FileExportRequest {
                target: Some("local".to_string()),
                path: big_file.to_string_lossy().to_string(),
                mime_type: None,
                link_ttl_secs: None,
                single_use: None,
                max_bytes: Some(16),
                timeout_ms: None,
            },
        )
        .unwrap_err();
        assert!(export_err.to_string().contains("exceeds export limit"));

        let import_err =
            read_local_connector_file(&state, &big_file.to_string_lossy(), 16).unwrap_err();
        assert!(import_err.to_string().contains("exceeds import limit"));

        let dir_err =
            read_local_connector_file(&state, &allowed_dir.to_string_lossy(), 1024).unwrap_err();
        assert!(dir_err.to_string().contains("not a regular file"));

        #[cfg(unix)]
        {
            use std::process::Command;
            let fifo = allowed_dir.join("bridge.fifo");
            assert!(Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success());
            let fifo_err =
                read_local_connector_file(&state, &fifo.to_string_lossy(), 1024).unwrap_err();
            assert!(fifo_err.to_string().contains("not a regular file"));
        }
    }

    #[test]
    fn download_client_ignores_http_proxy_env_vars() {
        use std::net::TcpListener;
        use std::sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        };

        struct EnvGuard {
            key: &'static str,
            prev: Option<std::ffi::OsString>,
        }
        impl Drop for EnvGuard {
            fn drop(&mut self) {
                match &self.prev {
                    Some(val) => std::env::set_var(self.key, val),
                    None => std::env::remove_var(self.key),
                }
            }
        }

        let proxy_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let proxy_addr = proxy_listener.local_addr().unwrap();
        proxy_listener.set_nonblocking(true).unwrap();

        let proxy_hit = Arc::new(AtomicBool::new(false));
        let hit_clone = Arc::clone(&proxy_hit);
        let done = Arc::new(AtomicBool::new(false));
        let done_clone = Arc::clone(&done);
        let handle = std::thread::spawn(move || {
            while !done_clone.load(Ordering::Acquire) {
                if proxy_listener.accept().is_ok() {
                    hit_clone.store(true, Ordering::Release);
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        // Reserve a closed localhost port to pin DNS to, so the request fails fast locally
        // unless it erroneously dials the configured proxy.
        let closed_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let closed_addr = closed_listener.local_addr().unwrap();
        drop(closed_listener);

        let proxy_url = format!("http://{proxy_addr}");
        let _guard_http = EnvGuard {
            key: "HTTP_PROXY",
            prev: std::env::var_os("HTTP_PROXY"),
        };
        let _guard_https = EnvGuard {
            key: "HTTPS_PROXY",
            prev: std::env::var_os("HTTPS_PROXY"),
        };
        std::env::set_var("HTTP_PROXY", &proxy_url);
        std::env::set_var("HTTPS_PROXY", &proxy_url);

        let pinned = ("proxy-bypass-test.invalid".to_string(), vec![closed_addr]);
        let client = build_download_client(1000, Some(&pinned)).unwrap();
        let _ = client
            .get(format!(
                "http://proxy-bypass-test.invalid:{}/probe",
                closed_addr.port()
            ))
            .send();

        done.store(true, Ordering::Release);
        let _ = handle.join();
        assert!(
            !proxy_hit.load(Ordering::Acquire),
            "download client must ignore HTTP_PROXY/HTTPS_PROXY via no_proxy()"
        );
    }
}
