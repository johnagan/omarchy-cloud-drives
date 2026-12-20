//! Cloud provider metadata and OAuth own-client setup guides (Nerd Font glyphs, like Omarchy).

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::HashSet;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderMeta {
    pub id: String,
    pub name: String,
    pub rclone_type: String,
    pub glyph: String,
    pub color: String,
    pub auth: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Warning {
    pub code: String,
    pub level: String,
    pub dismissible: bool,
    pub text: String,
}

pub fn provider_by_id(id: &str) -> Option<ProviderMeta> {
    let (name, rclone_type, glyph, color, auth) = match id {
        "drive" => ("Google Drive", "drive", "󰊭", "#4285F4", "oauth"),
        "fastmail" => ("Fastmail", "webdav", "󰇮", "#2153A3", "credentials"),
        "iclouddrive" => ("iCloud Drive", "iclouddrive", "󰅟", "#3E82F4", "credentials"),
        "onedrive" => ("Microsoft OneDrive", "onedrive", "󰏊", "#0078D4", "oauth"),
        "dropbox" => ("Dropbox", "dropbox", "\u{f16b}", "#0061FF", "oauth"),
        "box" => ("Box", "box", "󰉉", "#0061D5", "oauth"),
        "pcloud" => ("pCloud", "pcloud", "󰅟", "#14BF96", "oauth"),
        "nextcloud" => ("Nextcloud", "webdav", "󰒋", "#0082C9", "credentials"),
        "umbrel" => ("Umbrel", "sftp", "󰒋", "#5351F3", "credentials"),
        "webdav" => ("WebDAV", "webdav", "󰒋", "#7E57C2", "credentials"),
        "s3" => ("S3 storage", "s3", "󰋊", "#FF9900", "credentials"),
        "protondrive" => ("Proton Drive", "protondrive", "󰅟", "#6D4AFF", "credentials"),
        _ => return None,
    };
    Some(ProviderMeta {
        id: id.to_string(),
        name: name.to_string(),
        rclone_type: rclone_type.to_string(),
        glyph: glyph.to_string(),
        color: color.to_string(),
        auth: auth.to_string(),
    })
}

pub fn is_oauth_type(rtype: &str) -> bool {
    matches!(rtype, "drive" | "onedrive" | "dropbox" | "box" | "pcloud")
}

pub fn has_client_guide(rtype: &str) -> bool {
    is_oauth_type(rtype)
}

pub fn detect(remote: &Map<String, Value>) -> ProviderMeta {
    let rtype = remote
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let vendor = remote
        .get("vendor")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let key = if rtype == "webdav" && vendor == "fastmail" {
        "fastmail"
    } else if rtype == "webdav" && matches!(vendor.as_str(), "nextcloud" | "owncloud") {
        "nextcloud"
    } else if rtype == "sftp"
        && ["description", "host", "ssh", "user"].iter().any(|k| {
            remote
                .get(*k)
                .and_then(Value::as_str)
                .is_some_and(|v| v.to_lowercase().contains("umbrel"))
        })
    {
        "umbrel"
    } else {
        rtype.as_str()
    };

    if let Some(meta) = provider_by_id(key) {
        return meta;
    }

    let name = if rtype.is_empty() {
        "Cloud remote".to_string()
    } else {
        let mut chars = rtype.chars();
        match chars.next() {
            Some(c) => format!("{}{}", c.to_uppercase(), chars.as_str()),
            None => "Cloud remote".to_string(),
        }
    };
    ProviderMeta {
        id: "generic".to_string(),
        name,
        rclone_type: rtype,
        glyph: "󰅟".to_string(),
        color: "#A0A0A0".to_string(),
        auth: "none".to_string(),
    }
}

pub fn client_guide(rtype: &str) -> Option<Value> {
    let meta = provider_by_id(rtype)?;
    let mut guide = match rtype {
        "drive" => json!({
            "title": "Your own Google client",
            "required": true,
            "minutes": 5,
            "why": "rclone's built-in Google client is shared by every rclone user, so Google throttles it (slow listings, \"rate limit exceeded\"), and it stops working during 2026. A client of your own is free, and any Google account can own it.",
            "steps": [
                {
                    "title": "Create a project",
                    "text": "Sign in to Google Cloud with any Google account and create a project. Any name works, for example Cloud Drives.",
                    "link": { "label": "Create a project", "url": "https://console.cloud.google.com/projectcreate" }
                },
                {
                    "title": "Enable the Google Drive API",
                    "text": "With the new project selected at the top of the page, click Enable.",
                    "link": { "label": "Open the Drive API", "url": "https://console.cloud.google.com/apis/library/drive.googleapis.com" }
                },
                {
                    "title": "Set up the consent screen",
                    "text": "Click Get started. App name: anything (rclone is fine). Support email: yours. Audience: External (Internal only reaches accounts of your own Workspace). Add your contact email, accept the terms and click Create.",
                    "link": { "label": "Open Google Auth Platform", "url": "https://console.cloud.google.com/auth/overview" }
                },
                {
                    "title": "Add the Drive scopes",
                    "text": "Click Add or remove scopes, paste these into Manually add scopes, click Add to table and Update, then Save at the bottom of the page.",
                    "link": { "label": "Open Data access", "url": "https://console.cloud.google.com/auth/scopes" },
                    "copy": [
                        {
                            "label": "Scopes",
                            "value": "https://www.googleapis.com/auth/docs,https://www.googleapis.com/auth/drive,https://www.googleapis.com/auth/drive.metadata.readonly"
                        }
                    ]
                },
                {
                    "title": "Publish the app",
                    "text": "Click Publish app and confirm. Google's review is not needed for personal use. An app left in Testing works too, but its sign-in expires every 7 days; if you keep it there, add yourself under Test users.",
                    "link": { "label": "Open Audience", "url": "https://console.cloud.google.com/auth/audience" }
                },
                {
                    "title": "Create the client",
                    "text": "Application type: Desktop app, any name, then Create. Copy the client ID and the client secret it shows into the fields below.",
                    "link": { "label": "Create a client", "url": "https://console.cloud.google.com/auth/clients/create" }
                }
            ],
            "signin_note": "Google warns that it hasn't verified the app. It is your own: choose Advanced, then Go to … (unsafe).",
            "id": {
                "label": "Client ID",
                "placeholder": "1234567890-abc123.apps.googleusercontent.com",
                "pattern": r"^[0-9]+-[0-9A-Za-z_]+\.apps\.googleusercontent\.com$",
                "error": "A Google client ID ends in .apps.googleusercontent.com"
            },
            "secret": {
                "label": "Client secret",
                "placeholder": "GOCSPX-…",
                "pattern": r"^[0-9A-Za-z_-]{16,}$",
                "error": "That doesn't look like a client secret"
            },
            "docs": "https://rclone.org/drive/#making-your-own-client-id"
        }),
        "dropbox" => json!({
            "title": "Your own Dropbox app",
            "required": false,
            "minutes": 3,
            "why": "rclone's built-in Dropbox app key is shared by every rclone user. An app of your own gets limits of its own. It is free, and any Dropbox account can own it.",
            "steps": [
                {
                    "title": "Create an app",
                    "text": "Choose Scoped access, then Full Dropbox (App folder would limit the drive to a single folder; team folders need Full Dropbox). App names are global, so pick a unique one, not rclone. Click Create app.",
                    "link": { "label": "Open the App Console", "url": "https://www.dropbox.com/developers/apps/create" }
                },
                {
                    "title": "Grant the permissions",
                    "text": "On the Permissions tab tick account_info.read, files.metadata.write, files.content.write, files.content.read and sharing.write (the matching read boxes tick themselves), then click Submit."
                },
                {
                    "title": "Add the redirect URI",
                    "text": "On the Settings tab, add this address under OAuth2 Redirect URIs.",
                    "copy": [{ "label": "Redirect URI", "value": "http://localhost:53682/" }]
                },
                {
                    "title": "Copy the key and secret",
                    "text": "Also on the Settings tab: the App key is the client ID and the App secret (click Show) is the client secret."
                }
            ],
            "signin_note": "",
            "id": {
                "label": "App key",
                "placeholder": "App key",
                "pattern": r"^[0-9A-Za-z]{8,40}$",
                "error": "A Dropbox app key is a short code of letters and digits"
            },
            "secret": {
                "label": "App secret",
                "placeholder": "App secret",
                "pattern": r"^[0-9A-Za-z]{8,40}$",
                "error": "A Dropbox app secret is a short code of letters and digits"
            },
            "docs": "https://rclone.org/dropbox/#get-your-own-dropbox-app-id"
        }),
        "onedrive" => json!({
            "title": "Your own OneDrive client",
            "required": false,
            "minutes": 5,
            "why": "rclone's built-in OneDrive client is shared by every rclone user and can get throttled. Registering your own is free; Azure asks you to create a free account first.",
            "steps": [
                {
                    "title": "Register an app",
                    "text": "In Microsoft Entra ID choose Add, then App registration. Any name. Supported accounts: any organizational directory and personal Microsoft accounts. Redirect URI: platform Web, with this address. Click Register.",
                    "link": { "label": "Open the Azure portal", "url": "https://portal.azure.com/?quickstart=true#view/Microsoft_AAD_IAM/ActiveDirectoryMenuBlade/~/Overview" },
                    "copy": [{ "label": "Redirect URI", "value": "http://localhost:53682/" }]
                },
                {
                    "title": "Copy the client ID",
                    "text": "On the app's Overview, copy the Application (client) ID."
                },
                {
                    "title": "Create a client secret",
                    "text": "Certificates & secrets, New client secret, expiry 24 months. Copy its Value right away: it is shown only once (the Secret ID is not the secret)."
                },
                {
                    "title": "Grant the permissions",
                    "text": "API permissions, Add a permission, Microsoft Graph, Delegated permissions. Tick Files.Read, Files.ReadWrite, Files.Read.All, Files.ReadWrite.All, offline_access, User.Read and Sites.Read.All, then Add permissions."
                }
            ],
            "signin_note": "Work and school accounts may need an administrator to approve the app. The secret expires after 24 months: set a new one here then.",
            "id": {
                "label": "Application (client) ID",
                "placeholder": "00000000-0000-0000-0000-000000000000",
                "pattern": r"^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}$",
                "error": "The application ID looks like 00000000-0000-0000-0000-000000000000"
            },
            "secret": {
                "label": "Client secret value",
                "placeholder": "Secret value",
                "pattern": r"^\S{16,}$",
                "error": "That doesn't look like a secret value",
                "reject": r"^[0-9A-Fa-f]{8}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{4}-[0-9A-Fa-f]{12}$",
                "reject_error": "That is the Secret ID. Copy the secret's Value instead"
            },
            "docs": "https://rclone.org/onedrive/#getting-your-own-client-id-and-key"
        }),
        "box" => json!({
            "title": "Your own Box app",
            "required": false,
            "minutes": 3,
            "why": "Box limits API calls per app, and rclone's built-in app is shared by every rclone user. An app of your own is free.",
            "steps": [
                {
                    "title": "Create a custom app",
                    "text": "My Apps, Create New App, Custom App. Any name; for Purpose choose Automation. Click Next, choose User Authentication (OAuth 2.0), then Create App.",
                    "link": { "label": "Open the Developer Console", "url": "https://app.box.com/developers/console" }
                },
                {
                    "title": "Add the redirect URI",
                    "text": "On the Configuration tab, add this address under OAuth 2.0 Redirect URI.",
                    "copy": [{ "label": "Redirect URI", "value": "http://127.0.0.1:53682/" }]
                },
                {
                    "title": "Set the scopes",
                    "text": "Under Application Scopes tick Read all files and folders stored in Box and Write all files and folders stored in Box. Leave the rest, then Save Changes."
                },
                {
                    "title": "Copy the credentials",
                    "text": "Copy the Client ID and Client Secret from the same Configuration tab."
                }
            ],
            "signin_note": "",
            "id": {
                "label": "Client ID",
                "placeholder": "Client ID",
                "pattern": r"^[0-9A-Za-z]{16,64}$",
                "error": "A Box client ID is a long code of letters and digits"
            },
            "secret": {
                "label": "Client secret",
                "placeholder": "Client secret",
                "pattern": r"^[0-9A-Za-z]{16,64}$",
                "error": "A Box client secret is a long code of letters and digits"
            },
            "docs": "https://rclone.org/box/#get-your-own-box-app-id"
        }),
        "pcloud" => json!({
            "title": "Your own pCloud app",
            "required": false,
            "minutes": 3,
            "why": "rclone's built-in pCloud app is shared by every rclone user. An app of your own is free, and any pCloud account can own it.",
            "steps": [
                {
                    "title": "Create an app",
                    "text": "Sign in to pCloud's developer site with your pCloud account and create a new app with a unique name. Give it access to all folders, with write access.",
                    "link": { "label": "Open My applications", "url": "https://docs.pcloud.com/my_apps/" }
                },
                {
                    "title": "Add the redirect URI",
                    "text": "In the app's settings, add this address under Redirect URIs and save. Without it pCloud refuses the sign-in (\"redirect_uri is not authorized\").",
                    "copy": [{ "label": "Redirect URI", "value": "http://localhost:53682/" }]
                },
                {
                    "title": "Copy the credentials",
                    "text": "The app's page shows its Client ID and Client secret."
                }
            ],
            "signin_note": "US and EU accounts both work: the right pCloud server is found after you sign in.",
            "id": {
                "label": "Client ID",
                "placeholder": "Client ID",
                "pattern": r"^[0-9A-Za-z]{6,64}$",
                "error": "A pCloud client ID is a short code of letters and digits"
            },
            "secret": {
                "label": "Client secret",
                "placeholder": "Client secret",
                "pattern": r"^[0-9A-Za-z]{6,64}$",
                "error": "A pCloud client secret is a code of letters and digits"
            },
            "docs": "https://rclone.org/pcloud/"
        }),
        _ => return None,
    };

    if let Some(obj) = guide.as_object_mut() {
        obj.insert("provider".into(), Value::String(rtype.to_string()));
        obj.insert("name".into(), Value::String(meta.name));
    }
    Some(guide)
}

pub fn check_client(rtype: &str, client_id: &str, client_secret: &str) -> Option<String> {
    if client_id.is_empty() || client_secret.is_empty() {
        return Some("Both the client ID and the client secret are needed".to_string());
    }
    let Some(guide) = client_guide(rtype) else {
        return None;
    };
    for (val, field) in [(client_id, "id"), (client_secret, "secret")] {
        let spec = &guide[field];
        if let Some(reject) = spec.get("reject").and_then(Value::as_str)
            && Regex::new(reject).is_ok_and(|re| re.is_match(val))
        {
            return Some(
                spec.get("reject_error")
                    .and_then(Value::as_str)
                    .unwrap_or("Invalid value")
                    .to_string(),
            );
        }
        if let Some(pat) = spec.get("pattern").and_then(Value::as_str)
            && !Regex::new(pat).is_ok_and(|re| re.is_match(val))
        {
            return Some(
                spec.get("error")
                    .and_then(Value::as_str)
                    .unwrap_or("Invalid value")
                    .to_string(),
            );
        }
    }
    if client_id == client_secret {
        return Some(
            "The client ID and the secret are the same: paste each into its own field".to_string(),
        );
    }
    None
}

pub fn remote_warnings(remote: &Map<String, Value>) -> Vec<Warning> {
    let rtype = remote
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_lowercase();
    let cid = remote
        .get("client_id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    if !has_client_guide(&rtype) || !cid.is_empty() {
        return Vec::new();
    }
    if rtype == "drive" {
        return vec![Warning {
            code: "shared_client_id".to_string(),
            level: "warning".to_string(),
            dismissible: false,
            text: "Uses rclone's shared Google client: heavily throttled, and it stops working during 2026. Set up your own (about 5 minutes).".to_string(),
        }];
    }
    let guide = client_guide(&rtype).unwrap();
    let pname = provider_by_id(&rtype).map(|m| m.name).unwrap_or(rtype);
    let mins = guide["minutes"].as_i64().unwrap_or(3);
    vec![Warning {
        code: "shared_app".to_string(),
        level: "warning".to_string(),
        dismissible: true,
        text: format!(
            "Uses rclone's built-in {pname} app, shared by every rclone user and throttled with them. Set up your own (about {mins} minutes)."
        ),
    }]
}

pub fn visible_warnings(warnings: &[Warning], hidden: &[String]) -> Vec<Warning> {
    let set: HashSet<&str> = hidden.iter().map(String::as_str).collect();
    warnings
        .iter()
        .filter(|w| !(w.dismissible && set.contains(w.code.as_str())))
        .cloned()
        .collect()
}

pub fn bisync_remote_spec(remote: &str, rtype: &str, path: &str) -> String {
    let opts = if rtype == "drive" {
        ",skip_gdocs=true"
    } else {
        ""
    };
    format!("{remote}{opts}:{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_fastmail_and_nextcloud_webdav() {
        let mut fm = Map::new();
        fm.insert("type".into(), Value::String("webdav".into()));
        fm.insert("vendor".into(), Value::String("fastmail".into()));
        let detected = detect(&fm);
        assert_eq!(detected.id, "fastmail");
        assert_eq!(detected.name, "Fastmail");

        let mut nc = Map::new();
        nc.insert("type".into(), Value::String("webdav".into()));
        nc.insert("vendor".into(), Value::String("nextcloud".into()));
        assert_eq!(detect(&nc).id, "nextcloud");

        let mut generic_dav = Map::new();
        generic_dav.insert("type".into(), Value::String("webdav".into()));
        generic_dav.insert("vendor".into(), Value::String("other".into()));
        assert_eq!(detect(&generic_dav).id, "webdav");
    }

    #[test]
    fn validates_google_oauth_client() {
        assert!(
            check_client(
                "drive",
                "1234567890-abc123def.apps.googleusercontent.com",
                "GOCSPX-abcdefghijklmnop"
            )
            .is_none()
        );
        assert!(check_client("drive", "bad-id", "GOCSPX-abcdefghijklmnop").is_some());
        assert!(check_client("drive", "", "GOCSPX-abcdefghijklmnop").is_some());
    }
}
