use crate::{
    core::{
        config::{SshTargetConfig, TargetConfig},
        error::{Error, Result},
        policy::{self, FileAccess},
        state::AppState,
        target::{TargetId, TargetSource},
    },
    tooling::fs::{self, FileMoveRequest},
    transport::ssh,
};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use std::{
    fs as std_fs,
    io::Read,
    path::Path,
    process::{Child, Command, Stdio},
    str::FromStr,
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

const MAX_TRANSFER_TIMEOUT_MS: u64 = 60 * 60 * 1000;
const STAGING_CLEANUP_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PROCESS_OUTPUT_BYTES: usize = 64 * 1024;

const REMOTE_RSYNC_SCRIPT: &str = r#"
local_path=$1
peer_path=$2
peer_host=$3
remote_shell=$4
push=$5
if ! command -v rsync >/dev/null 2>&1; then
    printf '%s\n' 'rsync is not installed on transfer initiator' >&2
    exit 127
fi
if [ "$push" = 1 ]; then
    exec rsync --perms --times --no-links --no-devices --no-specials --protect-args --quiet -e "$remote_shell" -- "$local_path" "$peer_host:$peer_path"
else
    exec rsync --perms --times --no-links --no-devices --no-specials --protect-args --quiet -e "$remote_shell" -- "$peer_host:$peer_path" "$local_path"
fi
"#;

const REMOTE_SCP_SCRIPT: &str = r#"
local_path=$1
peer_spec=$2
push=$3
shift 3
if ! command -v scp >/dev/null 2>&1; then
    printf '%s\n' 'scp is not installed on transfer initiator' >&2
    exit 127
fi
if [ "$push" = 1 ]; then
    exec scp -B -q -p "$@" -- "$local_path" "$peer_spec"
else
    exec scp -B -q -p "$@" -- "$peer_spec" "$local_path"
fi
"#;

#[derive(Debug, Clone, Deserialize)]
pub struct FileTransferRequest {
    pub source_target: String,
    pub source_path: String,
    pub destination_target: String,
    pub destination_path: String,
    #[serde(default)]
    pub overwrite: bool,
    pub files: Option<Vec<String>>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(untagged)]
pub enum FileTransferResponse {
    Single(TransferredFile),
    Batch {
        transferred: bool,
        count: usize,
        files: Vec<TransferredFile>,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct TransferredFile {
    pub source_target: String,
    pub source_path: String,
    pub destination_target: String,
    pub destination_path: String,
    pub method: String,
    pub direction: String,
    pub direct: bool,
    pub transferred: bool,
}

struct ProcessOutput {
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    timed_out: bool,
}

struct AttemptFailure {
    method: &'static str,
    direction: &'static str,
    diagnostic: String,
}

fn resolve_timeout(
    requested_ms: Option<u64>,
    default_timeout_ms: u64,
    file_count: usize,
) -> Result<(u64, Duration)> {
    let max_timeout_ms = MAX_TRANSFER_TIMEOUT_MS.max(default_timeout_ms);
    let timeout_ms = requested_ms.unwrap_or_else(|| {
        default_timeout_ms
            .saturating_mul(file_count as u64)
            .min(max_timeout_ms)
    });
    if timeout_ms == 0 || timeout_ms > max_timeout_ms {
        return Err(Error::Tool(format!(
            "timeout_ms must be between 1 and {max_timeout_ms}"
        )));
    }
    Ok((timeout_ms, Duration::from_millis(timeout_ms)))
}

fn remaining_until(deadline: Instant, context: &str) -> Result<Duration> {
    match deadline.checked_duration_since(Instant::now()) {
        Some(remaining) if !remaining.is_zero() => Ok(remaining),
        _ => Err(Error::Tool(format!("{context} timed out"))),
    }
}

pub fn transfer(state: &AppState, mut req: FileTransferRequest) -> Result<FileTransferResponse> {
    let source_target = TargetId::from_str(&req.source_target)?;
    let destination_target = TargetId::from_str(&req.destination_target)?;
    if source_target == destination_target {
        return Err(Error::Tool(
            "file_transfer is only for different targets; use file_move within one target"
                .to_string(),
        ));
    }

    let source_config = state.get_target_config(&source_target)?;
    let destination_config = state.get_target_config(&destination_target)?;

    let default_timeout_ms = policy::target_policy(source_config)
        .default_timeout_ms
        .max(policy::target_policy(destination_config).default_timeout_ms);
    let (timeout_ms, timeout) = resolve_timeout(
        req.timeout_ms,
        default_timeout_ms,
        req.files.as_ref().map_or(1, Vec::len),
    )?;
    let deadline = Instant::now() + timeout;

    let mut batch = TransferState {
        deadline,
        timeout_ms,
        preferred: 0,
        parents: req.files.as_ref().map(|_| Default::default()),
    };
    let Some(paths) = req.files.take() else {
        return copy_file(state, req, &mut batch).map(FileTransferResponse::Single);
    };
    validate_files(&paths)?;
    policy::check_file(
        &source_target,
        source_config,
        &req.source_path,
        FileAccess::Read,
        TargetSource::Explicit,
    )?;
    policy::check_file(
        &destination_target,
        destination_config,
        &req.destination_path,
        FileAccess::Write,
        TargetSource::Explicit,
    )?;

    for (target, config, root) in [
        (&source_target, source_config, &req.source_path),
        (
            &destination_target,
            destination_config,
            &req.destination_path,
        ),
    ] {
        check_batch_paths(state, target, config, root, &paths, deadline)?;
    }
    let mut completed = Vec::with_capacity(paths.len());
    for (index, path) in paths.iter().enumerate() {
        let item = FileTransferRequest {
            source_path: join_file(&req.source_path, path),
            destination_path: join_file(&req.destination_path, path),
            ..req.clone()
        };
        let file = copy_file(state, item, &mut batch).map_err(|err| {
            Error::Tool(format!(
                "copied {index}/{} files, stopped at {path}: {err}",
                paths.len()
            ))
        })?;
        completed.push(file);
    }
    Ok(FileTransferResponse::Batch {
        transferred: true,
        count: completed.len(),
        files: completed,
    })
}

struct TransferState {
    deadline: Instant,
    timeout_ms: u64,
    preferred: usize,
    parents: Option<std::collections::HashSet<String>>,
}

fn copy_file(
    state: &AppState,
    req: FileTransferRequest,
    batch: &mut TransferState,
) -> Result<TransferredFile> {
    let source_target = TargetId::from_str(&req.source_target)?;
    let destination_target = TargetId::from_str(&req.destination_target)?;
    let source_config = state.get_target_config(&source_target)?;
    let destination_config = state.get_target_config(&destination_target)?;
    policy::check_file(
        &source_target,
        source_config,
        &req.source_path,
        FileAccess::Read,
        TargetSource::Explicit,
    )?;
    policy::check_file(
        &destination_target,
        destination_config,
        &req.destination_path,
        FileAccess::Write,
        TargetSource::Explicit,
    )?;

    let deadline = batch.deadline;
    let timeout_ms = batch.timeout_ms;
    ensure_regular_source(
        state,
        &source_target,
        source_config,
        &req.source_path,
        remaining_until(deadline, "source file inspection")?,
    )?;

    let destination_exists = fs::file_exists(
        state,
        &destination_target,
        destination_config,
        &req.destination_path,
        remaining_until(deadline, "destination check")?,
    )?;
    if destination_exists && !req.overwrite {
        return Err(Error::Tool(
            "destination already exists; set overwrite=true to replace it".to_string(),
        ));
    }

    if let Some(parents) = &mut batch.parents {
        let parent = Path::new(&req.destination_path)
            .parent()
            .and_then(Path::to_str)
            .ok_or_else(|| Error::Tool("invalid destination parent".into()))?;
        if parents.insert(parent.to_owned()) {
            prepare_parent(
                state,
                &destination_target,
                destination_config,
                parent,
                remaining_until(deadline, "create destination directory")?,
            )?;
        }
    }

    let destination_staging = sibling_staging_path(&req.destination_path)?;
    policy::check_file(
        &destination_target,
        destination_config,
        &destination_staging,
        FileAccess::Write,
        TargetSource::Explicit,
    )?;

    let result = match (
        &source_target,
        source_config,
        &destination_target,
        destination_config,
    ) {
        (
            TargetId::Local,
            TargetConfig::Local(_),
            TargetId::Ssh(dst_name),
            TargetConfig::Ssh(dst),
        ) => transfer_local_ssh(
            state,
            true,
            dst_name,
            dst,
            &req.source_path,
            &destination_staging,
            deadline,
        ),
        (
            TargetId::Ssh(src_name),
            TargetConfig::Ssh(src),
            TargetId::Local,
            TargetConfig::Local(_),
        ) => transfer_local_ssh(
            state,
            false,
            src_name,
            src,
            &req.source_path,
            &destination_staging,
            deadline,
        ),
        (
            TargetId::Ssh(src_name),
            TargetConfig::Ssh(src),
            TargetId::Ssh(dst_name),
            TargetConfig::Ssh(dst),
        ) => transfer_ssh_to_ssh_direct(
            state,
            src_name,
            src,
            &req.source_path,
            dst_name,
            dst,
            &destination_staging,
            deadline,
            &mut batch.preferred,
        ),
        _ => Err(Error::Target(
            "source or destination target has mismatched configuration".to_string(),
        )),
    };

    let (method, direction, direct) = match result {
        Ok(value) => value,
        Err(err) => {
            cleanup_staging(
                state,
                &destination_target,
                destination_config,
                &destination_staging,
            );
            return Err(err);
        }
    };

    let move_timeout_ms = deadline
        .checked_duration_since(Instant::now())
        .map(|remaining| remaining.as_millis().min(u128::from(timeout_ms)) as u64)
        .unwrap_or(0)
        .max(STAGING_CLEANUP_TIMEOUT.as_millis() as u64)
        .min(timeout_ms.max(STAGING_CLEANUP_TIMEOUT.as_millis() as u64));

    if let Err(err) = fs::move_path(
        state,
        FileMoveRequest {
            target: Some(req.destination_target.clone()),
            source: destination_staging.clone(),
            destination: req.destination_path.clone(),
            overwrite: req.overwrite,
            timeout_ms: Some(move_timeout_ms),
        },
    ) {
        cleanup_staging(
            state,
            &destination_target,
            destination_config,
            &destination_staging,
        );
        return Err(err);
    }

    Ok(TransferredFile {
        source_target: req.source_target,
        source_path: req.source_path,
        destination_target: req.destination_target,
        destination_path: req.destination_path,
        method,
        direction,
        direct,
        transferred: true,
    })
}

fn validate_files(files: &[String]) -> Result<()> {
    if !(1..=64).contains(&files.len()) {
        return Err(Error::Tool(
            "files must contain 1 to 64 relative paths".into(),
        ));
    }
    let mut seen = std::collections::HashSet::new();
    for path in files {
        if path.contains(['\\', '\0', '\n', '\r', ':'])
            || path.split('/').any(|part| matches!(part, "" | "." | ".."))
            || !seen.insert(path.as_str())
        {
            return Err(Error::Tool(format!(
                "invalid or duplicate relative file path: {path:?}"
            )));
        }
    }
    for path in files {
        if path
            .match_indices('/')
            .any(|(i, _)| seen.contains(&path[..i]))
        {
            return Err(Error::Tool(format!("file and directory conflict: {path}")));
        }
    }
    Ok(())
}

fn join_file(root: &str, path: &str) -> String {
    format!("{}/{path}", root.trim_end_matches('/'))
}

fn check_batch_paths(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    root: &str,
    files: &[String],
    deadline: Instant,
) -> Result<()> {
    // A relative path must not follow an existing link out of the selected directory.
    match (target, config) {
        (TargetId::Local, TargetConfig::Local(_)) => {
            for file in files {
                let mut current = Path::new(root).to_owned();
                for part in file.split('/') {
                    current.push(part);
                    if current.is_symlink() {
                        return Err(Error::Policy(format!("symlink in transfer path: {file}")));
                    }
                }
            }
        }
        (TargetId::Ssh(name), TargetConfig::Ssh(remote)) => {
            let args: Vec<_> = std::iter::once(root)
                .chain(files.iter().map(String::as_str))
                .collect();
            let output = ssh::run_script(
                &state.ssh_sessions,
                name,
                remote,
                r#"
root=$1
shift
for file do
    part=$file
    while :; do
        if [ -L "$root/$part" ]; then
            printf 'symlink in transfer path: %s\n' "$part" >&2
            exit 1
        fi
        case "$part" in */*) part=${part%/*} ;; *) break ;; esac
    done
done
"#,
                &args,
                remaining_until(deadline, "transfer path check")?,
            )?;
            if output.timed_out || output.exit_code != Some(0) {
                return Err(Error::Tool(format!(
                    "cannot validate paths on {target}: {}",
                    raw_diagnostic(&output)
                )));
            }
        }
        _ => {
            return Err(Error::Target(
                "transfer target configuration mismatch".into(),
            ))
        }
    }
    Ok(())
}

fn prepare_parent(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    parent: &str,
    timeout: Duration,
) -> Result<()> {
    policy::check_file(
        target,
        config,
        parent,
        FileAccess::Write,
        TargetSource::Explicit,
    )?;
    match (target, config) {
        (TargetId::Local, TargetConfig::Local(_)) => {
            std_fs::create_dir_all(parent).map_err(Error::Io)
        }
        (TargetId::Ssh(name), TargetConfig::Ssh(remote)) => {
            let output = ssh::run_script(
                &state.ssh_sessions,
                name,
                remote,
                r#"mkdir -p -- "$1""#,
                &[parent],
                timeout,
            )?;
            if output.timed_out || output.exit_code != Some(0) {
                return Err(Error::Tool(format!(
                    "cannot create {parent}: {}",
                    raw_diagnostic(&output)
                )));
            }
            Ok(())
        }
        _ => Err(Error::Target(
            "destination target configuration mismatch".into(),
        )),
    }
}

fn build_local_rsync_args(
    remote_shell: String,
    source: String,
    destination: String,
) -> Vec<String> {
    vec![
        "--perms".to_string(),
        "--times".to_string(),
        "--no-links".to_string(),
        "--no-devices".to_string(),
        "--no-specials".to_string(),
        "--protect-args".to_string(),
        "--quiet".to_string(),
        "-e".to_string(),
        remote_shell,
        "--".to_string(),
        source,
        destination,
    ]
}

fn transfer_local_ssh(
    state: &AppState,
    local_is_source: bool,
    remote_name: &str,
    remote: &SshTargetConfig,
    source_path: &str,
    destination_staging: &str,
    deadline: Instant,
) -> Result<(String, String, bool)> {
    let remaining = remaining_until(deadline, "rsync file transfer")?;
    let remote_shell =
        ssh::rsync_shell_command(&state.ssh_sessions, remote_name, remote, remaining)?;
    let remote_host = remote_host(remote);
    let (source, destination, direction) = if local_is_source {
        (
            source_path.to_string(),
            format!("{remote_host}:{destination_staging}"),
            "push",
        )
    } else {
        (
            format!("{remote_host}:{source_path}"),
            destination_staging.to_string(),
            "pull",
        )
    };

    let rsync_args = build_local_rsync_args(remote_shell, source.clone(), destination.clone());

    // rsync is optional on configured transfer hosts; use
    // scp when it is missing or lacks the required options.
    let rsync_remaining = remaining_until(deadline, "rsync file transfer")?;
    match run_process("rsync", &rsync_args, rsync_remaining) {
        Ok(output) if !output.timed_out && output.exit_code == Some(0) => {
            return Ok(("rsync".to_string(), direction.to_string(), true));
        }
        Ok(output) if output.timed_out => {
            return Err(Error::Tool("rsync file transfer timed out".to_string()));
        }
        Ok(output) if !rsync_is_unsupported(&output) => {
            return Err(Error::Tool(format!(
                "rsync file transfer failed: {}",
                diagnostic_text(&output)
            )));
        }
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
            return Err(Error::Io(err));
        }
        _ => {}
    }

    // Remove any partial staging artifact left by rsync before attempting scp fallback.
    if local_is_source {
        cleanup_remote_staging(state, remote_name, remote, destination_staging);
    } else {
        let _ = std_fs::remove_file(destination_staging);
    }

    let scp_setup_remaining = remaining_until(deadline, "scp fallback file transfer")?;
    let scp_args = build_local_scp_args(
        ssh::scp_client_args(
            &state.ssh_sessions,
            remote_name,
            remote,
            scp_setup_remaining,
        )?,
        source,
        destination,
    );

    let scp_remaining = remaining_until(deadline, "scp fallback file transfer")?;
    let output = run_process("scp", &scp_args, scp_remaining).map_err(Error::Io)?;
    if output.timed_out {
        return Err(Error::Tool(
            "scp fallback file transfer timed out".to_string(),
        ));
    }
    if output.exit_code != Some(0) {
        return Err(Error::Tool(format!(
            "scp fallback file transfer failed: {}",
            diagnostic_text(&output)
        )));
    }

    Ok(("scp".to_string(), direction.to_string(), true))
}

fn build_local_scp_args(
    mut client_args: Vec<String>,
    source: String,
    destination: String,
) -> Vec<String> {
    client_args.push("-B".to_string());
    client_args.push("-q".to_string());
    client_args.push("-p".to_string());
    client_args.push("--".to_string());
    client_args.push(source);
    client_args.push(destination);
    client_args
}

#[allow(clippy::too_many_arguments)]
fn transfer_ssh_to_ssh_direct(
    state: &AppState,
    source_name: &str,
    source: &SshTargetConfig,
    source_path: &str,
    destination_name: &str,
    destination: &SshTargetConfig,
    destination_staging: &str,
    deadline: Instant,
    preferred: &mut usize,
) -> Result<(String, String, bool)> {
    let mut failures = Vec::new();

    // Try scp when configured hosts lack
    // usable rsync. Push/pull selection separately handles route availability.
    let routes = [
        ("rsync", "push"),
        ("rsync", "pull"),
        ("scp", "push"),
        ("scp", "pull"),
    ];
    // Reuse the last successful route within this batch.
    let first = *preferred;
    for index in std::iter::once(first).chain((0..routes.len()).filter(|&i| i != first)) {
        let (method, direction) = routes[index];
        let remaining = match deadline.checked_duration_since(Instant::now()) {
            Some(remaining) if !remaining.is_zero() => remaining,
            _ => {
                failures.push(AttemptFailure {
                    method,
                    direction,
                    diagnostic: "timed out before attempt".to_string(),
                });
                break;
            }
        };

        cleanup_remote_staging(state, destination_name, destination, destination_staging);

        let attempt_timeout = match deadline.checked_duration_since(Instant::now()) {
            Some(remaining) if !remaining.is_zero() => remaining,
            _ => {
                let _ = remaining;
                failures.push(AttemptFailure {
                    method,
                    direction,
                    diagnostic: "timed out".to_string(),
                });
                break;
            }
        };

        let attempt = match (method, direction) {
            ("rsync", "push") => remote_rsync(
                state,
                source_name,
                source,
                source_path,
                destination,
                destination_staging,
                true,
                attempt_timeout,
            ),
            ("rsync", "pull") => remote_rsync(
                state,
                destination_name,
                destination,
                destination_staging,
                source,
                source_path,
                false,
                attempt_timeout,
            ),
            ("scp", "push") => remote_scp(
                state,
                source_name,
                source,
                source_path,
                destination,
                destination_staging,
                true,
                attempt_timeout,
            ),
            ("scp", "pull") => remote_scp(
                state,
                destination_name,
                destination,
                destination_staging,
                source,
                source_path,
                false,
                attempt_timeout,
            ),
            _ => unreachable!(),
        };

        match attempt {
            Ok(()) => {
                *preferred = index;
                return Ok((method.to_string(), direction.to_string(), true));
            }
            Err(diagnostic) => failures.push(AttemptFailure {
                method,
                direction,
                diagnostic,
            }),
        }
    }

    let summary = failures
        .into_iter()
        .map(|failure| {
            format!(
                "{} {}: {}",
                failure.method, failure.direction, failure.diagnostic
            )
        })
        .collect::<Vec<_>>()
        .join("; ");

    Err(Error::Tool(format!(
        "direct SSH-to-SSH transfer failed without relaying file data through the Target Ops host: {summary}"
    )))
}

#[allow(clippy::too_many_arguments)]
fn remote_rsync(
    state: &AppState,
    initiator_name: &str,
    initiator: &SshTargetConfig,
    local_path: &str,
    peer: &SshTargetConfig,
    peer_path: &str,
    push: bool,
    timeout: Duration,
) -> std::result::Result<(), String> {
    let peer_host = remote_host(peer);
    let remote_shell = remote_shell_command(peer, timeout);
    let push_flag = if push { "1" } else { "0" };

    let output = ssh::run_script(
        &state.ssh_sessions,
        initiator_name,
        initiator,
        REMOTE_RSYNC_SCRIPT,
        &[
            local_path,
            peer_path,
            peer_host.as_str(),
            remote_shell.as_str(),
            push_flag,
        ],
        timeout,
    )
    .map_err(|err| err.to_string())?;

    if output.timed_out {
        return Err("timed out".to_string());
    }
    if output.exit_code == Some(0) {
        return Ok(());
    }
    Err(raw_diagnostic(&output))
}

#[allow(clippy::too_many_arguments)]
fn remote_scp(
    state: &AppState,
    initiator_name: &str,
    initiator: &SshTargetConfig,
    local_path: &str,
    peer: &SshTargetConfig,
    peer_path: &str,
    push: bool,
    timeout: Duration,
) -> std::result::Result<(), String> {
    let peer_spec = format!("{}:{peer_path}", remote_host(peer));
    let push_flag = if push { "1" } else { "0" };
    let peer_args = remote_peer_ssh_args(peer, timeout, true);
    let mut script_args: Vec<&str> = Vec::with_capacity(3 + peer_args.len());
    script_args.push(local_path);
    script_args.push(peer_spec.as_str());
    script_args.push(push_flag);
    for arg in &peer_args {
        script_args.push(arg.as_str());
    }

    let output = ssh::run_script(
        &state.ssh_sessions,
        initiator_name,
        initiator,
        REMOTE_SCP_SCRIPT,
        &script_args,
        timeout,
    )
    .map_err(|err| err.to_string())?;

    if output.timed_out {
        return Err("timed out".to_string());
    }
    if output.exit_code == Some(0) {
        return Ok(());
    }
    Err(raw_diagnostic(&output))
}

fn remote_peer_ssh_args(peer: &SshTargetConfig, timeout: Duration, for_scp: bool) -> Vec<String> {
    // Reserve time for the reverse route and scp without shortening the data transfer.
    let connect_timeout = (timeout.as_secs() / 4).clamp(1, 5);
    let mut args = vec![
        "-o".to_string(),
        "BatchMode=yes".to_string(),
        "-o".to_string(),
        format!("ConnectTimeout={connect_timeout}"),
        if for_scp {
            "-P".to_string()
        } else {
            "-p".to_string()
        },
        peer.port.to_string(),
    ];

    if let Some(identity_file) = &peer.identity_file {
        args.push("-i".to_string());
        args.push(identity_file.display().to_string());
    }

    let mut index = 0;
    while index < peer.extra_args.len() {
        let arg = &peer.extra_args[index];
        if for_scp && arg == "-J" && index + 1 < peer.extra_args.len() {
            args.push("-o".to_string());
            args.push(format!("ProxyJump={}", peer.extra_args[index + 1]));
            index += 2;
            continue;
        }
        if for_scp && arg.starts_with("-J") && arg.len() > 2 {
            args.push("-o".to_string());
            args.push(format!("ProxyJump={}", &arg[2..]));
            index += 1;
            continue;
        }
        if for_scp && arg == "-p" && index + 1 < peer.extra_args.len() {
            args.push("-P".to_string());
            args.push(peer.extra_args[index + 1].clone());
            index += 2;
            continue;
        }
        args.push(arg.clone());
        index += 1;
    }

    args
}

fn remote_shell_command(peer: &SshTargetConfig, timeout: Duration) -> String {
    let mut parts = vec!["ssh".to_string()];
    parts.extend(remote_peer_ssh_args(peer, timeout, false));
    parts
        .drain(..)
        .map(|part| crate::core::util::shell_quote(&part))
        .collect::<Vec<_>>()
        .join(" ")
}

fn ensure_regular_source(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    path: &str,
    timeout: Duration,
) -> Result<()> {
    let regular = match (target, config) {
        (TargetId::Local, TargetConfig::Local(_)) => std_fs::symlink_metadata(path)
            .map(|metadata| metadata.file_type().is_file())
            .map_err(Error::Io)?,
        (TargetId::Ssh(name), TargetConfig::Ssh(ssh_config)) => {
            ssh::is_regular_file(&state.ssh_sessions, name, ssh_config, path, timeout)?
        }
        _ => {
            return Err(Error::Target(format!(
                "target {target} has mismatched config"
            )));
        }
    };

    if regular {
        Ok(())
    } else {
        Err(Error::Tool(format!(
            "source path is not a regular file: {path}"
        )))
    }
}

fn remote_host(ssh: &SshTargetConfig) -> String {
    let host = if ssh.host.contains(':') && !(ssh.host.starts_with('[') && ssh.host.ends_with(']'))
    {
        format!("[{}]", ssh.host)
    } else {
        ssh.host.clone()
    };
    match ssh.user.as_deref() {
        Some(user) if !user.is_empty() => format!("{user}@{host}"),
        _ => host,
    }
}

fn sibling_staging_path(destination: &str) -> Result<String> {
    let path = Path::new(destination);
    let parent = path
        .parent()
        .ok_or_else(|| Error::Tool(format!("destination path has no parent: {destination}")))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| Error::Tool(format!("destination path has no file name: {destination}")))?;

    let mut random = [0_u8; 12];
    OsRng.fill_bytes(&mut random);
    let suffix = random
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    let staging = parent.join(format!(".{file_name}.target-ops-transfer-{suffix}"));
    staging
        .to_str()
        .map(ToString::to_string)
        .ok_or_else(|| Error::Tool("destination staging path is not valid UTF-8".to_string()))
}

fn cleanup_staging(state: &AppState, target: &TargetId, config: &TargetConfig, path: &str) {
    match (target, config) {
        (TargetId::Local, TargetConfig::Local(_)) => {
            let _ = std_fs::remove_file(path);
        }
        (TargetId::Ssh(name), TargetConfig::Ssh(ssh_config)) => {
            cleanup_remote_staging(state, name, ssh_config, path);
        }
        _ => {}
    }
}

fn cleanup_remote_staging(
    state: &AppState,
    target_name: &str,
    target: &SshTargetConfig,
    path: &str,
) {
    let _ = ssh::remove_file(
        &state.ssh_sessions,
        target_name,
        target,
        path,
        STAGING_CLEANUP_TIMEOUT,
    );
}

fn spawn_bounded_reader(
    mut reader: impl Read + Send + 'static,
    max_bytes: usize,
) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut captured = Vec::new();
        let mut scratch = [0_u8; 8192];
        loop {
            match reader.read(&mut scratch) {
                Ok(0) => break,
                Ok(n) => {
                    let remaining = max_bytes.saturating_sub(captured.len());
                    if remaining > 0 {
                        captured.extend_from_slice(&scratch[..remaining.min(n)]);
                    }
                }
                Err(_) => break,
            }
        }
        captured
    })
}

fn terminate_process_group(child: &mut Child) {
    #[cfg(unix)]
    {
        if let Ok(pgid) = libc::pid_t::try_from(child.id()) {
            // SAFETY: spawned transfer processes run in their own process group with pgid == child pid.
            let result = unsafe { libc::kill(-pgid, libc::SIGKILL) };
            if result == 0 {
                return;
            }
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(libc::ESRCH) {
                return;
            }
        }
    }
    let _ = child.kill();
}

fn run_process(
    program: &str,
    args: &[String],
    timeout: Duration,
) -> std::io::Result<ProcessOutput> {
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    {
        command.process_group(0);
    }

    let mut child = command.spawn()?;
    let stdout_handle = child
        .stdout
        .take()
        .map(|pipe| spawn_bounded_reader(pipe, MAX_PROCESS_OUTPUT_BYTES));
    let stderr_handle = child
        .stderr
        .take()
        .map(|pipe| spawn_bounded_reader(pipe, MAX_PROCESS_OUTPUT_BYTES));

    let started = Instant::now();
    let mut timed_out = false;
    let exit_code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code();
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            terminate_process_group(&mut child);
            break child.wait()?.code();
        }
        thread::sleep(Duration::from_millis(10));
    };

    let stdout = stdout_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();

    Ok(ProcessOutput {
        exit_code,
        stdout,
        stderr,
        timed_out,
    })
}

fn rsync_is_unsupported(output: &ProcessOutput) -> bool {
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    )
    .to_ascii_lowercase();

    output.exit_code == Some(127)
        || text.contains("rsync: command not found")
        || text.contains("rsync: not found")
        || text.contains("failed to exec rsync")
        || text.contains("unknown option")
        || text.contains("unrecognized option")
        || text.contains("rsync: invalid option")
}

fn diagnostic_text(output: &ProcessOutput) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let selected = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if selected.is_empty() {
        format!("process exited with {:?}", output.exit_code)
    } else {
        selected.chars().take(4096).collect()
    }
}

fn raw_diagnostic(output: &crate::tooling::exec::RawExecOutput) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let selected = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if selected.is_empty() {
        format!("remote process exited with {:?}", output.exit_code)
    } else {
        selected.chars().take(4096).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn batch_paths_are_distinct_relative_files() {
        for invalid in [
            "",
            "/absolute",
            "../file",
            "dir/../file",
            "dir/./file",
            "a//b",
            "a/",
            "c:\\file",
            "a\0b",
        ] {
            assert!(validate_files(&[invalid.into()]).is_err());
        }
        assert!(validate_files(&[]).is_err());
        assert!(validate_files(&["a".into(), "a".into()]).is_err());
        assert!(validate_files(&["dir/a".into(), "dir".into()]).is_err());
        let paths: Vec<_> = (0..65).map(|n| format!("subdir/{n}")).collect();
        assert!(validate_files(&paths[..64]).is_ok());
        assert!(validate_files(&paths).is_err());
    }

    fn sample_ssh_config() -> SshTargetConfig {
        SshTargetConfig {
            enabled: true,
            host: "2001:db8::1".to_string(),
            port: 2222,
            user: Some("alice".to_string()),
            identity_file: Some(PathBuf::from("/home/alice/.ssh/id_ed25519")),
            control_master: true,
            control_persist_secs: 60,
            extra_args: vec![
                "-o".to_string(),
                "StrictHostKeyChecking=yes".to_string(),
                "-o".to_string(),
                "UserKnownHostsFile=/etc/ssh/known_hosts".to_string(),
                "-J".to_string(),
                "bastion.example.com".to_string(),
            ],
            shell: None,
            policy: Default::default(),
        }
    }

    #[test]
    fn staging_path_stays_next_to_destination() {
        let path = sibling_staging_path("/tmp/out.bin").unwrap();
        assert!(path.starts_with("/tmp/.out.bin.target-ops-transfer-"));
    }

    #[test]
    fn remote_host_brackets_ipv6() {
        let ssh = sample_ssh_config();
        assert_eq!(remote_host(&ssh), "alice@[2001:db8::1]");
    }

    #[test]
    fn detects_missing_remote_rsync() {
        let output = ProcessOutput {
            exit_code: Some(12),
            stdout: Vec::new(),
            stderr: b"sh: rsync: command not found\n".to_vec(),
            timed_out: false,
        };
        assert!(rsync_is_unsupported(&output));
    }

    #[test]
    fn rsync_args_and_script_refuse_symlink_and_device_preservation() {
        let local_args = build_local_rsync_args(
            "ssh".to_string(),
            "/tmp/src.bin".to_string(),
            "host:/tmp/dst.bin".to_string(),
        );
        assert!(!local_args.contains(&"-a".to_string()));
        assert!(local_args.contains(&"--no-links".to_string()));
        assert!(local_args.contains(&"--no-devices".to_string()));
        assert!(local_args.contains(&"--no-specials".to_string()));

        assert!(!REMOTE_RSYNC_SCRIPT.contains("rsync -a"));
        assert!(REMOTE_RSYNC_SCRIPT.contains("--no-links"));
        assert!(REMOTE_RSYNC_SCRIPT.contains("--no-devices"));
        assert!(REMOTE_RSYNC_SCRIPT.contains("--no-specials"));
    }

    #[test]
    fn ssh_to_ssh_peer_args_forward_identity_host_key_and_proxy_jump() {
        let peer = sample_ssh_config();

        let ssh_cmd = remote_shell_command(&peer, Duration::from_secs(30));
        assert!(ssh_cmd.contains("BatchMode=yes"));
        assert!(ssh_cmd.contains("ConnectTimeout=5"));
        assert!(remote_shell_command(&peer, Duration::from_secs(12)).contains("ConnectTimeout=3"));
        assert!(
            remote_shell_command(&peer, Duration::from_millis(500)).contains("ConnectTimeout=1")
        );
        assert!(ssh_cmd.contains("-p 2222"));
        assert!(ssh_cmd.contains("-i /home/alice/.ssh/id_ed25519"));
        assert!(ssh_cmd.contains("StrictHostKeyChecking=yes"));
        assert!(ssh_cmd.contains("UserKnownHostsFile=/etc/ssh/known_hosts"));
        assert!(ssh_cmd.contains("-J bastion.example.com"));

        let mut spaced_peer = sample_ssh_config();
        spaced_peer.identity_file = Some(PathBuf::from("/home/alice/my keys/id ed25519"));
        let spaced_cmd = remote_shell_command(&spaced_peer, Duration::from_secs(30));
        assert!(spaced_cmd.contains("-i '/home/alice/my keys/id ed25519'"));

        let scp_args = remote_peer_ssh_args(&peer, Duration::from_secs(30), true);
        assert!(scp_args.windows(2).any(|pair| pair == ["-P", "2222"]));
        assert!(scp_args
            .windows(2)
            .any(|pair| pair == ["-i", "/home/alice/.ssh/id_ed25519"]));
        assert!(scp_args
            .windows(2)
            .any(|pair| pair == ["-o", "StrictHostKeyChecking=yes"]));
        assert!(scp_args
            .windows(2)
            .any(|pair| pair == ["-o", "UserKnownHostsFile=/etc/ssh/known_hosts"]));
        assert!(scp_args
            .windows(2)
            .any(|pair| pair == ["-o", "ProxyJump=bastion.example.com"]));
    }

    #[test]
    fn validates_transfer_timeout_bounds() {
        assert!(resolve_timeout(Some(0), 30_000, 1).is_err());
        assert!(resolve_timeout(Some(u64::MAX), 30_000, 1).is_err());
        assert_eq!(resolve_timeout(Some(5_000), 30_000, 4).unwrap().0, 5_000);
        assert_eq!(resolve_timeout(None, 30_000, 1).unwrap().0, 30_000);
        assert_eq!(resolve_timeout(None, 30_000, 4).unwrap().0, 120_000);
        assert_eq!(
            resolve_timeout(None, 120_000, 64).unwrap().0,
            MAX_TRANSFER_TIMEOUT_MS
        );
    }

    #[cfg(unix)]
    #[test]
    fn ensure_regular_source_rejects_local_symlinks() {
        use crate::core::config::{Config, LocalTargetConfig, PolicyConfig};
        use std::os::unix::fs::symlink;
        use tempfile::tempdir;

        let dir = tempdir().unwrap();
        let regular = dir.path().join("regular.txt");
        let link = dir.path().join("link.txt");
        std_fs::write(&regular, b"hello").unwrap();
        symlink(&regular, &link).unwrap();

        let mut config = Config::default();
        config.server.runtime_dir = dir.path().join("runtime");
        config.server.oauth_state_file = None;
        config.activity.enabled = false;
        let local_cfg = TargetConfig::Local(LocalTargetConfig {
            enabled: true,
            shell: None,
            policy: PolicyConfig {
                allow_file_read: true,
                allowed_roots: vec![dir.path().to_string_lossy().to_string()],
                ..Default::default()
            },
        });
        config
            .targets
            .insert("local".to_string(), local_cfg.clone());
        let state = AppState::new(config).unwrap();

        ensure_regular_source(
            &state,
            &TargetId::Local,
            &local_cfg,
            &regular.to_string_lossy(),
            Duration::from_secs(5),
        )
        .unwrap();

        let err = ensure_regular_source(
            &state,
            &TargetId::Local,
            &local_cfg,
            &link.to_string_lossy(),
            Duration::from_secs(5),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not a regular file"));
    }

    #[cfg(unix)]
    #[test]
    fn run_process_kills_process_group_on_timeout_and_bounds_output() {
        // 1. Timeout must terminate background grandchild holding stdout open.
        let started = Instant::now();
        let out = run_process(
            "/bin/sh",
            &["-c".to_string(), "sleep 5 & wait".to_string()],
            Duration::from_millis(80),
        )
        .unwrap();
        assert!(out.timed_out);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "process group kill should prevent waiting on grandchild sleep"
        );

        // 2. Output capture must be bounded by MAX_PROCESS_OUTPUT_BYTES.
        let out = run_process(
            "/bin/sh",
            &[
                "-c".to_string(),
                "dd if=/dev/zero bs=1024 count=256 2>/dev/null".to_string(),
            ],
            Duration::from_secs(5),
        )
        .unwrap();
        assert!(!out.timed_out);
        assert_eq!(out.exit_code, Some(0));
        assert_eq!(out.stdout.len(), MAX_PROCESS_OUTPUT_BYTES);
    }

    #[test]
    fn local_scp_args_place_option_terminator_before_paths() {
        let push_args = build_local_scp_args(
            vec!["-P".to_string(), "2222".to_string()],
            "-leading-dash-local.bin".to_string(),
            "alice@example.com:/tmp/out.bin".to_string(),
        );
        assert_eq!(
            push_args,
            vec![
                "-P",
                "2222",
                "-B",
                "-q",
                "-p",
                "--",
                "-leading-dash-local.bin",
                "alice@example.com:/tmp/out.bin",
            ]
        );

        let pull_args = build_local_scp_args(
            Vec::new(),
            "alice@example.com:-remote-dash.bin".to_string(),
            "-local-dest.bin".to_string(),
        );
        let separator_idx = pull_args
            .iter()
            .position(|arg| arg == "--")
            .expect("option terminator present");
        assert_eq!(
            &pull_args[separator_idx..],
            &[
                "--",
                "alice@example.com:-remote-dash.bin",
                "-local-dest.bin",
            ]
        );
    }
}
