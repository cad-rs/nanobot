//! Rig-backed provider adapter: the HTTP/provider layer lives behind the
//! [`LlmAdapter`] seam.
//!
//! `rig-core` owns every wire detail (SSE framing, tool-call deltas, usage
//! chunks, finish reasons, retries classification, provider dialects); this
//! module only translates in both directions:
//!
//! - [`LlmRequest`] / [`Message`] / [`ToolDefinition`] -> `rig` completion
//!   types;
//! - `rig` completion stream events -> [`StreamChunk`] (`BlockAssembler`
//!   consumes those).
//!
//! Providers are built from the product's `kind` string:
//!
//! - `openai-compatible` (OpenAI, DeepSeek, Ollama, vLLM, ... on the
//!   chat-completions wire);
//! - `anthropic` (Anthropic Messages).
//!
//! Nothing above this module (the agent loop, the session, the runtime) sees
//! a `rig` type: the seam stays [`LlmAdapter`].

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use rig_core::completion::{
    CompletionRequest, CompletionResponse, FinishReason, ToolDefinition as RigToolDefinition,
    Usage as RigUsage,
};
use rig_core::error::{ErrorKind, ErrorReport, ProviderError};
use rig_core::message::{
    AssistantContent, AssistantMessage, CallId, DocumentSourceKind, Image, Message as RigMessage,
    Native as RigNative, Reasoning as RigReasoning, ToolCall as RigToolCall, ToolFunction,
    ToolName, ToolResult, ToolResultContent, UserContent,
};
use rig_core::providers::anthropic::{Anthropic, AnthropicConfig};
use rig_core::providers::openai::wire::DEEPSEEK;
use rig_core::providers::openai::{OpenAI, OpenAIConfig, Route};
use rig_core::streaming::{
    CompletionStream, Item, Part, PartKind, Relayed, StreamEvent, StreamEvents,
};

use crate::adapter::{
    AdapterStream, LlmAdapter, LlmRequest, Message, ReasoningBlock, Role, ToolDefinition, Usage,
};
use crate::chunk::{StopReason, StreamChunk, ToolCallDelta};
use crate::error::LlmError;
use crate::retry::{RetryOn, RetryPolicy};

/// The provider wire this adapter speaks for one endpoint.
enum Provider {
    /// An OpenAI-compatible chat-completions endpoint.
    ///
    /// Two wires share the same endpoint: DeepSeek models need the DeepSeek
    /// dialect so thinking-mode `reasoning_content` is replayed on every
    /// assistant message, even when a gateway or local proxy hides the
    /// vendor host from the base URL.
    OpenAiCompatible {
        generic: Box<OpenAI>,
        deepseek: Box<OpenAI>,
    },
    /// An Anthropic Messages endpoint.
    Anthropic(Box<Anthropic>),
}

/// Model ids that speak DeepSeek's chat wire (and its thinking-mode replay
/// rule), including vendor-prefixed gateway spellings.
fn is_deepseek_model(model: &str) -> bool {
    let name = model.rsplit('/').next().unwrap_or(model).to_ascii_lowercase();
    name == "deepseek" || name.starts_with("deepseek-") || name.starts_with("deepseek_")
}

impl Provider {
    /// Open a streaming completion for `model` — a model id on the wire, not
    /// an adapter key.
    fn stream(
        &self,
        model: &str,
        request: CompletionRequest,
        timeout: Option<Duration>,
    ) -> Result<CompletionStream, Box<ProviderError>> {
        fn with_timeout<W: rig_core::wire::Wire, T: rig_core::driver::Transport<W>>(
            model: rig_core::driver::Model<W, T>,
            timeout: Option<Duration>,
        ) -> rig_core::driver::Model<W, T> {
            match timeout {
                Some(timeout) => model.with_idle_timeout(Some(timeout)),
                None => model,
            }
        }
        match self {
            Self::OpenAiCompatible { generic, deepseek } => {
                let client = if is_deepseek_model(model) { deepseek } else { generic };
                with_timeout(client.completion(model), timeout)
                    .stream(request)
                    .map_err(Box::new)
            }
            Self::Anthropic(client) => with_timeout(client.completion(model), timeout)
                .stream(request)
                .map_err(Box::new),
        }
    }
}

/// A provider adapter backed by `rig-core`.
///
/// One adapter serves one endpoint (the runtime keys it under a provider
/// name); the wire model is named per request, so model aliases and the
/// user's model profiles keep routing through the same adapter.
pub struct RigAdapter {
    provider: Provider,
    retry: RetryPolicy,
    /// Sleeps for a retry backoff. Injected because the kernel carries no
    /// timer: the default blocks the current thread, which is right for a CLI
    /// and a test and wrong for a UI host.
    sleep: Arc<dyn Fn(Duration) + Send + Sync>,
    /// Provider-specific request-body fields sent on every request, verbatim
    /// (rig's `additional_params`, which the wire merges over the mapped
    /// options). Opt-in; the adapter does not read or validate the fields.
    extra_body: Option<serde_json::Value>,
}

/// The default backoff sleep.
///
/// Blocks the current thread. A host that drives the loop on its own executor
/// injects a real timer with [`RigAdapter::with_sleep`].
fn blocking_sleep(duration: Duration) {
    #[cfg(not(target_family = "wasm"))]
    std::thread::sleep(duration);
    #[cfg(target_family = "wasm")]
    let _ = duration;
}

impl RigAdapter {
    /// Provider kind: any OpenAI-compatible chat-completions endpoint
    /// (OpenAI, DeepSeek, Ollama, vLLM, ...).
    pub const OPENAI_COMPATIBLE: &'static str = "openai-compatible";
    /// Provider kind: Anthropic Messages.
    pub const ANTHROPIC: &'static str = "anthropic";

    /// Build an adapter for `kind` at `base_url`.
    ///
    /// Returns `None` for a kind that is not built in, so the caller can
    /// report it in the assembly notes rather than guess a wire.
    pub fn for_kind(
        kind: &str,
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Option<Self> {
        match kind {
            Self::OPENAI_COMPATIBLE => Some(Self::openai_compatible(base_url, api_key)),
            Self::ANTHROPIC => Some(Self::anthropic(base_url, api_key)),
            _ => None,
        }
    }

    /// An OpenAI-compatible chat-completions adapter at `base_url`.
    ///
    /// `base_url` is the API root including the version segment (e.g.
    /// `https://api.openai.com/v1`); the chat wire appends
    /// `/chat/completions`. Retries are off by default; [`Self::with_retry`]
    /// opts in.
    pub fn openai_compatible(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        let base_url = base_url.into();
        let api_key = api_key.into();
        let generic = OpenAIConfig::new(api_key.clone())
            .with_base_url(base_url.clone())
            .with_route(Route::Chat)
            .client();
        // DeepSeek thinking models reject a history whose assistant turns lost
        // `reasoning_content`. rig only infers that field from a deepseek.com
        // host or catalog facts, so a local proxy / gateway on a generic host
        // must select the DeepSeek dialect explicitly by model name.
        let deepseek = OpenAIConfig::with_key(&DEEPSEEK, api_key)
            .with_base_url(base_url)
            .with_route(Route::Chat)
            .client();
        Self::from_provider(Provider::OpenAiCompatible {
            generic: Box::new(generic),
            deepseek: Box::new(deepseek),
        })
    }

    /// The OpenAI-compatible adapter — the constructor the product wiring
    /// used before the provider layer moved to `rig`.
    pub fn new(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        Self::openai_compatible(base_url, api_key)
    }

    /// An Anthropic Messages adapter. An empty `base_url` keeps Anthropic's
    /// default endpoint.
    pub fn anthropic(base_url: impl Into<String>, api_key: impl Into<String>) -> Self {
        let base_url = base_url.into();
        let config = AnthropicConfig::new(api_key);
        let config = if base_url.trim().is_empty() {
            config
        } else {
            config.with_base_url(base_url)
        };
        Self::from_provider(Provider::Anthropic(Box::new(config.client())))
    }

    fn from_provider(provider: Provider) -> Self {
        Self {
            provider,
            retry: RetryPolicy::default(),
            sleep: Arc::new(blocking_sleep),
            extra_body: None,
        }
    }

    /// Set the retry policy.
    ///
    /// The policy's `timeout` bounds each attempt as rig's stream idle
    /// timeout (send to first frame, and frame to frame); the retry count and
    /// backoff chain bound the attempts.
    pub fn with_retry(mut self, retry: RetryPolicy) -> Self {
        self.retry = retry;
        self
    }

    /// Inject the backoff timer.
    pub fn with_sleep(mut self, sleep: Arc<dyn Fn(Duration) + Send + Sync>) -> Self {
        self.sleep = sleep;
        self
    }

    /// Send provider-specific request-body fields verbatim on every request
    /// (e.g. `{"reasoning_effort": "low"}` for a model that reads it).
    ///
    /// The fields ride rig's `additional_params`, which the wire merges over
    /// the options the adapter mapped; the adapter passes them through
    /// without reading them, so a host that wants a provider knob turns it on
    /// explicitly and the framework stays free of provider opinions.
    pub fn with_extra_body(mut self, extra: serde_json::Value) -> Self {
        self.extra_body = Some(extra);
        self
    }
}

/// Merge `extra` (a JSON object of provider-specific fields) into a rig
/// request's `additional_params`. Non-object values are ignored; an existing
/// object keeps its keys, with the same key replaced by `extra`'s.
fn merge_extra_body(
    mut request: CompletionRequest,
    extra: &Option<serde_json::Value>,
) -> CompletionRequest {
    let Some(serde_json::Value::Object(extra)) = extra else {
        return request;
    };
    if extra.is_empty() {
        return request;
    }
    let mut merged = match request.additional_params.take() {
        Some(serde_json::Value::Object(existing)) => existing,
        _ => serde_json::Map::new(),
    };
    for (key, value) in extra {
        merged.insert(key.clone(), value.clone());
    }
    request.additional_params = Some(serde_json::Value::Object(merged));
    request
}

impl LlmAdapter for RigAdapter {
    fn stream<'a>(&'a self, request: LlmRequest) -> AdapterStream<'a> {
        let model = request.model.clone();
        let (rig_request, tool_names) = match to_completion_request(request) {
            Ok((rig_request, tool_names)) => {
                (merge_extra_body(rig_request, &self.extra_body), tool_names)
            }
            Err(error) => return Box::pin(futures_util::stream::once(async move { Err(error) })),
        };
        let state = RigStream {
            provider: &self.provider,
            model,
            request: rig_request,
            tool_names,
            retry: self.retry.clone(),
            sleep: Arc::clone(&self.sleep),
            relay: None,
            pending: VecDeque::new(),
            args_seen: HashSet::new(),
            attempt: 0,
            emitted: false,
            done: false,
        };
        Box::pin(futures_util::stream::unfold(
            state,
            |mut state| async move {
                let chunk = state.next_chunk().await?;
                Some((chunk, state))
            },
        ))
    }
}

/// The per-request stream state: one rig relay, the retry counter and the
/// chunks waiting to be drained (`Done` carries both usage and stop reason).
struct RigStream<'a> {
    provider: &'a Provider,
    model: String,
    request: CompletionRequest,
    /// Canonical <-> provider-safe tool names for this request.
    tool_names: ToolNames,
    retry: RetryPolicy,
    sleep: Arc<dyn Fn(Duration) + Send + Sync>,
    relay: Option<StreamEvents>,
    pending: VecDeque<Result<StreamChunk, LlmError>>,
    /// Tool-call parts whose argument fragments already went out; `End` then
    /// names the call (id/name) without repeating the arguments.
    args_seen: HashSet<usize>,
    /// Failures seen so far (0 on the first attempt).
    attempt: u32,
    /// Whether any content chunk reached the consumer. A failure after that
    /// is not retried: the consumer has already seen part of the answer.
    emitted: bool,
    done: bool,
}

impl RigStream<'_> {
    async fn next_chunk(&mut self) -> Option<Result<StreamChunk, LlmError>> {
        loop {
            if let Some(chunk) = self.pending.pop_front() {
                if matches!(&chunk, Ok(StreamChunk::Text(_) | StreamChunk::ToolCall(_))) {
                    self.emitted = true;
                }
                return Some(chunk);
            }
            if self.done {
                return None;
            }
            if self.relay.is_none() {
                let relay = match self.provider.stream(
                    &self.model,
                    self.request.clone(),
                    self.retry.timeout,
                ) {
                    Ok(stream) => stream.into_relay(),
                    Err(error) => {
                        let report = error.report();
                        if self.retry_allowed(&report) {
                            self.back_off();
                            continue;
                        }
                        self.done = true;
                        return Some(Err(map_provider_error(&error)));
                    }
                };
                self.relay = Some(relay);
            }

            let next = match self.relay.as_mut() {
                Some(relay) => relay.next().await,
                None => None,
            };
            match next {
                None => {
                    self.done = true;
                    return None;
                }
                Some(Ok(Relayed::Origin(_))) | Some(Ok(Relayed::Usage(_))) => {}
                Some(Ok(Relayed::Item(Item::Unknown(_)))) => {}
                Some(Ok(Relayed::Done(response))) => {
                    self.relay = None;
                    self.done = true;
                    self.args_seen.clear();
                    push_response_chunks(&mut self.pending, &response);
                }
                Some(Ok(Relayed::Item(Item::Event(event)))) => {
                    if let Some(chunk) = map_event(event, &mut self.args_seen, &self.tool_names) {
                        if matches!(chunk, StreamChunk::Text(_) | StreamChunk::ToolCall(_)) {
                            self.emitted = true;
                        }
                        return Some(Ok(chunk));
                    }
                }
                Some(Err(report)) => {
                    if self.retry_allowed(&report) {
                        self.relay = None;
                        self.back_off();
                        continue;
                    }
                    self.done = true;
                    return Some(Err(map_report(&report)));
                }
            }
        }
    }

    /// Whether a failure is transient and within the retry budget.
    fn retry_allowed(&self, report: &ErrorReport) -> bool {
        if self.emitted
            || self.retry.on == RetryOn::Nothing
            || !self.retry.should_retry(self.attempt)
        {
            return false;
        }
        report.retryable
            || report
                .http_status
                .is_some_and(|status| self.retry.is_transient_status(status))
    }

    /// Sleep for the next backoff and count the failure.
    fn back_off(&mut self) {
        let delay = self.retry.delay_for(self.attempt + 1);
        (self.sleep)(delay);
        self.attempt += 1;
    }
}

/// Queue the final chunks a completed response contributes: its token
/// accounting (when reported) and its stop reason.
fn push_response_chunks(
    pending: &mut VecDeque<Result<StreamChunk, LlmError>>,
    response: &CompletionResponse,
) {
    for block in &response.choice {
        if let AssistantContent::Reasoning(reasoning) = block {
            pending.push_back(Ok(StreamChunk::Reasoning(ReasoningBlock {
                text: reasoning.text.clone(),
                redacted: reasoning.redacted,
                native: reasoning
                    .native
                    .as_ref()
                    .and_then(|native| serde_json::to_value(native).ok()),
            })));
        }
    }
    let usage = response.usage;
    if usage.input_tokens.is_some() || usage.output_tokens.is_some() || usage.total_tokens.is_some()
    {
        pending.push_back(Ok(StreamChunk::Usage(to_usage(usage))));
    }
    if let Some(reason) = response.finish_reason() {
        pending.push_back(Ok(StreamChunk::Stop(stop_reason(reason))));
    }
}

/// Convert a rig stream event into the chunk vocabulary the assembler reads.
///
/// Reasoning fragments are not emitted here: the completed provider blocks
/// (with their opaque native item) arrive with the final response and are
/// queued by [`push_response_chunks`]. Tool names coming back from the
/// provider are mapped from their wire alias to the canonical harness name.
fn map_event(
    event: StreamEvent,
    args_seen: &mut HashSet<usize>,
    tool_names: &ToolNames,
) -> Option<StreamChunk> {
    let index = |part: Part| u32::try_from(part.index()).unwrap_or(u32::MAX);
    match event {
        StreamEvent::Start { part, kind, name } => {
            if kind != PartKind::ToolCall {
                return None;
            }
            args_seen.remove(&part.index());
            Some(StreamChunk::ToolCall(ToolCallDelta {
                index: index(part),
                id: None,
                name: name.map(|name| tool_names.canonical(name.as_str())),
                arguments_fragment: String::new(),
            }))
        }
        StreamEvent::Text { text, .. } => Some(StreamChunk::Text(text)),
        StreamEvent::Reasoning { .. } => None,
        StreamEvent::Arguments { part, json } => {
            args_seen.insert(part.index());
            Some(StreamChunk::ToolCall(ToolCallDelta {
                index: index(part),
                id: None,
                name: None,
                arguments_fragment: json,
            }))
        }
        StreamEvent::End { part, content } => match content {
            AssistantContent::ToolCall(call) => {
                let arguments_fragment = if args_seen.remove(&part.index()) {
                    String::new()
                } else {
                    call.function.raw_arguments()
                };
                Some(StreamChunk::ToolCall(ToolCallDelta {
                    index: index(part),
                    id: Some(call.id.to_string()),
                    name: Some(tool_names.canonical(call.function.name.as_str())),
                    arguments_fragment,
                }))
            }
            _ => None,
        },
    }
}

fn to_usage(usage: RigUsage) -> Usage {
    let prompt = usage.input_tokens.unwrap_or(0);
    let completion = usage.output_tokens.unwrap_or(0);
    let total = usage
        .total_tokens
        .unwrap_or_else(|| prompt.saturating_add(completion));
    Usage {
        prompt_tokens: u32::try_from(prompt).unwrap_or(u32::MAX),
        completion_tokens: u32::try_from(completion).unwrap_or(u32::MAX),
        total_tokens: u32::try_from(total).unwrap_or(u32::MAX),
    }
}

fn stop_reason(reason: FinishReason) -> StopReason {
    match reason {
        FinishReason::Stop => StopReason::Stop,
        FinishReason::Length => StopReason::Length,
        FinishReason::ToolCalls => StopReason::ToolUse,
        FinishReason::ContentFilter => StopReason::ContentFilter,
        _ => StopReason::Other,
    }
}

fn tool_name(name: &str) -> ToolName {
    let name = if name.is_empty() { "tool" } else { name };
    ToolName::new(name).expect("a non-empty tool name")
}

/// The longest provider-safe tool name (OpenAI and Anthropic both cap names).
const PROVIDER_TOOL_NAME_MAX: usize = 64;

/// Rewrite a canonical tool name into the character set provider APIs accept
/// (`^[a-zA-Z0-9_-]+$`). Dots are the common offender: a product's `record.read`
/// becomes `record_read` on the wire.
fn sanitize_tool_name(name: &str) -> String {
    let mut out: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() {
        out.push_str("tool");
    }
    if out.len() > PROVIDER_TOOL_NAME_MAX {
        out.truncate(PROVIDER_TOOL_NAME_MAX);
    }
    out
}

/// Canonical harness tool names <-> provider wire names for one request.
///
/// The harness speaks dotted names (`record.read`); several providers
/// reject anything outside `[A-Za-z0-9_-]` for the whole request. Aliases are
/// assigned deterministically per request and mapped back on every tool call
/// the provider streams, so the harness only ever sees its own names.
#[derive(Debug, Clone, Default)]
struct ToolNames {
    by_canonical: HashMap<String, String>,
    by_wire: HashMap<String, String>,
}

impl ToolNames {
    /// Build the alias table from the request's tools and history calls.
    fn for_request(tools: &[ToolDefinition], messages: &[Message]) -> Self {
        let mut names = Self::default();
        let mut taken: HashSet<String> = HashSet::new();
        for tool in tools {
            names.insert(&tool.name, &mut taken);
        }
        for message in messages {
            for call in &message.tool_calls {
                names.insert(&call.name, &mut taken);
            }
        }
        names
    }

    fn insert(&mut self, canonical: &str, taken: &mut HashSet<String>) {
        if self.by_canonical.contains_key(canonical) {
            return;
        }
        let base = sanitize_tool_name(canonical);
        let mut wire = base.clone();
        let mut suffix = 2u32;
        while taken.contains(&wire) {
            let tail = format!("_{suffix}");
            let keep = PROVIDER_TOOL_NAME_MAX.saturating_sub(tail.len());
            let mut stem = base.clone();
            stem.truncate(keep);
            wire = format!("{stem}{tail}");
            suffix += 1;
        }
        taken.insert(wire.clone());
        self.by_wire.insert(wire.clone(), canonical.to_string());
        self.by_canonical.insert(canonical.to_string(), wire);
    }

    /// The provider-facing spelling of a canonical harness tool name.
    fn wire(&self, canonical: &str) -> String {
        self.by_canonical
            .get(canonical)
            .cloned()
            .unwrap_or_else(|| sanitize_tool_name(canonical))
    }

    /// The canonical harness spelling of a provider-facing tool name.
    fn canonical(&self, wire: &str) -> String {
        self.by_wire
            .get(wire)
            .cloned()
            .unwrap_or_else(|| wire.to_string())
    }
}

/// Rebuild a rig reasoning block from the harness one, restoring the
/// provider's opaque item when it survived serialization.
fn to_rig_reasoning(block: &ReasoningBlock) -> RigReasoning {
    let mut reasoning = RigReasoning {
        text: block.text.clone(),
        redacted: block.redacted,
        native: None,
    };
    if let Some(native) = &block.native {
        if let Ok(parsed) = serde_json::from_value::<RigNative>(native.clone()) {
            reasoning.native = Some(parsed);
        }
    }
    reasoning
}

/// Translate the harness request into rig's completion request and the tool
/// name alias table the stream needs to map call names back.
fn to_completion_request(request: LlmRequest) -> Result<(CompletionRequest, ToolNames), LlmError> {
    let LlmRequest {
        model: _,
        messages,
        tools,
        temperature,
        max_tokens,
    } = request;

    let tool_names = ToolNames::for_request(&tools, &messages);

    // Tool results need their tool's name in rig's vocabulary (some wires
    // replay it); the harness only links them by call id, so recover the
    // name from the assistant turn that requested the call.
    let mut names: HashMap<String, String> = HashMap::new();
    let mut history: Vec<Arc<RigMessage>> = Vec::with_capacity(messages.len());
    for message in &messages {
        if message.role == Role::Assistant {
            for call in &message.tool_calls {
                names.insert(call.id.clone(), call.name.clone());
            }
        }
        history.push(Arc::new(to_rig_message(message, &names, &tool_names)));
    }

    // rig's request is `#[non_exhaustive]`; build it through the builder.
    // The last message is the prompt, the rest is the history before it.
    let last = history.pop().ok_or_else(|| {
        LlmError::Provider("a completion request needs at least one message".into())
    })?;
    let mut rig_request = CompletionRequest::new((*last).clone()).messages(history);

    let tools: Vec<RigToolDefinition> = tools
        .into_iter()
        .map(|tool| {
            RigToolDefinition::new(
                tool_name(&tool_names.wire(&tool.name)),
                tool.description,
                tool.parameters_schema,
            )
        })
        .collect();
    if !tools.is_empty() {
        rig_request = rig_request.tools(tools);
    }
    if let Some(temperature) = temperature {
        rig_request = rig_request.temperature(f64::from(temperature));
    }
    if let Some(max_tokens) = max_tokens {
        rig_request = rig_request.max_tokens(u64::from(max_tokens));
    }
    // The harness rebuilds its history from the session log, so turns carry
    // no provider `Origin`. Ask rig to keep reasoning as reasoning where the
    // target has a field for it (DeepSeek's `reasoning_content`), instead of
    // downgrading it to plain answer text.
    rig_request.foreign_reasoning = true;
    Ok((rig_request, tool_names))
}

/// Translate one harness message into rig's message vocabulary.
fn to_rig_message(
    message: &Message,
    names: &HashMap<String, String>,
    tool_names: &ToolNames,
) -> RigMessage {
    match message.role {
        Role::System => RigMessage::System {
            content: message.content.clone(),
        },
        Role::User => {
            let mut content = vec![UserContent::text(message.content.clone())];
            for image in &message.images {
                // Each image is a data URL (or an ordinary URL): both are
                // carried as the `image_url` part the wire expects.
                content.push(UserContent::Image(Image {
                    data: DocumentSourceKind::Url(image.clone()),
                    media_type: None,
                    detail: None,
                    native: None,
                }));
            }
            RigMessage::User { content }
        }
        Role::Assistant => {
            let mut content = Vec::new();
            for reasoning in &message.reasoning {
                content.push(AssistantContent::Reasoning(to_rig_reasoning(reasoning)));
            }
            if !message.content.is_empty() {
                content.push(AssistantContent::text(message.content.clone()));
            }
            for call in &message.tool_calls {
                let function = ToolFunction::parse(
                    tool_name(&tool_names.wire(&call.name)),
                    &call.arguments,
                );
                content.push(AssistantContent::ToolCall(RigToolCall::from_wire(
                    call.id.clone(),
                    function,
                )));
            }
            if content.is_empty() {
                // rig refuses an assistant message with no content; keep a
                // blank text block for a caller that sent one.
                content.push(AssistantContent::text(String::new()));
            }
            RigMessage::Assistant(AssistantMessage::new(content))
        }
        Role::Tool => {
            let id = message.tool_call_id.clone().unwrap_or_default();
            let name = names
                .get(&id)
                .map(|name| tool_names.wire(name))
                .unwrap_or_else(|| "tool".to_string());
            let result = ToolResult {
                call: CallId::from_wire(id),
                name: tool_name(&name),
                content: vec![ToolResultContent::text(message.content.clone())],
                is_error: false,
            };
            RigMessage::User {
                content: vec![UserContent::ToolResult(result)],
            }
        }
    }
}

/// Map a rig provider error onto the harness error vocabulary.
fn map_provider_error(error: &ProviderError) -> LlmError {
    if let Some(status) = error.provider_response_status() {
        let detail = error.provider_response_body().unwrap_or("");
        return LlmError::Http(format!("HTTP {}: {detail}", status.as_u16()));
    }
    match error.kind() {
        ErrorKind::Http => LlmError::Http(error.to_string()),
        ErrorKind::Json => LlmError::Json(error.to_string()),
        _ => LlmError::Provider(error.to_string()),
    }
}

/// Map a relayed error report onto the harness error vocabulary.
fn map_report(report: &ErrorReport) -> LlmError {
    if let Some(status) = report.http_status {
        let detail = report
            .provider_response_body()
            .unwrap_or(report.message.as_str());
        return LlmError::Http(format!("HTTP {status}: {detail}"));
    }
    match report.kind {
        ErrorKind::Http => LlmError::Http(report.message.clone()),
        ErrorKind::Json => LlmError::Json(report.message.clone()),
        _ => LlmError::Provider(report.message.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(messages: Vec<Message>) -> LlmRequest {
        LlmRequest {
            model: "test-model".into(),
            messages,
            tools: vec![],
            temperature: None,
            max_tokens: None,
        }
    }

    #[test]
    fn messages_map_to_the_rig_vocabulary() {
        let (rig, _) = to_completion_request(request(vec![
            Message::system("be terse"),
            Message::user("hello"),
            Message::assistant("hi"),
        ]))
        .expect("converted");

        assert_eq!(rig.chat_history.len(), 3);
        assert!(
            matches!(&*rig.chat_history[0], RigMessage::System { content } if content == "be terse")
        );
        assert!(
            matches!(&*rig.chat_history[1], RigMessage::User { content } if content.len() == 1)
        );
        assert!(matches!(&*rig.chat_history[2], RigMessage::Assistant(_)));
    }

    #[test]
    fn a_user_image_is_carried_as_an_image_url_part() {
        let (rig, _) = to_completion_request(request(vec![Message::user_with_image(
            "read the image",
            "data:image/png;base64,AAAA",
        )]))
        .expect("converted");

        let RigMessage::User { content } = &*rig.chat_history[0] else {
            panic!("expected a user message");
        };
        assert_eq!(content.len(), 2);
        let UserContent::Image(image) = &content[1] else {
            panic!("expected an image part, got {content:?}");
        };
        assert_eq!(
            image.data,
            DocumentSourceKind::Url("data:image/png;base64,AAAA".into())
        );
    }

    #[test]
    fn multiple_user_images_are_carried_in_order() {
        let (rig, _) = to_completion_request(request(vec![Message::user_with_image(
            "two views",
            "data:image/png;base64,AAAA",
        )
        .with_image("data:image/jpeg;base64,BBBB")]))
        .expect("converted");

        let RigMessage::User { content } = &*rig.chat_history[0] else {
            panic!("expected a user message");
        };
        assert_eq!(content.len(), 3, "text + two image parts");
        let UserContent::Image(first) = &content[1] else {
            panic!("expected the first image part");
        };
        let UserContent::Image(second) = &content[2] else {
            panic!("expected the second image part");
        };
        assert_eq!(
            first.data,
            DocumentSourceKind::Url("data:image/png;base64,AAAA".into())
        );
        assert_eq!(
            second.data,
            DocumentSourceKind::Url("data:image/jpeg;base64,BBBB".into())
        );
    }

    #[test]
    fn tool_calls_and_results_keep_their_link() {
        let (rig, _) = to_completion_request(request(vec![
            Message::tool_call("call_1", "measure", r#"{"name":"x"}"#),
            Message::tool_result("call_1", r#"{"ok":true}"#),
        ]))
        .expect("converted");

        let RigMessage::Assistant(turn) = &*rig.chat_history[0] else {
            panic!("expected an assistant message");
        };
        let AssistantContent::ToolCall(call) = &turn.content[0] else {
            panic!("expected a tool call");
        };
        assert_eq!(call.id.to_string(), "call_1");
        assert_eq!(call.function.name.as_str(), "measure");
        assert_eq!(call.function.arguments["name"], "x");

        let RigMessage::User { content } = &*rig.chat_history[1] else {
            panic!("expected the tool result as a user message");
        };
        let UserContent::ToolResult(result) = &content[0] else {
            panic!("expected a tool result, got {content:?}");
        };
        assert_eq!(result.call.to_string(), "call_1");
        assert_eq!(result.name.as_str(), "measure");
        assert_eq!(result.content[0].to_text("image"), r#"{"ok":true}"#);
    }

    #[test]
    fn tool_definitions_are_forwarded_with_their_schema() {
        let (rig, _) = to_completion_request(LlmRequest {
            model: "m".into(),
            messages: vec![Message::user("hi")],
            tools: vec![crate::adapter::ToolDefinition {
                name: "measure".into(),
                description: "measure the part".into(),
                parameters_schema: serde_json::json!({
                    "type": "object",
                    "properties": {"name": {"type": "string"}}
                }),
            }],
            temperature: Some(0.25),
            max_tokens: Some(64),
        })
        .expect("converted");

        assert_eq!(rig.tools.len(), 1);
        assert_eq!(rig.tools[0].name.as_str(), "measure");
        assert_eq!(rig.tools[0].parameters["type"], "object");
        assert_eq!(rig.temperature, Some(0.25));
        assert_eq!(rig.max_tokens, Some(64));
    }

    #[test]
    fn dotted_tool_names_are_aliased_for_the_provider_and_mapped_back() {
        let message = Message::tool_call("call_1", "record.read", "{}");
        let (rig, names) = to_completion_request(LlmRequest {
            model: "m".into(),
            messages: vec![message, Message::tool_result("call_1", "{}")],
            tools: vec![
                crate::adapter::ToolDefinition {
                    name: "record.read".into(),
                    description: "read a record".into(),
                    parameters_schema: serde_json::json!({"type": "object"}),
                },
                crate::adapter::ToolDefinition {
                    name: "create_item".into(),
                    description: "create an item".into(),
                    parameters_schema: serde_json::json!({"type": "object"}),
                },
            ],
            temperature: None,
            max_tokens: None,
        })
        .expect("converted");

        assert_eq!(rig.tools.len(), 2);
        assert_eq!(rig.tools[0].name.as_str(), "record_read");
        assert_eq!(rig.tools[1].name.as_str(), "create_item");
        let RigMessage::Assistant(turn) = &*rig.chat_history[0] else {
            panic!("expected an assistant message");
        };
        let AssistantContent::ToolCall(call) = &turn.content[0] else {
            panic!("expected a tool call");
        };
        assert_eq!(call.function.name.as_str(), "record_read");
        let RigMessage::User { content } = &*rig.chat_history[1] else {
            panic!("expected a tool result");
        };
        let UserContent::ToolResult(result) = &content[0] else {
            panic!("expected a tool result part");
        };
        assert_eq!(result.name.as_str(), "record_read");
        assert_eq!(names.canonical("record_read"), "record.read");
        assert_eq!(names.canonical("create_item"), "create_item");
        // The alias never collides with a real underscore tool name.
        assert_eq!(names.wire("record.read"), "record_read");
    }

    #[test]
    fn colliding_tool_aliases_get_a_distinct_suffix() {
        let (rig, names) = to_completion_request(LlmRequest {
            model: "m".into(),
            messages: vec![Message::user("hi")],
            tools: vec![
                crate::adapter::ToolDefinition {
                    name: "record.read".into(),
                    description: "a".into(),
                    parameters_schema: serde_json::json!({"type": "object"}),
                },
                crate::adapter::ToolDefinition {
                    name: "record_read".into(),
                    description: "b".into(),
                    parameters_schema: serde_json::json!({"type": "object"}),
                },
            ],
            temperature: None,
            max_tokens: None,
        })
        .expect("converted");
        assert_eq!(rig.tools[0].name.as_str(), "record_read");
        assert_eq!(rig.tools[1].name.as_str(), "record_read_2");
        assert_eq!(names.canonical("record_read"), "record.read");
        assert_eq!(names.canonical("record_read_2"), "record_read");
    }

    #[test]
    fn extra_body_fields_ride_additional_params_verbatim() {
        let (rig, _) = to_completion_request(request(vec![Message::user("hi")])).expect("converted");
        assert!(rig.additional_params.is_none(), "nothing is sent unless opted in");

        let merged = merge_extra_body(
            rig.clone(),
            &Some(serde_json::json!({"reasoning_effort": "low", "seed": 7})),
        );
        assert_eq!(
            merged.additional_params,
            Some(serde_json::json!({"reasoning_effort": "low", "seed": 7}))
        );

        // An existing additional_params object keeps its keys; the extra
        // body's same key wins. Non-object extras are ignored.
        let mut existing = rig;
        existing.additional_params = Some(serde_json::json!({"keep": true, "seed": 1}));
        let merged = merge_extra_body(existing.clone(), &Some(serde_json::json!({"seed": 2})));
        assert_eq!(
            merged.additional_params,
            Some(serde_json::json!({"keep": true, "seed": 2}))
        );
        let untouched = merge_extra_body(existing, &Some(serde_json::json!("not an object")));
        assert_eq!(
            untouched.additional_params,
            Some(serde_json::json!({"keep": true, "seed": 1}))
        );
        let none = merge_extra_body(
            to_completion_request(request(vec![Message::user("hi")])).unwrap().0,
            &None,
        );
        assert!(none.additional_params.is_none());
    }

    #[test]
    fn reasoning_blocks_are_carried_into_the_rig_message() {
        // Build a native item the way a provider stream would: rig computes
        // the fingerprint over its canonical reasoning block.
        let decoded = AssistantContent::Reasoning(RigReasoning::new("let me think"))
            .with_native(serde_json::json!({"reasoning_content": "let me think"}));
        let AssistantContent::Reasoning(decoded) = decoded else {
            unreachable!()
        };
        let mut block = ReasoningBlock::new("let me think");
        block.native = decoded.native.as_ref().map(|native| serde_json::to_value(native).unwrap());
        let (rig, _) = to_completion_request(request(vec![
            Message::assistant("answer").with_reasoning(vec![block]),
        ]))
        .expect("converted");
        let RigMessage::Assistant(turn) = &*rig.chat_history[0] else {
            panic!("expected an assistant message");
        };
        let AssistantContent::Reasoning(r) = &turn.content[0] else {
            panic!("expected a reasoning block, got {:?}", turn.content);
        };
        assert_eq!(r.text, "let me think");
        assert!(
            AssistantContent::Reasoning(r.clone()).native_item().is_some(),
            "the provider item must still be current for replay"
        );
        assert!(matches!(&turn.content[1], AssistantContent::Text(t) if t.text == "answer"));
    }

    #[test]
    fn provider_kinds_resolve_a_rig_client() {
        assert!(RigAdapter::for_kind("openai-compatible", "http://127.0.0.1:1/v1", "k").is_some());
        assert!(RigAdapter::for_kind("anthropic", "https://api.anthropic.com", "k").is_some());
        assert!(RigAdapter::for_kind("not-a-provider", "http://127.0.0.1:1/v1", "k").is_none());
    }

    #[test]
    fn deepseek_models_are_detected_through_any_base_url() {
        assert!(is_deepseek_model("deepseek-flash"));
        assert!(is_deepseek_model("deepseek/deepseek-v4.1-flash"));
        assert!(is_deepseek_model("DeepSeek-V4-Pro"));
        assert!(!is_deepseek_model("gpt-6"));
        assert!(!is_deepseek_model("anthropic/claude-sonnet-4"));
    }

    #[test]
    fn an_empty_conversation_is_an_error_not_a_panic() {
        let error = to_completion_request(request(vec![])).expect_err("no messages");
        assert!(matches!(error, LlmError::Provider(_)));
    }

    #[test]
    fn finish_reasons_map_onto_the_harness_vocabulary() {
        assert_eq!(stop_reason(FinishReason::Stop), StopReason::Stop);
        assert_eq!(stop_reason(FinishReason::Length), StopReason::Length);
        assert_eq!(stop_reason(FinishReason::ToolCalls), StopReason::ToolUse);
        assert_eq!(
            stop_reason(FinishReason::ContentFilter),
            StopReason::ContentFilter
        );
        assert_eq!(
            stop_reason(FinishReason::Other("something_new".into())),
            StopReason::Other
        );
    }

    #[test]
    fn usage_maps_onto_the_harness_vocabulary() {
        let usage = RigUsage::new()
            .input_tokens(11)
            .output_tokens(5)
            .total_tokens(16);
        assert_eq!(
            to_usage(usage),
            Usage {
                prompt_tokens: 11,
                completion_tokens: 5,
                total_tokens: 16,
            }
        );
        // No total reported: input + output.
        let partial = RigUsage::new().input_tokens(2).output_tokens(3);
        assert_eq!(
            to_usage(partial),
            Usage {
                prompt_tokens: 2,
                completion_tokens: 3,
                total_tokens: 5,
            }
        );
    }
}
