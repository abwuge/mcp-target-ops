use crate::{
    core::{
        config::TargetConfig,
        error::{Error, Result},
        policy::{self, FileAccess},
        secret::{SecretFormat, SecretRef},
        state::AppState,
        target::{TargetId, TargetSource},
    },
    transport::ssh,
};
use serde_json::Value as JsonValue;
use std::{collections::BTreeMap, fs, io::Read, time::Duration};

pub(crate) const MAX_SECRET_FILE_BYTES: usize = 256 * 1024;

const BLOCKED_ENV_NAMES: &[&str] = &[
    "BASH_ENV",
    "BASHOPTS",
    "CDPATH",
    "ENV",
    "FPATH",
    "GCONV_PATH",
    "GLIBC_TUNABLES",
    "HOSTALIASES",
    "IFS",
    "LOCALDOMAIN",
    "NODE_OPTIONS",
    "PATH",
    "PERL5LIB",
    "PERL5OPT",
    "PROMPT_COMMAND",
    "PS4",
    "PYTHONHOME",
    "PYTHONPATH",
    "PYTHONSTARTUP",
    "RES_OPTIONS",
    "RUBYLIB",
    "RUBYOPT",
    "SHELL",
    "SHELLOPTS",
    "TMPDIR",
    "ZDOTDIR",
];

pub fn resolve_env(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    source: TargetSource,
    refs: &BTreeMap<String, SecretRef>,
    timeout: Duration,
) -> Result<BTreeMap<String, String>> {
    let mut resolved = BTreeMap::new();
    for (name, secret_ref) in refs {
        validate_env_name(name)?;
        policy::check_file(target, config, &secret_ref.path, FileAccess::Read, source)?;
        let bytes = read_bytes(state, target, config, &secret_ref.path, timeout)?;
        let mut value = resolve_value(secret_ref, &bytes)?;
        if secret_ref.trim {
            value = value.trim().to_string();
        }
        if value.contains('\0') {
            return Err(Error::Tool(format!(
                "secret environment variable {name:?} must not contain NUL bytes"
            )));
        }
        resolved.insert(name.clone(), value);
    }
    Ok(resolved)
}

pub fn resolve_ref(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    source: TargetSource,
    secret_ref: &SecretRef,
    timeout: Duration,
) -> Result<String> {
    policy::check_file(target, config, &secret_ref.path, FileAccess::Read, source)?;
    let bytes = read_bytes(state, target, config, &secret_ref.path, timeout)?;
    let mut value = resolve_value(secret_ref, &bytes)?;
    if secret_ref.trim {
        value = value.trim().to_string();
    }
    Ok(value)
}

fn read_bytes(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    path: &str,
    timeout: Duration,
) -> Result<Vec<u8>> {
    match (target, config) {
        (TargetId::Local, TargetConfig::Local(_)) => {
            read_local_regular_file_limited(path, MAX_SECRET_FILE_BYTES)
        }
        (TargetId::Ssh(name), TargetConfig::Ssh(ssh_config)) => ssh::read_regular_file_limited(
            &state.ssh_sessions,
            name,
            ssh_config,
            path,
            MAX_SECRET_FILE_BYTES,
            timeout,
        ),
        _ => Err(Error::Target(format!(
            "target {target} has mismatched config"
        ))),
    }
}

fn read_local_regular_file_limited(path: &str, max_bytes: usize) -> Result<Vec<u8>> {
    let meta = fs::metadata(path)?;
    if !meta.is_file() {
        return Err(Error::Tool(format!(
            "secret path {path} is not a regular file"
        )));
    }
    if meta.len() > max_bytes as u64 {
        return Err(Error::Tool(format!(
            "secret file {path} exceeds maximum size of {max_bytes} bytes"
        )));
    }

    let file = fs::File::open(path)?;
    let opened_meta = file.metadata()?;
    if !opened_meta.is_file() {
        return Err(Error::Tool(format!(
            "secret path {path} is not a regular file"
        )));
    }

    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > max_bytes {
        return Err(Error::Tool(format!(
            "secret file {path} exceeds maximum size of {max_bytes} bytes"
        )));
    }
    Ok(bytes)
}

fn resolve_value(secret_ref: &SecretRef, bytes: &[u8]) -> Result<String> {
    if bytes.len() > MAX_SECRET_FILE_BYTES {
        return Err(Error::Tool(format!(
            "secret file {} exceeds maximum size of {MAX_SECRET_FILE_BYTES} bytes",
            secret_ref.path
        )));
    }
    let text = String::from_utf8(bytes.to_vec())
        .map_err(|_| Error::Tool(format!("secret file {} is not UTF-8", secret_ref.path)))?;

    match secret_ref.format {
        SecretFormat::Text => {
            if secret_ref.key.is_some() {
                return Err(Error::Tool(
                    "secret key is not valid for text format".to_string(),
                ));
            }
            Ok(text)
        }
        SecretFormat::Toml => {
            let key = required_key(secret_ref)?;
            let value: toml::Value = toml::from_str(&text).map_err(|_| {
                Error::Tool(format!(
                    "failed to parse TOML secret file {}",
                    secret_ref.path
                ))
            })?;
            let value = lookup_toml(&value, key)?;
            scalar_to_string_toml(value, key)
        }
        SecretFormat::Json => {
            let key = required_key(secret_ref)?;
            let value: JsonValue = serde_json::from_str(&text).map_err(|err| {
                Error::Tool(format!(
                    "failed to parse JSON secret file {} ({:?} at line {}, column {})",
                    secret_ref.path,
                    err.classify(),
                    err.line(),
                    err.column()
                ))
            })?;
            let value = lookup_json(&value, key)?;
            scalar_to_string_json(value, key)
        }
    }
}

fn required_key(secret_ref: &SecretRef) -> Result<&str> {
    secret_ref
        .key
        .as_deref()
        .filter(|key| !key.is_empty())
        .ok_or_else(|| Error::Tool("secret key is required for structured formats".to_string()))
}

fn lookup_toml<'a>(root: &'a toml::Value, key: &str) -> Result<&'a toml::Value> {
    let mut current = root;
    for segment in key.split('.') {
        current = current.get(segment).ok_or_else(|| {
            Error::Tool(format!("secret key {key:?} was not found in TOML source"))
        })?;
    }
    Ok(current)
}

fn lookup_json<'a>(root: &'a JsonValue, key: &str) -> Result<&'a JsonValue> {
    let mut current = root;
    for segment in key.split('.') {
        current = current.get(segment).ok_or_else(|| {
            Error::Tool(format!("secret key {key:?} was not found in JSON source"))
        })?;
    }
    Ok(current)
}

fn scalar_to_string_toml(value: &toml::Value, key: &str) -> Result<String> {
    match value {
        toml::Value::String(value) => Ok(value.clone()),
        toml::Value::Integer(value) => Ok(value.to_string()),
        toml::Value::Float(value) => Ok(value.to_string()),
        toml::Value::Boolean(value) => Ok(value.to_string()),
        _ => Err(Error::Tool(format!(
            "secret key {key:?} must resolve to a scalar TOML value"
        ))),
    }
}

fn scalar_to_string_json(value: &JsonValue, key: &str) -> Result<String> {
    match value {
        JsonValue::String(value) => Ok(value.clone()),
        JsonValue::Number(value) => Ok(value.to_string()),
        JsonValue::Bool(value) => Ok(value.to_string()),
        _ => Err(Error::Tool(format!(
            "secret key {key:?} must resolve to a scalar JSON value"
        ))),
    }
}

pub(crate) fn validate_env_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    match chars.next() {
        Some('_') => {}
        Some(ch) if ch.is_ascii_alphabetic() => {}
        _ => {
            return Err(Error::Tool(format!(
                "secret environment name {name:?} is invalid"
            )))
        }
    }
    if chars.any(|ch| !(ch == '_' || ch.is_ascii_alphanumeric())) {
        return Err(Error::Tool(format!(
            "secret environment name {name:?} is invalid"
        )));
    }
    let upper = name.to_ascii_uppercase();
    if upper.starts_with("LD_")
        || upper.starts_with("DYLD_")
        || BLOCKED_ENV_NAMES.contains(&upper.as_str())
    {
        return Err(Error::Tool(format!(
            "secret environment name {name:?} is disallowed for security reasons"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn reads_nested_toml_scalar() {
        let secret_ref = SecretRef {
            path: "unused".to_string(),
            format: SecretFormat::Toml,
            key: Some("mcp.servers.memory.headers.Authorization".to_string()),
            trim: true,
        };
        let bytes = br#"
[mcp.servers.memory.headers]
Authorization = "Bearer hidden"
"#;
        assert_eq!(resolve_value(&secret_ref, bytes).unwrap(), "Bearer hidden");
    }

    #[test]
    fn validates_environment_names_and_blocks_dangerous_vars() {
        assert!(validate_env_name("MEMORY_AUTH").is_ok());
        assert!(validate_env_name("_TOKEN2").is_ok());
        assert!(validate_env_name("2TOKEN").is_err());
        assert!(validate_env_name("BAD-NAME").is_err());

        for blocked in [
            "LD_PRELOAD",
            "LD_LIBRARY_PATH",
            "DYLD_INSERT_LIBRARIES",
            "DYLD_LIBRARY_PATH",
            "BASH_ENV",
            "ENV",
            "ZDOTDIR",
            "IFS",
            "PATH",
            "ld_preload",
            "NODE_OPTIONS",
        ] {
            assert!(
                validate_env_name(blocked).is_err(),
                "expected {blocked} to be rejected"
            );
        }
    }

    #[test]
    fn local_secret_read_enforces_regular_file_and_size_limit() {
        let dir = tempdir().unwrap();

        // Directory is rejected as non-regular file
        assert!(read_local_regular_file_limited(&dir.path().display().to_string(), 1024).is_err());

        // Oversized file is rejected
        let big = dir.path().join("big.secret");
        fs::write(&big, vec![b'x'; MAX_SECRET_FILE_BYTES + 1]).unwrap();
        let err =
            read_local_regular_file_limited(&big.display().to_string(), MAX_SECRET_FILE_BYTES)
                .unwrap_err();
        assert!(err.to_string().contains("exceeds maximum size"));

        // Exact limit succeeds
        let ok_file = dir.path().join("ok.secret");
        fs::write(&ok_file, b"top-secret").unwrap();
        assert_eq!(
            read_local_regular_file_limited(&ok_file.display().to_string(), MAX_SECRET_FILE_BYTES)
                .unwrap(),
            b"top-secret"
        );
    }

    #[test]
    fn structured_parse_errors_do_not_echo_secret_lines() {
        let toml_ref = SecretRef {
            path: "/etc/secrets/app.toml".to_string(),
            format: SecretFormat::Toml,
            key: Some("api.token".to_string()),
            trim: true,
        };
        let bad_toml = b"api_key = \"SUPER_SECRET_VALUE_12345\"\nbroken = [unterminated";
        let toml_err = resolve_value(&toml_ref, bad_toml).unwrap_err().to_string();
        assert!(!toml_err.contains("SUPER_SECRET_VALUE_12345"));
        assert!(!toml_err.contains("unterminated"));

        let json_ref = SecretRef {
            path: "/etc/secrets/app.json".to_string(),
            format: SecretFormat::Json,
            key: Some("api.token".to_string()),
            trim: true,
        };
        let bad_json = b"{\"secret\":\"SUPER_SECRET_JSON_99999\", broken}";
        let json_err = resolve_value(&json_ref, bad_json).unwrap_err().to_string();
        assert!(!json_err.contains("SUPER_SECRET_JSON_99999"));
        assert!(!json_err.contains("broken"));
    }
}
