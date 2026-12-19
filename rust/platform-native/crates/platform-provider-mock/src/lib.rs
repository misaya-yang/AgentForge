//! Shared multi-protocol mock LLM provider, fail-closed secret scrubber,
//! and HTTP/SSE cassette recorder & offline replayer.
pub mod cassette;
pub mod protocol;
pub mod scrub;
pub mod server;

pub use cassette::{
    CASSETTE_SCHEMA, Cassette, CassetteEntry, CassetteRecorder, CassetteReplayer, CassetteSseChunk,
    RecordConfig,
};
pub use protocol::{
    MockResponseSpec, ToolCallSpec, UsageSpec, WireProtocol, build_chat_completion_json,
    build_embeddings_json, build_messages_json, build_rerank_json, build_responses_json,
    build_sse_chunks,
};
pub use scrub::{RedactionError, ScrubConfig, scrub_cassette, verify_clean_cassette};
pub use server::{
    CancelEvent, FaultKind, MockServer, MockServerConfig, RecordedRequest, ScenarioScript,
    StepAction,
};
