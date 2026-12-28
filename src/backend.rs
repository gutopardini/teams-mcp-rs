use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    config::{Config, Interaction, valid_id},
    error::{AppError, Result},
    files::{self, LocalFile},
    locale,
    reactions::{Reaction, ReactionKind, has_own},
};

pub const MAX_PAGE_SIZE: u32 = 50;

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum Target {
    Channel { team_id: String, channel_id: String },
    Chat { chat_id: String },
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MessagesRequest {
    pub target: Target,
    #[schemars(description = "Number of messages, from 1 to 50; defaults to 25")]
    pub limit: Option<u32>,
    #[schemars(description = "Opaque cursor returned for this exact resource")]
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ThreadRequest {
    pub team_id: String,
    pub channel_id: String,
    pub root_message_id: String,
    #[schemars(description = "Number of replies, from 1 to 50; defaults to 25")]
    pub limit: Option<u32>,
    #[schemars(description = "Opaque reply cursor returned for this exact thread")]
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SearchRequest {
    pub target: Target,
    #[schemars(description = "Case-insensitive text query, at most 256 characters")]
    pub query: String,
    #[schemars(description = "Maximum pages to scan, from 1 to 3; defaults to 1")]
    pub max_pages: Option<u32>,
    #[schemars(description = "Opaque cursor returned for this exact resource")]
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Author {
    pub id: Option<String>,
    pub display_name: Option<String>,
    pub kind: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Message {
    pub id: String,
    pub target: Target,
    pub root_message_id: Option<String>,
    pub reply_to_id: Option<String>,
    pub author: Option<Author>,
    pub created_at: Option<String>,
    pub modified_at: Option<String>,
    /// None when the backend cannot determine deletion state reliably.
    pub deleted: Option<bool>,
    pub text: Option<String>,
    pub text_truncated: bool,
    /// None when the backend cannot determine the count reliably.
    pub attachment_count: Option<usize>,
    /// Inline images. Bytes travel as MCP image blocks, not in this JSON value.
    pub images: Vec<MessageImage>,
    /// None when the backend does not report reactions.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reactions: Option<Vec<Reaction>>,
    pub web_url: Option<String>,
    pub content_trust: &'static str,
    #[serde(skip)]
    pub image_bytes: Vec<ImageBytes>,
    #[serde(skip)]
    pub pending_image_urls: Vec<String>,
    #[serde(skip)]
    pub hosted_content_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct MessageImage {
    pub index: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    pub attached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub omitted: Option<&'static str>,
}

#[derive(Clone, Debug)]
pub struct ImageBytes {
    pub index: u32,
    pub mime_type: String,
    pub data: Vec<u8>,
}

pub fn record_image(
    message: &mut Message,
    outcome: std::result::Result<(String, Vec<u8>), &'static str>,
) {
    let index = u32::try_from(message.images.len()).unwrap_or(u32::MAX);
    match outcome {
        Ok((mime, data)) => {
            message.images.push(MessageImage {
                index,
                mime_type: Some(mime.clone()),
                attached: true,
                omitted: None,
            });
            message.image_bytes.push(ImageBytes {
                index,
                mime_type: mime,
                data,
            });
        }
        Err(reason) => message.images.push(MessageImage {
            index,
            mime_type: None,
            attached: false,
            omitted: Some(reason),
        }),
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct MessagePage {
    pub messages: Vec<Message>,
    /// Channel listings contain root posts; replies require the thread tool.
    pub coverage: &'static str,
    pub next_cursor: Option<String>,
    pub complete: bool,
    pub notice: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ThreadPage {
    pub root: Message,
    pub replies: Vec<Message>,
    pub next_cursor: Option<String>,
    pub complete: bool,
    pub notice: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolveRequest {
    #[schemars(description = "Chat or channel label, or an exact conversation ID")]
    pub query: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct FindRequest {
    pub target: Target,
    #[schemars(description = "Case-insensitive author display name, from 2 to 128 characters")]
    pub author: String,
    #[schemars(description = "Optional case-insensitive text filter, at most 256 characters")]
    pub query: Option<String>,
    #[schemars(description = "Maximum pages to scan, from 1 to 3; defaults to 1")]
    pub max_pages: Option<u32>,
    #[schemars(description = "Opaque cursor returned for this exact resource")]
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EvidenceCite {
    pub message_id: String,
    pub excerpt: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProposeReplyRequest {
    pub target: Target,
    #[schemars(description = "Exact reply text to show the user. It is not sent unless they confirm.")]
    pub text: String,
    #[schemars(description = "One to five quotes that must match fetched messages")]
    pub evidence: Vec<EvidenceCite>,
    #[serde(default)]
    #[schemars(description = "Show the reply as a Teams quote of this message. It must also be one of the evidence message IDs. Native chats only.")]
    pub quote_message_id: Option<String>,
    #[serde(default)]
    #[schemars(description = "People to notify, or everyone in the chat. At most five. Native chats only.")]
    pub mentions: Vec<Mention>,
}

#[derive(Clone, Debug, Deserialize, Serialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Mention {
    #[schemars(description = "Name exactly as it appears in the reply text. Its first occurrence becomes the mention.")]
    pub text: String,
    #[schemars(description = "author.id of a fetched message, such as 8:orgid:<uuid>. To notify everyone in a group chat, use the target chat_id itself, once, with text such as @everyone. Do this only when the user asked to notify the whole chat.")]
    pub user_id: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReactRequest {
    pub target: Target,
    #[schemars(description = "ID of a message fetched from this chat")]
    pub message_id: String,
    pub reaction: ReactionKind,
    #[serde(default)]
    #[schemars(description = "Take back this reaction instead of adding it. Defaults to false.")]
    pub remove: bool,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ShareFileRequest {
    pub target: Target,
    #[schemars(description = "Absolute path of one local file inside a folder listed in file_folders")]
    pub path: String,
    #[serde(default)]
    #[schemars(description = "Optional plain text shown with the file. Defaults to the file name.")]
    pub text: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ShareFileOutcome {
    pub sent: bool,
    pub destination_label: String,
    /// OneDrive may have renamed the file to keep an existing one.
    pub file_name: String,
    pub size_bytes: usize,
    pub message_id: Option<String>,
    pub notice: String,
}

/// The message is returned so the caller can see what it reacted to.
#[derive(Clone, Debug, Serialize)]
pub struct ReactOutcome {
    /// Whether the signed-in account now holds this reaction.
    pub reacted: bool,
    /// False when the reaction was already in the requested state.
    pub changed: bool,
    pub reaction: ReactionKind,
    pub destination_label: String,
    pub message: Message,
    pub notice: String,
}

/// The message a reply is attached to, taken from the fetched page.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Quote {
    pub message_id: String,
    pub sender_id: String,
    pub sender_name: Option<String>,
    pub text: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PollRequest {
    #[schemars(description = "Watch label. Omit only when one watch is configured.")]
    pub label: Option<String>,
    #[schemars(description = "Previous baseline_id. Omit to use the baseline remembered by this process.")]
    pub since_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct ResolveCandidate {
    pub target: Target,
    pub label: String,
    pub match_quality: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct ResolveOutcome {
    pub status: &'static str,
    pub selected: Option<Target>,
    pub candidates: Vec<ResolveCandidate>,
    pub notice: String,
}

#[derive(Clone, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct OpenChatQuery {
    #[schemars(
        description = "Text from the open-chat search box. It matches chat titles only and does not read messages."
    )]
    pub query: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct OpenChatMatch {
    pub chat_id: String,
    pub label: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct OpenChatPage {
    pub matches: Vec<OpenChatMatch>,
    pub complete: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct OpenChatCandidate {
    pub target: Target,
    pub label: String,
    pub authorized: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct OpenChatOutcome {
    pub status: &'static str,
    pub selected: Option<Target>,
    pub candidates: Vec<OpenChatCandidate>,
    pub complete: bool,
    pub notice: String,
}

/// Case-insensitive substring of a chat title, matching the open-chat list.
/// The query is matched as typed aside from case. Accents stay significant.
pub fn title_matches_query(title: &str, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    if title.is_ascii() && query.is_ascii() {
        let needle = query.as_bytes();
        return title.len() >= needle.len()
            && title.as_bytes().windows(needle.len()).any(|window| {
                window
                    .iter()
                    .zip(needle)
                    .all(|(byte, expected)| byte.to_ascii_lowercase() == *expected)
            });
    }
    title.to_lowercase().contains(&query)
}

#[derive(Clone, Debug, Serialize)]
pub struct FindOutcome {
    pub status: &'static str,
    pub authors: Vec<String>,
    pub messages: Vec<Message>,
    pub coverage: &'static str,
    pub pages_scanned: u32,
    pub complete: bool,
    pub next_cursor: Option<String>,
    pub notice: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct VerifiedEvidence {
    pub message_id: String,
    pub excerpt: String,
    pub author: Option<String>,
    pub created_at: Option<String>,
}

#[derive(Clone, Debug)]
pub struct PreparedReply {
    pub target: Target,
    pub destination_label: String,
    pub text: String,
    pub evidence: Vec<VerifiedEvidence>,
    pub quote: Option<Quote>,
    pub mentions: Vec<Mention>,
}

#[derive(Clone, Debug, Serialize)]
pub struct SendReceipt {
    pub message_id: Option<String>,
    pub client_message_id: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct PollOutcome {
    pub status: &'static str,
    pub label: Option<String>,
    pub purpose: Option<String>,
    pub baseline_id: Option<String>,
    pub messages: Vec<Message>,
    pub truncated: bool,
    pub notice: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct SearchPage {
    pub hits: Vec<Message>,
    pub coverage: &'static str,
    pub pages_scanned: u32,
    pub messages_scanned: usize,
    pub results_truncated: bool,
    pub source_text_truncated: bool,
    pub next_cursor: Option<String>,
    pub complete: bool,
    pub notice: String,
}

#[async_trait]
pub trait MessageSource: Send + Sync {
    fn name(&self) -> &'static str;

    async fn messages(
        &self,
        target: &Target,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<MessagePage>;

    async fn thread(
        &self,
        target: &Target,
        root_message_id: &str,
        limit: u32,
        cursor: Option<&str>,
    ) -> Result<ThreadPage>;

    fn supports_send(&self, _target: &Target) -> bool {
        false
    }

    async fn send_text(
        &self,
        _reply: &PreparedReply,
        _client_message_id: &str,
    ) -> Result<SendReceipt> {
        Err(AppError::UnsupportedOperation)
    }

    /// Whether [`Self::send_text`] can attach a quote and mentions.
    fn supports_quotes(&self) -> bool {
        false
    }

    fn supports_reactions(&self, _target: &Target) -> bool {
        false
    }

    /// Adds or removes the signed-in account's own reaction.
    async fn set_reaction(
        &self,
        _target: &Target,
        _message_id: &str,
        _reaction: ReactionKind,
        _present: bool,
    ) -> Result<()> {
        Err(AppError::UnsupportedOperation)
    }

    fn supports_files(&self, _target: &Target) -> bool {
        false
    }

    /// Uploads the file, lets the people in the chat read it, and posts it.
    /// Returns the final file name.
    async fn share_file(
        &self,
        _target: &Target,
        _file: LocalFile,
        _text: Option<&str>,
        _client_message_id: &str,
    ) -> Result<(String, SendReceipt)> {
        Err(AppError::UnsupportedOperation)
    }

    /// Titles of chats already open in Teams. The default does not invent a directory.
    async fn search_open_chats(&self, _query: &str) -> Result<OpenChatPage> {
        Err(AppError::UnsupportedOperation)
    }

    /// Fills [`Message::images`] from URLs already extracted for these messages.
    async fn load_images(&self, _messages: &mut [Message]) {}
}

#[derive(Clone)]
pub struct TeamsService {
    pub config: Arc<Config>,
    source: Arc<dyn MessageSource>,
    watch_state: Arc<Mutex<HashMap<String, String>>>,
}

impl TeamsService {
    pub fn new(config: Config, source: Arc<dyn MessageSource>) -> Self {
        Self {
            config: Arc::new(config),
            source,
            watch_state: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub fn source_name(&self) -> &'static str {
        self.source.name()
    }

    pub async fn messages(&self, request: MessagesRequest) -> Result<MessagePage> {
        self.read_messages(request, true).await
    }

    async fn read_messages(&self, request: MessagesRequest, images: bool) -> Result<MessagePage> {
        let limit = self.validate_read(&request.target, request.limit, request.cursor.as_deref())?;
        let mut page = self
            .source
            .messages(&request.target, limit, request.cursor.as_deref())
            .await?;
        if images {
            self.source.load_images(&mut page.messages).await;
        }
        page.notice = locale::text_for(&self.config.language, "notice-untrusted");
        Ok(page)
    }

    pub async fn thread(&self, request: ThreadRequest) -> Result<ThreadPage> {
        let target = Target::Channel {
            team_id: request.team_id,
            channel_id: request.channel_id,
        };
        let limit = self.validate_read(&target, request.limit, request.cursor.as_deref())?;
        if !valid_id(&request.root_message_id) {
            return Err(AppError::InvalidInput);
        }
        let mut page = self
            .source
            .thread(
                &target,
                &request.root_message_id,
                limit,
                request.cursor.as_deref(),
            )
            .await?;
        let mut bundled = vec![page.root.clone()];
        bundled.extend(page.replies.iter().cloned());
        self.source.load_images(&mut bundled).await;
        page.root = bundled.remove(0);
        page.replies = bundled;
        page.notice = locale::text_for(&self.config.language, "notice-untrusted");
        Ok(page)
    }

    pub async fn search(&self, request: SearchRequest) -> Result<SearchPage> {
        let query = request.query.trim();
        let max_pages = request.max_pages.unwrap_or(1);
        if query.is_empty()
            || query.chars().count() > 256
            || query.chars().any(char::is_control)
            || !(1..=3).contains(&max_pages)
        {
            return Err(AppError::InvalidInput);
        }
        let query = query.to_lowercase();
        let mut cursor = request.cursor;
        let mut hits = Vec::new();
        let mut scanned = 0;
        let mut pages_scanned = 0;
        let mut truncated = false;
        let mut source_text_truncated = false;
        let mut coverage = message_coverage(&request.target);
        for _ in 0..max_pages {
            let page = self
                .messages(MessagesRequest {
                    target: request.target.clone(),
                    limit: Some(25),
                    cursor,
                })
                .await?;
            coverage = page.coverage;
            pages_scanned += 1;
            scanned += page.messages.len();
            for message in page.messages {
                source_text_truncated |= message.text_truncated;
                if message
                    .text
                    .as_ref()
                    .is_some_and(|text| text.to_lowercase().contains(&query))
                {
                    if hits.len() < 20 {
                        hits.push(message);
                    } else {
                        truncated = true;
                    }
                }
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        Ok(SearchPage {
            hits,
            coverage,
            pages_scanned,
            messages_scanned: scanned,
            results_truncated: truncated,
            source_text_truncated,
            complete: cursor.is_none() && !truncated && !source_text_truncated,
            next_cursor: cursor,
            notice: locale::text_for(&self.config.language, "notice-untrusted"),
        })
    }

    pub fn resolve(&self, request: ResolveRequest) -> Result<ResolveOutcome> {
        let query = request.query.trim();
        if query.is_empty()
            || query.chars().count() > 256
            || query.chars().any(char::is_control)
        {
            return Err(AppError::InvalidInput);
        }
        let query_n = query.to_lowercase();
        let mut exact = Vec::new();
        let mut partial = Vec::new();
        for chat in &self.config.chats {
            let label_n = chat.label.trim().to_lowercase();
            let candidate = ResolveCandidate {
                target: Target::Chat {
                    chat_id: chat.chat_id.clone(),
                },
                label: chat.label.clone(),
                match_quality: "exact",
            };
            if label_n == query_n || chat.chat_id.to_lowercase() == query_n {
                exact.push(candidate);
            } else if query.chars().count() >= 2 && label_n.contains(&query_n) {
                partial.push(ResolveCandidate {
                    match_quality: "partial",
                    ..candidate
                });
            }
        }
        for channel in &self.config.channels {
            let label_n = channel.label.trim().to_lowercase();
            let candidate = ResolveCandidate {
                target: Target::Channel {
                    team_id: channel.team_id.to_string(),
                    channel_id: channel.channel_id.clone(),
                },
                label: channel.label.clone(),
                match_quality: "exact",
            };
            if label_n == query_n || channel.channel_id.to_lowercase() == query_n {
                exact.push(candidate);
            } else if query.chars().count() >= 2 && label_n.contains(&query_n) {
                partial.push(ResolveCandidate {
                    match_quality: "partial",
                    ..candidate
                });
            }
        }
        if exact.len() == 1 {
            let selected = exact[0].target.clone();
            return Ok(ResolveOutcome {
                status: "resolved",
                selected: Some(selected),
                candidates: exact,
                notice: locale::text_for(&self.config.language, "notice-untrusted"),
            });
        }
        let mut candidates = if exact.is_empty() { partial } else { exact };
        if candidates.is_empty() {
            candidates = self.listed_resources();
        }
        Ok(ResolveOutcome {
            status: if candidates.is_empty() {
                "not_found"
            } else {
                "needs_confirmation"
            },
            selected: None,
            candidates,
            notice: locale::text_for(&self.config.language, "notice-ask-which"),
        })
    }

    pub async fn search_open_chats(&self, request: OpenChatQuery) -> Result<OpenChatOutcome> {
        let query = request.query.trim();
        if query.chars().count() == 0
            || query.chars().count() > 256
            || query.chars().any(char::is_control)
        {
            return Err(AppError::InvalidInput);
        }
        let page = self.source.search_open_chats(query).await?;
        let mut matches = page.matches;
        let truncated = matches.len() > 20;
        matches.truncate(20);
        let unique = matches.len() == 1 && page.complete && !truncated;
        let selected = unique.then(|| Target::Chat {
            chat_id: matches[0].chat_id.clone(),
        });
        let status = if matches.is_empty() {
            "not_found"
        } else if unique {
            "resolved"
        } else {
            "needs_confirmation"
        };
        let notice_key = if !page.complete {
            "notice-open-chat-partial"
        } else if matches.is_empty() {
            "notice-open-chat-none"
        } else if unique {
            "notice-untrusted"
        } else {
            "notice-ask-which"
        };
        let candidates = matches
            .into_iter()
            .map(|chat| OpenChatCandidate {
                authorized: self.config.allows_chat(&chat.chat_id),
                target: Target::Chat {
                    chat_id: chat.chat_id,
                },
                label: chat.label,
            })
            .collect();
        Ok(OpenChatOutcome {
            status,
            selected,
            candidates,
            complete: page.complete && !truncated,
            notice: locale::text_for(&self.config.language, notice_key),
        })
    }

    pub async fn find(&self, request: FindRequest) -> Result<FindOutcome> {
        let author = request.author.trim();
        let max_pages = request.max_pages.unwrap_or(1);
        let text_query = request.query.as_deref().map(str::trim).filter(|q| !q.is_empty());
        if !(2..=128).contains(&author.chars().count())
            || author.chars().any(char::is_control)
            || !(1..=3).contains(&max_pages)
            || text_query.is_some_and(|query| {
                query.chars().count() > 256 || query.chars().any(char::is_control)
            })
        {
            return Err(AppError::InvalidInput);
        }
        let author_n = author.to_lowercase();
        let text_n = text_query.map(|query| query.to_lowercase());
        let mut cursor = request.cursor;
        let mut names = Vec::new();
        let mut messages = Vec::new();
        let mut pages_scanned = 0;
        let mut coverage = message_coverage(&request.target);
        let mut next_cursor = None;
        for _ in 0..max_pages {
            let page = self
                .messages(MessagesRequest {
                    target: request.target.clone(),
                    limit: Some(25),
                    cursor,
                })
                .await?;
            coverage = page.coverage;
            pages_scanned += 1;
            for message in page.messages {
                let Some(name) = message
                    .author
                    .as_ref()
                    .and_then(|author| author.display_name.clone())
                    .filter(|name| name.to_lowercase().contains(&author_n))
                else {
                    continue;
                };
                if !names.iter().any(|known: &String| known == &name) && names.len() < 10 {
                    names.push(name.clone());
                }
                let text_matches = text_n.as_ref().is_none_or(|query| {
                    message
                        .text
                        .as_ref()
                        .is_some_and(|text| text.to_lowercase().contains(query))
                });
                if text_matches && messages.len() < 20 {
                    messages.push(message);
                }
            }
            next_cursor = page.next_cursor;
            cursor = next_cursor.clone();
            if cursor.is_none() {
                break;
            }
        }
        if names.len() != 1 {
            let notice_key = if names.is_empty() {
                "notice-untrusted"
            } else {
                "notice-ask-which"
            };
            return Ok(FindOutcome {
                status: if names.is_empty() {
                    "none"
                } else {
                    "needs_confirmation"
                },
                authors: names,
                messages: Vec::new(),
                coverage,
                pages_scanned,
                complete: false,
                next_cursor: None,
                notice: locale::text_for(&self.config.language, notice_key),
            });
        }
        let only = names[0].clone();
        messages.retain(|message| {
            message
                .author
                .as_ref()
                .and_then(|author| author.display_name.as_deref())
                == Some(only.as_str())
        });
        Ok(FindOutcome {
            status: if messages.is_empty() { "none" } else { "matched" },
            authors: names,
            messages,
            coverage,
            pages_scanned,
            complete: next_cursor.is_none(),
            next_cursor,
            notice: locale::text_for(&self.config.language, "notice-untrusted"),
        })
    }

    pub async fn prepare_reply(&self, request: ProposeReplyRequest) -> Result<PreparedReply> {
        if self.config.interaction != Interaction::Assisted {
            return Err(AppError::InteractionReadOnly);
        }
        self.validate_send(&request.target)?;
        if !self.source.supports_send(&request.target) {
            return Err(AppError::UnsupportedOperation);
        }
        let text = request.text.trim();
        if text.chars().count() == 0
            || text.chars().count() > 4_000
            || !plain_reply_text(text)
            || request.evidence.is_empty()
            || request.evidence.len() > 5
        {
            return Err(AppError::InvalidInput);
        }
        if (request.quote_message_id.is_some() || !request.mentions.is_empty())
            && !self.source.supports_quotes()
        {
            return Err(AppError::UnsupportedOperation);
        }
        if mention_ranges(&request.target, text, &request.mentions).is_none()
            || request.quote_message_id.as_ref().is_some_and(|id| {
                !request.evidence.iter().any(|cite| &cite.message_id == id)
            })
        {
            return Err(AppError::InvalidInput);
        }
        let mut quote = None;
        let mut wanted = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for cite in &request.evidence {
            let excerpt = cite.excerpt.trim();
            if !valid_id(&cite.message_id)
                || excerpt.chars().count() == 0
                || excerpt.chars().count() > 400
                || excerpt.chars().any(char::is_control)
                || !seen.insert(cite.message_id.as_str())
            {
                return Err(AppError::InvalidInput);
            }
            wanted.push((cite.message_id.as_str(), excerpt));
        }
        let mut found = Vec::new();
        let mut cursor = None;
        for _ in 0..3 {
            let page = self
                .read_messages(
                    MessagesRequest {
                        target: request.target.clone(),
                        limit: Some(25),
                        cursor,
                    },
                    false,
                )
                .await?;
            for message in &page.messages {
                if message.text_truncated {
                    continue;
                }
                let Some(body) = message.text.as_deref() else {
                    continue;
                };
                if let Some((_, excerpt)) = wanted.iter().find(|(id, _)| *id == message.id) {
                    if body.contains(excerpt) {
                        if request.quote_message_id.as_ref() == Some(&message.id) {
                            quote = Some(quoted(message, body)?);
                        }
                        found.push(VerifiedEvidence {
                            message_id: message.id.clone(),
                            excerpt: (*excerpt).to_owned(),
                            author: message
                                .author
                                .as_ref()
                                .and_then(|author| author.display_name.clone()),
                            created_at: message.created_at.clone(),
                        });
                    }
                }
            }
            if found.len() == wanted.len() || page.next_cursor.is_none() {
                break;
            }
            cursor = page.next_cursor;
        }
        if found.len() != wanted.len() {
            return Err(AppError::EvidenceRejected);
        }
        let label = self.destination_label(&request.target);
        Ok(PreparedReply {
            target: request.target,
            destination_label: label,
            text: text.to_owned(),
            evidence: found,
            quote,
            mentions: request.mentions,
        })
    }

    pub async fn publish_prepared(&self, prepared: &PreparedReply) -> Result<SendReceipt> {
        if self.config.interaction != Interaction::Assisted {
            return Err(AppError::InteractionReadOnly);
        }
        self.validate_send(&prepared.target)?;
        if !self.source.supports_send(&prepared.target) {
            return Err(AppError::UnsupportedOperation);
        }
        if !plain_reply_text(&prepared.text) {
            return Err(AppError::InvalidInput);
        }
        let client_message_id = new_client_message_id();
        self.source
            .send_text(prepared, &client_message_id)
            .await
    }

    pub async fn share_file(&self, request: ShareFileRequest) -> Result<ShareFileOutcome> {
        if self.config.interaction != Interaction::Assisted {
            return Err(AppError::InteractionReadOnly);
        }
        self.validate_send(&request.target)?;
        if !self.source.supports_files(&request.target) {
            return Err(AppError::UnsupportedOperation);
        }
        let text = request.text.as_deref().map(str::trim).filter(|text| !text.is_empty());
        if text.is_some_and(|text| text.chars().count() > 4_000 || !plain_reply_text(text)) {
            return Err(AppError::InvalidInput);
        }
        let file = files::read_local(&self.config.file_folders, &request.path).await?;
        let size_bytes = file.bytes.len();
        let (file_name, receipt) = self
            .source
            .share_file(&request.target, file, text, &new_client_message_id())
            .await?;
        Ok(ShareFileOutcome {
            sent: true,
            destination_label: self.destination_label(&request.target),
            file_name,
            size_bytes,
            message_id: receipt.message_id,
            notice: locale::text_for(&self.config.language, "notice-file-shared"),
        })
    }

    pub async fn react(&self, request: ReactRequest) -> Result<ReactOutcome> {
        if self.config.interaction != Interaction::Assisted {
            return Err(AppError::InteractionReadOnly);
        }
        self.validate_send(&request.target)?;
        if !self.source.supports_reactions(&request.target) {
            return Err(AppError::UnsupportedOperation);
        }
        if !valid_id(&request.message_id) {
            return Err(AppError::InvalidInput);
        }
        let message = self
            .recent_message(&request.target, &request.message_id)
            .await?
            .filter(|message| message.deleted != Some(true))
            .ok_or(AppError::MessageNotFound)?;
        let present = !request.remove;
        let changed = has_own(message.reactions.as_deref(), request.reaction) != present;
        if changed {
            self.source
                .set_reaction(&request.target, &message.id, request.reaction, present)
                .await?;
        }
        Ok(ReactOutcome {
            reacted: present,
            changed,
            reaction: request.reaction,
            destination_label: self.destination_label(&request.target),
            message,
            notice: locale::text_for(&self.config.language, "notice-reacted"),
        })
    }

    /// Looks for one message in the same three pages that reply evidence uses.
    async fn recent_message(&self, target: &Target, id: &str) -> Result<Option<Message>> {
        let mut cursor = None;
        for _ in 0..3 {
            let page = self
                .read_messages(
                    MessagesRequest {
                        target: target.clone(),
                        limit: Some(25),
                        cursor,
                    },
                    false,
                )
                .await?;
            if let Some(message) = page.messages.into_iter().find(|message| message.id == id) {
                return Ok(Some(message));
            }
            cursor = page.next_cursor;
            if cursor.is_none() {
                break;
            }
        }
        Ok(None)
    }

    pub async fn poll(&self, request: PollRequest) -> Result<PollOutcome> {
        self.poll_watch(request, true).await
    }

    pub(crate) async fn poll_watch(
        &self,
        request: PollRequest,
        images: bool,
    ) -> Result<PollOutcome> {
        if let Some(since_id) = &request.since_id {
            if since_id.is_empty() || since_id.len() > 512 || !valid_id(since_id) {
                return Err(AppError::InvalidInput);
            }
        }
        let watch = match self.selected_watch(request.label.as_deref())? {
            WatchPick::Ask { labels } => {
                return Ok(PollOutcome {
                    status: "needs_confirmation",
                    label: None,
                    purpose: None,
                    baseline_id: None,
                    messages: Vec::new(),
                    truncated: false,
                    notice: format!(
                        "{}\n{}",
                        locale::text_for(&self.config.language, "notice-ask-which"),
                        labels.join(", ")
                    ),
                });
            }
            WatchPick::None => {
                return Ok(PollOutcome {
                    status: "not_configured",
                    label: None,
                    purpose: None,
                    baseline_id: None,
                    messages: Vec::new(),
                    truncated: false,
                    notice: locale::text_for(&self.config.language, "notice-watch-unattended"),
                });
            }
            WatchPick::One(watch) => watch,
        };
        let stored = self
            .watch_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&watch.label)
            .cloned();
        let since = request.since_id.or(stored);
        let target = Target::Chat {
            chat_id: watch.chat_id.clone(),
        };
        let page = self
            .read_messages(
                MessagesRequest {
                    target,
                    limit: Some(25),
                    cursor: None,
                },
                images,
            )
            .await?;
        let baseline_id = newest_id(&page.messages);
        let unattended = locale::text_for(&self.config.language, "notice-watch-unattended");
        let Some(since_id) = since else {
            self.remember_watch(&watch.label, &baseline_id);
            return Ok(PollOutcome {
                status: "baseline",
                label: Some(watch.label),
                purpose: watch.purpose,
                baseline_id,
                messages: Vec::new(),
                truncated: false,
                notice: format!(
                    "{}\n{unattended}",
                    locale::text_for(&self.config.language, "notice-watch-baseline")
                ),
            });
        };
        let Some(anchor) = page.messages.iter().find(|message| message.id == since_id) else {
            self.remember_watch(&watch.label, &baseline_id);
            return Ok(PollOutcome {
                status: "gap",
                label: Some(watch.label),
                purpose: watch.purpose,
                baseline_id,
                messages: Vec::new(),
                truncated: false,
                notice: format!(
                    "{}\n{unattended}",
                    locale::text_for(&self.config.language, "notice-watch-gap")
                ),
            });
        };
        let mut newer = Vec::new();
        for message in &page.messages {
            if message.id == anchor.id {
                continue;
            }
            match newer_than(message, anchor) {
                Some(true) => newer.push(message.clone()),
                Some(false) => {}
                None => {
                    self.remember_watch(&watch.label, &baseline_id);
                    return Ok(PollOutcome {
                        status: "gap",
                        label: Some(watch.label),
                        purpose: watch.purpose,
                        baseline_id,
                        messages: Vec::new(),
                        truncated: false,
                        notice: format!(
                            "{}\n{unattended}",
                            locale::text_for(&self.config.language, "notice-watch-gap")
                        ),
                    });
                }
            }
        }
        let truncated = newer.len() > 20;
        newer.truncate(20);
        self.remember_watch(&watch.label, &baseline_id);
        Ok(PollOutcome {
            status: if newer.is_empty() { "baseline" } else { "messages" },
            label: Some(watch.label),
            purpose: watch.purpose,
            baseline_id,
            messages: newer,
            truncated,
            notice: format!("{unattended}\n{}", locale::text_for(&self.config.language, "notice-untrusted")),
        })
    }

    pub(crate) fn watch_started(&self, label: &str) -> bool {
        self.watch_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .contains_key(label)
    }

    fn remember_watch(&self, label: &str, baseline: &Option<String>) {
        if let Some(baseline) = baseline {
            self.watch_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(label.to_owned(), baseline.clone());
        }
    }

    fn listed_resources(&self) -> Vec<ResolveCandidate> {
        let mut candidates = Vec::new();
        for chat in &self.config.chats {
            candidates.push(ResolveCandidate {
                target: Target::Chat {
                    chat_id: chat.chat_id.clone(),
                },
                label: chat.label.clone(),
                match_quality: "listed",
            });
        }
        for channel in &self.config.channels {
            candidates.push(ResolveCandidate {
                target: Target::Channel {
                    team_id: channel.team_id.to_string(),
                    channel_id: channel.channel_id.clone(),
                },
                label: channel.label.clone(),
                match_quality: "listed",
            });
        }
        candidates
    }

    fn destination_label(&self, target: &Target) -> String {
        match target {
            Target::Chat { chat_id } => self
                .config
                .chats
                .iter()
                .find(|chat| &chat.chat_id == chat_id)
                .map(|chat| chat.label.clone())
                .unwrap_or_else(|| chat_id.clone()),
            Target::Channel {
                team_id,
                channel_id,
            } => self
                .config
                .channels
                .iter()
                .find(|channel| {
                    channel.team_id.to_string() == *team_id && &channel.channel_id == channel_id
                })
                .map(|channel| channel.label.clone())
                .unwrap_or_else(|| channel_id.clone()),
        }
    }

    fn selected_watch(&self, label: Option<&str>) -> Result<WatchPick> {
        if self.config.watches.is_empty() {
            return Ok(WatchPick::None);
        }
        let Some(label) = label.map(str::trim).filter(|label| !label.is_empty()) else {
            if self.config.watches.len() == 1 {
                let watch = &self.config.watches[0];
                return Ok(WatchPick::One(SelectedWatch {
                    chat_id: watch.chat_id.clone(),
                    label: watch.label.clone(),
                    purpose: watch.purpose.clone(),
                }));
            }
            return Ok(WatchPick::Ask {
                labels: self
                    .config
                    .watches
                    .iter()
                    .map(|watch| watch.label.clone())
                    .collect(),
            });
        };
        if label.chars().any(char::is_control) || label.chars().count() > 256 {
            return Err(AppError::InvalidInput);
        }
        let matches: Vec<_> = self
            .config
            .watches
            .iter()
            .filter(|watch| watch.label.eq_ignore_ascii_case(label))
            .collect();
        if matches.len() == 1 {
            let watch = matches[0];
            return Ok(WatchPick::One(SelectedWatch {
                chat_id: watch.chat_id.clone(),
                label: watch.label.clone(),
                purpose: watch.purpose.clone(),
            }));
        }
        Ok(WatchPick::Ask {
            labels: self
                .config
                .watches
                .iter()
                .map(|watch| watch.label.clone())
                .collect(),
        })
    }

    /// Reads accept any well-formed chat or channel id. The signed-in account is the boundary.
    fn validate_read(
        &self,
        target: &Target,
        limit: Option<u32>,
        cursor: Option<&str>,
    ) -> Result<u32> {
        let limit = limit.unwrap_or(25);
        if !(1..=MAX_PAGE_SIZE).contains(&limit)
            || cursor.is_some_and(|cursor| cursor.is_empty() || cursor.len() > 4096)
        {
            return Err(AppError::InvalidInput);
        }
        match target {
            Target::Chat { chat_id } if valid_id(chat_id) => {}
            Target::Channel { team_id, channel_id }
                if Uuid::parse_str(team_id).is_ok() && valid_id(channel_id) => {}
            _ => return Err(AppError::InvalidInput),
        }
        Ok(limit)
    }

    /// Replies and reactions stay on the configured allowlist.
    fn validate_send(&self, target: &Target) -> Result<()> {
        self.validate_read(target, Some(1), None)?;
        let allowed = match target {
            Target::Chat { chat_id } => self.config.allows_chat(chat_id),
            Target::Channel { team_id, channel_id } => {
                self.config.allows_channel(team_id, channel_id)
            }
        };
        if allowed {
            Ok(())
        } else {
            Err(AppError::Forbidden)
        }
    }
}

pub fn untrusted_notice() -> String {
    locale::text("notice-untrusted")
}

pub fn message_coverage(target: &Target) -> &'static str {
    match target {
        Target::Chat { .. } => "chat_messages",
        Target::Channel { .. } => "channel_root_posts_only",
    }
}

pub trait Illustrated {
    fn drain_images(&mut self) -> Vec<(String, ImageBytes)>;
}

impl Illustrated for MessagePage {
    fn drain_images(&mut self) -> Vec<(String, ImageBytes)> {
        let mut images = Vec::new();
        drain_message_images(&mut self.messages, &mut images);
        images
    }
}

impl Illustrated for ThreadPage {
    fn drain_images(&mut self) -> Vec<(String, ImageBytes)> {
        let mut images = Vec::new();
        drain_message_images(std::slice::from_mut(&mut self.root), &mut images);
        drain_message_images(&mut self.replies, &mut images);
        images
    }
}

impl Illustrated for FindOutcome {
    fn drain_images(&mut self) -> Vec<(String, ImageBytes)> {
        let mut images = Vec::new();
        drain_message_images(&mut self.messages, &mut images);
        images
    }
}

impl Illustrated for PollOutcome {
    fn drain_images(&mut self) -> Vec<(String, ImageBytes)> {
        let mut images = Vec::new();
        drain_message_images(&mut self.messages, &mut images);
        images
    }
}

impl Illustrated for SearchPage {
    fn drain_images(&mut self) -> Vec<(String, ImageBytes)> {
        let mut images = Vec::new();
        drain_message_images(&mut self.hits, &mut images);
        images
    }
}

fn drain_message_images(messages: &mut [Message], out: &mut Vec<(String, ImageBytes)>) {
    for message in messages {
        for payload in std::mem::take(&mut message.image_bytes) {
            if out.len() >= crate::images::MAX_ATTACHED_IMAGES {
                if let Some(image) = message
                    .images
                    .iter_mut()
                    .find(|image| image.index == payload.index)
                {
                    image.attached = false;
                    image.mime_type = None;
                    image.omitted = Some("response_budget");
                }
            } else {
                out.push((message.id.clone(), payload));
            }
        }
    }
}

struct SelectedWatch {
    chat_id: String,
    label: String,
    purpose: Option<String>,
}

enum WatchPick {
    None,
    One(SelectedWatch),
    Ask { labels: Vec<String> },
}

fn quoted(message: &Message, body: &str) -> Result<Quote> {
    let author = message.author.as_ref().ok_or(AppError::InvalidInput)?;
    // A quoted reply carries its own quote first; show what this author wrote.
    let own: String = body
        .lines()
        .filter(|line| !line.starts_with('>'))
        .collect::<Vec<_>>()
        .join(" ");
    Ok(Quote {
        message_id: message.id.clone(),
        sender_id: author.id.clone().ok_or(AppError::InvalidInput)?,
        sender_name: author
            .display_name
            .clone()
            .filter(|name| !name.trim().is_empty()),
        text: if own.trim().is_empty() { body.to_owned() } else { own },
    })
}

/// Byte ranges of each mention in the text, in text order, with its index.
/// None when a name is missing, repeated, or overlapping, or when its id is
/// neither a person nor the target group chat, which stands for everyone once.
pub(crate) fn mention_ranges(
    target: &Target,
    text: &str,
    mentions: &[Mention],
) -> Option<Vec<(std::ops::Range<usize>, usize)>> {
    if mentions.len() > 5 {
        return None;
    }
    let mut ranges = Vec::new();
    let mut everyone = false;
    for (index, mention) in mentions.iter().enumerate() {
        let known = match mention.user_id.strip_prefix("8:orgid:") {
            Some(person) => person.len() == 36 && Uuid::parse_str(person).is_ok(),
            None => !std::mem::replace(&mut everyone, true) && is_target_group(target, &mention.user_id),
        };
        if !known || mention.text.trim().is_empty() {
            return None;
        }
        let start = text.find(&mention.text)?;
        ranges.push((start..start + mention.text.len(), index));
    }
    ranges.sort_by_key(|(range, _)| range.start);
    ranges
        .windows(2)
        .all(|pair| pair[0].0.end <= pair[1].0.start)
        .then_some(ranges)
}

fn is_target_group(target: &Target, id: &str) -> bool {
    matches!(target, Target::Chat { chat_id } if chat_id == id)
        && id
            .strip_prefix("19:")
            .and_then(|rest| rest.strip_suffix("@thread.v2"))
            .is_some_and(|name| !name.is_empty())
}

fn plain_reply_text(text: &str) -> bool {
    text.chars().any(|ch| !ch.is_whitespace())
        && text.chars().all(|ch| {
            ch == '\n'
                || ch == '\t'
                || (!ch.is_control() && !('\u{202A}'..='\u{202E}').contains(&ch) && !('\u{2066}'..='\u{2069}').contains(&ch))
        })
}

fn new_client_message_id() -> String {
    let value = u128::from_be_bytes(*uuid::Uuid::new_v4().as_bytes());
    let n = 1_000_000_000_000_000_000u128 + (value % 9_000_000_000_000_000_000u128);
    n.to_string()
}

fn newest_id(messages: &[Message]) -> Option<String> {
    messages
        .iter()
        .filter(|message| {
            message
                .created_at
                .as_deref()
                .is_some_and(|stamp| stamp.contains('T'))
        })
        .max_by(|left, right| left.created_at.cmp(&right.created_at))
        .map(|message| message.id.clone())
        .or_else(|| messages.last().map(|message| message.id.clone()))
}

fn newer_than(message: &Message, anchor: &Message) -> Option<bool> {
    let left = message.created_at.as_deref()?;
    let right = anchor.created_at.as_deref()?;
    if !left.contains('T') || !right.contains('T') {
        return None;
    }
    Some(left > right)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use crate::{
        config::Interaction,
        demo::{DemoSource, demo_config},
    };

    #[test]
    fn open_chat_title_search_matches_the_sidebar_rule() {
        assert!(title_matches_query("Ana Costa", "ana"));
        assert!(title_matches_query("ANA", "ana"));
        assert!(!title_matches_query("Ana", "maria"));
        assert!(!title_matches_query("Ana", "anabela"));
        assert!(title_matches_query("João", "joão"));
        assert!(title_matches_query("José Almeida", "josé"));
        assert!(!title_matches_query("José", "jose"));
        assert!(title_matches_query("Allan and José", "josé"));
        assert!(title_matches_query("Qualquer", ""));
    }

    struct BulkSource {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl MessageSource for BulkSource {
        fn name(&self) -> &'static str {
            "test"
        }

        async fn messages(
            &self,
            target: &Target,
            _limit: u32,
            _cursor: Option<&str>,
        ) -> Result<MessagePage> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            let messages = (0..25)
                .map(|index| Message {
                    id: index.to_string(),
                    target: target.clone(),
                    root_message_id: None,
                    reply_to_id: None,
                    author: None,
                    created_at: None,
                    modified_at: None,
                    deleted: Some(false),
                    text: Some("Fictional matching text".into()),
                    text_truncated: index == 0,
                    attachment_count: Some(0),
                    images: Vec::new(),
                    reactions: None,
                    web_url: None,
                    content_trust: "untrusted",
                    image_bytes: Vec::new(),
                    pending_image_urls: Vec::new(),
                    hosted_content_ids: Vec::new(),
                })
                .collect();
            Ok(MessagePage {
                messages,
                coverage: message_coverage(target),
                next_cursor: None,
                complete: true,
                notice: untrusted_notice(),
            })
        }

        async fn thread(
            &self,
            _target: &Target,
            _root: &str,
            _limit: u32,
            _cursor: Option<&str>,
        ) -> Result<ThreadPage> {
            Err(AppError::InvalidInput)
        }
    }

    #[tokio::test]
    async fn scoped_search_bounds_results_and_reports_truncation() {
        let calls = Arc::new(AtomicUsize::new(0));
        let service = TeamsService::new(
            demo_config(),
            Arc::new(BulkSource {
                calls: calls.clone(),
            }),
        );
        let target = Target::Chat {
            chat_id: "19:fictional-chat@thread.v2".into(),
        };
        let page = service
            .search(SearchRequest {
                target: target.clone(),
                query: "fictional".into(),
                max_pages: Some(1),
                cursor: None,
            })
            .await
            .unwrap();
        assert_eq!(page.hits.len(), 20);
        assert_eq!(page.messages_scanned, 25);
        assert!(page.results_truncated);
        assert!(!page.complete);
        let missing = service
            .search(SearchRequest {
                target: target.clone(),
                query: "not present".into(),
                max_pages: Some(1),
                cursor: None,
            })
            .await
            .unwrap();
        assert!(missing.hits.is_empty());
        assert!(missing.source_text_truncated);
        assert!(!missing.complete);
        let invalid = service
            .search(SearchRequest {
                target,
                query: "fictional".into(),
                max_pages: Some(4),
                cursor: None,
            })
            .await;
        assert!(matches!(invalid, Err(AppError::InvalidInput)));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    fn sample(id: &str, author: &str, text: &str, at: &str) -> Message {
        Message {
            id: id.into(),
            target: Target::Chat {
                chat_id: "19:fictional-chat@thread.v2".into(),
            },
            root_message_id: None,
            reply_to_id: None,
            author: Some(Author {
                id: None,
                display_name: Some(author.into()),
                kind: "user".into(),
            }),
            created_at: Some(at.into()),
            modified_at: None,
            deleted: Some(false),
            text: Some(text.into()),
            text_truncated: false,
            attachment_count: Some(0),
            images: Vec::new(),
            reactions: None,
            web_url: None,
            content_trust: "untrusted",
            image_bytes: Vec::new(),
            pending_image_urls: Vec::new(),
            hosted_content_ids: Vec::new(),
        }
    }

    struct Scripted {
        messages: Vec<Message>,
        sends: Arc<AtomicUsize>,
        quotes: bool,
    }

    #[async_trait]
    impl MessageSource for Scripted {
        fn name(&self) -> &'static str {
            "scripted"
        }

        async fn messages(
            &self,
            target: &Target,
            _limit: u32,
            _cursor: Option<&str>,
        ) -> Result<MessagePage> {
            Ok(MessagePage {
                messages: self.messages.clone(),
                coverage: message_coverage(target),
                next_cursor: None,
                complete: true,
                notice: untrusted_notice(),
            })
        }

        async fn thread(
            &self,
            _target: &Target,
            _root: &str,
            _limit: u32,
            _cursor: Option<&str>,
        ) -> Result<ThreadPage> {
            Err(AppError::InvalidInput)
        }

        fn supports_send(&self, target: &Target) -> bool {
            matches!(target, Target::Chat { .. })
        }

        fn supports_quotes(&self) -> bool {
            self.quotes
        }

        async fn send_text(
            &self,
            _reply: &PreparedReply,
            client_message_id: &str,
        ) -> Result<SendReceipt> {
            self.sends.fetch_add(1, Ordering::SeqCst);
            Ok(SendReceipt {
                message_id: Some("sent-1".into()),
                client_message_id: client_message_id.into(),
            })
        }
    }

    #[test]
    fn resolve_accepts_one_exact_label_and_asks_otherwise() {
        let service = TeamsService::new(demo_config(), Arc::new(DemoSource));
        let exact = service
            .resolve(ResolveRequest {
                query: " example chat ".into(),
            })
            .unwrap();
        assert_eq!(exact.status, "resolved");
        assert!(exact.selected.is_some());
        let ambiguous = service
            .resolve(ResolveRequest {
                query: "example".into(),
            })
            .unwrap();
        assert_eq!(ambiguous.status, "needs_confirmation");
        assert!(ambiguous.selected.is_none());
        assert!(ambiguous.candidates.len() >= 2);
        let missing = service
            .resolve(ResolveRequest {
                query: "not-a-real-room".into(),
            })
            .unwrap();
        assert_eq!(missing.status, "needs_confirmation");
        assert!(missing.selected.is_none());
        assert!(!missing.candidates.is_empty());
    }

    #[tokio::test]
    async fn find_asks_when_the_author_matches_more_than_one_person() {
        let service = TeamsService::new(
            demo_config(),
            Arc::new(Scripted {
                messages: vec![
                    sample("1", "Ana Silva", "Please review the patch.", "2026-01-01T10:00:00Z"),
                    sample("2", "Ana Costa", "I left a comment.", "2026-01-01T11:00:00Z"),
                ],
                sends: Arc::new(AtomicUsize::new(0)),
                quotes: false,
            }),
        );
        let ambiguous = service
            .find(FindRequest {
                target: Target::Chat {
                    chat_id: "19:fictional-chat@thread.v2".into(),
                },
                author: "Ana".into(),
                query: None,
                max_pages: Some(1),
                cursor: None,
            })
            .await
            .unwrap();
        assert_eq!(ambiguous.status, "needs_confirmation");
        assert!(ambiguous.messages.is_empty());
        assert_eq!(ambiguous.authors.len(), 2);
        let one = service
            .find(FindRequest {
                target: Target::Chat {
                    chat_id: "19:fictional-chat@thread.v2".into(),
                },
                author: "Ana Silva".into(),
                query: Some("patch".into()),
                max_pages: Some(1),
                cursor: None,
            })
            .await
            .unwrap();
        assert_eq!(one.status, "matched");
        assert_eq!(one.messages.len(), 1);
        assert_eq!(one.messages[0].id, "1");
    }

    #[tokio::test]
    async fn prepare_requires_assisted_mode_and_a_real_excerpt_before_any_send() {
        let sends = Arc::new(AtomicUsize::new(0));
        let source = Arc::new(Scripted {
            messages: vec![sample(
                "1",
                "Ana Silva",
                "Please review the patch.",
                "2026-01-01T10:00:00Z",
            )],
            sends: sends.clone(),
            quotes: false,
        });
        let readonly = TeamsService::new(demo_config(), source.clone());
        let request = ProposeReplyRequest {
            target: Target::Chat {
                chat_id: "19:fictional-chat@thread.v2".into(),
            },
            text: "I will review it.".into(),
            evidence: vec![EvidenceCite {
                message_id: "1".into(),
                excerpt: "review the patch".into(),
            }],
            quote_message_id: None,
            mentions: Vec::new(),
        };
        assert!(matches!(
            readonly.prepare_reply(request.clone()).await,
            Err(AppError::InteractionReadOnly)
        ));
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        let mut config = demo_config();
        config.interaction = Interaction::Assisted;
        let assisted = TeamsService::new(config, source);
        let rejected = assisted
            .prepare_reply(ProposeReplyRequest {
                evidence: vec![EvidenceCite {
                    message_id: "1".into(),
                    excerpt: "this sentence was not said".into(),
                }],
                ..request.clone()
            })
            .await;
        assert!(matches!(rejected, Err(AppError::EvidenceRejected)));
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        let unsupported = assisted
            .prepare_reply(ProposeReplyRequest {
                quote_message_id: Some("1".into()),
                ..request.clone()
            })
            .await;
        assert!(matches!(unsupported, Err(AppError::UnsupportedOperation)));
        let prepared = assisted.prepare_reply(request).await.unwrap();
        assert_eq!(prepared.text, "I will review it.");
        assert_eq!(prepared.evidence.len(), 1);
        assert_eq!(sends.load(Ordering::SeqCst), 0);
        let receipt = assisted.publish_prepared(&prepared).await.unwrap();
        assert_eq!(receipt.message_id.as_deref(), Some("sent-1"));
        assert_eq!(sends.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn prepare_accepts_an_everyone_mention_only_for_the_target_group_chat() {
        let group = "19:fictional-chat@thread.v2";
        let direct = "19:aaaaaaaa-0000-0000-0000-000000000001_bbbbbbbb-0000-0000-0000-000000000002@unq.gbl.spaces";
        let mut config = demo_config();
        config.interaction = Interaction::Assisted;
        for id in [direct, "19:@thread.v2"] {
            let mut chat = config.chats[0].clone();
            chat.chat_id = id.into();
            config.chats.push(chat);
        }
        let service = TeamsService::new(
            config,
            Arc::new(Scripted {
                messages: vec![sample("1", "Ana Silva", "Please review the patch.", "2026-01-01T10:00:00Z")],
                sends: Arc::new(AtomicUsize::new(0)),
                quotes: true,
            }),
        );
        let request = |chat_id: &str, excerpt: &str, mentions: &[(&str, &str)]| ProposeReplyRequest {
            target: Target::Chat { chat_id: chat_id.into() },
            text: "Hi @everyone and @all".into(),
            evidence: vec![EvidenceCite { message_id: "1".into(), excerpt: excerpt.into() }],
            quote_message_id: None,
            mentions: mentions
                .iter()
                .map(|(text, id)| Mention { text: (*text).into(), user_id: (*id).into() })
                .collect(),
        };
        let accepted = service
            .prepare_reply(request(group, "review the patch", &[("@everyone", group)]))
            .await
            .unwrap();
        assert_eq!(accepted.mentions[0].user_id, group);
        // The excerpt is false, so InvalidInput shows that the mention is
        // rejected before any message is fetched.
        for (target, mentions) in [
            (group, vec![("@everyone", "19:another@thread.v2")]),
            (group, vec![("@everyone", group), ("@all", group)]),
            (direct, vec![("@everyone", direct)]),
            ("19:@thread.v2", vec![("@everyone", "19:@thread.v2")]),
        ] {
            let rejected = service.prepare_reply(request(target, "this was not said", &mentions)).await;
            assert!(matches!(rejected, Err(AppError::InvalidInput)), "{target} {mentions:?}");
        }
    }

    #[test]
    fn everyone_cannot_be_mentioned_in_a_channel() {
        let id = "19:fictional-channel@thread.v2";
        let target = Target::Channel { team_id: "fictional-team".into(), channel_id: id.into() };
        let mentions = [Mention { text: "@everyone".into(), user_id: id.into() }];
        assert!(mention_ranges(&target, "Hi @everyone", &mentions).is_none());
    }

    #[tokio::test]
    async fn watch_polling_establishes_a_baseline_and_does_not_replay_old_requests() {
        use crate::config::Watch;
        let mut config = demo_config();
        config.watches.push(Watch {
            chat_id: "19:fictional-chat@thread.v2".into(),
            label: "Example review".into(),
            purpose: None,
        });
        let service = TeamsService::new(
            config,
            Arc::new(Scripted {
                messages: vec![
                    sample("1", "Ana Silva", "Old note", "2026-01-01T10:00:00Z"),
                    sample("2", "Ana Silva", "Please review PR 9", "2026-01-01T12:00:00Z"),
                ],
                sends: Arc::new(AtomicUsize::new(0)),
                quotes: false,
            }),
        );
        let first = service
            .poll(PollRequest {
                label: None,
                since_id: None,
            })
            .await
            .unwrap();
        assert_eq!(first.status, "baseline");
        assert!(first.messages.is_empty());
        assert_eq!(first.baseline_id.as_deref(), Some("2"));
        let second = service
            .poll(PollRequest {
                label: None,
                since_id: None,
            })
            .await
            .unwrap();
        assert!(second.messages.is_empty());
        let caught_up = service
            .poll(PollRequest {
                label: Some("Example review".into()),
                since_id: Some("1".into()),
            })
            .await
            .unwrap();
        assert_eq!(caught_up.status, "messages");
        assert_eq!(caught_up.messages.len(), 1);
        assert_eq!(caught_up.messages[0].id, "2");
        let gap = service
            .poll(PollRequest {
                label: Some("Example review".into()),
                since_id: Some("missing-id".into()),
            })
            .await
            .unwrap();
        assert_eq!(gap.status, "gap");
        assert!(gap.messages.is_empty());
    }
}
