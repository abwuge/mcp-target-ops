mod document;
mod validation;

use crate::core::{
    error::{Error, Result},
    secret::SecretRef,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    net::IpAddr,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub config: ConfigManagementConfig,

    #[serde(default)]
    pub runtime: RuntimeConfig,

    #[serde(default)]
    pub activity: ActivityConfig,

    #[serde(default)]
    pub server: ServerConfig,

    #[serde(default)]
    pub targets: BTreeMap<String, TargetConfig>,

    #[serde(default)]
    pub mcp_servers: BTreeMap<String, McpServerConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigManagementConfig {
    #[serde(default = "default_true")]
    pub rewrite_on_start: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeConfig {
    #[serde(default = "default_max_retained_jobs")]
    pub max_retained_jobs: usize,

    #[serde(default = "default_exec_auto_background_after_ms")]
    pub exec_auto_background_after_ms: u64,

    #[serde(default = "default_stream_default_max_bytes")]
    pub stream_default_max_bytes: usize,

    #[serde(default = "default_stream_max_bytes")]
    pub stream_max_bytes: usize,

    #[serde(default = "default_job_wait_timeout_ms")]
    pub job_wait_default_timeout_ms: u64,

    #[serde(default = "default_job_wait_max_timeout_ms")]
    pub job_wait_max_timeout_ms: u64,

    #[serde(default = "default_file_transfer_max_bytes")]
    pub file_transfer_default_max_bytes: usize,

    #[serde(default = "default_file_export_link_ttl_secs")]
    pub file_export_link_ttl_secs: u64,

    #[serde(default)]
    pub file_export_link_single_use: bool,

    #[serde(default = "default_file_download_timeout_ms")]
    pub file_download_timeout_ms: u64,

    #[serde(default = "default_file_backup_ttl_secs")]
    pub file_backup_default_ttl_secs: u64,

    #[serde(default = "default_file_backup_max_ttl_secs")]
    pub file_backup_max_ttl_secs: u64,

    #[serde(default = "default_file_backup_cleanup_interval_secs")]
    pub file_backup_cleanup_interval_secs: u64,

    #[serde(default = "default_file_backup_max_file_bytes")]
    pub file_backup_max_file_bytes: usize,

    #[serde(default = "default_file_backup_store_max_bytes")]
    pub file_backup_store_max_bytes: u64,

    #[serde(default = "default_file_backup_max_entries")]
    pub file_backup_max_entries: usize,

    #[serde(default = "default_terminal_rows")]
    pub terminal_default_rows: u16,

    #[serde(default = "default_terminal_cols")]
    pub terminal_default_cols: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActivityConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_activity_retention_days")]
    pub retention_days: u32,
    #[serde(default = "default_activity_max_calls")]
    pub max_calls: usize,
    #[serde(default = "default_activity_database_path")]
    pub database_path: PathBuf,
    // Optional override; otherwise reuse OAuth authorization password if OAuth is enabled.
    // Without either password the dashboard is disabled. Never accept MCP OAuth tokens.
    #[serde(default = "default_dashboard_password")]
    pub dashboard_password: Option<String>,
}

impl Default for ActivityConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            retention_days: default_activity_retention_days(),
            max_calls: default_activity_max_calls(),
            database_path: default_activity_database_path(),
            dashboard_password: default_dashboard_password(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_name")]
    pub name: String,

    #[serde(default = "default_version")]
    pub version: String,

    #[serde(default = "default_http_bearer_token")]
    pub http_bearer_token: Option<String>,

    #[serde(default = "default_oauth_enabled")]
    pub oauth_enabled: bool,

    #[serde(default = "default_public_base_url")]
    pub public_base_url: Option<String>,

    #[serde(default = "default_trusted_proxies")]
    pub trusted_proxies: Vec<String>,

    #[serde(default = "default_oauth_authorization_password")]
    pub oauth_authorization_password: Option<String>,

    #[serde(default = "default_oauth_scopes")]
    pub oauth_scopes: Vec<String>,

    #[serde(default = "default_oauth_allow_dynamic_client_registration")]
    pub oauth_allow_dynamic_client_registration: bool,

    #[serde(default = "default_oauth_authorization_code_ttl_secs")]
    pub oauth_authorization_code_ttl_secs: u64,

    #[serde(default = "default_oauth_access_token_ttl_secs")]
    pub oauth_access_token_ttl_secs: u64,

    #[serde(default = "default_oauth_refresh_token_ttl_secs")]
    pub oauth_refresh_token_ttl_secs: u64,

    #[serde(default = "default_oauth_state_file")]
    pub oauth_state_file: Option<PathBuf>,

    #[serde(default)]
    pub default_target: Option<String>,

    #[serde(default = "default_ring_buffer_bytes")]
    pub terminal_ring_buffer_bytes: usize,

    #[serde(default = "default_runtime_dir")]
    pub runtime_dir: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TargetConfig {
    Local(LocalTargetConfig),
    Ssh(SshTargetConfig),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalTargetConfig {
    #[serde(default)]
    pub enabled: bool,

    #[serde(default)]
    pub shell: Option<String>,

    #[serde(default)]
    pub policy: PolicyConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SshTargetConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,

    pub host: String,

    #[serde(default = "default_ssh_port")]
    pub port: u16,

    #[serde(default)]
    pub user: Option<String>,

    #[serde(default)]
    pub identity_file: Option<PathBuf>,

    #[serde(default = "default_true")]
    pub control_master: bool,

    #[serde(default = "default_control_persist_secs")]
    pub control_persist_secs: u64,

    #[serde(default)]
    pub extra_args: Vec<String>,

    #[serde(default)]
    pub shell: Option<String>,

    #[serde(default)]
    pub policy: PolicyConfig,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,

    #[serde(default)]
    pub description: Option<String>,

    #[serde(default)]
    pub config_file: Option<PathBuf>,

    #[serde(default)]
    pub url: Option<String>,

    #[serde(default)]
    pub url_secret: Option<SecretRef>,

    #[serde(default)]
    pub headers: BTreeMap<String, String>,

    #[serde(default)]
    pub secret_headers: BTreeMap<String, SecretRef>,

    #[serde(default)]
    pub secret_target: Option<String>,

    #[serde(default = "default_mcp_timeout_ms")]
    pub timeout_ms: u64,

    #[serde(default = "default_mcp_max_response_bytes")]
    pub max_response_bytes: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyConfig {
    #[serde(default)]
    pub allow_exec: bool,

    #[serde(default)]
    pub allow_terminal: bool,

    #[serde(default)]
    pub allow_file_read: bool,

    #[serde(default)]
    pub allow_file_write: bool,

    #[serde(default)]
    pub allow_select_active: bool,

    #[serde(default = "default_true")]
    pub require_explicit_target_for_write: bool,

    #[serde(default)]
    pub allowed_roots: Vec<String>,

    #[serde(default = "default_exec_timeout_ms")]
    pub default_timeout_ms: u64,

    #[serde(default = "default_max_output_bytes")]
    pub max_output_bytes: usize,
}

impl Default for Config {
    fn default() -> Self {
        let mut targets = BTreeMap::new();
        targets.insert(
            "local".to_string(),
            TargetConfig::Local(LocalTargetConfig {
                enabled: false,
                shell: None,
                policy: PolicyConfig::default(),
            }),
        );

        Self {
            config: ConfigManagementConfig::default(),
            runtime: RuntimeConfig::default(),
            activity: ActivityConfig::default(),
            server: ServerConfig::default(),
            targets,
            mcp_servers: BTreeMap::new(),
        }
    }
}

impl Default for ConfigManagementConfig {
    fn default() -> Self {
        Self {
            rewrite_on_start: true,
        }
    }
}

impl Default for RuntimeConfig {
    fn default() -> Self {
        Self {
            max_retained_jobs: default_max_retained_jobs(),
            exec_auto_background_after_ms: default_exec_auto_background_after_ms(),
            stream_default_max_bytes: default_stream_default_max_bytes(),
            stream_max_bytes: default_stream_max_bytes(),
            job_wait_default_timeout_ms: default_job_wait_timeout_ms(),
            job_wait_max_timeout_ms: default_job_wait_max_timeout_ms(),
            file_transfer_default_max_bytes: default_file_transfer_max_bytes(),
            file_export_link_ttl_secs: default_file_export_link_ttl_secs(),
            file_export_link_single_use: false,
            file_download_timeout_ms: default_file_download_timeout_ms(),
            file_backup_default_ttl_secs: default_file_backup_ttl_secs(),
            file_backup_max_ttl_secs: default_file_backup_max_ttl_secs(),
            file_backup_cleanup_interval_secs: default_file_backup_cleanup_interval_secs(),
            file_backup_max_file_bytes: default_file_backup_max_file_bytes(),
            file_backup_store_max_bytes: default_file_backup_store_max_bytes(),
            file_backup_max_entries: default_file_backup_max_entries(),
            terminal_default_rows: default_terminal_rows(),
            terminal_default_cols: default_terminal_cols(),
        }
    }
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            name: default_name(),
            version: default_version(),
            http_bearer_token: default_http_bearer_token(),
            oauth_enabled: default_oauth_enabled(),
            public_base_url: default_public_base_url(),
            trusted_proxies: default_trusted_proxies(),
            oauth_authorization_password: default_oauth_authorization_password(),
            oauth_scopes: default_oauth_scopes(),
            oauth_allow_dynamic_client_registration:
                default_oauth_allow_dynamic_client_registration(),
            oauth_authorization_code_ttl_secs: default_oauth_authorization_code_ttl_secs(),
            oauth_access_token_ttl_secs: default_oauth_access_token_ttl_secs(),
            oauth_refresh_token_ttl_secs: default_oauth_refresh_token_ttl_secs(),
            oauth_state_file: default_oauth_state_file(),
            default_target: None,
            terminal_ring_buffer_bytes: default_ring_buffer_bytes(),
            runtime_dir: default_runtime_dir(),
        }
    }
}

impl Default for PolicyConfig {
    fn default() -> Self {
        Self {
            allow_exec: false,
            allow_terminal: false,
            allow_file_read: false,
            allow_file_write: false,
            allow_select_active: false,
            require_explicit_target_for_write: true,
            allowed_roots: Vec::new(),
            default_timeout_ms: default_exec_timeout_ms(),
            max_output_bytes: default_max_output_bytes(),
        }
    }
}

impl Config {
    pub fn load(path: Option<PathBuf>) -> Result<Self> {
        let path = path.unwrap_or_else(default_config_path);
        Self::load_from_path(&path)
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        document::load(path)
    }

    pub fn ensure_runtime_dir(&self) -> Result<()> {
        fs::create_dir_all(&self.server.runtime_dir).map_err(|err| {
            Error::Config(format!(
                "failed to create runtime dir {}: {err}",
                self.server.runtime_dir.display()
            ))
        })
    }

    fn ensure_local_target(&mut self) {
        self.targets.entry("local".to_string()).or_insert_with(|| {
            TargetConfig::Local(LocalTargetConfig {
                enabled: false,
                shell: None,
                policy: PolicyConfig::default(),
            })
        });
    }

    fn validate(&self) -> Result<()> {
        validation::validate(self)
    }
}

fn default_activity_retention_days() -> u32 {
    30
}

fn default_activity_max_calls() -> usize {
    100_000
}

fn default_activity_database_path() -> PathBuf {
    #[cfg(windows)]
    let state_home = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|home| home.join("AppData").join("Local"))
        })
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    #[cfg(not(windows))]
    let state_home = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .or_else(|| std::env::current_dir().ok())
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".local")
                .join("state")
        });
    state_home.join("mcp-target-ops").join("calls.sqlite3")
}

fn default_dashboard_password() -> Option<String> {
    std::env::var("MCP_TARGET_OPS_DASHBOARD_PASSWORD")
        .ok()
        .filter(|password| !password.trim().is_empty())
}

fn default_name() -> String {
    "mcp-target-ops".to_string()
}

fn default_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

fn default_http_bearer_token() -> Option<String> {
    std::env::var("MCP_TARGET_OPS_HTTP_TOKEN")
        .ok()
        .filter(|token| !token.trim().is_empty())
}

fn default_oauth_enabled() -> bool {
    matches!(
        std::env::var("MCP_TARGET_OPS_OAUTH").as_deref(),
        Ok("1" | "true" | "TRUE" | "yes" | "YES" | "on" | "ON")
    )
}

fn default_public_base_url() -> Option<String> {
    std::env::var("MCP_TARGET_OPS_PUBLIC_BASE_URL")
        .ok()
        .map(|url| url.trim_end_matches('/').to_string())
        .filter(|url| !url.is_empty())
}

fn default_trusted_proxies() -> Vec<String> {
    std::env::var("MCP_TARGET_OPS_TRUSTED_PROXIES")
        .ok()
        .map(|value| {
            value
                .split(|ch: char| ch == ',' || ch.is_ascii_whitespace())
                .filter(|entry| !entry.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default()
}

pub fn is_valid_trusted_proxy_spec(spec: &str) -> bool {
    parse_trusted_proxy_spec(spec).is_some()
}

pub fn is_trusted_proxy(trusted_proxies: &[String], ip: IpAddr) -> bool {
    trusted_proxies
        .iter()
        .any(|spec| ip_matches_trusted_proxy(ip, spec))
}

pub fn ip_matches_trusted_proxy(ip: IpAddr, spec: &str) -> bool {
    let Some(parsed) = parse_trusted_proxy_spec(spec) else {
        return false;
    };
    match parsed {
        TrustedProxySpec::Ip(target) => ip.to_canonical() == target.to_canonical(),
        TrustedProxySpec::CidrV4 { network, prefix } => {
            let IpAddr::V4(v4) = ip.to_canonical() else {
                return false;
            };
            let mask = if prefix == 0 {
                0
            } else {
                !0_u32 << (32 - prefix)
            };
            (u32::from(v4) & mask) == (u32::from(network) & mask)
        }
        TrustedProxySpec::CidrV6 { network, prefix } => {
            let IpAddr::V6(v6) = ip else {
                return false;
            };
            let mask = if prefix == 0 {
                0
            } else {
                !0_u128 << (128 - prefix)
            };
            (u128::from(v6) & mask) == (u128::from(network) & mask)
        }
    }
}

enum TrustedProxySpec {
    Ip(IpAddr),
    CidrV4 {
        network: std::net::Ipv4Addr,
        prefix: u8,
    },
    CidrV6 {
        network: std::net::Ipv6Addr,
        prefix: u8,
    },
}

fn parse_trusted_proxy_spec(spec: &str) -> Option<TrustedProxySpec> {
    if spec.is_empty() || spec.trim() != spec {
        return None;
    }
    if let Some((addr_part, prefix_part)) = spec.split_once('/') {
        if prefix_part.is_empty() || !prefix_part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let prefix = prefix_part.parse::<u8>().ok()?;
        match addr_part.parse::<IpAddr>().ok()? {
            IpAddr::V4(network) if prefix <= 32 => {
                Some(TrustedProxySpec::CidrV4 { network, prefix })
            }
            IpAddr::V6(network) if prefix <= 128 => {
                Some(TrustedProxySpec::CidrV6 { network, prefix })
            }
            _ => None,
        }
    } else {
        spec.parse::<IpAddr>().ok().map(TrustedProxySpec::Ip)
    }
}

fn default_oauth_authorization_password() -> Option<String> {
    std::env::var("MCP_TARGET_OPS_OAUTH_PASSWORD")
        .ok()
        .filter(|password| !password.trim().is_empty())
}

fn default_oauth_scopes() -> Vec<String> {
    std::env::var("MCP_TARGET_OPS_OAUTH_SCOPES")
        .ok()
        .map(|scopes| {
            scopes
                .split_whitespace()
                .filter(|scope| !scope.is_empty())
                .map(ToString::to_string)
                .collect()
        })
        .filter(|scopes: &Vec<String>| !scopes.is_empty())
        .unwrap_or_else(|| vec!["mcp:tools".to_string()])
}

fn default_oauth_allow_dynamic_client_registration() -> bool {
    true
}

fn default_oauth_authorization_code_ttl_secs() -> u64 {
    600
}

fn default_oauth_access_token_ttl_secs() -> u64 {
    3600
}

fn default_oauth_refresh_token_ttl_secs() -> u64 {
    30 * 24 * 60 * 60
}

fn default_oauth_state_file() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("MCP_TARGET_OPS_OAUTH_STATE_FILE") {
        return Some(PathBuf::from(path));
    }

    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    Some(
        home.join(".config")
            .join("mcp-target-ops")
            .join("oauth-state.json"),
    )
}

fn default_ring_buffer_bytes() -> usize {
    512 * 1024
}

fn default_runtime_dir() -> PathBuf {
    std::env::temp_dir().join("mcp-target-ops")
}

fn default_ssh_port() -> u16 {
    22
}

fn default_control_persist_secs() -> u64 {
    30 * 60
}

fn default_true() -> bool {
    true
}

fn default_exec_timeout_ms() -> u64 {
    30_000
}

fn default_mcp_timeout_ms() -> u64 {
    20_000
}

fn default_mcp_max_response_bytes() -> usize {
    1024 * 1024
}

fn default_max_output_bytes() -> usize {
    200_000
}

fn default_max_retained_jobs() -> usize {
    128
}

fn default_exec_auto_background_after_ms() -> u64 {
    5_000
}

fn default_stream_default_max_bytes() -> usize {
    64 * 1024
}

fn default_stream_max_bytes() -> usize {
    512 * 1024
}

fn default_job_wait_timeout_ms() -> u64 {
    60_000
}

fn default_job_wait_max_timeout_ms() -> u64 {
    120_000
}

fn default_file_transfer_max_bytes() -> usize {
    25 * 1024 * 1024
}

fn default_file_export_link_ttl_secs() -> u64 {
    10 * 60
}

fn default_file_download_timeout_ms() -> u64 {
    30_000
}

fn default_file_backup_ttl_secs() -> u64 {
    24 * 60 * 60
}

fn default_file_backup_max_ttl_secs() -> u64 {
    FILE_BACKUP_HARD_MAX_TTL_SECS
}

fn default_file_backup_cleanup_interval_secs() -> u64 {
    60
}

fn default_file_backup_max_file_bytes() -> usize {
    FILE_TRANSFER_HARD_MAX_BYTES
}

fn default_file_backup_store_max_bytes() -> u64 {
    1024 * 1024 * 1024
}

fn default_file_backup_max_entries() -> usize {
    1024
}

fn default_terminal_rows() -> u16 {
    30
}

fn default_terminal_cols() -> u16 {
    120
}

pub const FILE_TRANSFER_HARD_MAX_BYTES: usize = 100 * 1024 * 1024;
pub const FILE_EXPORT_LINK_MAX_TTL_SECS: u64 = 24 * 60 * 60;
pub const FILE_BACKUP_HARD_MAX_TTL_SECS: u64 = 30 * 24 * 60 * 60;
pub const MCP_MAX_RESPONSE_HARD_MAX_BYTES: usize = 64 * 1024 * 1024;

pub fn default_config_path() -> PathBuf {
    if let Ok(path) = std::env::var("MCP_TARGET_OPS_CONFIG") {
        return PathBuf::from(path);
    }

    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));

    home.join(".config")
        .join("mcp-target-ops")
        .join("config.toml")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_config(source: &str) -> Config {
        let mut config: Config = toml::from_str(source).expect("valid TOML");
        config.ensure_local_target();
        config
    }

    #[test]
    fn accepts_local_and_named_ssh_targets() {
        let config = parse_config(
            r#"
            [server]
            default_target = "ssh:dev"

            [targets.dev]
            kind = "ssh"
            host = "dev.example.com"
            "#,
        );

        config.validate().expect("target layout is valid");
    }

    #[test]
    fn rejects_local_target_under_a_named_profile() {
        let config = parse_config(
            r#"
            [targets.other]
            kind = "local"
            "#,
        );

        let err = config
            .validate()
            .expect_err("named local target is invalid");
        assert!(err.to_string().contains("targets.other"));
    }

    #[test]
    fn rejects_ssh_target_using_the_reserved_local_key() {
        let config = parse_config(
            r#"
            [targets.local]
            kind = "ssh"
            host = "example.com"
            "#,
        );

        let err = config
            .validate()
            .expect_err("reserved local key is invalid");
        assert!(err.to_string().contains("targets.local"));
    }

    #[test]
    fn rejects_unconfigured_default_target() {
        let config = parse_config(
            r#"
            [server]
            default_target = "ssh:missing"
            "#,
        );

        let err = config
            .validate()
            .expect_err("default target must be configured");
        assert!(err.to_string().contains("unconfigured target ssh:missing"));
    }

    #[test]
    fn rejects_unconfigured_secret_target() {
        let config = parse_config(
            r#"
            [mcp_servers.memory]
            url = "https://memory.example.com/mcp"
            secret_target = "ssh:missing"
            "#,
        );

        let err = config
            .validate()
            .expect_err("secret target must be configured");
        assert!(err.to_string().contains(
            "mcp_servers.memory.secret_target refers to unconfigured target ssh:missing"
        ));
    }

    #[test]
    fn validates_downstream_server_descriptions() {
        let mut config = parse_config(
            r#"
            [mcp_servers.memory]
            url = "https://memory.example.com/mcp"
            description = "Personal memory search"
            "#,
        );
        config.validate().unwrap();
        for invalid in [
            " ".to_string(),
            " leading".to_string(),
            "two\nlines".to_string(),
            "x".repeat(201),
        ] {
            config.mcp_servers.get_mut("memory").unwrap().description = Some(invalid);
            assert!(config
                .validate()
                .unwrap_err()
                .to_string()
                .contains("description"));
        }
    }

    #[test]
    fn rejects_zero_limits() {
        let server = parse_config(
            r#"
            [server]
            terminal_ring_buffer_bytes = 0
            "#,
        );
        assert!(server.validate().is_err());

        let target = parse_config(
            r#"
            [targets.dev]
            kind = "ssh"
            host = "dev.example.com"

            [targets.dev.policy]
            default_timeout_ms = 0
            "#,
        );
        assert!(target.validate().is_err());
    }

    #[test]
    fn validates_downstream_mcp_url_format_and_security() {
        let valid = parse_config(
            r#"
            [mcp_servers.memory]
            url = "https://memory.example.com/mcp"
            "#,
        );
        valid.validate().unwrap();

        for bad_url in [
            "ftp://memory.example.com/mcp",
            "file:///etc/passwd",
            "not-a-url",
            "https://user:pass@memory.example.com/mcp",
            "http://user@memory.example.com/mcp",
        ] {
            let config = parse_config(&format!("[mcp_servers.memory]\nurl = {:?}\n", bad_url));
            assert!(
                config.validate().is_err(),
                "expected invalid URL to be rejected: {bad_url}"
            );
        }
    }

    #[test]
    fn validates_downstream_mcp_max_response_bytes_upper_bound() {
        let mut config = parse_config(
            r#"
            [mcp_servers.memory]
            url = "https://memory.example.com/mcp"
            "#,
        );
        config
            .mcp_servers
            .get_mut("memory")
            .unwrap()
            .max_response_bytes = MCP_MAX_RESPONSE_HARD_MAX_BYTES;
        config.validate().unwrap();

        config
            .mcp_servers
            .get_mut("memory")
            .unwrap()
            .max_response_bytes = MCP_MAX_RESPONSE_HARD_MAX_BYTES + 1;
        let err = config.validate().unwrap_err().to_string();
        assert!(err.contains("max_response_bytes must not exceed"));
    }

    #[test]
    fn validates_downstream_mcp_default_and_explicit_secret_target() {
        // Pure static URL does not depend on local target.
        let mut static_only = parse_config(
            r#"
            [mcp_servers.memory]
            url = "https://memory.example.com/mcp"
            "#,
        );
        static_only.targets.remove("local");
        static_only.validate().unwrap();

        // url_secret with implicit default secret_target requires local target.
        let mut url_secret_default = parse_config(
            r#"
            [mcp_servers.memory]
            url_secret = { path = "/run/secrets/mcp_url" }
            "#,
        );
        url_secret_default.validate().unwrap();
        url_secret_default.targets.remove("local");
        let err = url_secret_default.validate().unwrap_err().to_string();
        assert!(
            err.contains("mcp_servers.memory.secret_target refers to unconfigured target local")
        );

        // secret_headers with implicit default secret_target also requires local target.
        let mut header_secret_default = parse_config(
            r#"
            [mcp_servers.memory]
            url = "https://memory.example.com/mcp"
            [mcp_servers.memory.secret_headers]
            Authorization = { path = "/run/secrets/token" }
            "#,
        );
        header_secret_default.validate().unwrap();
        header_secret_default.targets.remove("local");
        let err = header_secret_default.validate().unwrap_err().to_string();
        assert!(
            err.contains("mcp_servers.memory.secret_target refers to unconfigured target local")
        );

        // Explicit secret_target works without local target if that SSH target is configured.
        let mut explicit_ssh = parse_config(
            r#"
            [targets.vault]
            kind = "ssh"
            host = "vault.example.com"

            [mcp_servers.memory]
            url_secret = { path = "/etc/secrets/url" }
            secret_target = "ssh:vault"
            "#,
        );
        explicit_ssh.targets.remove("local");
        explicit_ssh.validate().unwrap();
    }

    #[test]
    fn rejects_reserved_downstream_mcp_headers_at_startup() {
        let valid = parse_config(
            r#"
            [mcp_servers.memory]
            url = "https://memory.example.com/mcp"
            [mcp_servers.memory.headers]
            Authorization = "Bearer token"
            X-Custom-Header = "ok"
            [mcp_servers.memory.secret_headers]
            X-Api-Key = { path = "/run/secrets/key" }
            "#,
        );
        valid.validate().unwrap();

        for reserved in [
            "Host",
            "Content-Length",
            "Transfer-Encoding",
            "Connection",
            "Content-Type",
            "Accept",
            "Mcp-Session-Id",
            "MCP-Protocol-Version",
        ] {
            let static_hdr = parse_config(&format!(
                r#"
                [mcp_servers.memory]
                url = "https://memory.example.com/mcp"
                [mcp_servers.memory.headers]
                "{reserved}" = "override"
                "#
            ));
            let err = static_hdr.validate().unwrap_err().to_string();
            assert!(
                err.contains("reserved downstream MCP header"),
                "expected reserved static header {reserved} to fail, got: {err}"
            );

            let secret_hdr = parse_config(&format!(
                r#"
                [mcp_servers.memory]
                url = "https://memory.example.com/mcp"
                [mcp_servers.memory.secret_headers]
                "{reserved}" = {{ path = "/run/secrets/header" }}
                "#
            ));
            let err = secret_hdr.validate().unwrap_err().to_string();
            assert!(
                err.contains("reserved downstream MCP header"),
                "expected reserved secret header {reserved} to fail, got: {err}"
            );
        }
    }

    #[test]
    fn oauth_enabled_requires_authorization_password() {
        let mut config = parse_config(
            r#"
            [server]
            oauth_enabled = true
            "#,
        );
        config.server.oauth_authorization_password = None;
        let err = config
            .validate()
            .expect_err("oauth_enabled without authorization password must fail");
        assert!(err
            .to_string()
            .contains("server.oauth_authorization_password"));

        config.server.oauth_authorization_password = Some("strong-secret-pass".to_string());
        config
            .validate()
            .expect("oauth_enabled with password passes");
    }

    #[test]
    fn validates_and_matches_trusted_proxies() {
        let config = parse_config(
            r#"
            [server]
            trusted_proxies = ["127.0.0.1", "10.0.0.0/8", "::1", "fd00::/8"]
            "#,
        );
        config.validate().expect("valid trusted proxies");

        assert!(is_trusted_proxy(
            &config.server.trusted_proxies,
            "127.0.0.1".parse().unwrap()
        ));
        assert!(is_trusted_proxy(
            &config.server.trusted_proxies,
            "::ffff:127.0.0.1".parse().unwrap()
        ));
        assert!(is_trusted_proxy(
            &config.server.trusted_proxies,
            "10.23.45.67".parse().unwrap()
        ));
        assert!(is_trusted_proxy(
            &config.server.trusted_proxies,
            "::ffff:10.23.45.67".parse().unwrap()
        ));
        assert!(is_trusted_proxy(
            &config.server.trusted_proxies,
            "::1".parse().unwrap()
        ));
        assert!(is_trusted_proxy(
            &config.server.trusted_proxies,
            "fd12::1".parse().unwrap()
        ));
        assert!(!is_trusted_proxy(
            &config.server.trusted_proxies,
            "192.168.1.1".parse().unwrap()
        ));
        assert!(!is_trusted_proxy(
            &config.server.trusted_proxies,
            "2001:db8::1".parse().unwrap()
        ));

        for invalid in [
            "not-an-ip",
            "127.0.0.1/33",
            "::1/129",
            "127.0.0.1/",
            " 127.0.0.1",
            "127.0.0.1/+8",
            "127.0.0.1/8/8",
        ] {
            let bad = parse_config(&format!("[server]\ntrusted_proxies = [{invalid:?}]\n"));
            let err = bad.validate().expect_err("invalid trusted proxy must fail");
            assert!(
                err.to_string().contains("trusted_proxies"),
                "unexpected error for {invalid:?}: {err}"
            );
        }
    }
}
