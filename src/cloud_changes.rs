//! Ask Google Drive or Dropbox whether anything changed since a cursor, without rclone.
//!
//! `rclone.conf` is only ever read (never written), and only for the client and refresh token.
//! Access tokens are kept in memory only and sent over HTTPS with no redirects.

use crate::cloud_api::{self, CloudError};
use crate::drive_changes::{self, FolderIds};
use crate::util;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::sync::Mutex;

const DRIVE_TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const DROPBOX_TOKEN_URL: &str = "https://api.dropboxapi.com/oauth2/token";
const DROPBOX_LIST_URL: &str = "https://api.dropboxapi.com/2/files/list_folder/";
const DROPBOX_ACCOUNT_URL: &str = "https://api.dropboxapi.com/2/users/get_current_account";
const EARLY_REFRESH_SECS: f64 = 60.0;

pub fn is_supported_kind(rtype: &str) -> bool {
    matches!(rtype, "drive" | "dropbox")
}

#[derive(Debug, Clone)]
struct RemoteConf {
    kind: String,
    client_id: String,
    client_secret: String,
    refresh_token: String,
    ident: String,
}

#[derive(Default)]
struct Inner {
    sig: Option<(i64, u64)>,
    conf: Option<RemoteConf>,
    access: String,
    expires: f64,
    home: HashMap<String, bool>,
}

pub struct Account {
    pub conf_path: String,
    pub remote: String,
    inner: Mutex<Inner>,
    refreshing: tokio::sync::Mutex<()>,
}

impl Account {
    pub fn new(conf_path: String, remote: String) -> Self {
        Self {
            conf_path,
            remote,
            inner: Mutex::new(Inner::default()),
            refreshing: tokio::sync::Mutex::new(()),
        }
    }

    pub fn supported(&self) -> bool {
        let mut g = self.inner.lock().unwrap();
        self.reload_locked(&mut g);
        match g.conf {
            Some(ref c) => g.home.get(&c.ident) != Some(&false),
            None => false,
        }
    }

    pub async fn take(&self, path: &str) -> Result<String, CloudError> {
        let (kind, bearer, ident) = self.session().await?;
        if kind == "drive" {
            let ask = |url: String| self.ask_get(bearer.clone(), url);
            let tok = drive_changes::start(&ask).await?;
            return Ok(format!("{ident}:{tok}"));
        }
        let db_path = if path.is_empty() {
            String::new()
        } else {
            format!("/{path}")
        };
        let ans = self
            .ask_post(
                &bearer,
                &format!("{DROPBOX_LIST_URL}get_latest_cursor"),
                &json!({
                    "path": db_path,
                    "recursive": true,
                    "include_deleted": true,
                    "include_mounted_folders": true,
                }),
            )
            .await?;
        match ans.get("cursor").and_then(Value::as_str) {
            Some(cur) if !cur.is_empty() => Ok(format!("{ident}:{cur}")),
            _ => Err(CloudError::new("no cursor in the answer", 0)),
        }
    }

    pub async fn probe<G>(
        &self,
        cursor: &str,
        folder: Option<&FolderIds>,
        give_up: Option<&G>,
    ) -> Result<Option<String>, CloudError>
    where
        G: Fn() -> bool,
    {
        let (kind, bearer, ident) = self.session().await?;
        let Some((own, value)) = cursor.split_once(':') else {
            return Err(CloudError::new("the account changed", 0));
        };
        if own != ident {
            return Err(CloudError::new("the account changed", 0));
        }
        let new = if kind == "dropbox" {
            self.dropbox_since(&bearer, value).await?
        } else {
            let ask = |url: String| self.ask_get(bearer.clone(), url);
            drive_changes::since(&ask, value, folder, give_up).await?
        };
        Ok(new.map(|v| format!("{ident}:{v}")))
    }

    pub async fn folder_ids<G>(
        &self,
        path: &str,
        give_up: &G,
    ) -> Result<Option<FolderIds>, CloudError>
    where
        G: Fn() -> bool,
    {
        let (kind, bearer, _) = self.session().await?;
        if kind != "drive" {
            return Err(CloudError::new("not a Drive", 0));
        }
        let ask = |url: String| self.ask_get(bearer.clone(), url);
        drive_changes::listed(&ask, path, give_up).await
    }

    async fn session(&self) -> Result<(String, String, String), CloudError> {
        let (kind, bearer, ident) = self.token().await?;
        if kind == "dropbox" {
            self.check_home(&bearer, &ident).await?;
        }
        Ok((kind, bearer, ident))
    }

    async fn check_home(&self, bearer: &str, ident: &str) -> Result<(), CloudError> {
        let cached = { self.inner.lock().unwrap().home.get(ident).copied() };
        let home = match cached {
            Some(v) => v,
            None => {
                let ans = self.ask_post(bearer, DROPBOX_ACCOUNT_URL, &Value::Null).await?;
                let Some(root) = ans.get("root_info").and_then(Value::as_object) else {
                    return Err(CloudError::new("unexpected answer", 0));
                };
                let Some(root_ns) = root.get("root_namespace_id").and_then(Value::as_str) else {
                    return Err(CloudError::new("unexpected answer", 0));
                };
                if root_ns.is_empty() {
                    return Err(CloudError::new("unexpected answer", 0));
                }
                let is_home = root.get("home_namespace_id").and_then(Value::as_str) == Some(root_ns);
                self.inner.lock().unwrap().home.insert(ident.to_string(), is_home);
                is_home
            }
        };
        if !home {
            return Err(CloudError::new("a Dropbox team space", 0));
        }
        Ok(())
    }

    async fn ask_get(&self, bearer: String, url: String) -> Result<Map<String, Value>, CloudError> {
        match cloud_api::get_json(&url, &bearer).await {
            Ok(ans) => Ok(ans),
            Err(e) => {
                if e.status == 401 {
                    self.forget_access(&bearer);
                }
                Err(e)
            }
        }
    }

    async fn ask_post(
        &self,
        bearer: &str,
        url: &str,
        body: &Value,
    ) -> Result<Map<String, Value>, CloudError> {
        match cloud_api::post_json(url, bearer, body).await {
            Ok(ans) => Ok(ans),
            Err(e) => {
                if e.status == 401 {
                    self.forget_access(bearer);
                }
                Err(e)
            }
        }
    }

    async fn dropbox_since(&self, bearer: &str, cursor: &str) -> Result<Option<String>, CloudError> {
        let ans = self
            .ask_post(
                bearer,
                &format!("{DROPBOX_LIST_URL}continue"),
                &json!({ "cursor": cursor }),
            )
            .await?;
        let Some(entries) = ans.get("entries").and_then(Value::as_array) else {
            return Err(CloudError::new("unexpected answer", 0));
        };
        if !entries.is_empty() {
            return Ok(None);
        }
        let has_more = ans.get("has_more").and_then(Value::as_bool);
        let new = ans.get("cursor").and_then(Value::as_str);
        if has_more != Some(false) {
            return Err(CloudError::new("unexpected answer", 0));
        }
        match new {
            Some(s) if !s.is_empty() => Ok(Some(s.to_string())),
            _ => Err(CloudError::new("unexpected answer", 0)),
        }
    }

    async fn token(&self) -> Result<(String, String, String), CloudError> {
        let _refresh_guard = self.refreshing.lock().await;
        let conf = {
            let mut g = self.inner.lock().unwrap();
            self.reload_locked(&mut g);
            let Some(ref conf) = g.conf else {
                return Err(CloudError::new("not a remote this can check", 0));
            };
            if !g.access.is_empty() && g.expires - EARLY_REFRESH_SECS > util::now_unix() {
                return Ok((conf.kind.clone(), g.access.clone(), conf.ident.clone()));
            }
            conf.clone()
        };

        let (access, expires) = refresh_token(&conf).await?;
        {
            let mut g = self.inner.lock().unwrap();
            if g.conf.as_ref().is_some_and(|c| c.ident == conf.ident) {
                g.access = access.clone();
                g.expires = expires;
            }
        }
        Ok((conf.kind, access, conf.ident))
    }

    fn forget_access(&self, bearer: &str) {
        let mut g = self.inner.lock().unwrap();
        if g.access == bearer {
            g.access.clear();
            g.expires = 0.0;
        }
    }

    fn reload_locked(&self, g: &mut Inner) {
        let sig = fs::metadata(&self.conf_path)
            .ok()
            .map(|m| (m.mtime() * 1_000_000_000 + m.mtime_nsec(), m.size()));
        if sig == g.sig {
            return;
        }
        g.sig = sig;
        let old_ident = g.conf.as_ref().map(|c| c.ident.clone());
        g.conf = if sig.is_some() {
            read_remote(&self.conf_path, &self.remote)
        } else {
            None
        };
        let new_ident = g.conf.as_ref().map(|c| c.ident.clone());
        if old_ident.is_none() || old_ident != new_ident {
            g.access.clear();
            g.expires = 0.0;
        }
    }
}

async fn refresh_token(conf: &RemoteConf) -> Result<(String, f64), CloudError> {
    let url = match conf.kind.as_str() {
        "drive" => DRIVE_TOKEN_URL,
        "dropbox" => DROPBOX_TOKEN_URL,
        _ => return Err(CloudError::new("unsupported remote", 0)),
    };
    let ans = cloud_api::post_form(
        url,
        &[
            ("grant_type", "refresh_token"),
            ("refresh_token", &conf.refresh_token),
            ("client_id", &conf.client_id),
            ("client_secret", &conf.client_secret),
        ],
    )
    .await?;
    let Some(access) = ans.get("access_token").and_then(Value::as_str) else {
        return Err(CloudError::new("no access token in the answer", 0));
    };
    if access.is_empty() {
        return Err(CloudError::new("no access token in the answer", 0));
    }
    let lifetime = ans
        .get("expires_in")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    Ok((access.to_string(), util::now_unix() + lifetime))
}

fn read_remote(path: &str, remote: &str) -> Option<RemoteConf> {
    let text = fs::read_to_string(path).ok()?;
    let section = parse_ini_section(&text, remote)?;
    let kind = section.get("type")?.as_str();
    if !is_supported_kind(kind) {
        return None;
    }
    for (k, v) in &section {
        let plain = matches!(k.as_str(), "type" | "client_id" | "client_secret" | "token")
            || (kind == "drive" && k == "scope" && v == "drive");
        if !plain {
            return None;
        }
    }
    if set_from_environment(remote, kind) {
        return None;
    }
    let token_val: Value = serde_json::from_str(section.get("token")?).ok()?;
    let token_obj = token_val.as_object()?;
    let client_id = section.get("client_id")?.clone();
    let client_secret = section.get("client_secret")?.clone();
    let refresh = token_obj
        .get("refresh_token")
        .and_then(Value::as_str)?
        .to_string();
    if client_id.is_empty() || client_secret.is_empty() || refresh.is_empty() {
        return None;
    }

    let mut hasher = Sha256::new();
    hasher.update(format!("{kind}\0{client_id}\0{refresh}").as_bytes());
    let ident = hex::encode(hasher.finalize())[..16].to_string();
    Some(RemoteConf {
        kind: kind.to_string(),
        client_id,
        client_secret,
        refresh_token: refresh,
        ident,
    })
}

fn parse_ini_section(text: &str, target: &str) -> Option<HashMap<String, String>> {
    let mut in_section = false;
    let mut found = false;
    let mut map = HashMap::new();
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let name = &line[1..line.len() - 1];
            in_section = name == target;
            if in_section {
                found = true;
            }
            continue;
        }
        if in_section && let Some((k, v)) = line.split_once('=') {
            map.insert(k.trim().to_lowercase(), v.trim().to_string());
        }
    }
    found.then_some(map)
}

fn set_from_environment(remote: &str, kind: &str) -> bool {
    let p1 = format!("RCLONE_CONFIG_{}_", remote.to_uppercase());
    let p2 = format!("RCLONE_{}_", kind.to_uppercase());
    std::env::vars().any(|(k, _)| k.starts_with(&p1) || k.starts_with(&p2))
}
