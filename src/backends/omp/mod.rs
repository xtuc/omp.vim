mod protocol;

use protocol::{decode, encode};
use super::{BackendEvent, Command as BackendCommand};
use anyhow::{Context, Result, anyhow};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

pub struct Backend {
    stdin: Option<ChildStdin>,
    shutdown: Option<oneshot::Sender<()>>,
    monitor: Option<JoinHandle<Result<()>>>,
}

impl Backend {
    pub async fn start(
        cwd: &Path,
        session_dir: &Path,
        pane_width: usize,
        events: mpsc::Sender<BackendEvent>,
    ) -> Result<Self> {
        let home = std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .context("HOME must be set to locate Bun and OMP")?;
        let bun = Path::new(&home).join(".bun/bin/bun");
        let omp = Path::new(&home).join(".bun/bin/omp");
        let mut child = Command::new(&bun)
            .arg(&omp)
            .args(["--mode", "rpc-ui", "--session-dir"])
            .arg(session_dir)
            .current_dir(cwd)
            .env("DFT_WIDTH", pane_width.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("start Agent with {}", bun.display()))?;
        let stdin = child.stdin.take().context("Agent stdin was not piped")?;
        let stdout = child.stdout.take().context("Agent stdout was not piped")?;
        let stderr = child.stderr.take().context("Agent stderr was not piped")?;
        let (shutdown, stop_rx) = oneshot::channel();
        let monitor = tokio::spawn(monitor(child, stdout, stderr, events, stop_rx));
        Ok(Self {
            stdin: Some(stdin),
            shutdown: Some(shutdown),
            monitor: Some(monitor),
        })
    }

    pub async fn send(&mut self, command: BackendCommand) -> Result<()> {
        let stdin = self.stdin.as_mut().context("Agent process is stopped")?;
        let frame = encode(command).context("encode Agent command")?;
        let mut bytes = serde_json::to_vec(&frame).context("encode Agent JSON frame")?;
        bytes.push(b'\n');
        stdin.write_all(&bytes).await.context("write Agent JSON frame")
    }

    /// Request termination without waiting for the event receiver to drain.
    /// A bounded receiver should keep consuming events until Exited, then join
    /// with stop() so an in-flight event send cannot deadlock the caller.
    pub fn request_stop(&mut self) -> Result<()> {
        if self.monitor.is_none() {
            return Err(anyhow!("Agent process already stopped"));
        }
        drop(self.stdin.take());
        if let Some(shutdown) = self.shutdown.take() {
            if shutdown.send(()).is_err() {
                // The monitor already observed the exit; stop() joins it.
            }
        }
        Ok(())
    }

    pub async fn stop(&mut self) -> Result<()> {
        if self.monitor.is_some() {
            self.request_stop()?;
        }
        // Borrow until completion: canceling stop() leaves the handle in
        // Backend, so a subsequent stop() can still reap the process.
        if let Some(monitor) = self.monitor.as_mut() {
            let result = monitor.await.context("join Agent process monitor");
            self.monitor.take();
            result??;
        }
        Ok(())
    }
}


impl Drop for Backend {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if let Some(shutdown) = self.shutdown.take() {
            if shutdown.send(()).is_err() {
                // The monitor already exited, so no process remains to stop.
            }
        }
        // If the runtime shuts down before the monitor wakes, kill_on_drop
        // kills the child when the monitor future is dropped.
    }
}

async fn monitor(
    mut child: Child,
    stdout: ChildStdout,
    stderr: ChildStderr,
    events: mpsc::Sender<BackendEvent>,
    mut shutdown: oneshot::Receiver<()>,
) -> Result<()> {
    // Keep both readers pinned across select iterations: only the borrow is
    // canceled, never a partially read frame. Child::wait is cancel-safe.
    let stdout_reader = read_stdout(stdout, events.clone());
    let stderr_reader = read_stderr(stderr, events.clone());
    tokio::pin!(stdout_reader, stderr_reader);
    let mut status = None;
    let mut stdout_result = None;
    let mut stderr_result = None;

    loop {
        if status.is_some() && stdout_result.is_some() && stderr_result.is_some() {
            break;
        }
        let stopping = tokio::select! {
            biased;
            result = child.wait(), if status.is_none() => {
                match result.context("wait for Agent process") {
                    Ok(exit) => status = Some(exit),
                    Err(error) => return Err(failed(&events, error).await),
                }
                false
            }
            result = &mut stdout_reader, if stdout_result.is_none() => {
                stdout_result = Some(result);
                false
            }
            result = &mut stderr_reader, if stderr_result.is_none() => {
                stderr_result = Some(result);
                false
            }
            _ = &mut shutdown => true,
        };
        if stopping {
            // Stop can also interrupt pipe draining after process exit if
            // a descendant inherited stdout or stderr.
            if status.is_none() {
                if let Err(error) = request_stop(&mut child) {
                    return Err(failed(&events, error).await);
                }
                match child.wait().await.context("wait for stopped Agent process") {
                    Ok(exit) => status = Some(exit),
                    Err(error) => return Err(failed(&events, error).await),
                }
            }
            break;
        }
    }

    let status = match status {
        Some(status) => status,
        None => return Err(failed(&events, anyhow!("Agent monitor finished without an exit status")).await),
    };
    match exit_code(status) {
        Ok(code) => publish(&events, BackendEvent::Exited(code)).await,
        Err(error) => return Err(failed(&events, error).await),
    }
    if let Some(result) = stdout_result {
        result?;
    }
    if let Some(result) = stderr_result {
        result?;
    }
    Ok(())
}

async fn failed(events: &mpsc::Sender<BackendEvent>, error: anyhow::Error) -> anyhow::Error {
    publish(events, BackendEvent::Failed(format!("{error:#}"))).await;
    error
}

fn request_stop(child: &mut Child) -> Result<()> {
    match child.start_kill() {
        Ok(()) => Ok(()),
        Err(error) => match child.try_wait().context("check Agent exit after stop request")? {
            Some(_) => Ok(()),
            None => Err(error).context("kill Agent process"),
        },
    }
}

fn exit_code(status: ExitStatus) -> Result<i32> {
    if let Some(code) = status.code() {
        return Ok(code);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return Ok(-signal);
        }
    }
    Err(anyhow!("Agent terminated without an exit code or signal: {status}"))
}

async fn read_stdout(stdout: ChildStdout, events: mpsc::Sender<BackendEvent>) -> Result<()> {
    let mut reader = BufReader::new(stdout);
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = match reader.read_until(b'\n', &mut line).await {
            Ok(count) => count,
            Err(error) => {
                publish(&events, BackendEvent::Stderr(format!("Agent stdout read error: {error}"))).await;
                return Err(error).context("read Agent stdout");
            }
        };
        if count == 0 {
            break;
        }
        let frame = line.strip_suffix(b"\n").unwrap_or(&line);
        let frame = frame.strip_suffix(b"\r").unwrap_or(frame);
        if frame.is_empty() {
            continue;
        }
        match serde_json::from_slice(frame) {
            Ok(value) => match decode(value) {
                Ok(Some(event)) => publish(&events, event).await,
                Ok(None) => {},
                Err(error) => publish(&events, BackendEvent::Stderr(format!("Agent protocol error: {error}"))).await,
            },
            Err(error) => publish(&events, BackendEvent::Stderr(format!("Agent protocol error: {error}"))).await,
        }
    }
    Ok(())
}

async fn read_stderr(stderr: ChildStderr, events: mpsc::Sender<BackendEvent>) -> Result<()> {
    let mut reader = BufReader::new(stderr);
    let mut line = Vec::new();
    loop {
        line.clear();
        let count = match reader.read_until(b'\n', &mut line).await {
            Ok(count) => count,
            Err(error) => {
                publish(&events, BackendEvent::Stderr(format!("Agent stderr read error: {error}"))).await;
                return Err(error).context("read Agent stderr");
            }
        };
        if count == 0 {
            break;
        }
        let text = line.strip_suffix(b"\n").unwrap_or(&line);
        let text = text.strip_suffix(b"\r").unwrap_or(text);
        if !text.is_empty() {
            publish(&events, BackendEvent::Stderr(String::from_utf8_lossy(text).into_owned())).await;
        }
    }
    Ok(())
}

async fn publish(events: &mpsc::Sender<BackendEvent>, event: BackendEvent) {
    if events.send(event).await.is_err() {
        // The Neovim receiver is gone; keep draining pipes so the child cannot block.
    }
}

pub fn project_session(cwd: &Path, home: &Path) -> (String, PathBuf, Option<String>) {
    let canonical = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let folder = canonical
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "root".to_owned());
    let name = format!("{folder} main");

    #[cfg(unix)]
    let digest = {
        use std::os::unix::ffi::OsStrExt;
        Sha256::digest(canonical.as_os_str().as_bytes())
    };
    #[cfg(not(unix))]
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let mut hash = String::with_capacity(12);
    for byte in digest.iter().take(6) {
        use std::fmt::Write;
        write!(&mut hash, "{byte:02x}").expect("formatting into a String cannot fail");
    }
    // Lua's gsub pattern processes UTF-8 one byte at a time, not one scalar.
    #[cfg(unix)]
    let folder_bytes: &[u8] = {
        use std::os::unix::ffi::OsStrExt;
        canonical.file_name().map(|part| part.as_bytes()).filter(|part| !part.is_empty()).unwrap_or(b"root")
    };
    #[cfg(not(unix))]
    let folder_bytes = folder.as_bytes();
    let safe_folder: String = folder_bytes
        .iter()
        .map(|&byte| {
            let safe = if byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-') {
                byte
            } else {
                b'-'
            };
            char::from(safe)
        })
        .collect();
    let session_dir = home
        .join(".omp/agent/sessions")
        .join(format!("{safe_folder}-{hash}-main"));

    let branch = if canonical.ancestors().any(|ancestor| ancestor.join(".git").symlink_metadata().is_ok()) {
        std::process::Command::new("git")
            .arg("-C")
            .arg(&canonical)
            .args(["branch", "--show-current"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .and_then(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .next()
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned)
            })
    } else {
        None
    };
    (name, session_dir, branch)
}
