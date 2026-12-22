//! Real-time wake-ups for `[[watches]]` over the Teams push socket.
//!
//! The socket is only a doorbell: message text is always read through the
//! same bounded path as `teams_poll_watch`. Nothing here sends to Teams.
//!
//! The session negotiation, frame acknowledgements, and chat registration are
//! adapted from the MIT-licensed `ost` core vendored in teams-linux-rs. See
//! `third_party/ost/LICENSE`.

use std::{collections::BTreeMap, io::Read, io::Write, time::Duration};

use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use percent_encoding::percent_decode_str;
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, timeout};
use tokio_tungstenite::{connect_async, tungstenite::Message as Frame};
use url::Url;

use crate::{
    auth::{bounded_body, http_client},
    backend::{PollRequest, TeamsService},
    config::Watch,
    error::{AppError, Result},
    native::NativeSource,
};

const NEGOTIATE: &str = "https://go.trouter.teams.microsoft.com/v4/a";
const CLIENT: &str =
    r#"{"cv":"TEAMS_TROUTER_TCCV","ua":"TeamsCDL","hr":"","v":"TEAMS_CLIENTINFO_VERSION"}"#;
const CHAT_TEMPLATE: &str = "TeamsCDLWebWorker_2.1";
/// Teams clients switch to this template when the server reports lost messages.
const CHAT_TEMPLATE_AFTER_LOSS: &str = "TeamsCDLWebWorker_1.9";
const MAX_EVENT: usize = 1024 * 1024;
const STEP: Duration = Duration::from_secs(20);
const HEARTBEAT: Duration = Duration::from_secs(30);
/// No frame for this long, not even a heartbeat reply, means a dead socket.
const SILENCE: Duration = Duration::from_secs(95);
/// Reconnect before the registration (24 h) and the Teams token expire.
const MAX_SESSION: Duration = Duration::from_secs(8 * 60 * 60);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Negotiated {
    socketio: String,
    surl: String,
    connectparams: BTreeMap<String, String>,
    ccid: Option<String>,
    registrar_url: String,
}

pub struct PushWatch<'a> {
    pub source: &'a NativeSource,
    pub service: &'a TeamsService,
    pub watches: &'a [Watch],
    pub verbose: bool,
}

/// What one socket frame asks for.
#[derive(Debug, Default, PartialEq, Eq)]
struct Incoming {
    ack: Option<String>,
    /// The server reports messages this endpoint missed, until it is told that
    /// they were handled.
    lost_messages: Option<Value>,
    /// Decoded, percent-decoded event that carries a new, non-typing message.
    new_message: Option<String>,
}

impl PushWatch<'_> {
    /// Runs until sign-in is needed or stdout closes. Each result is one JSON line.
    pub async fn run(&self, since: Option<String>) -> Result<()> {
        if self.watches.is_empty() {
            return Err(AppError::NoResources);
        }
        if since.is_some() && self.watches.len() != 1 {
            return Err(AppError::InvalidInput);
        }
        let client = http_client()?;
        // One endpoint id per process, so a reconnect replaces its registration.
        let endpoint = uuid::Uuid::from_bytes(rand::random()).to_string();
        let mut since = since;
        let mut backoff = 1;
        loop {
            let started = Instant::now();
            let Err(error) = self.connection(&client, &endpoint, &mut since).await else {
                backoff = 1;
                continue;
            };
            match error {
                AppError::Network | AppError::InvalidResponse | AppError::ResponseTooLarge => {}
                // Cached tokens can outlive their real expiry after a suspend.
                AppError::Upstream(401 | 403) => self.source.forget_session().await,
                AppError::Upstream(_) => {}
                fatal => return Err(fatal),
            }
            if started.elapsed() > Duration::from_secs(60) {
                backoff = 1;
            }
            eprintln!("Push watch: {} ({error}); reconnecting in {backoff}s.", error.code());
            sleep(Duration::from_secs(backoff)).await;
            backoff = (backoff * 2).min(64);
        }
    }

    async fn connection(
        &self,
        client: &Client,
        endpoint: &str,
        since: &mut Option<String>,
    ) -> Result<()> {
        let token = self.source.push_token().await?;
        let mut url = Url::parse(NEGOTIATE).expect("valid fixed push URL");
        url.query_pairs_mut().append_pair("epid", endpoint);
        let body = get(client, url, &token).await?;
        let session: Negotiated =
            serde_json::from_slice(&body).map_err(|_| AppError::InvalidResponse)?;
        let registrar = teams_url(&session.registrar_url)?;

        let body = get(client, socket_url(&session, endpoint, None)?, &token).await?;
        let session_id = std::str::from_utf8(&body)
            .ok()
            .and_then(|text| text.split(':').next())
            .filter(|id| !id.is_empty() && id.len() <= 512)
            .ok_or(AppError::InvalidResponse)?;
        let mut url = socket_url(&session, endpoint, Some(session_id))?;
        url.set_scheme("wss").map_err(|()| AppError::InvalidResponse)?;
        // Socket errors can quote the signed URL, so they are never printed.
        let (mut socket, _) = timeout(STEP, connect_async(url.as_str()))
            .await
            .map_err(|_| AppError::Network)?
            .map_err(|_| AppError::Network)?;

        register(client, &registrar, &token, &session.surl, endpoint, CHAT_TEMPLATE).await?;
        self.note("connected");
        // Registered first, read second: nothing can fall between the two.
        for watch in self.watches {
            self.report(watch, since.clone(), false).await?;
        }
        *since = None;

        let expires = Instant::now() + MAX_SESSION;
        let mut last_frame = Instant::now();
        let mut template_changed = false;
        let mut last_loss = None;
        let mut heartbeat = interval(HEARTBEAT);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        heartbeat.tick().await;
        loop {
            let frame = tokio::select! {
                frame = socket.next() => frame,
                _ = heartbeat.tick() => {
                    if Instant::now() >= expires {
                        return Ok(());
                    }
                    if last_frame.elapsed() > SILENCE {
                        return Err(AppError::Network);
                    }
                    send(&mut socket, Frame::text("2::")).await?;
                    continue;
                }
            };
            last_frame = Instant::now();
            let text = match frame {
                Some(Ok(Frame::Text(text))) => text,
                Some(Ok(Frame::Close(_)) | Err(_)) | None => return Err(AppError::Network),
                Some(Ok(_)) => continue,
            };
            let incoming = read_frame(&text);
            if self.verbose {
                self.note(&describe(&text, &incoming));
            }
            if let Some(ack) = incoming.ack {
                send(&mut socket, Frame::text(ack)).await?;
            }
            if let Some(lost) = incoming.lost_messages {
                let handled = json!({"name": "trouter.processed_message_loss", "args": lost});
                send(&mut socket, Frame::text(format!("5:1+::{handled}"))).await?;
                if last_loss.as_ref() == Some(&lost) {
                    continue;
                }
                last_loss = Some(lost);
                if !template_changed {
                    template_changed = true;
                    register(
                        client,
                        &registrar,
                        &token,
                        &session.surl,
                        endpoint,
                        CHAT_TEMPLATE_AFTER_LOSS,
                    )
                    .await?;
                }
                for watch in self.watches {
                    self.report(watch, None, false).await?;
                }
            } else if let Some(event) = incoming.new_message {
                for watch in self.watches {
                    if event.contains(&watch.chat_id) {
                        self.report(watch, None, true).await?;
                    }
                }
            }
        }
    }

    /// Prints what is new in one watch. A reconnect with nothing new is silent.
    async fn report(&self, watch: &Watch, since: Option<String>, expected: bool) -> Result<()> {
        let first = !self.service.watch_started(&watch.label);
        let request = |since_id| PollRequest {
            label: Some(watch.label.clone()),
            since_id,
        };
        let mut outcome = self.service.poll_watch(request(since), false).await?;
        if expected && outcome.status == "baseline" {
            // The push can arrive just before the message is readable.
            sleep(Duration::from_secs(2)).await;
            outcome = self.service.poll_watch(request(None), false).await?;
        }
        if outcome.status == "baseline" && !first {
            return Ok(());
        }
        let line = serde_json::to_string(&outcome).map_err(|_| AppError::Protocol)?;
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "{line}")
            .and_then(|()| stdout.flush())
            .map_err(|_| AppError::Protocol)
    }

    fn note(&self, text: &str) {
        if self.verbose {
            eprintln!("Push watch: {text}.");
        }
    }
}

async fn send<S>(socket: &mut S, frame: Frame) -> Result<()>
where
    S: futures_util::Sink<Frame> + Unpin,
{
    timeout(STEP, socket.send(frame))
        .await
        .map_err(|_| AppError::Network)?
        .map_err(|_| AppError::Network)
}

async fn get(client: &Client, url: Url, token: &str) -> Result<Vec<u8>> {
    let response = client
        .get(url)
        .header("X-Skypetoken", token)
        .send()
        .await
        .map_err(|_| AppError::Network)?;
    if !response.status().is_success() {
        return Err(AppError::Upstream(response.status().as_u16()));
    }
    bounded_body(response, 64 * 1024).await
}

/// Registers for chat events only. Calls are never registered, so this
/// process cannot ring or answer as a Teams calling endpoint.
async fn register(
    client: &Client,
    registrar: &Url,
    token: &str,
    path: &str,
    endpoint: &str,
    template: &str,
) -> Result<()> {
    let response = client
        .post(registrar.clone())
        .header("X-Skypetoken", token)
        .json(&json!({
            "clientDescription": {
                "appId": "TeamsCDLWebWorker",
                "aesKey": "",
                "languageId": "en-US",
                "platform": "edge",
                "templateKey": template,
                "platformUIVersion": "49/1.0.0"
            },
            "registrationId": endpoint,
            "nodeId": "",
            "transports": {"TROUTER": [{"context": "", "path": path, "ttl": 86400}]}
        }))
        .send()
        .await
        .map_err(|_| AppError::Network)?;
    if !response.status().is_success() {
        return Err(AppError::Upstream(response.status().as_u16()));
    }
    Ok(())
}

/// The Teams token goes only to HTTPS hosts of the Microsoft services that the
/// live negotiation returns.
fn teams_url(value: &str) -> Result<Url> {
    let url =
        Url::parse(value.trim_end_matches('/')).map_err(|_| AppError::InvalidResponse)?;
    let host = url.host_str().unwrap_or("");
    let valid = url.scheme() == "https"
        && (host == "teams.microsoft.com"
            || host.ends_with(".teams.microsoft.com")
            || host.ends_with(".svc.cloud.microsoft"))
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none();
    if !valid {
        eprintln!(
            "Push watch: unrecognized push service address ({}, port {:?}, query={}).",
            host.chars().filter(|c| !c.is_control()).take(120).collect::<String>(),
            url.port_or_known_default(),
            url.query().is_some()
        );
        return Err(AppError::InvalidResponse);
    }
    Ok(url)
}

fn socket_url(session: &Negotiated, endpoint: &str, session_id: Option<&str>) -> Result<Url> {
    let mut url = teams_url(&session.socketio)?;
    {
        let mut path = url
            .path_segments_mut()
            .map_err(|()| AppError::InvalidResponse)?;
        path.pop_if_empty().extend(["socket.io", "1"]);
        match session_id {
            Some(id) => path.extend(["websocket", id]),
            None => path.push(""),
        };
    }
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("v", "v4");
        query.extend_pairs(&session.connectparams);
        query
            .append_pair("tc", CLIENT)
            .append_pair("con_num", "0_1")
            .append_pair("auth", "true")
            .append_pair("timeout", "40")
            .append_pair("epid", endpoint);
        if let Some(ccid) = &session.ccid {
            query.append_pair("ccid", ccid);
        }
    }
    Ok(url)
}

fn read_frame(text: &str) -> Incoming {
    let mut incoming = Incoming::default();
    if let Some(payload) = text.strip_prefix("3:::") {
        // HTTP over the socket: an unanswered delivery is retried by the server.
        let Ok(request) = serde_json::from_str::<Value>(payload) else {
            return incoming;
        };
        incoming.ack = request
            .get("id")
            .and_then(Value::as_i64)
            .map(|id| format!("3:::{}", json!({"id": id, "status": 200})));
        incoming.new_message = field(&request, "body")
            .or_else(|| field(field(&request, "data")?, "body"))
            .and_then(|body| decode(body, 0))
            .filter(has_new_message)
            .and_then(|event| {
                let event = event.to_string();
                percent_decode_str(&event)
                    .decode_utf8()
                    .ok()
                    .map(|text| text.into_owned())
            });
    } else if let Some(rest) = text.strip_prefix("5:") {
        incoming.ack = rest
            .split(':')
            .next()
            .and_then(|id| id.parse::<u64>().ok())
            .map(|id| format!("6:{id}::"));
        incoming.lost_messages = rest
            .split_once("::")
            .and_then(|(_, event)| serde_json::from_str::<Value>(event).ok())
            .filter(|event| event["name"] == "trouter.message_loss")
            .map(|event| event["args"].clone());
    }
    incoming
}

fn field<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    value
        .as_object()?
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, value)| value)
}

/// Bodies are JSON, JSON text, or base64 (optionally gzip), and may be wrapped
/// again in `cp` (gzip) or `gp` (plain base64).
fn decode(value: &Value, depth: usize) -> Option<Value> {
    if depth > 4 {
        return None;
    }
    if let Some(text) = value.as_str() {
        let inner = serde_json::from_str(text).ok().or_else(|| unpack(text))?;
        return decode(&inner, depth + 1);
    }
    match value.get("cp").or_else(|| value.get("gp")) {
        Some(Value::String(inner)) => decode(&unpack(inner)?, depth + 1),
        _ => Some(value.clone()),
    }
}

fn unpack(text: &str) -> Option<Value> {
    if text.len() > 2 * MAX_EVENT {
        return None;
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(text.trim())
        .ok()?;
    if !bytes.starts_with(&[0x1f, 0x8b]) {
        return serde_json::from_slice(&bytes).ok();
    }
    let mut plain = Vec::new();
    flate2::read::GzDecoder::new(&bytes[..])
        .take(MAX_EVENT as u64 + 1)
        .read_to_end(&mut plain)
        .ok()?;
    (plain.len() <= MAX_EVENT)
        .then(|| serde_json::from_slice(&plain).ok())
        .flatten()
}

/// Typing notices arrive as `NewMessage` too and must not cause a read.
fn has_new_message(event: &Value) -> bool {
    match event {
        Value::Array(items) => items.iter().any(has_new_message),
        Value::Object(object) => {
            if event.get("resourceType").and_then(Value::as_str) == Some("NewMessage") {
                let resource = event.get("resource").and_then(|value| decode(value, 0));
                return !resource
                    .as_ref()
                    .and_then(|resource| resource.get("messagetype"))
                    .and_then(Value::as_str)
                    .is_some_and(|kind| kind.starts_with("Control/"));
            }
            object.values().any(has_new_message)
        }
        _ => false,
    }
}

/// Frame kind only. Never the payload, a chat id, or a URL.
fn describe(text: &str, incoming: &Incoming) -> String {
    let kind = text.split(':').next().unwrap_or("").chars().take(2);
    format!(
        "frame {} ({} bytes, new_message={}, lost_messages={})",
        kind.collect::<String>(),
        text.len(),
        incoming.new_message.is_some(),
        incoming.lost_messages.is_some()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const CHAT: &str = "19:fictional-chat@thread.v2";

    fn gzip(text: &str) -> String {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(text.as_bytes()).unwrap();
        base64::engine::general_purpose::STANDARD.encode(encoder.finish().unwrap())
    }

    fn event(kind: &str) -> Value {
        json!({"resourceType": "NewMessage", "resource": {
            "messagetype": kind,
            "conversationLink": "https://example.invalid/v1/conversations/19%3Afictional-chat@thread.v2",
        }})
    }

    fn delivery(body: Value) -> Incoming {
        read_frame(&format!("3:::{}", json!({"id": 41, "body": body})))
    }

    #[test]
    fn new_messages_are_found_in_every_known_envelope() {
        let event = event("RichText/Html");
        let text = event.to_string();
        for body in [
            event.clone(),
            json!(text),
            json!(gzip(&text)),
            json!({"cp": gzip(&text)}),
            json!({"eventMessages": [event]}),
        ] {
            let incoming = delivery(body);
            assert_eq!(incoming.ack.as_deref(), Some(r#"3:::{"id":41,"status":200}"#));
            assert!(incoming.new_message.unwrap().contains(CHAT));
        }
    }

    #[test]
    fn typing_other_events_and_malformed_bodies_do_not_wake_but_are_acknowledged() {
        for body in [
            event("Control/Typing"),
            json!({"resourceType": "ConversationUpdate", "resource": {"id": CHAT}}),
            json!("not json"),
            json!(null),
        ] {
            let incoming = delivery(body);
            assert!(incoming.ack.is_some());
            assert_eq!(incoming.new_message, None);
        }
        assert_eq!(read_frame("3:::not json"), Incoming::default());
        assert_eq!(read_frame("8::"), Incoming::default());
    }

    #[test]
    fn oversized_compressed_events_are_rejected() {
        let bomb = format!("\"{}\"", "a".repeat(MAX_EVENT + 1));
        assert_eq!(unpack(&gzip(&bomb)), None);
    }

    #[test]
    fn socket_events_are_acknowledged_and_report_lost_messages() {
        let connected = read_frame(r#"5:1::{"name":"trouter.connected","args":[]}"#);
        assert_eq!(connected.ack.as_deref(), Some("6:1::"));
        assert_eq!(connected.lost_messages, None);
        let lost = read_frame(r#"5:2::{"name":"trouter.message_loss","args":[{"tag":"x"}]}"#);
        assert_eq!(lost.ack.as_deref(), Some("6:2::"));
        assert_eq!(lost.lost_messages, Some(json!([{"tag": "x"}])));
    }

    #[test]
    fn the_token_is_only_sent_to_microsoft_service_hosts() {
        for value in [
            "https://go.trouter.teams.microsoft.com:443/",
            "https://region.svc.cloud.microsoft/registrar/prod/V2/registrations",
        ] {
            assert!(teams_url(value).is_ok(), "{value}");
        }
        for value in [
            "http://go.trouter.teams.microsoft.com",
            "https://teams.microsoft.com.evil.test",
            "https://svc.cloud.microsoft.evil.test",
            "https://evilteams.microsoft.com",
            "https://user@teams.microsoft.com",
            "https://teams.microsoft.com:8443",
        ] {
            assert!(teams_url(value).is_err(), "{value}");
        }
    }

    #[test]
    fn socket_addresses_keep_the_signed_parameters() {
        let session: Negotiated = serde_json::from_value(json!({
            "socketio": "https://fixture.trouter.teams.microsoft.com:443/",
            "surl": "https://fixture.invalid/",
            "connectparams": {"sig": "a+b/c=", "sr": "x"},
            "registrarUrl": "https://teams.microsoft.com/registrar",
        }))
        .unwrap();
        let first = socket_url(&session, "endpoint", None).unwrap();
        assert_eq!(first.path(), "/socket.io/1/");
        assert!(first.query_pairs().any(|(k, v)| k == "sig" && v == "a+b/c="));
        let second = socket_url(&session, "endpoint", Some("id/../x")).unwrap();
        assert_eq!(second.path(), "/socket.io/1/websocket/id%2F..%2Fx");
    }
}
