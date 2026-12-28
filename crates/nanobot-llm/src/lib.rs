//! nanobot-llm: the LLM provider adapter seam.
//!
//! This crate owns the streaming vocabulary (`StreamChunk`, `BlockAssembler`),
//! the `LlmAdapter` trait, and the built-in adapter implementations
//! (rig-backed providers, Scripted). The agent loop and session layer depend
//! only on the `LlmAdapter` trait and `LlmRuntime` — never on concrete
//! provider types or on the provider library.
//!
//! ## Provider layer
//!
//! The wire details (SSE framing, tool-call deltas, usage chunks, finish
//! reasons, provider dialects) come from `rig-core`; [`RigAdapter`] maps its
//! request/stream types onto the harness vocabulary. `rig-core`'s reqwest
//! transport compiles for native and wasm alike, so the provider feature
//! keeps the dual-form build.
//!
//! ## Tokio discipline
//!
//! This crate has no tokio runtime entry. The async runtime is provided
//! by the host (desktop gpui / web `wasm_bindgen_futures::spawn_local`).
//! Only `futures-core` (the `Stream` trait) is used directly.
//!
//! Provenance: extracted from the harn design harness (see
//! `docs/nanobot-architecture.md` in rcad-pro).

pub mod adapter;
pub mod assembler;
pub mod catalog;
pub mod chunk;
pub mod cost;
pub mod error;
#[cfg(feature = "providers")]
pub mod rig;
pub mod retry;
pub mod runtime;
pub mod scripted;

pub use adapter::{
    InputModality, LlmAdapter, LlmRequest, Message, ReasoningBlock, Role, ToolCallRef,
    ToolDefinition, Usage,
};
pub use assembler::{AssembledToolCall, BlockAssembler, ResponseBlock};
pub use catalog::{DEFAULT_PROVIDER, ModelCatalog, ModelRoute};
pub use chunk::{StopReason, StreamChunk, ToolCallDelta};
pub use cost::{BudgetDecision, ModelAccount, Pricing, UsageAccount};
pub use error::LlmError;
#[cfg(feature = "providers")]
pub use rig::RigAdapter;
/// The pre-rig name of the OpenAI-compatible adapter; the provider layer is
/// now `rig-core`-backed, so this names the same type as [`RigAdapter`].
#[cfg(feature = "providers")]
pub type OpenAiCompatibleAdapter = RigAdapter;
pub use retry::{RetryOn, RetryPolicy};
pub use runtime::LlmRuntime;
pub use scripted::{ScriptedAdapter, ScriptedResponse};
