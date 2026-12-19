//! Programmable multi-protocol mock HTTP/SSE server with fault injection and cancellation hooks.
use crate::protocol::{
    MockResponseSpec, WireProtocol, build_chat_completion_json, build_embeddings_json,
    build_messages_json, build_rerank_json, build_responses_json, build_sse_chunks,
};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::State,
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
};
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, VecDeque},
    net::SocketAddr,
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll},
    time::Duration,
};
use tokio::sync::{Notify, mpsc};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum FaultKind {
    RateLimit429 {
        retry_after_secs: u64,
        message: String,
    },
    InternalError500 {
        message: String,
    },
    BadGateway502 {
        message: String,
    },
    ServiceUnavailable503 {
        message: String,
    },
    MidStreamDisconnect {
        chunks_before_drop: usize,
        chunk_delay_ms: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StepAction {
    Respond(MockResponseSpec),
    Fault(FaultKind),
}

#[derive(Debug, Clone, Default)]
pub struct ScenarioScript {
    steps: VecDeque<StepAction>,
}

impl ScenarioScript {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_response(mut self, spec: MockResponseSpec) -> Self {
        self.steps.push_back(StepAction::Respond(spec));
        self
    }

    pub fn push_fault(mut self, fault: FaultKind) -> Self {
        self.steps.push_back(StepAction::Fault(fault));
        self
    }

    pub fn from_steps(steps: Vec<StepAction>) -> Self {
        Self {
            steps: steps.into(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct MockServerConfig {
    pub default_model: String,
    pub default_response_text: String,
    pub embedding_dimensions: usize,
    pub required_bearer_token: Option<String>,
}

impl Default for MockServerConfig {
    fn default() -> Self {
        Self {
            default_model: "mock-model".to_string(),
            default_response_text: "Deterministic mock response.".to_string(),
            embedding_dimensions: 8,
            required_bearer_token: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecordedRequest {
    pub sequence: usize,
    pub path: String,
    pub headers: BTreeMap<String, String>,
    pub body: Value,
    pub stream: bool,
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelEvent {
    pub sequence: usize,
    pub path: String,
    pub model: Option<String>,
    pub chunks_sent_before_cancel: usize,
}

struct InnerState {
    config: MockServerConfig,
    script: Mutex<VecDeque<StepAction>>,
    requests: Mutex<Vec<RecordedRequest>>,
    cancellations: Mutex<Vec<CancelEvent>>,
    cancel_notify: Notify,
    counter: Mutex<usize>,
}

pub struct MockServer {
    addr: SocketAddr,
    state: Arc<InnerState>,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        self.task.abort();
    }
}

impl MockServer {
    pub async fn start(config: MockServerConfig, script: ScenarioScript) -> Result<Self, String> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|e| format!("mock_bind_failed: {e}"))?;
        let addr = listener
            .local_addr()
            .map_err(|e| format!("mock_addr_failed: {e}"))?;
        let state = Arc::new(InnerState {
            config,
            script: Mutex::new(script.steps),
            requests: Mutex::new(Vec::new()),
            cancellations: Mutex::new(Vec::new()),
            cancel_notify: Notify::new(),
            counter: Mutex::new(0),
        });
        let router = Router::new()
            .route("/v1/chat/completions", post(handle_chat))
            .route("/v1/responses", post(handle_responses))
            .route("/v1/messages", post(handle_messages))
            .route("/v1/embeddings", post(handle_embeddings))
            .route("/v1/rerank", post(handle_rerank))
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

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn enqueue(&self, action: StepAction) {
        if let Ok(mut guard) = self.state.script.lock() {
            guard.push_back(action);
        }
    }

    pub fn recorded_requests(&self) -> Vec<RecordedRequest> {
        self.state
            .requests
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub fn cancel_events(&self) -> Vec<CancelEvent> {
        self.state
            .cancellations
            .lock()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    pub async fn wait_for_cancel(&self, timeout: Duration) -> Option<CancelEvent> {
        if let Some(ev) = self.cancel_events().last().cloned() {
            return Some(ev);
        }
        let _ = tokio::time::timeout(timeout, self.state.cancel_notify.notified()).await;
        self.cancel_events().last().cloned()
    }
}

struct CancellableSseStream {
    rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
    completed: bool,
    chunks_emitted: usize,
    sequence: usize,
    path: String,
    model: Option<String>,
    state: Arc<InnerState>,
}

impl Stream for CancellableSseStream {
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(item)) => {
                if item.is_ok() {
                    self.chunks_emitted += 1;
                }
                Poll::Ready(Some(item))
            }
            Poll::Ready(None) => {
                self.completed = true;
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

impl Drop for CancellableSseStream {
    fn drop(&mut self) {
        if !self.completed {
            if let Ok(mut guard) = self.state.cancellations.lock() {
                guard.push(CancelEvent {
                    sequence: self.sequence,
                    path: self.path.clone(),
                    model: self.model.clone(),
                    chunks_sent_before_cancel: self.chunks_emitted,
                });
            }
            self.state.cancel_notify.notify_waiters();
        }
    }
}

fn headers_to_map(headers: &HeaderMap) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for (k, v) in headers {
        if let Ok(val) = v.to_str() {
            map.insert(k.as_str().to_ascii_lowercase(), val.to_string());
        }
    }
    map
}

fn check_auth(state: &InnerState, headers: &BTreeMap<String, String>) -> Result<(), Response> {
    if let Some(expected) = &state.config.required_bearer_token {
        let expected_auth = format!("Bearer {expected}");
        let ok = headers
            .get("authorization")
            .is_some_and(|v| v == &expected_auth)
            || headers.get("x-api-key").is_some_and(|v| v == expected);
        if !ok {
            return Err(json_error_response(
                StatusCode::UNAUTHORIZED,
                "invalid_api_key",
                "mock provider authentication failed",
                None,
            ));
        }
    }
    Ok(())
}

fn json_error_response(
    status: StatusCode,
    code: &str,
    message: &str,
    retry_after_secs: Option<u64>,
) -> Response {
    let body = json!({
        "error": {
            "type": code,
            "code": code,
            "message": message
        }
    });
    let mut response = (status, axum::Json(body)).into_response();
    if let Some(secs) = retry_after_secs {
        if let Ok(hv) = HeaderValue::from_str(&secs.to_string()) {
            response.headers_mut().insert("retry-after", hv);
        }
    }
    response
}

async fn handle_chat(
    State(state): State<Arc<InnerState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_generation(state, WireProtocol::ChatCompletions, headers, body).await
}

async fn handle_responses(
    State(state): State<Arc<InnerState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_generation(state, WireProtocol::ResponsesV1, headers, body).await
}

async fn handle_messages(
    State(state): State<Arc<InnerState>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    handle_generation(state, WireProtocol::AnthropicMessages, headers, body).await
}

async fn handle_generation(
    state: Arc<InnerState>,
    protocol: WireProtocol,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Response {
    let header_map = headers_to_map(&headers);
    if let Err(resp) = check_auth(&state, &header_map) {
        return resp;
    }
    let body: Value = match serde_json::from_slice(&raw_body) {
        Ok(v) => v,
        Err(_) => {
            return json_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "request body must be valid JSON",
                None,
            );
        }
    };
    let stream = body.get("stream").and_then(Value::as_bool).unwrap_or(false);
    let model = body.get("model").and_then(Value::as_str).map(str::to_owned);
    let seq = {
        let mut c = state.counter.lock().unwrap();
        let current = *c;
        *c += 1;
        current
    };
    let path = protocol.route_path().to_string();
    if let Ok(mut reqs) = state.requests.lock() {
        reqs.push(RecordedRequest {
            sequence: seq,
            path: path.clone(),
            headers: header_map,
            body: body.clone(),
            stream,
            model: model.clone(),
        });
    }

    let action = state
        .script
        .lock()
        .ok()
        .and_then(|mut q| q.pop_front())
        .unwrap_or_else(|| {
            let effective_model = model
                .clone()
                .unwrap_or_else(|| state.config.default_model.clone());
            StepAction::Respond(MockResponseSpec::text(
                effective_model,
                state.config.default_response_text.clone(),
            ))
        });

    match action {
        StepAction::Fault(FaultKind::RateLimit429 {
            retry_after_secs,
            message,
        }) => json_error_response(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit_exceeded",
            &message,
            Some(retry_after_secs),
        ),
        StepAction::Fault(FaultKind::InternalError500 { message }) => json_error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            &message,
            None,
        ),
        StepAction::Fault(FaultKind::BadGateway502 { message }) => {
            json_error_response(StatusCode::BAD_GATEWAY, "bad_gateway", &message, None)
        }
        StepAction::Fault(FaultKind::ServiceUnavailable503 { message }) => json_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
            &message,
            None,
        ),
        StepAction::Fault(FaultKind::MidStreamDisconnect {
            chunks_before_drop,
            chunk_delay_ms,
        }) => {
            let effective_model = model
                .clone()
                .unwrap_or_else(|| state.config.default_model.clone());
            let spec = MockResponseSpec::text(
                effective_model,
                "Partial stream output before upstream disconnect.",
            )
            .with_chunk_delay_ms(chunk_delay_ms);
            let id = format!("mock-{}-{seq}", protocol.as_str());
            let chunks = build_sse_chunks(protocol, &spec, &id);
            let (tx, rx) = mpsc::channel(16);
            tokio::spawn(async move {
                for chunk in chunks.into_iter().take(chunks_before_drop.max(1)) {
                    if chunk_delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(chunk_delay_ms)).await;
                    }
                    if tx.send(Ok(Bytes::from(chunk))).await.is_err() {
                        return;
                    }
                }
                let _ = tx
                    .send(Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "injected mid-stream disconnect",
                    )))
                    .await;
            });
            sse_response(rx, seq, path, model, state)
        }
        StepAction::Respond(mut spec) => {
            if spec.model.is_empty() {
                spec.model = model
                    .clone()
                    .unwrap_or_else(|| state.config.default_model.clone());
            }
            let id = format!("mock-{}-{seq}", protocol.as_str());
            if stream {
                let chunks = build_sse_chunks(protocol, &spec, &id);
                let delay = spec.chunk_delay_ms;
                let (tx, rx) = mpsc::channel(32);
                tokio::spawn(async move {
                    for chunk in chunks {
                        if delay > 0 {
                            tokio::time::sleep(Duration::from_millis(delay)).await;
                        }
                        if tx.send(Ok(Bytes::from(chunk))).await.is_err() {
                            return;
                        }
                    }
                });
                sse_response(rx, seq, path, model, state)
            } else {
                let payload = match protocol {
                    WireProtocol::ChatCompletions => build_chat_completion_json(&spec, &id),
                    WireProtocol::ResponsesV1 => build_responses_json(&spec, &id),
                    WireProtocol::AnthropicMessages => build_messages_json(&spec, &id),
                    WireProtocol::Embeddings | WireProtocol::Rerank => json!({}),
                };
                let mut resp = (StatusCode::OK, axum::Json(payload)).into_response();
                resp.headers_mut().insert(
                    "x-request-id",
                    HeaderValue::from_str(&format!("req-{seq}")).unwrap(),
                );
                resp
            }
        }
    }
}

fn sse_response(
    rx: mpsc::Receiver<Result<Bytes, std::io::Error>>,
    sequence: usize,
    path: String,
    model: Option<String>,
    state: Arc<InnerState>,
) -> Response {
    let stream = CancellableSseStream {
        rx,
        completed: false,
        chunks_emitted: 0,
        sequence,
        path,
        model,
        state,
    };
    let mut resp = Response::new(Body::from_stream(stream));
    *resp.status_mut() = StatusCode::OK;
    resp.headers_mut().insert(
        "content-type",
        HeaderValue::from_static("text/event-stream; charset=utf-8"),
    );
    resp.headers_mut()
        .insert("cache-control", HeaderValue::from_static("no-cache"));
    resp.headers_mut().insert(
        "x-request-id",
        HeaderValue::from_str(&format!("req-{sequence}")).unwrap(),
    );
    resp
}

async fn handle_embeddings(
    State(state): State<Arc<InnerState>>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Response {
    let header_map = headers_to_map(&headers);
    if let Err(resp) = check_auth(&state, &header_map) {
        return resp;
    }
    let body: Value = match serde_json::from_slice(&raw_body) {
        Ok(v) => v,
        Err(_) => {
            return json_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "invalid json",
                None,
            );
        }
    };
    let inputs: Vec<&str> = match &body["input"] {
        Value::String(s) => vec![s.as_str()],
        Value::Array(arr) => match arr
            .iter()
            .map(|v| v.as_str().ok_or(()))
            .collect::<Result<Vec<_>, _>>()
        {
            Ok(v) => v,
            Err(()) => {
                return json_error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_input",
                    "embedding input must be string or string array",
                    None,
                );
            }
        },
        _ => {
            return json_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_input",
                "embedding input missing",
                None,
            );
        }
    };
    let model = body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or(&state.config.default_model);
    match build_embeddings_json(&inputs, model, state.config.embedding_dimensions) {
        Ok(payload) => (StatusCode::OK, axum::Json(payload)).into_response(),
        Err(msg) => json_error_response(StatusCode::BAD_REQUEST, "invalid_input", &msg, None),
    }
}

async fn handle_rerank(
    State(state): State<Arc<InnerState>>,
    headers: HeaderMap,
    raw_body: Bytes,
) -> Response {
    let header_map = headers_to_map(&headers);
    if let Err(resp) = check_auth(&state, &header_map) {
        return resp;
    }
    let body: Value = match serde_json::from_slice(&raw_body) {
        Ok(v) => v,
        Err(_) => {
            return json_error_response(
                StatusCode::BAD_REQUEST,
                "invalid_json",
                "invalid json",
                None,
            );
        }
    };
    let Some(docs) = body["documents"].as_array() else {
        return json_error_response(
            StatusCode::BAD_REQUEST,
            "invalid_input",
            "rerank documents array required",
            None,
        );
    };
    match build_rerank_json(docs.len()) {
        Ok(payload) => (StatusCode::OK, axum::Json(payload)).into_response(),
        Err(msg) => json_error_response(StatusCode::BAD_REQUEST, "invalid_input", &msg, None),
    }
}
