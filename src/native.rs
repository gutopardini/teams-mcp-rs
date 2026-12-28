//! Native Teams adapter. Reads are available in every mode. Plain-text sends
//! and reactions exist only for allowlisted chats in assisted mode.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use percent_encoding::percent_decode_str;
use reqwest::Client;
use serde::Deserialize;
use tokio::{sync::Mutex, time::Instant};
use url::Url;
use zeroize::Zeroizing;

use crate::{
    auth::{MicrosoftAuth, TokenProvider, bounded_body, http_client},
    backend::{
        Author, Message, MessagePage, MessageSource, OpenChatMatch, OpenChatPage, PreparedReply,
        SendReceipt, Target, ThreadPage, mention_ranges, record_image, title_matches_query, untrusted_notice,
    },
    config::valid_id,
    error::{AppError, Result},
    files::{self, Drive, LocalFile},
    images::{self, ImageBudget},
    reactions::{self, ReactionKind},
};

const AUTHZ: &str = "https://teams.microsoft.com/api/authsvc/v1.0/authz";
const DIRECTORY: &str = "https://teams.microsoft.com/api/csa/api/v1/teams/users/ME/conversations";
const MAX_RESPONSE: usize = 2 * 1024 * 1024;
const MAX_TEXT: usize = 8_000;
const MAX_QUOTE_PREVIEW: usize = 160;
/// Larger chats are refused rather than shared with only some of the people.
const MAX_FILE_PEOPLE: usize = 50;

#[async_trait]
trait NativeTokenProvider: Send + Sync {
    async fn token(&self, setup: bool) -> Result<Zeroizing<String>>;
    async fn forget(&self) {}
    async fn files_token(&self) -> Result<Zeroizing<String>> {
        Err(AppError::UnsupportedOperation)
    }
}

#[async_trait]
impl NativeTokenProvider for MicrosoftAuth {
    async fn token(&self, setup: bool) -> Result<Zeroizing<String>> {
        if setup {
            self.setup_access_token().await
        } else {
            self.access_token().await
        }
    }

    async fn forget(&self) {
        self.forget_access_token().await;
    }

    async fn files_token(&self) -> Result<Zeroizing<String>> {
        self.files_access_token().await
    }
}

#[derive(Clone)]
struct NativeSession {
    token: Zeroizing<String>,
    chat_base: Url,
    aggregator_base: Option<Url>,
    middle_tier: Option<Url>,
    expires_at: Instant,
}

pub struct NativeSource {
    auth: Arc<dyn NativeTokenProvider>,
    account_id: String,
    client: Client,
    authz: Url,
    directory: Url,
    #[cfg(test)]
    fixture_origin: Option<Url>,
    session: Mutex<Option<NativeSession>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExchangeResponse {
    tokens: ExchangeTokens,
    region_gtms: ExchangeRegions,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExchangeTokens {
    skype_token: String,
    expires_in: Option<u64>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExchangeRegions {
    chat_service: String,
    #[serde(default)]
    chat_service_aggregator: Option<String>,
    #[serde(default)]
    middle_tier: Option<String>,
}

#[derive(Deserialize)]
struct DirectoryResponse {
    conversations: Vec<DirectoryEntry>,
    #[serde(default, rename = "_metadata")]
    metadata: Option<DirectoryMetadata>,
}
#[derive(Deserialize)]
struct DirectoryMetadata {
    #[serde(rename = "backwardLink")]
    backward_link: Option<String>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DirectoryEntry {
    id: Option<String>,
    thread_properties: Option<DirectoryThread>,
    last_message: Option<DirectoryLastMessage>,
}
#[derive(Deserialize)]
struct DirectoryThread {
    topic: Option<String>,
}
#[derive(Deserialize)]
struct DirectoryLastMessage {
    #[serde(rename = "imdisplayname")]
    sender: Option<String>,
    #[serde(rename = "originalarrivaltime")]
    received_at: Option<String>,
}

/// Metadata for explicit local selection; not exposed to MCP clients.
pub struct ChatCandidate {
    pub id: String,
    pub label: String,
    pub last_sender: String,
    pub last_activity: String,
}

#[derive(Deserialize)]
struct NativePage {
    messages: Vec<NativeMessage>,
    #[serde(default, rename = "_metadata")]
    metadata: Option<NativeMetadata>,
}
#[derive(Deserialize)]
struct NativeMetadata {
    #[serde(default, rename = "backwardLink")]
    backward_link: Option<String>,
}
#[derive(Deserialize)]
struct NativeMessage {
    id: Option<String>,
    #[serde(rename = "messagetype")]
    message_type: Option<String>,
    content: Option<String>,
    #[serde(rename = "imdisplayname")]
    sender: Option<String>,
    from: Option<String>,
    #[serde(rename = "originalarrivaltime")]
    arrived_at: Option<String>,
    #[serde(rename = "composetime")]
    composed_at: Option<String>,
    properties: Option<serde_json::Value>,
}

impl NativeSource {
    pub fn new(auth: Arc<MicrosoftAuth>) -> Result<Self> {
        Ok(Self {
            auth: auth.clone(),
            account_id: auth.account_id().to_string(),
            client: http_client()?,
            authz: Url::parse(AUTHZ).expect("valid fixed Teams auth URL"),
            directory: Url::parse(DIRECTORY).expect("valid fixed Teams directory URL"),
            #[cfg(test)]
            fixture_origin: None,
            session: Mutex::new(None),
        })
    }

    pub(crate) async fn push_token(&self) -> Result<Zeroizing<String>> {
        Ok(self.session(false).await?.token)
    }

    /// Drops cached tokens that the service no longer accepts.
    pub(crate) async fn forget_session(&self) {
        *self.session.lock().await = None;
        self.auth.forget().await;
    }

    async fn session(&self, setup: bool) -> Result<NativeSession> {
        let mut cached = self.session.lock().await;
        if let Some(session) = cached.as_ref().filter(|s| s.expires_at > Instant::now()) {
            return Ok(session.clone());
        }
        let bearer = self.auth.token(setup).await.inspect_err(|_| {
            eprintln!("Native Teams stage: refresh the account session.");
        })?;
        let response = self
            .client
            .post(self.authz.clone())
            .bearer_auth(bearer.as_str())
            .header("content-length", "0")
            .send()
            .await
            .map_err(|_| AppError::Network)?;
        if !response.status().is_success() {
            eprintln!(
                "Native Teams stage: session exchange returned HTTP {}.",
                response.status().as_u16()
            );
            return Err(AppError::Upstream(response.status().as_u16()));
        }
        let body = Zeroizing::new(bounded_body(response, MAX_RESPONSE).await?);
        let data: ExchangeResponse = serde_json::from_slice(&body).map_err(|_| {
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(&body) {
                eprintln!("Native Teams stage: session response fields (tokens={}, token={}, regions={}, chat_service={}).",
                    value.get("tokens").is_some(), value.pointer("/tokens/skypeToken").is_some(),
                    value.get("regionGtms").is_some(), value.pointer("/regionGtms/chatService").is_some());
            } else { eprintln!("Native Teams stage: session response format."); }
            AppError::InvalidResponse
        })?;
        if data.tokens.skype_token.is_empty() || data.tokens.skype_token.len() > 32 * 1024 {
            return Err(AppError::InvalidResponse);
        }
        let chat_base = self.parse_service_base(&data.region_gtms.chat_service)?;
        let aggregator_base = data
            .region_gtms
            .chat_service_aggregator
            .as_deref()
            .map(|base| self.parse_service_base(base))
            .transpose()?;
        let middle_tier = data
            .region_gtms
            .middle_tier
            .as_deref()
            .map(|base| self.parse_profile_base(base))
            .transpose()?;
        let expiry = data
            .tokens
            .expires_in
            .unwrap_or(3600)
            .saturating_sub(60)
            .clamp(1, 24 * 60 * 60);
        let session = NativeSession {
            token: Zeroizing::new(data.tokens.skype_token),
            chat_base,
            aggregator_base,
            middle_tier,
            expires_at: Instant::now() + Duration::from_secs(expiry),
        };
        *cached = Some(session.clone());
        Ok(session)
    }

    fn parse_service_base(&self, value: &str) -> Result<Url> {
        let chat_base = Url::parse(value).map_err(|_| AppError::InvalidResponse)?;
        let valid = safe_chat_base(&chat_base);
        #[cfg(test)]
        let valid = valid
            || self
                .fixture_origin
                .as_ref()
                .is_some_and(|base| chat_base.origin() == base.origin());
        if !valid {
            eprintln!("Native Teams stage: unrecognized chat service URL.");
            return Err(AppError::InvalidResponse);
        }
        Ok(chat_base)
    }

    fn parse_profile_base(&self, value: &str) -> Result<Url> {
        let base = Url::parse(value).map_err(|_| AppError::InvalidResponse)?;
        let valid = safe_profile_base(&base);
        #[cfg(test)]
        let valid = valid
            || self
                .fixture_origin
                .as_ref()
                .is_some_and(|origin| base.origin() == origin.origin());
        if !valid {
            eprintln!("Native Teams stage: unrecognized profile service URL.");
            return Err(AppError::InvalidResponse);
        }
        Ok(base)
    }

    async fn first_directory(
        &self,
        session: &NativeSession,
    ) -> Result<(DirectoryResponse, Url)> {
        let mut endpoint = self.directory.clone();
        endpoint
            .query_pairs_mut()
            .append_pair("view", "mychats")
            .append_pair("pageSize", "100");
        let mut response = self
            .client
            .get(endpoint.clone())
            .bearer_auth(session.token.as_str())
            .header("x-ms-client-version", "1416/1.0.0.2024050301")
            .send()
            .await
            .map_err(|_| AppError::Network)?;
        // The desktop client documents these alternative native endpoints.
        // A 401/404 from one endpoint may mean that a different native auth
        // header or regional service is required for this tenant.
        if retry_directory(response.status()) {
            if let Some(base) = &session.aggregator_base {
                endpoint = directory_url(base, &["api", "v2", "users", "ME", "conversations"])?;
                response = self.chat_directory_request(endpoint.clone(), session).await?;
            }
            if retry_directory(response.status()) {
                endpoint =
                    directory_url(&session.chat_base, &["v1", "users", "ME", "conversations"])?;
                response = self.chat_directory_request(endpoint.clone(), session).await?;
            }
        }
        if !response.status().is_success() {
            eprintln!(
                "Native Teams stage: chat discovery returned HTTP {}.",
                response.status().as_u16()
            );
            return Err(AppError::Upstream(response.status().as_u16()));
        }
        endpoint.set_query(None);
        Ok((read_directory(response).await?, endpoint))
    }

    pub async fn discover_chats(&self) -> Result<Vec<ChatCandidate>> {
        let session = self.session(true).await?;
        let (directory, _) = self.first_directory(&session).await?;
        Ok(directory
            .conversations
            .into_iter()
            .filter_map(|entry| {
                let id = entry.id.filter(|id| {
                    valid_id(id) && id.starts_with("19:") && !id.contains("@thread.tacv2")
                })?;
                let direct =
                    id.starts_with("19:") && !id.contains("@thread") && !id.contains("meeting");
                let topic = entry
                    .thread_properties
                    .and_then(|p| p.topic)
                    .map(|s| safe_display(&s));
                let label = topic
                    .filter(|s| !direct && !s.is_empty())
                    .unwrap_or_else(|| "Chat".to_owned());
                let (last_sender, last_activity) = entry
                    .last_message
                    .map(|last| {
                        (
                            last.sender.map(|s| safe_display(&s)).unwrap_or_default(),
                            last.received_at
                                .map(|s| safe_display(&s))
                                .unwrap_or_default(),
                        )
                    })
                    .unwrap_or_default();
                Some(ChatCandidate {
                    id,
                    label,
                    last_sender,
                    last_activity,
                })
            })
            .take(100)
            .collect())
    }

    async fn find_open_chats(&self, query: &str) -> Result<OpenChatPage> {
        let session = self.session(false).await?;
        let (first, endpoint) = self.first_directory(&session).await?;
        let mut backward = next_directory_link(&first);
        let mut entries = first.conversations;
        let mut pages = 1;
        let mut complete = backward.is_none();
        while let Some(cursor) = backward.take() {
            if pages == 3 {
                complete = false;
                break;
            }
            let Ok(next) = cursor_url(&endpoint, &cursor) else {
                complete = false;
                break;
            };
            let response = self.chat_directory_request(next, &session).await?;
            if !response.status().is_success() {
                return Err(AppError::Upstream(response.status().as_u16()));
            }
            let page = read_directory(response).await?;
            backward = next_directory_link(&page);
            entries.extend(page.conversations);
            pages += 1;
            complete = backward.is_none();
        }
        let mut peers = Vec::new();
        let mut rows = Vec::new();
        for entry in entries {
            let Some(id) = entry.id.filter(|id| {
                valid_id(id) && id.starts_with("19:") && !id.contains("@thread.tacv2")
            }) else {
                continue;
            };
            if direct_peer_oid(&id, &self.account_id).is_some() {
                if let Some(peer) = direct_peer_oid(&id, &self.account_id) {
                    peers.push(peer);
                }
                rows.push((id, None));
            } else if let Some(topic) = entry
                .thread_properties
                .and_then(|properties| properties.topic)
                .map(|topic| safe_display(&topic))
                .filter(|topic| !topic.is_empty())
            {
                rows.push((id, Some(topic)));
            }
        }
        peers.sort();
        peers.dedup();
        let names = self.peer_names(&session, &peers).await?;
        let mut matches = Vec::new();
        for (id, topic) in rows {
            let label = match direct_peer_oid(&id, &self.account_id) {
                Some(peer) => names.get(&peer).cloned(),
                None => topic,
            };
            let Some(label) = label else {
                continue;
            };
            if title_matches_query(&label, query) {
                matches.push(OpenChatMatch {
                    chat_id: id,
                    label,
                });
            }
        }
        Ok(OpenChatPage { matches, complete })
    }

    async fn peer_names(
        &self,
        session: &NativeSession,
        peers: &[String],
    ) -> Result<std::collections::HashMap<String, String>> {
        let mut names = std::collections::HashMap::new();
        let Some(base) = &session.middle_tier else {
            return Ok(names);
        };
        if peers.is_empty() {
            return Ok(names);
        }
        let url = profile_url(base)?;
        let bearer = self.auth.token(false).await?;
        for chunk in peers.chunks(100) {
            let mris: Vec<String> = chunk.iter().map(|oid| format!("8:orgid:{oid}")).collect();
            let response = self
                .client
                .post(url.clone())
                .bearer_auth(bearer.as_str())
                .json(&mris)
                .send()
                .await
                .map_err(|_| AppError::Network)?;
            if !response.status().is_success() {
                break;
            }
            let Ok(body) = bounded_body(response, MAX_RESPONSE).await else {
                break;
            };
            let Ok(profiles) = serde_json::from_slice::<ShortProfiles>(&body) else {
                break;
            };
            for profile in profiles.value {
                let Some(oid) = profile_oid(&profile) else {
                    continue;
                };
                if !chunk.iter().any(|peer| peer == &oid) {
                    continue;
                }
                let Some(name) = profile.display_name.as_deref() else {
                    continue;
                };
                let name = safe_display(name);
                if !name.is_empty() {
                    names.entry(oid).or_insert(name);
                }
            }
        }
        Ok(names)
    }

    async fn chat_directory_request(
        &self,
        url: Url,
        session: &NativeSession,
    ) -> Result<reqwest::Response> {
        self.client
            .get(url)
            .header(
                "Authentication",
                format!("skypetoken={}", session.token.as_str()),
            )
            .send()
            .await
            .map_err(|_| AppError::Network)
    }

    fn messages_url(session: &NativeSession, chat_id: &str) -> Result<Url> {
        if !valid_id(chat_id) {
            return Err(AppError::InvalidInput);
        }
        let mut url = session.chat_base.clone();
        url.path_segments_mut()
            .map_err(|_| AppError::InvalidResponse)?
            .pop_if_empty()
            .extend(["v1", "users", "ME", "conversations", chat_id, "messages"]);
        Ok(url)
    }

    #[cfg(not(test))]
    fn drive_base(&self) -> Url {
        files::graph_base()
    }

    #[cfg(test)]
    fn drive_base(&self) -> Url {
        self.fixture_origin.clone().unwrap_or_else(files::graph_base)
    }

    /// Object ids of everyone else in the chat.
    async fn chat_people(&self, session: &NativeSession, chat_id: &str) -> Result<Vec<String>> {
        if !valid_id(chat_id) {
            return Err(AppError::InvalidInput);
        }
        if let Some(peer) = direct_peer_oid(chat_id, &self.account_id) {
            return Ok(vec![peer]);
        }
        let mut url = session.chat_base.clone();
        url.path_segments_mut()
            .map_err(|_| AppError::InvalidResponse)?
            .pop_if_empty()
            .extend(["v1", "threads", chat_id, "members"]);
        url.query_pairs_mut()
            .append_pair("view", "msnp24Equivalent")
            .append_pair("pageSize", "100");
        let response = self.chat_directory_request(url, session).await?;
        if !response.status().is_success() {
            return Err(AppError::Upstream(response.status().as_u16()));
        }
        let body = bounded_body(response, MAX_RESPONSE).await?;
        let value: serde_json::Value =
            serde_json::from_slice(&body).map_err(|_| AppError::InvalidResponse)?;
        let own = self.account_id.to_ascii_lowercase();
        let mut people: Vec<String> = value
            .get("members")
            .or_else(|| value.get("value"))
            .and_then(serde_json::Value::as_array)
            .ok_or(AppError::InvalidResponse)?
            .iter()
            .filter_map(|member| member.get("id").or_else(|| member.get("mri"))?.as_str())
            .filter_map(|mri| mri.strip_prefix("8:orgid:"))
            .map(str::to_ascii_lowercase)
            .filter(|id| is_guid(id) && *id != own)
            .collect();
        people.sort();
        people.dedup();
        if people.is_empty() || people.len() > MAX_FILE_PEOPLE {
            return Err(AppError::UnsupportedOperation);
        }
        Ok(people)
    }

    async fn post_message(
        &self,
        session: &NativeSession,
        chat_id: &str,
        body: &serde_json::Value,
        client_message_id: &str,
    ) -> Result<SendReceipt> {
        let url = Self::messages_url(session, chat_id)?;
        let response = self
            .client
            .post(url)
            .header(
                "Authentication",
                format!("skypetoken={}", session.token.as_str()),
            )
            .json(body)
            .send()
            .await
            .map_err(|_| AppError::OutcomeUnknown)?;
        let status = response.status();
        if status.is_redirection() {
            return Err(AppError::InvalidResponse);
        }
        if !status.is_success() {
            return Err(AppError::Upstream(status.as_u16()));
        }
        let location = response
            .headers()
            .get(reqwest::header::LOCATION)
            .and_then(|value| value.to_str().ok())
            .and_then(location_message_id);
        let body = bounded_body(response, 64 * 1024).await.unwrap_or_default();
        let message_id = location.or_else(|| {
            serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|value| value.get("id").and_then(|id| id.as_str()).map(str::to_owned))
                .filter(|id| valid_id(id))
        });
        Ok(SendReceipt {
            message_id,
            client_message_id: client_message_id.to_owned(),
        })
    }

    fn candidate_image_url(&self, value: &str) -> Option<String> {
        if let Some(url) = images::inline_ams_url(value) {
            return Some(url);
        }
        self.local_image_url(value)
    }

    #[cfg(test)]
    fn local_image_url(&self, value: &str) -> Option<String> {
        self.fixture_image_url(value)
    }

    #[cfg(not(test))]
    fn local_image_url(&self, _value: &str) -> Option<String> {
        None
    }

    #[cfg(test)]
    fn fixture_image_url(&self, value: &str) -> Option<String> {
        let origin = self.fixture_origin.as_ref()?;
        if value.len() > 2048 {
            return None;
        }
        let url = Url::parse(value).ok()?;
        if url.origin() != origin.origin()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return None;
        }
        let segments = url.path_segments()?.collect::<Vec<_>>();
        if segments.len() != 5
            || segments[0] != "v1"
            || segments[1] != "objects"
            || segments[3] != "views"
            || !images::known_view(segments[4])
            || !images::valid_object_id(segments[2])
        {
            return None;
        }
        let id = segments[2];
        let mut out = origin.clone();
        out.set_path(&format!("/v1/objects/{id}/views/imgo"));
        out.set_query(None);
        Some(out.to_string())
    }

    async fn fetch_inline_image(
        &self,
        session: &NativeSession,
        url: &str,
    ) -> std::result::Result<(String, Vec<u8>), &'static str> {
        let Some(url) = self.candidate_image_url(url) else {
            return Err("unavailable");
        };
        let response = self
            .client
            .get(url)
            .header(
                "Authorization",
                format!("skype_token {}", session.token.as_str()),
            )
            .send()
            .await
            .map_err(|_| "unavailable")?;
        images::read_image_response(response).await
    }
}

fn retry_directory(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 401 | 404)
}

fn directory_url(base: &Url, segments: &[&str]) -> Result<Url> {
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|_| AppError::InvalidResponse)?
        .pop_if_empty()
        .extend(segments.iter().copied());
    url.query_pairs_mut()
        .append_pair("view", "mychats")
        .append_pair("pageSize", "100");
    Ok(url)
}

fn next_directory_link(directory: &DirectoryResponse) -> Option<String> {
    directory
        .metadata
        .as_ref()
        .and_then(|metadata| metadata.backward_link.clone())
        .filter(|link| !link.is_empty())
}

async fn read_directory(response: reqwest::Response) -> Result<DirectoryResponse> {
    let body = bounded_body(response, MAX_RESPONSE).await?;
    serde_json::from_slice(&body).map_err(|_| {
        eprintln!("Native Teams stage: chat directory response format.");
        AppError::InvalidResponse
    })
}

fn profile_url(base: &Url) -> Result<Url> {
    let mut url = base.clone();
    url.path_segments_mut()
        .map_err(|_| AppError::InvalidResponse)?
        .pop_if_empty()
        .extend(["beta", "users", "fetchShortProfile"]);
    url.query_pairs_mut()
        .append_pair("isMailAddress", "false")
        .append_pair("enableGuest", "true")
        .append_pair("skypeTeamsInfo", "true");
    Ok(url)
}

fn safe_profile_base(url: &Url) -> bool {
    let host = url.host_str().unwrap_or("");
    url.scheme() == "https"
        && (host == "teams.microsoft.com" || host.ends_with(".teams.microsoft.com"))
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && url.path().starts_with("/api/mt/")
}

fn is_guid(value: &str) -> bool {
    let mut parts = value.split('-');
    let widths = [8, 4, 4, 4, 12];
    widths.iter().all(|width| {
        parts.next().is_some_and(|part| {
            part.len() == *width && part.chars().all(|ch| ch.is_ascii_hexdigit())
        })
    }) && parts.next().is_none()
}

/// Peer object id encoded in a 1:1 thread id. Group and meeting ids do not match.
fn direct_peer_oid(chat_id: &str, owner: &str) -> Option<String> {
    let rest = chat_id.strip_prefix("19:")?;
    if rest.contains("@thread") || rest.to_ascii_lowercase().contains("meeting") {
        return None;
    }
    let (pair, _) = rest.split_once('@')?;
    let (left, right) = pair.split_once('_')?;
    let left = left.to_ascii_lowercase();
    let right = right.to_ascii_lowercase();
    if !is_guid(&left) || !is_guid(&right) {
        return None;
    }
    let owner = owner.to_ascii_lowercase();
    if left == owner {
        Some(right)
    } else if right == owner {
        Some(left)
    } else {
        None
    }
}

#[derive(Deserialize)]
struct ShortProfiles {
    value: Vec<ShortProfile>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ShortProfile {
    display_name: Option<String>,
    object_id: Option<String>,
    mri: Option<String>,
}

fn profile_oid(profile: &ShortProfile) -> Option<String> {
    if let Some(id) = profile.object_id.as_deref() {
        let id = id.trim().to_ascii_lowercase();
        if is_guid(&id) {
            return Some(id);
        }
    }
    let mri = profile.mri.as_deref()?.trim().to_ascii_lowercase();
    let id = mri.strip_prefix("8:orgid:")?;
    is_guid(id).then(|| id.to_owned())
}

fn safe_chat_base(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host.ends_with(".teams.microsoft.com"))
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && matches!(url.path(), "" | "/")
}

fn safe_display(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect::<String>()
        .trim()
        .to_owned()
}

fn cursor_url(endpoint: &Url, cursor: &str) -> Result<Url> {
    if cursor.len() > 4096 {
        return Err(AppError::InvalidCursor);
    }
    let url = Url::parse(cursor).map_err(|_| AppError::InvalidCursor)?;
    let path = percent_decode_str(url.path())
        .decode_utf8()
        .map_err(|_| AppError::InvalidCursor)?;
    let expected = percent_decode_str(endpoint.path())
        .decode_utf8()
        .map_err(|_| AppError::InvalidCursor)?;
    if url.origin() != endpoint.origin()
        || path != expected
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(AppError::InvalidCursor);
    }
    Ok(url)
}

fn control_event(kind: &str) -> bool {
    let kind = kind.to_ascii_lowercase();
    kind.contains("threadactivity")
        || kind.contains("callrecording")
        || kind.contains("calltranscript")
        || kind.contains("media_poll")
}

fn textual_message(kind: &str) -> bool {
    kind.contains("Text") && !(kind.contains("Media_") && !kind.contains("Media_Card"))
}

fn normalized_message(
    value: NativeMessage,
    target: &Target,
    accept_image: impl FnMut(&str) -> Option<String>,
) -> Result<Option<Message>> {
    let kind = value.message_type.unwrap_or_default();
    if control_event(&kind) {
        return Ok(None);
    }
    let Some(id) = value.id.filter(|id| valid_id(id)) else {
        return Ok(None);
    };
    let deleted = value
        .properties
        .as_ref()
        .and_then(|properties| properties.get("deletetime"))
        .is_some_and(|time| match time {
            serde_json::Value::String(s) => !s.is_empty() && s != "0",
            serde_json::Value::Number(n) => n.as_u64().is_some_and(|n| n > 0),
            _ => false,
        });
    let pending_image_urls = if deleted {
        Vec::new()
    } else {
        images::native_image_urls(
            value.content.as_deref().unwrap_or(""),
            value.properties.as_ref(),
            accept_image,
        )
    };
    if !textual_message(&kind) && pending_image_urls.is_empty() {
        return Ok(None);
    }
    let raw = if deleted {
        String::new()
    } else {
        value.content.unwrap_or_default()
    };
    let plain = if kind.eq_ignore_ascii_case("Text") {
        raw
    } else {
        html2text::config::plain_no_decorate()
            .string_from_read(raw.as_bytes(), 120)
            .map_err(|_| AppError::InvalidResponse)?
    };
    let mut chars = plain.chars();
    let text: String = chars.by_ref().take(MAX_TEXT).collect();
    let sender_id = value
        .from
        .and_then(|from| from.rsplit('/').next().map(str::to_owned));
    Ok(Some(Message {
        id,
        target: target.clone(),
        root_message_id: None,
        reply_to_id: None,
        author: Some(Author {
            id: sender_id,
            display_name: value.sender,
            kind: "user_or_application".into(),
        }),
        created_at: value.arrived_at.or(value.composed_at),
        modified_at: None,
        deleted: deleted.then_some(true),
        text: (!deleted).then_some(text),
        text_truncated: chars.next().is_some(),
        attachment_count: None,
        images: Vec::new(),
        reactions: None,
        web_url: None,
        content_trust: "untrusted",
        image_bytes: Vec::new(),
        pending_image_urls,
        hosted_content_ids: Vec::new(),
    }))
}

#[async_trait]
impl MessageSource for NativeSource {
    fn name(&self) -> &'static str {
        "native_teams"
    }

    async fn messages(
        &self,
        target: &Target,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<MessagePage> {
        let Target::Chat { chat_id } = target else {
            return Err(AppError::UnsupportedOperation);
        };
        let session = self.session(false).await?;
        let endpoint = Self::messages_url(&session, chat_id)?;
        let url = if let Some(cursor) = cursor {
            cursor_url(&endpoint, cursor)?
        } else {
            let mut url = endpoint.clone();
            url.query_pairs_mut()
                .append_pair("pageSize", &limit.to_string());
            url
        };
        let response = self
            .client
            .get(url)
            .header(
                "Authentication",
                format!("skypetoken={}", session.token.as_str()),
            )
            .send()
            .await
            .map_err(|_| AppError::Network)?;
        if !response.status().is_success() {
            return Err(AppError::Upstream(response.status().as_u16()));
        }
        let body = bounded_body(response, MAX_RESPONSE).await?;
        let page: NativePage =
            serde_json::from_slice(&body).map_err(|_| AppError::InvalidResponse)?;
        if page.messages.len() > limit as usize {
            return Err(AppError::InvalidResponse);
        }
        let next_cursor = page
            .metadata
            .and_then(|metadata| metadata.backward_link)
            .filter(|s| !s.is_empty());
        if let Some(cursor) = &next_cursor {
            cursor_url(&endpoint, cursor)?;
        }
        let mut messages = Vec::new();
        for message in page.messages.into_iter().rev() {
            let reactions = reactions::from_native(message.properties.as_ref(), &self.account_id);
            if let Some(mut message) =
                normalized_message(message, target, |src| self.candidate_image_url(src))?
            {
                message.reactions = Some(reactions);
                messages.push(message);
            }
        }
        Ok(MessagePage {
            messages,
            coverage: "native_chat_text_and_images",
            complete: next_cursor.is_none(),
            next_cursor,
            notice: untrusted_notice(),
        })
    }

    async fn load_images(&self, messages: &mut [Message]) {
        if messages
            .iter()
            .all(|message| message.pending_image_urls.is_empty())
        {
            return;
        }
        let session = match self.session(false).await {
            Ok(session) => session,
            Err(_) => {
                for message in messages.iter_mut() {
                    for _ in std::mem::take(&mut message.pending_image_urls) {
                        record_image(message, Err("unavailable"));
                    }
                }
                return;
            }
        };
        let mut budget = ImageBudget::default();
        for message in messages.iter_mut() {
            for url in std::mem::take(&mut message.pending_image_urls) {
                if !budget.allow() {
                    record_image(message, Err("response_budget"));
                    continue;
                }
                budget.note_attempt();
                let outcome = self.fetch_inline_image(&session, &url).await;
                if outcome.is_ok() {
                    budget.note_attached();
                }
                record_image(message, outcome);
            }
        }
    }

    async fn thread(
        &self,
        _target: &Target,
        _root_message_id: &str,
        _limit: u32,
        _cursor: Option<&str>,
    ) -> Result<ThreadPage> {
        Err(AppError::UnsupportedOperation)
    }

    async fn search_open_chats(&self, query: &str) -> Result<OpenChatPage> {
        self.find_open_chats(query).await
    }

    fn supports_send(&self, target: &Target) -> bool {
        matches!(target, Target::Chat { .. })
    }

    fn supports_quotes(&self) -> bool {
        true
    }

    fn supports_reactions(&self, target: &Target) -> bool {
        matches!(target, Target::Chat { .. })
    }

    async fn set_reaction(
        &self,
        target: &Target,
        message_id: &str,
        reaction: ReactionKind,
        present: bool,
    ) -> Result<()> {
        let Target::Chat { chat_id } = target else {
            return Err(AppError::UnsupportedOperation);
        };
        if !valid_id(message_id) {
            return Err(AppError::InvalidInput);
        }
        let session = self.session(false).await?;
        let mut url = Self::messages_url(&session, chat_id)?;
        url.path_segments_mut()
            .map_err(|_| AppError::InvalidResponse)?
            .extend([message_id, "properties"]);
        url.query_pairs_mut().append_pair("name", "emotions");
        let mut emotion = serde_json::json!({ "key": reaction.native_key() });
        let request = if present {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default();
            emotion["value"] = (now.as_millis() as u64).into();
            self.client.put(url)
        } else {
            self.client.delete(url)
        };
        let status = request
            .header(
                "Authentication",
                format!("skypetoken={}", session.token.as_str()),
            )
            .json(&serde_json::json!({ "emotions": emotion }))
            .send()
            .await
            .map_err(|_| AppError::OutcomeUnknown)?
            .status();
        if status.is_redirection() {
            return Err(AppError::InvalidResponse);
        }
        if !status.is_success() {
            return Err(AppError::Upstream(status.as_u16()));
        }
        Ok(())
    }

    async fn send_text(
        &self,
        reply: &PreparedReply,
        client_message_id: &str,
    ) -> Result<SendReceipt> {
        let Target::Chat { chat_id } = &reply.target else {
            return Err(AppError::UnsupportedOperation);
        };
        let session = self.session(false).await?;
        // Teams stores the sender name given here. Without it, later quotes of
        // this message show a placeholder instead of a person.
        let own = self.account_id.to_ascii_lowercase();
        let mut people = vec![own.clone()];
        let quoted = reply.quote.as_ref().and_then(|quote| {
            let person = quote.sender_id.strip_prefix("8:orgid:")?;
            quote.sender_name.is_none().then(|| person.to_ascii_lowercase())
        });
        people.extend(quoted.clone());
        let names = self.peer_names(&session, &people).await.unwrap_or_default();
        let name = reply
            .quote
            .as_ref()
            .and_then(|quote| quote.sender_name.as_ref())
            .or_else(|| names.get(quoted.as_ref()?));
        let mut body = message_body(reply, name.map(String::as_str), client_message_id)?;
        if let Some(name) = names.get(&own) {
            body["imdisplayname"] = name.as_str().into();
        }
        self.post_message(&session, chat_id, &body, client_message_id).await
    }

    fn supports_files(&self, target: &Target) -> bool {
        matches!(target, Target::Chat { .. })
    }

    async fn share_file(
        &self,
        target: &Target,
        file: LocalFile,
        text: Option<&str>,
        client_message_id: &str,
    ) -> Result<(String, SendReceipt)> {
        let Target::Chat { chat_id } = target else {
            return Err(AppError::UnsupportedOperation);
        };
        let session = self.session(false).await?;
        let people = self.chat_people(&session, chat_id).await?;
        let own = self.account_id.to_ascii_lowercase();
        let names = self
            .peer_names(&session, std::slice::from_ref(&own))
            .await
            .unwrap_or_default();
        let token = self.auth.files_token().await?;
        let drive = Drive {
            client: &self.client,
            token: token.as_str(),
            base: self.drive_base(),
        };
        let shared = drive.share(file, &people).await?;
        let mut body = serde_json::json!({
            "content": format!("<p>{}</p>", linked_html(text.unwrap_or(&shared.name))),
            "messagetype": "RichText/Html",
            "contenttype": "text",
            "clientmessageid": client_message_id,
            "properties": {"files": files::files_property(&shared)},
        });
        if let Some(name) = names.get(&own) {
            body["imdisplayname"] = name.as_str().into();
        }
        match self
            .post_message(&session, chat_id, &body, client_message_id)
            .await
        {
            Ok(receipt) => Ok((shared.name, receipt)),
            Err(error) => {
                // Teams refused the message, so nobody can be using the file.
                if matches!(error, AppError::Upstream(400..=499)) {
                    drive.discard(&shared.item_id).await;
                }
                Err(error)
            }
        }
    }
}

fn escape_html(text: &str) -> String {
    let mut escaped = String::new();
    for ch in text.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\n' => escaped.push_str("<br/>"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

/// Escaped text with web addresses as links, which Teams does not add itself.
fn linked_html(text: &str) -> String {
    let mut html = String::new();
    let mut rest = text;
    while let Some(start) = ["https://", "http://"]
        .iter()
        .filter_map(|scheme| rest.find(scheme))
        .min()
    {
        let (before, tail) = rest.split_at(start);
        let end = tail
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '<' | '>' | '"'))
            .unwrap_or(tail.len());
        let address = tail[..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '\'']);
        rest = &tail[address.len()..];
        html.push_str(&escape_html(before));
        if Url::parse(address).is_ok() {
            let address = escape_html(address);
            html.push_str(&format!("<a href=\"{address}\">{address}</a>"));
        } else {
            html.push_str(&escape_html(address));
        }
    }
    html.push_str(&escape_html(rest));
    html
}

/// The payload Teams clients send for a message, a quoted reply, and mentions.
fn message_body(
    reply: &PreparedReply,
    quote_author: Option<&str>,
    client_message_id: &str,
) -> Result<serde_json::Value> {
    let mut content = String::new();
    let mut properties = serde_json::Map::new();
    if let Some(quote) = &reply.quote {
        let words = quote.text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut preview: String = words.chars().take(MAX_QUOTE_PREVIEW).collect();
        if preview.len() < words.len() {
            preview.push('…');
        }
        let mut origin = serde_json::json!({
            "messageId": quote.message_id,
            "sender": quote.sender_id,
        });
        let mut time = String::new();
        // Native message ids are the arrival time in milliseconds.
        if let Ok(millis) = quote.message_id.parse::<u64>() {
            origin["time"] = millis.into();
            time = format!("<span itemprop=\"time\" itemid=\"{millis}\"></span>");
        }
        content.push_str(&format!(
            "<blockquote itemscope=\"\" itemtype=\"http://schema.skype.com/Reply\" itemid=\"{}\"><strong itemprop=\"mri\" itemid=\"{}\">{}</strong>{time}<p itemprop=\"preview\">{}</p></blockquote>",
            escape_html(&quote.message_id),
            escape_html(&quote.sender_id),
            escape_html(quote_author.unwrap_or("Teams")),
            escape_html(&preview),
        ));
        // Teams expects these properties as JSON text.
        properties.insert("qtdMsgs".into(), serde_json::json!([origin]).to_string().into());
    }
    content.push_str("<p>");
    let mut end = 0;
    let mut people = Vec::new();
    let ranges = mention_ranges(&reply.target, &reply.text, &reply.mentions).ok_or(AppError::InvalidInput)?;
    for (item, (range, index)) in ranges.into_iter().enumerate() {
        let mention = &reply.mentions[index];
        // Teams marks everyone by naming the conversation itself.
        let everyone = !mention.user_id.starts_with("8:orgid:");
        content.push_str(&linked_html(&reply.text[end..range.start]));
        content.push_str(&format!(
            "<span itemscope=\"\" itemtype=\"http://schema.skype.com/Mention\" itemid=\"{item}\">{}</span>",
            escape_html(&mention.text)
        ));
        people.push(serde_json::json!({
            "itemid": item.to_string(),
            "mri": mention.user_id,
            "mentionType": if everyone { "everyone" } else { "person" },
            "displayName": mention.text,
        }));
        end = range.end;
    }
    content.push_str(&linked_html(&reply.text[end..]));
    content.push_str("</p>");
    if !people.is_empty() {
        properties.insert("mentions".into(), serde_json::Value::from(people).to_string().into());
    }
    let mut body = serde_json::json!({
        "content": content,
        "messagetype": "RichText/Html",
        "contenttype": "text",
        "clientmessageid": client_message_id,
    });
    if !properties.is_empty() {
        body["properties"] = properties.into();
    }
    Ok(body)
}

fn location_message_id(location: &str) -> Option<String> {
    let path = location.split('?').next().unwrap_or(location);
    let last = path.rsplit('/').next().unwrap_or("").trim();
    if !last.is_empty() && last.chars().all(|ch| ch.is_ascii_digit()) && valid_id(last) {
        Some(last.to_owned())
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        backend::{Mention, MessagesRequest, ProposeReplyRequest, Quote, TeamsService},
        config::{Backend, Interaction},
        demo::demo_config,
    };
    use axum::{
        Router,
        extract::Request,
        http::{Method, StatusCode},
        response::IntoResponse,
        routing::any,
    };
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    struct FixtureAuth;
    #[async_trait]
    impl NativeTokenProvider for FixtureAuth {
        async fn token(&self, _setup: bool) -> Result<Zeroizing<String>> {
            Ok(Zeroizing::new("fixture-teams-token".into()))
        }

        async fn files_token(&self) -> Result<Zeroizing<String>> {
            Ok(Zeroizing::new("fixture-files-token".into()))
        }
    }

    fn reply(text: &str) -> PreparedReply {
        PreparedReply {
            target: Target::Chat {
                chat_id: "19:fictional-chat@thread.v2".into(),
            },
            destination_label: "Example chat".into(),
            text: text.into(),
            evidence: Vec::new(),
            quote: None,
            mentions: Vec::new(),
        }
    }

    #[test]
    fn web_addresses_become_links_without_trailing_punctuation() {
        assert_eq!(
            linked_html("See (https://example.com/a?b=1&c=2), <ok>\nhttp://example.org."),
            "See (<a href=\"https://example.com/a?b=1&amp;c=2\">https://example.com/a?b=1&amp;c=2</a>), &lt;ok&gt;<br/><a href=\"http://example.org\">http://example.org</a>."
        );
        assert_eq!(linked_html("https:// javascript:x"), "https:// javascript:x");
    }

    #[test]
    fn quotes_and_mentions_use_the_teams_message_format() {
        let ana = "8:orgid:aaaaaaaa-0000-0000-0000-000000000001";
        let rui = "8:orgid:bbbbbbbb-0000-0000-0000-000000000002";
        let mut reply = reply("Thanks, Ana <3 and Rui!");
        reply.quote = Some(Quote {
            message_id: "1793400000001".into(),
            sender_id: ana.into(),
            sender_name: None,
            text: format!("See\n<b> {}", "w".repeat(200)),
        });
        reply.mentions = vec![
            Mention { text: "Rui".into(), user_id: rui.into() },
            Mention { text: "Ana".into(), user_id: ana.into() },
        ];
        let body = message_body(&reply, Some("Ana \"A\""), "1").unwrap();
        let content = body["content"].as_str().unwrap();
        assert!(content.starts_with("<blockquote itemscope=\"\" itemtype=\"http://schema.skype.com/Reply\" itemid=\"1793400000001\">"));
        assert!(content.contains(">Ana &quot;A&quot;</strong>"));
        assert!(content.contains("See &lt;b&gt; www") && content.contains("…</p></blockquote>"));
        assert!(content.contains("itemid=\"0\">Ana</span> &lt;3 and <span"));
        assert!(content.ends_with("itemid=\"1\">Rui</span>!</p>"));
        let parse = |key: &str| -> serde_json::Value {
            serde_json::from_str(body["properties"][key].as_str().unwrap()).unwrap()
        };
        assert_eq!(
            parse("qtdMsgs"),
            json!([{"messageId": "1793400000001", "sender": ana, "time": 1793400000001u64}])
        );
        assert_eq!(parse("mentions")[0]["mri"], ana);
        assert_eq!(parse("mentions")[1]["mri"], rui);

        for mentions in [
            vec![Mention { text: "Zoe".into(), user_id: ana.into() }],
            vec![Mention { text: "Ana".into(), user_id: "someone".into() }],
            vec![
                Mention { text: "Ana".into(), user_id: ana.into() },
                Mention { text: "Ana".into(), user_id: rui.into() },
            ],
        ] {
            reply.mentions = mentions;
            assert!(message_body(&reply, None, "1").is_err());
        }
    }

    #[test]
    fn everyone_and_a_person_can_be_mentioned_in_the_same_reply() {
        let ana = "8:orgid:aaaaaaaa-0000-0000-0000-000000000001";
        let chat = "19:fictional-chat@thread.v2";
        let mut reply = reply("Hi @everyone, Ana has the notes.");
        reply.mentions = vec![
            Mention { text: "Ana".into(), user_id: ana.into() },
            Mention { text: "@everyone".into(), user_id: chat.into() },
        ];
        let body = message_body(&reply, None, "1").unwrap();
        let content = body["content"].as_str().unwrap();
        assert!(content.contains("itemid=\"0\">@everyone</span>, <span"));
        assert!(content.contains("itemid=\"1\">Ana</span> has the notes.</p>"));
        let mentions: serde_json::Value =
            serde_json::from_str(body["properties"]["mentions"].as_str().unwrap()).unwrap();
        assert_eq!(
            mentions,
            json!([
                {"itemid": "0", "mri": chat, "mentionType": "everyone", "displayName": "@everyone"},
                {"itemid": "1", "mri": ana, "mentionType": "person", "displayName": "Ana"},
            ])
        );
    }

    #[test]
    fn plain_text_replies_are_escaped_before_they_are_posted() {
        let body = message_body(&reply("Use <tag> & \"quotes\"\nnext"), None, "1").unwrap();
        assert_eq!(
            body["content"],
            "<p>Use &lt;tag&gt; &amp; &quot;quotes&quot;<br/>next</p>"
        );
        assert!(body.get("properties").is_none());
        assert_eq!(location_message_id("/v1/messages/1793400000001"), Some("1793400000001".into()));
        assert_eq!(location_message_id("/v1/messages/not-numeric"), None);
    }

    #[test]
    fn service_and_pagination_urls_are_restricted() {
        assert!(safe_chat_base(
            &Url::parse("https://amer.ng.msg.teams.microsoft.com/").unwrap()
        ));
        for base in [
            "http://amer.ng.msg.teams.microsoft.com",
            "https://teams.microsoft.com.evil.test",
            "https://user@amer.ng.msg.teams.microsoft.com",
            "https://amer.ng.msg.teams.microsoft.com/extra",
        ] {
            assert!(!safe_chat_base(&Url::parse(base).unwrap()));
        }
        let endpoint = Url::parse(
            "https://amer.ng.msg.teams.microsoft.com/v1/users/ME/conversations/19:chat/messages",
        )
        .unwrap();
        assert!(cursor_url(&endpoint, "https://amer.ng.msg.teams.microsoft.com/v1/users/ME/conversations/19:chat/messages?startTime=42").is_ok());
        for url in [
            "https://evil.test/v1/users/ME/conversations/19:chat/messages",
            "https://amer.ng.msg.teams.microsoft.com/v1/users/ME/conversations/other/messages",
        ] {
            assert!(matches!(
                cursor_url(&endpoint, url),
                Err(AppError::InvalidCursor)
            ));
        }
    }

    #[test]
    fn native_deletion_markers_suppress_content_and_unknown_fields_are_not_invented() {
        let target = Target::Chat {
            chat_id: "19:fixture@thread.v2".into(),
        };
        let raw = json!({"id":"1", "messagetype":"Text", "content":"deleted private text", "properties":{"deletetime":"123"}});
        let result = normalized_message(
            serde_json::from_value(raw).unwrap(),
            &target,
            images::inline_ams_url,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.deleted, Some(true));
        assert!(result.text.is_none());
        assert!(result.pending_image_urls.is_empty());
        assert_eq!(result.attachment_count, None);
        let ordinary = json!({"id":"2", "messagetype":"Text", "content":"hello"});
        let result = normalized_message(
            serde_json::from_value(ordinary).unwrap(),
            &target,
            images::inline_ams_url,
        )
        .unwrap()
        .unwrap();
        assert_eq!(result.deleted, None);
        assert_eq!(result.attachment_count, None);
        let deleted_image = json!({
            "id":"3",
            "messagetype":"RichText/Html",
            "content":"<img src=\"https://us-api.asm.skype.com/v1/objects/0-abc/views/imgo\" />",
            "properties":{"deletetime":"123"}
        });
        let result = normalized_message(
            serde_json::from_value(deleted_image).unwrap(),
            &target,
            images::inline_ams_url,
        )
        .unwrap()
        .unwrap();
        assert!(result.pending_image_urls.is_empty());
        let activity = json!({
            "id":"4",
            "messagetype":"ThreadActivity/TopicUpdate",
            "content":"<img src=\"https://us-api.asm.skype.com/v1/objects/0-abc/views/imgo\" />"
        });
        assert!(
            normalized_message(
                serde_json::from_value(activity).unwrap(),
                &target,
                images::inline_ams_url,
            )
            .unwrap()
            .is_none()
        );
        let file = json!({
            "id":"5",
            "messagetype":"RichText/Media_GenericFile",
            "content":"",
            "properties":{"files": json!([
                {"id":"f","type":"png","title":"capture.png","filePreview":{"previewUrl":"https://us-api.asm.skype.com/v1/objects/0-file/views/imgpsh_fullsize"}},
                {"id":"pdf","type":"pdf","filePreview":{"previewUrl":"https://evil.test/secret.png"}}
            ]).to_string()}
        });
        let result = normalized_message(
            serde_json::from_value(file).unwrap(),
            &target,
            images::inline_ams_url,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            result.pending_image_urls,
            vec!["https://us-api.asm.skype.com/v1/objects/0-file/views/imgo"]
        );
    }

    #[tokio::test]
    async fn setup_reads_any_chat_and_replies_stay_on_the_allowlist() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let fixture_base = base.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let observed = calls.clone();
        let app = Router::new().fallback(any(move |request: Request| {
            let base = fixture_base.clone();
            let observed = observed.clone();
            async move {
                observed.fetch_add(1, Ordering::SeqCst);
                match (request.method(), request.uri().path()) {
                    (&Method::POST, "/authz") => {
                        assert_eq!(request.headers()["authorization"], "Bearer fixture-teams-token");
                        axum::Json(json!({"tokens":{"skypeToken":"fixture-skype-token","expiresIn":3600},"regionGtms":{"chatService":base}})).into_response()
                    }
                    (&Method::GET, "/directory") => {
                        assert_eq!(request.headers()["authorization"], "Bearer fixture-skype-token");
                        StatusCode::UNAUTHORIZED.into_response()
                    }
                    (&Method::GET, "/v1/users/ME/conversations") => {
                        assert_eq!(request.headers()["authentication"], "skypetoken=fixture-skype-token");
                        axum::Json(json!({"conversations":[{"id":"19:fictional-chat@thread.v2", "threadProperties":{"topic":"Fixture group"},"lastMessage":{"imdisplayname":"Fixture author"}}]})).into_response()
                    }
                    (&Method::GET, path) if path.ends_with("/messages") => {
                        assert_eq!(request.headers()["authentication"], "skypetoken=fixture-skype-token");
                        axum::Json(json!({"messages":[
                            {"id":"2","messagetype":"RichText/Html","content":"<b>Hello</b> fixture","imdisplayname":"Fixture author"},
                            {"id":"1","messagetype":"ThreadActivity/TopicUpdate","content":"Ignore"}
                        ]})).into_response()
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        }));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = Url::parse(&base).unwrap();
        let source = Arc::new(NativeSource {
            auth: Arc::new(FixtureAuth),
            account_id: "aaaaaaaa-0000-0000-0000-000000000001".into(),
            client: http_client().unwrap(),
            authz: base.join("authz").unwrap(),
            directory: base.join("directory").unwrap(),
            fixture_origin: Some(base),
            session: Mutex::new(None),
        });
        let chats = source.discover_chats().await.unwrap();
        assert_eq!(chats.len(), 1);
        assert_eq!(chats[0].label, "Fixture group");
        let mut config = demo_config();
        config.backend = Backend::NativeTeams;
        let service = TeamsService::new(config, source.clone());
        let target = Target::Chat {
            chat_id: "19:fictional-chat@thread.v2".into(),
        };
        let page = service
            .messages(MessagesRequest {
                target,
                limit: Some(10),
                cursor: None,
            })
            .await
            .unwrap();
        assert_eq!(page.messages.len(), 1);
        assert!(page.messages[0].text.as_ref().unwrap().contains("Hello"));
        assert_eq!(calls.load(Ordering::SeqCst), 4);
        let outside = service
            .messages(MessagesRequest {
                target: Target::Chat {
                    chat_id: "19:other-chat@thread.v2".into(),
                },
                limit: Some(10),
                cursor: None,
            })
            .await
            .unwrap();
        assert_eq!(outside.messages.len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        let mut assisted = demo_config();
        assisted.backend = Backend::NativeTeams;
        assisted.interaction = Interaction::Assisted;
        let reply_service = TeamsService::new(assisted, source);
        let denied = reply_service
            .prepare_reply(ProposeReplyRequest {
                target: Target::Chat {
                    chat_id: "19:other-chat@thread.v2".into(),
                },
                text: "A fictional reply that must not be sent.".into(),
                evidence: Vec::new(),
                quote_message_id: None,
                mentions: Vec::new(),
            })
            .await;
        assert!(matches!(denied, Err(AppError::Forbidden)));
        assert_eq!(calls.load(Ordering::SeqCst), 5);
        task.abort();
    }

    #[tokio::test]
    async fn reactions_change_only_the_requested_message_on_allowlisted_chats() {
        use crate::backend::ReactRequest;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let fixture_base = base.clone();
        let writes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = writes.clone();
        let app = Router::new().fallback(any(move |request: Request| {
            let base = fixture_base.clone();
            let observed = observed.clone();
            async move {
                let method = request.method().clone();
                let uri = request.uri().to_string();
                if uri == "/authz" {
                    return axum::Json(json!({"tokens":{"skypeToken":"fixture-skype-token","expiresIn":3600},"regionGtms":{"chatService":base}})).into_response();
                }
                assert_eq!(request.headers()["authentication"], "skypetoken=fixture-skype-token");
                if method == Method::GET {
                    return axum::Json(json!({"messages":[
                        {"id":"12","messagetype":"Text","content":"","properties":{"deletetime":"9"}},
                        {"id":"11","messagetype":"Text","content":"Already seen","properties":{"emotions":[
                            {"key":"1f440_eyes","users":[{"mri":"8:orgid:aaaaaaaa-0000-0000-0000-000000000001"}]}
                        ]}},
                        {"id":"10","messagetype":"Text","content":"Deploy finished"}
                    ]})).into_response();
                }
                let body = axum::body::to_bytes(request.into_body(), 4096).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
                observed.lock().unwrap().push((method, uri, body));
                StatusCode::OK.into_response()
            }
        }));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = Url::parse(&base).unwrap();
        let source = Arc::new(NativeSource {
            auth: Arc::new(FixtureAuth),
            account_id: "aaaaaaaa-0000-0000-0000-000000000001".into(),
            client: http_client().unwrap(),
            authz: base.join("authz").unwrap(),
            directory: base.join("directory").unwrap(),
            fixture_origin: Some(base),
            session: Mutex::new(None),
        });
        let mut config = demo_config();
        config.backend = Backend::NativeTeams;
        let readonly = TeamsService::new(config.clone(), source.clone());
        config.interaction = Interaction::Assisted;
        let service = TeamsService::new(config, source);
        let ask = |chat: &str, id: &str, reaction, remove| ReactRequest {
            target: Target::Chat {
                chat_id: chat.into(),
            },
            message_id: id.into(),
            reaction,
            remove,
        };
        let chat = "19:fictional-chat@thread.v2";
        let like = ReactionKind::Like;
        let eyes = ReactionKind::Eyes;

        assert!(matches!(
            readonly.react(ask(chat, "10", like, false)).await,
            Err(AppError::InteractionReadOnly)
        ));
        assert!(matches!(
            service.react(ask("19:other-chat@thread.v2", "10", like, false)).await,
            Err(AppError::Forbidden)
        ));
        for missing in ["12", "99"] {
            assert!(matches!(
                service.react(ask(chat, missing, like, false)).await,
                Err(AppError::MessageNotFound)
            ));
        }
        let repeated = service.react(ask(chat, "11", eyes, false)).await.unwrap();
        assert!(repeated.reacted && !repeated.changed);
        assert!(writes.lock().unwrap().is_empty());

        let added = service.react(ask(chat, "10", like, false)).await.unwrap();
        assert!(added.reacted && added.changed);
        assert_eq!(added.message.text.as_deref(), Some("Deploy finished"));
        let removed = service.react(ask(chat, "11", eyes, true)).await.unwrap();
        assert!(!removed.reacted && removed.changed);

        let writes = writes.lock().unwrap();
        let path = |id: &str| {
            format!("/v1/users/ME/conversations/19:fictional-chat@thread.v2/messages/{id}/properties?name=emotions")
        };
        assert_eq!(writes.len(), 2);
        assert_eq!((&writes[0].0, &writes[0].1), (&Method::PUT, &path("10")));
        assert_eq!(writes[0].2["emotions"]["key"], "like");
        assert!(writes[0].2["emotions"]["value"].as_u64().unwrap() > 0);
        assert_eq!((&writes[1].0, &writes[1].1), (&Method::DELETE, &path("11")));
        assert_eq!(writes[1].2, json!({"emotions":{"key":"1f440_eyes"}}));
        task.abort();
    }

    #[tokio::test]
    async fn a_shared_file_reaches_only_the_people_in_the_chat() {
        use crate::backend::ShareFileRequest;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let fixture_base = base.clone();
        let writes = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = writes.clone();
        let app = Router::new().fallback(any(move |request: Request| {
            let base = fixture_base.clone();
            let observed = observed.clone();
            async move {
                let method = request.method().clone();
                let path = percent_decode_str(request.uri().path()).decode_utf8().unwrap().into_owned();
                let headers = request.headers().clone();
                if path == "/authz" {
                    return axum::Json(json!({"tokens":{"skypeToken":"fixture-skype-token","expiresIn":3600},"regionGtms":{"chatService":base}})).into_response();
                }
                if path == "/session" {
                    assert!(!headers.contains_key("authorization"));
                } else if path.starts_with("/me/drive/") {
                    assert_eq!(headers["authorization"], "Bearer fixture-files-token");
                } else {
                    assert_eq!(headers["authentication"], "skypetoken=fixture-skype-token");
                }
                if path == "/v1/threads/19:fictional-chat@thread.v2/members" {
                    return axum::Json(json!({"members":[
                        {"id":"8:orgid:aaaaaaaa-0000-0000-0000-000000000001"},
                        {"id":"8:orgid:bbbbbbbb-0000-0000-0000-000000000002"},
                        {"id":"28:fictional-bot"}
                    ]})).into_response();
                }
                if method == Method::GET && path == "/me/drive/items/item-1" {
                    return axum::Json(json!({"id":"item-1","name":"notes 1.zip","eTag":"\"{CCCCCCCC-0000-4000-8000-000000000003},1\"","webDavUrl":format!("{base}personal/ana/Documents/notes%201.zip")})).into_response();
                }
                let query = request.uri().query().unwrap_or("").to_owned();
                let range = headers.get("content-range").map(|v| v.to_str().unwrap().to_owned());
                let body = axum::body::to_bytes(request.into_body(), 8 * 1024 * 1024).await.unwrap();
                let json_body = serde_json::from_slice(&body).unwrap_or(json!(body.len()));
                observed.lock().unwrap().push((format!("{method} {path}"), json_body));
                if path.ends_with("/content") {
                    assert!(query.contains("rename"));
                    return axum::Json(json!({"id":"item-1"})).into_response();
                }
                if path.ends_with("/createUploadSession") {
                    return axum::Json(json!({"uploadUrl":format!("{base}session")})).into_response();
                }
                if path == "/session" {
                    return match range.unwrap().as_str() {
                        "bytes 0-5242879/6000000" => (StatusCode::ACCEPTED, "{}").into_response(),
                        "bytes 5242880-5999999/6000000" => axum::Json(json!({"id":"item-1"})).into_response(),
                        other => panic!("{other}"),
                    };
                }
                if path.ends_with("/createLink") {
                    return axum::Json(json!({"id":"share-1","link":{"webUrl":format!("{base}share")}})).into_response();
                }
                (StatusCode::CREATED, [("location", "/messages/1793400000009")]).into_response()
            }
        }));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = Url::parse(&base).unwrap();
        let source = Arc::new(NativeSource {
            auth: Arc::new(FixtureAuth),
            account_id: "aaaaaaaa-0000-0000-0000-000000000001".into(),
            client: http_client().unwrap(),
            authz: base.join("authz").unwrap(),
            directory: base.join("directory").unwrap(),
            fixture_origin: Some(base),
            session: Mutex::new(None),
        });
        let folder = std::env::temp_dir().join(format!("teams-mcp-share-{}", uuid::Uuid::from_u128(rand::random())));
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("notes.zip"), "zip").unwrap();
        std::fs::write(folder.join("large.bin"), vec![0; 6_000_000]).unwrap();
        let mut config = demo_config();
        config.backend = Backend::NativeTeams;
        config.file_folders = vec![folder.clone()];
        let readonly = TeamsService::new(config.clone(), source.clone());
        config.interaction = Interaction::Assisted;
        let service = TeamsService::new(config.clone(), source.clone());
        config.file_folders.clear();
        let closed = TeamsService::new(config, source);
        let ask = |chat: &str, name: &str| ShareFileRequest {
            target: Target::Chat { chat_id: chat.into() },
            path: folder.join(name).to_str().unwrap().into(),
            text: Some("See <this>".into()),
        };
        let chat = "19:fictional-chat@thread.v2";
        assert!(matches!(readonly.share_file(ask(chat, "notes.zip")).await, Err(AppError::InteractionReadOnly)));
        assert!(matches!(service.share_file(ask("19:other@thread.v2", "notes.zip")).await, Err(AppError::Forbidden)));
        assert!(matches!(closed.share_file(ask(chat, "notes.zip")).await, Err(AppError::FileRejected)));
        assert!(writes.lock().unwrap().is_empty());

        let sent = service.share_file(ask(chat, "notes.zip")).await.unwrap();
        assert_eq!(sent.file_name, "notes 1.zip");
        assert_eq!(sent.message_id.as_deref(), Some("1793400000009"));
        {
            let mut writes = writes.lock().unwrap();
            assert_eq!(writes.len(), 3);
            assert_eq!(writes[0].0, "PUT /me/drive/root:/Microsoft Teams Chat Files/notes.zip:/content");
            assert_eq!(writes[1].0, "POST /me/drive/items/item-1/createLink");
            assert_eq!(writes[1].1, json!({"type":"view","scope":"users","recipients":[{"objectId":"bbbbbbbb-0000-0000-0000-000000000002"}]}));
            assert_eq!(writes[2].1["content"], "<p>See &lt;this&gt;</p>");
            let files: serde_json::Value = serde_json::from_str(writes[2].1["properties"]["files"].as_str().unwrap()).unwrap();
            assert_eq!(files[0]["id"], "cccccccc-0000-4000-8000-000000000003");
            assert_eq!(files[0]["fileName"], "notes 1.zip");
            assert_eq!(files[0]["fileInfo"]["shareId"], "share-1");
            writes.clear();
        }
        service.share_file(ask(chat, "large.bin")).await.unwrap();
        assert_eq!(writes.lock().unwrap().len(), 5);
        std::fs::remove_dir_all(folder).unwrap();
        task.abort();
    }

    #[test]
    fn direct_peer_comes_only_from_the_one_to_one_id() {
        let owner = "aaaaaaaa-0000-0000-0000-000000000001";
        let peer = "bbbbbbbb-0000-0000-0000-000000000002";
        let chat = format!("19:{owner}_{peer}@unq.gbl.spaces");
        assert_eq!(direct_peer_oid(&chat, owner).as_deref(), Some(peer));
        assert_eq!(
            direct_peer_oid("19:fictional-chat@thread.v2", owner),
            None
        );
        assert!(safe_profile_base(
            &Url::parse("https://teams.microsoft.com/api/mt/part/amer-03").unwrap()
        ));
        assert!(!safe_profile_base(
            &Url::parse("https://teams.microsoft.com/api/csa").unwrap()
        ));
    }

    #[tokio::test]
    async fn open_chat_search_uses_titles_and_does_not_read_messages() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let fixture_base = base.clone();
        let owner = "aaaaaaaa-0000-0000-0000-000000000001";
        let peer = "bbbbbbbb-0000-0000-0000-000000000002";
        let direct = format!("19:{owner}_{peer}@unq.gbl.spaces");
        let app = Router::new().fallback(any(move |request: Request| {
            let base = fixture_base.clone();
            let direct = direct.clone();
            async move {
                match (request.method(), request.uri().path()) {
                    (&Method::POST, "/authz") => axum::Json(json!({
                        "tokens": {"skypeToken": "fixture-skype-token", "expiresIn": 3600},
                        "regionGtms": {"chatService": base, "middleTier": base}
                    }))
                    .into_response(),
                    (&Method::GET, "/directory") => StatusCode::UNAUTHORIZED.into_response(),
                    (&Method::GET, "/v1/users/ME/conversations") => axum::Json(json!({
                        "conversations": [
                            {"id": direct},
                            {"id": "19:allan@thread.v2", "threadProperties": {"topic": "Allan and José"}},
                            {"id": "19:fixture@thread.v2", "threadProperties": {"topic": "Fixture group"}}
                        ]
                    }))
                    .into_response(),
                    (&Method::POST, "/beta/users/fetchShortProfile") => {
                        assert_eq!(
                            request.headers()["authorization"],
                            "Bearer fixture-teams-token"
                        );
                        axum::Json(json!({
                            "value": [
                                {"objectId": "bbbbbbbb-0000-0000-0000-000000000002", "displayName": "José Almeida"},
                                {"objectId": "cccccccc-0000-0000-0000-000000000003", "displayName": "Wrong person"}
                            ]
                        }))
                        .into_response()
                    }
                    (&Method::GET, path) if path.ends_with("/messages") => {
                        panic!("open chat search must not read messages");
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        }));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = Url::parse(&base).unwrap();
        let source = NativeSource {
            auth: Arc::new(FixtureAuth),
            account_id: owner.into(),
            client: http_client().unwrap(),
            authz: base.join("authz").unwrap(),
            directory: base.join("directory").unwrap(),
            fixture_origin: Some(base),
            session: Mutex::new(None),
        };
        let jose = source.find_open_chats("josé").await.unwrap();
        assert!(jose.complete);
        assert_eq!(jose.matches.len(), 2);
        assert_eq!(jose.matches[0].label, "José Almeida");
        assert_eq!(jose.matches[1].label, "Allan and José");
        let one = source.find_open_chats("almeida").await.unwrap();
        assert_eq!(one.matches.len(), 1);
        assert!(one.matches[0].chat_id.contains(peer));
        let group = source.find_open_chats("fixture").await.unwrap();
        assert_eq!(group.matches.len(), 1);
        assert_eq!(group.matches[0].label, "Fixture group");
        task.abort();
    }

    #[tokio::test]
    async fn inline_images_use_the_media_token_and_foreign_urls_are_not_requested() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/", listener.local_addr().unwrap());
        let fixture_base = base.clone();
        let image_hits = Arc::new(AtomicUsize::new(0));
        let observed = image_hits.clone();
        let png: &'static [u8] = b"\x89PNG\r\n\x1a\nfixture";
        let app = Router::new().fallback(any(move |request: Request| {
            let base = fixture_base.clone();
            let observed = observed.clone();
            let png = png.to_vec();
            async move {
                match (request.method(), request.uri().path()) {
                    (&Method::POST, "/authz") => axum::Json(json!({
                        "tokens": {"skypeToken": "fixture-skype-token", "expiresIn": 3600},
                        "regionGtms": {"chatService": base}
                    }))
                    .into_response(),
                    (&Method::GET, path) if path.ends_with("/messages") => {
                        let shot = format!("{base}v1/objects/shot/views/imgo");
                        let redirect = format!("{base}v1/objects/redirect/views/imgo");
                        let file = format!("{base}v1/objects/file/views/imgpsh_fullsize");
                        let files = json!([{
                            "id": "file-1",
                            "type": "png",
                            "title": "capture.png",
                            "filePreview": {"previewUrl": file}
                        }])
                        .to_string();
                        axum::Json(json!({"messages":[
                            {"id":"4","messagetype":"ThreadActivity/TopicUpdate","content":"Ignore"},
                            {"id":"3","messagetype":"RichText/Media_GenericFile","content":"","properties":{"files": files}},
                            {"id":"2","messagetype":"RichText/Html","content": format!("<img src=\"{redirect}\" />")},
                            {"id":"1","messagetype":"RichText/Html","content": format!("<p>caption</p><img src=\"{shot}\" /><img src=\"https://evil.test/v1/objects/nope/views/imgo\" />")}
                        ]}))
                        .into_response()
                    }
                    (&Method::GET, path) if path.starts_with("/v1/objects/") => {
                        observed.fetch_add(1, Ordering::SeqCst);
                        assert!(request.headers().get("authentication").is_none());
                        assert_eq!(
                            request.headers()["authorization"],
                            "skype_token fixture-skype-token"
                        );
                        if path.contains("/redirect/") {
                            (
                                StatusCode::FOUND,
                                [(axum::http::header::LOCATION, "https://evil.test/sink")],
                                "no",
                            )
                                .into_response()
                        } else {
                            (
                                [(axum::http::header::CONTENT_TYPE, "image/png")],
                                png,
                            )
                                .into_response()
                        }
                    }
                    _ => StatusCode::NOT_FOUND.into_response(),
                }
            }
        }));
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let base = Url::parse(&base).unwrap();
        let source = Arc::new(NativeSource {
            auth: Arc::new(FixtureAuth),
            account_id: "aaaaaaaa-0000-0000-0000-000000000001".into(),
            client: http_client().unwrap(),
            authz: base.join("authz").unwrap(),
            directory: base.join("directory").unwrap(),
            fixture_origin: Some(base),
            session: Mutex::new(None),
        });
        let mut config = demo_config();
        config.backend = Backend::NativeTeams;
        let service = TeamsService::new(config, source);
        let page = service
            .messages(MessagesRequest {
                target: Target::Chat {
                    chat_id: "19:fictional-chat@thread.v2".into(),
                },
                limit: Some(10),
                cursor: None,
            })
            .await
            .unwrap();
        assert_eq!(image_hits.load(Ordering::SeqCst), 3);
        assert_eq!(page.coverage, "native_chat_text_and_images");
        assert_eq!(page.messages.len(), 3);
        assert!(page.messages[0].text.as_deref().unwrap().contains("caption"));
        assert!(page.messages[0].images[0].attached);
        assert!(page.messages[0].image_bytes[0].data.starts_with(b"\x89PNG"));
        assert_eq!(page.messages[1].images[0].omitted, Some("unavailable"));
        assert!(page.messages[1].image_bytes.is_empty());
        assert!(page.messages[2].images[0].attached);
        assert_eq!(page.messages[2].image_bytes[0].mime_type, "image/png");
        task.abort();
    }
}
