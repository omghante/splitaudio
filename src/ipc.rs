use crate::config::{log_path, runtime_dir, socket_path, Channel};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    Ping,
    RouteApp { app: String, channel: Channel },
    PlayUrl { url: String, channel: Channel },
    SetAuto { channel: Channel },
    Reset,
    ReloadConfig,
    Status,
    Stop,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RouteRuleInfo {
    pub target: String,
    pub channel: Channel,
    pub active_streams: usize,
    pub is_url: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: u32,
    pub selected_device: Option<String>,
    pub device_connected: bool,
    pub rules: Vec<RouteRuleInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Response {
    Ok { message: String },
    Error { message: String },
    Status(DaemonStatus),
}

pub fn is_daemon_running() -> bool {
    matches!(send_request(&Request::Ping), Ok(Response::Ok { .. }))
}

pub fn send_request(req: &Request) -> Result<Response, String> {
    let sock = socket_path();
    let mut stream = UnixStream::connect(&sock).map_err(|e| {
        format!(
            "Background manager is not responding at {}: {e}",
            sock.display()
        )
    })?;
    stream
        .set_read_timeout(Some(Duration::from_secs(35)))
        .ok();
    stream
        .set_write_timeout(Some(Duration::from_secs(5)))
        .ok();

    let payload = serde_json::to_string(req).map_err(|e| format!("IPC serialize error: {e}"))?;
    stream
        .write_all(payload.as_bytes())
        .and_then(|_| stream.write_all(b"\n"))
        .and_then(|_| stream.flush())
        .map_err(|e| format!("Failed to send request to background manager: {e}"))?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("Failed to read response from background manager: {e}"))?;
    if line.trim().is_empty() {
        return Err("Background manager closed connection without a response.".to_string());
    }

    serde_json::from_str(&line)
        .map_err(|e| format!("Invalid response from background manager: {e}"))
}

/// Ensures the background manager is running, starting it detached if necessary.
pub fn ensure_daemon_running() -> Result<(), String> {
    if is_daemon_running() {
        return Ok(());
    }

    // Prefer user systemd service if it is installed and enabled.
    let systemd_enabled = Command::new("systemctl")
        .args(["--user", "is-enabled", "splitaudio.service"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if systemd_enabled {
        let _ = Command::new("systemctl")
            .args(["--user", "start", "splitaudio.service"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    } else {
        spawn_detached_daemon()?;
    }

    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if is_daemon_running() {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(100));
    }

    Err(format!(
        "Timed out waiting for splitaudio background manager to start. Check logs at {}",
        log_path().display()
    ))
}

fn spawn_detached_daemon() -> Result<(), String> {
    let dir = runtime_dir();
    fs::create_dir_all(&dir)
        .map_err(|e| format!("Failed to create runtime dir {}: {e}", dir.display()))?;

    let log_file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_path())
        .map_err(|e| format!("Failed to open daemon log {}: {e}", log_path().display()))?;
    let log_err = log_file
        .try_clone()
        .map_err(|e| format!("Failed to clone log handle: {e}"))?;

    let exe = std::env::current_exe()
        .map_err(|e| format!("Failed to locate splitaudio executable: {e}"))?;

    // Use `setsid` when available so closing the terminal never sends SIGHUP to the daemon.
    let has_setsid = Command::new("which")
        .arg("setsid")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false);

    if has_setsid {
        Command::new("setsid")
            .arg("-f")
            .arg(&exe)
            .arg("daemon")
            .stdin(Stdio::null())
            .stdout(log_file)
            .stderr(log_err)
            .spawn()
            .map_err(|e| format!("Failed to start background manager via setsid: {e}"))?;
    } else {
        Command::new(&exe)
            .arg("daemon")
            .stdin(Stdio::null())
            .stdout(log_file)
            .stderr(log_err)
            .spawn()
            .map_err(|e| format!("Failed to start background manager: {e}"))?;
    }

    Ok(())
}

