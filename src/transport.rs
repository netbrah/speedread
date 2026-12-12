use std::future::Future;
use std::sync::Arc;

use rmcp::RoleServer;
use rmcp::model::{
    ClientJsonRpcMessage, ClientRequest, ErrorCode, ErrorData, GetMeta, ProtocolVersion,
    ServerJsonRpcMessage,
};
use rmcp::transport::Transport;
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;

pub const MAX_REQUEST_BYTES: usize = 1024 * 1024;
const IDLE_BUF_CAP_LIMIT: usize = 64 * 1024;
const OVERSIZED_ID_SCAN_BYTES: usize = 4096;
const UTF8_BOM: &[u8; 3] = b"\xEF\xBB\xBF";

pub fn stdio() -> BoundedStdioTransport<tokio::io::Stdin, tokio::io::Stdout> {
    BoundedStdioTransport::new(tokio::io::stdin(), tokio::io::stdout())
}

pub struct BoundedStdioTransport<R, W> {
    read: BufReader<R>,
    write: Arc<Mutex<Option<W>>>,
    line_buf: Vec<u8>,
    discarding: bool,
    oversized_id: Option<serde_json::Value>,
    initialized: bool,
    max_bytes: usize,
}

impl<R, W> BoundedStdioTransport<R, W>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    pub fn new(read: R, write: W) -> Self {
        Self::with_max_bytes(read, write, MAX_REQUEST_BYTES)
    }

    pub fn with_max_bytes(read: R, write: W, max_bytes: usize) -> Self {
        Self {
            read: BufReader::new(read),
            write: Arc::new(Mutex::new(Some(write))),
            line_buf: Vec::new(),
            discarding: false,
            oversized_id: None,
            initialized: false,
            max_bytes,
        }
    }

    fn reset_line_buf(&mut self) {
        self.line_buf.clear();
        if self.line_buf.capacity() > IDLE_BUF_CAP_LIMIT {
            self.line_buf = Vec::new();
        }
    }

    /// Cancellation-safe bounded line read: `self.line_buf`, `self.discarding`,
    /// and `self.oversized_id` persist across drops inside `tokio::select!`.
    async fn read_bounded_line(&mut self) -> std::io::Result<LineRead> {
        loop {
            let buf = self.read.fill_buf().await?;
            if buf.is_empty() {
                if self.discarding {
                    self.discarding = false;
                    let id = self.oversized_id.take().unwrap_or(serde_json::Value::Null);
                    self.reset_line_buf();
                    return Ok(LineRead::TooLong { id });
                }
                if self.line_buf.is_empty() {
                    return Ok(LineRead::Eof);
                }
                if self.line_buf.ends_with(b"\r") {
                    self.line_buf.pop();
                }
                return Ok(LineRead::Line);
            }

            let (n, done) = match memchr::memchr(b'\n', buf) {
                Some(i) => (i + 1, true),
                None => (buf.len(), false),
            };

            if self.discarding {
                self.read.consume(n);
                if done {
                    self.discarding = false;
                    let id = self.oversized_id.take().unwrap_or(serde_json::Value::Null);
                    return Ok(LineRead::TooLong { id });
                }
                continue;
            }

            let mut data = if done { &buf[..n - 1] } else { &buf[..n] };
            if done {
                if data.ends_with(b"\r") {
                    data = &data[..data.len() - 1];
                } else if data.is_empty() && self.line_buf.ends_with(b"\r") {
                    self.line_buf.pop();
                }
            }

            if self.line_buf.len() + data.len() > self.max_bytes {
                if self.line_buf.len() < OVERSIZED_ID_SCAN_BYTES {
                    let take = (OVERSIZED_ID_SCAN_BYTES - self.line_buf.len()).min(data.len());
                    self.line_buf.extend_from_slice(&data[..take]);
                }
                let id = extract_top_level_id(&self.line_buf);
                self.reset_line_buf();
                self.read.consume(n);
                if done {
                    return Ok(LineRead::TooLong {
                        id: id.unwrap_or(serde_json::Value::Null),
                    });
                }
                self.discarding = true;
                self.oversized_id = id;
                continue;
            }

            self.line_buf.extend_from_slice(data);
            self.read.consume(n);
            if done {
                return Ok(LineRead::Line);
            }
        }
    }
}

impl<R, W> Transport<RoleServer> for BoundedStdioTransport<R, W>
where
    R: AsyncRead + Send + Unpin + 'static,
    W: AsyncWrite + Send + Unpin + 'static,
{
    type Error = std::io::Error;

    fn send(
        &mut self,
        item: ServerJsonRpcMessage,
    ) -> impl Future<Output = Result<(), Self::Error>> + Send + 'static {
        let write = Arc::clone(&self.write);
        async move { write_json_line(&write, &item).await }
    }

    async fn receive(&mut self) -> Option<ClientJsonRpcMessage> {
        loop {
            match self.read_bounded_line().await {
                Ok(LineRead::Eof) => return None,
                Ok(LineRead::TooLong { id }) => {
                    let payload = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32600,
                            "message": "Invalid Request: request line exceeds 1 MiB limit",
                        },
                    });
                    if write_json_line_atomic(&self.write, &payload).await.is_err() {
                        return None;
                    }
                    continue;
                }
                Ok(LineRead::Line) => {}
                Err(_) => return None,
            }

            let incoming = parse_client_message(&self.line_buf);
            self.reset_line_buf();

            match incoming {
                IncomingLine::Message(message) => {
                    if !self.initialized
                        && let ClientJsonRpcMessage::Request(ref request) = *message
                    {
                        if is_pre_init_probe(&request.request) {
                            let resp = ServerJsonRpcMessage::error(
                                ErrorData::new(
                                    ErrorCode::METHOD_NOT_FOUND,
                                    "Method not found",
                                    None,
                                ),
                                Some(request.id.clone()),
                            );
                            if write_json_line_atomic(&self.write, &resp).await.is_err() {
                                return None;
                            }
                            continue;
                        }
                        if matches!(request.request, ClientRequest::InitializeRequest(_))
                            || (!matches!(request.request, ClientRequest::PingRequest(_))
                                && request
                                    .request
                                    .get_meta()
                                    .missing_required_keys(&ProtocolVersion::V_2026_07_28)
                                    .is_empty())
                        {
                            self.initialized = true;
                        }
                    }
                    return Some(*message);
                }
                IncomingLine::Ignore => {}
                IncomingLine::InvalidRequest { id } => {
                    let payload = serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": {
                            "code": -32600,
                            "message": "Invalid Request",
                        },
                    });
                    if write_json_line_atomic(&self.write, &payload).await.is_err() {
                        return None;
                    }
                }
            }
        }
    }

    async fn close(&mut self) -> Result<(), Self::Error> {
        let mut guard = self.write.lock().await;
        let Some(mut writer) = guard.take() else {
            return Ok(());
        };
        drop(guard);
        writer.shutdown().await
    }
}

enum LineRead {
    Line,
    TooLong { id: serde_json::Value },
    Eof,
}

enum IncomingLine {
    Message(Box<ClientJsonRpcMessage>),
    Ignore,
    InvalidRequest { id: serde_json::Value },
}

fn is_pre_init_probe(req: &ClientRequest) -> bool {
    match req {
        ClientRequest::CustomRequest(_) => true,
        ClientRequest::DiscoverRequest(_) => !req
            .get_meta()
            .missing_required_keys(&ProtocolVersion::V_2026_07_28)
            .is_empty(),
        _ => false,
    }
}

fn parse_client_message(raw: &[u8]) -> IncomingLine {
    let line = raw.strip_prefix(UTF8_BOM).unwrap_or(raw);
    if line.iter().all(u8::is_ascii_whitespace) {
        return IncomingLine::Ignore;
    }
    match serde_json::from_slice::<ClientJsonRpcMessage>(line) {
        Ok(message) => IncomingLine::Message(Box::new(message)),
        Err(err) => {
            if let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) {
                if should_ignore_notification(&value) {
                    return IncomingLine::Ignore;
                }
                return IncomingLine::InvalidRequest {
                    id: request_id_or_null(&value),
                };
            }
            // Match rmcp 3.4.1 (issue #938): ignore unparsable syntax/EOF input
            // rather than triggering error storms on echoed garbage.
            match err.classify() {
                serde_json::error::Category::Syntax | serde_json::error::Category::Eof => {
                    IncomingLine::Ignore
                }
                serde_json::error::Category::Data | serde_json::error::Category::Io => {
                    IncomingLine::InvalidRequest {
                        id: serde_json::Value::Null,
                    }
                }
            }
        }
    }
}

fn request_id_or_null(value: &serde_json::Value) -> serde_json::Value {
    match value.get("id") {
        Some(serde_json::Value::Number(n)) => serde_json::Value::Number(n.clone()),
        Some(serde_json::Value::String(s)) => serde_json::Value::String(s.clone()),
        _ => serde_json::Value::Null,
    }
}

fn should_ignore_notification(value: &serde_json::Value) -> bool {
    let Some(method) = value.get("method").and_then(serde_json::Value::as_str) else {
        return false;
    };
    let is_notification = value.get("id").is_none();
    if is_notification && !is_standard_method(method) {
        return true;
    }
    method.starts_with("notifications/") && !is_standard_notification(method)
}

fn is_standard_method(method: &str) -> bool {
    matches!(
        method,
        "initialize"
            | "ping"
            | "server/discover"
            | "prompts/get"
            | "prompts/list"
            | "resources/list"
            | "resources/read"
            | "resources/subscribe"
            | "resources/unsubscribe"
            | "resources/templates/list"
            | "subscriptions/listen"
            | "tools/call"
            | "tools/list"
            | "completion/complete"
            | "elicitation/create"
            | "logging/setLevel"
            | "roots/list"
            | "sampling/createMessage"
    ) || is_standard_notification(method)
}

fn is_standard_notification(method: &str) -> bool {
    matches!(
        method,
        "notifications/cancelled"
            | "notifications/initialized"
            | "notifications/message"
            | "notifications/progress"
            | "notifications/prompts/list_changed"
            | "notifications/resources/list_changed"
            | "notifications/resources/updated"
            | "notifications/roots/list_changed"
            | "notifications/subscriptions/acknowledged"
            | "notifications/tools/list_changed"
    )
}

fn extract_top_level_id(raw: &[u8]) -> Option<serde_json::Value> {
    let s = raw.strip_prefix(UTF8_BOM).unwrap_or(raw);
    let mut i = skip_ws(s, 0);
    if s.get(i) != Some(&b'{') {
        return None;
    }
    i += 1;
    loop {
        i = skip_ws(s, i);
        if i >= s.len() || s[i] == b'}' {
            return None;
        }
        let (key_slice, next_i) = scan_json_string(s, i)?;
        let key: String = serde_json::from_slice(key_slice).ok()?;
        i = skip_ws(s, next_i);
        if s.get(i) != Some(&b':') {
            return None;
        }
        i = skip_ws(s, i + 1);
        if i >= s.len() {
            return None;
        }
        if key == "id" {
            return parse_id_value(s, i);
        }
        i = skip_json_value(s, i)?;
        i = skip_ws(s, i);
        match s.get(i) {
            Some(&b',') => i += 1,
            _ => return None,
        }
    }
}

fn skip_ws(s: &[u8], mut i: usize) -> usize {
    while i < s.len() && s[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

fn scan_json_string(s: &[u8], start: usize) -> Option<(&[u8], usize)> {
    if s.get(start) != Some(&b'"') {
        return None;
    }
    let mut i = start + 1;
    while i < s.len() {
        match s[i] {
            b'\\' => i += 2,
            b'"' => return Some((&s[start..=i], i + 1)),
            _ => i += 1,
        }
    }
    None
}

fn is_json_value_delimiter(byte: u8) -> bool {
    matches!(byte, b',' | b'}' | b' ' | b'\t' | b'\r' | b'\n')
}

fn parse_id_value(s: &[u8], start: usize) -> Option<serde_json::Value> {
    match *s.get(start)? {
        b'"' => {
            let (slice, _) = scan_json_string(s, start)?;
            match serde_json::from_slice::<serde_json::Value>(slice).ok()? {
                v @ serde_json::Value::String(_) => Some(v),
                _ => None,
            }
        }
        b'-' | b'0'..=b'9' => {
            let mut i = start;
            while i < s.len() && matches!(s[i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                i += 1;
            }
            let trailing_delim = *s.get(i)?;
            if !is_json_value_delimiter(trailing_delim) {
                return None;
            }
            match serde_json::from_slice::<serde_json::Value>(&s[start..i]).ok()? {
                v @ serde_json::Value::Number(_) => Some(v),
                _ => None,
            }
        }
        _ => None,
    }
}

fn skip_json_value(s: &[u8], start: usize) -> Option<usize> {
    match *s.get(start)? {
        b'"' => scan_json_string(s, start).map(|(_, next)| next),
        b'{' | b'[' => {
            let mut depth = 0usize;
            let mut i = start;
            while i < s.len() {
                match s[i] {
                    b'"' => i = scan_json_string(s, i)?.1,
                    b'{' | b'[' => {
                        depth += 1;
                        i += 1;
                    }
                    b'}' | b']' => {
                        depth -= 1;
                        i += 1;
                        if depth == 0 {
                            return Some(i);
                        }
                    }
                    _ => i += 1,
                }
            }
            None
        }
        b't' if s[start..].starts_with(b"true") => Some(start + 4),
        b'f' if s[start..].starts_with(b"false") => Some(start + 5),
        b'n' if s[start..].starts_with(b"null") => Some(start + 4),
        b'-' | b'0'..=b'9' => {
            let mut i = start;
            while i < s.len() && matches!(s[i], b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') {
                i += 1;
            }
            if i < s.len() { Some(i) } else { None }
        }
        _ => None,
    }
}

async fn write_json_line<W, T>(write: &Arc<Mutex<Option<W>>>, item: &T) -> std::io::Result<()>
where
    W: AsyncWrite + Unpin,
    T: Serialize + ?Sized,
{
    let mut bytes = serde_json::to_vec(item)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    bytes.push(b'\n');
    let mut guard = write.lock().await;
    let Some(writer) = guard.as_mut() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotConnected,
            "Transport is closed",
        ));
    };
    writer.write_all(&bytes).await?;
    writer.flush().await
}

/// Spawn the frame write so dropping `receive()` inside `tokio::select!`
/// cannot tear a JSON line mid-write.
async fn write_json_line_atomic<W, T>(
    write: &Arc<Mutex<Option<W>>>,
    item: &T,
) -> std::io::Result<()>
where
    W: AsyncWrite + Send + Unpin + 'static,
    T: Serialize + ?Sized,
{
    let mut bytes = serde_json::to_vec(item)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    bytes.push(b'\n');
    let write = Arc::clone(write);
    tokio::spawn(async move {
        let mut guard = write.lock().await;
        let Some(writer) = guard.as_mut() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotConnected,
                "Transport is closed",
            ));
        };
        writer.write_all(&bytes).await?;
        writer.flush().await
    })
    .await
    .map_err(|e| std::io::Error::other(e.to_string()))?
}

#[cfg(test)]
mod tests {
    use super::*;
    use rmcp::model::NumberOrString;
    use serde_json::{Value, json};
    use tokio::io::AsyncReadExt;

    #[tokio::test]
    async fn cancellation_safety_preserves_partial_line_and_discard_state() {
        let (mut client_write, server_read) = tokio::io::duplex(4096);
        let (server_write, mut client_read) = tokio::io::duplex(4096);
        let mut transport = BoundedStdioTransport::with_max_bytes(server_read, server_write, 128);

        client_write
            .write_all(br#"{"jsonrpc":"2.0","id":7,"#)
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        tokio::select! {
            biased;
            _ = transport.receive() => panic!("incomplete line should not resolve"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
        assert_eq!(transport.line_buf, br#"{"jsonrpc":"2.0","id":7,"#);

        client_write
            .write_all(br#""method":"ping"}"#)
            .await
            .unwrap();
        client_write.write_all(b"\n").await.unwrap();
        client_write.flush().await.unwrap();

        let msg = transport
            .receive()
            .await
            .expect("complete ping after cancel");
        let ClientJsonRpcMessage::Request(req) = msg else {
            panic!("expected request, got {msg:?}");
        };
        assert!(matches!(req.request, ClientRequest::PingRequest(_)));
        assert_eq!(req.id, NumberOrString::Number(7));

        let oversized_head = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":\"big-1\",\"method\":\"tools/call\",\"params\":{{\"x\":\"{}",
            "a".repeat(200)
        );
        client_write
            .write_all(oversized_head.as_bytes())
            .await
            .unwrap();
        client_write.flush().await.unwrap();

        tokio::select! {
            biased;
            _ = transport.receive() => panic!("unterminated oversized line should not resolve"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(20)) => {}
        }
        assert!(transport.discarding);
        assert_eq!(transport.oversized_id, Some(json!("big-1")));

        client_write
            .write_all(b"tail\"}}\n{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"ping\"}\n")
            .await
            .unwrap();
        drop(client_write);

        let next = transport.receive().await.expect("ping after oversized");
        let ClientJsonRpcMessage::Request(req2) = next else {
            panic!("expected request, got {next:?}");
        };
        assert_eq!(req2.id, NumberOrString::Number(8));
        assert!(transport.receive().await.is_none());
        transport.close().await.unwrap();

        let mut out = String::new();
        client_read.read_to_string(&mut out).await.unwrap();
        let err: Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(err["id"], json!("big-1"));
        assert_eq!(err["error"]["code"], json!(-32600));
    }

    #[tokio::test]
    async fn pre_init_probes_return_method_not_found_and_preserve_session() {
        let (mut client_write, server_read) = tokio::io::duplex(4096);
        let (server_write, mut client_read) = tokio::io::duplex(4096);
        let mut transport = BoundedStdioTransport::new(server_read, server_write);

        client_write
            .write_all(
                concat!(
                    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"server/discover\"}\n",
                    "{\"jsonrpc\":\"2.0\",\"id\":\"probe-2\",\"method\":\"server/discover\",\"params\":{}}\n",
                    "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"custom/probe\",\"params\":{\"a\":1}}\n",
                    "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"ping\"}\n",
                    "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{},\"clientInfo\":{\"name\":\"t\",\"version\":\"0\"}}}\n",
                    "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"custom/after\",\"params\":{}}\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        drop(client_write);

        let ping = transport.receive().await.expect("ping");
        assert!(!transport.initialized);
        assert!(matches!(
            ping,
            ClientJsonRpcMessage::Request(ref r) if matches!(r.request, ClientRequest::PingRequest(_))
        ));

        let init = transport.receive().await.expect("initialize");
        assert!(transport.initialized);
        assert!(matches!(
            init,
            ClientJsonRpcMessage::Request(ref r) if matches!(r.request, ClientRequest::InitializeRequest(_))
        ));

        let after = transport.receive().await.expect("post-init custom");
        assert!(matches!(
            after,
            ClientJsonRpcMessage::Request(ref r) if matches!(r.request, ClientRequest::CustomRequest(_))
        ));

        assert!(transport.receive().await.is_none());
        transport.close().await.unwrap();

        let mut out = String::new();
        client_read.read_to_string(&mut out).await.unwrap();
        let responses: Vec<Value> = out
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(responses.len(), 3, "responses: {responses:?}");
        assert_eq!(responses[0]["id"], json!(1));
        assert_eq!(responses[0]["error"]["code"], json!(-32601));
        assert_eq!(responses[1]["id"], json!("probe-2"));
        assert_eq!(responses[1]["error"]["code"], json!(-32601));
        assert_eq!(responses[2]["id"], json!(3));
        assert_eq!(responses[2]["error"]["code"], json!(-32601));
    }

    #[tokio::test]
    async fn shrinks_line_buf_capacity_after_large_legitimate_request() {
        let (mut client_write, server_read) = tokio::io::duplex(256 * 1024);
        let (server_write, _client_read) = tokio::io::duplex(4096);
        let mut transport = BoundedStdioTransport::new(server_read, server_write);

        let big_pad = "x".repeat(100 * 1024);
        let line = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{\"protocolVersion\":\"2025-06-18\",\"capabilities\":{{}},\"clientInfo\":{{\"name\":\"{big_pad}\",\"version\":\"1\"}}}}}}\n"
        );
        tokio::spawn(async move {
            client_write.write_all(line.as_bytes()).await.unwrap();
        });

        let msg = transport.receive().await.expect("large initialize");
        assert!(matches!(msg, ClientJsonRpcMessage::Request(_)));
        assert!(transport.initialized);
        assert!(
            transport.line_buf.capacity() <= IDLE_BUF_CAP_LIMIT,
            "capacity {} exceeded idle cap {}",
            transport.line_buf.capacity(),
            IDLE_BUF_CAP_LIMIT
        );
    }

    #[tokio::test]
    async fn oversized_at_eof_emits_invalid_request_and_stops() {
        let (mut client_write, server_read) = tokio::io::duplex(4096);
        let (server_write, mut client_read) = tokio::io::duplex(4096);
        let mut transport = BoundedStdioTransport::with_max_bytes(server_read, server_write, 64);

        let payload = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":99,\"x\":\"{}\"}}",
            "z".repeat(200)
        );
        client_write.write_all(payload.as_bytes()).await.unwrap();
        drop(client_write);

        assert!(transport.receive().await.is_none());
        transport.close().await.unwrap();

        let mut out = String::new();
        client_read.read_to_string(&mut out).await.unwrap();
        let err: Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(err["id"], json!(99));
        assert_eq!(err["error"]["code"], json!(-32600));
    }

    #[tokio::test]
    async fn strips_bom_ignores_blank_lines_and_non_mcp_notifications() {
        let (mut client_write, server_read) = tokio::io::duplex(4096);
        let (server_write, mut client_read) = tokio::io::duplex(4096);
        let mut transport = BoundedStdioTransport::new(server_read, server_write);

        let mut input = Vec::new();
        input.extend_from_slice(b"   \r\n\n");
        input.extend_from_slice(UTF8_BOM);
        input.extend_from_slice(b"   \n");
        input.extend_from_slice(b"{\"method\":\"$/progress\",\"params\":{}}\n");
        input.extend_from_slice(UTF8_BOM);
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\r\n");

        client_write.write_all(&input).await.unwrap();
        drop(client_write);

        let msg = transport.receive().await.expect("bom ping");
        let ClientJsonRpcMessage::Request(req) = msg else {
            panic!("expected request");
        };
        assert_eq!(req.id, NumberOrString::Number(3));
        assert!(transport.receive().await.is_none());
        transport.close().await.unwrap();

        let mut out = String::new();
        client_read.read_to_string(&mut out).await.unwrap();
        assert!(out.is_empty(), "unexpected output: {out}");
    }

    #[test]
    fn extract_top_level_id_handles_valid_nested_and_truncated_inputs() {
        assert_eq!(
            extract_top_level_id(br#"{"jsonrpc":"2.0","id":42,"params":{"x":"aaa"#),
            Some(json!(42))
        );
        assert_eq!(
            extract_top_level_id(br#"{"jsonrpc":"2.0","id":"req-1","params":{"x":"aaa"#),
            Some(json!("req-1"))
        );
        assert_eq!(
            extract_top_level_id(br#"{"jsonrpc":"2.0","params":{"id":999,"x":"aaa"#),
            None
        );
        assert_eq!(
            extract_top_level_id(br#"{"jsonrpc":"2.0","params":{"id":999},"id":7,"extra":"aaa"#),
            Some(json!(7))
        );
        assert_eq!(extract_top_level_id(br#"{"jsonrpc":"2.0","id":123"#), None);
        assert_eq!(
            extract_top_level_id(br#"{"jsonrpc":"2.0","id":true,"x":"aaa"#),
            None
        );
        assert_eq!(extract_top_level_id(b"not json at all"), None);
    }
}
