//! End-to-end integration & security tests for the compiled `cloud-drives` Rust binary.

use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_cloud-drives"))
}

struct Sandbox {
    _dir: tempfile::TempDir,
    config: PathBuf,
    state: PathBuf,
    runtime: PathBuf,
    rclone_conf: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let dir = tempfile::Builder::new()
            .prefix("cd-test-")
            .tempdir_in("/tmp")
            .unwrap();
        let config = dir.path().join("cfg");
        let state = dir.path().join("st");
        let runtime = dir.path().join("rt");
        let rclone_conf = dir.path().join("rclone.conf");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&rclone_conf, "").unwrap();
        Self {
            _dir: dir,
            config,
            state,
            runtime,
            rclone_conf,
        }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(bin());
        c.env("XDG_CONFIG_HOME", &self.config)
            .env("XDG_STATE_HOME", &self.state)
            .env("XDG_RUNTIME_DIR", &self.runtime)
            .env("RCLONE_CONFIG", &self.rclone_conf);
        c
    }
}

#[test]
fn daemon_ipc_bridge_and_google_guide() {
    let sb = Sandbox::new();
    // Pre-populate a Fastmail remote in rclone.conf to verify end-to-end provider detection
    fs::write(
        &sb.rclone_conf,
        "[MyFastmail]\ntype = webdav\nurl = https://webdav.fastmail.com/\nvendor = fastmail\nuser = test@fastmail.com\n",
    )
    .unwrap();

    let mut daemon = sb
        .cmd()
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn daemon");

    let sock = sb.runtime.join("cloud-drives").join("daemon.sock");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(sock.exists(), "daemon socket was not created");

    // Socket permissions must be 0600 inside 0700 dir
    let dir_mode = fs::metadata(sock.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let sock_mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(sock_mode, 0o600);

    // Bridge relays authenticated JSON lines
    let mut bridge = sb
        .cmd()
        .arg("bridge")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn bridge");

    let mut b_in = bridge.stdin.take().unwrap();
    let mut b_out = BufReader::new(bridge.stdout.take().unwrap());

    let mut line = String::new();
    b_out.read_line(&mut line).unwrap();
    let msg: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(msg["type"], "connected");

    line.clear();
    b_out.read_line(&mut line).unwrap();
    let state_msg: Value = serde_json::from_str(&line).unwrap();
    assert_eq!(state_msg["type"], "state");
    assert!(state_msg["data"]["version"].as_str().is_some());

    // Wait briefly for rclone engine to load MyFastmail from rclone.conf
    let fm_deadline = Instant::now() + Duration::from_secs(10);
    let mut found_fastmail = false;
    while Instant::now() < fm_deadline {
        let out = sb.cmd().args(["status", "--json"]).output().unwrap();
        if out.status.success() {
            let st_json: Value = serde_json::from_slice(&out.stdout).unwrap();
            if let Some(drives) = st_json["drives"].as_array() {
                if drives.iter().any(|d| {
                    d["name"] == "MyFastmail"
                        && d["providerId"] == "fastmail"
                        && d["provider"] == "Fastmail"
                }) {
                    found_fastmail = true;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        found_fastmail,
        "Fastmail remote was not detected as first-class Fastmail provider"
    );

    // Request Google Drive own-client guide via bridge
    writeln!(
        b_in,
        "{}",
        json!({ "id": 1, "cmd": "client_guide", "args": { "provider": "drive" } })
    )
    .unwrap();
    b_in.flush().unwrap();

    let guide_reply = loop {
        line.clear();
        b_out.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["type"] == "reply" && v["id"] == 1 {
            break v;
        }
    };
    assert_eq!(guide_reply["ok"], true);
    assert_eq!(guide_reply["data"]["guide"]["provider"], "drive");
    assert_eq!(guide_reply["data"]["guide"]["required"], true);

    // Test CLI client-guide drive
    let g_out = sb.cmd().args(["client-guide", "drive"]).output().unwrap();
    assert!(g_out.status.success());
    let g_txt = String::from_utf8_lossy(&g_out.stdout);
    assert!(g_txt.contains("console.cloud.google.com"));

    // Ping via bridge
    writeln!(b_in, "{}", json!({ "id": 2, "cmd": "ping", "args": {} })).unwrap();
    b_in.flush().unwrap();
    let ping_reply = loop {
        line.clear();
        b_out.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["type"] == "reply" && v["id"] == 2 {
            break v;
        }
    };
    assert_eq!(ping_reply["ok"], true);
    assert_eq!(ping_reply["data"]["pong"], true);

    drop(b_in);
    let _ = bridge.wait();

    // Stop daemon cleanly
    let stop_out = sb.cmd().arg("stop").output().unwrap();
    assert!(stop_out.status.success());
    let _ = daemon.wait();
}

#[test]
fn unsafe_runtime_dir_symlink_is_rejected() {
    let sb = Sandbox::new();
    let decoy = sb._dir.path().join("decoy");
    fs::create_dir_all(&decoy).unwrap();
    symlink(&decoy, sb.runtime.join("cloud-drives")).unwrap();

    let out = sb.cmd().arg("daemon").output().unwrap();
    assert!(!out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("Unsafe") || err.contains("Not a directory") || err.contains("Too many levels"),
        "unexpected stderr: {err}"
    );
}

#[test]
fn direct_socket_rejects_unknown_command_gracefully() {
    let sb = Sandbox::new();
    let mut daemon = sb
        .cmd()
        .arg("daemon")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();

    let sock = sb.runtime.join("cloud-drives").join("daemon.sock");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !sock.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }

    let mut stream = UnixStream::connect(&sock).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap(); // initial state

    writeln!(
        stream,
        "{}",
        json!({ "id": 99, "cmd": "nonexistent_cmd", "args": {} })
    )
    .unwrap();
    stream.flush().unwrap();

    let reply = loop {
        line.clear();
        reader.read_line(&mut line).unwrap();
        let v: Value = serde_json::from_str(&line).unwrap();
        if v["type"] == "reply" && v["id"] == 99 {
            break v;
        }
    };
    assert_eq!(reply["ok"], false);
    assert!(reply["error"].as_str().unwrap().contains("Unknown command"));

    let _ = sb.cmd().arg("stop").output();
    let _ = daemon.wait();
}
