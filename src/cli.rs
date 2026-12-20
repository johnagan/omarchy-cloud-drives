//! `cloud-drives`: command line interface for Cloud Drives.

use crate::{client, config, daemon, paths, providers, util};
use clap::{Parser, Subcommand};
use regex::Regex;
use serde_json::{Value, json};
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::time::Duration;

const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const RED: &str = "\x1b[31m";
const RESET: &str = "\x1b[0m";

fn text(val: &str) -> String {
    util::neutralize_controls(val, false)
}

fn fail(msg: &str) -> ! {
    eprintln!("{}", text(msg));
    std::process::exit(1);
}

fn styled(enabled: bool, code: &str, s: &str) -> String {
    let clean = text(s);
    if enabled && !code.is_empty() {
        format!("{code}{clean}{RESET}")
    } else {
        clean
    }
}

fn ago(ts: i64) -> String {
    if ts <= 0 {
        return "never".to_string();
    }
    let d = ((util::now_unix() as i64) - ts).max(0);
    if d < 60 {
        "just now".to_string()
    } else if d < 3600 {
        format!("{}m ago", d / 60)
    } else if d < 86400 {
        format!("{}h ago", d / 3600)
    } else {
        format!("{}d ago", d / 86400)
    }
}

fn print_status(state: &Value) {
    let tty = io::stdout().is_terminal();
    let c = |code: &str, s: &str| styled(tty, code, s);
    let eng = &state["engine"];
    let ver = state["version"].as_str().unwrap_or("");
    let rver = eng["version"].as_str().filter(|s| !s.is_empty()).unwrap_or("rclone");
    let offline_s = if state["online"].as_bool() == Some(false) {
        " · offline"
    } else {
        ""
    };
    let work_off_s = if state["settings"]["work_offline"].as_bool() == Some(true) {
        " · working offline"
    } else {
        ""
    };
    println!(
        "{}{}",
        c(BOLD, paths::APP_NAME),
        c(DIM, &format!("  {ver} · {rver}{offline_s}{work_off_s}"))
    );
    let estate = eng["state"].as_str().unwrap_or("");
    if estate != "running" {
        println!(
            "{}",
            c(
                RED,
                &format!(
                    "  engine {estate}: {}",
                    eng["error"].as_str().unwrap_or("")
                )
            )
        );
    }
    let drives = state["drives"].as_array().map(Vec::as_slice).unwrap_or(&[]);
    if drives.is_empty() {
        println!(
            "{}",
            c(
                DIM,
                "  No drives yet. Add one from the bar widget, or: cloud-drives add-oauth MyDrive drive"
            )
        );
        return;
    }

    for d in drives {
        let ms = d["mountState"].as_str().unwrap_or("");
        let mode = d["mode"].as_str().unwrap_or("stream");
        let enabled = d["enabled"].as_bool().unwrap_or(false);
        let sync_folders = d["folders"].as_array();
        let mark = if mode == "sync" {
            if !enabled {
                c(DIM, "○ sync off")
            } else if sync_folders.is_some_and(|fs| {
                fs.iter().any(|f| f["state"] == "attention" || f["state"] == "error")
            }) {
                c(RED, "✗ needs attention")
            } else if sync_folders.is_some_and(|fs| fs.iter().any(|f| f["state"] == "syncing")) {
                c(YELLOW, "◌ syncing")
            } else {
                c(GREEN, "● synced")
            }
        } else {
            match ms {
                "mounted" => c(GREEN, "● streaming"),
                "off" => c(DIM, "○ not streaming"),
                "offline" => c(DIM, "○ offline"),
                "mounting" => c(YELLOW, "◌ mounting"),
                "unmounting" => c(YELLOW, "◌ unmounting"),
                "waiting" => c(YELLOW, "◌ waiting"),
                "error" => c(RED, "✗ error"),
                "foreign" => c(RED, "✗ in use"),
                other => text(other),
            }
        };
        let quota = if d["quotaKnown"].as_bool() == Some(true) {
            format!(
                "{} of {} ({}%)",
                util::human_bytes(d["quotaUsed"].as_f64().unwrap_or(0.0)),
                util::human_bytes(d["quotaTotal"].as_f64().unwrap_or(0.0)),
                d["quotaPercent"]
            )
        } else {
            String::new()
        };
        println!(
            "\n  {} {}  {mark}  {}",
            c(BOLD, d["label"].as_str().unwrap_or("")),
            c(DIM, d["provider"].as_str().unwrap_or("")),
            c(DIM, &quota)
        );
        let up = d["uploads"].as_i64().unwrap_or(0);
        println!(
            "{}{}",
            c(DIM, &format!("    {}", d["mountPath"].as_str().unwrap_or(""))),
            if up > 0 {
                c(YELLOW, &format!("  {up} uploading"))
            } else {
                String::new()
            }
        );
        if let Some(err) = d["error"].as_str()
            && !err.is_empty()
        {
            println!("{}", c(RED, &format!("    {err}")));
        }
        if let Some(warnings) = d["warnings"].as_array() {
            for w in warnings {
                if let Some(wt) = w["text"].as_str() {
                    println!("{}", c(YELLOW, &format!("    ! {wt}")));
                }
            }
        }
        if let Some(folders) = d["folders"].as_array() {
            for f in folders {
                let st = f["state"].as_str().unwrap_or("");
                let col = match st {
                    "synced" => GREEN,
                    "syncing" | "changes" | "pending" | "waiting" => YELLOW,
                    "attention" | "error" => RED,
                    "paused" | "offline" => DIM,
                    _ => "",
                };
                let mut detail = if st == "synced" {
                    format!("synced {}", ago(f["lastSync"].as_i64().unwrap_or(0)))
                } else {
                    st.to_string()
                };
                if matches!(st, "paused" | "offline") && f["localChanges"].as_bool() == Some(true) {
                    detail = format!("{st}, changes waiting");
                } else if st == "waiting" && f["errorKind"].as_str() == Some("network") {
                    detail = "waiting for network".to_string();
                } else if st == "waiting" && f["errorKind"].as_str() == Some("busy") {
                    detail = "waiting for edits to settle".to_string();
                }
                let p = &f["progress"];
                let tot_tr = p["totalTransfers"].as_i64().unwrap_or(0);
                let checks = p["checks"].as_i64().unwrap_or(0);
                let exp = p["expectedChecks"].as_i64().unwrap_or(0);
                if st == "syncing" && tot_tr > 0 {
                    detail = format!("syncing {}/{tot_tr}", p["transfers"].as_i64().unwrap_or(0));
                } else if st == "syncing" && checks > 0 && exp > 0 {
                    let pct = ((checks * 100) / exp).min(99);
                    detail = format!("checking {pct}%");
                }
                let alias = match f["label"].as_str() {
                    Some(l) if !l.is_empty() => format!("{} ", c(BOLD, l)),
                    _ => String::new(),
                };
                let fp = f["path"].as_str().filter(|s| !s.is_empty()).unwrap_or("/");
                let fl = f["local"].as_str().unwrap_or("");
                let fid = f["id"].as_str().unwrap_or("");
                println!(
                    "    {} {alias}{} → {}  {}  {}",
                    c(DIM, "└"),
                    text(fp),
                    text(fl),
                    c(col, &detail),
                    c(DIM, fid)
                );
                if let Some(att) = f["attention"].as_str()
                    && !att.is_empty()
                {
                    println!("{}", c(RED, &format!("        {att}")));
                } else if let Some(err) = f["error"].as_str()
                    && !err.is_empty()
                {
                    println!(
                        "{}",
                        c(if st == "waiting" { DIM } else { RED }, &format!("        {err}"))
                    );
                }
                let ccount = f["conflictCount"].as_u64().unwrap_or(0);
                if ccount > 0 {
                    let names: Vec<&str> = f["conflicts"]
                        .as_array()
                        .map(|arr| arr.iter().take(3).filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    println!(
                        "{}",
                        c(
                            YELLOW,
                            &format!("        {ccount} conflict(s): {}", names.join(", "))
                        )
                    );
                }
            }
        }
    }
    println!();
}

fn run_cmd(cmd: &str, args: Value, timeout_secs: u64, quiet: bool) -> Value {
    let mut conn = match client::connect(true) {
        Ok(c) => c,
        Err(e) => fail(&format!("{}: {e}", paths::APP)),
    };
    let reply = match conn.request(cmd, args, Duration::from_secs(timeout_secs)) {
        Ok(r) => r,
        Err(e) => fail(&format!("{}: {e}", paths::APP)),
    };
    if reply["ok"].as_bool() != Some(true) {
        fail(&format!(
            "{}: {}",
            paths::APP,
            reply["error"].as_str().unwrap_or("failed")
        ));
    }
    if !quiet
        && let Some(msg) = reply["message"].as_str()
        && !msg.is_empty()
    {
        println!("{}", text(msg));
    }
    reply.get("data").cloned().unwrap_or_else(|| json!({}))
}

fn get_state() -> Value {
    let mut conn = match client::connect(true) {
        Ok(c) => c,
        Err(e) => fail(&format!("{}: {e}", paths::APP)),
    };
    match conn.first_state() {
        Ok(s) => s,
        Err(e) => fail(&format!("{}: {e}", paths::APP)),
    }
}

fn find_folder(spec: &str) -> String {
    let state = get_state();
    let expanded = paths::expand(spec).to_string_lossy().into_owned();
    if let Some(drives) = state["drives"].as_array() {
        for d in drives {
            if let Some(folders) = d["folders"].as_array() {
                for f in folders {
                    let fid = f["id"].as_str().unwrap_or("");
                    let lbl = f["label"].as_str().unwrap_or("");
                    let rspec = format!(
                        "{}:{}",
                        f["remote"].as_str().unwrap_or(""),
                        f["path"].as_str().unwrap_or("")
                    );
                    let local = f["local"].as_str().unwrap_or("");
                    if spec == fid
                        || (!lbl.is_empty() && spec == lbl)
                        || spec == rspec
                        || spec == local
                        || expanded == local
                    {
                        return fid.to_string();
                    }
                }
            }
        }
    }
    fail(&format!(
        "{}: no folder kept local matches '{spec}' (see `{} status`)",
        paths::APP,
        paths::APP
    ));
}

fn split_remote(spec: &str) -> (&str, &str) {
    match spec.split_once(':') {
        Some((r, p)) => (r, p),
        None => (spec, ""),
    }
}

fn read_secret(prompt: &str) -> String {
    if io::stdin().is_terminal() {
        rpassword::prompt_password(text(prompt))
            .unwrap_or_default()
            .trim()
            .to_string()
    } else {
        let mut line = String::new();
        let _ = io::stdin().read_line(&mut line);
        line.trim().to_string()
    }
}

fn print_client_guide(guide: &Value) {
    let tty = io::stdout().is_terminal();
    let c = |code: &str, s: &str| styled(tty, code, s);
    println!(
        "{}{}",
        c(BOLD, guide["title"].as_str().unwrap_or("")),
        c(
            DIM,
            &format!("  (about {} minutes)", guide["minutes"].as_i64().unwrap_or(5))
        )
    );
    println!("{}", text(guide["why"].as_str().unwrap_or("")));
    if let Some(steps) = guide["steps"].as_array() {
        for (i, step) in steps.iter().enumerate() {
            println!(
                "\n{}\n   {}",
                c(
                    BOLD,
                    &format!("{}. {}", i + 1, step["title"].as_str().unwrap_or(""))
                ),
                text(step["text"].as_str().unwrap_or(""))
            );
            if let Some(link) = step.get("link").and_then(Value::as_object) {
                println!(
                    "   {}: {}",
                    text(link.get("label").and_then(Value::as_str).unwrap_or("")),
                    c(GREEN, link.get("url").and_then(Value::as_str).unwrap_or(""))
                );
            }
            if let Some(copies) = step.get("copy").and_then(Value::as_array) {
                for item in copies {
                    println!(
                        "   {}: {}",
                        text(item["label"].as_str().unwrap_or("")),
                        c(YELLOW, item["value"].as_str().unwrap_or(""))
                    );
                }
            }
        }
    }
    if let Some(note) = guide["signin_note"].as_str()
        && !note.is_empty()
    {
        println!("\n{}", c(DIM, &format!("When signing in: {note}")));
    }
    println!(
        "\n{}",
        c(
            DIM,
            &format!(
                "rclone's instructions: {}",
                guide["docs"].as_str().unwrap_or("")
            )
        )
    );
}

fn ask_client(guide: &Value) -> (String, String) {
    if !io::stdin().is_terminal() {
        fail(&format!(
            "{}: pass --client-id (the secret is then read from stdin)",
            paths::APP
        ));
    }
    let ask = |spec: &Value, secret: bool| -> String {
        loop {
            let prompt = format!("{}: ", text(spec["label"].as_str().unwrap_or("Value")));
            let value = if secret {
                rpassword::prompt_password(&prompt)
                    .unwrap_or_else(|_| fail(&format!("{}: cancelled", paths::APP)))
                    .trim()
                    .to_string()
            } else {
                print!("{prompt}");
                let _ = io::stdout().flush();
                let mut line = String::new();
                if io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
                    fail(&format!("{}: cancelled", paths::APP));
                }
                line.trim().to_string()
            };
            if value.is_empty() {
                fail(&format!("{}: cancelled", paths::APP));
            }
            if let Some(rej) = spec["reject"].as_str()
                && Regex::new(rej).is_ok_and(|re| re.is_match(&value))
            {
                eprintln!("  {}", text(spec["reject_error"].as_str().unwrap_or("Invalid")));
            } else if let Some(pat) = spec["pattern"].as_str()
                && !Regex::new(pat).is_ok_and(|re| re.is_match(&value))
            {
                eprintln!("  {}", text(spec["error"].as_str().unwrap_or("Invalid")));
            } else {
                return value;
            }
        }
    };
    println!();
    (ask(&guide["id"], false), ask(&guide["secret"], true))
}

fn cmd_service(action: &str) {
    let unit = paths::systemd_unit_file();
    if action == "install" {
        if let Some(parent) = unit.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let exe = client::current_binary();
        let body = format!(
            "[Unit]\n\
Description={} (stream and keep-local cloud drives)\n\
After=graphical-session.target network-online.target\n\n\
[Service]\n\
Type=simple\n\
ExecStart={} daemon\n\
KillMode=mixed\n\
TimeoutStopSec=45\n\
Restart=on-failure\n\
RestartSec=5\n\n\
[Install]\n\
WantedBy=default.target\n",
            paths::APP_NAME,
            exe.display()
        );
        if let Err(e) = fs::write(&unit, body) {
            fail(&format!("{}: could not write {}: {e}", paths::APP, unit.display()));
        }
        if client::is_running().unwrap_or(false) {
            run_cmd("shutdown", json!({}), 30, true);
            std::thread::sleep(Duration::from_secs(1));
        }
        let _ = client::systemctl(&["daemon-reload"]);
        let _ = client::systemctl(&["enable", "--now", client::UNIT]);
        println!("Installed and started {}", text(&unit.to_string_lossy()));
    } else if action == "uninstall" {
        let _ = client::systemctl(&["disable", "--now", client::UNIT]);
        let _ = fs::remove_file(&unit);
        let _ = client::systemctl(&["daemon-reload"]);
        println!("Removed the systemd unit; the widget will start the daemon on demand");
    }
}

#[derive(Parser)]
#[command(
    name = "cloud-drives",
    version = env!("CARGO_PKG_VERSION"),
    about = "Stream cloud drives and keep chosen folders on this device."
)]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Drives, folders kept local and their state
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Run the background service in the foreground (or --ensure it runs in the background)
    Daemon {
        #[arg(long)]
        ensure: bool,
        #[arg(short, long)]
        verbose: bool,
    },
    /// Stop the background service (unmounts drives)
    Stop,
    /// Print state updates as JSON lines
    Watch,
    /// Authenticated JSON connection for the bar widget
    Bridge,
    /// Connection mode for a drive: stream (on demand) or sync (keep local copy)
    Mode {
        remote: String,
        #[arg(value_parser = ["stream", "sync"])]
        mode: String,
    },
    /// Stream (mount) a drive, or stop streaming it
    Stream {
        remote: String,
        #[arg(default_value = "on", value_parser = ["on", "off"])]
        state: String,
        #[arg(long)]
        force: bool,
    },
    /// Same as: stream REMOTE on
    Mount { remote: String },
    /// Same as: stream REMOTE off
    Unmount {
        remote: String,
        #[arg(long)]
        force: bool,
    },
    /// Retry mounting a drive now
    Retry { remote: String },
    /// Unmount another program's mount at a drive's location and stream it here
    Takeover { remote: String },
    /// Stream every drive, or none
    StreamAll {
        #[arg(value_parser = ["on", "off"])]
        state: String,
    },
    /// Keep a cloud folder on this device (two-way sync)
    Keep {
        spec: String,
        #[arg(default_value = "")]
        local: String,
    },
    /// Stop keeping a folder local (local files stay unless --delete-local)
    Unkeep {
        folder: String,
        #[arg(long)]
        delete_local: bool,
    },
    /// Sync folders kept local now
    Sync {
        #[arg(default_value = "")]
        folder: String,
    },
    /// Pause syncing folders, keeping just these offline
    Pause {
        #[arg(required = true)]
        folder: Vec<String>,
    },
    /// Resume syncing folders, catching up at once
    Resume {
        #[arg(required = true)]
        folder: Vec<String>,
    },
    /// Work offline: drives disconnect and folders stop until turned off
    Offline {
        #[arg(value_parser = ["on", "off"])]
        state: Option<String>,
    },
    /// Act on a folder that needs attention
    Resolve {
        folder: String,
        #[arg(value_parser = ["force", "resync", "dismiss"])]
        action: String,
    },
    /// List the folders inside REMOTE:PATH
    Browse { spec: String },
    /// Size of REMOTE:PATH
    Size { spec: String },
    /// Connect a drive through browser sign-in
    AddOauth {
        name: String,
        #[arg(value_parser = ["drive", "onedrive", "dropbox", "box", "pcloud"])]
        provider: String,
        #[arg(long)]
        own_client: bool,
        #[arg(long, default_value = "")]
        client_id: String,
        #[arg(long)]
        client_secret_stdin: bool,
        #[arg(long, default_value = "")]
        mount_path: String,
        #[arg(long, default_value = "stream", value_parser = ["stream", "sync"])]
        mode: String,
        #[arg(long)]
        no_stream: bool,
    },
    /// How to create your own OAuth client
    ClientGuide {
        #[arg(value_parser = ["drive", "dropbox", "onedrive", "box", "pcloud"])]
        provider: String,
    },
    /// Connect Fastmail, iCloud Drive, Umbrel, Nextcloud, WebDAV, S3 or Proton (options as JSON on stdin)
    AddCredentials {
        name: String,
        #[arg(value_parser = ["fastmail", "iclouddrive", "umbrel", "nextcloud", "webdav", "s3", "protondrive"])]
        provider: String,
        #[arg(long, default_value = "")]
        mount_path: String,
        #[arg(long, default_value = "stream", value_parser = ["stream", "sync"])]
        mode: String,
        #[arg(long)]
        no_stream: bool,
    },
    /// Use your own OAuth client for a drive
    SetClientId {
        remote: String,
        #[arg(long, default_value = "")]
        client_id: String,
    },
    /// Sign in to a drive again
    Reconnect { remote: String },
    /// Remove a drive's account (local copies stay)
    Remove {
        remote: String,
        #[arg(short, long)]
        yes: bool,
    },
    /// Display name for a drive
    Label { remote: String, label: String },
    /// Display name for a folder kept local (empty: its own name)
    Alias {
        folder: String,
        #[arg(default_value = "")]
        alias: String,
    },
    /// Never-synced patterns: the global list, or a folder's own
    Exclude {
        #[arg(default_value = "")]
        folder: String,
        #[arg(long = "add")]
        add: Vec<String>,
        #[arg(long = "remove")]
        remove: Vec<String>,
        #[arg(long = "global")]
        use_global: bool,
    },
    /// Where a drive is mounted (empty: default)
    SetPath { remote: String, path: String },
    /// Show or change settings
    Config {
        key: Option<String>,
        value: Option<String>,
    },
    /// Recent rclone (or daemon) log lines
    Log {
        #[arg(short = 'n', long, default_value_t = 80)]
        lines: u64,
        #[arg(long)]
        daemon: bool,
    },
    /// Open a drive (or the cloud folder) in the file manager
    Open {
        #[arg(default_value = "")]
        remote: String,
    },
    /// Install/uninstall a systemd user unit so the daemon starts at login
    Service {
        #[arg(value_parser = ["install", "uninstall"])]
        action: String,
    },
}

pub fn run() {
    let cli = Cli::parse();
    let cmd = cli.cmd.unwrap_or(Cmd::Status { json: false });

    match cmd {
        Cmd::Daemon { ensure, verbose } => {
            if ensure {
                match client::start(Duration::from_secs(15)) {
                    Ok(how) => {
                        if how == "running" {
                            println!("{} daemon is running", paths::APP);
                        } else {
                            println!("{} daemon started ({how})", paths::APP);
                        }
                    }
                    Err(e) => fail(&format!("{}: {e}", paths::APP)),
                }
                return;
            }
            std::process::exit(daemon::run_main(verbose));
        }
        Cmd::Bridge => {
            if let Err(e) = client::bridge() {
                fail(&format!("{}: {e}", paths::APP));
            }
        }
        Cmd::Status { json: as_json } => {
            let state = get_state();
            if as_json {
                println!("{}", serde_json::to_string_pretty(&state).unwrap());
            } else {
                print_status(&state);
            }
        }
        Cmd::Stop => match client::is_running() {
            Ok(false) => println!("{} daemon is not running", paths::APP),
            Ok(true) => {
                run_cmd("shutdown", json!({}), 60, false);
            }
            Err(e) => fail(&format!("{}: {e}", paths::APP)),
        },
        Cmd::Watch => {
            let mut conn = match client::connect(true) {
                Ok(c) => c,
                Err(e) => fail(&format!("{}: {e}", paths::APP)),
            };
            conn.set_timeout(None);
            if let Some(ref st) = conn.state {
                println!("{}", serde_json::to_string(st).unwrap());
            }
            while let Ok(msg) = conn.read_message() {
                if msg["type"].as_str() == Some("state") {
                    println!("{}", serde_json::to_string(&msg["data"]).unwrap());
                }
            }
        }
        Cmd::Mode { remote, mode } => {
            run_cmd(
                "set_drive",
                json!({ "remote": remote, "mode": mode, "enabled": true }),
                60,
                false,
            );
        }
        Cmd::Stream {
            remote,
            state,
            force,
        } => {
            run_cmd(
                "stream",
                json!({ "remote": remote, "on": state == "on", "force": force }),
                600,
                false,
            );
        }
        Cmd::Mount { remote } => {
            run_cmd(
                "stream",
                json!({ "remote": remote, "on": true, "force": false }),
                600,
                false,
            );
        }
        Cmd::Unmount { remote, force } => {
            run_cmd(
                "stream",
                json!({ "remote": remote, "on": false, "force": force }),
                600,
                false,
            );
        }
        Cmd::Retry { remote } => {
            run_cmd("retry", json!({ "remote": remote }), 600, false);
        }
        Cmd::Takeover { remote } => {
            run_cmd("takeover", json!({ "remote": remote }), 600, false);
        }
        Cmd::StreamAll { state } => {
            run_cmd("stream_all", json!({ "on": state == "on" }), 600, false);
        }
        Cmd::Keep { spec, local } => {
            let (remote, path) = split_remote(&spec);
            run_cmd(
                "add_folder",
                json!({ "remote": remote, "path": path, "local": local }),
                600,
                false,
            );
        }
        Cmd::Unkeep {
            folder,
            delete_local,
        } => {
            let fid = find_folder(&folder);
            run_cmd(
                "remove_folder",
                json!({ "id": fid, "delete_local": delete_local }),
                600,
                false,
            );
        }
        Cmd::Sync { folder } => {
            let args = if folder.is_empty() {
                json!({})
            } else {
                json!({ "id": find_folder(&folder) })
            };
            run_cmd("sync_now", args, 600, false);
        }
        Cmd::Pause { folder } => {
            for f in folder {
                let fid = find_folder(&f);
                run_cmd("pause_folder", json!({ "id": fid, "paused": true }), 600, false);
            }
        }
        Cmd::Resume { folder } => {
            for f in folder {
                let fid = find_folder(&f);
                run_cmd("pause_folder", json!({ "id": fid, "paused": false }), 600, false);
            }
        }
        Cmd::Offline { state } => match state {
            Some(s) => {
                run_cmd(
                    "set_setting",
                    json!({ "key": "work_offline", "value": s == "on" }),
                    600,
                    false,
                );
            }
            None => {
                let on = get_state()["settings"]["work_offline"]
                    .as_bool()
                    .unwrap_or(false);
                println!("Work offline is {}", if on { "on" } else { "off" });
            }
        },
        Cmd::Resolve { folder, action } => {
            let fid = find_folder(&folder);
            run_cmd("resolve", json!({ "id": fid, "action": action }), 600, false);
        }
        Cmd::Browse { spec } => {
            let (remote, path) = split_remote(&spec);
            let data = run_cmd("browse", json!({ "remote": remote, "path": path }), 600, true);
            if let Some(dirs) = data["dirs"].as_array() {
                for d in dirs {
                    let p = d["path"].as_str().unwrap_or("");
                    let sfx = if d["kept"].as_bool() == Some(true) {
                        "  [kept local]"
                    } else {
                        ""
                    };
                    println!("{}{sfx}", text(p));
                }
            }
        }
        Cmd::Size { spec } => {
            let (remote, path) = split_remote(&spec);
            let data = run_cmd(
                "folder_size",
                json!({ "remote": remote, "path": path, "timeout": 600 }),
                660,
                true,
            );
            println!(
                "{} files, {}",
                data["count"].as_i64().unwrap_or(0),
                util::human_bytes(data["bytes"].as_f64().unwrap_or(0.0))
            );
        }
        Cmd::ClientGuide { provider } => {
            let Some(guide) = providers::client_guide(&provider) else {
                fail(&format!(
                    "{}: rclone has no own-client setup for {provider}",
                    paths::APP
                ));
            };
            print_client_guide(&guide);
        }
        Cmd::AddOauth {
            name,
            provider,
            own_client,
            client_id,
            client_secret_stdin,
            mount_path,
            mode,
            no_stream,
        } => {
            let guide = providers::client_guide(&provider);
            let (cid, csec) = if own_client {
                let Some(ref g) = guide else {
                    fail(&format!(
                        "{}: rclone has no own-client setup for {provider}",
                        paths::APP
                    ));
                };
                print_client_guide(g);
                ask_client(g)
            } else if client_secret_stdin {
                (client_id, read_secret("OAuth client secret: "))
            } else {
                if let Some(ref g) = guide
                    && g["required"].as_bool() == Some(true)
                    && client_id.is_empty()
                {
                    eprintln!(
                        "Note: {} needs your own client; rclone's shared one is throttled and retiring. Add --own-client for a guided setup.",
                        g["name"].as_str().unwrap_or(&provider)
                    );
                }
                (client_id, String::new())
            };
            eprintln!("Opening your browser to sign in…");
            run_cmd(
                "add_oauth",
                json!({
                    "name": name,
                    "provider": provider,
                    "client_id": cid,
                    "client_secret": csec,
                    "mount_path": mount_path,
                    "mode": mode,
                    "enabled": !no_stream,
                    "stream": !no_stream,
                }),
                400,
                false,
            );
        }
        Cmd::AddCredentials {
            name,
            provider,
            mount_path,
            mode,
            no_stream,
        } => {
            if io::stdin().is_terminal() {
                if provider == "fastmail" {
                    eprintln!(
                        "Paste the options as JSON (e.g. {{\"user\": \"you@fastmail.com\", \"pass\": \"<app-password>\"}}), then Ctrl-D:"
                    );
                } else {
                    eprintln!(
                        "Paste the options as JSON (e.g. {{\"url\": \"...\", \"user\": \"...\", \"pass\": \"...\"}}), then Ctrl-D:"
                    );
                }
            }
            let mut raw = String::new();
            let _ = io::stdin().read_to_string(&mut raw);
            let options: Value = if raw.trim().is_empty() {
                json!({})
            } else {
                match serde_json::from_str(raw.trim()) {
                    Ok(v) => v,
                    Err(_) => fail(&format!("{}: options must be JSON", paths::APP)),
                }
            };
            run_cmd(
                "add_credentials",
                json!({
                    "name": name,
                    "provider": provider,
                    "options": options,
                    "mount_path": mount_path,
                    "mode": mode,
                    "enabled": !no_stream,
                    "stream": !no_stream,
                }),
                600,
                false,
            );
        }
        Cmd::SetClientId { remote, client_id } => {
            let (cid, csec) = if !client_id.is_empty() {
                (client_id, read_secret("OAuth client secret: "))
            } else {
                let data = run_cmd("client_guide", json!({ "remote": remote }), 60, true);
                let guide = &data["guide"];
                print_client_guide(guide);
                ask_client(guide)
            };
            eprintln!("Opening your browser to sign in with your own client…");
            run_cmd(
                "set_client_id",
                json!({ "remote": remote, "client_id": cid, "client_secret": csec }),
                400,
                false,
            );
        }
        Cmd::Reconnect { remote } => {
            eprintln!("Opening your browser to sign in…");
            run_cmd("reconnect", json!({ "remote": remote }), 400, false);
        }
        Cmd::Remove { remote, yes } => {
            if !yes {
                print!(
                    "Remove the account '{}'? Local copies stay. [y/N] ",
                    text(&remote)
                );
                let _ = io::stdout().flush();
                let mut line = String::new();
                if io::stdin().read_line(&mut line).unwrap_or(0) == 0 {
                    fail(&format!(
                        "{}: pass --yes to remove without a prompt",
                        paths::APP
                    ));
                }
                let ans = line.trim().to_lowercase();
                if ans != "y" && ans != "yes" {
                    return;
                }
            }
            run_cmd("remove_remote", json!({ "remote": remote }), 600, false);
        }
        Cmd::Label { remote, label } => {
            run_cmd("set_drive", json!({ "remote": remote, "label": label }), 60, false);
        }
        Cmd::Alias { folder, alias } => {
            let fid = find_folder(&folder);
            run_cmd("set_folder", json!({ "id": fid, "label": alias }), 60, false);
        }
        Cmd::Exclude {
            folder,
            add,
            remove,
            use_global,
        } => {
            let state = get_state();
            let fid = if folder.is_empty() {
                String::new()
            } else {
                find_folder(&folder)
            };
            let folder_val = state["drives"]
                .as_array()
                .and_then(|ds| {
                    ds.iter().find_map(|d| {
                        d["folders"].as_array().and_then(|fs| {
                            fs.iter().find(|f| f["id"].as_str() == Some(&fid))
                        })
                    })
                })
                .cloned()
                .unwrap_or_else(|| json!({}));

            let own: Vec<String> = folder_val["excludes"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            let global_list: Vec<String> = state["filters"]["excludes"]
                .as_array()
                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
                .unwrap_or_default();
            let current = if own.is_empty() { &global_list } else { &own };

            let patterns: Vec<String> = if use_global {
                Vec::new()
            } else if !add.is_empty() || !remove.is_empty() {
                let mut pats: Vec<String> = current
                    .iter()
                    .filter(|p| !remove.contains(p))
                    .cloned()
                    .collect();
                for p in add {
                    if !pats.contains(&p) {
                        pats.push(p);
                    }
                }
                pats
            } else {
                let src = if own.is_empty() {
                    "the global list"
                } else {
                    "its own list"
                };
                if !fid.is_empty() {
                    let fname = folder_val["name"].as_str().unwrap_or(&fid);
                    println!("{} uses {src}:", text(fname));
                }
                for p in current {
                    println!("  {}", text(p));
                }
                return;
            };

            let args = if fid.is_empty() {
                json!({ "patterns": patterns })
            } else {
                json!({ "id": fid, "patterns": patterns })
            };
            run_cmd("set_excludes", args, 60, false);
        }
        Cmd::SetPath { remote, path } => {
            run_cmd("set_drive", json!({ "remote": remote, "mount_path": path }), 60, false);
        }
        Cmd::Config { key, value } => {
            if let (Some(k), Some(v)) = (key.as_deref(), value.as_deref()) {
                run_cmd("set_setting", json!({ "key": k, "value": v }), 60, false);
            } else {
                let settings = get_state()["settings"].clone();
                if let Some(k) = key {
                    println!("{}", text(&settings[&k].to_string()));
                } else {
                    println!("{}", serde_json::to_string_pretty(&settings).unwrap());
                }
            }
        }
        Cmd::Log { lines, daemon } => {
            let source = if daemon { "daemon" } else { "rclone" };
            let data = run_cmd("log", json!({ "lines": lines, "source": source }), 60, true);
            if let Some(arr) = data["lines"].as_array() {
                for l in arr {
                    if let Some(s) = l.as_str() {
                        println!("{}", text(s));
                    }
                }
            }
        }
        Cmd::Open { remote } => {
            let state = get_state();
            let mut target = state["cloudRoot"]
                .as_str()
                .or_else(|| state["mountRoot"].as_str())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    paths::expand(&config::Config::default().cloud_root)
                        .to_string_lossy()
                        .into_owned()
                });
            if !remote.is_empty()
                && let Some(drives) = state["drives"].as_array()
            {
                for d in drives {
                    if d["name"].as_str() == Some(&remote)
                        || d["label"].as_str() == Some(&remote)
                    {
                        if let Some(mp) = d["mountPath"].as_str() {
                            target = mp.to_string();
                        }
                    }
                }
            }
            let opener = if let Some(gio) = util::which("gio") {
                Some((gio, vec!["open".to_string()]))
            } else {
                util::which("xdg-open").map(|xdg| (xdg, Vec::new()))
            };
            if let Some((bin, mut args)) = opener {
                args.push(target);
                let mut cmd = Command::new(bin);
                cmd.args(args)
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                unsafe {
                    cmd.pre_exec(|| {
                        libc::setsid();
                        Ok(())
                    });
                }
                let _ = cmd.spawn();
            } else {
                println!("{}", text(&target));
            }
        }
        Cmd::Service { action } => cmd_service(&action),
    }
}
