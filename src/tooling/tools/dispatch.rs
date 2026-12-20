use crate::{
    core::{
        config::TargetConfig,
        error::{Error, Result},
        policy,
        state::AppState,
        target::{ResolvedTarget, TargetId, TargetSource},
    },
    tooling::{
        command_api, file_api,
        file_backup::{self, FileBackupRequest},
        file_bridge::{self, FileExportRequest, FileImportRequest},
        file_transfer::{self, FileTransferRequest},
        fs::{self, FileDeleteRequest, FileEditRequest},
        mcp_client,
        terminal::{
            TerminalCloseRequest, TerminalOpenRequest, TerminalReadRequest, TerminalSendRequest,
        },
    },
    transport::ssh,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{str::FromStr, sync::Arc, time::Duration};

pub fn call_tool_with_context(
    state: Arc<AppState>,
    name: &str,
    args: Value,
    caller_key: &str,
    completion_key: Option<&str>,
) -> Result<Value> {
    let _ = state.backups.maybe_cleanup();
    if matches!(
        name,
        "file_edit" | "write" | "file_delete" | "file_import" | "file_restore"
    ) && (args.get("expected_sha256").is_some() || args.get("expected_current_sha256").is_some())
    {
        return Err(Error::Tool(
            "unsupported version guard; use expected_revision".into(),
        ));
    }
    if name == "file_export" && args.get("delivery").is_some() {
        return Err(Error::Tool(
            "file_export only returns HTTPS download links; omit delivery".into(),
        ));
    }
    match name {
        "server_info" => Ok(server_info(&state, caller_key)),
        "target_list" => Ok(json!({ "targets": state.list_targets() })),
        "target_current" => Ok(target_current(&state)),
        "target_select" => target_select(&state, parse(args)?),
        "target_connect" => target_connect(&state, parse(args)?),
        "target_disconnect" => target_disconnect(&state, parse(args)?),
        "mcp_server_list" => Ok(json!({ "servers": mcp_client::list_servers(&state) })),
        "mcp_tools_list" => {
            let req = parse::<McpServerRequest>(args)?;
            let result = mcp_client::tools_list(&state, &req.server)?;
            Ok(json!({ "server": req.server, "result": result }))
        }
        "mcp_tool_call" => {
            let req = parse::<McpToolCallRequest>(args)?;
            let result = mcp_client::tool_call(
                &state,
                &req.server,
                &req.tool,
                req.arguments.unwrap_or_else(|| json!({})),
            )?;
            Ok(json!({ "server": req.server, "tool": req.tool, "result": result }))
        }
        "exec" => command_api::execute(Arc::clone(&state), args, caller_key, completion_key),
        "job" => command_api::job(Arc::clone(&state), args, caller_key),
        "read" => file_api::read(&state, args),
        "file_backup" => Ok(serde_json::to_value(file_backup::create(
            &state,
            parse::<FileBackupRequest>(args)?,
        )?)?),
        "file_restore" => file_api::restore(&state, args),
        "file_edit" => Ok(serde_json::to_value(fs::edit(
            &state,
            parse::<FileEditRequest>(args)?,
        )?)?),
        "write" => file_api::write(&state, args),
        "file_delete" => Ok(serde_json::to_value(fs::delete(
            &state,
            parse::<FileDeleteRequest>(args)?,
        )?)?),
        "file_import" => Ok(serde_json::to_value(file_bridge::import(
            &state,
            parse::<FileImportRequest>(args)?,
        )?)?),
        "file_export" => Ok(serde_json::to_value(file_bridge::export(
            &state,
            parse::<FileExportRequest>(args)?,
        )?)?),
        "file_transfer" => Ok(serde_json::to_value(file_transfer::transfer(
            &state,
            parse::<FileTransferRequest>(args)?,
        )?)?),
        "terminal_open" => Ok(serde_json::to_value(state.terminals.open_for_caller(
            &state,
            parse::<TerminalOpenRequest>(args)?,
            caller_key,
        )?)?),
        "terminal_send" => Ok(serde_json::to_value(
            state
                .terminals
                .send_for_caller(parse::<TerminalSendRequest>(args)?, caller_key)?,
        )?),
        "terminal_read" => Ok(serde_json::to_value(
            state
                .terminals
                .read_for_caller(parse::<TerminalReadRequest>(args)?, caller_key)?,
        )?),
        "terminal_close" => Ok(serde_json::to_value(
            state
                .terminals
                .close_for_caller(parse::<TerminalCloseRequest>(args)?, caller_key)?,
        )?),
        other => Err(Error::Tool(format!("unknown tool: {other}"))),
    }
}

#[derive(Debug, Deserialize)]
struct TargetRequest {
    target: String,
}

#[derive(Debug, Deserialize)]
struct McpServerRequest {
    server: String,
}

#[derive(Debug, Deserialize)]
struct McpToolCallRequest {
    server: String,
    tool: String,
    #[serde(default)]
    arguments: Option<Value>,
}

fn parse<T: for<'de> Deserialize<'de>>(value: Value) -> Result<T> {
    serde_json::from_value(value).map_err(Error::Json)
}

fn server_info(state: &AppState, owner_key: &str) -> Value {
    let active_target = state.current_target().map(|target| target.to_string());
    let mut job_ids = state.jobs.ids_for_caller(owner_key);
    job_ids.extend(state.batches.ids_for_caller(owner_key));
    job_ids.sort();
    let mut terminal_ids = state.terminals.ids_for_caller(owner_key);
    terminal_ids.sort();
    json!({
        "name": state.config.server.name.clone(),
        "version": state.config.server.version.clone(),
        "active_target": active_target,
        "ssh_session_ids": state.ssh_sessions.ids(),
        "ssh_master_ids": state.ssh_sessions.master_ids(),
        "terminal_ids": terminal_ids,
        "job_ids": job_ids,
        "downstream_mcp_servers": mcp_client::list_servers(state)
            .into_iter()
            .map(|server| json!({"name": server.name, "enabled": server.enabled}))
            .collect::<Vec<_>>(),
        "runtime_dir": state.config.server.runtime_dir.display().to_string(),
        "started_at_debug": format!("{:?}", state.started_at()),
        "notes": [
            "SSH exec, jobs, terminals, and persistent file workers share a per-target OpenSSH ControlMaster when enabled.",
            "Foreground exec and promoted background jobs share the same command-session implementation.",
            "The active target is process-scoped; terminal and job sessions remain bound to their original targets.",
            "Enabled downstream MCP servers are listed in downstream_mcp_servers. Discover their tools with mcp_tools_list(server), then invoke them through mcp_tool_call(server, tool, arguments)."
        ]
    })
}

fn target_current(state: &AppState) -> Value {
    match state.current_target() {
        Some(target) => json!({ "active_target": target.to_string() }),
        None => json!({ "active_target": null }),
    }
}

fn target_select(state: &AppState, req: TargetRequest) -> Result<Value> {
    let target = TargetId::from_str(&req.target)?;
    let config = state.get_target_config(&target)?;
    policy::check_target_enabled(&target, config)?;
    policy::check_select_active(&target, config)?;
    let previous = state.set_active_target(target.clone());
    Ok(json!({
        "active_target": target.to_string(),
        "previous_target": previous.map(|t| t.to_string()),
    }))
}

fn target_connect(state: &AppState, req: TargetRequest) -> Result<Value> {
    let target = TargetId::from_str(&req.target)?;
    let config = state.get_target_config(&target)?;
    policy::check_target_enabled(&target, config)?;
    match (target.clone(), config) {
        (TargetId::Local, TargetConfig::Local(_)) => Ok(json!({
            "resolved_target": ResolvedTarget::new(target, TargetSource::Explicit),
            "connected": true,
            "message": "local target is always available when enabled"
        })),
        (TargetId::Ssh(name), TargetConfig::Ssh(ssh_config)) => {
            let timeout = Duration::from_millis(policy::target_policy(config).default_timeout_ms);
            let output = ssh::connect(&state.ssh_sessions, &name, ssh_config, timeout)?;
            Ok(json!({
                "resolved_target": ResolvedTarget::new(target, TargetSource::Explicit),
                "connected": output.exit_code == Some(0),
                "exit_code": output.exit_code,
                "stdout": String::from_utf8_lossy(&output.stdout),
                "stderr": String::from_utf8_lossy(&output.stderr),
                "timed_out": output.timed_out,
            }))
        }
        _ => Err(Error::Target(format!(
            "target {target} has mismatched config"
        ))),
    }
}

fn target_disconnect(state: &AppState, req: TargetRequest) -> Result<Value> {
    let target = TargetId::from_str(&req.target)?;
    let config = state.get_target_config(&target)?;
    match (target.clone(), config) {
        (TargetId::Local, TargetConfig::Local(_)) => Ok(json!({
            "resolved_target": ResolvedTarget::new(target, TargetSource::Explicit),
            "disconnected": true,
            "message": "local target has no connection to close"
        })),
        (TargetId::Ssh(name), TargetConfig::Ssh(_)) => {
            let timeout = Duration::from_millis(policy::target_policy(config).default_timeout_ms);
            let output = ssh::disconnect(&state.ssh_sessions, &name, timeout)?;
            Ok(json!({
                "resolved_target": ResolvedTarget::new(target, TargetSource::Explicit),
                "disconnected": output.exit_code == Some(0),
                "exit_code": output.exit_code,
                "stdout": String::from_utf8_lossy(&output.stdout),
                "stderr": String::from_utf8_lossy(&output.stderr),
                "timed_out": output.timed_out,
            }))
        }
        _ => Err(Error::Target(format!(
            "target {target} has mismatched config"
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::{Config, LocalTargetConfig, PolicyConfig, TargetConfig};

    #[cfg(unix)]
    #[test]
    fn server_info_and_terminal_tools_isolate_callers() {
        let mut config = Config::default();
        config.targets.insert(
            "local".to_string(),
            TargetConfig::Local(LocalTargetConfig {
                enabled: true,
                shell: Some("sh".to_string()),
                policy: PolicyConfig {
                    allow_terminal: true,
                    allowed_roots: vec!["/tmp".to_string()],
                    ..PolicyConfig::default()
                },
            }),
        );
        config.activity.enabled = false;
        config.server.oauth_state_file = None;
        let state = Arc::new(AppState::new(config).unwrap());

        let open_a1 = call_tool_with_context(
            Arc::clone(&state),
            "terminal_open",
            json!({ "target": "local", "cwd": "/tmp", "shell": "sh" }),
            "caller-a",
            None,
        )
        .unwrap();
        let open_a2 = call_tool_with_context(
            Arc::clone(&state),
            "terminal_open",
            json!({ "target": "local", "cwd": "/tmp", "shell": "sh" }),
            "caller-a",
            None,
        )
        .unwrap();
        let open_b = call_tool_with_context(
            Arc::clone(&state),
            "terminal_open",
            json!({ "target": "local", "cwd": "/tmp", "shell": "sh" }),
            "caller-b",
            None,
        )
        .unwrap();

        let id_a1 = open_a1["terminal_id"].as_str().unwrap().to_string();
        let id_a2 = open_a2["terminal_id"].as_str().unwrap().to_string();
        let id_b = open_b["terminal_id"].as_str().unwrap().to_string();

        let info_a = call_tool_with_context(
            Arc::clone(&state),
            "server_info",
            json!({}),
            "caller-a",
            None,
        )
        .unwrap();
        let mut expected_a = vec![id_a1.clone(), id_a2.clone()];
        expected_a.sort();
        let actual_a = info_a["terminal_ids"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(actual_a, expected_a);

        let info_b = call_tool_with_context(
            Arc::clone(&state),
            "server_info",
            json!({}),
            "caller-b",
            None,
        )
        .unwrap();
        assert_eq!(info_b["terminal_ids"], json!([id_b]));

        // Cross-caller access through dispatch fails with not found.
        let expected_err = format!("terminal {id_a1} not found");
        for (tool, args) in [
            (
                "terminal_send",
                json!({ "terminal_id": id_a1, "input": "echo hi\n" }),
            ),
            ("terminal_read", json!({ "terminal_id": id_a1 })),
            ("terminal_close", json!({ "terminal_id": id_a1 })),
        ] {
            let err = call_tool_with_context(Arc::clone(&state), tool, args, "caller-b", None)
                .unwrap_err();
            assert!(
                err.to_string().contains(&expected_err),
                "tool {tool} error {err} did not contain {expected_err}"
            );
        }

        for (id, caller) in [(id_a1, "caller-a"), (id_a2, "caller-a"), (id_b, "caller-b")] {
            call_tool_with_context(
                Arc::clone(&state),
                "terminal_close",
                json!({ "terminal_id": id }),
                caller,
                None,
            )
            .unwrap();
        }
    }
}
