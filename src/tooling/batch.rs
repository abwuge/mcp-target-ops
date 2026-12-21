use crate::{
    core::{
        error::{Error, Result},
        policy,
        state::AppState,
        target::ResolvedTarget,
    },
    tooling::{
        command_session::CommandSession,
        exec::{ExecBatchCommandDetails, ExecBatchItemResponse, ExecBatchMode, ExecBatchRequest},
        job::{ExecStartRequest, JobRegistry},
    },
};
use serde_json::{json, Value};
use std::{
    collections::{HashMap, VecDeque},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Condvar, Mutex, MutexGuard,
    },
    thread,
    time::{Duration, Instant},
};

static GROUP_COUNTER: AtomicU64 = AtomicU64::new(1);
const MAX_PARALLEL_BATCH_CONCURRENCY: usize = 4;

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

struct BatchProgress {
    results: Vec<Option<ExecBatchItemResponse>>,
    active: HashMap<usize, Arc<CommandSession>>,
    done: bool,
    finished_elapsed_ms: Option<u64>,
}

struct BatchExecution<'a> {
    jobs: &'a JobRegistry,
    state: &'a AppState,
    target: &'a str,
    default_cwd: Option<&'a str>,
    secrets: &'a std::collections::BTreeMap<String, crate::core::secret::SecretRef>,
    default_timeout: Option<u64>,
    default_output: Option<usize>,
}

pub struct BatchGroup {
    pub caller: String,
    pub target: ResolvedTarget,
    pub mode: ExecBatchMode,
    started: Instant,
    cancelled: AtomicBool,
    state: Mutex<BatchProgress>,
    changed: Condvar,
}

impl BatchGroup {
    fn new(caller: String, target: ResolvedTarget, mode: ExecBatchMode, count: usize) -> Self {
        Self {
            caller,
            target,
            mode,
            started: Instant::now(),
            cancelled: AtomicBool::new(false),
            state: Mutex::new(BatchProgress {
                results: vec![None; count],
                active: HashMap::new(),
                done: false,
                finished_elapsed_ms: None,
            }),
            changed: Condvar::new(),
        }
    }

    fn finish_one(&self, index: usize, result: ExecBatchItemResponse) {
        let mut state = lock_recover(&self.state);
        state.results[index] = Some(result);
        state.active.remove(&index);
        self.changed.notify_all();
    }

    fn execute(
        &self,
        context: &BatchExecution<'_>,
        index: usize,
        command: ExecBatchCommandDetails,
    ) -> bool {
        if self.cancelled.load(Ordering::Acquire) {
            return false;
        }
        let started = Instant::now();
        let request = ExecStartRequest {
            target: Some(context.target.to_string()),
            command: command.command,
            cwd: command
                .cwd
                .or_else(|| context.default_cwd.map(str::to_string)),
            timeout_ms: command.timeout_ms.or(context.default_timeout),
            max_output_bytes: command.max_output_bytes.or(context.default_output),
            secret_env: context.secrets.clone(),
        };
        let outcome = match context.jobs.create_batch_session(context.state, &request) {
            Ok(lease) => {
                let session = Arc::clone(lease.session());
                {
                    let mut guard = lock_recover(&self.state);
                    guard.active.insert(index, Arc::clone(&session));
                }
                if self.cancelled.load(Ordering::Acquire) {
                    session.cancel();
                }
                let output = session.wait();
                let status = session.status_snapshot();
                drop(lease);
                let success = output.exit_code == Some(0) && !output.timed_out && !status.cancelled;
                ExecBatchItemResponse {
                    index,
                    exit_code: output.exit_code,
                    stdout: String::from_utf8_lossy(&output.stdout).to_string(),
                    stderr: String::from_utf8_lossy(&output.stderr).to_string(),
                    stdout_truncated: output.stdout_truncated,
                    stderr_truncated: output.stderr_truncated,
                    timed_out: output.timed_out,
                    error: None,
                    elapsed_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                    success,
                }
            }
            Err(error) => ExecBatchItemResponse {
                index,
                exit_code: None,
                stdout: String::new(),
                stderr: String::new(),
                stdout_truncated: false,
                stderr_truncated: false,
                timed_out: false,
                error: Some(error.to_string()),
                elapsed_ms: started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64,
                success: false,
            },
        };
        let success = outcome.success;
        self.finish_one(index, outcome);
        success
    }

    fn run(
        self: &Arc<Self>,
        state: Arc<AppState>,
        request: ExecBatchRequest,
        default_timeout: Option<u64>,
        default_output: Option<usize>,
    ) {
        let target = self.target.target.to_string();
        let default_cwd = request.cwd;
        let secrets = request.secret_env;
        let context = BatchExecution {
            jobs: &state.jobs,
            state: &state,
            target: &target,
            default_cwd: default_cwd.as_deref(),
            secrets: &secrets,
            default_timeout,
            default_output,
        };
        if matches!(self.mode, ExecBatchMode::Parallel) {
            let total = request.commands.len();
            let worker_count = total
                .min(MAX_PARALLEL_BATCH_CONCURRENCY)
                .min(state.config.runtime.max_retained_jobs.max(1))
                .max(1);
            let queue = Mutex::new(
                request
                    .commands
                    .into_iter()
                    .enumerate()
                    .map(|(index, cmd)| (index, cmd.into_details()))
                    .collect::<VecDeque<_>>(),
            );
            thread::scope(|scope| {
                for _ in 0..worker_count {
                    let group = Arc::clone(self);
                    let context = &context;
                    let queue = &queue;
                    scope.spawn(move || loop {
                        if group.cancelled.load(Ordering::Acquire) {
                            break;
                        }
                        let next = { lock_recover(queue).pop_front() };
                        let Some((index, command)) = next else {
                            break;
                        };
                        group.execute(context, index, command);
                    });
                }
            });
        } else {
            for (index, command) in request.commands.into_iter().enumerate() {
                if self.cancelled.load(Ordering::Acquire) {
                    break;
                }
                let success = self.execute(&context, index, command.into_details());
                if !success && request.stop_on_error {
                    break;
                }
            }
        }
        {
            let mut progress = lock_recover(&self.state);
            progress.done = true;
            progress.finished_elapsed_ms =
                Some(self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64);
        }
        self.changed.notify_all();
    }

    pub fn wait(&self, duration: Duration) -> bool {
        let guard = lock_recover(&self.state);
        let (guard, _) = self
            .changed
            .wait_timeout_while(guard, duration, |p| !p.done)
            .unwrap_or_else(|err| err.into_inner());
        guard.done
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        let sessions: Vec<_> = lock_recover(&self.state).active.values().cloned().collect();
        for session in sessions {
            session.cancel();
        }
        self.changed.notify_all();
    }

    pub fn report(&self, id: &str, include_output: bool, max_bytes: usize) -> Value {
        let guard = lock_recover(&self.state);
        // A batch may have 32 children, each with a large capture. Bound the
        // aggregate returned bytes, not only individual subprocess buffers.
        let mut remaining_bytes = max_bytes;
        let results: Vec<Value> = guard
            .results
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                if let Some(item) = item {
                    let mut result = serde_json::to_value(item).unwrap_or_else(|_| json!({}));
                    if let Some(object) = result.as_object_mut() {
                        if include_output {
                            for (stream, truncated_flag) in [
                                ("stdout", "stdout_truncated"),
                                ("stderr", "stderr_truncated"),
                            ] {
                                let Some(original) = object.get(stream).and_then(Value::as_str)
                                else {
                                    continue;
                                };
                                let mut length = original.len().min(remaining_bytes);
                                while !original.is_char_boundary(length) {
                                    length -= 1;
                                }
                                let cut = length < original.len();
                                let selected = original[..length].to_owned();
                                remaining_bytes -= length;
                                object.insert(stream.to_string(), json!(selected));
                                if cut {
                                    object.insert(truncated_flag.to_string(), json!(true));
                                }
                            }
                        } else {
                            object.remove("stdout");
                            object.remove("stderr");
                        }
                    }
                    return Some(result);
                }
                guard.active.get(&index).map(|session| {
                    let status = session.status_snapshot();
                    let delta = session.output_since(0, 0, remaining_bytes.max(1));
                    let mut value = json!({
                        "index": index, "status": "running",
                        "elapsed_ms": status.elapsed_ms,
                        "stdout_next_seq": delta.stdout_next_seq,
                        "stderr_next_seq": delta.stderr_next_seq
                    });
                    if include_output {
                        // Read as bytes, so no UTF-8 boundary can make the
                        // aggregate output larger than the requested budget.
                        let take_stdout = delta.stdout.len().min(remaining_bytes);
                        let stdout =
                            String::from_utf8_lossy(&delta.stdout[..take_stdout]).to_string();
                        remaining_bytes -= take_stdout;
                        let take_stderr = delta.stderr.len().min(remaining_bytes);
                        let stderr =
                            String::from_utf8_lossy(&delta.stderr[..take_stderr]).to_string();
                        remaining_bytes -= take_stderr;
                        value["stdout"] = json!(stdout);
                        value["stderr"] = json!(stderr);
                        value["stdout_truncated"] =
                            json!(delta.stdout_truncated || take_stdout < delta.stdout.len());
                        value["stderr_truncated"] =
                            json!(delta.stderr_truncated || take_stderr < delta.stderr.len());
                    }
                    value
                })
            })
            .collect();
        let completed_count = guard.results.iter().filter(|x| x.is_some()).count();
        let succeeded = guard.results.iter().flatten().filter(|x| x.success).count();
        let failed = completed_count - succeeded;
        let timed_out = guard
            .results
            .iter()
            .flatten()
            .filter(|x| x.timed_out)
            .count();
        let cancelled = self.cancelled.load(Ordering::Acquire);
        let status = if !guard.done {
            "running"
        } else if cancelled {
            "cancelled"
        } else if timed_out > 0 {
            "timed_out"
        } else if failed > 0 {
            "failed"
        } else {
            "completed"
        };
        json!({
            "job_id": id,
            "resolved_target":self.target,
            "kind":"batch",
            "target": self.target.target.to_string(),
            "mode":self.mode,
            "status":status,
            "done":guard.done,
            "cancel_requested":cancelled,
            "requested_count": guard.results.len(),
            "executed_count":completed_count,
            "completed_count":completed_count,
            "succeeded":succeeded,
            "failed":failed,
            "timed_out":timed_out,
            "stopped_early":guard.done && completed_count < guard.results.len(),
            "elapsed_ms":guard.finished_elapsed_ms.unwrap_or_else(||self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64),
            "results":results,
        })
    }
}

pub struct BatchRegistry {
    entries: Mutex<HashMap<String, Arc<BatchGroup>>>,
}

impl Drop for BatchRegistry {
    fn drop(&mut self) {
        let groups: Vec<Arc<BatchGroup>> = lock_recover(&self.entries).values().cloned().collect();
        for group in groups {
            group.cancel();
        }
    }
}

impl BatchRegistry {
    pub fn new() -> Self {
        Self {
            entries: Mutex::new(HashMap::new()),
        }
    }

    pub fn launch(
        &self,
        state: Arc<AppState>,
        req: ExecBatchRequest,
        caller: &str,
        timeout: Option<u64>,
        max_output: Option<usize>,
    ) -> Result<(String, Arc<BatchGroup>)> {
        if req.commands.is_empty() || req.commands.len() > 32 {
            return Err(Error::Tool("exec accepts 1 to 32 batch commands".into()));
        }
        if req.stop_on_error && matches!(req.mode, ExecBatchMode::Parallel) {
            return Err(Error::Tool("stop_on_error requires sequential mode".into()));
        }
        let (target, source) = state.resolve_target(req.target.as_deref())?;
        policy::check_exec(&target, state.get_target_config(&target)?)?;
        let resolved = state.resolved_target_value(target, source);
        let id = format!("batch_{}", GROUP_COUNTER.fetch_add(1, Ordering::Relaxed));
        let group = Arc::new(BatchGroup::new(
            caller.to_string(),
            resolved,
            req.mode,
            req.commands.len(),
        ));
        {
            let mut entries = lock_recover(&self.entries);
            let per_caller_limit = state.config.runtime.max_retained_jobs.max(1);
            let mut caller_count = entries
                .values()
                .filter(|existing| existing.caller == caller)
                .count();
            while caller_count >= per_caller_limit {
                // Evict only the oldest completed group belonging to this caller so
                // separate callers cannot evict each other's retained results.
                let oldest = entries
                    .iter()
                    .filter(|(_, existing)| {
                        existing.caller == caller && lock_recover(&existing.state).done
                    })
                    .min_by_key(|(_, existing)| existing.started)
                    .map(|(existing_id, _)| existing_id.clone());
                if let Some(oldest) = oldest {
                    entries.remove(&oldest);
                    caller_count = caller_count.saturating_sub(1);
                } else {
                    break;
                }
            }
            if caller_count >= per_caller_limit {
                return Err(Error::Tool(
                    "batch job limit reached; finish existing jobs".into(),
                ));
            }
            entries.insert(id.clone(), Arc::clone(&group));
        }
        let runner = Arc::clone(&group);
        thread::spawn(move || runner.run(state, req, timeout, max_output));
        Ok((id, group))
    }

    pub fn get(&self, id: &str, caller: &str) -> Result<Option<Arc<BatchGroup>>> {
        let entries = lock_recover(&self.entries);
        let Some(group) = entries.get(id) else {
            return Ok(None);
        };
        if group.caller != caller {
            return Err(Error::Tool(format!("job {id} not found")));
        }
        Ok(Some(Arc::clone(group)))
    }

    pub fn ids_for_caller(&self, caller: &str) -> Vec<String> {
        lock_recover(&self.entries)
            .iter()
            .filter(|(_, group)| group.caller == caller)
            .map(|(id, _)| id.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        core::config::{Config, TargetConfig},
        tooling::{
            command_api,
            exec::{ExecBatchCommand, ExecBatchCommandDetails},
        },
    };
    use std::collections::BTreeMap;
    use tempfile::tempdir;

    fn batch_test_state(max_retained_jobs: usize, default_timeout_ms: u64) -> Arc<AppState> {
        let temp = tempdir().unwrap();
        let path = temp.keep();
        let mut config = Config::default();
        config.runtime.max_retained_jobs = max_retained_jobs;
        if let Some(TargetConfig::Local(local)) = config.targets.get_mut("local") {
            local.enabled = true;
            local.policy.allow_exec = true;
            local.policy.default_timeout_ms = default_timeout_ms;
        }
        config.server.default_target = Some("local".to_string());
        config.server.oauth_state_file = None;
        config.server.runtime_dir = path.join("runtime");
        config.activity.enabled = false;
        Arc::new(AppState::new(config).unwrap())
    }

    #[test]
    fn batch_propagates_top_level_cwd_without_overriding_per_command_cwd() {
        let state = batch_test_state(8, 5_000);
        let dir_a = tempdir().unwrap();
        let dir_b = tempdir().unwrap();

        let resp = command_api::execute(
            Arc::clone(&state),
            json!({
                "target": "local",
                "cwd": dir_a.path().display().to_string(),
                "commands": [
                    "pwd -P",
                    {
                        "command": "pwd -P",
                        "cwd": dir_b.path().display().to_string()
                    }
                ],
                "yield_time_ms": 5000
            }),
            "caller-a",
            None,
        )
        .unwrap();

        assert_eq!(resp["status"], "completed");
        let expected_a = std::fs::canonicalize(dir_a.path()).unwrap();
        let expected_b = std::fs::canonicalize(dir_b.path()).unwrap();
        assert_eq!(
            resp["results"][0]["stdout"].as_str().unwrap().trim(),
            expected_a.display().to_string()
        );
        assert_eq!(
            resp["results"][1]["stdout"].as_str().unwrap().trim(),
            expected_b.display().to_string()
        );
    }

    #[test]
    fn batch_registry_isolates_quota_and_eviction_per_caller() {
        let state = batch_test_state(2, 5_000);

        let (a1, g_a1) = state
            .batches
            .launch(
                Arc::clone(&state),
                ExecBatchRequest {
                    target: Some("local".into()),
                    cwd: None,
                    commands: vec![ExecBatchCommand::Shell("printf a1".into())],
                    mode: ExecBatchMode::Sequential,
                    stop_on_error: false,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
                None,
                None,
            )
            .unwrap();
        assert!(g_a1.wait(Duration::from_secs(3)));

        // Caller B launches more batches than `max_retained_jobs`; it must only
        // evict caller B's own completed batches and never evict caller A's.
        for i in 0..3 {
            let (_, group) = state
                .batches
                .launch(
                    Arc::clone(&state),
                    ExecBatchRequest {
                        target: Some("local".into()),
                        cwd: None,
                        commands: vec![ExecBatchCommand::Shell(format!("printf b{i}"))],
                        mode: ExecBatchMode::Sequential,
                        stop_on_error: false,
                        secret_env: BTreeMap::new(),
                    },
                    "caller-b",
                    None,
                    None,
                )
                .unwrap();
            assert!(group.wait(Duration::from_secs(3)));
        }

        assert!(state.batches.get(&a1, "caller-a").unwrap().is_some());
        assert_eq!(state.batches.ids_for_caller("caller-a").len(), 1);
        assert_eq!(state.batches.ids_for_caller("caller-b").len(), 2);
    }

    #[test]
    fn parallel_batch_bounds_concurrency() {
        let state = batch_test_state(16, 5_000);
        let dir = tempdir().unwrap();
        let active_dir = dir.path().join("active");
        let max_file = dir.path().join("max.log");
        std::fs::create_dir_all(&active_dir).unwrap();

        let commands: Vec<ExecBatchCommand> = (0..8)
            .map(|i| {
                ExecBatchCommand::Detailed(ExecBatchCommandDetails {
                    command: format!(
                        "touch '{}/p{i}'; ls '{}' | wc -l >> '{}'; sleep 0.12; rm -f '{}/p{i}'",
                        active_dir.display(),
                        active_dir.display(),
                        max_file.display(),
                        active_dir.display()
                    ),
                    cwd: None,
                    timeout_ms: Some(5_000),
                    max_output_bytes: None,
                })
            })
            .collect();

        let (_, group) = state
            .batches
            .launch(
                Arc::clone(&state),
                ExecBatchRequest {
                    target: Some("local".into()),
                    cwd: None,
                    commands,
                    mode: ExecBatchMode::Parallel,
                    stop_on_error: false,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
                None,
                None,
            )
            .unwrap();
        assert!(group.wait(Duration::from_secs(10)));
        let report = group.report("batch", true, 64 * 1024);
        assert_eq!(report["status"], "completed");

        let counts: Vec<usize> = std::fs::read_to_string(&max_file)
            .unwrap()
            .lines()
            .filter_map(|line| line.trim().parse::<usize>().ok())
            .collect();
        let observed_max = counts.into_iter().max().unwrap_or(0);
        assert!(
            observed_max <= MAX_PARALLEL_BATCH_CONCURRENCY,
            "expected bounded parallel concurrency <= {}, observed {}",
            MAX_PARALLEL_BATCH_CONCURRENCY,
            observed_max
        );
    }

    #[test]
    fn batch_subcommand_falls_back_to_target_default_timeout_when_omitted() {
        let state = batch_test_state(4, 80);
        let (_, group) = state
            .batches
            .launch(
                Arc::clone(&state),
                ExecBatchRequest {
                    target: Some("local".into()),
                    cwd: None,
                    commands: vec![ExecBatchCommand::Shell("sleep 2".into())],
                    mode: ExecBatchMode::Sequential,
                    stop_on_error: false,
                    secret_env: BTreeMap::new(),
                },
                "caller-a",
                None,
                None,
            )
            .unwrap();
        assert!(group.wait(Duration::from_secs(3)));
        let report = group.report("batch", true, 64 * 1024);
        assert_eq!(report["status"], "timed_out");
        assert_eq!(report["timed_out"], 1);
    }
}
