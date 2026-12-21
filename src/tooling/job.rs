use crate::{
    core::{
        config::{RuntimeConfig, TargetConfig},
        error::{Error, Result},
        policy,
        secret::SecretRef,
        state::AppState,
        target::{ResolvedTarget, TargetId},
    },
    tooling::{command_session::CommandSession, secret},
    transport::ssh,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    process::Command,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::Duration,
};

static JOB_COUNTER: AtomicU64 = AtomicU64::new(1);
const MIN_EXEC_TIMEOUT_MS: u64 = 1;
const MAX_EXEC_TIMEOUT_MS: u64 = 3_600_000;

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

fn clamp_timeout_ms(timeout_ms: u64) -> u64 {
    timeout_ms.clamp(MIN_EXEC_TIMEOUT_MS, MAX_EXEC_TIMEOUT_MS)
}

fn resolve_session_timeout(
    requested_ms: Option<u64>,
    default_timeout_ms: u64,
    timeout_policy: SessionTimeoutPolicy,
) -> Option<Duration> {
    if let Some(ms) = requested_ms {
        return Some(Duration::from_millis(clamp_timeout_ms(ms)));
    }
    let default_timeout = Duration::from_millis(clamp_timeout_ms(default_timeout_ms));
    let capped_timeout = Duration::from_millis(MAX_EXEC_TIMEOUT_MS);
    match timeout_policy {
        SessionTimeoutPolicy::ForegroundDefault => Some(default_timeout),
        #[cfg(test)]
        SessionTimeoutPolicy::ExplicitOnly => None,
        SessionTimeoutPolicy::DefaultBefore(limit) => {
            if default_timeout <= limit {
                Some(default_timeout)
            } else {
                Some(capped_timeout)
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum SessionTimeoutPolicy {
    ForegroundDefault,
    #[cfg(test)]
    ExplicitOnly,
    DefaultBefore(Duration),
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExecStartRequest {
    #[serde(default)]
    pub target: Option<String>,
    pub command: String,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    #[serde(default)]
    pub max_output_bytes: Option<usize>,
    #[serde(default)]
    pub secret_env: BTreeMap<String, SecretRef>,
}

#[cfg(test)]
#[derive(Debug, Clone, Serialize)]
pub struct ExecStartResponse {
    pub resolved_target: ResolvedTarget,
    pub job_id: String,
    pub status: &'static str,
}

#[derive(Debug, Clone, Deserialize)]
pub struct JobPollRequest {
    pub job_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobPollResponse {
    pub job_id: String,
    pub target: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
    pub timed_out: bool,
    pub cancel_requested: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct JobOutputRequest {
    pub job_id: String,
    #[serde(default)]
    pub stdout_since_seq: Option<u64>,
    #[serde(default)]
    pub stderr_since_seq: Option<u64>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct JobWaitRequest {
    pub job_id: String,
    #[serde(default)]
    pub wait_timeout_ms: Option<u64>,
    #[serde(default)]
    pub stdout_since_seq: Option<u64>,
    #[serde(default)]
    pub stderr_since_seq: Option<u64>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobOutputResponse {
    pub job_id: String,
    pub target: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
    pub timed_out: bool,
    pub stdout_from_seq: u64,
    pub stdout_next_seq: u64,
    pub stdout: String,
    pub stdout_truncated: bool,
    pub stderr_from_seq: u64,
    pub stderr_next_seq: u64,
    pub stderr: String,
    pub stderr_truncated: bool,
    pub eof: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobWaitResponse {
    #[serde(flatten)]
    pub output: JobOutputResponse,
    pub wait_timed_out: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_action: Option<&'static str>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct JobCancelRequest {
    pub job_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct JobCancelResponse {
    pub job_id: String,
    pub cancel_requested: bool,
    pub status: String,
}

#[derive(Debug)]
pub struct ForegroundOutput {
    pub resolved_target: ResolvedTarget,
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub timed_out: bool,
}

#[derive(Debug)]
pub enum AdaptiveExecOutput {
    Completed(ForegroundOutput),
    Backgrounded {
        resolved_target: ResolvedTarget,
        job_id: String,
    },
}

#[derive(Debug, Clone, Serialize)]
pub struct CompletedJobResult {
    pub job_id: String,
    pub target: String,
    pub status: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    pub elapsed_ms: u64,
    pub timed_out: bool,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stdout: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

struct JobEntry {
    session: Arc<CommandSession>,
    caller_key: String,
    completion_key: Option<String>,
    order: u64,
    delivered: bool,
}

struct JobRegistryState {
    sessions: HashMap<String, JobEntry>,
    active_batch_sessions: usize,
}

pub(crate) struct BatchSessionLease {
    session: Arc<CommandSession>,
    registry_state: Arc<Mutex<JobRegistryState>>,
}

impl BatchSessionLease {
    pub(crate) fn session(&self) -> &Arc<CommandSession> {
        &self.session
    }
}

impl Drop for BatchSessionLease {
    fn drop(&mut self) {
        let mut state = lock_recover(&self.registry_state);
        state.active_batch_sessions = state.active_batch_sessions.saturating_sub(1);
    }
}

struct BatchSlotReservation {
    registry_state: Arc<Mutex<JobRegistryState>>,
    armed: bool,
}

impl BatchSlotReservation {
    fn disarm(mut self) -> Arc<Mutex<JobRegistryState>> {
        self.armed = false;
        Arc::clone(&self.registry_state)
    }
}

impl Drop for BatchSlotReservation {
    fn drop(&mut self) {
        if self.armed {
            let mut state = lock_recover(&self.registry_state);
            state.active_batch_sessions = state.active_batch_sessions.saturating_sub(1);
        }
    }
}

pub struct JobRegistry {
    state: Arc<Mutex<JobRegistryState>>,
    runtime: RuntimeConfig,
}

impl Drop for JobRegistry {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl JobRegistry {
    pub fn new(runtime: RuntimeConfig) -> Self {
        Self {
            state: Arc::new(Mutex::new(JobRegistryState {
                sessions: HashMap::new(),
                active_batch_sessions: 0,
            })),
            runtime,
        }
    }

    pub fn shutdown(&self) {
        let sessions: Vec<Arc<CommandSession>> = {
            let state = lock_recover(&self.state);
            state
                .sessions
                .values()
                .map(|entry| Arc::clone(&entry.session))
                .collect()
        };
        for session in sessions {
            session.cancel();
        }
    }

    pub fn run_foreground(
        &self,
        state: &AppState,
        req: ExecStartRequest,
    ) -> Result<ForegroundOutput> {
        let (resolved_target, session) =
            self.create_session(state, &req, SessionTimeoutPolicy::ForegroundDefault)?;
        let snapshot = session.wait();
        Ok(ForegroundOutput {
            resolved_target,
            exit_code: snapshot.exit_code,
            stdout: snapshot.stdout,
            stderr: snapshot.stderr,
            stdout_truncated: snapshot.stdout_truncated,
            stderr_truncated: snapshot.stderr_truncated,
            timed_out: snapshot.timed_out,
        })
    }

    pub(crate) fn run_adaptive_with_threshold(
        &self,
        state: &AppState,
        req: ExecStartRequest,
        caller_key: &str,
        completion_key: Option<&str>,
        threshold: Duration,
    ) -> Result<AdaptiveExecOutput> {
        self.ensure_capacity()?;
        let (resolved_target, session) =
            self.create_session(state, &req, SessionTimeoutPolicy::DefaultBefore(threshold))?;
        if session.wait_for_eof(Some(threshold)) {
            let snapshot = session.snapshot();
            return Ok(AdaptiveExecOutput::Completed(ForegroundOutput {
                resolved_target,
                exit_code: snapshot.exit_code,
                stdout: snapshot.stdout,
                stderr: snapshot.stderr,
                stdout_truncated: snapshot.stdout_truncated,
                stderr_truncated: snapshot.stderr_truncated,
                timed_out: snapshot.timed_out,
            }));
        }

        let order = JOB_COUNTER.fetch_add(1, Ordering::Relaxed);
        let job_id = format!("job_{order}");
        self.insert(
            job_id.clone(),
            JobEntry {
                session,
                caller_key: caller_key.to_string(),
                completion_key: completion_key.map(str::to_string),
                order,
                delivered: false,
            },
        )?;
        Ok(AdaptiveExecOutput::Backgrounded {
            resolved_target,
            job_id,
        })
    }

    #[cfg(test)]
    pub fn start(&self, state: &AppState, req: ExecStartRequest) -> Result<ExecStartResponse> {
        self.start_for_caller(state, req, "direct")
    }

    #[cfg(test)]
    pub fn start_for_caller(
        &self,
        state: &AppState,
        req: ExecStartRequest,
        caller_key: &str,
    ) -> Result<ExecStartResponse> {
        self.ensure_capacity()?;
        let (resolved_target, session) =
            self.create_session(state, &req, SessionTimeoutPolicy::ExplicitOnly)?;
        let order = JOB_COUNTER.fetch_add(1, Ordering::Relaxed);
        let id = format!("job_{order}");
        self.insert(
            id.clone(),
            JobEntry {
                session,
                caller_key: caller_key.to_string(),
                completion_key: Some(caller_key.into()),
                order,
                delivered: false,
            },
        )?;
        Ok(ExecStartResponse {
            resolved_target,
            job_id: id,
            status: "running",
        })
    }

    pub(crate) fn create_batch_session(
        &self,
        state: &AppState,
        req: &ExecStartRequest,
    ) -> Result<BatchSessionLease> {
        let reservation = self.reserve_batch_slot()?;
        let (_, session) =
            self.create_session(state, req, SessionTimeoutPolicy::ForegroundDefault)?;
        let registry_state = reservation.disarm();
        Ok(BatchSessionLease {
            session,
            registry_state,
        })
    }

    fn reserve_batch_slot(&self) -> Result<BatchSlotReservation> {
        let limit = self.runtime.max_retained_jobs.max(1);
        let mut state = lock_recover(&self.state);
        Self::evict_finished_locked(&mut state, limit);
        if state.sessions.len() + state.active_batch_sessions >= limit {
            return Err(Error::Tool(
                "active job limit reached; finish or cancel existing jobs".into(),
            ));
        }
        state.active_batch_sessions += 1;
        Ok(BatchSlotReservation {
            registry_state: Arc::clone(&self.state),
            armed: true,
        })
    }

    fn create_session(
        &self,
        state: &AppState,
        req: &ExecStartRequest,
        timeout_policy: SessionTimeoutPolicy,
    ) -> Result<(ResolvedTarget, Arc<CommandSession>)> {
        let (target, source) = state.resolve_target(req.target.as_deref())?;
        let config = state.get_target_config(&target)?;
        policy::check_exec(&target, config)?;
        let target_policy = policy::target_policy(config);
        let secret_timeout =
            Duration::from_millis(clamp_timeout_ms(target_policy.default_timeout_ms));
        let secret_env = secret::resolve_env(
            state,
            &target,
            config,
            source,
            &req.secret_env,
            secret_timeout,
        )?;
        let max_output = req
            .max_output_bytes
            .unwrap_or(target_policy.max_output_bytes)
            .min(target_policy.max_output_bytes)
            .max(1);
        let timeout = resolve_session_timeout(
            req.timeout_ms,
            target_policy.default_timeout_ms,
            timeout_policy,
        );
        let connect_timeout = req
            .timeout_ms
            .map(|ms| Duration::from_millis(clamp_timeout_ms(ms)))
            .unwrap_or(secret_timeout);
        let (command, stdin_payload) = command_for_target(
            state,
            &target,
            config,
            &req.command,
            req.cwd.as_deref(),
            &secret_env,
            connect_timeout,
        )?;
        let session = CommandSession::spawn_with_stdin(
            command,
            target.clone(),
            max_output,
            timeout,
            stdin_payload,
        )?;
        Ok((state.resolved_target_value(target, source), session))
    }

    #[cfg(test)]
    pub fn poll(&self, req: JobPollRequest) -> Result<JobPollResponse> {
        self.poll_for_caller(req, "direct")
    }

    pub fn poll_for_caller(
        &self,
        req: JobPollRequest,
        caller_key: &str,
    ) -> Result<JobPollResponse> {
        let session = self.get_for_caller(&req.job_id, caller_key)?;
        let status = session.status_snapshot();
        Ok(JobPollResponse {
            job_id: req.job_id,
            target: session.target.to_string(),
            status: session.state().to_string(),
            exit_code: status.exit_code,
            elapsed_ms: status.elapsed_ms,
            timed_out: status.timed_out,
            cancel_requested: status.cancelled,
        })
    }

    #[cfg(test)]
    pub fn output(&self, req: JobOutputRequest) -> Result<JobOutputResponse> {
        self.output_for_caller(req, "direct")
    }

    pub fn output_for_caller(
        &self,
        req: JobOutputRequest,
        caller_key: &str,
    ) -> Result<JobOutputResponse> {
        let session = self.get_for_caller(&req.job_id, caller_key)?;
        let stdout_from_seq = req.stdout_since_seq.unwrap_or(0);
        let stderr_from_seq = req.stderr_since_seq.unwrap_or(0);
        let delta = session.output_since(
            stdout_from_seq,
            stderr_from_seq,
            req.max_bytes
                .unwrap_or(self.runtime.stream_default_max_bytes)
                .clamp(1, self.runtime.stream_max_bytes),
        );
        let status = session.status_snapshot();
        Ok(JobOutputResponse {
            job_id: req.job_id,
            target: session.target.to_string(),
            status: session.state().to_string(),
            exit_code: status.exit_code,
            elapsed_ms: status.elapsed_ms,
            timed_out: status.timed_out,
            stdout_from_seq: delta.stdout_from_seq,
            stdout_next_seq: delta.stdout_next_seq,
            stdout: String::from_utf8_lossy(&delta.stdout).to_string(),
            stdout_truncated: delta.stdout_truncated,
            stderr_from_seq: delta.stderr_from_seq,
            stderr_next_seq: delta.stderr_next_seq,
            stderr: String::from_utf8_lossy(&delta.stderr).to_string(),
            stderr_truncated: delta.stderr_truncated,
            eof: delta.eof,
        })
    }

    #[cfg(test)]
    pub fn wait(&self, req: JobWaitRequest) -> Result<JobWaitResponse> {
        self.wait_for_caller(req, "direct")
    }

    pub fn wait_for_caller(
        &self,
        req: JobWaitRequest,
        caller_key: &str,
    ) -> Result<JobWaitResponse> {
        let session = self.get_for_caller(&req.job_id, caller_key)?;
        let wait_timeout = Duration::from_millis(
            req.wait_timeout_ms
                .unwrap_or(self.runtime.job_wait_default_timeout_ms)
                .min(self.runtime.job_wait_max_timeout_ms),
        );
        let completed = session.wait_for_eof(Some(wait_timeout));
        let output = self.output_for_caller(
            JobOutputRequest {
                job_id: req.job_id,
                stdout_since_seq: req.stdout_since_seq,
                stderr_since_seq: req.stderr_since_seq,
                max_bytes: req.max_bytes,
            },
            caller_key,
        )?;
        if output.eof {
            self.mark_delivered(&output.job_id, caller_key)?;
        }
        let wait_timed_out = !completed && !output.eof;
        Ok(JobWaitResponse {
            wait_timed_out,
            next_action: wait_timed_out.then_some(
                "The wait window expired, but the job is still running. Consider giving the user a brief progress update based on the current status and available output before calling job with action=\"wait\" again, so the interface does not appear unresponsive.",
            ),
            output,
        })
    }

    pub fn cancel_for_caller(
        &self,
        req: JobCancelRequest,
        caller_key: &str,
    ) -> Result<JobCancelResponse> {
        let session = self.get_for_caller(&req.job_id, caller_key)?;
        let requested = session.cancel();
        Ok(JobCancelResponse {
            job_id: req.job_id,
            cancel_requested: requested || session.status_snapshot().cancelled,
            status: session.state().to_string(),
        })
    }

    pub fn ids_for_caller(&self, caller_key: &str) -> Vec<String> {
        lock_recover(&self.state)
            .sessions
            .iter()
            .filter(|(_, entry)| entry.caller_key == caller_key)
            .map(|(id, _)| id.clone())
            .collect()
    }

    pub fn take_completed_for_caller(
        &self,
        caller_key: &str,
        completion_key: &str,
    ) -> Vec<CompletedJobResult> {
        let candidates = {
            let state = lock_recover(&self.state);
            state
                .sessions
                .iter()
                .filter(|(_, entry)| {
                    entry.caller_key == caller_key
                        && entry.completion_key.as_deref() == Some(completion_key)
                        && !entry.delivered
                })
                .map(|(id, entry)| (entry.order, id.clone(), Arc::clone(&entry.session)))
                .collect::<Vec<_>>()
        };

        let ready = candidates
            .into_iter()
            .filter(|(_, _, session)| session.status_snapshot().eof)
            .collect::<Vec<_>>();
        if ready.is_empty() {
            return Vec::new();
        }

        let mut claimed = {
            let mut state = lock_recover(&self.state);
            ready
                .into_iter()
                .filter_map(|(order, id, session)| {
                    let entry = state.sessions.get_mut(&id)?;
                    if entry.delivered {
                        return None;
                    }
                    entry.delivered = true;
                    Some((order, id, session))
                })
                .collect::<Vec<_>>()
        };
        claimed.sort_by_key(|(order, _, _)| *order);

        claimed
            .into_iter()
            .map(|(_, id, session)| {
                let status = session.status_snapshot();
                let snapshot = session.snapshot();
                CompletedJobResult {
                    job_id: id,
                    target: session.target.to_string(),
                    status: session.state().to_string(),
                    exit_code: status.exit_code,
                    elapsed_ms: status.elapsed_ms,
                    timed_out: status.timed_out,
                    stdout: String::from_utf8_lossy(&snapshot.stdout).to_string(),
                    stderr: String::from_utf8_lossy(&snapshot.stderr).to_string(),
                    stdout_truncated: snapshot.stdout_truncated,
                    stderr_truncated: snapshot.stderr_truncated,
                }
            })
            .collect()
    }

    fn get_for_caller(&self, id: &str, caller_key: &str) -> Result<Arc<CommandSession>> {
        let state = lock_recover(&self.state);
        let entry = state
            .sessions
            .get(id)
            .ok_or_else(|| Error::Tool(format!("job {id} not found")))?;
        if entry.caller_key != caller_key {
            return Err(Error::Tool(format!("job {id} not found")));
        }
        Ok(Arc::clone(&entry.session))
    }

    fn mark_delivered(&self, id: &str, caller_key: &str) -> Result<()> {
        let mut state = lock_recover(&self.state);
        let entry = state
            .sessions
            .get_mut(id)
            .ok_or_else(|| Error::Tool(format!("job {id} not found")))?;
        if entry.caller_key != caller_key {
            return Err(Error::Tool(format!("job {id} not found")));
        }
        entry.delivered = true;
        Ok(())
    }

    fn evict_finished_locked(state: &mut JobRegistryState, limit: usize) {
        if state.sessions.len() + state.active_batch_sessions >= limit {
            state
                .sessions
                .retain(|_, entry| !entry.session.status_snapshot().eof || !entry.delivered);
        }
        while state.sessions.len() + state.active_batch_sessions >= limit {
            let Some(evict_id) = state
                .sessions
                .iter()
                .filter(|(_, entry)| entry.session.status_snapshot().eof)
                .min_by_key(|(_, entry)| (if entry.delivered { 0_u8 } else { 1_u8 }, entry.order))
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            state.sessions.remove(&evict_id);
        }
    }

    fn ensure_capacity(&self) -> Result<()> {
        let limit = self.runtime.max_retained_jobs.max(1);
        let mut state = lock_recover(&self.state);
        Self::evict_finished_locked(&mut state, limit);
        if state.sessions.len() + state.active_batch_sessions >= limit {
            return Err(Error::Tool(
                "active job limit reached; finish or cancel existing jobs".into(),
            ));
        }
        Ok(())
    }

    fn insert(&self, id: String, entry: JobEntry) -> Result<()> {
        let limit = self.runtime.max_retained_jobs.max(1);
        let rejected = {
            let mut state = lock_recover(&self.state);
            Self::evict_finished_locked(&mut state, limit);
            if state.sessions.len() + state.active_batch_sessions >= limit {
                Some(entry.session)
            } else {
                state.sessions.insert(id, entry);
                None
            }
        };
        if let Some(session) = rejected {
            session.cancel();
            let _ = session.wait_for_eof(Some(Duration::from_millis(500)));
            return Err(Error::Tool(
                "active job limit reached; finish or cancel existing jobs".into(),
            ));
        }
        Ok(())
    }
}

fn command_for_target(
    state: &AppState,
    target: &TargetId,
    config: &TargetConfig,
    command: &str,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
    connect_timeout: Duration,
) -> Result<(Command, Option<Vec<u8>>)> {
    match (target, config) {
        (TargetId::Local, TargetConfig::Local(_)) => {
            Ok((local_shell_command(command, cwd, env), None))
        }
        (TargetId::Ssh(name), TargetConfig::Ssh(ssh_config)) => {
            let spec = ssh::exec_command_spec(
                &state.ssh_sessions,
                name,
                ssh_config,
                command,
                cwd,
                env,
                connect_timeout,
            )?;
            let mut process = Command::new(spec.program);
            process.args(spec.args);
            Ok((process, spec.stdin_payload))
        }
        _ => Err(Error::Target(format!(
            "target {target} has mismatched config"
        ))),
    }
}

pub(crate) fn local_shell_command(
    command: &str,
    cwd: Option<&str>,
    env: &BTreeMap<String, String>,
) -> Command {
    #[cfg(windows)]
    let mut cmd = {
        let mut cmd = Command::new("cmd.exe");
        cmd.arg("/C").arg(command);
        cmd
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "sh".to_string());
        let mut cmd = Command::new(shell);
        cmd.arg("-lc").arg(command);
        cmd
    };
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    cmd.envs(env);
    cmd
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::{config::Config, state::AppState};
    use tempfile::tempdir;

    fn test_state() -> AppState {
        let temp = tempdir().unwrap();
        let path = temp.keep();
        let mut config = Config::default();
        if let Some(TargetConfig::Local(local)) = config.targets.get_mut("local") {
            local.enabled = true;
            local.policy.allow_exec = true;
        }
        config.server.default_target = Some("local".to_string());
        config.server.oauth_state_file = None;
        config.server.runtime_dir = path.join("runtime");
        config.activity.enabled = false;
        AppState::new(config).unwrap()
    }

    #[test]
    fn foreground_exec_uses_policy_default_timeout() {
        let temp = tempdir().unwrap();
        let path = temp.keep();
        let mut config = Config::default();
        if let Some(TargetConfig::Local(local)) = config.targets.get_mut("local") {
            local.enabled = true;
            local.policy.allow_exec = true;
            local.policy.default_timeout_ms = 30;
        }
        config.server.default_target = Some("local".to_string());
        config.server.oauth_state_file = None;
        config.server.runtime_dir = path.join("runtime");
        config.activity.enabled = false;
        let state = AppState::new(config).unwrap();
        let started = std::time::Instant::now();
        let output = state
            .jobs
            .run_foreground(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "sleep 1".into(),
                    cwd: None,
                    timeout_ms: None,
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
            )
            .unwrap();
        assert!(output.timed_out);
        assert!(started.elapsed() < Duration::from_millis(700));
    }

    #[test]
    fn foreground_and_background_share_command_session_behavior() {
        let state = test_state();
        let request = ExecStartRequest {
            target: Some("local".into()),
            command: "printf one; sleep 0.03; printf two".into(),
            cwd: None,
            timeout_ms: Some(1000),
            max_output_bytes: None,
            secret_env: BTreeMap::new(),
        };
        let foreground = state.jobs.run_foreground(&state, request.clone()).unwrap();
        assert_eq!(foreground.stdout, b"onetwo");
        let started = state.jobs.start(&state, request).unwrap();
        while state
            .jobs
            .poll(JobPollRequest {
                job_id: started.job_id.clone(),
            })
            .unwrap()
            .status
            == "running"
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        let output = state
            .jobs
            .output(JobOutputRequest {
                job_id: started.job_id,
                stdout_since_seq: None,
                stderr_since_seq: None,
                max_bytes: None,
            })
            .unwrap();
        assert_eq!(output.stdout, "onetwo");
        assert!(output.eof);
    }

    #[test]
    fn job_wait_blocks_until_completion_and_returns_output() {
        let state = test_state();
        let started = state
            .jobs
            .start(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "sleep 0.05; printf waited".into(),
                    cwd: None,
                    timeout_ms: Some(1000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
            )
            .unwrap();
        let waited = state
            .jobs
            .wait(JobWaitRequest {
                job_id: started.job_id,
                wait_timeout_ms: Some(5000),
                stdout_since_seq: None,
                stderr_since_seq: None,
                max_bytes: None,
            })
            .unwrap();
        assert!(!waited.wait_timed_out);
        assert!(waited.output.eof);
        assert_eq!(waited.output.status, "completed");
        assert_eq!(waited.output.stdout, "waited");
    }

    #[test]
    fn job_wait_can_return_when_wait_window_expires() {
        let state = test_state();
        let started = state
            .jobs
            .start(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "sleep 0.2; printf done".into(),
                    cwd: None,
                    timeout_ms: Some(1000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
            )
            .unwrap();
        let waited = state
            .jobs
            .wait(JobWaitRequest {
                job_id: started.job_id.clone(),
                wait_timeout_ms: Some(20),
                stdout_since_seq: None,
                stderr_since_seq: None,
                max_bytes: None,
            })
            .unwrap();
        assert!(waited.wait_timed_out);
        let next_action = waited.next_action.expect("timeout next_action");
        assert!(next_action.contains("action=\"wait\""));
        assert!(!next_action.contains("job_wait"));
        assert_eq!(waited.output.status, "running");
        assert!(!waited.output.eof);
        state
            .jobs
            .wait(JobWaitRequest {
                job_id: started.job_id,
                wait_timeout_ms: Some(5000),
                stdout_since_seq: None,
                stderr_since_seq: None,
                max_bytes: None,
            })
            .unwrap();
    }

    #[test]
    fn adaptive_exec_promotes_same_session_without_rerunning() {
        let state = test_state();
        let outcome = state
            .jobs
            .run_adaptive_with_threshold(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "printf before; sleep 0.08; printf after".into(),
                    cwd: None,
                    timeout_ms: Some(1000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
                None,
                Duration::from_millis(15),
            )
            .unwrap();
        let job_id = match outcome {
            AdaptiveExecOutput::Backgrounded { job_id, .. } => job_id,
            AdaptiveExecOutput::Completed(_) => panic!("command should have been backgrounded"),
        };
        let waited = state
            .jobs
            .wait_for_caller(
                JobWaitRequest {
                    job_id,
                    wait_timeout_ms: Some(5000),
                    stdout_since_seq: None,
                    stderr_since_seq: None,
                    max_bytes: None,
                },
                "caller-a",
            )
            .unwrap();
        assert_eq!(waited.output.stdout, "beforeafter");
        assert!(waited.output.eof);
    }

    #[test]
    fn adaptive_exec_drops_long_foreground_default_timeout_after_promotion() {
        let temp = tempdir().unwrap();
        let path = temp.keep();
        let mut config = Config::default();
        if let Some(TargetConfig::Local(local)) = config.targets.get_mut("local") {
            local.enabled = true;
            local.policy.allow_exec = true;
            local.policy.default_timeout_ms = 30;
        }
        config.server.default_target = Some("local".to_string());
        config.server.oauth_state_file = None;
        config.server.runtime_dir = path.join("runtime");
        config.activity.enabled = false;
        let state = AppState::new(config).unwrap();

        let outcome = state
            .jobs
            .run_adaptive_with_threshold(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "sleep 0.06; printf survived".into(),
                    cwd: None,
                    timeout_ms: None,
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
                None,
                Duration::from_millis(10),
            )
            .unwrap();
        let job_id = match outcome {
            AdaptiveExecOutput::Backgrounded { job_id, .. } => job_id,
            AdaptiveExecOutput::Completed(_) => panic!("command should have been backgrounded"),
        };
        let waited = state
            .jobs
            .wait_for_caller(
                JobWaitRequest {
                    job_id,
                    wait_timeout_ms: Some(5000),
                    stdout_since_seq: None,
                    stderr_since_seq: None,
                    max_bytes: None,
                },
                "caller-a",
            )
            .unwrap();
        assert_eq!(waited.output.status, "completed");
        assert!(!waited.output.timed_out);
        assert_eq!(waited.output.stdout, "survived");
    }

    #[test]
    fn completed_job_inbox_is_caller_scoped_and_drains_once() {
        let state = test_state();
        let started = state
            .jobs
            .start_for_caller(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "printf queued".into(),
                    cwd: None,
                    timeout_ms: Some(1000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
            )
            .unwrap();
        while state
            .jobs
            .poll_for_caller(
                JobPollRequest {
                    job_id: started.job_id.clone(),
                },
                "caller-a",
            )
            .unwrap()
            .status
            == "running"
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(state
            .jobs
            .take_completed_for_caller("caller-b", "caller-a")
            .is_empty());
        let completed = state.jobs.take_completed_for_caller("caller-a", "caller-a");
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].job_id, started.job_id);
        assert_eq!(completed[0].stdout, "queued");
        assert!(state
            .jobs
            .take_completed_for_caller("caller-a", "caller-a")
            .is_empty());
    }

    #[test]
    fn job_output_peek_does_not_claim_completion() {
        let state = test_state();
        let started = state
            .jobs
            .start_for_caller(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "printf peeked".into(),
                    cwd: None,
                    timeout_ms: Some(1000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
            )
            .unwrap();
        while state
            .jobs
            .poll_for_caller(
                JobPollRequest {
                    job_id: started.job_id.clone(),
                },
                "caller-a",
            )
            .unwrap()
            .status
            == "running"
        {
            std::thread::sleep(Duration::from_millis(5));
        }
        let output = state
            .jobs
            .output_for_caller(
                JobOutputRequest {
                    job_id: started.job_id.clone(),
                    stdout_since_seq: None,
                    stderr_since_seq: None,
                    max_bytes: None,
                },
                "caller-a",
            )
            .unwrap();
        assert!(output.eof);
        assert_eq!(output.stdout, "peeked");
        let completed = state.jobs.take_completed_for_caller("caller-a", "caller-a");
        assert_eq!(completed.len(), 1);
        assert_eq!(completed[0].job_id, started.job_id);
    }

    #[test]
    fn job_wait_claims_completion_before_inbox_delivery() {
        let state = test_state();
        let started = state
            .jobs
            .start_for_caller(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "sleep 0.02; printf claimed".into(),
                    cwd: None,
                    timeout_ms: Some(1000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
            )
            .unwrap();
        let waited = state
            .jobs
            .wait_for_caller(
                JobWaitRequest {
                    job_id: started.job_id,
                    wait_timeout_ms: Some(5000),
                    stdout_since_seq: None,
                    stderr_since_seq: None,
                    max_bytes: None,
                },
                "caller-a",
            )
            .unwrap();
        assert_eq!(waited.output.stdout, "claimed");
        assert!(state
            .jobs
            .take_completed_for_caller("caller-a", "caller-a")
            .is_empty());
    }

    #[test]
    fn rejects_new_jobs_when_active_running_jobs_reach_limit() {
        let temp = tempdir().unwrap();
        let path = temp.keep();
        let mut config = Config::default();
        config.runtime.max_retained_jobs = 2;
        if let Some(TargetConfig::Local(local)) = config.targets.get_mut("local") {
            local.enabled = true;
            local.policy.allow_exec = true;
        }
        config.server.default_target = Some("local".to_string());
        config.server.oauth_state_file = None;
        config.server.runtime_dir = path.join("runtime");
        config.activity.enabled = false;
        let state = AppState::new(config).unwrap();

        let job1 = state
            .jobs
            .start_for_caller(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "sleep 5".into(),
                    cwd: None,
                    timeout_ms: Some(10_000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
            )
            .unwrap();
        let job2 = state
            .jobs
            .start_for_caller(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "sleep 5".into(),
                    cwd: None,
                    timeout_ms: Some(10_000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
            )
            .unwrap();

        // Direct background start must reject when active running jobs hit the cap.
        let start_err = state
            .jobs
            .start_for_caller(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "sleep 5".into(),
                    cwd: None,
                    timeout_ms: Some(10_000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
            )
            .unwrap_err();
        assert!(start_err.to_string().contains("active job limit reached"));

        // Adaptive exec must check capacity BEFORE spawning so side-effect commands
        // cannot run during the foreground threshold window when slots are full.
        let marker = path.join("should-not-exist");
        let adaptive_err = state
            .jobs
            .run_adaptive_with_threshold(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: format!("printf done > '{}'; sleep 0.2", marker.display()),
                    cwd: None,
                    timeout_ms: Some(5000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
                None,
                Duration::from_millis(500),
            )
            .unwrap_err();
        assert!(adaptive_err
            .to_string()
            .contains("active job limit reached"));
        assert_eq!(state.jobs.ids_for_caller("caller-a").len(), 2);
        assert!(
            !marker.exists(),
            "rejected adaptive command must not be spawned at all"
        );

        // Once an active job is cancelled and finishes, a new job can evict it and succeed.
        state
            .jobs
            .cancel_for_caller(
                JobCancelRequest {
                    job_id: job1.job_id.clone(),
                },
                "caller-a",
            )
            .unwrap();
        state
            .jobs
            .wait_for_caller(
                JobWaitRequest {
                    job_id: job1.job_id,
                    wait_timeout_ms: Some(2000),
                    stdout_since_seq: None,
                    stderr_since_seq: None,
                    max_bytes: None,
                },
                "caller-a",
            )
            .unwrap();

        let job3 = state
            .jobs
            .start_for_caller(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "printf recovered".into(),
                    cwd: None,
                    timeout_ms: Some(2000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
            )
            .unwrap();
        let waited3 = state
            .jobs
            .wait_for_caller(
                JobWaitRequest {
                    job_id: job3.job_id,
                    wait_timeout_ms: Some(2000),
                    stdout_since_seq: None,
                    stderr_since_seq: None,
                    max_bytes: None,
                },
                "caller-a",
            )
            .unwrap();
        assert_eq!(waited3.output.stdout, "recovered");

        state
            .jobs
            .cancel_for_caller(
                JobCancelRequest {
                    job_id: job2.job_id.clone(),
                },
                "caller-a",
            )
            .unwrap();
        let _ = state.jobs.wait_for_caller(
            JobWaitRequest {
                job_id: job2.job_id,
                wait_timeout_ms: Some(2000),
                stdout_since_seq: None,
                stderr_since_seq: None,
                max_bytes: None,
            },
            "caller-a",
        );
    }

    #[test]
    fn job_output_paginates_multiple_chunks_without_skipping() {
        let state = test_state();
        let started = state
            .jobs
            .start_for_caller(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "printf aaa; sleep 0.03; printf bbb; sleep 0.03; printf ccc".into(),
                    cwd: None,
                    timeout_ms: Some(5000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
            )
            .unwrap();
        while state
            .jobs
            .poll_for_caller(
                JobPollRequest {
                    job_id: started.job_id.clone(),
                },
                "caller-a",
            )
            .unwrap()
            .status
            == "running"
        {
            std::thread::sleep(Duration::from_millis(10));
        }

        let mut combined = String::new();
        let mut since_seq = 0;
        for _ in 0..10 {
            let page = state
                .jobs
                .output_for_caller(
                    JobOutputRequest {
                        job_id: started.job_id.clone(),
                        stdout_since_seq: Some(since_seq),
                        stderr_since_seq: None,
                        max_bytes: Some(4),
                    },
                    "caller-a",
                )
                .unwrap();
            combined.push_str(&page.stdout);
            since_seq = page.stdout_next_seq;
            if !page.stdout_truncated {
                break;
            }
        }
        assert_eq!(combined, "aaabbbccc");
    }

    #[test]
    fn timeout_policy_clamps_bounds_and_keeps_capped_timeout_for_default_before() {
        assert_eq!(
            resolve_session_timeout(Some(0), 5_000, SessionTimeoutPolicy::ForegroundDefault),
            Some(Duration::from_millis(MIN_EXEC_TIMEOUT_MS))
        );
        assert_eq!(
            resolve_session_timeout(
                Some(u64::MAX),
                5_000,
                SessionTimeoutPolicy::ForegroundDefault
            ),
            Some(Duration::from_millis(MAX_EXEC_TIMEOUT_MS))
        );
        assert_eq!(
            resolve_session_timeout(
                None,
                30_000,
                SessionTimeoutPolicy::DefaultBefore(Duration::from_millis(10_000))
            ),
            Some(Duration::from_millis(MAX_EXEC_TIMEOUT_MS))
        );
        assert_eq!(
            resolve_session_timeout(
                None,
                5_000,
                SessionTimeoutPolicy::DefaultBefore(Duration::from_millis(10_000))
            ),
            Some(Duration::from_millis(5_000))
        );
    }

    #[test]
    fn create_batch_session_counts_against_unified_active_job_quota() {
        let temp = tempdir().unwrap();
        let path = temp.keep();
        let mut config = Config::default();
        config.runtime.max_retained_jobs = 1;
        if let Some(TargetConfig::Local(local)) = config.targets.get_mut("local") {
            local.enabled = true;
            local.policy.allow_exec = true;
            local.policy.default_timeout_ms = 5_000;
        }
        config.server.default_target = Some("local".to_string());
        config.server.oauth_state_file = None;
        config.server.runtime_dir = path.join("runtime");
        config.activity.enabled = false;
        let state = AppState::new(config).unwrap();

        let lease = state
            .jobs
            .create_batch_session(
                &state,
                &ExecStartRequest {
                    target: Some("local".into()),
                    command: "sleep 2".into(),
                    cwd: None,
                    timeout_ms: None,
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
            )
            .unwrap();

        let second_err = state
            .jobs
            .start_for_caller(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "printf blocked".into(),
                    cwd: None,
                    timeout_ms: Some(1000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
            )
            .unwrap_err();
        assert!(second_err.to_string().contains("active job limit reached"));

        lease.session().cancel();
        let _ = lease.session().wait_for_eof(Some(Duration::from_secs(2)));
        drop(lease);

        let recovered = state
            .jobs
            .start_for_caller(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "printf ok".into(),
                    cwd: None,
                    timeout_ms: Some(1000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
            )
            .unwrap();
        let waited = state
            .jobs
            .wait_for_caller(
                JobWaitRequest {
                    job_id: recovered.job_id,
                    wait_timeout_ms: Some(2000),
                    stdout_since_seq: None,
                    stderr_since_seq: None,
                    max_bytes: None,
                },
                "caller-a",
            )
            .unwrap();
        assert_eq!(waited.output.stdout, "ok");
    }

    #[test]
    fn shutdown_and_drop_cancel_active_jobs() {
        let state = test_state();
        let started = state
            .jobs
            .start_for_caller(
                &state,
                ExecStartRequest {
                    target: Some("local".into()),
                    command: "sleep 10".into(),
                    cwd: None,
                    timeout_ms: Some(30_000),
                    max_output_bytes: None,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
            )
            .unwrap();
        let session = state
            .jobs
            .get_for_caller(&started.job_id, "caller-a")
            .unwrap();
        assert!(!session.status_snapshot().eof);

        state.jobs.shutdown();
        assert!(session.wait_for_eof(Some(Duration::from_secs(2))));
        assert_eq!(session.state(), "cancelled");
    }
}
