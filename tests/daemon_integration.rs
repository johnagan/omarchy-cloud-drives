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
    home: PathBuf,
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
        let home = dir.path().join("home");
        let config = dir.path().join("cfg");
        let state = dir.path().join("st");
        let runtime = dir.path().join("rt");
        let rclone_conf = dir.path().join("rclone.conf");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&rclone_conf, "").unwrap();
        Self {
            _dir: dir,
            home,
            config,
            state,
            runtime,
            rclone_conf,
        }
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(bin());
        c.env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.config)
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
        "[MyFastmail]\ntype = webdav\nurl = https://myfiles.fastmail.com/\nvendor = fastmail\nuser = test@fastmail.com\n",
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
fn cloud_folder_layout_and_mode_switching() {
    let sb = Sandbox::new();
    let cfg_dir = sb.config.join("cloud-drives");
    fs::create_dir_all(&cfg_dir).unwrap();
    // Legacy config using mount_root / local_root and the old stream boolean
    let legacy = json!({
        "version": 1,
        "mount_root": "~/Cloud/Stream",
        "local_root": "~/Cloud/Sync",
        "remotes": {
            "MyFastmail": {
                "label": null,
                "stream": false,
                "mount_path": null,
                "folders": [],
                "hidden_hints": []
            }
        }
    });
    fs::write(
        cfg_dir.join("config.json"),
        serde_json::to_string_pretty(&legacy).unwrap(),
    )
    .unwrap();
    fs::write(
        &sb.rclone_conf,
        "[MyFastmail]\ntype = webdav\nurl = https://webdav.fastmail.com/\nvendor = fastmail\nuser = test@fastmail.com\n",
    )
    .unwrap();
    fs::create_dir_all(sb.home.join("Cloud/Stream")).unwrap();
    fs::create_dir_all(sb.home.join("Cloud/Sync")).unwrap();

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
    assert!(sock.exists());

    // Wait for cloud_root migration and drive discovery
    let mut migrated = false;
    let mut expected_root = sb.home.join("Cloud").to_string_lossy().into_owned();
    // Derive the root as the daemon reports cloudRoot (paths were expanded from ~ to HOME)
    let wait_deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < wait_deadline {
        if let Ok(out) = sb.cmd().args(["status", "--json"]).output()
            && out.status.success()
            && let Ok(st) = serde_json::from_slice::<Value>(&out.stdout)
        {
            if let Some(cr) = st["cloudRoot"].as_str() {
                expected_root = cr.to_string();
            }
            if let Some(drives) = st["drives"].as_array()
                && let Some(d) = drives.iter().find(|d| d["name"] == "MyFastmail")
            {
                if d["mode"] == "stream" && d["enabled"] == false {
                    migrated = true;
                    break;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(migrated, "legacy config was not migrated to stream mode");
    assert_eq!(expected_root, sb.home.join("Cloud").to_string_lossy());

    // Wait for ensure_cloud_root to remove the empty legacy Stream/Sync folders
    let clean_deadline = Instant::now() + Duration::from_secs(5);
    while (sb.home.join("Cloud/Stream").exists() || sb.home.join("Cloud/Sync").exists())
        && Instant::now() < clean_deadline
    {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(!sb.home.join("Cloud/Stream").exists());
    assert!(!sb.home.join("Cloud/Sync").exists());

    // Switch to sync mode: should create a root folder at ~/Cloud/MyFastmail
    let out = sb
        .cmd()
        .args(["mode", "MyFastmail", "sync"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));

    let st: Value = serde_json::from_slice(
        &sb.cmd().args(["status", "--json"]).output().unwrap().stdout,
    )
    .unwrap();
    let d = st["drives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == "MyFastmail")
        .unwrap();
    assert_eq!(d["mode"], "sync");
    assert_eq!(d["enabled"], true);
    let folders = d["folders"].as_array().unwrap();
    assert_eq!(folders.len(), 1);
    assert_eq!(folders[0]["path"], "");
    assert_eq!(
        folders[0]["local"].as_str().unwrap(),
        sb.home.join("Cloud/MyFastmail").to_string_lossy()
    );

    // Pick folders to include (normalizing parent/child duplicates)
    let sock_path = sb.runtime.join("cloud-drives").join("daemon.sock");
    let rpc = |cmd: &str, args: Value| -> Value {
        let mut stream = UnixStream::connect(&sock_path).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        let mut line = String::new();
        reader.read_line(&mut line).unwrap(); // initial state
        writeln!(
            stream,
            "{}",
            json!({"id": 1, "cmd": cmd, "args": args})
        )
        .unwrap();
        stream.flush().unwrap();
        loop {
            line.clear();
            reader.read_line(&mut line).unwrap();
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["type"] == "reply" && v["id"] == 1 {
                return v;
            }
        }
    };

    let r = rpc(
        "set_drive_folders",
        json!({
            "remote": "MyFastmail",
            "folder_mode": "include",
            "folder_selection": ["Documents", "Documents/Notes", "Photos"]
        }),
    );
    assert_eq!(r["ok"], true, "reply: {r}");
    let st: Value = serde_json::from_slice(
        &sb.cmd().args(["status", "--json"]).output().unwrap().stdout,
    )
    .unwrap();
    let d = st["drives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == "MyFastmail")
        .unwrap();
    assert_eq!(d["folderMode"], "include");
    assert_eq!(d["folderSelection"], json!(["Documents", "Photos"]));
    let folders = d["folders"].as_array().unwrap();
    assert_eq!(folders.len(), 2);
    assert!(folders.iter().any(|f| f["path"] == "Documents"));
    assert!(folders.iter().any(|f| f["path"] == "Photos"));

    // Exclude mode returns to a single root sync folder with folder excludes
    let r = rpc(
        "set_drive_folders",
        json!({
            "remote": "MyFastmail",
            "folder_mode": "exclude",
            "folder_selection": ["Archive"]
        }),
    );
    assert_eq!(r["ok"], true, "reply: {r}");
    let st: Value = serde_json::from_slice(
        &sb.cmd().args(["status", "--json"]).output().unwrap().stdout,
    )
    .unwrap();
    let d = st["drives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == "MyFastmail")
        .unwrap();
    assert_eq!(d["folderMode"], "exclude");
    assert_eq!(d["folderSelection"], json!(["Archive"]));
    assert_eq!(d["folders"].as_array().unwrap().len(), 1);
    assert_eq!(d["folders"][0]["path"], "");

    // Switch back to stream mode: sync folder is removed from config
    let out = sb
        .cmd()
        .args(["mode", "MyFastmail", "stream"])
        .output()
        .unwrap();
    assert!(out.status.success(), "stderr: {}", String::from_utf8_lossy(&out.stderr));
    let st: Value = serde_json::from_slice(
        &sb.cmd().args(["status", "--json"]).output().unwrap().stdout,
    )
    .unwrap();
    let d = st["drives"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["name"] == "MyFastmail")
        .unwrap();
    assert_eq!(d["mode"], "stream");
    assert!(d["folders"].as_array().unwrap().is_empty());

    // Saved config uses cloud_root and no legacy Stream/Sync roots
    let saved: Value = serde_json::from_str(&fs::read_to_string(cfg_dir.join("config.json")).unwrap()).unwrap();
    assert!(saved.get("cloud_root").is_some());
    assert!(saved.get("mount_root").is_none());
    assert!(saved.get("local_root").is_none());

    let _ = sb.cmd().arg("stop").output();
    let _ = daemon.wait();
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
