//! Talking to the Cloud Drives daemon from the CLI and the QML widget bridge,
//! with Linux `SO_PEERCRED` UID authentication on every connection.

use crate::{paths, util};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fmt;
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

pub const UNIT: &str = "cloud-drives.service";

const PASS_ENV: [&str; 15] = [
    "PATH",
    "XDG_RUNTIME_DIR",
    "WAYLAND_DISPLAY",
    "DISPLAY",
    "XDG_CURRENT_DESKTOP",
    "XDG_SESSION_TYPE",
    "DBUS_SESSION_BUS_ADDRESS",
    "HYPRLAND_INSTANCE_SIGNATURE",
    "BROWSER",
    "RCLONE_CONFIG",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "XDG_DATA_HOME",
    "LANG",
];

#[derive(Debug, Clone)]
pub struct DaemonError {
    pub message: String,
    pub unsafe_endpoint: bool,
}

impl DaemonError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            unsafe_endpoint: false,
        }
    }

    pub fn unsafe_err(msg: impl Into<String>) -> Self {
        Self {
            message: msg.into(),
            unsafe_endpoint: true,
        }
    }
}

impl fmt::Display for DaemonError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for DaemonError {}

pub fn current_binary() -> PathBuf {
    std::env::current_exe().unwrap_or_else(|_| PathBuf::from(paths::APP))
}

fn verify_peer_uid(stream: &UnixStream) -> Result<(), DaemonError> {
    let mut cred = libc::ucred {
        pid: 0,
        uid: 0,
        gid: 0,
    };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            stream.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_PEERCRED,
            &mut cred as *mut libc::ucred as *mut libc::c_void,
            &mut len,
        )
    };
    if rc != 0 {
        return Err(DaemonError::unsafe_err(format!(
            "Cannot authenticate daemon: {}",
            io::Error::last_os_error()
        )));
    }
    let my_uid = unsafe { libc::getuid() };
    if cred.uid != my_uid {
        return Err(DaemonError::unsafe_err(
            "Refusing daemon socket owned by another user",
        ));
    }
    Ok(())
}

pub struct Connection {
    pub stream: UnixStream,
    reader: BufReader<UnixStream>,
    next_id: u64,
    pub state: Option<Value>,
}

impl Connection {
    pub fn connect_timeout(timeout: Duration) -> Result<Self, DaemonError> {
        paths::ensure_runtime_dir().map_err(|e| {
            DaemonError::unsafe_err(format!("Cannot trust daemon runtime directory: {e}"))
        })?;
        let sock_path = paths::daemon_socket();
        let stream = UnixStream::connect(&sock_path)
            .map_err(|e| DaemonError::new(format!("{} daemon is not running ({e})", paths::APP)))?;
        let _ = stream.set_read_timeout(Some(timeout));
        let _ = stream.set_write_timeout(Some(timeout));
        verify_peer_uid(&stream)?;
        let reader_stream = stream
            .try_clone()
            .map_err(|e| DaemonError::new(format!("socket clone failed: {e}")))?;
        Ok(Self {
            stream,
            reader: BufReader::new(reader_stream),
            next_id: 1,
            state: None,
        })
    }

    pub fn set_timeout(&self, timeout: Option<Duration>) {
        let _ = self.stream.set_read_timeout(timeout);
        let _ = self.stream.set_write_timeout(timeout);
        let _ = self.reader.get_ref().set_read_timeout(timeout);
    }

    pub fn read_message(&mut self) -> Result<Value, DaemonError> {
        let mut line = String::new();
        let n = self
            .reader
            .read_line(&mut line)
            .map_err(|e| DaemonError::new(format!("daemon read failed: {e}")))?;
        if n == 0 {
            return Err(DaemonError::new("daemon closed the connection"));
        }
        let msg: Value = serde_json::from_str(&line)
            .map_err(|e| DaemonError::new(format!("invalid daemon message: {e}")))?;
        if msg.get("type").and_then(Value::as_str) == Some("state") {
            self.state = msg.get("data").cloned();
        }
        Ok(msg)
    }

    pub fn first_state(&mut self) -> Result<Value, DaemonError> {
        while self.state.is_none() {
            self.read_message()?;
        }
        Ok(self.state.clone().unwrap())
    }

    pub fn request(
        &mut self,
        cmd: &str,
        args: Value,
        timeout: Duration,
    ) -> Result<Value, DaemonError> {
        let mid = self.next_id;
        self.next_id += 1;
        let payload = format!(
            "{}\n",
            serde_json::to_string(&json!({ "id": mid, "cmd": cmd, "args": args })).unwrap()
        );
        self.set_timeout(Some(timeout));
        self.stream
            .write_all(payload.as_bytes())
            .map_err(|e| DaemonError::new(format!("daemon write failed: {e}")))?;
        self.stream
            .flush()
            .map_err(|e| DaemonError::new(format!("daemon flush failed: {e}")))?;

        loop {
            let msg = self.read_message()?;
            if msg.get("type").and_then(Value::as_str) == Some("reply")
                && msg.get("id").and_then(Value::as_u64) == Some(mid)
            {
                return Ok(msg);
            }
        }
    }
}

pub fn is_running() -> Result<bool, DaemonError> {
    let mut conn = match Connection::connect_timeout(Duration::from_secs(3)) {
        Ok(c) => c,
        Err(e) if e.unsafe_endpoint => return Err(e),
        Err(_) => return Ok(false),
    };
    Ok(conn.first_state().is_ok())
}

fn systemd_env() -> HashMap<String, String> {
    let mut env: HashMap<String, String> = std::env::vars().collect();
    let uid = unsafe { libc::getuid() };
    let standard = format!("/run/user/{uid}");
    if std::path::Path::new(&standard).is_dir() {
        env.insert("XDG_RUNTIME_DIR".to_string(), standard);
    }
    env
}

pub fn systemctl(args: &[&str]) -> io::Result<Output> {
    Command::new("systemctl")
        .arg("--user")
        .args(args)
        .envs(systemd_env())
        .stdin(Stdio::null())
        .output()
}

fn systemd_user_available() -> bool {
    if util::which("systemctl").is_none() {
        return false;
    }
    match systemctl(&["is-system-running"]) {
        Ok(out) => {
            let s = String::from_utf8_lossy(&out.stdout);
            matches!(
                s.trim(),
                "running" | "degraded" | "starting" | "initializing"
            )
        }
        Err(_) => false,
    }
}

pub fn start(wait: Duration) -> Result<String, DaemonError> {
    if is_running()? {
        return Ok("running".to_string());
    }
    let exe = current_binary();
    let env_args: Vec<String> = PASS_ENV
        .iter()
        .filter_map(|k| std::env::var(k).ok().filter(|v| !v.is_empty()).map(|v| format!("--setenv={k}={v}")))
        .collect();

    let mut how = String::new();
    if paths::systemd_unit_file().exists() && systemd_user_available() {
        let _ = systemctl(&["start", UNIT]);
        how = "systemd".to_string();
    } else if util::which("systemd-run").is_some() && systemd_user_available() {
        let _ = systemctl(&["reset-failed", UNIT]);
        let mut cmd = Command::new("systemd-run");
        cmd.args([
            "--user",
            "--quiet",
            &format!("--unit={UNIT}"),
            &format!("--description={}", paths::APP_NAME),
            "--collect",
            "--property=KillMode=mixed",
            "--property=TimeoutStopSec=45",
        ])
        .args(&env_args)
        .arg("--")
        .arg(&exe)
        .arg("daemon")
        .envs(systemd_env())
        .stdin(Stdio::null());
        if cmd.output().is_ok_and(|o| o.status.success()) {
            how = "systemd-run".to_string();
        }
    }

    if how.is_empty() {
        let mut cmd = Command::new(&exe);
        cmd.arg("daemon")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let _ = cmd.spawn();
        how = "detached".to_string();
    }

    let deadline = Instant::now() + wait;
    while Instant::now() < deadline {
        if is_running()? {
            return Ok(how);
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Err(DaemonError::new(format!(
        "{} daemon did not come up (started via {how}); see {}",
        paths::APP,
        paths::daemon_log().display()
    )))
}

pub fn connect(autostart: bool) -> Result<Connection, DaemonError> {
    let mut conn = match Connection::connect_timeout(Duration::from_secs(10)) {
        Ok(c) => c,
        Err(e) if e.unsafe_endpoint => return Err(e),
        Err(e) => {
            if !autostart {
                return Err(e);
            }
            start(Duration::from_secs(15))?;
            Connection::connect_timeout(Duration::from_secs(10))?
        }
    };
    conn.first_state()?;
    Ok(conn)
}

/// Relay the widget's private stdin/stdout pipes to an authenticated daemon using `poll(2)`.
pub fn bridge() -> Result<(), DaemonError> {
    let conn = Connection::connect_timeout(Duration::from_secs(10))?;
    conn.set_timeout(None);

    let mut stdout = io::stdout();
    let _ = writeln!(stdout, r#"{{"type":"connected"}}"#);
    let _ = stdout.flush();

    let stdin_fd = libc::STDIN_FILENO;
    let sock_fd = conn.stream.as_raw_fd();
    let mut buf = [0u8; 65536];

    loop {
        let mut fds = [
            libc::pollfd {
                fd: stdin_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sock_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if (fds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            let n = unsafe {
                libc::read(sock_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
            };
            if n <= 0 {
                break;
            }
            if stdout.write_all(&buf[..n as usize]).is_err() || stdout.flush().is_err() {
                break;
            }
        }
        if (fds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            let n = unsafe {
                libc::read(stdin_fd, buf.as_mut_ptr() as *mut libc::c_void, buf.len())
            };
            if n <= 0 {
                break;
            }
            if write_all_fd(sock_fd, &buf[..n as usize]).is_err() {
                break;
            }
        }
    }
    Ok(())
}

fn write_all_fd(fd: i32, mut data: &[u8]) -> io::Result<()> {
    while !data.is_empty() {
        let n = unsafe { libc::write(fd, data.as_ptr() as *const libc::c_void, data.len()) };
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(e);
        }
        data = &data[n as usize..];
    }
    Ok(())
}
