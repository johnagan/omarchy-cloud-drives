//! Commands for adding, reconnecting, configuring OAuth clients, and removing accounts.
//! Includes first-class Fastmail Files (WebDAV) integration.

use crate::daemon::types::{AuthState, UserError, clean_remote_name};
use crate::daemon::Daemon;
use crate::{cloud_api, config, paths, providers, util};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

impl Daemon {
    pub async fn cmd_client_guide(&self, args: &Value) -> Result<Value, UserError> {
        let rtype = {
            let st = self.state.lock().unwrap();
            if args
                .get("remote")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.is_empty())
            {
                let name = Self::drive_name_from_args(&st, args)?;
                st.remotes[&name].rtype.clone()
            } else {
                args.get("provider")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            }
        };
        let Some(guide) = providers::client_guide(&rtype) else {
            return Err(UserError::new(
                "rclone has no own-client setup for this kind of drive",
            ));
        };
        Ok(json!({ "guide": guide }))
    }

    pub async fn cmd_dismiss_hint(&self, args: &Value) -> Result<Value, UserError> {
        {
            let mut st = self.state.lock().unwrap();
            let name = Self::drive_name_from_args(&st, args)?;
            let code = args.get("code").and_then(Value::as_str).unwrap_or("");
            let valid = st.remotes[&name]
                .warnings
                .iter()
                .any(|w| w.code == code && w.dismissible);
            if !valid {
                return Err(UserError::new("That suggestion can't be hidden"));
            }
            let rc = Self::remote_cfg_mut(&mut st, &name);
            if !rc.hidden_hints.iter().any(|h| h == code) {
                rc.hidden_hints.push(code.to_string());
                rc.hidden_hints.sort();
            }
            Self::save_cfg_locked(&st);
        }
        self.mark();
        Ok(json!({}))
    }

    async fn authorize(
        self: &Arc<Self>,
        rtype: &str,
        client_id: &str,
        client_secret: &str,
    ) -> Result<String, UserError> {
        let rclone_bin = self
            .state
            .lock()
            .unwrap()
            .rclone_bin
            .clone()
            .ok_or_else(|| UserError::new("rclone is not installed"))?;

        let parent_pid = unsafe { libc::getpid() };
        let mut cmd = Command::new(&rclone_bin);
        cmd.args(["authorize", rtype])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Secrets travel via process environment (private to this user), never in argv.
        if !client_id.is_empty() {
            cmd.env(format!("RCLONE_{}_CLIENT_ID", rtype.to_uppercase()), client_id);
        }
        if !client_secret.is_empty() {
            cmd.env(
                format!("RCLONE_{}_CLIENT_SECRET", rtype.to_uppercase()),
                client_secret,
            );
        }
        unsafe {
            cmd.pre_exec(move || util::set_pdeathsig(parent_pid));
        }

        let mut child = cmd
            .spawn()
            .map_err(|e| UserError::new(format!("Could not run rclone authorize: {e}")))?;

        let mut stdout_pipe = child.stdout.take().unwrap();
        let stderr_pipe = child.stderr.take().unwrap();
        *self.auth_proc.lock().await = Some(child);

        let d_err = Arc::clone(self);
        let stderr_task = tokio::spawn(async move {
            static URL_RE: OnceLock<Regex> = OnceLock::new();
            let url_re =
                URL_RE.get_or_init(|| Regex::new(r"https?://127\.0\.0\.1:\d+/auth\S*").unwrap());
            let mut reader = BufReader::new(stderr_pipe);
            let mut line = String::new();
            let mut tail: Vec<String> = Vec::new();
            while let Ok(n) = reader.read_line(&mut line).await {
                if n == 0 {
                    break;
                }
                let text = line.trim().to_string();
                if let Some(m) = url_re.find(&text) {
                    d_err.state.lock().unwrap().auth.url = m.as_str().to_string();
                    d_err.mark();
                }
                tail.push(text);
                if tail.len() > 20 {
                    tail.drain(..tail.len() - 20);
                }
                line.clear();
            }
            tail
        });

        let stdout_task = tokio::spawn(async move {
            let mut out = Vec::new();
            let mut buf = [0u8; 64 * 1024];
            while let Ok(n) = stdout_pipe.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                if out.len() < (1 << 20) {
                    let take = ((1 << 20) - out.len()).min(n);
                    out.extend_from_slice(&buf[..take]);
                }
            }
            out
        });

        let wait_fut = async {
            loop {
                let done = {
                    let mut guard = self.auth_proc.lock().await;
                    match guard.as_mut() {
                        Some(c) => match c.try_wait() {
                            Ok(Some(status)) => Some(status),
                            Ok(None) => None,
                            Err(_) => return None,
                        },
                        None => return None,
                    }
                };
                if let Some(status) = done {
                    return Some(status);
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };

        let status = match tokio::time::timeout(Duration::from_secs(300), wait_fut).await {
            Ok(st) => st,
            Err(_) => {
                if let Some(ref mut c) = *self.auth_proc.lock().await {
                    let _ = c.kill().await;
                }
                *self.auth_proc.lock().await = None;
                return Err(UserError::new("Sign-in timed out. Please try again."));
            }
        };
        *self.auth_proc.lock().await = None;

        let stdout_bytes = stdout_task.await.unwrap_or_default();
        let stderr_tail = stderr_task.await.unwrap_or_default();

        let Some(status) = status else {
            return Err(UserError::new("Sign-in cancelled"));
        };
        if !status.success() {
            use std::os::unix::process::ExitStatusExt;
            if matches!(status.signal(), Some(libc::SIGTERM) | Some(libc::SIGKILL)) {
                return Err(UserError::new("Sign-in cancelled"));
            }
            let joined = stderr_tail.join("\n");
            let msg = util::redact(&util::clean_error(&joined, 300), &[client_secret]);
            return Err(UserError::new(format!(
                "Sign-in failed: {}",
                if msg.is_empty() {
                    "rclone authorize exited with an error"
                } else {
                    &msg
                }
            )));
        }

        let stdout_str = String::from_utf8_lossy(&stdout_bytes);
        static TOK_RE: OnceLock<Regex> = OnceLock::new();
        let tok_re = TOK_RE
            .get_or_init(|| Regex::new(r#"(?s)\{[^\{]*"access_token"[^\}]*\}"#).unwrap());
        let Some(m) = tok_re.find(&stdout_str) else {
            return Err(UserError::new("The browser sign-in did not return a token"));
        };
        Ok(m.as_str().trim().to_string())
    }

    async fn token_extras(&self, rtype: &str, token: &str) -> Map<String, Value> {
        let mut extras = Map::new();
        if rtype == "pcloud"
            && let Some(host) = cloud_api::resolve_pcloud_host(token).await
        {
            extras.insert("hostname".into(), Value::String(host));
        }
        extras
    }

    fn begin_auth(&self, remote: &str) -> Result<(), UserError> {
        {
            let mut st = self.state.lock().unwrap();
            if st.auth.busy {
                return Err(UserError::new("Another sign-in is already in progress"));
            }
            st.auth = AuthState {
                busy: true,
                waiting: true,
                remote: remote.to_string(),
                ..Default::default()
            };
        }
        self.mark();
        Ok(())
    }

    fn set_auth_prompt(&self, remote: &str, prompt_state: &str, prompt_help: &str) {
        {
            let mut st = self.state.lock().unwrap();
            st.auth = AuthState {
                busy: false,
                waiting: false,
                prompt_state: prompt_state.to_string(),
                prompt_help: prompt_help.to_string(),
                remote: remote.to_string(),
                ..Default::default()
            };
        }
        self.mark();
    }

    fn end_auth(&self, error: &str, success: &str) {
        {
            let mut st = self.state.lock().unwrap();
            let remote = st.auth.remote.clone();
            st.auth = AuthState {
                busy: false,
                waiting: false,
                error: error.to_string(),
                success: success.to_string(),
                remote,
                ..Default::default()
            };
        }
        self.mark();
    }

    pub async fn cmd_cancel_auth(&self) -> Result<Value, UserError> {
        let mut guard = self.auth_proc.lock().await;
        if let Some(ref mut c) = *guard
            && c.try_wait().ok().flatten().is_none()
            && let Some(pid) = c.id()
        {
            unsafe {
                libc::kill(pid as libc::pid_t, libc::SIGTERM);
            }
        }
        Ok(json!({ "message": "Cancelled" }))
    }

    pub async fn cmd_dismiss_auth(&self) -> Result<Value, UserError> {
        let mut st = self.state.lock().unwrap();
        if !st.auth.busy {
            st.auth = AuthState::default();
        }
        Ok(json!({}))
    }

    fn register_new_remote(&self, name: &str, mode: &str, enabled: bool, mount_path: &str) {
        let mut st = self.state.lock().unwrap();
        let default_mp = Self::cloud_root_of(&st).join(name);
        let mp = if !mount_path.is_empty() && paths::expand(mount_path) != default_mp {
            Some(mount_path.to_string())
        } else {
            None
        };
        let sync_mode = mode == "sync";
        let mut folders = Vec::new();
        if sync_mode {
            let local = mp
                .clone()
                .unwrap_or_else(|| default_mp.to_string_lossy().into_owned());
            folders.push(crate::config::FolderSpec {
                id: config::new_id(),
                path: String::new(),
                local,
                paused: false,
                label: None,
                excludes: None,
            });
        }
        st.cfg.remotes.insert(
            name.to_string(),
            crate::config::RemoteConfig {
                mode: Some(if sync_mode {
                    "sync".to_string()
                } else {
                    "stream".to_string()
                }),
                enabled: Some(enabled),
                stream: None,
                mount_path: mp,
                folders,
                ..Default::default()
            },
        );
        Self::save_cfg_locked(&st);
    }

    pub async fn cmd_add_oauth(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let provider_id = args.get("provider").and_then(Value::as_str).unwrap_or("");
        let Some(meta) = providers::provider_by_id(provider_id) else {
            return Err(UserError::new("That provider doesn't use browser sign-in"));
        };
        if meta.auth != "oauth" {
            return Err(UserError::new("That provider doesn't use browser sign-in"));
        }
        let default_name = meta.name.replace(' ', "");
        let raw_name = args
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&default_name);
        let name = clean_remote_name(raw_name)?;

        {
            let st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
            if st.remotes.contains_key(&name) {
                return Err(UserError::new(format!("A drive named '{name}' already exists")));
            }
        }

        let client_id = args
            .get("client_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let client_secret = args
            .get("client_secret")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let rtype = meta.rclone_type.clone();

        if !client_id.is_empty() || !client_secret.is_empty() {
            if !providers::has_client_guide(&rtype) {
                return Err(UserError::new(
                    "rclone has no own-client setup for this kind of drive",
                ));
            }
            if let Some(problem) = providers::check_client(&rtype, &client_id, &client_secret) {
                return Err(UserError::with_code(problem, "bad_client"));
            }
        }

        self.begin_auth(&name)?;
        let res = async {
            let token = self.authorize(&rtype, &client_id, &client_secret).await?;
            let mut params = Map::new();
            params.insert("token".into(), Value::String(token.clone()));
            params.insert("config_refresh_token".into(), Value::String("false".into()));
            for (k, v) in self.token_extras(&rtype, &token).await {
                params.insert(k, v);
            }
            if !client_id.is_empty() {
                params.insert("client_id".into(), Value::String(client_id.clone()));
            }
            if !client_secret.is_empty() {
                params.insert("client_secret".into(), Value::String(client_secret.clone()));
            }
            if rtype == "drive" {
                params.insert("scope".into(), Value::String("drive".into()));
            }
            if rtype == "onedrive" {
                let (drive_id, drive_type) = cloud_api::resolve_onedrive(&token).await;
                if let Some(did) = drive_id {
                    params.insert("drive_id".into(), Value::String(did));
                    params.insert(
                        "drive_type".into(),
                        Value::String(drive_type.unwrap_or_else(|| "personal".to_string())),
                    );
                }
            }

            if let Err(e) = self
                .rc(
                    "config/create",
                    json!({
                        "name": name,
                        "type": rtype,
                        "parameters": params,
                        "opt": { "nonInteractive": true, "obscure": true },
                    }),
                    60.0,
                    None,
                )
                .await
            {
                return Err(UserError::new(format!(
                    "Could not save the account: {}",
                    util::redact(&util::clean_error(&e.message, 300), &[&client_secret, &token])
                )));
            }

            let mode = args.get("mode").and_then(Value::as_str).unwrap_or("stream");
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .or_else(|| args.get("stream").and_then(Value::as_bool))
                .unwrap_or(true);
            let mount_path = args
                .get("mount_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            self.register_new_remote(&name, mode, enabled, mount_path);
            self.load_remotes().await;

            let d = Arc::clone(self);
            let n_c = name.clone();
            let sync = mode == "sync";
            tokio::spawn(async move {
                if sync {
                    d.wake_scheduler();
                } else {
                    d.reconcile_drive(&n_c, true, false).await;
                }
            });
            Ok(json!({ "remote": name, "message": format!("Connected {name}") }))
        }
        .await;

        match res {
            Ok(val) => {
                self.end_auth("", &format!("Connected {name}"));
                Ok(val)
            }
            Err(e) => {
                self.end_auth(&e.message, "");
                Err(e)
            }
        }
    }

    pub async fn cmd_add_credentials(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let provider_id = args.get("provider").and_then(Value::as_str).unwrap_or("");
        let Some(meta) = providers::provider_by_id(provider_id) else {
            return Err(UserError::new("That provider doesn't use a login form"));
        };
        if meta.auth != "credentials" {
            return Err(UserError::new("That provider doesn't use a login form"));
        }
        let default_name = meta.name.replace(' ', "");
        let raw_name = args
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&default_name);
        let name = clean_remote_name(raw_name)?;

        {
            let st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
            if st.remotes.contains_key(&name) {
                return Err(UserError::new(format!("A drive named '{name}' already exists")));
            }
        }

        let mut opts: HashMap<String, String> = HashMap::new();
        if let Some(obj) = args.get("options").and_then(Value::as_object) {
            for (k, v) in obj {
                if !v.is_null() {
                    let s = match v {
                        Value::String(s) => s.trim().to_string(),
                        other => other.to_string(),
                    };
                    opts.insert(k.clone(), s);
                }
            }
        }

        let mut params: HashMap<String, String> = HashMap::new();
        let rtype = meta.rclone_type.clone();

        match provider_id {
            "fastmail" => {
                let user = opts.get("user").cloned().unwrap_or_default();
                let pass = opts.get("pass").cloned().unwrap_or_default();
                if user.is_empty() || pass.is_empty() {
                    return Err(UserError::new(
                        "Fastmail email and app password are required",
                    ));
                }
                let raw_url = opts.get("url").cloned().unwrap_or_default();
                let url = if raw_url.is_empty() {
                    "https://myfiles.fastmail.com/".to_string()
                } else if raw_url.starts_with("https://") || raw_url.starts_with("http://") {
                    raw_url
                } else {
                    let sub = raw_url.trim_start_matches('/');
                    format!("https://myfiles.fastmail.com/{sub}")
                };
                params.insert("url".into(), url);
                params.insert("vendor".into(), "fastmail".into());
                params.insert("user".into(), user);
                params.insert("pass".into(), pass);
            }
            "iclouddrive" => {
                let apple_id = opts.get("apple_id").cloned().unwrap_or_default();
                let password = opts.get("password").cloned().unwrap_or_default();
                if apple_id.is_empty() || password.is_empty() {
                    return Err(UserError::new("Apple ID and password are required"));
                }
                let service = opts
                    .get("service")
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| "drive".to_string());
                params.insert("apple_id".into(), apple_id);
                params.insert("password".into(), password);
                params.insert("service".into(), service);
            }
            "umbrel" => {
                let host = opts
                    .get("host")
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| "umbrel.local".to_string());
                let user = opts
                    .get("user")
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| "umbrel".to_string());
                let port = opts
                    .get("port")
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| "22".to_string());
                let pass = opts.get("pass").cloned().unwrap_or_default();
                let key_file = opts.get("key_file").cloned().unwrap_or_default();

                let valid_token = |s: &str| {
                    !s.is_empty()
                        && !s.starts_with('-')
                        && s.chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':'))
                };
                if !valid_token(&host) {
                    return Err(UserError::new("Enter a valid Umbrel hostname or IP"));
                }
                if !valid_token(&user) {
                    return Err(UserError::new("Enter a valid SSH username"));
                }
                let port_num: u16 = port
                    .parse()
                    .map_err(|_| UserError::new("Port must be a number between 1 and 65535"))?;

                params.insert("description".into(), "umbrel".into());
                if pass.is_empty() {
                    // Use the system ssh binary so .local mDNS, ~/.ssh/config, keys, and ssh-agent work natively.
                    let mut ssh_cmd = String::from("ssh -o BatchMode=yes -o ServerAliveInterval=20");
                    if port_num != 22 {
                        ssh_cmd.push_str(&format!(" -p {port_num}"));
                    }
                    if !key_file.is_empty() {
                        let expanded = paths::expand(&key_file).to_string_lossy().into_owned();
                        if expanded.contains('"') || expanded.contains('\n') {
                            return Err(UserError::new("Invalid SSH key path"));
                        }
                        ssh_cmd.push_str(&format!(" -i \"{expanded}\""));
                    }
                    ssh_cmd.push_str(&format!(" {user}@{host}"));
                    params.insert("ssh".into(), ssh_cmd);
                } else {
                    params.insert("host".into(), host);
                    params.insert("user".into(), user);
                    params.insert("port".into(), port_num.to_string());
                    params.insert("pass".into(), pass);
                }
            }
            "nextcloud" | "webdav" => {
                let mut url = opts.get("url").cloned().unwrap_or_default();
                if url.is_empty() {
                    return Err(UserError::new("Server address is required"));
                }
                if !url.starts_with("http://") && !url.starts_with("https://") {
                    url = format!("https://{url}");
                }
                if provider_id == "nextcloud" {
                    let user = opts.get("user").cloned().unwrap_or_default();
                    let pass = opts.get("pass").cloned().unwrap_or_default();
                    if user.is_empty() || pass.is_empty() {
                        return Err(UserError::new("Username and app password are required"));
                    }
                    if !url.contains("/remote.php/") {
                        url = format!("{}/remote.php/dav/files/{user}", url.trim_end_matches('/'));
                    }
                    params.insert("url".into(), url);
                    params.insert("vendor".into(), "nextcloud".into());
                    params.insert("user".into(), user);
                    params.insert("pass".into(), pass);
                } else {
                    params.insert("url".into(), url);
                    let vendor = opts
                        .get("vendor")
                        .filter(|s| !s.is_empty())
                        .cloned()
                        .unwrap_or_else(|| "other".to_string());
                    params.insert("vendor".into(), vendor);
                    for k in ["user", "pass"] {
                        if let Some(v) = opts.get(k)
                            && !v.is_empty()
                        {
                            params.insert(k.into(), v.clone());
                        }
                    }
                }
            }
            "s3" => {
                let prov = opts
                    .get("provider")
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| "Other".to_string());
                params.insert("provider".into(), prov);
                for k in ["endpoint", "access_key_id", "secret_access_key", "region"] {
                    if let Some(v) = opts.get(k)
                        && !v.is_empty()
                    {
                        params.insert(k.into(), v.clone());
                    }
                }
                if !params.contains_key("access_key_id")
                    || !params.contains_key("secret_access_key")
                {
                    return Err(UserError::new("Access key and secret are required"));
                }
            }
            "protondrive" => {
                let user = opts.get("username").cloned().unwrap_or_default();
                let pass = opts.get("password").cloned().unwrap_or_default();
                if user.is_empty() || pass.is_empty() {
                    return Err(UserError::new("Proton email and password are required"));
                }
                params.insert("username".into(), user);
                params.insert("password".into(), pass);
                if let Some(tfa) = opts.get("2fa")
                    && !tfa.is_empty()
                {
                    params.insert("2fa".into(), tfa.clone());
                }
            }
            _ => return Err(UserError::new("Unsupported provider")),
        }

        let secrets_owned: Vec<String> = params
            .iter()
            .filter(|(k, _)| util::is_secret_key(k))
            .map(|(_, v)| v.clone())
            .collect();
        let secrets_refs: Vec<&str> = secrets_owned.iter().map(String::as_str).collect();

        self.begin_auth(&name)?;
        self.state.lock().unwrap().auth.waiting = false;

        let mut prompted = false;
        let res = async {
            let create_payload = json!({
                "name": name,
                "type": rtype,
                "parameters": params,
                "opt": { "nonInteractive": true, "obscure": true },
            });
            let mut create_res = self
                .rc("config/create", create_payload.clone(), 60.0, None)
                .await;
            // Apple's iCloud SRP endpoint often rejects the very first handshake with -900007;
            // clean up the partial remote and retry once after a short pause.
            if let Err(ref e) = create_res
                && provider_id == "iclouddrive"
                && e.message.contains("-900007")
            {
                let _ = self
                    .rc("config/delete", json!({ "name": name }), 10.0, None)
                    .await;
                tokio::time::sleep(Duration::from_secs(1)).await;
                create_res = self.rc("config/create", create_payload, 60.0, None).await;
            }
            let create_resp = match create_res {
                Ok(v) => v,
                Err(e) => {
                    // rclone may have already written a partial remote before failing auth
                    let _ = self
                        .rc("config/delete", json!({ "name": name }), 10.0, None)
                        .await;
                    if provider_id == "iclouddrive" && e.message.contains("-900007") {
                        return Err(UserError::new(
                            "Apple rejected rclone's iCloud sign-in (-900007). Sign in at icloud.com in your browser first or try again later.",
                        ));
                    }
                    return Err(UserError::new(format!(
                        "Could not save the account: {}",
                        util::redact(&util::clean_error(&e.message, 300), &secrets_refs)
                    )));
                }
            };

            if let Some(state_tok) = create_resp
                .get("State")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let help = create_resp
                    .get("Option")
                    .and_then(|o| o.get("Help"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Enter the 6-digit verification code sent to your Apple device.")
                    .to_string();
                prompted = true;
                self.set_auth_prompt(&name, state_tok, &help);
                return Ok(json!({
                    "remote": name,
                    "promptState": state_tok,
                    "promptHelp": help,
                }));
            }

            if let Err(e) = self
                .rc(
                    "operations/list",
                    json!({ "fs": format!("{name}:"), "remote": "", "opt": { "dirsOnly": true } }),
                    30.0,
                    None,
                )
                .await
            {
                let _ = self
                    .rc("config/delete", json!({ "name": name }), 10.0, None)
                    .await;
                return Err(UserError::new(format!(
                    "Connection failed: {}",
                    util::redact(&util::clean_error(&e.message, 300), &secrets_refs)
                )));
            }

            let mode = args.get("mode").and_then(Value::as_str).unwrap_or("stream");
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .or_else(|| args.get("stream").and_then(Value::as_bool))
                .unwrap_or(true);
            let mount_path = args
                .get("mount_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            self.register_new_remote(&name, mode, enabled, mount_path);
            self.load_remotes().await;

            let d = Arc::clone(self);
            let n_c = name.clone();
            let sync = mode == "sync";
            tokio::spawn(async move {
                if sync {
                    d.wake_scheduler();
                } else {
                    d.reconcile_drive(&n_c, true, false).await;
                }
            });
            Ok(json!({ "remote": name, "message": format!("Connected {name}") }))
        }
        .await;

        match res {
            Ok(val) => {
                if !prompted {
                    self.end_auth("", &format!("Connected {name}"));
                }
                Ok(val)
            }
            Err(e) => {
                self.end_auth(&e.message, "");
                Err(e)
            }
        }
    }

    pub async fn cmd_continue_auth(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let provider_id = args.get("provider").and_then(Value::as_str).unwrap_or("");
        let Some(meta) = providers::provider_by_id(provider_id) else {
            return Err(UserError::new("Unknown provider"));
        };
        let raw_name = args.get("name").and_then(Value::as_str).unwrap_or("");
        let name = clean_remote_name(raw_name)?;
        let state_tok = args
            .get("state")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let answer = args
            .get("result")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if state_tok.is_empty() {
            return Err(UserError::new("No active verification session"));
        }
        if answer.is_empty() {
            return Err(UserError::new("Verification code is required"));
        }
        {
            let st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
        }

        let rtype = meta.rclone_type.clone();
        self.begin_auth(&name)?;
        self.state.lock().unwrap().auth.waiting = false;

        let mut prompted = false;
        let res = async {
            let cont_resp = match self
                .rc(
                    "config/create",
                    json!({
                        "name": name,
                        "type": rtype,
                        "parameters": {},
                        "opt": {
                            "nonInteractive": true,
                            "continue": true,
                            "state": state_tok,
                            "result": answer,
                        },
                    }),
                    60.0,
                    None,
                )
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    let _ = self
                        .rc("config/delete", json!({ "name": name }), 10.0, None)
                        .await;
                    return Err(UserError::new(format!(
                        "Verification failed: {}",
                        util::redact(&util::clean_error(&e.message, 300), &[&answer])
                    )));
                }
            };

            if let Some(next_state) = cont_resp
                .get("State")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let help = cont_resp
                    .get("Option")
                    .and_then(|o| o.get("Help"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Enter the verification code sent to your device.")
                    .to_string();
                prompted = true;
                self.set_auth_prompt(&name, next_state, &help);
                return Ok(json!({
                    "remote": name,
                    "promptState": next_state,
                    "promptHelp": help,
                }));
            }

            if let Err(e) = self
                .rc(
                    "operations/list",
                    json!({ "fs": format!("{name}:"), "remote": "", "opt": { "dirsOnly": true } }),
                    30.0,
                    None,
                )
                .await
            {
                let _ = self
                    .rc("config/delete", json!({ "name": name }), 10.0, None)
                    .await;
                return Err(UserError::new(format!(
                    "Connection failed: {}",
                    util::redact(&util::clean_error(&e.message, 300), &[&answer])
                )));
            }

            let mode = args.get("mode").and_then(Value::as_str).unwrap_or("stream");
            let enabled = args
                .get("enabled")
                .and_then(Value::as_bool)
                .or_else(|| args.get("stream").and_then(Value::as_bool))
                .unwrap_or(true);
            let mount_path = args
                .get("mount_path")
                .and_then(Value::as_str)
                .unwrap_or("");
            self.register_new_remote(&name, mode, enabled, mount_path);
            self.load_remotes().await;

            let d = Arc::clone(self);
            let n_c = name.clone();
            let sync = mode == "sync";
            tokio::spawn(async move {
                if sync {
                    d.wake_scheduler();
                } else {
                    d.reconcile_drive(&n_c, true, false).await;
                }
            });
            Ok(json!({ "remote": name, "message": format!("Connected {name}") }))
        }
        .await;

        match res {
            Ok(val) => {
                if !prompted {
                    self.end_auth("", &format!("Connected {name}"));
                }
                Ok(val)
            }
            Err(e) => {
                self.end_auth(&e.message, "");
                Err(e)
            }
        }
    }

    pub async fn cmd_set_client_id(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let (name, rtype, lock) = {
            let st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
            let name = Self::drive_name_from_args(&st, args)?;
            let rtype = st.remotes[&name].rtype.clone();
            if !providers::has_client_guide(&rtype) {
                return Err(UserError::new(
                    "rclone has no own-client setup for this kind of drive",
                ));
            }
            (name.clone(), rtype, Arc::clone(&st.drives[&name].lock))
        };

        let client_id = args
            .get("client_id")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let client_secret = args
            .get("client_secret")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if let Some(problem) = providers::check_client(&rtype, &client_id, &client_secret) {
            return Err(UserError::with_code(problem, "bad_client"));
        }

        self.begin_auth(&name)?;
        let res = async {
            let token = self.authorize(&rtype, &client_id, &client_secret).await?;
            let mut params = self.token_extras(&rtype, &token).await;
            params.insert("client_id".into(), Value::String(client_id.clone()));
            params.insert("client_secret".into(), Value::String(client_secret.clone()));
            params.insert("token".into(), Value::String(token.clone()));

            if let Err(e) = self
                .rc(
                    "config/update",
                    json!({
                        "name": name,
                        "parameters": params,
                        "opt": { "nonInteractive": true, "obscure": true },
                    }),
                    60.0,
                    None,
                )
                .await
            {
                return Err(UserError::new(format!(
                    "Could not update the account: {}",
                    util::redact(&util::clean_error(&e.message, 300), &[&client_secret, &token])
                )));
            }
            let _ = self.rc("fscache/clear", json!({}), 10.0, None).await;
            self.load_remotes().await;

            let mut message = format!("{name} now uses your own client ID");
            let is_mounted = self
                .state
                .lock()
                .unwrap()
                .drives
                .get(&name)
                .is_some_and(|d| d.mount_state == "mounted");
            if is_mounted {
                let unmounted = {
                    let _guard = lock.lock().await;
                    self.unmount_drive(&name, false).await.is_ok()
                };
                if unmounted {
                    self.reconcile_drive(&name, true, false).await;
                } else {
                    message.push_str(" (remount it to apply)");
                }
            }
            Ok(message)
        }
        .await;

        match res {
            Ok(msg) => {
                self.end_auth("", &msg);
                Ok(json!({ "message": msg }))
            }
            Err(e) => {
                self.end_auth(&e.message, "");
                Err(e)
            }
        }
    }

    pub async fn cmd_reconnect(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let (name, rtype) = {
            let st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
            let name = Self::drive_name_from_args(&st, args)?;
            let rtype = st.remotes[&name].rtype.clone();
            if !providers::is_oauth_type(&rtype) {
                return Err(UserError::new(format!(
                    "Reconnect this drive with `rclone config reconnect {name}:`"
                )));
            }
            (name, rtype)
        };

        self.begin_auth(&name)?;
        let res = async {
            let conf = self
                .rc("config/get", json!({ "name": name }), 10.0, None)
                .await
                .unwrap_or_else(|_| json!({}));
            let cid = conf
                .get("client_id")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let csec = conf
                .get("client_secret")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let token = self.authorize(&rtype, &cid, &csec).await?;

            let mut params = self.token_extras(&rtype, &token).await;
            params.insert("token".into(), Value::String(token.clone()));
            if let Err(e) = self
                .rc(
                    "config/update",
                    json!({
                        "name": name,
                        "parameters": params,
                        "opt": { "nonInteractive": true },
                    }),
                    60.0,
                    None,
                )
                .await
            {
                return Err(UserError::new(format!(
                    "Could not update the account: {}",
                    util::redact(&util::clean_error(&e.message, 300), &[&token])
                )));
            }
            let _ = self.rc("fscache/clear", json!({}), 10.0, None).await;

            {
                let mut st = self.state.lock().unwrap();
                if let Some(d) = st.drives.get_mut(&name) {
                    d.retry_at = 0.0;
                    d.backoff = 0.0;
                    d.error.clear();
                    d.error_kind.clear();
                    if d.mount_state == "error" {
                        d.mount_state = "off".to_string();
                    }
                }
                for f in st.folders.values_mut() {
                    if f.remote == name && f.attention_code == "auth" {
                        f.attention.clear();
                        f.attention_code.clear();
                        f.retry_at = 0.0;
                    }
                }
            }
            self.load_remotes().await;
            let d = Arc::clone(self);
            let n_c = name.clone();
            tokio::spawn(async move {
                d.reconcile_drive(&n_c, true, false).await;
            });
            Ok(format!("Reconnected {name}"))
        }
        .await;

        match res {
            Ok(msg) => {
                self.end_auth("", &msg);
                Ok(json!({ "message": msg }))
            }
            Err(e) => {
                self.end_auth(&e.message, "");
                Err(e)
            }
        }
    }

    pub async fn cmd_remove_remote(self: &Arc<Self>, args: &Value) -> Result<Value, UserError> {
        let (name, fids, mounted, lock) = {
            let st = self.state.lock().unwrap();
            Self::need_engine_locked(&st)?;
            let name = Self::drive_name_from_args(&st, args)?;
            let fids: Vec<String> = st
                .folders
                .values()
                .filter(|f| f.remote == name)
                .map(|f| f.id.clone())
                .collect();
            let d = &st.drives[&name];
            (name, fids, d.mount_state == "mounted", Arc::clone(&d.lock))
        };

        for fid in fids {
            let _ = self.cmd_remove_folder(&json!({ "id": fid })).await;
        }
        if mounted {
            let force = args.get("force").and_then(Value::as_bool).unwrap_or(false);
            let _guard = lock.lock().await;
            self.unmount_drive(&name, force).await?;
        }

        if let Err(e) = self
            .rc("config/delete", json!({ "name": name }), 10.0, None)
            .await
        {
            return Err(UserError::new(format!(
                "Could not remove the account: {}",
                util::clean_error(&e.message, 300)
            )));
        }
        let _ = self.rc("fscache/clear", json!({}), 10.0, None).await;

        {
            let mut st = self.state.lock().unwrap();
            st.cfg.remotes.remove(&name);
            st.st.quota.remove(&name);
            Self::save_cfg_locked(&st);
            config::save_state(&st.st);
            st.drives.remove(&name);
        }
        self.load_remotes().await;
        Ok(json!({
            "message": format!("Removed {name}. Local copies of its folders were left in place.")
        }))
    }
}
