//! Google Drive change feed: where it stands, and what changed since, in the account or one folder.

use crate::cloud_api::CloudError;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::future::Future;

const CHANGES_URL: &str = "https://www.googleapis.com/drive/v3/changes";
const FILES_URL: &str = "https://www.googleapis.com/drive/v3/files";
const FOLDER_MIME: &str = "application/vnd.google-apps.folder";
const SHORTCUT_MIME: &str = "application/vnd.google-apps.shortcut";
const GROUP_SIZE: usize = 50;
const CHANGE_PAGES: usize = 10;
const FOLDER_FIELDS: &str = "changes(changeType,fileId,removed,file(name,parents,trashed))";
const ANY_FIELDS: &str = "changes(fileId)";

#[derive(Debug, Clone)]
pub struct FolderIds {
    pub inside: HashSet<String>,
    pub above: HashMap<String, (String, HashSet<String>)>,
    pub names: HashSet<(String, String)>,
}

fn url_encode_query(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        if i > 0 {
            out.push('&');
        }
        out.push_str(&pct_encode(k));
        out.push('=');
        out.push_str(&pct_encode(v));
    }
    out
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn quoted(name: &str) -> String {
    name.replace('\\', "\\\\").replace('\'', "\\'")
}

fn parse_ids(val: Option<&Value>) -> Option<Vec<String>> {
    let arr = val?.as_array()?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(item.as_str()?.to_string());
    }
    Some(out)
}

fn is_plain(item: &Map<String, Value>, mime: Option<&str>) -> bool {
    let kind = item.get("mimeType").and_then(Value::as_str);
    let has_rk = item
        .get("resourceKey")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty());
    kind != Some(SHORTCUT_MIME) && !has_rk && (mime.is_none() || kind == mime)
}

async fn list_files<F, Fut, G>(
    ask: &F,
    q: &str,
    fields: &str,
    give_up: &G,
) -> Result<Vec<Map<String, Value>>, CloudError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<Map<String, Value>, CloudError>>,
    G: Fn() -> bool,
{
    let q_full = format!("{q} and trashed = false");
    let fields_full = format!("nextPageToken,incompleteSearch,files({fields})");
    let mut page_token: Option<String> = None;
    let mut out = Vec::new();

    loop {
        if give_up() {
            return Err(CloudError::new("given up", 0));
        }
        let mut pairs: Vec<(&str, &str)> = vec![
            ("q", &q_full),
            ("pageSize", "1000"),
            ("fields", &fields_full),
            ("supportsAllDrives", "true"),
            ("includeItemsFromAllDrives", "true"),
        ];
        if let Some(ref pt) = page_token {
            pairs.push(("pageToken", pt));
        }
        let url = format!("{FILES_URL}?{}", url_encode_query(&pairs));
        let ans = ask(url).await?;
        let incomplete = ans
            .get("incompleteSearch")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let Some(files) = ans.get("files").and_then(Value::as_array) else {
            return Err(CloudError::new("unexpected answer", 0));
        };
        if incomplete {
            return Err(CloudError::new("unexpected answer", 0));
        }
        for item in files {
            let Some(obj) = item.as_object() else {
                return Err(CloudError::new("unexpected answer", 0));
            };
            if obj.get("id").and_then(Value::as_str).is_none() {
                return Err(CloudError::new("unexpected answer", 0));
            }
            out.push(obj.clone());
        }
        match ans.get("nextPageToken") {
            None | Some(Value::Null) => return Ok(out),
            Some(Value::String(s)) if s.is_empty() => return Ok(out),
            Some(Value::String(s)) => page_token = Some(s.clone()),
            _ => return Err(CloudError::new("unexpected answer", 0)),
        }
    }
}

pub async fn start<F, Fut>(ask: &F) -> Result<String, CloudError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<Map<String, Value>, CloudError>>,
{
    let ans = ask(format!("{CHANGES_URL}/startPageToken?supportsAllDrives=true")).await?;
    match ans.get("startPageToken").and_then(Value::as_str) {
        Some(tok) if !tok.is_empty() => Ok(tok.to_string()),
        _ => Err(CloudError::new("no cursor in the answer", 0)),
    }
}

pub async fn listed<F, Fut, G>(
    ask: &F,
    path: &str,
    give_up: &G,
) -> Result<Option<FolderIds>, CloudError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<Map<String, Value>, CloudError>>,
    G: Fn() -> bool,
{
    let mut levels: Vec<(String, String, HashSet<String>)> = Vec::new();
    let mut parent = "root".to_string();

    if !path.is_empty() {
        for name in path.split('/') {
            let q = format!(
                "'{}' in parents and name = '{}'",
                quoted(&parent),
                quoted(name)
            );
            let found: Vec<Map<String, Value>> = list_files(
                ask,
                &q,
                "id,name,mimeType,parents,resourceKey",
                give_up,
            )
            .await?
            .into_iter()
            .filter(|item| item.get("name").and_then(Value::as_str) == Some(name))
            .collect();

            if found.len() != 1 {
                return Ok(None);
            }
            let Some(parents) = parse_ids(found[0].get("parents")) else {
                return Ok(None);
            };
            if parents.is_empty() || !is_plain(&found[0], Some(FOLDER_MIME)) {
                return Ok(None);
            }
            parent = found[0]["id"].as_str().unwrap().to_string();
            levels.push((parent.clone(), name.to_string(), parents.into_iter().collect()));
        }
    }

    if levels.is_empty() {
        return Ok(None);
    }

    let mut inside: HashSet<String> = HashSet::new();
    inside.insert(parent.clone());
    let mut todo = vec![parent];
    let mut group_size = GROUP_SIZE;

    while !todo.is_empty() {
        let take = group_size.min(todo.len());
        let group: Vec<String> = todo.drain(..take).collect();
        let q_inner = group
            .iter()
            .map(|id| format!("'{}' in parents", quoted(id)))
            .collect::<Vec<_>>()
            .join(" or ");
        let fields = "id,mimeType,resourceKey";
        let mut items = list_files(ask, &format!("({q_inner})"), fields, give_up).await?;
        if items.is_empty() && group.len() > 1 {
            // Work around Drive's multi-parent OR bug (rclone #3114, #4289).
            let mut solo = Vec::new();
            for one in &group {
                let one_items =
                    list_files(ask, &format!("'{}' in parents", quoted(one)), fields, give_up)
                        .await?;
                solo.extend(one_items);
            }
            if !solo.is_empty() {
                group_size = 1;
                items = solo;
            }
        }
        for item in items {
            if !is_plain(&item, None) {
                return Ok(None);
            }
            let id = item["id"].as_str().unwrap().to_string();
            let is_dir = item.get("mimeType").and_then(Value::as_str) == Some(FOLDER_MIME);
            inside.insert(id.clone());
            if is_dir {
                todo.push(id);
            }
        }
    }

    let above: HashMap<String, (String, HashSet<String>)> = levels[..levels.len() - 1]
        .iter()
        .map(|(id, name, ps)| (id.clone(), (name.clone(), ps.clone())))
        .collect();
    let mut names = HashSet::new();
    for (_, name, ps) in &levels {
        let lowered = name.to_lowercase();
        for p in ps {
            names.insert((p.clone(), lowered.clone()));
        }
    }

    Ok(Some(FolderIds {
        inside,
        above,
        names,
    }))
}

pub async fn since<F, Fut, G>(
    ask: &F,
    token: &str,
    folder: Option<&FolderIds>,
    give_up: Option<&G>,
) -> Result<Option<String>, CloudError>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<Map<String, Value>, CloudError>>,
    G: Fn() -> bool,
{
    let page_size = if folder.is_some() { "1000" } else { "1" };
    let fields = format!(
        "nextPageToken,newStartPageToken,{}",
        if folder.is_some() {
            FOLDER_FIELDS
        } else {
            ANY_FIELDS
        }
    );
    let mut current_token = token.to_string();

    for _ in 0..CHANGE_PAGES {
        let pairs = [
            ("pageToken", current_token.as_str()),
            ("pageSize", page_size),
            ("fields", fields.as_str()),
            ("includeItemsFromAllDrives", "true"),
            ("supportsAllDrives", "true"),
            ("restrictToMyDrive", "false"),
            ("includeRemoved", "true"),
        ];
        let ans = ask(format!("{CHANGES_URL}?{}", url_encode_query(&pairs))).await?;
        let changes = match ans.get("changes") {
            None => &[][..],
            Some(Value::Array(arr)) => arr.as_slice(),
            _ => return Err(CloudError::new("unexpected answer", 0)),
        };
        if !changes.is_empty() {
            match folder {
                None => return Ok(None),
                Some(fids) => {
                    if changes.iter().any(|c| touches(c, fids)) {
                        return Ok(None);
                    }
                }
            }
        }

        let more = ans.get("nextPageToken");
        let new = ans.get("newStartPageToken");
        if matches!(more, None | Some(Value::Null))
            && let Some(s) = new.and_then(Value::as_str)
            && !s.is_empty()
        {
            return Ok(Some(s.to_string()));
        }
        match more.and_then(Value::as_str) {
            Some(next_tok) if !next_tok.is_empty() => current_token = next_tok.to_string(),
            _ => return Err(CloudError::new("unexpected answer", 0)),
        }
        if let Some(g) = give_up
            && g()
        {
            return Ok(None);
        }
    }

    Ok(None)
}

fn touches(change: &Value, folder: &FolderIds) -> bool {
    let Some(obj) = change.as_object() else {
        return true;
    };
    if obj.get("changeType").and_then(Value::as_str) != Some("file") {
        return true;
    }
    let Some(fid) = obj.get("fileId").and_then(Value::as_str) else {
        return true;
    };
    if folder.inside.contains(fid) {
        return true;
    }
    let removed = obj.get("removed").and_then(Value::as_bool);
    let file = obj.get("file");
    if let Some(expected) = folder.above.get(fid) {
        return removed != Some(false) || as_listed(file).as_ref() != Some(expected);
    }
    if removed == Some(true) {
        return false;
    }
    let Some(file_obj) = file.and_then(Value::as_object) else {
        return true;
    };
    if removed != Some(false) {
        return true;
    }
    let parents = match file_obj.get("parents") {
        None => Some(Vec::new()),
        Some(v) => parse_ids(Some(v)),
    };
    let Some(parents) = parents else {
        return true;
    };
    let Some(name) = file_obj.get("name").and_then(Value::as_str) else {
        return true;
    };
    let lowered = name.to_lowercase();
    if parents
        .iter()
        .any(|p| folder.names.contains(&(p.clone(), lowered.clone())))
    {
        return true;
    }
    parents.iter().any(|p| folder.inside.contains(p))
}

fn as_listed(file: Option<&Value>) -> Option<(String, HashSet<String>)> {
    let obj = file?.as_object()?;
    if obj.get("trashed").and_then(Value::as_bool) != Some(false) {
        return None;
    }
    let name = obj.get("name").and_then(Value::as_str)?.to_string();
    let parents = parse_ids(obj.get("parents"))?;
    if parents.is_empty() {
        return None;
    }
    Some((name, parents.into_iter().collect()))
}
