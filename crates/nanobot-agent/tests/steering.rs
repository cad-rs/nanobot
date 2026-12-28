//! A steering/host notice queued while idle joins the next turn's first user
//! message instead of waiting for a later step.

use std::sync::{Arc, Mutex};

use futures_util::stream;
use nanobot_agent::Agent;
use nanobot_llm::adapter::AdapterStream;
use nanobot_llm::{LlmAdapter, LlmRequest, LlmRuntime, StreamChunk, DEFAULT_PROVIDER};
use nanobot_session::Session;
use nanobot_tools::{AutoApprovalPolicy, ToolPipeline, ToolRegistry};

struct RecordingModel {
    requests: Mutex<Vec<LlmRequest>>,
}

impl LlmAdapter for RecordingModel {
    fn stream(&self, request: LlmRequest) -> AdapterStream<'_> {
        self.requests.lock().unwrap().push(request);
        Box::pin(stream::iter(vec![Ok(StreamChunk::Text("done".into()))]))
    }
}

#[test]
fn a_notice_queued_before_the_turn_joins_its_first_user_message() {
    let model = Arc::new(RecordingModel {
        requests: Mutex::new(Vec::new()),
    });
    let mut runtime = LlmRuntime::new();
    runtime.register(DEFAULT_PROVIDER, model.clone());
    let agent = Agent::new(
        Session::new("sess-steering"),
        runtime,
        ToolPipeline::new(
            Arc::new(ToolRegistry::new()),
            Arc::new(AutoApprovalPolicy),
        ),
    );
    agent.steer("receipt is no longer holding");
    agent.followup("what changed?");
    futures_executor::block_on(agent.run());

    let requests = model.requests.lock().unwrap();
    let user = requests[0]
        .messages
        .iter()
        .find(|message| message.role == nanobot_llm::Role::User)
        .expect("user message");
    assert!(user.content.contains("what changed?"), "{}", user.content);
    assert!(user.content.contains("receipt is no longer holding"), "{}", user.content);
}
