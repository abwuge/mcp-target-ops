use super::{base_args, client_args, destination};
use crate::{
    core::{
        config::SshTargetConfig,
        error::{Error, Result},
        util::shell_quote,
    },
    tooling::exec::RawExecOutput,
};
use rand::{rngs::OsRng, RngCore};
use std::{
    collections::{hash_map::DefaultHasher, HashMap},
    fs,
    hash::{Hash, Hasher},
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        mpsc::{self, Receiver},
        Arc, Mutex, MutexGuard,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tempfile::{Builder, TempDir};

const CONTROL_CHECK_TIMEOUT_CAP: Duration = Duration::from_secs(5);
const DEFAULT_MAX_SCRIPT_STDOUT_BYTES: usize = 32 * 1024 * 1024;
const DEFAULT_MAX_SCRIPT_STDERR_BYTES: usize = 4 * 1024 * 1024;
const READER_CHANNEL_CAPACITY: usize = 64;
const MARKER_OVERHEAD_BYTES: usize = 512;

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

pub struct SshSessionRegistry {
    sessions: Mutex<HashMap<String, Arc<SshSession>>>,
    masters: Mutex<HashMap<String, SshControlMaster>>,
    session_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    master_locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
    control_dir: TempDir,
}

impl SshSessionRegistry {
    pub fn new() -> Result<Self> {
        let control_dir = Builder::new().prefix("mcp-target-ops-ssh-").tempdir()?;
        Ok(Self {
            sessions: Mutex::new(HashMap::new()),
            masters: Mutex::new(HashMap::new()),
            session_locks: Mutex::new(HashMap::new()),
            master_locks: Mutex::new(HashMap::new()),
            control_dir,
        })
    }

    pub fn ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = lock_recover(&self.sessions).keys().cloned().collect();
        ids.sort();
        ids
    }

    pub fn master_ids(&self) -> Vec<String> {
        let mut ids: Vec<_> = lock_recover(&self.masters).keys().cloned().collect();
        ids.sort();
        ids
    }

    fn session_lock(&self, target_name: &str) -> Arc<Mutex<()>> {
        let mut locks = lock_recover(&self.session_locks);
        Arc::clone(
            locks
                .entry(target_name.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    fn master_lock(&self, target_name: &str) -> Arc<Mutex<()>> {
        let mut locks = lock_recover(&self.master_locks);
        Arc::clone(
            locks
                .entry(target_name.to_string())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }

    pub(super) fn ensure_control_master(
        &self,
        target_name: &str,
        ssh: &SshTargetConfig,
        timeout: Duration,
    ) -> Result<Option<PathBuf>> {
        if !ssh.control_master {
            return Ok(None);
        }

        // Acquire only the per-target master lock so slow handshakes on one host
        // never block unrelated targets from using the registry.
        let target_lock = self.master_lock(target_name);
        let _target_guard = lock_recover(&target_lock);

        let existing = { lock_recover(&self.masters).get(target_name).cloned() };
        if let Some(master) = existing {
            if master.control_path.exists() {
                let probe_timeout = timeout.min(CONTROL_CHECK_TIMEOUT_CAP);
                let alive =
                    control_operation(&master.ssh, &master.control_path, "check", probe_timeout)
                        .is_ok_and(|out| !out.timed_out && out.exit_code == Some(0));
                if alive {
                    return Ok(Some(master.control_path));
                }
            }
            let _ = fs::remove_file(&master.control_path);
            lock_recover(&self.masters).remove(target_name);
        }

        let control_path = self.control_path_for(target_name);
        let _ = fs::remove_file(&control_path);
        start_control_master(target_name, ssh, &control_path, timeout)?;
        lock_recover(&self.masters).insert(
            target_name.to_string(),
            SshControlMaster {
                control_path: control_path.clone(),
                ssh: ssh.clone(),
            },
        );
        Ok(Some(control_path))
    }

    fn control_path_for(&self, target_name: &str) -> PathBuf {
        let mut hasher = DefaultHasher::new();
        target_name.hash(&mut hasher);
        self.control_dir
            .path()
            .join(format!("{:016x}.sock", hasher.finish()))
    }

    fn get_or_start(
        &self,
        target_name: &str,
        ssh: &SshTargetConfig,
        timeout: Duration,
    ) -> Result<Arc<SshSession>> {
        if let Some(session) = lock_recover(&self.sessions).get(target_name).cloned() {
            if !session.is_closed() {
                return Ok(session);
            }
        }

        // Per-target session lock avoids Head-of-Line Blocking across different targets
        // while still serializing worker creation for the same target.
        let target_lock = self.session_lock(target_name);
        let _target_guard = lock_recover(&target_lock);

        if let Some(session) = lock_recover(&self.sessions).get(target_name).cloned() {
            if !session.is_closed() {
                return Ok(session);
            }
        }

        let control_path = self.ensure_control_master(target_name, ssh, timeout)?;
        let session = Arc::new(SshSession::start(ssh, control_path.as_deref())?);
        lock_recover(&self.sessions).insert(target_name.to_string(), Arc::clone(&session));
        Ok(session)
    }

    pub(super) fn run_script(
        &self,
        target_name: &str,
        ssh: &SshTargetConfig,
        script: &str,
        script_args: &[&str],
        timeout: Duration,
    ) -> Result<RawExecOutput> {
        let session = self.get_or_start(target_name, ssh, timeout)?;
        let output = session.run_script(script, script_args, timeout);
        if matches!(&output, Ok(raw) if raw.timed_out) || output.is_err() || session.is_closed() {
            let mut sessions = lock_recover(&self.sessions);
            if sessions
                .get(target_name)
                .is_some_and(|current| Arc::ptr_eq(current, &session))
            {
                sessions.remove(target_name);
            }
        }
        output
    }

    pub(super) fn disconnect(&self, target_name: &str, timeout: Duration) -> Result<RawExecOutput> {
        let session_lock = self.session_lock(target_name);
        let _session_guard = lock_recover(&session_lock);
        let master_lock = self.master_lock(target_name);
        let _master_guard = lock_recover(&master_lock);

        let session = lock_recover(&self.sessions).remove(target_name);
        let mut output = match session {
            Some(session) => session.shutdown(timeout)?,
            None => RawExecOutput {
                exit_code: Some(0),
                stdout: b"persistent ssh worker was not running\n".to_vec(),
                stderr: Vec::new(),
                timed_out: false,
            },
        };

        if let Some(master) = lock_recover(&self.masters).remove(target_name) {
            let master_output = stop_control_master(&master, timeout)?;
            output.stdout.extend_from_slice(&master_output.stdout);
            output.stderr.extend_from_slice(&master_output.stderr);
            output.timed_out |= master_output.timed_out;
            if master_output.exit_code != Some(0) {
                output.exit_code = master_output.exit_code;
            }
        }

        Ok(output)
    }
}

impl Drop for SshSessionRegistry {
    fn drop(&mut self) {
        if let Ok(sessions) = self.sessions.get_mut() {
            sessions.clear();
        }
        if let Ok(masters) = self.masters.get_mut() {
            for (_, master) in masters.drain() {
                let _ = stop_control_master(&master, Duration::from_millis(500));
            }
        }
    }
}

#[derive(Clone)]
struct SshControlMaster {
    control_path: PathBuf,
    ssh: SshTargetConfig,
}

struct SshSession {
    state: Mutex<SshSessionState>,
}

struct SshSessionState {
    child: Child,
    stdin: ChildStdin,
    stdout_rx: Option<Receiver<Vec<u8>>>,
    stderr_rx: Option<Receiver<Vec<u8>>>,
    stdout_reader: Option<JoinHandle<()>>,
    stderr_reader: Option<JoinHandle<()>>,
    marker_prefix: String,
    next_command_id: u64,
    closed: bool,
}

impl SshSessionState {
    fn drain_and_join_readers(
        &mut self,
        stdout_buffer: &mut Vec<u8>,
        stderr_buffer: &mut Vec<u8>,
        max_stdout: usize,
        max_stderr: usize,
    ) {
        // Drain channels concurrently while waiting for reader threads to finish after
        // process exit so bounded channels cannot block readers and tail stderr is preserved.
        loop {
            let mut progressed = false;
            if let Some(rx) = &self.stdout_rx {
                progressed |= drain_channel_bounded(rx, stdout_buffer, max_stdout);
            }
            if let Some(rx) = &self.stderr_rx {
                progressed |= drain_channel_bounded(rx, stderr_buffer, max_stderr);
            }
            let stdout_done = self
                .stdout_reader
                .as_ref()
                .is_none_or(|handle| handle.is_finished());
            let stderr_done = self
                .stderr_reader
                .as_ref()
                .is_none_or(|handle| handle.is_finished());
            if stdout_done && stderr_done {
                break;
            }
            if !progressed {
                thread::sleep(Duration::from_millis(5));
            }
        }
        if let Some(handle) = self.stdout_reader.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_reader.take() {
            let _ = handle.join();
        }
        if let Some(rx) = &self.stdout_rx {
            let _ = drain_channel_bounded(rx, stdout_buffer, max_stdout);
        }
        if let Some(rx) = &self.stderr_rx {
            let _ = drain_channel_bounded(rx, stderr_buffer, max_stderr);
        }
    }

    fn kill_and_close(&mut self) {
        self.closed = true;
        let _ = self.child.kill();
        let _ = self.child.wait();
        // Drop receivers first so reader threads blocked on sync_channel::send unblock immediately.
        self.stdout_rx.take();
        self.stderr_rx.take();
        if let Some(handle) = self.stdout_reader.take() {
            let _ = handle.join();
        }
        if let Some(handle) = self.stderr_reader.take() {
            let _ = handle.join();
        }
    }
}

impl SshSession {
    fn start(ssh: &SshTargetConfig, control_path: Option<&Path>) -> Result<Self> {
        let mut args = client_args(ssh, control_path);
        args.push("-T".to_string());
        args.push("--".to_string());
        args.push(destination(ssh));
        args.push("sh".to_string());

        let mut command = Command::new("ssh");
        command.args(args);
        Self::start_command(command)
    }

    fn start_command(mut command: Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::Tool("failed to open ssh worker stdin".to_string()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Tool("failed to open ssh worker stdout".to_string()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| Error::Tool("failed to open ssh worker stderr".to_string()))?;

        let (stdout_tx, stdout_rx) = mpsc::sync_channel(READER_CHANNEL_CAPACITY);
        let (stderr_tx, stderr_rx) = mpsc::sync_channel(READER_CHANNEL_CAPACITY);
        let stdout_reader = spawn_reader(stdout, stdout_tx);
        let stderr_reader = spawn_reader(stderr, stderr_tx);

        Ok(Self {
            state: Mutex::new(SshSessionState {
                child,
                stdin,
                stdout_rx: Some(stdout_rx),
                stderr_rx: Some(stderr_rx),
                stdout_reader: Some(stdout_reader),
                stderr_reader: Some(stderr_reader),
                marker_prefix: marker_prefix(),
                next_command_id: 0,
                closed: false,
            }),
        })
    }

    fn is_closed(&self) -> bool {
        lock_recover(&self.state).closed
    }

    fn run_script(
        &self,
        script: &str,
        script_args: &[&str],
        timeout: Duration,
    ) -> Result<RawExecOutput> {
        self.run_script_with_limits(
            script,
            script_args,
            timeout,
            DEFAULT_MAX_SCRIPT_STDOUT_BYTES,
            DEFAULT_MAX_SCRIPT_STDERR_BYTES,
        )
    }

    fn run_script_with_limits(
        &self,
        script: &str,
        script_args: &[&str],
        timeout: Duration,
        max_stdout_bytes: usize,
        max_stderr_bytes: usize,
    ) -> Result<RawExecOutput> {
        let mut state = lock_recover(&self.state);
        if state.closed {
            return Err(Error::Tool("persistent ssh worker is closed".to_string()));
        }

        let command_id = state.next_command_id;
        state.next_command_id += 1;

        let marker_id = format!("{}_{}", state.marker_prefix, command_id);
        let stdout_prefix = format!("__MCP_TARGET_OPS_{marker_id}_STDOUT_END_");
        let stdout_suffix = b"__\n";
        let stderr_marker = format!("__MCP_TARGET_OPS_{marker_id}_STDERR_END__\n");
        let wrapper = build_wrapper(script, script_args, &stdout_prefix, &stderr_marker);

        if let Err(err) = state.stdin.write_all(wrapper.as_bytes()) {
            state.kill_and_close();
            return Err(Error::Io(err));
        }
        if let Err(err) = state.stdin.flush() {
            state.kill_and_close();
            return Err(Error::Io(err));
        }

        let deadline = Instant::now() + timeout;
        let stdout_prefix = stdout_prefix.into_bytes();
        let stderr_marker = stderr_marker.into_bytes();
        let stdout_buf_cap = max_stdout_bytes.saturating_add(MARKER_OVERHEAD_BYTES);
        let stderr_buf_cap = max_stderr_bytes.saturating_add(MARKER_OVERHEAD_BYTES);
        let mut stdout_buffer = Vec::new();
        let mut stderr_buffer = Vec::new();
        let mut stdout: Option<Vec<u8>> = None;
        let mut stderr: Option<Vec<u8>> = None;
        let mut exit_code = None;
        let mut timed_out = false;

        loop {
            if let Some(rx) = &state.stdout_rx {
                let _ = drain_channel_checked(rx, &mut stdout_buffer, stdout_buf_cap);
            }
            if let Some(rx) = &state.stderr_rx {
                let _ = drain_channel_checked(rx, &mut stderr_buffer, stderr_buf_cap);
            }

            if stdout_buffer.len() > stdout_buf_cap {
                state.kill_and_close();
                return Err(Error::Tool(format!(
                    "persistent ssh stdout exceeded maximum allowed size ({max_stdout_bytes} bytes)"
                )));
            }
            if stderr_buffer.len() > stderr_buf_cap {
                state.kill_and_close();
                return Err(Error::Tool(format!(
                    "persistent ssh stderr exceeded maximum allowed size ({max_stderr_bytes} bytes)"
                )));
            }

            if stdout.is_none() {
                match take_stdout_until_marker(&mut stdout_buffer, &stdout_prefix, stdout_suffix) {
                    Ok(Some((code, bytes))) => {
                        if bytes.len() > max_stdout_bytes {
                            state.kill_and_close();
                            return Err(Error::Tool(format!(
                                "persistent ssh stdout exceeded maximum allowed size ({max_stdout_bytes} bytes)"
                            )));
                        }
                        exit_code = Some(code);
                        stdout = Some(bytes);
                    }
                    Ok(None) => {}
                    Err(err) => {
                        state.kill_and_close();
                        return Err(err);
                    }
                }
            }
            if stderr.is_none() {
                if let Some(bytes) = take_until_marker(&mut stderr_buffer, &stderr_marker) {
                    if bytes.len() > max_stderr_bytes {
                        state.kill_and_close();
                        return Err(Error::Tool(format!(
                            "persistent ssh stderr exceeded maximum allowed size ({max_stderr_bytes} bytes)"
                        )));
                    }
                    stderr = Some(bytes);
                }
            }

            if stdout.is_some() && stderr.is_some() {
                // If unexpected trailing bytes remain after the end markers (e.g. background
                // noise polluting the persistent shell), retire this worker so the next call
                // cleanly rebuilds a fresh session.
                if let Some(rx) = &state.stdout_rx {
                    let _ = drain_channel_checked(rx, &mut stdout_buffer, stdout_buf_cap);
                }
                if let Some(rx) = &state.stderr_rx {
                    let _ = drain_channel_checked(rx, &mut stderr_buffer, stderr_buf_cap);
                }
                if !stdout_buffer.is_empty() || !stderr_buffer.is_empty() {
                    state.kill_and_close();
                }
                break;
            }

            if let Some(status) = state.child.try_wait()? {
                state.closed = true;
                state.drain_and_join_readers(
                    &mut stdout_buffer,
                    &mut stderr_buffer,
                    stdout_buf_cap,
                    stderr_buf_cap,
                );
                return Ok(RawExecOutput {
                    exit_code: status.code(),
                    stdout: stdout.unwrap_or(stdout_buffer),
                    stderr: stderr.unwrap_or(stderr_buffer),
                    timed_out: false,
                });
            }

            if Instant::now() >= deadline {
                timed_out = true;
                state.closed = true;
                let _ = state.child.kill();
                let status = state.child.wait()?;
                exit_code = status.code();
                state.drain_and_join_readers(
                    &mut stdout_buffer,
                    &mut stderr_buffer,
                    stdout_buf_cap,
                    stderr_buf_cap,
                );
                break;
            }

            thread::sleep(Duration::from_millis(10));
        }

        Ok(RawExecOutput {
            exit_code,
            stdout: stdout.unwrap_or(stdout_buffer),
            stderr: stderr.unwrap_or(stderr_buffer),
            timed_out,
        })
    }

    fn shutdown(&self, timeout: Duration) -> Result<RawExecOutput> {
        let mut state = lock_recover(&self.state);
        if state.closed {
            return Ok(RawExecOutput {
                exit_code: Some(0),
                stdout: b"persistent ssh worker was already closed\n".to_vec(),
                stderr: Vec::new(),
                timed_out: false,
            });
        }

        let _ = state.stdin.write_all(b"exit\n");
        let _ = state.stdin.flush();
        let started = Instant::now();
        let mut timed_out = false;
        let exit_code = loop {
            if let Some(status) = state.child.try_wait()? {
                break status.code();
            }
            if started.elapsed() >= timeout {
                timed_out = true;
                let _ = state.child.kill();
                break state.child.wait()?.code();
            }
            thread::sleep(Duration::from_millis(10));
        };
        state.closed = true;

        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        state.drain_and_join_readers(
            &mut stdout,
            &mut stderr,
            DEFAULT_MAX_SCRIPT_STDOUT_BYTES,
            DEFAULT_MAX_SCRIPT_STDERR_BYTES,
        );
        if stdout.is_empty() {
            stdout.extend_from_slice(b"persistent ssh worker disconnected\n");
        }

        Ok(RawExecOutput {
            exit_code,
            stdout,
            stderr,
            timed_out,
        })
    }
}

impl Drop for SshSession {
    fn drop(&mut self) {
        let Ok(state) = self.state.get_mut() else {
            return;
        };
        if state.closed {
            return;
        }

        let _ = state.stdin.write_all(b"exit\n");
        let _ = state.stdin.flush();
        let started = Instant::now();
        loop {
            match state.child.try_wait() {
                Ok(Some(_)) => break,
                Ok(None) if started.elapsed() < Duration::from_millis(200) => {
                    thread::sleep(Duration::from_millis(10));
                }
                _ => {
                    let _ = state.child.kill();
                    let _ = state.child.wait();
                    break;
                }
            }
        }
        state.closed = true;
        state.stdout_rx.take();
        state.stderr_rx.take();
        if let Some(handle) = state.stdout_reader.take() {
            let _ = handle.join();
        }
        if let Some(handle) = state.stderr_reader.take() {
            let _ = handle.join();
        }
    }
}

fn build_control_master_start_args(ssh: &SshTargetConfig, control_path: &Path) -> Vec<String> {
    let mut args = vec![
        "-M".to_string(),
        "-N".to_string(),
        "-f".to_string(),
        "-T".to_string(),
        "-S".to_string(),
        control_path.display().to_string(),
        "-o".to_string(),
        format!("ControlPersist={}", ssh.control_persist_secs),
    ];
    args.extend(base_args(ssh));
    args.push("--".to_string());
    args.push(destination(ssh));
    args
}

fn start_control_master(
    target_name: &str,
    ssh: &SshTargetConfig,
    control_path: &Path,
    timeout: Duration,
) -> Result<()> {
    let args = build_control_master_start_args(ssh, control_path);

    let output = run_ssh_management_command(args, timeout)?;
    if output.timed_out {
        return Err(Error::Tool(format!(
            "timed out while starting shared SSH control master for ssh:{target_name}"
        )));
    }
    if output.exit_code != Some(0) {
        return Err(Error::Tool(format!(
            "failed to start shared SSH control master for ssh:{target_name}: {}",
            diagnostic_text(&output)
        )));
    }

    let check = control_operation(ssh, control_path, "check", timeout)?;
    if check.exit_code != Some(0) {
        let _ = fs::remove_file(control_path);
        return Err(Error::Tool(format!(
            "shared SSH control master for ssh:{target_name} did not become ready: {}",
            diagnostic_text(&check)
        )));
    }
    Ok(())
}

fn stop_control_master(master: &SshControlMaster, timeout: Duration) -> Result<RawExecOutput> {
    if !master.control_path.exists() {
        return Ok(RawExecOutput {
            exit_code: Some(0),
            stdout: b"shared SSH control master was not running\n".to_vec(),
            stderr: Vec::new(),
            timed_out: false,
        });
    }

    let output = control_operation(&master.ssh, &master.control_path, "exit", timeout)?;
    let _ = fs::remove_file(&master.control_path);
    Ok(output)
}

fn build_control_operation_args(
    ssh: &SshTargetConfig,
    control_path: &Path,
    operation: &str,
) -> Vec<String> {
    let mut args = vec![
        "-S".to_string(),
        control_path.display().to_string(),
        "-O".to_string(),
        operation.to_string(),
    ];
    args.extend(base_args(ssh));
    args.push("--".to_string());
    args.push(destination(ssh));
    args
}

fn control_operation(
    ssh: &SshTargetConfig,
    control_path: &Path,
    operation: &str,
    timeout: Duration,
) -> Result<RawExecOutput> {
    let args = build_control_operation_args(ssh, control_path, operation);
    run_ssh_management_command(args, timeout)
}

fn run_ssh_management_command(args: Vec<String>, timeout: Duration) -> Result<RawExecOutput> {
    let mut stdout_file = tempfile::tempfile()?;
    let mut stderr_file = tempfile::tempfile()?;
    let mut child = Command::new("ssh")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::from(stdout_file.try_clone()?))
        .stderr(Stdio::from(stderr_file.try_clone()?))
        .spawn()?;

    let started = Instant::now();
    let mut timed_out = false;
    let exit_code = loop {
        if let Some(status) = child.try_wait()? {
            break status.code();
        }
        if started.elapsed() >= timeout {
            timed_out = true;
            let _ = child.kill();
            break child.wait()?.code();
        }
        thread::sleep(Duration::from_millis(10));
    };

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    stdout_file.seek(SeekFrom::Start(0))?;
    stderr_file.seek(SeekFrom::Start(0))?;
    stdout_file.read_to_end(&mut stdout)?;
    stderr_file.read_to_end(&mut stderr)?;

    Ok(RawExecOutput {
        exit_code,
        stdout,
        stderr,
        timed_out,
    })
}

fn diagnostic_text(output: &RawExecOutput) -> String {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let text = if stderr.trim().is_empty() {
        stdout.trim()
    } else {
        stderr.trim()
    };
    if text.is_empty() {
        format!("ssh exited with {:?}", output.exit_code)
    } else {
        text.to_string()
    }
}

fn spawn_reader<R>(mut reader: R, tx: mpsc::SyncSender<Vec<u8>>) -> JoinHandle<()>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut scratch = [0_u8; 8192];
        loop {
            match reader.read(&mut scratch) {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(scratch[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    })
}

fn drain_channel_checked(rx: &Receiver<Vec<u8>>, buffer: &mut Vec<u8>, cap: usize) -> bool {
    let mut received = false;
    while let Ok(chunk) = rx.try_recv() {
        received = true;
        if buffer.len() <= cap {
            buffer.extend_from_slice(&chunk);
        }
    }
    received
}

fn drain_channel_bounded(rx: &Receiver<Vec<u8>>, buffer: &mut Vec<u8>, cap: usize) -> bool {
    let mut received = false;
    while let Ok(chunk) = rx.try_recv() {
        received = true;
        let remaining = cap.saturating_sub(buffer.len());
        if remaining > 0 {
            buffer.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
        }
    }
    received
}

fn build_wrapper(
    script: &str,
    script_args: &[&str],
    stdout_prefix: &str,
    stderr_marker: &str,
) -> String {
    let mut invocation = format!("sh -c {} sh", shell_quote(script));
    for arg in script_args {
        invocation.push(' ');
        invocation.push_str(&shell_quote(arg));
    }

    format!(
        "\n{invocation}\n__mcp_status=$?\nprintf '%s%s%s\\n' {} \"$__mcp_status\" __\nprintf '%s\\n' {} >&2\n",
        shell_quote(stdout_prefix),
        shell_quote(stderr_marker.trim_end())
    )
}

fn take_stdout_until_marker(
    buffer: &mut Vec<u8>,
    prefix: &[u8],
    suffix: &[u8],
) -> Result<Option<(i32, Vec<u8>)>> {
    let Some(start) = find_subsequence(buffer, prefix) else {
        return Ok(None);
    };
    let status_start = start + prefix.len();
    let Some(relative_end) = find_subsequence(&buffer[status_start..], suffix) else {
        return Ok(None);
    };
    let status_end = status_start + relative_end;
    let status_text = String::from_utf8_lossy(&buffer[status_start..status_end]);
    let exit_code = status_text.trim().parse::<i32>().map_err(|err| {
        Error::Tool(format!(
            "persistent ssh worker returned invalid exit marker {status_text:?}: {err}"
        ))
    })?;
    let output = buffer[..start].to_vec();
    buffer.drain(..status_end + suffix.len());
    Ok(Some((exit_code, output)))
}

fn take_until_marker(buffer: &mut Vec<u8>, marker: &[u8]) -> Option<Vec<u8>> {
    let start = find_subsequence(buffer, marker)?;
    let output = buffer[..start].to_vec();
    buffer.drain(..start + marker.len());
    Some(output)
}

fn find_subsequence(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() {
        return Some(0);
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn marker_prefix() -> String {
    let mut bytes = [0u8; 16];
    OsRng.fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::PolicyConfig;

    fn sample_ssh() -> SshTargetConfig {
        SshTargetConfig {
            enabled: true,
            host: "example.com".to_string(),
            user: Some("alice".to_string()),
            port: 22,
            identity_file: None,
            extra_args: Vec::new(),
            control_master: true,
            control_persist_secs: 60,
            shell: None,
            policy: PolicyConfig::default(),
        }
    }

    #[test]
    fn marker_prefix_is_cryptographically_random_128_bit_hex() {
        let a = marker_prefix();
        let b = marker_prefix();
        assert_eq!(a.len(), 32);
        assert_eq!(b.len(), 32);
        assert!(a.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(a, b);
    }

    #[test]
    fn control_args_always_insert_double_dash_before_destination() {
        let ssh = sample_ssh();
        let path = Path::new("/tmp/test.sock");
        let start_args = build_control_master_start_args(&ssh, path);
        let sep_start = start_args
            .iter()
            .position(|a| a == "--")
            .expect("missing -- in start args");
        assert_eq!(start_args[sep_start + 1], "alice@example.com");

        let check_args = build_control_operation_args(&ssh, path, "check");
        let sep_check = check_args
            .iter()
            .position(|a| a == "--")
            .expect("missing -- in control args");
        assert_eq!(check_args[sep_check + 1], "alice@example.com");
    }

    #[test]
    fn per_target_locks_do_not_block_unrelated_targets() {
        let registry = SshSessionRegistry::new().unwrap();
        let lock_a = registry.master_lock("target-a");
        let _guard_a = lock_recover(&lock_a);

        // Unrelated target B must be able to acquire its master lock and read maps freely.
        let lock_b = registry.master_lock("target-b");
        assert!(lock_b.try_lock().is_ok());
        assert!(registry.master_ids().is_empty());
        assert!(registry.ids().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn persistent_session_enforces_output_limits_and_drains_tail_stderr_on_exit() {
        // 1. Normal execution + output limit overflow closes the session for recycling.
        let session = SshSession::start_command(Command::new("/bin/sh")).unwrap();
        let ok = session
            .run_script_with_limits(
                "printf 'ok'; printf 'err' >&2",
                &[],
                Duration::from_secs(2),
                1024,
                1024,
            )
            .unwrap();
        assert_eq!(ok.exit_code, Some(0));
        assert_eq!(ok.stdout, b"ok");
        assert_eq!(ok.stderr, b"err");
        assert!(!session.is_closed());

        let overflow = session
            .run_script_with_limits(
                "dd if=/dev/zero bs=1024 count=4 2>/dev/null | tr '\\0' 'x'",
                &[],
                Duration::from_secs(2),
                256,
                1024,
            )
            .unwrap_err();
        assert!(overflow
            .to_string()
            .contains("exceeded maximum allowed size"));
        assert!(session.is_closed());

        // 2. When the worker shell exits mid-script, reader threads are drained so tail stderr is preserved.
        let session = SshSession::start_command(Command::new("/bin/sh")).unwrap();
        let exited = session
            .run_script(
                "printf 'tail-stderr-message\\n' >&2; kill -9 $PPID",
                &[],
                Duration::from_secs(2),
            )
            .unwrap();
        assert!(session.is_closed());
        assert!(
            String::from_utf8_lossy(&exited.stderr).contains("tail-stderr-message"),
            "expected drained tail stderr, got: {:?}",
            String::from_utf8_lossy(&exited.stderr)
        );
    }

    #[cfg(unix)]
    #[test]
    fn dead_control_socket_is_removed_before_rebuilding() {
        let registry = SshSessionRegistry::new().unwrap();
        let stale_path = registry.control_path_for("stale-host");
        fs::write(&stale_path, b"stale").unwrap();
        let mut ssh = sample_ssh();
        // Use an unreachable local port & short timeout so rebuild fails fast after pruning stale socket.
        ssh.host = "127.0.0.1".to_string();
        ssh.port = 1;
        ssh.extra_args = vec![
            "-o".to_string(),
            "BatchMode=yes".to_string(),
            "-o".to_string(),
            "ConnectTimeout=1".to_string(),
        ];
        lock_recover(&registry.masters).insert(
            "stale-host".to_string(),
            SshControlMaster {
                control_path: stale_path.clone(),
                ssh: ssh.clone(),
            },
        );

        let err = registry
            .ensure_control_master("stale-host", &ssh, Duration::from_secs(3))
            .unwrap_err();
        assert!(
            err.to_string().contains("control master") || err.to_string().contains("timed out"),
            "unexpected error: {err}"
        );
        assert!(
            !stale_path.exists(),
            "stale control socket should have been removed before rebuild"
        );
        assert!(!registry.master_ids().contains(&"stale-host".to_string()));
    }
}
