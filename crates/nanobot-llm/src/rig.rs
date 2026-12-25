//! Rig-backed provider adapter: the HTTP/provider layer lives behind the
//! [`LlmAdapter`] seam (design-harness 10.5).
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
    ToolCall as RigToolCall, ToolFunction, ToolName, ToolResult, ToolResultContent, UserContent,
};
use rig_core::providers::anthropic::{Anthropic, AnthropicConfig};
use rig_core::providers::openai::{OpenAI, OpenAIConfig, Route};
use rig_core::streaming::{
    CompletionStream, Item, Part, PartKind, Relayed, StreamEvent, StreamEvents,
};

use crate::adapter::{AdapterStream, LlmAdapter, LlmRequest, Message, Role, Usage};
use crate::chunk::{StopReason, StreamChunk, ToolCallDelta};
use crate::error::LlmError;
use crate::retry::{RetryOn, RetryPolicy};

/// The provider wire this adapter speaks for one endpoint.
enum Provider {
    /// An OpenAI-compatible chat-completions endpoint.
    OpenAiCompatible(Box<OpenAI>),
    /// An Anthropic Messages endpoint.
    Anthropic(Box<Anthropic>),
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
            Self::OpenAiCompatible(client) => with_timeout(client.completion(model), timeout)
                .stream(request)
                .map_err(Box::new),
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
        let client = OpenAIConfig::new(api_key)
            .with_base_url(base_url)
            .with_route(Route::Chat)
            .client();
        Self::from_provider(Provider::OpenAiCompatible(Box::new(client)))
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
}

impl LlmAdapter for RigAdapter {
    fn stream<'a>(&'a self, request: LlmRequest) -> AdapterStream<'a> {
        let model = request.model.clone();
        let rig_request = match to_completion_request(request) {
            Ok(request) => request,
            Err(error) => return Box::pin(futures_util::stream::once(async move { Err(error) })),
        };
        let state = RigStream {
            provider: &self.provider,
            model,
            request: rig_request,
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
                    if let Some(chunk) = map_event(event, &mut self.args_seen) {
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
/// `Reasoning` events have no [`StreamChunk`] variant yet and are dropped:
/// they are not part of the model-visible answer text.
fn map_event(event: StreamEvent, args_seen: &mut HashSet<usize>) -> Option<StreamChunk> {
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
                name: name.map(|name| name.to_string()),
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
                    name: Some(call.function.name.to_string()),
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

/// Translate the harness request into rig's completion request.
fn to_completion_request(request: LlmRequest) -> Result<CompletionRequest, LlmError> {
    let LlmRequest {
        model: _,
        messages,
        tools,
        temperature,
        max_tokens,
    } = request;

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
        history.push(Arc::new(to_rig_message(message, &names)));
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
                tool_name(&tool.name),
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
    Ok(rig_request)
}

/// Translate one harness message into rig's message vocabulary.
fn to_rig_message(message: &Message, names: &HashMap<String, String>) -> RigMessage {
    match message.role {
        Role::System => RigMessage::System {
            content: message.content.clone(),
        },
        Role::User => {
            let mut content = vec![UserContent::text(message.content.clone())];
            if let Some(image) = &message.image {
                // The image is a data URL (or an ordinary URL): both are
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
            if !message.content.is_empty() {
                content.push(AssistantContent::text(message.content.clone()));
            }
            for call in &message.tool_calls {
                let function = ToolFunction::parse(tool_name(&call.name), &call.arguments);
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
                .map(|name| tool_name(name))
                .unwrap_or_else(|| tool_name("tool"));
            let result = ToolResult {
                call: CallId::from_wire(id),
                name,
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
        let rig = to_completion_request(request(vec![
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
        let rig = to_completion_request(request(vec![Message::user_with_image(
            "read the drawing",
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
    fn tool_calls_and_results_keep_their_link() {
        let rig = to_completion_request(request(vec![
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
        let rig = to_completion_request(LlmRequest {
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
    fn provider_kinds_resolve_a_rig_client() {
        assert!(RigAdapter::for_kind("openai-compatible", "http://127.0.0.1:1/v1", "k").is_some());
        assert!(RigAdapter::for_kind("anthropic", "https://api.anthropic.com", "k").is_some());
        assert!(RigAdapter::for_kind("not-a-provider", "http://127.0.0.1:1/v1", "k").is_none());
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
