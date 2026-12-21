use crate::{
    core::{
        error::{Error, Result},
        target::TargetId,
    },
    tooling::stream::RingBuffer,
};
use std::{
    io::{Read, Write},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, MutexGuard,
    },
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

const MONITOR_POLL_INTERVAL: Duration = Duration::from_millis(20);
const POST_KILL_EOF_WAIT_CAP: Duration = Duration::from_secs(1);

fn lock_recover<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

pub struct CommandSession {
    pub target: TargetId,
    process: Arc<Mutex<ProcessState>>,
    stdout: Arc<RingBuffer>,
    stderr: Arc<RingBuffer>,
    stdout_capture: Arc<CaptureBuffer>,
    stderr_capture: Arc<CaptureBuffer>,
    stdout_eof: Arc<AtomicBool>,
    stderr_eof: Arc<AtomicBool>,
    status: Arc<Mutex<CommandStatus>>,
    cancel_requested: Arc<AtomicBool>,
    event: SessionEvent,
}

struct ProcessState {
    child: Option<Child>,
    #[cfg(unix)]
    pgid: Option<libc::pid_t>,
    reaped: bool,
}

impl ProcessState {
    fn new(child: Child) -> Self {
        #[cfg(unix)]
        let pgid = libc::pid_t::try_from(child.id()).ok();
        Self {
            child: Some(child),
            #[cfg(unix)]
            pgid,
            reaped: false,
        }
    }

    fn try_reap_locked(&mut self) -> std::io::Result<Option<ExitStatus>> {
        if self.reaped {
            return Ok(None);
        }
        let Some(child) = self.child.as_mut() else {
            self.reaped = true;
            return Ok(None);
        };
        match child.try_wait() {
            Ok(Some(exit)) => {
                self.reaped = true;
                self.child = None;
                Ok(Some(exit))
            }
            Ok(None) => Ok(None),
            Err(err) => {
                self.reaped = true;
                self.child = None;
                Err(err)
            }
        }
    }

    fn clear_process_group_if_done(&mut self, pipes_eof: bool) {
        if self.reaped && pipes_eof {
            #[cfg(unix)]
            {
                self.pgid = None;
            }
        }
    }

    fn clear_process_group(&mut self) {
        #[cfg(unix)]
        {
            self.pgid = None;
        }
    }

    /// Sends `SIGKILL` to the tracked process group while either the direct child
    /// has not yet been reaped or descendant processes still hold output pipes open.
    /// Once the direct child is reaped, `child.id()` is never read again.
    fn terminate_locked(&mut self, pipes_eof: bool) -> std::io::Result<bool> {
        if self.reaped && pipes_eof {
            self.clear_process_group();
            return Ok(false);
        }

        #[cfg(unix)]
        {
            if let Some(pgid) = self.pgid {
                // SAFETY: spawned commands are placed in a dedicated process group whose PGID
                // equals the initial child PID. `pgid` is cleared as soon as the process is
                // reaped and pipes reach EOF (or `kill` returns `ESRCH`), preventing signals
                // against reused PIDs/PGIDs.
                let result = unsafe { libc::kill(-pgid, libc::SIGKILL) };
                if result == 0 {
                    return Ok(true);
                }
                let error = std::io::Error::last_os_error();
                if error.raw_os_error() == Some(libc::ESRCH) {
                    if self.reaped {
                        self.pgid = None;
                        return Ok(false);
                    }
                    if let Some(child) = self.child.as_mut() {
                        if child.kill().is_ok() {
                            return Ok(true);
                        }
                    }
                    return Ok(false);
                }
                if !self.reaped {
                    if let Some(child) = self.child.as_mut() {
                        if child.kill().is_ok() {
                            return Ok(true);
                        }
                    }
                }
                return Err(error);
            }

            if !self.reaped {
                if let Some(child) = self.child.as_mut() {
                    child.kill()?;
                    return Ok(true);
                }
            }
            Ok(false)
        }

        #[cfg(not(unix))]
        {
            if !self.reaped {
                if let Some(child) = self.child.as_mut() {
                    child.kill()?;
                    return Ok(true);
                }
            }
            Ok(false)
        }
    }

    fn reap_blocking_locked(&mut self) -> Option<ExitStatus> {
        if self.reaped {
            return None;
        }
        let mut child = self.child.take()?;
        self.reaped = true;
        child.wait().ok()
    }
}

struct CommandStatus {
    started: Instant,
    finished: Option<Instant>,
    exit_code: Option<i32>,
    timed_out: bool,
}

type SessionEvent = Arc<(Mutex<u64>, Condvar)>;

struct CaptureBuffer {
    bytes: Mutex<Vec<u8>>,
    max_bytes: usize,
    truncated: AtomicBool,
}

impl CaptureBuffer {
    fn new(max_bytes: usize) -> Self {
        Self {
            bytes: Mutex::new(Vec::new()),
            max_bytes,
            truncated: AtomicBool::new(false),
        }
    }

    fn push(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut captured = lock_recover(&self.bytes);
        let remaining = self.max_bytes.saturating_sub(captured.len());
        if remaining > 0 {
            captured.extend_from_slice(&bytes[..remaining.min(bytes.len())]);
        }
        if bytes.len() > remaining {
            self.truncated.store(true, Ordering::Release);
        }
    }

    fn snapshot(&self) -> (Vec<u8>, bool) {
        (
            lock_recover(&self.bytes).clone(),
            self.truncated.load(Ordering::Acquire),
        )
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CommandStatusSnapshot {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub cancelled: bool,
    pub elapsed_ms: u64,
    #[allow(dead_code)]
    pub finished: bool,
    pub eof: bool,
}

#[derive(Debug)]
pub struct CommandSnapshot {
    pub exit_code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
    pub timed_out: bool,
}

#[derive(Debug)]
pub struct CommandOutputDelta {
    pub stdout_from_seq: u64,
    pub stdout_next_seq: u64,
    pub stdout: Vec<u8>,
    pub stdout_truncated: bool,
    pub stderr_from_seq: u64,
    pub stderr_next_seq: u64,
    pub stderr: Vec<u8>,
    pub stderr_truncated: bool,
    pub eof: bool,
}

impl CommandSession {
    pub fn spawn(
        command: Command,
        target: TargetId,
        max_output: usize,
        timeout: Option<Duration>,
    ) -> Result<Arc<Self>> {
        Self::spawn_with_stdin(command, target, max_output, timeout, None)
    }

    pub fn spawn_with_stdin(
        mut command: Command,
        target: TargetId,
        max_output: usize,
        timeout: Option<Duration>,
        stdin_payload: Option<Vec<u8>>,
    ) -> Result<Arc<Self>> {
        configure_process_group(&mut command);
        let stdin_cfg = if stdin_payload.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        };
        let mut child = command
            .stdin(stdin_cfg)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        if let Some(payload) = stdin_payload {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| Error::Tool("failed to open command stdin".to_string()))?;
            thread::spawn(move || {
                let _ = stdin.write_all(&payload);
                let _ = stdin.flush();
                drop(stdin);
            });
        }
        let stdout_pipe = child
            .stdout
            .take()
            .ok_or_else(|| Error::Tool("failed to open command stdout".to_string()))?;
        let stderr_pipe = child
            .stderr
            .take()
            .ok_or_else(|| Error::Tool("failed to open command stderr".to_string()))?;

        let max_output = max_output.max(1);
        let process = Arc::new(Mutex::new(ProcessState::new(child)));
        let stdout = Arc::new(RingBuffer::new(max_output));
        let stderr = Arc::new(RingBuffer::new(max_output));
        let stdout_capture = Arc::new(CaptureBuffer::new(max_output));
        let stderr_capture = Arc::new(CaptureBuffer::new(max_output));
        let stdout_eof = Arc::new(AtomicBool::new(false));
        let stderr_eof = Arc::new(AtomicBool::new(false));
        let event = Arc::new((Mutex::new(0), Condvar::new()));
        spawn_reader(
            stdout_pipe,
            Arc::clone(&stdout),
            Arc::clone(&stdout_capture),
            Arc::clone(&stdout_eof),
            Arc::clone(&event),
        );
        spawn_reader(
            stderr_pipe,
            Arc::clone(&stderr),
            Arc::clone(&stderr_capture),
            Arc::clone(&stderr_eof),
            Arc::clone(&event),
        );

        let status = Arc::new(Mutex::new(CommandStatus {
            started: Instant::now(),
            finished: None,
            exit_code: None,
            timed_out: false,
        }));
        let cancel_requested = Arc::new(AtomicBool::new(false));
        spawn_monitor(
            Arc::clone(&process),
            Arc::clone(&status),
            Arc::clone(&stdout_eof),
            Arc::clone(&stderr_eof),
            timeout,
            Arc::clone(&event),
        );

        Ok(Arc::new(Self {
            target,
            process,
            stdout,
            stderr,
            stdout_capture,
            stderr_capture,
            stdout_eof,
            stderr_eof,
            status,
            cancel_requested,
            event,
        }))
    }

    pub fn wait(&self) -> CommandSnapshot {
        self.wait_for_eof(None);
        self.snapshot()
    }

    pub fn wait_for_eof(&self, timeout: Option<Duration>) -> bool {
        let deadline = timeout.and_then(|duration| Instant::now().checked_add(duration));
        let (generation, event) = &*self.event;
        let mut observed = lock_recover(generation);
        loop {
            if self.status_snapshot().eof {
                return true;
            }
            let current = *observed;
            if let Some(deadline) = deadline {
                let now = Instant::now();
                if now >= deadline {
                    return false;
                }
                let remaining = deadline.saturating_duration_since(now);
                let (next, result) = event
                    .wait_timeout_while(observed, remaining, |generation| *generation == current)
                    .unwrap_or_else(|err| err.into_inner());
                observed = next;
                if result.timed_out() && *observed == current && !self.status_snapshot().eof {
                    return false;
                }
            } else {
                observed = event
                    .wait_while(observed, |generation| *generation == current)
                    .unwrap_or_else(|err| err.into_inner());
            }
        }
    }

    pub fn status_snapshot(&self) -> CommandStatusSnapshot {
        let status = lock_recover(&self.status);
        let pipes_eof =
            self.stdout_eof.load(Ordering::Acquire) && self.stderr_eof.load(Ordering::Acquire);
        let finished = status.finished.is_some();
        let eof = finished && pipes_eof;
        let end = if eof {
            status.finished.unwrap_or_else(Instant::now)
        } else {
            Instant::now()
        };
        CommandStatusSnapshot {
            exit_code: status.exit_code,
            timed_out: status.timed_out,
            cancelled: self.cancel_requested.load(Ordering::Acquire),
            elapsed_ms: end
                .saturating_duration_since(status.started)
                .as_millis()
                .min(u128::from(u64::MAX)) as u64,
            finished,
            eof,
        }
    }

    pub fn snapshot(&self) -> CommandSnapshot {
        let status = self.status_snapshot();
        let (stdout, stdout_truncated) = self.stdout_capture.snapshot();
        let (stderr, stderr_truncated) = self.stderr_capture.snapshot();
        CommandSnapshot {
            exit_code: status.exit_code,
            stdout,
            stderr,
            stdout_truncated,
            stderr_truncated,
            timed_out: status.timed_out,
        }
    }

    pub fn output_since(
        &self,
        stdout_since_seq: u64,
        stderr_since_seq: u64,
        max_bytes: usize,
    ) -> CommandOutputDelta {
        let (stdout, stdout_next_seq, stdout_truncated) =
            self.stdout.read_since(stdout_since_seq, max_bytes);
        let (stderr, stderr_next_seq, stderr_truncated) =
            self.stderr.read_since(stderr_since_seq, max_bytes);
        let eof = self.stdout_eof.load(Ordering::Acquire)
            && self.stderr_eof.load(Ordering::Acquire)
            && lock_recover(&self.status).finished.is_some();
        CommandOutputDelta {
            stdout_from_seq: stdout_since_seq,
            stdout_next_seq,
            stdout,
            stdout_truncated,
            stderr_from_seq: stderr_since_seq,
            stderr_next_seq,
            stderr,
            stderr_truncated,
            eof,
        }
    }

    pub fn cancel(&self) -> bool {
        let mut proc_state = lock_recover(&self.process);
        let pipes_eof =
            self.stdout_eof.load(Ordering::Acquire) && self.stderr_eof.load(Ordering::Acquire);
        if proc_state.reaped && pipes_eof {
            proc_state.clear_process_group();
            return false;
        }
        self.cancel_requested.store(true, Ordering::Release);
        let terminated = proc_state.terminate_locked(pipes_eof).unwrap_or(false);
        drop(proc_state);
        notify_event(&self.event);
        terminated
    }

    pub fn state(&self) -> &'static str {
        let status = self.status_snapshot();
        if !status.eof {
            "running"
        } else if status.timed_out {
            "timed_out"
        } else if status.cancelled {
            "cancelled"
        } else if status.exit_code == Some(0) {
            "completed"
        } else {
            "failed"
        }
    }
}

fn spawn_reader(
    mut reader: impl Read + Send + 'static,
    buffer: Arc<RingBuffer>,
    capture: Arc<CaptureBuffer>,
    eof: Arc<AtomicBool>,
    event: SessionEvent,
) {
    thread::spawn(move || {
        let mut scratch = [0_u8; 8192];
        loop {
            match reader.read(&mut scratch) {
                Ok(0) => break,
                Ok(n) => {
                    buffer.push(&scratch[..n]);
                    capture.push(&scratch[..n]);
                    notify_event(&event);
                }
                Err(_) => break,
            }
        }
        eof.store(true, Ordering::Release);
        notify_event(&event);
    });
}

fn pipes_are_eof(stdout_eof: &AtomicBool, stderr_eof: &AtomicBool) -> bool {
    stdout_eof.load(Ordering::Acquire) && stderr_eof.load(Ordering::Acquire)
}

fn spawn_monitor(
    process: Arc<Mutex<ProcessState>>,
    status: Arc<Mutex<CommandStatus>>,
    stdout_eof: Arc<AtomicBool>,
    stderr_eof: Arc<AtomicBool>,
    timeout: Option<Duration>,
    event: SessionEvent,
) {
    thread::spawn(move || {
        let mut direct_reaped = false;
        loop {
            if !direct_reaped {
                let maybe_status = {
                    let mut proc_state = lock_recover(&process);
                    proc_state.try_reap_locked()
                };
                match maybe_status {
                    Ok(Some(exit)) => {
                        direct_reaped = true;
                        {
                            let mut status = lock_recover(&status);
                            status.exit_code = exit.code();
                            status.finished = Some(Instant::now());
                        }
                        notify_event(&event);
                    }
                    Ok(None) => {}
                    Err(_) => {
                        direct_reaped = true;
                        {
                            let mut status = lock_recover(&status);
                            if status.finished.is_none() {
                                status.finished = Some(Instant::now());
                            }
                        }
                        notify_event(&event);
                    }
                }
            }

            let eof = pipes_are_eof(&stdout_eof, &stderr_eof);
            if direct_reaped && eof {
                {
                    let mut proc_state = lock_recover(&process);
                    proc_state.clear_process_group_if_done(true);
                }
                {
                    let mut status = lock_recover(&status);
                    if status.finished.is_none() {
                        status.finished = Some(Instant::now());
                    }
                }
                notify_event(&event);
                break;
            }

            let should_timeout =
                timeout.is_some_and(|limit| lock_recover(&status).started.elapsed() >= limit);
            if should_timeout {
                let reaped_exit = {
                    let mut proc_state = lock_recover(&process);
                    let _ = proc_state.terminate_locked(false);
                    proc_state.reap_blocking_locked()
                };
                {
                    let mut status = lock_recover(&status);
                    if status.exit_code.is_none() {
                        status.exit_code = reaped_exit.and_then(|exit| exit.code());
                    }
                    status.timed_out = true;
                    status.finished = Some(Instant::now());
                }
                notify_event(&event);

                let cleanup_deadline = Instant::now() + POST_KILL_EOF_WAIT_CAP;
                while !pipes_are_eof(&stdout_eof, &stderr_eof) && Instant::now() < cleanup_deadline
                {
                    let still_alive = {
                        let mut proc_state = lock_recover(&process);
                        proc_state.terminate_locked(false).unwrap_or(false)
                    };
                    if !still_alive {
                        break;
                    }
                    thread::sleep(MONITOR_POLL_INTERVAL);
                }
                {
                    let mut proc_state = lock_recover(&process);
                    proc_state.clear_process_group();
                }
                notify_event(&event);
                break;
            }

            thread::sleep(MONITOR_POLL_INTERVAL);
        }
    });
}

fn notify_event(event: &SessionEvent) {
    let (generation, condvar) = &**event;
    let mut generation = lock_recover(generation);
    *generation = generation.wrapping_add(1);
    condvar.notify_all();
}

fn configure_process_group(command: &mut Command) {
    #[cfg(unix)]
    {
        command.process_group(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn timeout_terminates_external_children_and_closes_pipes() {
        let mut command = Command::new("sh");
        command.arg("-lc").arg("sleep 1");
        let started = Instant::now();
        let session = CommandSession::spawn(
            command,
            TargetId::Local,
            1024,
            Some(Duration::from_millis(50)),
        )
        .unwrap();
        let snapshot = session.wait();
        assert!(snapshot.timed_out);
        assert!(session.status_snapshot().eof);
        assert!(started.elapsed() < Duration::from_millis(700));
    }

    #[cfg(unix)]
    #[test]
    fn timeout_cleans_up_background_descendant_holding_pipes_after_parent_exits() {
        let mut command = Command::new("sh");
        command.arg("-lc").arg("(sleep 5) & echo parent-done");
        let started = Instant::now();
        let session = CommandSession::spawn(
            command,
            TargetId::Local,
            1024,
            Some(Duration::from_millis(120)),
        )
        .unwrap();
        let snapshot = session.wait();
        assert!(snapshot.timed_out);
        assert!(session.status_snapshot().eof);
        assert_eq!(session.state(), "timed_out");
        assert!(String::from_utf8_lossy(&snapshot.stdout).contains("parent-done"));
        assert!(started.elapsed() < Duration::from_millis(1500));
    }

    #[cfg(unix)]
    #[test]
    fn cancel_terminates_background_descendant_holding_pipes_after_parent_exits() {
        let mut command = Command::new("sh");
        command.arg("-lc").arg("(sleep 5) & echo parent-done");
        let session = CommandSession::spawn(command, TargetId::Local, 1024, None).unwrap();

        let wait_started = Instant::now();
        while !session.status_snapshot().finished && wait_started.elapsed() < Duration::from_secs(2)
        {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(session.status_snapshot().finished);
        assert!(!session.status_snapshot().eof);
        assert_eq!(session.state(), "running");

        let cancelled = session.cancel();
        assert!(cancelled);
        assert!(session.wait_for_eof(Some(Duration::from_secs(2))));
        assert_eq!(session.state(), "cancelled");
        assert!(!session.cancel());
    }

    #[test]
    fn spawn_with_stdin_feeds_payload_and_closes_stdin() {
        let mut command = Command::new("sh");
        command.arg("-lc").arg("cat");
        let session = CommandSession::spawn_with_stdin(
            command,
            TargetId::Local,
            1024,
            Some(Duration::from_secs(2)),
            Some(b"secret-bootstrap\nline2".to_vec()),
        )
        .unwrap();
        let snapshot = session.wait();
        assert_eq!(snapshot.exit_code, Some(0));
        assert_eq!(snapshot.stdout, b"secret-bootstrap\nline2");
    }

    #[test]
    fn final_capture_preserves_prefix_when_stream_buffer_rolls() {
        let mut command = Command::new("sh");
        command.arg("-lc").arg("printf abcdef");
        let session = CommandSession::spawn(command, TargetId::Local, 4, None).unwrap();
        let snapshot = session.wait();
        assert_eq!(snapshot.stdout, b"abcd");
        assert!(snapshot.stdout_truncated);

        let delta = session.output_since(0, 0, 1024);
        assert_eq!(delta.stdout, b"cdef");
        assert!(delta.stdout_truncated);
    }

    #[test]
    fn reaped_and_eof_session_never_signals_on_cancel() {
        let mut command = Command::new("sh");
        command.arg("-lc").arg("printf ok");
        let session = CommandSession::spawn(command, TargetId::Local, 1024, None).unwrap();
        let snapshot = session.wait();
        assert_eq!(snapshot.exit_code, Some(0));
        assert!(session.status_snapshot().eof);
        assert!(!session.cancel());
    }
}
