//! Wall-clock and peak child-process RSS measurement helpers.
//!
//! Uses `libc::wait4` on Unix so each spawned `aicx` / `aicx-mcp` child gets
//! its own exact peak resident set size (`ru_maxrss`) without cross-process
//! accumulation from earlier children.

use std::io::Read;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct MeasuredOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub elapsed: Duration,
    pub max_rss_bytes: Option<u64>,
}

impl MeasuredOutput {
    pub fn stdout_str(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    pub fn stderr_str(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    pub fn max_rss_mib(&self) -> Option<f64> {
        self.max_rss_bytes
            .map(|bytes| bytes as f64 / (1024.0 * 1024.0))
    }

    pub fn report_line(&self, label: &str) -> String {
        match self.max_rss_mib() {
            Some(mib) => format!(
                "[metrics] {label}: exit={:?} wall_ms={} max_rss_mib={mib:.2} max_rss_bytes={}",
                self.status.code(),
                self.elapsed.as_millis(),
                self.max_rss_bytes.unwrap_or(0)
            ),
            None => format!(
                "[metrics] {label}: exit={:?} wall_ms={} max_rss_mib=unavailable",
                self.status.code(),
                self.elapsed.as_millis()
            ),
        }
    }
}

/// Run a command to completion, capturing stdout/stderr, wall time, and peak
/// child RSS (bytes) on Unix.
pub fn run_measured(command: &mut Command) -> MeasuredOutput {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let started = Instant::now();
    let mut child = command.spawn().expect("spawn measured child process");

    let mut stdout_pipe = child.stdout.take().expect("child stdout pipe");
    let mut stderr_pipe = child.stderr.take().expect("child stderr pipe");

    let stdout_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        stdout_pipe
            .read_to_end(&mut buf)
            .expect("read child stdout");
        buf
    });
    let stderr_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        stderr_pipe
            .read_to_end(&mut buf)
            .expect("read child stderr");
        buf
    });

    let (status, max_rss_bytes) = wait_with_rusage(&mut child);
    let elapsed = started.elapsed();
    let stdout = stdout_thread.join().expect("join stdout reader");
    let stderr = stderr_thread.join().expect("join stderr reader");

    MeasuredOutput {
        status,
        stdout,
        stderr,
        elapsed,
        max_rss_bytes,
    }
}

#[cfg(unix)]
fn wait_with_rusage(child: &mut std::process::Child) -> (ExitStatus, Option<u64>) {
    use std::os::unix::process::ExitStatusExt;

    let pid = child.id() as libc::pid_t;
    let mut raw_status: libc::c_int = 0;
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    let waited = loop {
        let rc = unsafe { libc::wait4(pid, &mut raw_status, 0, &mut usage) };
        if rc == -1 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
            continue;
        }
        break rc;
    };
    if waited == pid {
        let rss_raw = usage.ru_maxrss.max(0) as u64;
        // macOS reports ru_maxrss in bytes; Linux/BSD report KiB.
        let rss_bytes = if cfg!(target_os = "macos") {
            rss_raw
        } else {
            rss_raw.saturating_mul(1024)
        };
        (ExitStatus::from_raw(raw_status), Some(rss_bytes))
    } else {
        let status = child.wait().expect("fallback child.wait()");
        (status, None)
    }
}

#[cfg(not(unix))]
fn wait_with_rusage(child: &mut std::process::Child) -> (ExitStatus, Option<u64>) {
    let status = child.wait().expect("child.wait()");
    (status, None)
}
