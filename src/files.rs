//! Local files shared in a chat. The bytes go to the signed-in user's OneDrive,
//! people in the chat get read access, and the message carries a reference.

use std::{path::PathBuf, time::Duration};

use reqwest::{Client, Method, RequestBuilder, Response, header};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::AsyncReadExt;
use url::Url;

use crate::{
    auth::bounded_body,
    error::{AppError, Result},
};

pub const MAX_FILE: u64 = 100 * 1024 * 1024;
const FOLDER: &str = "Microsoft Teams Chat Files";
const GRAPH: &str = "https://graph.microsoft.com/v1.0/";
const MAX_SIMPLE_UPLOAD: usize = 4 * 1024 * 1024;
/// Graph requires a multiple of 320 KiB for every fragment but the last.
const UPLOAD_CHUNK: usize = 5 * 1024 * 1024;
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(180);
const MAX_RESPONSE: usize = 256 * 1024;

pub struct LocalFile {
    pub name: String,
    pub bytes: Vec<u8>,
}

/// Reads one regular file from the configured folders. Links are resolved
/// first, so a link inside a folder cannot reach a file outside of it.
pub async fn read_local(folders: &[PathBuf], path: &str) -> Result<LocalFile> {
    let requested = PathBuf::from(path);
    if !requested.is_absolute() {
        return Err(AppError::InvalidInput);
    }
    let real = tokio::fs::canonicalize(&requested)
        .await
        .map_err(|_| AppError::FileRejected)?;
    let mut allowed = false;
    for folder in folders {
        let Ok(folder) = tokio::fs::canonicalize(folder).await else {
            continue;
        };
        allowed |= real.strip_prefix(&folder).is_ok_and(|inner| {
            inner
                .components()
                .all(|part| !part.as_os_str().to_string_lossy().starts_with('.'))
        });
    }
    if !allowed {
        return Err(AppError::FileRejected);
    }
    let name = real
        .file_name()
        .and_then(|name| name.to_str())
        .filter(|name| valid_name(name))
        .ok_or(AppError::FileRejected)?
        .to_owned();
    // Checked before opening: opening a pipe would block.
    let regular = tokio::fs::metadata(&real)
        .await
        .is_ok_and(|data| data.is_file());
    if !regular {
        return Err(AppError::FileRejected);
    }
    let file = tokio::fs::File::open(&real)
        .await
        .map_err(|_| AppError::FileRejected)?;
    let mut bytes = Vec::new();
    file.take(MAX_FILE + 1)
        .read_to_end(&mut bytes)
        .await
        .map_err(|_| AppError::FileRejected)?;
    if bytes.is_empty() || bytes.len() as u64 > MAX_FILE {
        return Err(AppError::FileRejected);
    }
    Ok(LocalFile { name, bytes })
}

/// Names OneDrive accepts.
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.trim() == name
        && !name.ends_with('.')
        && !name
            .chars()
            .any(|ch| ch.is_control() || "\"*:<>?/\\|".contains(ch))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DriveItem {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    e_tag: Option<String>,
    #[serde(default)]
    web_dav_url: Option<String>,
    #[serde(default)]
    web_url: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadSession {
    upload_url: String,
}

pub struct SharedFile {
    pub item_id: String,
    pub name: String,
    unique_id: String,
    object_url: Url,
    share_url: Option<String>,
    share_id: Option<String>,
}

/// The signed-in user's OneDrive, for the length of one share.
pub struct Drive<'a> {
    pub client: &'a Client,
    pub token: &'a str,
    pub base: Url,
}

pub fn graph_base() -> Url {
    Url::parse(GRAPH).expect("valid fixed Graph URL")
}

impl Drive<'_> {
    fn url(&self, segments: &[&str]) -> Result<Url> {
        let mut url = self.base.clone();
        url.path_segments_mut()
            .map_err(|_| AppError::InvalidResponse)?
            .pop_if_empty()
            .extend(["me", "drive"])
            .extend(segments);
        Ok(url)
    }

    fn request(&self, method: Method, url: Url) -> RequestBuilder {
        self.client.request(method, url).bearer_auth(self.token)
    }

    /// Uploads and grants read access to exactly these people. When a later
    /// step fails, the uploaded copy is removed.
    pub async fn share(&self, file: LocalFile, people: &[String]) -> Result<SharedFile> {
        let item_id = self.upload(file).await?;
        match self.publish(&item_id, people).await {
            Ok(shared) => Ok(shared),
            Err(error) => {
                self.discard(&item_id).await;
                Err(error)
            }
        }
    }

    /// Best effort. The item goes to the OneDrive recycle bin.
    pub async fn discard(&self, item_id: &str) {
        if let Ok(url) = self.url(&["items", item_id]) {
            let _ = self.request(Method::DELETE, url).send().await;
        }
    }

    async fn upload(&self, file: LocalFile) -> Result<String> {
        // An existing file with this name is kept; OneDrive renames the new one.
        if file.bytes.len() <= MAX_SIMPLE_UPLOAD {
            let mut url = self.url(&["root:", FOLDER, &format!("{}:", file.name), "content"])?;
            url.query_pairs_mut()
                .append_pair("@microsoft.graph.conflictBehavior", "rename");
            let response = self
                .request(Method::PUT, url)
                .timeout(UPLOAD_TIMEOUT)
                .header(header::CONTENT_TYPE, "application/octet-stream")
                .body(file.bytes)
                .send()
                .await
                .map_err(|_| AppError::Network)?;
            return Ok(read_json::<DriveItem>(response).await?.id);
        }
        let url = self.url(&[
            "root:",
            FOLDER,
            &format!("{}:", file.name),
            "createUploadSession",
        ])?;
        let response = self
            .request(Method::POST, url)
            .json(&json!({"item": {"@microsoft.graph.conflictBehavior": "rename"}}))
            .send()
            .await
            .map_err(|_| AppError::Network)?;
        let session: UploadSession = read_json(response).await?;
        let upload_url = self.storage_url(&session.upload_url)?;
        let total = file.bytes.len();
        let mut start = 0;
        for chunk in file.bytes.chunks(UPLOAD_CHUNK) {
            let end = start + chunk.len();
            // The address is already authorized. It must not receive the token.
            let response = self
                .client
                .put(upload_url.clone())
                .timeout(UPLOAD_TIMEOUT)
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{}/{total}", end - 1),
                )
                .body(chunk.to_vec())
                .send()
                .await
                .map_err(|_| AppError::Network)?;
            if end == total {
                return Ok(read_json::<DriveItem>(response).await?.id);
            }
            if !response.status().is_success() {
                return Err(AppError::Upstream(response.status().as_u16()));
            }
            start = end;
        }
        Err(AppError::InvalidResponse)
    }

    async fn publish(&self, item_id: &str, people: &[String]) -> Result<SharedFile> {
        let mut url = self.url(&["items", item_id])?;
        url.query_pairs_mut()
            .append_pair("$select", "id,name,eTag,webDavUrl,webUrl");
        let response = self
            .request(Method::GET, url)
            .send()
            .await
            .map_err(|_| AppError::Network)?;
        let item: DriveItem = read_json(response).await?;
        let address = item
            .web_dav_url
            .or(item.web_url)
            .ok_or(AppError::InvalidResponse)?;
        let mut shared = SharedFile {
            unique_id: item
                .e_tag
                .as_deref()
                .and_then(unique_id)
                .ok_or(AppError::InvalidResponse)?,
            object_url: self.storage_url(&address)?,
            name: item.name.ok_or(AppError::InvalidResponse)?,
            item_id: item.id,
            share_url: None,
            share_id: None,
        };
        // A chat with nobody else needs no grant.
        if people.is_empty() {
            return Ok(shared);
        }
        let recipients: Vec<_> = people.iter().map(|id| json!({"objectId": id})).collect();
        let link = self
            .request(Method::POST, self.url(&["items", item_id, "createLink"])?)
            .json(&json!({"type": "view", "scope": "users", "recipients": recipients}))
            .send()
            .await
            .map_err(|_| AppError::Network)?;
        if let Ok(link) = read_json::<Value>(link).await {
            if let Some(address) = link.pointer("/link/webUrl").and_then(Value::as_str) {
                shared.share_url = Some(self.storage_url(address)?.into());
                shared.share_id = link.get("id").and_then(Value::as_str).map(str::to_owned);
                return Ok(shared);
            }
        }
        let invite = self
            .request(Method::POST, self.url(&["items", item_id, "invite"])?)
            .json(&json!({
                "requireSignIn": true,
                "sendInvitation": false,
                "roles": ["read"],
                "recipients": recipients,
            }))
            .send()
            .await
            .map_err(|_| AppError::Network)?;
        read_json::<Value>(invite).await?;
        Ok(shared)
    }

    fn storage_url(&self, value: &str) -> Result<Url> {
        let url = Url::parse(value).map_err(|_| AppError::InvalidResponse)?;
        let valid = url.scheme() == "https"
            && url
                .host_str()
                .is_some_and(|host| host.ends_with(".sharepoint.com"))
            && url.port_or_known_default() == Some(443)
            && url.username().is_empty()
            && url.password().is_none();
        #[cfg(test)]
        let valid = valid || url.origin() == self.base.origin();
        if valid {
            Ok(url)
        } else {
            Err(AppError::InvalidResponse)
        }
    }
}

async fn read_json<T: serde::de::DeserializeOwned>(response: Response) -> Result<T> {
    if !response.status().is_success() {
        return Err(AppError::Upstream(response.status().as_u16()));
    }
    let body = bounded_body(response, MAX_RESPONSE).await?;
    serde_json::from_slice(&body).map_err(|_| AppError::InvalidResponse)
}

/// Teams identifies the file by the GUID inside the OneDrive eTag.
fn unique_id(etag: &str) -> Option<String> {
    etag.split(|ch: char| !(ch.is_ascii_hexdigit() || ch == '-'))
        .find_map(|part| uuid::Uuid::parse_str(part).ok())
        .map(|id| id.to_string())
}

/// `https://host/personal/<user>/`, or the host root for other layouts.
fn site_url(object: &Url) -> String {
    let mut site = object.clone();
    site.set_query(None);
    site.set_fragment(None);
    let parts: Vec<_> = object.path_segments().into_iter().flatten().take(2).collect();
    match parts[..] {
        [kind @ ("personal" | "sites" | "teams"), name] => {
            site.set_path(&format!("/{kind}/{name}/"));
        }
        _ => site.set_path("/"),
    }
    site.into()
}

/// `properties.files`, which Teams expects as JSON text.
pub fn files_property(file: &SharedFile) -> String {
    let extension = file
        .name
        .rsplit_once('.')
        .map(|(_, extension)| extension.to_lowercase())
        .unwrap_or_default();
    let site = site_url(&file.object_url);
    json!([{
        "@type": "http://schema.skype.com/File",
        "version": 2,
        "id": file.unique_id,
        "itemid": file.unique_id,
        "baseUrl": site,
        "type": extension,
        "fileType": extension,
        "title": file.name,
        "fileName": file.name,
        "state": "active",
        "objectUrl": file.object_url.as_str(),
        "providerData": "",
        "fileInfo": {
            "itemId": null,
            "fileUrl": file.object_url.as_str(),
            "siteUrl": site,
            "serverRelativeUrl": "",
            "shareUrl": file.share_url,
            "shareId": file.share_id,
        },
        "botFileProperties": {},
        "permissionScope": "users",
        "filePreview": {},
        "fileChicletState": {"serviceName": "p2p", "state": "active"},
    }])
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_details_come_from_the_drive_item() {
        let id = "aaaaaaaa-0000-4000-8000-000000000001";
        let etag = format!("\"{{{}}},2\"", id.to_uppercase());
        assert_eq!(unique_id(&etag).as_deref(), Some(id));
        assert_eq!(unique_id("\"abc,2\""), None);
        let object = Url::parse("https://x-my.sharepoint.com/personal/ana/Documents/a.zip").unwrap();
        assert_eq!(site_url(&object), "https://x-my.sharepoint.com/personal/ana/");
    }

    #[tokio::test]
    async fn only_visible_files_inside_the_folders_are_read() {
        let root = std::env::temp_dir().join(format!("teams-mcp-files-{}", uuid::Uuid::from_u128(rand::random())));
        let open = root.join("open");
        std::fs::create_dir_all(open.join(".hidden")).unwrap();
        for (path, text) in [("open/a.txt", "hello"), ("open/empty.txt", ""), ("open/.env", "x"), ("open/.hidden/b.txt", "x"), ("secret.txt", "x")] {
            std::fs::write(root.join(path), text).unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("secret.txt"), open.join("link.txt")).unwrap();
        let folders = [open.clone()];
        let read = |path: PathBuf| {
            let folders = folders.clone();
            async move { read_local(&folders, path.to_str().unwrap()).await }
        };
        let file = read(open.join("a.txt")).await.unwrap();
        assert_eq!((file.name.as_str(), file.bytes.as_slice()), ("a.txt", b"hello".as_slice()));
        for path in ["empty.txt", ".env", ".hidden/b.txt", "../secret.txt", "link.txt", "missing.txt", ""] {
            assert!(matches!(read(open.join(path)).await, Err(AppError::FileRejected)), "{path}");
        }
        assert!(matches!(read_local(&folders, "a.txt").await, Err(AppError::InvalidInput)));
        assert!(matches!(read_local(&[], open.join("a.txt").to_str().unwrap()).await, Err(AppError::FileRejected)));
        std::fs::remove_dir_all(root).unwrap();
    }
}
