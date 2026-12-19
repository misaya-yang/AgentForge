//! Sanitized HTTP/SSE cassette recorder proxy and deterministic offline replayer.
use crate::scrub::{ScrubConfig, scrub_cassette, verify_clean_cassette};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{OriginalUri, State},
    http::{HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::Path,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::sync::mpsc;

pub const CASSETTE_SCHEMA: &str = "agentforge-provider-cassette/v1";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Cassette {
    pub schema: String,
    pub schema_version: u32,
    pub provider_id: String,
    pub model_id: String,
    pub wire_protocol: String,
    pub recorded_at: String,
    pub entries: Vec<CassetteEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CassetteEntry {
    pub sequence: usize,
    pub request: CassetteRequest,
    pub response: CassetteResponse,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CassetteRequest {
    pub method: String,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CassetteSseChunk {
    pub offset_ms: u64,
    pub data: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CassetteResponse {
    pub status: u16,
    pub headers: BTreeMap<String, String>,
    pub is_sse: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub json_body: Option<Value>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sse_chunks: Vec<CassetteSseChunk>,
}

impl Cassette {
    pub fn new(
        provider_id: impl Into<String>,
        model_id: impl Into<String>,
        wire_protocol: impl Into<String>,
    ) -> Self {
        Self {
            schema: CASSETTE_SCHEMA.to_string(),
            schema_version: 1,
            provider_id: provider_id.into(),
            model_id: model_id.into(),
            wire_protocol: wire_protocol.into(),
            recorded_at: chrono::Utc::now().to_rfc3339(),
            entries: Vec::new(),
        }
    }

    pub fn save_sanitized(&self, path: &Path, config: &ScrubConfig) -> Result<Cassette, String> {
        let clean = scrub_cassette(self, config).map_err(|e| e.to_string())?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("cassette_mkdir_failed: {e}"))?;
        }
        let serialized = serde_json::to_string_pretty(&clean)
            .map_err(|e| format!("cassette_serialize_failed: {e}"))?;
        std::fs::write(path, format!("{serialized}\n"))
            .map_err(|e| format!("cassette_write_failed: {e}"))?;
        Ok(clean)
    }

    pub fn load_verified(path: &Path, config: &ScrubConfig) -> Result<Self, String> {
        let raw =
            std::fs::read_to_string(path).map_err(|e| format!("cassette_read_failed: {e}"))?;
        let cassette: Self =
            serde_json::from_str(&raw).map_err(|e| format!("cassette_parse_failed: {e}"))?;
        if cassette.schema != CASSETTE_SCHEMA || cassette.schema_version != 1 {
            return Err("cassette_schema_unsupported".into());
        }
        verify_clean_cassette(&cassette, config).map_err(|e| e.to_string())?;
        Ok(cassette)
    }
}

#[derive(Debug, Clone)]
pub struct RecordConfig {
    pub upstream_base_url: String,
    pub provider_id: String,
    pub model_id: String,
    pub wire_protocol: String,
    pub scrub: ScrubConfig,
}

struct RecorderState {
    config: RecordConfig,
    client: reqwest::Client,
    entries: Mutex<Vec<CassetteEntry>>,
}

pub struct CassetteRecorder {
    addr: SocketAddr,
    state: Arc<RecorderState>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for CassetteRecorder {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        self.task.abort();
    }
}

impl CassetteRecorder {
    pub async fn start(config: RecordConfig) -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .no_proxy()
            .build()
            .map_err(|e| format!("recorder_client_failed: {e}"))?;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("recorder_bind_failed: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("recorder_addr_failed: {e}"))?;
        let state = Arc::new(RecorderState {
            config,
            client,
            entries: Mutex::new(Vec::new()),
        });
        let router = Router::new()
            .route("/v1/chat/completions", post(record_proxy_handler))
            .route("/v1/responses", post(record_proxy_handler))
            .route("/v1/messages", post(record_proxy_handler))
            .route("/v1/embeddings", post(record_proxy_handler))
            .route("/v1/rerank", post(record_proxy_handler))
            .with_state(state.clone());

        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await;
        });

        Ok(Self {
            addr,
            state,
            shutdown: Some(tx),
            task,
        })
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn snapshot_raw(&self) -> Cassette {
        let mut cassette = Cassette::new(
            self.state.config.provider_id.clone(),
            self.state.config.model_id.clone(),
            self.state.config.wire_protocol.clone(),
        );
        if let Ok(entries) = self.state.entries.lock() {
            cassette.entries = entries.clone();
        }
        cassette
    }

    pub fn save_sanitized(&self, path: &Path) -> Result<Cassette, String> {
        self.snapshot_raw()
            .save_sanitized(path, &self.state.config.scrub)
    }
}

async fn record_proxy_handler(
    State(state): State<Arc<RecorderState>>,
    OriginalUri(uri): OriginalUri,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Response {
    let path = uri.path().to_string();
    let req_headers: BTreeMap<String, String> = headers
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|val| (k.as_str().to_ascii_lowercase(), val.to_string()))
        })
        .collect();
    let req_json: Value = serde_json::from_slice(&raw_body).unwrap_or_else(|_| json!({}));

    let upstream_url = format!(
        "{}{}",
        state.config.upstream_base_url.trim_end_matches('/'),
        path
    );
    let mut builder = state.client.post(&upstream_url).body(raw_body.to_vec());
    for (k, v) in &req_headers {
        if !matches!(k.as_str(), "host" | "content-length" | "transfer-encoding") {
            builder = builder.header(k.as_str(), v.as_str());
        }
    }

    let upstream_resp = match builder.send().await {
        Ok(r) => r,
        Err(err) => {
            return (
                StatusCode::BAD_GATEWAY,
                axum::Json(json!({"error": {"message": format!("upstream_proxy_failed: {err}")}})),
            )
                .into_response();
        }
    };

    let status = upstream_resp.status();
    let resp_headers: BTreeMap<String, String> = upstream_resp
        .headers()
        .iter()
        .filter_map(|(k, v)| {
            v.to_str()
                .ok()
                .map(|val| (k.as_str().to_ascii_lowercase(), val.to_string()))
        })
        .collect();
    let is_sse = resp_headers
        .get("content-type")
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("text/event-stream"));

    if is_sse {
        let start = Instant::now();
        let entry_idx = {
            let mut guard = state.entries.lock().unwrap();
            let seq = guard.len();
            guard.push(CassetteEntry {
                sequence: seq,
                request: CassetteRequest {
                    method: "POST".to_string(),
                    path: path.clone(),
                    headers: req_headers.clone(),
                    body: req_json.clone(),
                },
                response: CassetteResponse {
                    status: status.as_u16(),
                    headers: resp_headers.clone(),
                    is_sse: true,
                    json_body: None,
                    sse_chunks: Vec::new(),
                },
            });
            seq
        };
        let mut chunks_recorded = Vec::new();
        let mut raw_stream = upstream_resp.bytes_stream();
        let mut sse_buffer = String::new();
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);

        let state_clone = state.clone();
        tokio::spawn(async move {
            loop {
                let next_item = tokio::select! {
                    biased;
                    _ = tx.closed() => None,
                    item = raw_stream.next() => item,
                };
                let Some(item) = next_item else {
                    break;
                };
                match item {
                    Ok(chunk_bytes) => {
                        let text = String::from_utf8_lossy(&chunk_bytes).into_owned();
                        sse_buffer.push_str(&text);
                        while let Some(idx) = sse_buffer.find("\n\n") {
                            let frame = sse_buffer[..idx + 2].to_string();
                            sse_buffer.drain(..idx + 2);
                            chunks_recorded.push(CassetteSseChunk {
                                offset_ms: start.elapsed().as_millis() as u64,
                                data: frame,
                            });
                        }
                        if tx.send(Ok(chunk_bytes)).await.is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx
                            .send(Err(std::io::Error::new(
                                std::io::ErrorKind::BrokenPipe,
                                err.to_string(),
                            )))
                            .await;
                        break;
                    }
                }
            }
            if !sse_buffer.is_empty() {
                chunks_recorded.push(CassetteSseChunk {
                    offset_ms: start.elapsed().as_millis() as u64,
                    data: sse_buffer,
                });
            }
            if let Ok(mut guard) = state_clone.entries.lock() {
                if let Some(slot) = guard.get_mut(entry_idx) {
                    slot.response.sse_chunks = chunks_recorded;
                }
            }
        });

        let stream = futures_util::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        });
        let mut out = Response::new(Body::from_stream(stream));
        *out.status_mut() = status;
        copy_response_headers(&resp_headers, out.headers_mut());
        out
    } else {
        let body_bytes = upstream_resp.bytes().await.unwrap_or_default();
        let json_body = serde_json::from_slice::<Value>(&body_bytes).ok();
        if let Ok(mut guard) = state.entries.lock() {
            let seq = guard.len();
            guard.push(CassetteEntry {
                sequence: seq,
                request: CassetteRequest {
                    method: "POST".to_string(),
                    path,
                    headers: req_headers,
                    body: req_json,
                },
                response: CassetteResponse {
                    status: status.as_u16(),
                    headers: resp_headers.clone(),
                    is_sse: false,
                    json_body,
                    sse_chunks: Vec::new(),
                },
            });
        }
        let mut out = Response::new(Body::from(body_bytes));
        *out.status_mut() = status;
        copy_response_headers(&resp_headers, out.headers_mut());
        out
    }
}

fn copy_response_headers(src: &BTreeMap<String, String>, dst: &mut HeaderMap) {
    for (k, v) in src {
        if matches!(
            k.as_str(),
            "transfer-encoding" | "content-length" | "connection"
        ) {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(v),
        ) {
            dst.insert(name, val);
        }
    }
}

struct ReplayerState {
    entries: Mutex<Vec<CassetteEntry>>,
    cursor: Mutex<usize>,
    respect_timing: bool,
}

pub struct CassetteReplayer {
    addr: SocketAddr,
    state: Arc<ReplayerState>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for CassetteReplayer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        self.task.abort();
    }
}

impl CassetteReplayer {
    pub async fn start(cassette: Cassette, respect_timing: bool) -> Result<Self, String> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("replayer_bind_failed: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("replayer_addr_failed: {e}"))?;
        let state = Arc::new(ReplayerState {
            entries: Mutex::new(cassette.entries),
            cursor: Mutex::new(0),
            respect_timing,
        });
        let router = Router::new()
            .route("/v1/chat/completions", post(replay_handler))
            .route("/v1/responses", post(replay_handler))
            .route("/v1/messages", post(replay_handler))
            .route("/v1/embeddings", post(replay_handler))
            .route("/v1/rerank", post(replay_handler))
            .with_state(state.clone());

        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async {
                    let _ = rx.await;
                })
                .await;
        });

        Ok(Self {
            addr,
            state,
            shutdown: Some(tx),
            task,
        })
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn replayed_count(&self) -> usize {
        self.state.cursor.lock().map(|c| *c).unwrap_or(0)
    }
}

async fn replay_handler(
    State(state): State<Arc<ReplayerState>>,
    OriginalUri(uri): OriginalUri,
) -> Response {
    let path = uri.path();
    let entry = {
        let mut cursor = state.cursor.lock().unwrap();
        let entries = state.entries.lock().unwrap();
        let idx = *cursor;
        if idx >= entries.len() {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({"error": {"code": "cassette_exhausted", "message": "no remaining cassette entries"}})),
            )
                .into_response();
        }
        let item = entries[idx].clone();
        *cursor += 1;
        item
    };

    if entry.request.path != path {
        return (
            StatusCode::CONFLICT,
            axum::Json(json!({
                "error": {
                    "code": "cassette_route_mismatch",
                    "message": format!("expected path '{}', got '{}'", entry.request.path, path)
                }
            })),
        )
            .into_response();
    }

    let status = StatusCode::from_u16(entry.response.status).unwrap_or(StatusCode::OK);
    if entry.response.is_sse {
        let chunks = entry.response.sse_chunks;
        let respect_timing = state.respect_timing;
        let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(32);
        tokio::spawn(async move {
            let mut prev_ms = 0u64;
            for chunk in chunks {
                if respect_timing && chunk.offset_ms > prev_ms {
                    let delta = (chunk.offset_ms - prev_ms).min(250);
                    tokio::time::sleep(Duration::from_millis(delta)).await;
                }
                prev_ms = chunk.offset_ms;
                if tx.send(Ok(Bytes::from(chunk.data))).await.is_err() {
                    return;
                }
            }
        });
        let stream = futures_util::stream::unfold(rx, |mut rx| async {
            rx.recv().await.map(|item| (item, rx))
        });
        let mut out = Response::new(Body::from_stream(stream));
        *out.status_mut() = status;
        copy_response_headers(&entry.response.headers, out.headers_mut());
        if !out.headers().contains_key("content-type") {
            out.headers_mut().insert(
                "content-type",
                HeaderValue::from_static("text/event-stream; charset=utf-8"),
            );
        }
        out
    } else {
        let payload = entry.response.json_body.unwrap_or_else(|| json!({}));
        let mut out = (status, axum::Json(payload)).into_response();
        copy_response_headers(&entry.response.headers, out.headers_mut());
        out
    }
}
