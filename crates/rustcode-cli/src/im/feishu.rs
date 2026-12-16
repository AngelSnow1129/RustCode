//! Feishu / Lark adapter -- long connection over WebSocket, no public endpoint.
//!
//! Wire flow (verified against the official Go SDK v3.12.0 ws package, see
//! .codebuddy/artifacts/2026-12-16-feishu-protocol-verification/):
//!
//!   1. HTTP POST <gateway>/callback/ws/endpoint  {AppID, AppSecret}
//!   2. response: {code, data:{URL: wss-endpoint, ClientConfig:{PingInterval, ...}}}
//!   3. WS dial (standard 101; Handshake-Status lives in the HTTP response
//!      header, NOT in a custom first frame)
//!   4. server -> client: binary protobuf Frame (method=1 Data), header
//!      type=event, payload = event v2.0 JSON; fragmented via sum/seq
//!   5. client -> server: same Frame with Response{code:200} JSON payload (ack)
//!   6. client -> server: ping Frame (method=0 Control, header type=ping),
//!      interval from server-provided ClientConfig.PingInterval
//!   7. replies: HTTP POST /im/v1/messages/:message_id/reply with a cached
//!      tenant_access_token (not over the WS).
//!
//! The protobuf Frame has only 9 fields (4 required), so this module encodes
//! and decodes it by hand -- zero new dependencies.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::sync::Mutex;

use super::{ImAdapter, ImError, ImMessage};
use tokio_tungstenite::tungstenite::{Error as WsError, Message};

/// Default Feishu HTTP gateway. The WS endpoint is discovered via bootstrap.
pub const DEFAULT_GATEWAY: &str = "https://open.feishu.cn";
const ENDPOINT_PATH: &str = "/callback/ws/endpoint";
const TOKEN_PATH: &str = "/open-apis/auth/v3/tenant_access_token/internal";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_PING_SECS: u64 = 120;
const FRAGMENT_TTL: Duration = Duration::from_secs(5);
const TOKEN_EARLY_REFRESH: u64 = 60;

// ---------------------------------------------------------------------------
// protobuf Frame (pbbp2.proto, gogo-generated in the Go SDK)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Header {
    pub key: String,
    pub value: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Frame {
    pub seq_id: u64,              // field 1, varint, required
    pub log_id: u64,              // field 2, varint, required
    pub service: i32,             // field 3, varint, required (server-provided service_id)
    pub method: i32,              // field 4, varint, required (0=Control, 1=Data)
    pub headers: Vec<Header>,     // field 5, repeated message
    pub payload_encoding: String, // field 6
    pub payload_type: String,     // field 7
    pub payload: Vec<u8>,         // field 8
    pub log_id_new: String,       // field 9
}

fn put_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push((value as u8) | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn take_varint(data: &[u8], cursor: &mut usize) -> Result<u64, ImError> {
    let mut value = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *data
            .get(*cursor)
            .ok_or_else(|| ImError::Protocol("truncated varint".into()))?;
        *cursor += 1;
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 0x80 {
            return Ok(value);
        }
    }
    Err(ImError::Protocol("varint overflow".into()))
}

fn take_bytes(data: &[u8], cursor: &mut usize) -> Result<Vec<u8>, ImError> {
    let len = take_varint(data, cursor)? as usize;
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| ImError::Protocol("bad length".into()))?;
    if end > data.len() {
        return Err(ImError::Protocol("truncated field".into()));
    }
    let out = data[*cursor..end].to_vec();
    *cursor = end;
    Ok(out)
}

fn skip_field(wire: u64, data: &[u8], cursor: &mut usize) -> Result<(), ImError> {
    match wire {
        0 => {
            take_varint(data, cursor)?;
        }
        1 => {
            let end = cursor
                .checked_add(8)
                .filter(|end| *end <= data.len())
                .ok_or_else(|| ImError::Protocol("truncated fixed64".into()))?;
            *cursor = end;
        }
        2 => {
            take_bytes(data, cursor)?;
        }
        5 => {
            let end = cursor
                .checked_add(4)
                .filter(|end| *end <= data.len())
                .ok_or_else(|| ImError::Protocol("truncated fixed32".into()))?;
            *cursor = end;
        }
        _ => return Err(ImError::Protocol(format!("unsupported wire type {wire}"))),
    }
    Ok(())
}

/// Encode a Frame in protobuf wire format (fields in ascending order).
pub fn encode_frame(frame: &Frame) -> Vec<u8> {
    let mut out = Vec::new();
    // Required fields are always emitted, even when zero (the Go encoder does so).
    out.push(0x08);
    put_varint(&mut out, frame.seq_id);
    out.push(0x10);
    put_varint(&mut out, frame.log_id);
    out.push(0x18);
    put_varint(&mut out, frame.service as u64);
    out.push(0x20);
    put_varint(&mut out, frame.method as u64);
    for header in &frame.headers {
        let mut inner = Vec::new();
        inner.push(0x0a);
        put_varint(&mut inner, header.key.len() as u64);
        inner.extend_from_slice(header.key.as_bytes());
        inner.push(0x12);
        put_varint(&mut inner, header.value.len() as u64);
        inner.extend_from_slice(header.value.as_bytes());
        out.push(0x2a);
        put_varint(&mut out, inner.len() as u64);
        out.extend_from_slice(&inner);
    }
    for (tag, text) in [
        (0x32u8, frame.payload_encoding.as_str()),
        (0x3a, frame.payload_type.as_str()),
    ] {
        if !text.is_empty() {
            out.push(tag);
            put_varint(&mut out, text.len() as u64);
            out.extend_from_slice(text.as_bytes());
        }
    }
    if !frame.payload.is_empty() {
        out.push(0x42);
        put_varint(&mut out, frame.payload.len() as u64);
        out.extend_from_slice(&frame.payload);
    }
    if !frame.log_id_new.is_empty() {
        out.push(0x4a);
        put_varint(&mut out, frame.log_id_new.len() as u64);
        out.extend_from_slice(frame.log_id_new.as_bytes());
    }
    out
}

/// Decode a Frame; the four required fields must all be present.
pub fn decode_frame(data: &[u8]) -> Result<Frame, ImError> {
    let mut frame = Frame::default();
    let mut seen = 0u8;
    let mut cursor = 0usize;
    while cursor < data.len() {
        let tag = take_varint(data, &mut cursor)?;
        let number = tag >> 3;
        let wire = tag & 0x07;
        match (number, wire) {
            (1, 0) => {
                frame.seq_id = take_varint(data, &mut cursor)?;
                seen |= 0b0001;
            }
            (2, 0) => {
                frame.log_id = take_varint(data, &mut cursor)?;
                seen |= 0b0010;
            }
            (3, 0) => {
                frame.service = take_varint(data, &mut cursor)? as i32;
                seen |= 0b0100;
            }
            (4, 0) => {
                frame.method = take_varint(data, &mut cursor)? as i32;
                seen |= 0b1000;
            }
            (5, 2) => {
                let inner = take_bytes(data, &mut cursor)?;
                frame.headers.push(decode_header(&inner)?);
            }
            (6, 2) => {
                frame.payload_encoding = String::from_utf8(take_bytes(data, &mut cursor)?)
                    .map_err(|_| ImError::Protocol("bad encoding field".into()))?;
            }
            (7, 2) => {
                frame.payload_type = String::from_utf8(take_bytes(data, &mut cursor)?)
                    .map_err(|_| ImError::Protocol("bad payload_type".into()))?;
            }
            (8, 2) => {
                frame.payload = take_bytes(data, &mut cursor)?;
            }
            (9, 2) => {
                frame.log_id_new = String::from_utf8(take_bytes(data, &mut cursor)?)
                    .map_err(|_| ImError::Protocol("bad log_id_new".into()))?;
            }
            (_, w) => skip_field(w, data, &mut cursor)?,
        }
    }
    if seen != 0b1111 {
        return Err(ImError::Protocol("frame missing a required field".into()));
    }
    Ok(frame)
}

fn decode_header(data: &[u8]) -> Result<Header, ImError> {
    let mut header = Header::default();
    let mut seen = 0u8;
    let mut cursor = 0usize;
    while cursor < data.len() {
        let tag = take_varint(data, &mut cursor)?;
        let (number, wire) = (tag >> 3, tag & 0x07);
        match (number, wire) {
            (1, 2) => {
                header.key = String::from_utf8(take_bytes(data, &mut cursor)?)
                    .map_err(|_| ImError::Protocol("bad header key".into()))?;
                seen |= 1;
            }
            (2, 2) => {
                header.value = String::from_utf8(take_bytes(data, &mut cursor)?)
                    .map_err(|_| ImError::Protocol("bad header value".into()))?;
                seen |= 2;
            }
            (_, w) => skip_field(w, data, &mut cursor)?,
        }
    }
    if seen != 0b11 {
        return Err(ImError::Protocol("header missing key/value".into()));
    }
    Ok(header)
}

fn header_value<'a>(frame: &'a Frame, key: &str) -> Option<&'a str> {
    frame
        .headers
        .iter()
        .find(|h| h.key == key)
        .map(|h| h.value.as_str())
}

/// Ping frame: Control method (0), server-provided service id, no payload.
pub fn build_ping(service_id: i32) -> Vec<u8> {
    encode_frame(&Frame {
        service: service_id,
        method: 0,
        headers: vec![Header {
            key: "type".into(),
            value: "ping".into(),
        }],
        ..Frame::default()
    })
}

/// Acknowledge a consumed Data frame on that same frame (ordering/correlation
/// keys are preserved). Response.data stays null: this adapter returns no
/// handler payload, so no base64 encoding is needed.
pub fn build_ack(frame: &Frame, code: u16, biz_rt_ms: u128) -> Result<Vec<u8>, ImError> {
    let payload = serde_json::json!({ "code": code, "headers": {}, "data": null }).to_string();
    let mut headers = frame.headers.clone();
    headers.push(Header {
        key: "biz_rt".into(),
        value: biz_rt_ms.to_string(),
    });
    Ok(encode_frame(&Frame {
        seq_id: frame.seq_id,
        log_id: frame.log_id,
        service: frame.service,
        method: frame.method,
        headers,
        payload: payload.into_bytes(),
        ..Frame::default()
    }))
}

// ---------------------------------------------------------------------------
// bootstrap / events / reassembly (pure helpers)
// ---------------------------------------------------------------------------

#[derive(Deserialize, Clone, Copy, Default)]
pub struct ClientConfig {
    #[serde(rename = "PingInterval", default)]
    ping_interval: i64,
}

#[derive(Deserialize)]
struct Endpoint {
    #[serde(rename = "URL")]
    url: String,
    #[serde(rename = "ClientConfig", default)]
    client_config: Option<ClientConfig>,
}

#[derive(Deserialize)]
struct EndpointResp {
    code: i32,
    #[serde(rename = "msg", default)]
    _msg: String,
    data: Option<Endpoint>,
}

fn bootstrap_error(code: i32) -> ImError {
    match code {
        514 | 403 => ImError::Auth {
            platform: "feishu",
            detail: format!("bootstrap rejected (code {code})"),
        },
        // Never echo the server's `msg` into an error string: it is untrusted
        // response content and may reflect request parameters or internals.
        _ => ImError::Transport(format!("Feishu bootstrap failed (code {code})")),
    }
}

/// Map the HTTP 101 handshake's `Handshake-Status` header to a typed error.
/// Extracted pure so the mapping AC10 names can be unit-tested without a socket.
pub fn handshake_status_error(status: Option<i32>) -> Option<ImError> {
    match status {
        Some(514) | Some(403) => Some(ImError::Auth {
            platform: "feishu",
            detail: format!("handshake rejected ({})", status.unwrap()),
        }),
        _ => None,
    }
}

/// Parse the bootstrap response into (ws url, optional server config).
pub fn parse_endpoint_resp(bytes: &[u8]) -> Result<(String, Option<ClientConfig>), ImError> {
    let resp: EndpointResp = serde_json::from_slice(bytes)
        .map_err(|e| ImError::Protocol(format!("bad bootstrap response: {e}")))?;
    if resp.code != 0 {
        return Err(bootstrap_error(resp.code));
    }
    let data = resp
        .data
        .ok_or_else(|| ImError::Transport("bootstrap returned no endpoint".into()))?;
    if data.url.is_empty() {
        return Err(ImError::Transport("bootstrap endpoint URL is empty".into()));
    }
    Ok((data.url, data.client_config))
}

fn query_param(url: &str, key: &str) -> Option<String> {
    let query = url.split_once('?').map(|(_, q)| q)?;
    query.split('&').find_map(|pair| {
        let (k, v) = pair.split_once('=')?;
        (k == key).then(|| v.to_string())
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundEvent {
    pub message_id: String,
    pub chat_id: String,
    pub sender_id: String,
    pub text: String,
}

/// Parse an event v2.0 im.message.receive_v1 payload. Other schemas/types are
/// ignored (None) rather than treated as an error.
pub fn parse_event(value: &serde_json::Value) -> Result<Option<InboundEvent>, ImError> {
    if value.get("schema").and_then(|s| s.as_str()) != Some("2.0") {
        return Ok(None);
    }
    if value.pointer("/header/event_type").and_then(|s| s.as_str()) != Some("im.message.receive_v1")
    {
        return Ok(None);
    }
    let message = value
        .pointer("/event/message")
        .ok_or_else(|| ImError::Protocol("event has no message".into()))?;
    let message_id = message
        .get("message_id")
        .and_then(|s| s.as_str())
        .unwrap_or_default()
        .to_string();
    let chat_id = message
        .get("chat_id")
        .and_then(|s| s.as_str())
        .unwrap_or_default()
        .to_string();
    if message_id.is_empty() || chat_id.is_empty() {
        return Err(ImError::Protocol("event missing message_id/chat_id".into()));
    }
    let sender_id = value
        .pointer("/event/sender/sender_id/open_id")
        .and_then(|s| s.as_str())
        .or_else(|| {
            value
                .pointer("/event/sender/sender_id/user_id")
                .and_then(|s| s.as_str())
        })
        .unwrap_or_default()
        .to_string();
    // event.message.content is itself a JSON string; text lives inside it.
    let content_raw = message
        .get("content")
        .and_then(|s| s.as_str())
        .unwrap_or("{}");
    let content: serde_json::Value = serde_json::from_str(content_raw)
        .map_err(|e| ImError::Protocol(format!("bad event content: {e}")))?;
    let text = content
        .get("text")
        .and_then(|s| s.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    Ok(Some(InboundEvent {
        message_id,
        chat_id,
        sender_id,
        text,
    }))
}

pub struct Fragments {
    parts: Vec<Option<Vec<u8>>>,
    updated: Instant,
}

impl Default for Fragments {
    fn default() -> Self {
        Self {
            parts: Vec::new(),
            updated: Instant::now(),
        }
    }
}

/// Reassemble a fragmented message by message_id. Returns None until every
/// seq slot is filled; entries older than ttl are dropped.
pub fn combine_fragments(
    map: &mut HashMap<String, Fragments>,
    message_id: &str,
    sum: usize,
    seq: usize,
    bytes: Vec<u8>,
    now: Instant,
    ttl: Duration,
) -> Option<Vec<u8>> {
    if sum <= 1 {
        return Some(bytes);
    }
    if seq >= sum {
        return None;
    }
    map.retain(|_, f| now.duration_since(f.updated) <= ttl);
    let entry = map
        .entry(message_id.to_string())
        .or_insert_with(|| Fragments {
            parts: vec![None; sum],
            updated: now,
        });
    if entry.parts.len() != sum {
        entry.parts = vec![None; sum];
    }
    entry.parts[seq] = Some(bytes);
    entry.updated = now;
    if entry.parts.iter().any(|part| part.is_none()) {
        return None;
    }
    let parts = std::mem::take(&mut entry.parts);
    let mut payload = Vec::new();
    for part in parts.into_iter().flatten() {
        payload.extend_from_slice(&part);
    }
    Some(payload)
}

/// Build the reply body; serde_json handles escaping the nested JSON string.
pub fn reply_body(text: &str) -> String {
    let content = serde_json::json!({ "text": text }).to_string();
    serde_json::json!({ "msg_type": "text", "content": content }).to_string()
}

/// Feishu Open API returns HTTP 200 even for business failures: the real result
/// is the JSON `code`. Token/auth failures map to Auth; everything else to
/// Transport. The server's `msg` is deliberately omitted (untrusted content).
pub fn parse_reply_response(bytes: &[u8]) -> Result<(), ImError> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|e| ImError::Protocol(format!("bad reply response: {e}")))?;
    match value.get("code").and_then(|code| code.as_i64()) {
        Some(0) => Ok(()),
        // Invalid/expired tenant_access_token and permission classes.
        Some(code @ (99991663 | 99991661 | 99991665 | 99991668)) => Err(ImError::Auth {
            platform: "feishu",
            detail: format!("reply rejected (code {code})"),
        }),
        Some(code) => Err(ImError::Transport(format!(
            "Feishu reply rejected (code {code})"
        ))),
        None => Err(ImError::Protocol("reply response has no code".into())),
    }
}

// ---------------------------------------------------------------------------
// Adapter
// ---------------------------------------------------------------------------

type WsStream = tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>;
type Ws = tokio_tungstenite::WebSocketStream<WsStream>;

/// Feishu long-connection adapter. Read and write halves are held separately
/// so a reply or heartbeat never waits on the reader lock.
pub struct FeishuAdapter {
    app_id: String,
    app_secret: String,
    gateway_http: String,
    http: reqwest::Client,
    connect_lock: Mutex<()>,
    read: Mutex<Option<futures::stream::SplitStream<Ws>>>,
    write: Mutex<Option<futures::stream::SplitSink<Ws, Message>>>,
    service_id: AtomicI32,
    ping_interval_secs: AtomicU64,
    fragments: Mutex<HashMap<String, Fragments>>,
    token: Mutex<Option<(String, Instant)>>, // (access token, refresh deadline)
}

impl FeishuAdapter {
    pub fn new(app_id: impl Into<String>, app_secret: impl Into<String>) -> Self {
        Self {
            app_id: app_id.into(),
            app_secret: app_secret.into(),
            gateway_http: DEFAULT_GATEWAY.to_string(),
            http: reqwest::Client::new(),
            connect_lock: Mutex::new(()),
            read: Mutex::new(None),
            write: Mutex::new(None),
            service_id: AtomicI32::new(0),
            ping_interval_secs: AtomicU64::new(DEFAULT_PING_SECS),
            fragments: Mutex::new(HashMap::new()),
            token: Mutex::new(None),
        }
    }

    /// Point at a private/sovereign deployment (or a local test server).
    pub fn with_gateway(mut self, gateway: impl Into<String>) -> Self {
        let mut gateway = gateway.into();
        while gateway.ends_with('/') {
            gateway.pop();
        }
        self.gateway_http = gateway;
        self
    }

    async fn clear_connection(&self) {
        // Called after a read error/close with NO lock held: take them in the
        // same order as ensure_connected so a concurrent dial cannot deadlock.
        *self.read.lock().await = None;
        *self.write.lock().await = None;
    }

    async fn send_ws(&self, bytes: Vec<u8>) -> Result<(), ImError> {
        let mut guard = self.write.lock().await;
        let sink = guard
            .as_mut()
            .ok_or_else(|| ImError::Transport("Feishu socket is not connected".into()))?;
        sink.send(Message::Binary(bytes))
            .await
            .map_err(|e| ImError::Transport(format!("Feishu WS write failed: {e}")))
    }

    async fn send_ping(&self) -> Result<(), ImError> {
        let bytes = build_ping(self.service_id.load(Ordering::Relaxed));
        self.send_ws(bytes).await
    }

    async fn dial_once(
        &self,
    ) -> Result<
        (
            futures::stream::SplitStream<Ws>,
            futures::stream::SplitSink<Ws, Message>,
        ),
        ImError,
    > {
        let body = serde_json::json!({ "AppID": self.app_id, "AppSecret": self.app_secret });
        let response = self
            .http
            .post(format!("{}{}", self.gateway_http, ENDPOINT_PATH))
            .json(&body)
            .send()
            .await
            .map_err(|e| ImError::Transport(format!("Feishu bootstrap request failed: {e}")))?;
        let bytes = response
            .bytes()
            .await
            .map_err(|e| ImError::Transport(format!("Feishu bootstrap body failed: {e}")))?;
        let (url, config) = parse_endpoint_resp(&bytes)?;

        let (socket, _response) =
            tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(&url))
                .await
                .map_err(|_| ImError::Transport("Feishu WS dial timed out".into()))?
                .map_err(|error| {
                    // 514/403 on the HTTP 101 handshake are credential problems.
                    if let WsError::Http(response) = &error {
                        let status = response
                            .headers()
                            .get("Handshake-Status")
                            .and_then(|value| value.to_str().ok())
                            .and_then(|value| value.parse::<i32>().ok());
                        if let Some(mapped) = handshake_status_error(status) {
                            return mapped;
                        }
                    }
                    ImError::Transport(format!("Feishu WS dial failed: {error}"))
                })?;

        if let Some(service) =
            query_param(&url, "service_id").and_then(|value| value.parse::<i32>().ok())
        {
            self.service_id.store(service, Ordering::Relaxed);
        }
        if let Some(config) = config {
            if config.ping_interval > 0 {
                let secs = (config.ping_interval as u64).clamp(10, 3600);
                self.ping_interval_secs.store(secs, Ordering::Relaxed);
            }
        }
        let (write, read) = socket.split();
        Ok((read, write))
    }

    async fn ensure_connected(&self) -> Result<(), ImError> {
        let _guard = self.connect_lock.lock().await;
        {
            let read = self.read.lock().await;
            let write = self.write.lock().await;
            if read.is_some() && write.is_some() {
                return Ok(());
            }
        }
        let mut last_error = None;
        for attempt in 0..3 {
            match self.dial_once().await {
                Ok((read, write)) => {
                    *self.read.lock().await = Some(read);
                    *self.write.lock().await = Some(write);
                    return Ok(());
                }
                Err(error) => {
                    if matches!(error, ImError::Auth { .. }) {
                        return Err(error);
                    }
                    last_error = Some(error);
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            }
        }
        Err(last_error.unwrap_or_else(|| ImError::Transport("Feishu connection failed".into())))
    }

    async fn access_token(&self) -> Result<String, ImError> {
        {
            let guard = self.token.lock().await;
            if let Some((token, deadline)) = guard.as_ref() {
                if Instant::now() < *deadline {
                    return Ok(token.clone());
                }
            }
        }
        let body = serde_json::json!({ "app_id": self.app_id, "app_secret": self.app_secret });
        let response = self
            .http
            .post(format!("{}{}", self.gateway_http, TOKEN_PATH))
            .json(&body)
            .send()
            .await
            .map_err(|e| ImError::Transport(format!("Feishu token request failed: {e}")))?;
        let value: serde_json::Value = response
            .json()
            .await
            .map_err(|e| ImError::Protocol(format!("bad token response: {e}")))?;
        if value.get("code").and_then(|c| c.as_i64()) != Some(0) {
            return Err(ImError::Auth {
                platform: "feishu",
                detail: "tenant_access_token rejected".into(),
            });
        }
        let token = value
            .get("tenant_access_token")
            .and_then(|t| t.as_str())
            .ok_or_else(|| ImError::Auth {
                platform: "feishu",
                detail: "token response has no token".into(),
            })?;
        let expire = value.get("expire").and_then(|e| e.as_u64()).unwrap_or(7200);
        let deadline =
            Instant::now() + Duration::from_secs(expire.saturating_sub(TOKEN_EARLY_REFRESH));
        *self.token.lock().await = Some((token.to_string(), deadline));
        Ok(token.to_string())
    }
}

#[async_trait]
impl ImAdapter for FeishuAdapter {
    fn platform(&self) -> &'static str {
        "feishu"
    }

    async fn next_message(&self) -> Result<Option<ImMessage>, ImError> {
        self.ensure_connected().await?;
        loop {
            // Read one frame, releasing the lock before any await that may take
            // the write half (ping) or both halves (clear on close/error).
            enum ReadOutcome {
                Frame(Result<Message, WsError>),
                Ended,
            }
            let received = {
                let mut guard = self.read.lock().await;
                let Some(stream) = guard.as_mut() else {
                    return Ok(None);
                };
                let secs = self.ping_interval_secs.load(Ordering::Relaxed).max(10);
                let ping = tokio::time::sleep(Duration::from_secs(secs));
                tokio::pin!(ping);
                tokio::select! {
                    frame = stream.next() => {
                        match frame {
                            Some(item) => ReadOutcome::Frame(item),
                            None => ReadOutcome::Ended,
                        }
                    }
                    _ = &mut ping => {
                        drop(guard);
                        if self.send_ping().await.is_err() {
                            // Half-open socket: the reader may not EOF, so a
                            // swallowed ping failure would never reconnect.
                            self.clear_connection().await;
                            return Ok(None);
                        }
                        continue;
                    }
                }
            };

            let bytes = match received {
                ReadOutcome::Ended => {
                    self.clear_connection().await;
                    return Ok(None);
                }
                ReadOutcome::Frame(Ok(Message::Binary(bytes))) => bytes,
                ReadOutcome::Frame(Ok(Message::Text(_)))
                | ReadOutcome::Frame(Ok(Message::Ping(_)))
                | ReadOutcome::Frame(Ok(Message::Pong(_)))
                | ReadOutcome::Frame(Ok(Message::Frame(_))) => continue,
                ReadOutcome::Frame(Ok(Message::Close(_))) => {
                    self.clear_connection().await;
                    return Ok(None);
                }
                ReadOutcome::Frame(Err(error)) => {
                    self.clear_connection().await;
                    return Err(ImError::Transport(format!(
                        "Feishu WS read failed: {error}"
                    )));
                }
            };

            let started = Instant::now();
            let frame = match decode_frame(&bytes) {
                Ok(frame) => frame,
                // A malformed frame cannot be acked meaningfully (no seq id); skip it.
                Err(_) => continue,
            };
            if frame.method == 0 {
                // Control frame: pong carries an updated ClientConfig.
                if header_value(&frame, "type") == Some("pong") && !frame.payload.is_empty() {
                    if let Ok(config) = serde_json::from_slice::<ClientConfig>(&frame.payload) {
                        if config.ping_interval > 0 {
                            self.ping_interval_secs.store(
                                (config.ping_interval as u64).clamp(10, 3600),
                                Ordering::Relaxed,
                            );
                        }
                    }
                }
                continue;
            }

            // Data frame: reassemble, parse, and ACK exactly once regardless of
            // whether the payload was usable (otherwise Feishu redelivers it).
            let sum = header_value(&frame, "sum")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(1);
            let seq = header_value(&frame, "seq")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            let message_id = header_value(&frame, "message_id")
                .unwrap_or_default()
                .to_string();
            let payload = if message_id.is_empty() {
                Some(frame.payload.clone())
            } else {
                let mut fragments = self.fragments.lock().await;
                combine_fragments(
                    &mut fragments,
                    &message_id,
                    sum,
                    seq,
                    frame.payload.clone(),
                    Instant::now(),
                    FRAGMENT_TTL,
                )
            };

            let mut inbound = None;
            let mut ack_code = 200u16;
            if let Some(payload) = payload {
                if header_value(&frame, "type") == Some("event") {
                    match serde_json::from_slice::<serde_json::Value>(&payload) {
                        Ok(value) => match parse_event(&value) {
                            Ok(event) => inbound = event,
                            Err(_) => ack_code = 500,
                        },
                        Err(_) => ack_code = 500,
                    }
                }
            }
            if let Ok(ack) = build_ack(&frame, ack_code, started.elapsed().as_millis()) {
                if self.send_ws(ack).await.is_err() {
                    // A failed write means this socket can no longer ack frames;
                    // drop it so dispatch reconnects instead of spinning here.
                    self.clear_connection().await;
                    return Ok(None);
                }
            }

            let Some(event) = inbound else {
                continue;
            };
            if event.text.is_empty() {
                continue;
            }
            return Ok(Some(ImMessage {
                platform: "feishu".into(),
                chat_id: event.chat_id,
                sender_id: event.sender_id,
                text: event.text,
                message_id: event.message_id.clone(),
                reply_token: Some(event.message_id),
            }));
        }
    }

    async fn send_text(
        &self,
        _chat_id: &str,
        reply_token: Option<&str>,
        text: &str,
    ) -> Result<(), ImError> {
        let message_id = reply_token
            .filter(|token| !token.is_empty())
            .ok_or_else(|| {
                ImError::Protocol("cannot reply: a Feishu message carries no message_id".into())
            })?;
        let token = self.access_token().await?;
        let url = format!(
            "{}/open-apis/im/v1/messages/{}/reply",
            self.gateway_http, message_id
        );
        let response = self
            .http
            .post(url)
            .bearer_auth(token)
            .header("Content-Type", "application/json; charset=utf-8")
            .body(reply_body(text))
            .send()
            .await
            .map_err(|e| ImError::Transport(format!("Feishu reply request failed: {e}")))?;
        if !response.status().is_success() {
            return Err(ImError::Transport(format!(
                "Feishu reply failed: HTTP {}",
                response.status()
            )));
        }
        // HTTP 200 is not success: Feishu carries the real outcome in `code`.
        let body = response
            .bytes()
            .await
            .map_err(|e| ImError::Transport(format!("Feishu reply body failed: {e}")))?;
        parse_reply_response(&body)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn sample_frame() -> Frame {
        Frame {
            seq_id: 7,
            log_id: 99,
            service: 12345,
            method: 1,
            headers: vec![
                Header {
                    key: "type".into(),
                    value: "event".into(),
                },
                Header {
                    key: "message_id".into(),
                    value: "om-1".into(),
                },
            ],
            payload_encoding: String::new(),
            payload_type: "event".into(),
            payload: br#"{"schema":"2.0"}"#.to_vec(),
            log_id_new: String::new(),
        }
    }

    #[test]
    fn frame_round_trip_preserves_all_fields() {
        let frame = sample_frame();
        let bytes = encode_frame(&frame);
        assert_eq!(decode_frame(&bytes).unwrap(), frame);
    }

    #[test]
    fn frame_rejects_missing_required_fields() {
        // Only field 1 present: fields 2/3/4 are required by the Go decoder.
        let mut bytes = vec![0x08];
        put_varint(&mut bytes, 42);
        assert!(decode_frame(&bytes).is_err());
    }

    #[test]
    fn frame_skips_unknown_fields_by_wire_type() {
        let mut bytes = encode_frame(&sample_frame());
        // Unknown varint field 11.
        bytes.push(0x58);
        put_varint(&mut bytes, 1234);
        // Unknown length-delimited field 12.
        bytes.push(0x62);
        put_varint(&mut bytes, 3);
        bytes.extend_from_slice(b"abc");
        assert_eq!(decode_frame(&bytes).unwrap(), sample_frame());
    }

    #[test]
    fn ping_frame_is_control_with_no_payload() {
        let frame = decode_frame(&build_ping(4321)).unwrap();
        assert_eq!(frame.method, 0);
        assert_eq!(frame.service, 4321);
        assert_eq!(header_value(&frame, "type"), Some("ping"));
        assert!(frame.payload.is_empty());
    }

    #[test]
    fn ack_reuses_correlation_keys_and_reports_biz_rt() {
        let frame = sample_frame();
        let ack = decode_frame(&build_ack(&frame, 200, 17).unwrap()).unwrap();
        assert_eq!(ack.seq_id, frame.seq_id);
        assert_eq!(ack.log_id, frame.log_id);
        assert_eq!(ack.service, frame.service);
        assert_eq!(ack.method, frame.method);
        assert_eq!(header_value(&ack, "biz_rt"), Some("17"));
        let response: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
        assert_eq!(response["code"], 200);
    }

    #[test]
    fn bootstrap_response_yields_url_and_config() {
        let body = json!({
            "code": 0, "msg": "",
            "data": {
                "URL": "wss://example.test/ws?device_id=d1&service_id=6789",
                "ClientConfig": { "PingInterval": 30, "ReconnectCount": 5 }
            }
        })
        .to_string();
        let (url, config) = parse_endpoint_resp(body.as_bytes()).unwrap();
        assert_eq!(query_param(&url, "service_id").as_deref(), Some("6789"));
        assert_eq!(config.unwrap().ping_interval, 30);
    }

    #[test]
    fn bootstrap_auth_failure_maps_to_auth_error() {
        let body = json!({ "code": 514, "msg": "invalid app" }).to_string();
        assert!(matches!(
            parse_endpoint_resp(body.as_bytes()),
            Err(ImError::Auth { .. })
        ));
    }

    #[test]
    fn event_v2_content_is_parsed_twice() {
        let event = json!({
            "schema": "2.0",
            "header": { "event_type": "im.message.receive_v1", "event_id": "e1" },
            "event": {
                "sender": { "sender_id": { "open_id": "ou-1" } },
                "message": {
                    "message_id": "om-1", "chat_id": "oc-1",
                    "message_type": "text",
                    "content": "{\"text\":\" hello \"}"
                }
            }
        });
        let parsed = parse_event(&event).unwrap().unwrap();
        assert_eq!(parsed.text, "hello");
        assert_eq!(parsed.chat_id, "oc-1");
        assert_eq!(parsed.sender_id, "ou-1");
        assert_eq!(parsed.message_id, "om-1");
    }

    #[test]
    fn other_event_types_are_ignored() {
        let event = json!({ "schema": "2.0", "header": { "event_type": "im.message.receive_v2" } });
        assert!(parse_event(&event).unwrap().is_none());
    }

    #[test]
    fn fragments_reassemble_out_of_order_and_expire() {
        let now = Instant::now();
        let mut map = HashMap::new();
        assert_eq!(
            combine_fragments(&mut map, "m1", 3, 2, b"c".to_vec(), now, FRAGMENT_TTL),
            None
        );
        assert_eq!(
            combine_fragments(&mut map, "m1", 3, 0, b"a".to_vec(), now, FRAGMENT_TTL),
            None
        );
        assert_eq!(
            combine_fragments(&mut map, "m1", 3, 1, b"b".to_vec(), now, FRAGMENT_TTL).as_deref(),
            Some(&b"abc"[..])
        );
        // Expired entries are dropped before the next fragment arrives.
        combine_fragments(&mut map, "m2", 2, 0, b"x".to_vec(), now, FRAGMENT_TTL);
        let later = now + FRAGMENT_TTL + Duration::from_millis(1);
        assert_eq!(
            combine_fragments(&mut map, "m2", 2, 1, b"y".to_vec(), later, FRAGMENT_TTL),
            None
        );
        assert!(map.get("m2").unwrap().parts[0].is_none());
    }

    #[test]
    fn reply_body_escapes_nested_json() {
        let body: serde_json::Value = serde_json::from_str(&reply_body("a\"b\nc")).unwrap();
        assert_eq!(body["msg_type"], "text");
        let content: serde_json::Value =
            serde_json::from_str(body["content"].as_str().unwrap()).unwrap();
        assert_eq!(content["text"], "a\"b\nc");
    }

    #[test]
    fn handshake_status_maps_auth_codes_and_leaves_others_alone() {
        assert!(matches!(
            handshake_status_error(Some(514)),
            Some(ImError::Auth { .. })
        ));
        assert!(matches!(
            handshake_status_error(Some(403)),
            Some(ImError::Auth { .. })
        ));
        assert!(handshake_status_error(Some(1)).is_none());
        assert!(handshake_status_error(None).is_none());
    }

    #[test]
    fn reply_business_code_is_not_a_false_success() {
        assert!(parse_reply_response(br#"{"code":0,"msg":"ok"}"#).is_ok());
        assert!(matches!(
            parse_reply_response(br#"{"code":99991400,"msg":"too many requests"}"#),
            Err(ImError::Transport(_))
        ));
        assert!(matches!(
            parse_reply_response(br#"{"code":99991663,"msg":"token expired"}"#),
            Err(ImError::Auth { .. })
        ));
    }

    #[test]
    fn negative_int32_round_trips_as_ten_byte_varint() {
        let frame = Frame {
            seq_id: 1,
            log_id: 2,
            service: -7,
            method: 1,
            ..Frame::default()
        };
        let bytes = encode_frame(&frame);
        assert_eq!(decode_frame(&bytes).unwrap(), frame);
    }

    #[test]
    fn each_required_field_is_individually_rejected() {
        let full = encode_frame(&Frame {
            seq_id: 1,
            log_id: 2,
            service: 3,
            method: 1,
            ..Frame::default()
        });
        for tag in [0x08u8, 0x10, 0x18, 0x20] {
            let broken: Vec<u8> = full.iter().copied().filter(|b| *b != tag).collect();
            assert!(
                decode_frame(&broken).is_err(),
                "tag {tag:#x} should be required"
            );
        }
    }

    #[test]
    fn ack_failure_code_is_encoded() {
        let ack = decode_frame(&build_ack(&sample_frame(), 500, 3).unwrap()).unwrap();
        let response: serde_json::Value = serde_json::from_slice(&ack.payload).unwrap();
        assert_eq!(response["code"], 500);
    }

    #[test]
    fn truncated_fixed_fields_are_rejected() {
        // Unknown field 13, wire type 1 (fixed64), but no 8 payload bytes.
        let mut bytes = encode_frame(&Frame {
            seq_id: 1,
            log_id: 1,
            service: 1,
            method: 1,
            ..Frame::default()
        });
        bytes.push(0x69);
        assert!(decode_frame(&bytes).is_err());
        // Unknown field 14, wire type 5 (fixed32), but no 4 payload bytes.
        let mut bytes = encode_frame(&Frame {
            seq_id: 1,
            log_id: 1,
            service: 1,
            method: 1,
            ..Frame::default()
        });
        bytes.push(0x75);
        assert!(decode_frame(&bytes).is_err());
    }
}
