//! A response with several tool calls is one assistant turn on the wire:
//! the reasoning is replayed once and every call stays in that same message,
//! followed by the tool results. Splitting each call into its own assistant
//! message duplicates reasoning per call and bloats every subsequent request.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::stream;
use nanobot_agent::{Agent, ToolExecutor, WriteOutcome};
use nanobot_llm::adapter::AdapterStream;
use nanobot_llm::{
    LlmAdapter, LlmRequest, LlmRuntime, ReasoningBlock, Role, StreamChunk, ToolCallDelta,
    DEFAULT_PROVIDER,
};
use nanobot_session::Session;
use nanobot_tools::{AutoApprovalPolicy, ToolContract, ToolDefinition, ToolPipeline, ToolRegistry};

struct RecordingModel {
    calls: AtomicUsize,
    requests: Mutex<Vec<LlmRequest>>,
}

impl LlmAdapter for RecordingModel {
    fn stream(&self, request: LlmRequest) -> AdapterStream<'_> {
        self.requests.lock().unwrap().push(request);
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            Box::pin(stream::iter(vec![
                Ok(StreamChunk::Reasoning(ReasoningBlock::new("check both items"))),
                Ok(StreamChunk::ToolCall(ToolCallDelta {
                    index: 0,
                    id: Some("call-1".into()),
                    name: Some("look".into()),
                    arguments_fragment: r#"{"n":1}"#.into(),
                })),
                Ok(StreamChunk::ToolCall(ToolCallDelta {
                    index: 1,
                    id: Some("call-2".into()),
                    name: Some("look".into()),
                    arguments_fragment: r#"{"n":2}"#.into(),
                })),
            ]))
        } else {
            Box::pin(stream::iter(vec![Ok(StreamChunk::Text("done".into()))]))
        }
    }
}

struct EchoExecutor;

impl ToolExecutor for EchoExecutor {
    fn execute(&self, _name: &str, _arguments: &serde_json::Value) -> String {
        r#"{"ok":true}"#.to_string()
    }

    fn apply(&self, name: &str, arguments: &serde_json::Value) -> WriteOutcome {
        WriteOutcome::ungated(self.execute(name, arguments))
    }
}

#[test]
fn parallel_tool_calls_share_one_assistant_message_and_one_reasoning_block() {
    let session = Session::new("sess-tool-history");
    let model = Arc::new(RecordingModel {
        calls: AtomicUsize::new(0),
        requests: Mutex::new(Vec::new()),
    });
    let mut runtime = LlmRuntime::new();
    runtime.register(DEFAULT_PROVIDER, model.clone());

    let registry = Arc::new(ToolRegistry::new());
    let _ = registry.register(ToolDefinition {
        name: "look".to_string(),
        description: "returns a fact".to_string(),
        parameters_schema: serde_json::json!({"type": "object"}),
        requires_approval: false,
        contract: ToolContract::ReadOnly,
        validate_args: false,
    });
    let agent = Agent::new(
        session,
        runtime,
        ToolPipeline::new(registry, Arc::new(AutoApprovalPolicy)),
    );
    agent.set_tool_executor(Arc::new(EchoExecutor));

    agent.followup("go");
    futures_executor::block_on(agent.run());

    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "one tool step then the final answer");
    let second = &requests[1];

    let tool_assistants: Vec<_> = second
        .messages
        .iter()
        .filter(|message| message.role == Role::Assistant && !message.tool_calls.is_empty())
        .collect();
    assert_eq!(
        tool_assistants.len(),
        1,
        "both calls belong to one assistant message: {:?}",
        second.messages
    );
    let assistant = tool_assistants[0];
    let ids: Vec<&str> = assistant
        .tool_calls
        .iter()
        .map(|call| call.id.as_str())
        .collect();
    assert_eq!(ids, vec!["call-1", "call-2"]);
    assert_eq!(assistant.reasoning.len(), 1);
    assert_eq!(assistant.reasoning[0].text, "check both items");

    let reasoning_blocks: usize = second
        .messages
        .iter()
        .map(|message| message.reasoning.len())
        .sum();
    assert_eq!(
        reasoning_blocks, 1,
        "reasoning must be replayed once per response, not once per call"
    );

    let tool_results: Vec<&str> = second
        .messages
        .iter()
        .filter(|message| message.role == Role::Tool)
        .filter_map(|message| message.tool_call_id.as_deref())
        .collect();
    assert_eq!(tool_results, vec!["call-1", "call-2"]);
}
