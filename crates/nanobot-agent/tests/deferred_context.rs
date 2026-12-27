//! Tool-deferred context: a tool can ask the harness to append a user-role
//! message (text notice, or an image attachment) after its result. The message
//! lands in the session log and the next LLM request without breaking the
//! tool-call / tool-result pairing.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::stream;
use nanobot_agent::{Agent, DeferredContext, ToolExecutor, WriteOutcome};
use nanobot_llm::adapter::AdapterStream;
use nanobot_llm::{LlmAdapter, LlmRequest, LlmRuntime, StreamChunk, ToolCallDelta, DEFAULT_PROVIDER};
use nanobot_session::{Session, SessionEvent};
use nanobot_tools::{AutoApprovalPolicy, ToolContract, ToolDefinition, ToolPipeline, ToolRegistry};

/// Records every request the model receives, and answers the first with a
/// tool call and the second with text.
struct RecordingModel {
    calls: AtomicUsize,
    requests: Mutex<Vec<LlmRequest>>,
}

impl LlmAdapter for RecordingModel {
    fn stream(&self, request: LlmRequest) -> AdapterStream<'_> {
        self.requests.lock().unwrap().push(request);
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            Box::pin(stream::iter(vec![Ok(StreamChunk::ToolCall(ToolCallDelta {
                index: 0,
                id: Some("call-1".into()),
                name: Some("look".into()),
                arguments_fragment: "{}".into(),
            }))]))
        } else {
            Box::pin(stream::iter(vec![Ok(StreamChunk::Text("done".into()))]))
        }
    }
}

struct DeferringExecutor {
    deferred: Mutex<Vec<DeferredContext>>,
}

impl ToolExecutor for DeferringExecutor {
    fn execute(&self, _name: &str, _arguments: &serde_json::Value) -> String {
        r#"{"ok":true}"#.to_string()
    }

    fn apply(&self, name: &str, arguments: &serde_json::Value) -> WriteOutcome {
        WriteOutcome::ungated(self.execute(name, arguments))
    }

    fn take_deferred_context(&self) -> Vec<DeferredContext> {
        std::mem::take(&mut *self.deferred.lock().unwrap())
    }
}

#[test]
fn a_tool_can_defer_a_text_and_image_message_into_the_next_step() {
    let session = Session::new("sess-deferred");
    let model = Arc::new(RecordingModel {
        calls: AtomicUsize::new(0),
        requests: Mutex::new(Vec::new()),
    });
    let mut runtime = LlmRuntime::new();
    runtime.register(DEFAULT_PROVIDER, model.clone());

    let registry = Arc::new(ToolRegistry::new());
    let _ = registry.register(ToolDefinition {
        name: "look".to_string(),
        description: "returns a deferred picture".to_string(),
        parameters_schema: serde_json::json!({"type": "object"}),
        requires_approval: false,
        contract: ToolContract::ReadOnly,
        validate_args: false,
    });

    let executor = Arc::new(DeferringExecutor {
        deferred: Mutex::new(vec![
            DeferredContext::text("receipt is stale"),
            DeferredContext::with_image("HARN view snapshot", "data:image/png;base64,AAAA"),
        ]),
    });
    let agent = Agent::new(session, runtime, ToolPipeline::new(registry, Arc::new(AutoApprovalPolicy)));
    agent.set_tool_executor(executor);

    agent.followup("go");
    futures_executor::block_on(agent.run());

    // The second model request carries the deferred text and image messages.
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "all deferred context rides one next step");
    let users: Vec<_> = requests[1]
        .messages
        .iter()
        .filter(|message| message.role == nanobot_llm::Role::User)
        .collect();
    assert!(
        users.iter().any(|m| m.content.contains("receipt is stale")
            && m.content.contains("HARN view snapshot")
            && m.image.as_deref() == Some("data:image/png;base64,AAAA")),
        "the deferred text and image landed in one user message: {users:?}"
    );

    // The session log is the replay source: the image-bearing user message is
    // persisted, not only held in the in-memory request.
    let logged_image = agent.session().events().into_iter().any(|entry| {
        matches!(
            entry.event,
            SessionEvent::UserMessage { content, image: Some(image) }
                if content.contains("HARN view snapshot")
                    && image == "data:image/png;base64,AAAA"
        )
    });
    assert!(logged_image, "the image message is logged as a UserMessage");
}
