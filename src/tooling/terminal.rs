use crate::{
    core::{
        config::{RuntimeConfig, TargetConfig},
        error::{Error, Result},
        policy,
        state::AppState,
        target::{ResolvedTarget, TargetId},
    },
    tooling::stream::RingBuffer,
    transport::ssh,
};
use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    io::{Read, Write},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

static TERMINAL_COUNTER: AtomicU64 = AtomicU64::new(1);
const CHILD_REAP_TIMEOUT: Duration = Duration::from_millis(500);
const CHILD_REAP_POLL_INTERVAL: Duration = Duration::from_millis(10);
const MIN_TERMINAL_ROWS: u16 = 1;
const MAX_TERMINAL_ROWS: u16 = 500;
const MIN_TERMINAL_COLS: u16 = 1;
const MAX_TERMINAL_COLS: u16 = 500;
const MAX_TERMINAL_INPUT_BYTES: usize = 64 * 1024;

fn validate_terminal_dimensions(rows: u16, cols: u16) -> Result<()> {
    if !(MIN_TERMINAL_ROWS..=MAX_TERMINAL_ROWS).contains(&rows) {
        return Err(Error::Tool(format!(
            "terminal rows must be between {MIN_TERMINAL_ROWS} and {MAX_TERMINAL_ROWS}"
        )));
    }
    if !(MIN_TERMINAL_COLS..=MAX_TERMINAL_COLS).contains(&cols) {
        return Err(Error::Tool(format!(
            "terminal cols must be between {MIN_TERMINAL_COLS} and {MAX_TERMINAL_COLS}"
        )));
    }
    Ok(())
}

fn validate_shell_arg(shell: &str) -> Result<()> {
    if shell.trim().is_empty() || shell.contains('\0') {
        return Err(Error::Tool(
            "terminal shell must not be empty or contain NUL".to_string(),
        ));
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
pub struct TerminalOpenRequest {
    #[serde(default)]
    pub target: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub shell: Option<String>,
    #[serde(default)]
    pub rows: Option<u16>,
    #[serde(default)]
    pub cols: Option<u16>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TerminalOpenResponse {
    pub resolved_target: ResolvedTarget,
    pub terminal_id: String,
    pub rows: u16,
    pub cols: u16,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TerminalSendRequest {
    pub terminal_id: String,
    #[serde(default)]
    pub input: Option<String>,
    #[serde(default)]
    pub rows: Option<u16>,
    #[serde(default)]
    pub cols: Option<u16>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TerminalSendResponse {
    pub terminal_id: String,
    pub bytes_written: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TerminalReadRequest {
    pub terminal_id: String,
    #[serde(default)]
    pub since_seq: Option<u64>,
    #[serde(default)]
    pub max_bytes: Option<usize>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TerminalReadResponse {
    pub terminal_id: String,
    pub target: String,
    pub from_seq: u64,
    pub next_seq: u64,
    pub output: String,
    pub truncated: bool,
    pub eof: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TerminalCloseRequest {
    pub terminal_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct TerminalCloseResponse {
    pub terminal_id: String,
    pub closed: bool,
}

pub struct TerminalRegistry {
    sessions: Mutex<HashMap<String, Arc<TerminalSession>>>,
    default_buffer_bytes: usize,
    default_rows: u16,
    default_cols: u16,
    default_read_max_bytes: usize,
    max_read_bytes: usize,
    max_sessions: usize,
}

pub struct TerminalSession {
    caller_key: String,
    order: u64,
    target: TargetId,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    child: Mutex<Option<Box<dyn Child + Send>>>,
    buffer: Arc<RingBuffer>,
    eof: Arc<AtomicBool>,
}

impl TerminalSession {
    fn is_eof(&self) -> bool {
        self.eof.load(Ordering::Acquire)
    }

    fn shutdown(&self, kill_if_running: bool) {
        let _ = self.writer.lock().unwrap().take();
        let _ = self.master.lock().unwrap().take();
        let child = self.child.lock().unwrap().take();
        if let Some(child) = child {
            reap_child(child, kill_if_running);
        }
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        if let Ok(writer) = self.writer.get_mut() {
            let _ = writer.take();
        }
        if let Ok(master) = self.master.get_mut() {
            let _ = master.take();
        }
        if let Some(child) = self.child.get_mut().ok().and_then(Option::take) {
            reap_child(child, true);
        }
    }
}

fn reap_child(mut child: Box<dyn Child + Send>, kill_if_running: bool) {
    if matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
        return;
    }
    if kill_if_running {
        let _ = child.kill();
    }
    let deadline = Instant::now() + CHILD_REAP_TIMEOUT;
    while Instant::now() < deadline {
        match child.try_wait() {
            Ok(Some(_)) | Err(_) => return,
            Ok(None) => thread::sleep(CHILD_REAP_POLL_INTERVAL),
        }
    }
    if !kill_if_running {
        let _ = child.kill();
        let kill_deadline = Instant::now() + CHILD_REAP_TIMEOUT;
        while Instant::now() < kill_deadline {
            match child.try_wait() {
                Ok(Some(_)) | Err(_) => return,
                Ok(None) => thread::sleep(CHILD_REAP_POLL_INTERVAL),
            }
        }
    }
    // Avoid blocking caller threads forever if a child is stuck in kernel wait,
    // while still reaping it once the OS completes teardown.
    let _ = thread::Builder::new()
        .name("terminal-reaper".to_string())
        .spawn(move || {
            let _ = child.wait();
        });
}

impl TerminalRegistry {
    pub fn new(default_buffer_bytes: usize, runtime: &RuntimeConfig) -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            default_buffer_bytes,
            default_rows: runtime.terminal_default_rows,
            default_cols: runtime.terminal_default_cols,
            default_read_max_bytes: runtime.stream_default_max_bytes,
            max_read_bytes: runtime.stream_max_bytes,
            max_sessions: runtime.max_retained_jobs.max(1),
        }
    }

    #[cfg(test)]
    pub fn open(&self, state: &AppState, req: TerminalOpenRequest) -> Result<TerminalOpenResponse> {
        self.open_for_caller(state, req, "direct")
    }

    pub fn open_for_caller(
        &self,
        state: &AppState,
        req: TerminalOpenRequest,
        caller_key: &str,
    ) -> Result<TerminalOpenResponse> {
        let (target, source) = state.resolve_target(req.target.as_deref())?;
        let config = state.get_target_config(&target)?;
        policy::check_terminal(&target, config)?;

        if let Some(cwd) = req.cwd.as_deref() {
            policy::check_path(&target, config, cwd)?;
        }

        let rows = req.rows.unwrap_or(self.default_rows);
        let cols = req.cols.unwrap_or(self.default_cols);
        validate_terminal_dimensions(rows, cols)?;

        let (evicted, has_capacity) = {
            let mut sessions = self.sessions.lock().unwrap();
            let evicted = Self::evict_exited_locked(&mut sessions, self.max_sessions);
            (evicted, sessions.len() < self.max_sessions)
        };
        for old in evicted {
            old.shutdown(false);
        }
        if !has_capacity {
            return Err(Error::Terminal(format!(
                "terminal session limit ({}) reached; close existing terminals",
                self.max_sessions
            )));
        }

        let (program, args, cwd) = match (target.clone(), config) {
            (TargetId::Local, TargetConfig::Local(local)) => {
                if let Some(explicit_shell) = req.shell.as_deref().or(local.shell.as_deref()) {
                    validate_shell_arg(explicit_shell)?;
                }
                let shell = req
                    .shell
                    .clone()
                    .or_else(|| local.shell.clone())
                    .or_else(|| std::env::var("SHELL").ok())
                    .unwrap_or_else(|| "sh".to_string());
                (shell, Vec::new(), req.cwd.clone())
            }
            (TargetId::Ssh(name), TargetConfig::Ssh(ssh_config)) => {
                let timeout =
                    Duration::from_millis(policy::target_policy(config).default_timeout_ms);
                let (program, args) = ssh::terminal_program_and_args(
                    &state.ssh_sessions,
                    &name,
                    ssh_config,
                    req.cwd.as_deref(),
                    req.shell.as_deref(),
                    timeout,
                )?;
                (program, args, None)
            }
            _ => {
                return Err(Error::Target(format!(
                    "target {target} has mismatched config"
                )))
            }
        };

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .map_err(|err| Error::Terminal(err.to_string()))?;

        let mut cmd = CommandBuilder::new(program);
        for arg in args {
            cmd.arg(arg);
        }
        if let Some(cwd) = cwd {
            cmd.cwd(cwd);
        }

        let child = pair
            .slave
            .spawn_command(cmd)
            .map_err(|err| Error::Terminal(err.to_string()))?;
        drop(pair.slave);

        let mut reader = match pair.master.try_clone_reader() {
            Ok(reader) => reader,
            Err(err) => {
                reap_child(child, true);
                return Err(Error::Terminal(err.to_string()));
            }
        };
        let writer = match pair.master.take_writer() {
            Ok(writer) => writer,
            Err(err) => {
                reap_child(child, true);
                return Err(Error::Terminal(err.to_string()));
            }
        };

        let order = TERMINAL_COUNTER.fetch_add(1, Ordering::Relaxed);
        let id = format!("term_{order}");
        let buffer = Arc::new(RingBuffer::new(self.default_buffer_bytes));
        let eof = Arc::new(AtomicBool::new(false));
        let reader_buffer = Arc::clone(&buffer);
        let reader_eof = Arc::clone(&eof);

        thread::spawn(move || {
            let mut scratch = [0_u8; 8192];
            loop {
                match reader.read(&mut scratch) {
                    Ok(0) => {
                        reader_eof.store(true, Ordering::Release);
                        break;
                    }
                    Ok(n) => reader_buffer.push(&scratch[..n]),
                    Err(_) => {
                        reader_eof.store(true, Ordering::Release);
                        break;
                    }
                }
            }
        });

        let session = Arc::new(TerminalSession {
            caller_key: caller_key.to_string(),
            order,
            target: target.clone(),
            writer: Mutex::new(Some(writer)),
            master: Mutex::new(Some(pair.master)),
            child: Mutex::new(Some(child)),
            buffer,
            eof,
        });

        let (evicted, inserted) = {
            let mut sessions = self.sessions.lock().unwrap();
            let evicted = Self::evict_exited_locked(&mut sessions, self.max_sessions);
            if sessions.len() < self.max_sessions {
                sessions.insert(id.clone(), Arc::clone(&session));
                (evicted, true)
            } else {
                (evicted, false)
            }
        };
        for old in evicted {
            old.shutdown(false);
        }
        if !inserted {
            session.shutdown(true);
            return Err(Error::Terminal(format!(
                "terminal session limit ({}) reached; close existing terminals",
                self.max_sessions
            )));
        }

        Ok(TerminalOpenResponse {
            resolved_target: state.resolved_target_value(target, source),
            terminal_id: id,
            rows,
            cols,
        })
    }

    #[cfg(test)]
    pub fn send(&self, req: TerminalSendRequest) -> Result<TerminalSendResponse> {
        self.send_for_caller(req, "direct")
    }

    pub fn send_for_caller(
        &self,
        req: TerminalSendRequest,
        caller_key: &str,
    ) -> Result<TerminalSendResponse> {
        let session = self.get_for_caller(&req.terminal_id, caller_key)?;
        match (req.rows, req.cols) {
            (Some(rows), Some(cols)) => {
                validate_terminal_dimensions(rows, cols)?;
                session
                    .master
                    .lock()
                    .unwrap()
                    .as_mut()
                    .ok_or_else(|| {
                        Error::Terminal(format!("terminal {} not found", req.terminal_id))
                    })?
                    .resize(PtySize {
                        rows,
                        cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    })
                    .map_err(|err| Error::Terminal(err.to_string()))?;
            }
            (None, None) => {}
            _ => {
                return Err(Error::Tool(
                    "rows and cols must be supplied together".into(),
                ))
            }
        }
        let written = match req.input {
            Some(input) => {
                if input.len() > MAX_TERMINAL_INPUT_BYTES {
                    return Err(Error::Tool(format!(
                        "terminal input exceeds maximum size of {MAX_TERMINAL_INPUT_BYTES} bytes"
                    )));
                }
                let mut writer = session.writer.lock().unwrap();
                let writer = writer.as_mut().ok_or_else(|| {
                    Error::Terminal(format!("terminal {} not found", req.terminal_id))
                })?;
                writer.write_all(input.as_bytes())?;
                writer.flush()?;
                input.len()
            }
            None if req.rows.is_some() => 0,
            None => return Err(Error::Tool("provide input or rows and cols".into())),
        };
        Ok(TerminalSendResponse {
            terminal_id: req.terminal_id,
            bytes_written: written,
        })
    }

    pub fn read_for_caller(
        &self,
        req: TerminalReadRequest,
        caller_key: &str,
    ) -> Result<TerminalReadResponse> {
        let session = self.get_for_caller(&req.terminal_id, caller_key)?;
        let from_seq = req.since_seq.unwrap_or(0);
        let (output, next_seq, truncated) = session.buffer.read_since(
            from_seq,
            req.max_bytes
                .unwrap_or(self.default_read_max_bytes)
                .clamp(1, self.max_read_bytes),
        );
        let eof = session.is_eof();
        Ok(TerminalReadResponse {
            terminal_id: req.terminal_id,
            target: session.target.to_string(),
            from_seq,
            next_seq,
            output: String::from_utf8_lossy(&output).to_string(),
            truncated,
            eof,
        })
    }

    #[cfg(test)]
    pub fn close(&self, req: TerminalCloseRequest) -> Result<TerminalCloseResponse> {
        self.close_for_caller(req, "direct")
    }

    pub fn close_for_caller(
        &self,
        req: TerminalCloseRequest,
        caller_key: &str,
    ) -> Result<TerminalCloseResponse> {
        let session = {
            let mut sessions = self.sessions.lock().unwrap();
            let Some(existing) = sessions.get(&req.terminal_id) else {
                return Err(Error::Terminal(format!(
                    "terminal {} not found",
                    req.terminal_id
                )));
            };
            if existing.caller_key != caller_key {
                return Err(Error::Terminal(format!(
                    "terminal {} not found",
                    req.terminal_id
                )));
            }
            sessions.remove(&req.terminal_id)
        };
        if let Some(session) = session {
            session.shutdown(true);
        }
        Ok(TerminalCloseResponse {
            terminal_id: req.terminal_id,
            closed: true,
        })
    }

    pub fn ids_for_caller(&self, caller_key: &str) -> Vec<String> {
        let mut ids = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, session)| session.caller_key == caller_key)
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        ids.sort();
        ids
    }

    #[cfg(test)]
    fn child_pid(&self, id: &str) -> Option<u32> {
        let session = self.sessions.lock().unwrap().get(id).cloned()?;
        let pid = session
            .child
            .lock()
            .unwrap()
            .as_ref()
            .and_then(|child| child.process_id());
        pid
    }

    fn evict_exited_locked(
        sessions: &mut HashMap<String, Arc<TerminalSession>>,
        max_sessions: usize,
    ) -> Vec<Arc<TerminalSession>> {
        let mut evicted = Vec::new();
        while sessions.len() >= max_sessions {
            let Some(oldest_id) = sessions
                .iter()
                .filter(|(_, session)| session.is_eof())
                .min_by_key(|(_, session)| session.order)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            if let Some(session) = sessions.remove(&oldest_id) {
                evicted.push(session);
            }
        }
        evicted
    }

    fn get_for_caller(&self, id: &str, caller_key: &str) -> Result<Arc<TerminalSession>> {
        let sessions = self.sessions.lock().unwrap();
        let session = sessions
            .get(id)
            .ok_or_else(|| Error::Terminal(format!("terminal {id} not found")))?;
        if session.caller_key != caller_key {
            return Err(Error::Terminal(format!("terminal {id} not found")));
        }
        Ok(Arc::clone(session))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::config::{Config, LocalTargetConfig, PolicyConfig, TargetConfig};

    #[cfg(unix)]
    fn terminal_test_state(max_retained_jobs: usize) -> AppState {
        let mut config = Config::default();
        config.runtime.max_retained_jobs = max_retained_jobs;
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
        AppState::new(config).unwrap()
    }

    #[cfg(unix)]
    fn open_local_req() -> TerminalOpenRequest {
        TerminalOpenRequest {
            target: Some("local".to_string()),
            cwd: Some("/tmp".to_string()),
            shell: Some("sh".to_string()),
            rows: Some(20),
            cols: Some(80),
        }
    }

    #[cfg(unix)]
    fn wait_until_eof(state: &AppState, terminal_id: &str, caller_key: &str) {
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut seq = 0;
        while Instant::now() < deadline {
            let read = state
                .terminals
                .read_for_caller(
                    TerminalReadRequest {
                        terminal_id: terminal_id.to_string(),
                        since_seq: Some(seq),
                        max_bytes: None,
                    },
                    caller_key,
                )
                .unwrap();
            seq = read.next_seq;
            if read.eof {
                return;
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!("terminal {terminal_id} did not reach eof in time");
    }

    #[cfg(unix)]
    fn assert_pid_reaped(pid: u32) {
        let result = unsafe { libc::kill(pid as libc::pid_t, 0) };
        assert_eq!(result, -1, "pid {pid} should be reaped, not alive/zombie");
        assert_eq!(
            std::io::Error::last_os_error().raw_os_error(),
            Some(libc::ESRCH),
            "pid {pid} should report ESRCH after reaping"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resizes_live_local_pty() {
        let state = terminal_test_state(8);
        let opened = state.terminals.open(&state, open_local_req()).unwrap();
        let resized = state
            .terminals
            .send(TerminalSendRequest {
                terminal_id: opened.terminal_id.clone(),
                input: None,
                rows: Some(40),
                cols: Some(120),
            })
            .unwrap();
        assert_eq!(resized.bytes_written, 0);
        assert!(state
            .terminals
            .send(TerminalSendRequest {
                terminal_id: opened.terminal_id.clone(),
                input: None,
                rows: Some(40),
                cols: None,
            })
            .is_err());
        state
            .terminals
            .close(TerminalCloseRequest {
                terminal_id: opened.terminal_id,
            })
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn isolates_terminal_sessions_by_caller() {
        let state = terminal_test_state(8);
        let term_a = state
            .terminals
            .open_for_caller(&state, open_local_req(), "caller-a")
            .unwrap();
        let term_b = state
            .terminals
            .open_for_caller(&state, open_local_req(), "caller-b")
            .unwrap();

        assert_eq!(
            state.terminals.ids_for_caller("caller-a"),
            vec![term_a.terminal_id.clone()]
        );
        assert_eq!(
            state.terminals.ids_for_caller("caller-b"),
            vec![term_b.terminal_id.clone()]
        );
        assert!(state.terminals.ids_for_caller("caller-c").is_empty());

        let expected = format!("terminal {} not found", term_a.terminal_id);
        let send_err = state
            .terminals
            .send_for_caller(
                TerminalSendRequest {
                    terminal_id: term_a.terminal_id.clone(),
                    input: Some("echo nope\n".to_string()),
                    rows: None,
                    cols: None,
                },
                "caller-b",
            )
            .unwrap_err();
        assert!(send_err.to_string().contains(&expected));

        let read_err = state
            .terminals
            .read_for_caller(
                TerminalReadRequest {
                    terminal_id: term_a.terminal_id.clone(),
                    since_seq: None,
                    max_bytes: None,
                },
                "caller-b",
            )
            .unwrap_err();
        assert!(read_err.to_string().contains(&expected));

        let close_err = state
            .terminals
            .close_for_caller(
                TerminalCloseRequest {
                    terminal_id: term_a.terminal_id.clone(),
                },
                "caller-b",
            )
            .unwrap_err();
        assert!(close_err.to_string().contains(&expected));

        let missing_err = state
            .terminals
            .close_for_caller(
                TerminalCloseRequest {
                    terminal_id: "term_missing".to_string(),
                },
                "caller-b",
            )
            .unwrap_err();
        assert!(missing_err
            .to_string()
            .contains("terminal term_missing not found"));

        // Owner still has full access after rejected cross-caller attempts.
        state
            .terminals
            .close_for_caller(
                TerminalCloseRequest {
                    terminal_id: term_a.terminal_id,
                },
                "caller-a",
            )
            .unwrap();
        state
            .terminals
            .close_for_caller(
                TerminalCloseRequest {
                    terminal_id: term_b.terminal_id,
                },
                "caller-b",
            )
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn enforces_session_limit_evicts_exited_and_reaps_children() {
        let state = terminal_test_state(2);
        let first = state
            .terminals
            .open_for_caller(&state, open_local_req(), "caller-a")
            .unwrap();
        let second = state
            .terminals
            .open_for_caller(&state, open_local_req(), "caller-a")
            .unwrap();
        let first_pid = state
            .terminals
            .child_pid(&first.terminal_id)
            .expect("first terminal pid");
        let second_pid = state
            .terminals
            .child_pid(&second.terminal_id)
            .expect("second terminal pid");

        // Opening a third terminal while both are still running must fail.
        let limit_err = state
            .terminals
            .open_for_caller(&state, open_local_req(), "caller-a")
            .unwrap_err();
        assert!(limit_err.to_string().contains("terminal session limit"));

        // Exit the first terminal and wait for EOF so it becomes eligible for eviction.
        state
            .terminals
            .send_for_caller(
                TerminalSendRequest {
                    terminal_id: first.terminal_id.clone(),
                    input: Some("exit 0\n".to_string()),
                    rows: None,
                    cols: None,
                },
                "caller-a",
            )
            .unwrap();
        wait_until_eof(&state, &first.terminal_id, "caller-a");

        // Opening a third terminal should evict and reap the exited first terminal.
        let third = state
            .terminals
            .open_for_caller(&state, open_local_req(), "caller-a")
            .unwrap();
        let third_pid = state
            .terminals
            .child_pid(&third.terminal_id)
            .expect("third terminal pid");

        assert_pid_reaped(first_pid);
        assert!(state
            .terminals
            .read_for_caller(
                TerminalReadRequest {
                    terminal_id: first.terminal_id,
                    since_seq: None,
                    max_bytes: None,
                },
                "caller-a",
            )
            .is_err());

        // Closing live terminals must also reap their children with no zombies left behind.
        state
            .terminals
            .close_for_caller(
                TerminalCloseRequest {
                    terminal_id: second.terminal_id,
                },
                "caller-a",
            )
            .unwrap();
        assert_pid_reaped(second_pid);

        state
            .terminals
            .close_for_caller(
                TerminalCloseRequest {
                    terminal_id: third.terminal_id,
                },
                "caller-a",
            )
            .unwrap();
        assert_pid_reaped(third_pid);
    }

    #[cfg(unix)]
    #[test]
    fn rejects_invalid_cwd_dimensions_and_oversized_input() {
        let state = terminal_test_state(4);

        // NUL in cwd rejected
        let mut nul_req = open_local_req();
        nul_req.cwd = Some("/tmp/\0bad".to_string());
        assert!(state.terminals.open(&state, nul_req).is_err());

        // cwd outside allowed_roots rejected
        let mut escape_req = open_local_req();
        escape_req.cwd = Some("/etc".to_string());
        assert!(state.terminals.open(&state, escape_req).is_err());

        // Zero or oversized rows/cols rejected on open
        for (rows, cols) in [
            (0, 80),
            (24, 0),
            (MAX_TERMINAL_ROWS + 1, 80),
            (24, MAX_TERMINAL_COLS + 1),
        ] {
            let mut bad_dim = open_local_req();
            bad_dim.rows = Some(rows);
            bad_dim.cols = Some(cols);
            assert!(state.terminals.open(&state, bad_dim).is_err());
        }

        // Open a valid terminal and test resize bounds & input byte limit
        let opened = state.terminals.open(&state, open_local_req()).unwrap();
        assert!(state
            .terminals
            .send(TerminalSendRequest {
                terminal_id: opened.terminal_id.clone(),
                input: None,
                rows: Some(0),
                cols: Some(80),
            })
            .is_err());
        assert!(state
            .terminals
            .send(TerminalSendRequest {
                terminal_id: opened.terminal_id.clone(),
                input: None,
                rows: Some(24),
                cols: Some(MAX_TERMINAL_COLS + 1),
            })
            .is_err());
        assert!(state
            .terminals
            .send(TerminalSendRequest {
                terminal_id: opened.terminal_id.clone(),
                input: Some("a".repeat(MAX_TERMINAL_INPUT_BYTES + 1)),
                rows: None,
                cols: None,
            })
            .is_err());

        state
            .terminals
            .close(TerminalCloseRequest {
                terminal_id: opened.terminal_id,
            })
            .unwrap();
    }
}
