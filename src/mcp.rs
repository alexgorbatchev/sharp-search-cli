use std::num::NonZeroUsize;
use std::sync::Arc;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{ALLOW, CONTENT_TYPE, ORIGIN};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use lru::LruCache;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::{Mutex, Semaphore};
use url::Url;

use crate::fetch::{DEFAULT_PAGE_CHARACTERS, FetchedPage, Fetcher, chunk_page, format_page_chunk};
use crate::search::{DEFAULT_LIMIT, MAX_LIMIT, Searcher, format_search_text};

pub const KEPT_PAGES: usize = 16;
pub const MAX_CONCURRENT_WORK: usize = 4;
pub const MAX_HTTP_BODY: usize = 1 << 20;
pub const DEFAULT_HTTP_PORT: u16 = 8080;

pub fn tools_manifest() -> Value {
    json!([
        {
            "name": "search",
            "description": "Search the web. Returns the title, URL and snippet of each result. Use fetch to read a page.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "description": "Search query"},
                    "limit": {"type": "number", "description": format!("Maximum number of results (default {DEFAULT_LIMIT}, at most {MAX_LIMIT})")}
                },
                "required": ["query"]
            },
            "annotations": {"readOnlyHint": true, "openWorldHint": true}
        },
        {
            "name": "fetch",
            "description": "Fetch a web page as Markdown. Reads pages that other fetch tools often can't, such as Reddit and sites behind bot checks. Long pages are split into chunks; to continue, pass the offset given at the end of the previous chunk.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "url": {"type": "string", "description": "http or https URL"},
                    "offset": {"type": "number", "description": "Character offset to start from (default 0)"}
                },
                "required": ["url"]
            },
            "annotations": {"readOnlyHint": true, "openWorldHint": true}
        }
    ])
}

#[derive(Clone)]
pub struct McpServer {
    searcher: Arc<Searcher>,
    fetcher: Arc<Fetcher>,
    pages: Arc<Mutex<LruCache<String, FetchedPage>>>,
    work: Arc<Semaphore>,
}

impl McpServer {
    pub fn new(searcher: Searcher, fetcher: Fetcher) -> Self {
        let cap = NonZeroUsize::new(KEPT_PAGES).expect("KEPT_PAGES is non-zero");
        Self {
            searcher: Arc::new(searcher),
            fetcher: Arc::new(fetcher),
            pages: Arc::new(Mutex::new(LruCache::new(cap))),
            work: Arc::new(Semaphore::new(MAX_CONCURRENT_WORK)),
        }
    }

    pub async fn answer_line(&self, data: &[u8]) -> Option<Value> {
        let message: Value = match serde_json::from_slice(data) {
            Ok(v) => v,
            Err(_) => {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": {"code": -32700, "message": "Parse error"}
                }));
            }
        };
        if !message.is_object() {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {"code": -32600, "message": "Invalid Request"}
            }));
        }
        self.answer(&message).await
    }

    pub async fn answer(&self, message: &Value) -> Option<Value> {
        let id = message.get("id")?;
        if id.is_null() {
            return None;
        }
        let params = message
            .get("params")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");

        let result = match method {
            "initialize" => {
                let protocol_version = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("2025-11-25");
                json!({
                    "protocolVersion": protocol_version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {
                        "name": "sharp-search",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({ "tools": tools_manifest() }),
            "tools/call" => {
                let name = params.get("name").and_then(Value::as_str).unwrap_or("");
                let arguments = params
                    .get("arguments")
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();

                let _permit = self.work.acquire().await.ok()?;
                match self.call_tool(name, &arguments).await {
                    Ok(text) => json!({
                        "content": [{"type": "text", "text": text}]
                    }),
                    Err(err_text) => json!({
                        "content": [{"type": "text", "text": err_text}],
                        "isError": true
                    }),
                }
            }
            _ => {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {"code": -32601, "message": "Method not found"}
                }));
            }
        };

        Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        }))
    }

    async fn call_tool(
        &self,
        name: &str,
        arguments: &serde_json::Map<String, Value>,
    ) -> Result<String, String> {
        match name {
            "search" => {
                let query = arguments
                    .get("query")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let limit = parse_number(arguments.get("limit"), DEFAULT_LIMIT as i64)
                    .clamp(1, MAX_LIMIT as i64) as usize;
                let resp = self
                    .searcher
                    .search(query, limit)
                    .await
                    .map_err(|err| err.to_string())?;
                Ok(format_search_text(&resp))
            }
            "fetch" => {
                let address = arguments
                    .get("url")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                let offset = parse_number(arguments.get("offset"), 0).max(0) as usize;
                self.page_part(address, offset).await
            }
            other => Err(format!("Unknown tool: {other}")),
        }
    }

    pub async fn page_part(&self, address: &str, offset: usize) -> Result<String, String> {
        let cached = if offset > 0 {
            let mut guard = self.pages.lock().await;
            guard.get(address).cloned()
        } else {
            None
        };

        let page = match cached {
            Some(page) => page,
            None => {
                let fetched = self
                    .fetcher
                    .fetch(address)
                    .await
                    .map_err(|err| err.to_string())?;
                let mut guard = self.pages.lock().await;
                guard.put(address.to_string(), fetched.clone());
                fetched
            }
        };

        let chunk = chunk_page(&page, offset, DEFAULT_PAGE_CHARACTERS);
        Ok(format_page_chunk(&chunk))
    }

    /// Runs newline-delimited JSON-RPC over arbitrary async reader/writer streams,
    /// processing incoming lines concurrently and waiting for all in-flight calls
    /// to complete after EOF.
    pub async fn serve_streams<R, W>(&self, reader: R, writer: W) -> std::io::Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let writer = Arc::new(Mutex::new(writer));
        let mut lines = reader.lines();
        let mut join_set = tokio::task::JoinSet::new();

        while let Some(line) = lines.next_line().await? {
            if line.trim().is_empty() {
                continue;
            }
            let server = self.clone();
            let writer = writer.clone();
            join_set.spawn(async move {
                if let Some(reply) = server.answer_line(line.as_bytes()).await
                    && let Ok(mut encoded) = serde_json::to_string(&reply)
                {
                    encoded.push('\n');
                    let mut out = writer.lock().await;
                    let _ = out.write_all(encoded.as_bytes()).await;
                    let _ = out.flush().await;
                }
            });
        }

        while join_set.join_next().await.is_some() {}
        Ok(())
    }

    pub fn http_router(self) -> Router {
        Router::new()
            .route("/mcp", any(handle_mcp_http))
            .fallback(handle_not_found)
            .with_state(self)
    }

    pub async fn serve_http(self, host: &str, port: u16) -> std::io::Result<()> {
        let listener = tokio::net::TcpListener::bind((host, port)).await?;
        let app = self.http_router();
        axum::serve(listener, app).await
    }
}

fn parse_number(value: Option<&Value>, default: i64) -> i64 {
    match value {
        Some(Value::Number(n)) => {
            if let Some(i) = n.as_i64() {
                i
            } else if let Some(f) = n.as_f64() {
                f as i64
            } else {
                default
            }
        }
        _ => default,
    }
}

fn is_allowed_origin(headers: &HeaderMap) -> bool {
    let Some(origin) = headers.get(ORIGIN) else {
        return true;
    };
    let Ok(origin_str) = origin.to_str() else {
        return false;
    };
    if origin_str.is_empty() {
        return true;
    }
    let Ok(parsed) = Url::parse(origin_str) else {
        return false;
    };
    matches!(
        parsed.host_str(),
        Some("localhost") | Some("127.0.0.1") | Some("[::1]") | Some("::1")
    )
}

async fn handle_not_found() -> StatusCode {
    StatusCode::NOT_FOUND
}

async fn handle_mcp_http(
    State(server): State<McpServer>,
    method: axum::http::Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if !is_allowed_origin(&headers) {
        return StatusCode::FORBIDDEN.into_response();
    }

    if method != axum::http::Method::POST {
        let mut resp = StatusCode::METHOD_NOT_ALLOWED.into_response();
        resp.headers_mut()
            .insert(ALLOW, HeaderValue::from_static("POST"));
        return resp;
    }

    if body.is_empty() || body.len() > MAX_HTTP_BODY {
        return StatusCode::BAD_REQUEST.into_response();
    }

    let Some(reply) = server.answer_line(&body).await else {
        return StatusCode::ACCEPTED.into_response();
    };

    let status = if reply.get("id").is_none_or(Value::is_null) {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };

    let encoded = serde_json::to_vec(&reply).unwrap_or_default();
    let mut resp = (status, encoded).into_response();
    resp.headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    resp
}
