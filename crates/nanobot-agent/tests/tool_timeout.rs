//! A per-tool-call deadline (opt-in): a tool that never returns is abandoned
//! at the limit, its call is recorded as a structured `tool_timeout` error,
//! the model sees that and the turn still ends. Without a deadline the loop
//! waits for the tool as before.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::stream;
use nanobot_agent::{Agent, ToolExecutor, WriteOutcome};
use nanobot_llm::adapter::AdapterStream;
use nanobot_llm::{
    LlmAdapter, LlmRequest, LlmRuntime, StreamChunk, ToolCallDelta, DEFAULT_PROVIDER,
};
use nanobot_session::{Session, SessionEvent};
use nanobot_tools::{
    AutoApprovalPolicy, ToolContract, ToolDefinition, ToolPipeline, ToolRegistry,
};

struct ScriptedModel {
    calls: AtomicUsize,
    requests: Mutex<Vec<LlmRequest>>,
}

impl LlmAdapter for ScriptedModel {
    fn stream(&self, request: LlmRequest) -> AdapterStream<'_> {
        self.requests.lock().unwrap().push(request);
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call == 0 {
            Box::pin(stream::iter(vec![Ok(StreamChunk::ToolCall(ToolCallDelta {
                index: 0,
                id: Some("call-1".into()),
                name: Some("stuck".into()),
                arguments_fragment: "{}".into(),
            }))]))
        } else {
            Box::pin(stream::iter(vec![Ok(StreamChunk::Text("done".into()))]))
        }
    }
}

/// Blocks until the test releases it (a stand-in for a wedged kernel call).
struct StuckExecutor {
    release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}

impl ToolExecutor for StuckExecutor {
    fn execute(&self, _name: &str, _arguments: &serde_json::Value) -> String {
        if let Some(rx) = self.release.lock().unwrap().take() {
            let _ = rx.recv();
        }
        r#"{"ok":true}"#.to_string()
    }

    fn apply(&self, name: &str, arguments: &serde_json::Value) -> WriteOutcome {
        WriteOutcome::ungated(self.execute(name, arguments))
    }
}

fn run(timeout: Option<Duration>) -> (Agent, Arc<ScriptedModel>, Duration, std::sync::mpsc::Sender<()>) {
    let model = Arc::new(ScriptedModel {
        calls: AtomicUsize::new(0),
        requests: Mutex::new(Vec::new()),
    });
    let mut runtime = LlmRuntime::new();
    runtime.register(DEFAULT_PROVIDER, model.clone());
    let registry = Arc::new(ToolRegistry::new());
    let _ = registry.register(ToolDefinition {
        name: "stuck".to_string(),
        description: "never returns until released".to_string(),
        parameters_schema: serde_json::json!({"type": "object"}),
        requires_approval: false,
        contract: ToolContract::ReadOnly,
        validate_args: false,
    });
    let (tx, rx) = std::sync::mpsc::channel();
    let agent = Agent::new(
        Session::new("sess-tool-timeout"),
        runtime,
        ToolPipeline::new(registry, Arc::new(AutoApprovalPolicy)),
    );
    agent.set_tool_executor(Arc::new(StuckExecutor {
        release: Mutex::new(Some(rx)),
    }));
    agent.set_tool_timeout(timeout);
    agent.followup("go");
    let started = Instant::now();
    futures_executor::block_on(agent.run());
    let elapsed = started.elapsed();
    let _ = tx.send(());
    (agent, model, elapsed, tx)
}

#[test]
fn a_tool_that_never_returns_is_abandoned_at_the_deadline() {
    let (agent, model, elapsed, _release) = run(Some(Duration::from_millis(150)));
    assert!(
        elapsed < Duration::from_secs(3),
        "the loop did not wait for the stuck tool: {elapsed:?}"
    );
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 2, "the model got another step after the timeout");
    let tool_result = requests[1]
        .messages
        .iter()
        .find(|message| message.role == nanobot_llm::Role::Tool)
        .expect("a tool result message");
    assert!(
        tool_result.content.contains("tool_timeout") && tool_result.content.contains("stuck"),
        "the model sees the structured timeout: {}",
        tool_result.content
    );
    let logged = agent.session().events().into_iter().find_map(|entry| match entry.event {
        SessionEvent::ToolResult { output, success, .. } => Some((output, success)),
        _ => None,
    });
    let (output, success) = logged.expect("a logged tool result");
    assert!(!success);
    assert!(output.contains("tool_timeout"), "{output}");
}

#[test]
fn without_a_deadline_the_tool_runs_to_completion() {
    // Release immediately: the call returns and there is no timeout.
    let model = Arc::new(ScriptedModel {
        calls: AtomicUsize::new(0),
        requests: Mutex::new(Vec::new()),
    });
    let mut runtime = LlmRuntime::new();
    runtime.register(DEFAULT_PROVIDER, model.clone());
    let registry = Arc::new(ToolRegistry::new());
    let _ = registry.register(ToolDefinition {
        name: "stuck".to_string(),
        description: "returns at once without a release channel".to_string(),
        parameters_schema: serde_json::json!({"type": "object"}),
        requires_approval: false,
        contract: ToolContract::ReadOnly,
        validate_args: false,
    });
    struct Fine;
    impl ToolExecutor for Fine {
        fn execute(&self, _name: &str, _arguments: &serde_json::Value) -> String {
            r#"{"ok":true}"#.to_string()
        }
    }
    let agent = Agent::new(
        Session::new("sess-no-tool-timeout"),
        runtime,
        ToolPipeline::new(registry, Arc::new(AutoApprovalPolicy)),
    );
    agent.set_tool_executor(Arc::new(Fine));
    agent.followup("go");
    futures_executor::block_on(agent.run());
    let requests = model.requests.lock().unwrap();
    let tool_result = requests[1]
        .messages
        .iter()
        .find(|message| message.role == nanobot_llm::Role::Tool)
        .expect("a tool result message");
    assert!(tool_result.content.contains("\"ok\":true"), "{}", tool_result.content);
}
