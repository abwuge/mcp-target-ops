mod files;
mod session;

pub use self::files::{
    file_exists, file_mode, is_regular_file, move_path, read_file_bounded,
    read_regular_file_limited, remove_file, write_file,
};
pub use self::session::SshSessionRegistry;

use crate::{
    core::{
        config::SshTargetConfig,
        error::{Error, Result},
        util::shell_quote,
    },
    tooling::{exec::RawExecOutput, secret},
};
use std::{collections::BTreeMap, path::Path, time::Duration};

#[derive(Debug, Clone)]
pub struct SshCommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub stdin_payload: Option<Vec<u8>>,
}

pub fn rsync_shell_command(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    timeout: Duration,
) -> Result<String> {
    let control_path = sessions.ensure_control_master(target_name, ssh, timeout)?;
    let mut parts = vec!["ssh".to_string()];
    parts.extend(client_args(ssh, control_path.as_deref()));
    Ok(parts
        .iter()
        .map(|part| shell_quote(part))
        .collect::<Vec<_>>()
        .join(" "))
}

pub fn scp_client_args(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    timeout: Duration,
) -> Result<Vec<String>> {
    let control_path = sessions.ensure_control_master(target_name, ssh, timeout)?;
    let mut args = Vec::new();
    if let Some(control_path) = control_path {
        args.push("-o".to_string());
        args.push(format!("ControlPath={}", control_path.display()));
        args.push("-o".to_string());
        args.push("ControlMaster=no".to_string());
    }
    args.push("-P".to_string());
    args.push(ssh.port.to_string());
    if let Some(identity_file) = &ssh.identity_file {
        args.push("-i".to_string());
        args.push(identity_file.display().to_string());
    }
    args.extend(ssh.extra_args.clone());
    Ok(args)
}

pub fn connect(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    timeout: Duration,
) -> Result<RawExecOutput> {
    sessions.run_script(target_name, ssh, "true", &[], timeout)
}

pub fn disconnect(
    sessions: &SshSessionRegistry,
    target_name: &str,
    timeout: Duration,
) -> Result<RawExecOutput> {
    sessions.disconnect(target_name, timeout)
}

pub fn exec_command_spec(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    command: &str,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
    timeout: Duration,
) -> Result<SshCommandSpec> {
    let control_path = sessions.ensure_control_master(target_name, ssh, timeout)?;
    build_exec_command_spec(ssh, control_path.as_deref(), command, cwd, env)
}

fn build_exec_command_spec(
    ssh: &SshTargetConfig,
    control_path: Option<&Path>,
    command: &str,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<SshCommandSpec> {
    let mut args = client_args(ssh, control_path);
    args.push("-T".to_string());
    args.push("--".to_string());
    args.push(destination(ssh));

    let (remote_command, stdin_payload) = build_remote_exec_command(command, cwd, env)?;
    args.push(format!("sh -lc {}", shell_quote(&remote_command)));
    Ok(SshCommandSpec {
        program: "ssh".to_string(),
        args,
        stdin_payload,
    })
}

pub fn terminal_program_and_args(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    cwd: Option<&str>,
    shell: Option<&str>,
    timeout: Duration,
) -> Result<(String, Vec<String>)> {
    let control_path = sessions.ensure_control_master(target_name, ssh, timeout)?;
    build_terminal_program_and_args(ssh, control_path.as_deref(), cwd, shell)
}

fn build_terminal_program_and_args(
    ssh: &SshTargetConfig,
    control_path: Option<&Path>,
    cwd: Option<&str>,
    shell: Option<&str>,
) -> Result<(String, Vec<String>)> {
    let mut args = client_args(ssh, control_path);
    args.push("-tt".to_string());
    args.push("--".to_string());
    args.push(destination(ssh));

    let explicit_shell = shell.or(ssh.shell.as_deref());
    if let Some(explicit) = explicit_shell {
        if explicit.trim().is_empty() || explicit.contains('\0') {
            return Err(Error::Tool(
                "terminal shell must not be empty or contain NUL".to_string(),
            ));
        }
    }

    if cwd.is_some() || explicit_shell.is_some() {
        let mut remote = String::new();
        if let Some(cwd) = cwd {
            if cwd.contains('\0') {
                return Err(Error::Tool("terminal cwd must not contain NUL".to_string()));
            }
            remote.push_str("cd ");
            remote.push_str(&shell_quote(cwd));
            remote.push_str(" && ");
        }
        remote.push_str("exec ");
        match explicit_shell {
            Some(explicit) => remote.push_str(&shell_quote(explicit)),
            None => remote.push_str("\"${SHELL:-sh}\""),
        }
        args.push(remote);
    }

    Ok(("ssh".to_string(), args))
}

pub(super) fn client_args(ssh: &SshTargetConfig, control_path: Option<&Path>) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(control_path) = control_path {
        args.push("-S".to_string());
        args.push(control_path.display().to_string());
        args.push("-o".to_string());
        args.push("ControlMaster=no".to_string());
    }
    args.extend(base_args(ssh));
    args
}

pub fn base_args(ssh: &SshTargetConfig) -> Vec<String> {
    let mut args = Vec::new();
    args.push("-p".to_string());
    args.push(ssh.port.to_string());

    if let Some(identity_file) = &ssh.identity_file {
        args.push("-i".to_string());
        args.push(identity_file.display().to_string());
    }

    args.extend(ssh.extra_args.clone());
    args
}

pub(crate) fn run_script(
    sessions: &SshSessionRegistry,
    target_name: &str,
    ssh: &SshTargetConfig,
    script: &str,
    script_args: &[&str],
    timeout: Duration,
) -> Result<RawExecOutput> {
    sessions.run_script(target_name, ssh, script, script_args, timeout)
}

fn with_cwd(command: &str, cwd: Option<&str>) -> String {
    let mut remote = String::new();
    if let Some(cwd) = cwd {
        remote.push_str("cd ");
        remote.push_str(&shell_quote(cwd));
        remote.push_str(" && ");
    }
    remote.push_str(command);
    remote
}

fn build_remote_exec_command(
    command: &str,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Result<(String, Option<Vec<u8>>)> {
    let user_cmd = with_cwd(command, cwd);
    if env.is_empty() {
        return Ok((user_cmd, None));
    }

    let mut payload = String::new();
    for (name, value) in env {
        secret::validate_env_name(name)?;
        if value.contains('\0') {
            return Err(Error::Tool(format!(
                "secret environment variable {name:?} must not contain NUL bytes"
            )));
        }
        payload.push_str(name);
        payload.push('=');
        payload.push_str(&shell_quote(value));
        payload.push_str("\nexport ");
        payload.push_str(name);
        payload.push('\n');
    }

    // Read the server-generated secret export payload from stdin, detach stdin to
    // /dev/null before running the target command, and clear the temporary variable.
    let remote = format!(
        "_mcp_env=$(cat) || exit 1; exec </dev/null; eval \"$_mcp_env\" || exit 1; unset _mcp_env; {user_cmd}"
    );
    Ok((remote, Some(payload.into_bytes())))
}

fn destination(ssh: &SshTargetConfig) -> String {
    match &ssh.user {
        Some(user) if !user.is_empty() => format!("{user}@{}", ssh.host),
        _ => ssh.host.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::PolicyConfig;

    fn sample_ssh(shell: Option<&str>) -> SshTargetConfig {
        SshTargetConfig {
            enabled: true,
            host: "example.com".to_string(),
            user: Some("alice".to_string()),
            port: 2222,
            identity_file: None,
            extra_args: Vec::new(),
            control_master: false,
            control_persist_secs: 60,
            shell: shell.map(str::to_string),
            policy: PolicyConfig::default(),
        }
    }

    #[test]
    fn terminal_args_quote_explicit_shell_keep_default_fallback_and_insert_separator() {
        let ssh = sample_ssh(None);

        // Default fallback preserves `exec "${SHELL:-sh}"` and uses `--` before destination
        let (prog, args) =
            build_terminal_program_and_args(&ssh, None, Some("/srv/app"), None).unwrap();
        assert_eq!(prog, "ssh");
        let sep_idx = args.iter().position(|a| a == "--").expect("missing --");
        assert_eq!(args[sep_idx + 1], "alice@example.com");
        assert!(args.last().unwrap().ends_with("exec \"${SHELL:-sh}\""));

        // Explicit shell is shell-quoted to prevent command injection
        let (_, args) = build_terminal_program_and_args(
            &ssh,
            None,
            Some("/srv/app"),
            Some("/bin/bash; touch /tmp/pwned"),
        )
        .unwrap();
        assert!(args
            .last()
            .unwrap()
            .ends_with("exec '/bin/bash; touch /tmp/pwned'"));

        // Empty or NUL explicit shell is rejected (both req.shell and ssh.shell)
        assert!(build_terminal_program_and_args(&ssh, None, None, Some("   ")).is_err());
        assert!(build_terminal_program_and_args(&ssh, None, None, Some("/bin/sh\0x")).is_err());
        let bad_ssh = sample_ssh(Some(""));
        assert!(build_terminal_program_and_args(&bad_ssh, None, None, None).is_err());
    }

    #[test]
    fn exec_command_spec_passes_secrets_via_stdin_not_argv_and_uses_separator() {
        let ssh = sample_ssh(None);
        let mut env = BTreeMap::new();
        let secret_value = "s3cr3t'with\"$dollar`bt`\nmultiline";
        env.insert("API_TOKEN".to_string(), secret_value.to_string());

        let spec =
            build_exec_command_spec(&ssh, None, "printf '%s' \"$API_TOKEN\"", Some("/tmp"), &env)
                .unwrap();
        assert_eq!(spec.program, "ssh");
        let sep_idx = spec
            .args
            .iter()
            .position(|a| a == "--")
            .expect("missing --");
        assert_eq!(spec.args[sep_idx + 1], "alice@example.com");

        // Secret value MUST NOT appear anywhere in argv!
        for arg in &spec.args {
            assert!(!arg.contains("s3cr3t"), "secret leaked into argv: {arg}");
        }
        let payload = spec
            .stdin_payload
            .expect("expected stdin bootstrap payload");

        // Execute the exact remote shell command locally via /bin/sh -lc with piped stdin
        // to prove end-to-end fidelity for quotes, `$`, backticks, and newlines.
        #[cfg(unix)]
        {
            use std::io::Write;
            use std::process::{Command, Stdio};

            let (remote_cmd, _) =
                build_remote_exec_command("printf '%s' \"$API_TOKEN\"", Some("/tmp"), &env)
                    .unwrap();
            let mut child = Command::new("/bin/sh")
                .arg("-lc")
                .arg(&remote_cmd)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child.stdin.take().unwrap().write_all(&payload).unwrap();
            let out = child.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "bootstrap failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            assert_eq!(String::from_utf8(out.stdout).unwrap(), secret_value);
        }
    }
}
