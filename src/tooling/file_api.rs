use crate::{
    core::{
        config::TargetConfig,
        error::{Error, Result},
        policy::{self, FileAccess},
        state::AppState,
        target::{TargetId, TargetSource},
    },
    tooling::{
        command_session::CommandSession,
        file_backup::{self, FileBackupListRequest, FileRestoreRequest},
        fs::{self, FilePatchRequest, FileWriteRequest},
    },
    transport::ssh,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    io::ErrorKind,
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};

const MAX_SEARCH_MATCHES: usize = 200;
const MAX_SEARCH_CONTEXT_LINES: usize = 8;
const DEFAULT_SEARCH_TIMEOUT_MS: u64 = 20_000;
const MAX_SEARCH_TIMEOUT_MS: u64 = 5 * 60 * 1000;

#[derive(Deserialize)]
struct SearchInput {
    #[serde(default)]
    target: Option<String>,
    path: String,
    pattern: String,
    #[serde(default = "default_true")]
    regex: bool,
    #[serde(default = "default_true")]
    case_sensitive: bool,
    #[serde(default)]
    glob: Vec<String>,
    #[serde(default)]
    exclude: Vec<String>,
    #[serde(default = "default_context")]
    context_lines: usize,
    #[serde(default = "default_matches")]
    max_matches: usize,
    #[serde(default)]
    max_output_bytes: Option<usize>,
    #[serde(default)]
    timeout_ms: Option<u64>,
}

struct SearchExecOutput {
    exit_code: Option<i32>,
    stdout: String,
    stderr: String,
    stdout_truncated: bool,
    timed_out: bool,
}

fn default_true() -> bool {
    true
}
fn default_context() -> usize {
    2
}
fn default_matches() -> usize {
    100
}

fn validate_no_nul(label: &str, value: &str) -> Result<()> {
    if value.contains('\0') {
        return Err(Error::Tool(format!("{label} must not contain NUL bytes")));
    }
    Ok(())
}

fn build_rg_args(req: &SearchInput) -> Result<Vec<String>> {
    validate_no_nul("search pattern", &req.pattern)?;
    validate_no_nul("search path", &req.path)?;
    for glob in &req.glob {
        validate_no_nul("glob", glob)?;
    }
    for exclude in &req.exclude {
        validate_no_nul("exclude", exclude)?;
    }

    let mut arguments = vec![
        "--json".to_string(),
        "--no-config".to_string(),
        "--color".to_string(),
        "never".to_string(),
        "--max-columns".to_string(),
        "2048".to_string(),
        "--max-columns-preview".to_string(),
        "--max-count".to_string(),
        req.max_matches.to_string(),
        "--context".to_string(),
        req.context_lines.to_string(),
    ];
    if !req.regex {
        arguments.push("--fixed-strings".to_string());
    }
    if !req.case_sensitive {
        arguments.push("--ignore-case".to_string());
    }
    for glob in &req.glob {
        arguments.push("--glob".to_string());
        arguments.push(glob.clone());
    }
    for exclude in &req.exclude {
        arguments.push("--glob".to_string());
        arguments.push(format!("!{exclude}"));
    }
    arguments.push("--".to_string());
    arguments.push(req.pattern.clone());
    arguments.push(req.path.clone());
    Ok(arguments)
}

fn run_rg(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    rg_args: &[String],
    max_bytes: usize,
    timeout: Duration,
) -> Result<SearchExecOutput> {
    match (target, config) {
        (TargetId::Local, TargetConfig::Local(_)) => {
            let mut command = Command::new("rg");
            command.args(rg_args);
            let session = CommandSession::spawn(command, TargetId::Local, max_bytes, Some(timeout))
                .map_err(|err| match err {
                    Error::Io(io_err) if io_err.kind() == ErrorKind::NotFound => Error::Tool(
                        "rg search failed: ripgrep (rg) is not installed on local target"
                            .to_string(),
                    ),
                    other => other,
                })?;
            let snapshot = session.wait();
            Ok(SearchExecOutput {
                exit_code: snapshot.exit_code,
                stdout: String::from_utf8_lossy(&snapshot.stdout).to_string(),
                stderr: String::from_utf8_lossy(&snapshot.stderr).to_string(),
                stdout_truncated: snapshot.stdout_truncated,
                timed_out: snapshot.timed_out,
            })
        }
        (TargetId::Ssh(name), TargetConfig::Ssh(ssh_config)) => {
            let arg_refs: Vec<&str> = rg_args.iter().map(String::as_str).collect();
            let output = ssh::run_script(
                &state.ssh_sessions,
                name,
                ssh_config,
                r#"exec rg "$@""#,
                &arg_refs,
                timeout,
            )?;
            let stdout_truncated = output.stdout.len() > max_bytes;
            let stdout_slice = if stdout_truncated {
                &output.stdout[..max_bytes]
            } else {
                &output.stdout[..]
            };
            Ok(SearchExecOutput {
                exit_code: output.exit_code,
                stdout: String::from_utf8_lossy(stdout_slice).to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).to_string(),
                stdout_truncated,
                timed_out: output.timed_out,
            })
        }
        _ => Err(Error::Target(format!(
            "target {target} has mismatched config"
        ))),
    }
}

fn resolve_hit_path(target: &TargetId, search_root: &str, hit_path: &str) -> String {
    match target {
        TargetId::Local => {
            let hit = Path::new(hit_path);
            if hit.is_absolute() {
                hit_path.to_string()
            } else {
                let root = Path::new(search_root);
                if root.is_absolute() && !hit_path.starts_with(search_root) {
                    let base = if root.is_file() {
                        root.parent().unwrap_or(root)
                    } else {
                        root
                    };
                    let joined: PathBuf = base.join(hit);
                    joined.to_string_lossy().to_string()
                } else {
                    hit_path.to_string()
                }
            }
        }
        TargetId::Ssh(_) => {
            if hit_path.starts_with('/') {
                hit_path.to_string()
            } else {
                format!(
                    "{}/{}",
                    search_root.trim_end_matches('/'),
                    hit_path.trim_start_matches("./")
                )
            }
        }
    }
}

struct SearchScope<'a> {
    target: &'a TargetId,
    config: &'a TargetConfig,
    source: TargetSource,
    search_root: &'a str,
}

fn parse_search_events(
    stdout: &str,
    stdout_truncated: bool,
    max_matches: usize,
    context_lines: usize,
    scope: &SearchScope<'_>,
) -> (Vec<Value>, usize, bool) {
    let mut events = Vec::new();
    let mut truncated = stdout_truncated;
    let mut hits = 0usize;
    let mut last_match_path: Option<String> = None;
    let mut policy_cache: HashMap<String, bool> = HashMap::new();
    let max_events = max_matches
        .saturating_mul(1 + 2 * context_lines)
        .max(MAX_SEARCH_MATCHES);

    for line in stdout.lines() {
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            truncated = true;
            continue;
        };
        let Some(kind) = event["type"].as_str() else {
            continue;
        };
        if kind != "match" && kind != "context" {
            continue;
        }
        let value = &event["data"];
        let Some(raw_path) = value["path"]["text"].as_str().filter(|p| !p.is_empty()) else {
            continue;
        };
        let candidate_path = resolve_hit_path(scope.target, scope.search_root, raw_path);
        let allowed = *policy_cache
            .entry(candidate_path.clone())
            .or_insert_with(|| {
                policy::check_file(
                    scope.target,
                    scope.config,
                    &candidate_path,
                    FileAccess::Read,
                    scope.source,
                )
                .is_ok()
            });
        if !allowed {
            continue;
        }

        if kind == "match" {
            if hits >= max_matches {
                truncated = true;
                break;
            }
            hits += 1;
            last_match_path = Some(candidate_path);
        } else if hits >= max_matches && last_match_path.as_deref() != Some(candidate_path.as_str())
        {
            truncated = true;
            break;
        }

        events.push(json!({
            "kind": kind,
            "path": value["path"]["text"],
            "line": value["line_number"],
            "text": value["lines"]["text"],
            "submatches": if kind == "match" { value["submatches"].clone() } else { json!([]) },
        }));
        if events.len() >= max_events {
            truncated = true;
            break;
        }
    }

    (events, hits, truncated)
}

pub fn read(state: &AppState, args: Value) -> Result<Value> {
    if args.get("pattern").is_none() {
        return Ok(serde_json::to_value(fs::read(
            state,
            serde_json::from_value(args)?,
        )?)?);
    }
    let req: SearchInput = serde_json::from_value(args)?;
    if req.pattern.is_empty() {
        return Err(Error::Tool("search pattern must not be empty".into()));
    }
    if req.max_matches == 0 || req.max_matches > MAX_SEARCH_MATCHES {
        return Err(Error::Tool(format!(
            "max_matches must be between 1 and {MAX_SEARCH_MATCHES}"
        )));
    }
    if req.context_lines > MAX_SEARCH_CONTEXT_LINES {
        return Err(Error::Tool(format!(
            "context_lines may not exceed {MAX_SEARCH_CONTEXT_LINES}"
        )));
    }
    let (target, source) = state.resolve_target(req.target.as_deref())?;
    let config = state.get_target_config(&target)?;
    policy::check_file(&target, config, &req.path, FileAccess::Read, source)?;

    let target_policy = policy::target_policy(config);
    let max_timeout_ms = MAX_SEARCH_TIMEOUT_MS.max(target_policy.default_timeout_ms);
    let timeout_ms = req.timeout_ms.unwrap_or(DEFAULT_SEARCH_TIMEOUT_MS);
    if timeout_ms == 0 || timeout_ms > max_timeout_ms {
        return Err(Error::Tool(format!(
            "timeout_ms must be between 1 and {max_timeout_ms}"
        )));
    }

    let rg_args = build_rg_args(&req)?;
    let max_bytes = req
        .max_output_bytes
        .unwrap_or(256 * 1024)
        .clamp(1024, 1024 * 1024);
    let output = run_rg(
        state,
        &target,
        config,
        &rg_args,
        max_bytes,
        Duration::from_millis(timeout_ms),
    )?;
    if output.timed_out {
        return Err(Error::Tool(
            "rg search timed out; narrow the path or pattern".into(),
        ));
    }
    if output.exit_code != Some(0) && output.exit_code != Some(1) {
        let err = output.stderr.trim();
        return Err(Error::Tool(format!(
            "rg search failed: {}",
            if err.is_empty() {
                "ripgrep missing or invalid pattern"
            } else {
                err
            }
        )));
    }

    let scope = SearchScope {
        target: &target,
        config,
        source,
        search_root: &req.path,
    };
    let (events, hits, truncated) = parse_search_events(
        &output.stdout,
        output.stdout_truncated,
        req.max_matches,
        req.context_lines,
        &scope,
    );
    Ok(json!({
        "resolved_target": state.resolved_target_value(target, source),
        "path": req.path,
        "pattern": req.pattern,
        "match_count": hits,
        "results": events,
        "truncated": truncated,
        "timed_out": false,
    }))
}

pub fn write(state: &AppState, args: Value) -> Result<Value> {
    let patch = args.get("patch").is_some();
    let content = args.get("content").is_some();
    if patch == content {
        return Err(Error::Tool(
            "provide exactly one of content or patch".into(),
        ));
    }
    if patch {
        let request: FilePatchRequest = serde_json::from_value(args)?;
        Ok(serde_json::to_value(fs::patch(state, request)?)?)
    } else {
        let request: FileWriteRequest = serde_json::from_value(args)?;
        Ok(serde_json::to_value(fs::write(state, request)?)?)
    }
}

pub fn restore(state: &AppState, args: Value) -> Result<Value> {
    if args.get("backup_id").is_some() {
        let req: FileRestoreRequest = serde_json::from_value(args)?;
        Ok(serde_json::to_value(file_backup::restore(state, req)?)?)
    } else {
        let req: FileBackupListRequest = serde_json::from_value(args)?;
        Ok(serde_json::to_value(file_backup::list(state, req)?)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::{Config, LocalTargetConfig, PolicyConfig};
    use tempfile::tempdir;

    #[test]
    fn build_rg_args_passes_direct_argv_without_shell_quoting() {
        let req = SearchInput {
            target: Some("local".to_string()),
            path: "/tmp/search dir".to_string(),
            pattern: "has'quote & %ENV%".to_string(),
            regex: false,
            case_sensitive: false,
            glob: vec!["*.rs".to_string()],
            exclude: vec!["target/**".to_string()],
            context_lines: 1,
            max_matches: 10,
            max_output_bytes: None,
            timeout_ms: None,
        };
        let args = build_rg_args(&req).unwrap();
        assert!(args.contains(&"--fixed-strings".to_string()));
        assert!(args.contains(&"--ignore-case".to_string()));
        assert!(args.contains(&"!target/**".to_string()));
        let sep = args.iter().position(|arg| arg == "--").unwrap();
        assert_eq!(args[sep + 1], "has'quote & %ENV%");
        assert_eq!(args[sep + 2], "/tmp/search dir");
    }

    #[test]
    fn parse_search_events_rechecks_policy_per_hit_and_caps_global_matches() {
        let temp = tempdir().unwrap();
        let allowed = temp.path().join("allowed");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let ok_a = allowed.join("a.txt");
        let ok_b = allowed.join("b.txt");
        let secret = outside.join("secret.txt");
        std::fs::write(&ok_a, b"needle\n").unwrap();
        std::fs::write(&ok_b, b"needle\n").unwrap();
        std::fs::write(&secret, b"needle\n").unwrap();

        let config = TargetConfig::Local(LocalTargetConfig {
            enabled: true,
            shell: None,
            policy: PolicyConfig {
                allow_file_read: true,
                allow_exec: false,
                allowed_roots: vec![allowed.to_string_lossy().to_string()],
                ..Default::default()
            },
        });

        let fake_rg_json = [
            json!({
                "type": "match",
                "data": {
                    "path": { "text": secret.to_string_lossy() },
                    "line_number": 1,
                    "lines": { "text": "needle\n" },
                    "submatches": []
                }
            })
            .to_string(),
            json!({
                "type": "match",
                "data": {
                    "path": { "text": ok_a.to_string_lossy() },
                    "line_number": 1,
                    "lines": { "text": "needle\n" },
                    "submatches": []
                }
            })
            .to_string(),
            json!({
                "type": "match",
                "data": {
                    "path": { "text": ok_b.to_string_lossy() },
                    "line_number": 1,
                    "lines": { "text": "needle\n" },
                    "submatches": []
                }
            })
            .to_string(),
        ]
        .join("\n");

        // Secret hit must be filtered by policy, and global max_matches=1 must cap across files.
        let search_root = allowed.to_string_lossy().to_string();
        let scope = SearchScope {
            target: &TargetId::Local,
            config: &config,
            source: TargetSource::Explicit,
            search_root: &search_root,
        };
        let (events, hits, truncated) = parse_search_events(&fake_rg_json, false, 1, 0, &scope);
        assert_eq!(hits, 1);
        assert!(truncated);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0]["path"].as_str().unwrap(),
            ok_a.to_string_lossy().as_ref()
        );
    }

    #[test]
    fn search_mode_allows_read_only_target_without_allow_exec() {
        if Command::new("rg").arg("--version").output().is_err() {
            return;
        }
        let temp = tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "hello target-ops\n").unwrap();
        std::fs::write(root.join("b.txt"), "hello target-ops\n").unwrap();
        std::fs::write(root.join("skip.log"), "hello target-ops\n").unwrap();

        let mut config = Config::default();
        let local = match config.targets.get_mut("local").unwrap() {
            TargetConfig::Local(local) => local,
            _ => unreachable!(),
        };
        local.enabled = true;
        local.policy.allow_file_read = true;
        local.policy.allow_exec = false;
        local.policy.allowed_roots = vec![root.to_string_lossy().to_string()];
        config.server.runtime_dir = temp.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = false;
        let state = AppState::new(config).unwrap();

        let result = read(
            &state,
            json!({
                "target": "local",
                "path": root.to_string_lossy(),
                "pattern": "target-ops",
                "regex": false,
                "exclude": ["*.log"],
                "max_matches": 1,
                "context_lines": 0
            }),
        )
        .unwrap();
        assert_eq!(result["match_count"].as_u64(), Some(1));
        assert_eq!(result["truncated"].as_bool(), Some(true));
    }
}
