//! Image history budget: every image a tool defers is replayed on each
//! later request of the turn. With `set_image_history_limit` the request
//! keeps only the most recent images, says on the user message how many
//! went, records one check result per turn, and leaves the session log
//! untouched; without a limit every image is sent.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use futures_util::stream;
use nanobot_agent::{Agent, DeferredContext, ToolExecutor, WriteOutcome};
use nanobot_llm::adapter::AdapterStream;
use nanobot_llm::{
    LlmAdapter, LlmRequest, LlmRuntime, StreamChunk, ToolCallDelta, DEFAULT_PROVIDER,
};
use nanobot_session::{Session, SessionEvent};
use nanobot_tools::{
    AutoApprovalPolicy, ToolContract, ToolDefinition, ToolPipeline, ToolRegistry,
};

/// Answers the first `tool_turns` requests with a tool call, then with text.
struct RecordingModel {
    calls: AtomicUsize,
    tool_turns: usize,
    requests: Mutex<Vec<LlmRequest>>,
}

impl LlmAdapter for RecordingModel {
    fn stream(&self, request: LlmRequest) -> AdapterStream<'_> {
        self.requests.lock().unwrap().push(request);
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        if call < self.tool_turns {
            Box::pin(stream::iter(vec![Ok(StreamChunk::ToolCall(ToolCallDelta {
                index: 0,
                id: Some(format!("call-{call}")),
                name: Some("look".into()),
                arguments_fragment: "{}".into(),
            }))]))
        } else {
            Box::pin(stream::iter(vec![Ok(StreamChunk::Text("done".into()))]))
        }
    }
}

/// Defers two images after every call, labelled by call order.
struct CroppingExecutor {
    calls: AtomicUsize,
    deferred: Mutex<Vec<DeferredContext>>,
}

impl ToolExecutor for CroppingExecutor {
    fn execute(&self, _name: &str, _arguments: &serde_json::Value) -> String {
        let call = self.calls.fetch_add(1, Ordering::SeqCst);
        for index in 0..2 {
            self.deferred.lock().unwrap().push(DeferredContext::with_image(
                format!("crop {call}-{index}"),
                format!("data:image/png;base64,CROP{call}{index}"),
            ));
        }
        r#"{"ok":true}"#.to_string()
    }

    fn apply(&self, name: &str, arguments: &serde_json::Value) -> WriteOutcome {
        WriteOutcome::ungated(self.execute(name, arguments))
    }

    fn take_deferred_context(&self) -> Vec<DeferredContext> {
        std::mem::take(&mut *self.deferred.lock().unwrap())
    }
}

fn run(limit: usize) -> (Agent, Arc<RecordingModel>) {
    let model = Arc::new(RecordingModel {
        calls: AtomicUsize::new(0),
        tool_turns: 3,
        requests: Mutex::new(Vec::new()),
    });
    let mut runtime = LlmRuntime::new();
    runtime.register(DEFAULT_PROVIDER, model.clone());
    let registry = Arc::new(ToolRegistry::new());
    let _ = registry.register(ToolDefinition {
        name: "look".to_string(),
        description: "defers two crops per call".to_string(),
        parameters_schema: serde_json::json!({"type": "object"}),
        requires_approval: false,
        contract: ToolContract::ReadOnly,
        validate_args: false,
    });
    let agent = Agent::new(
        Session::new("sess-image-history"),
        runtime,
        ToolPipeline::new(registry, Arc::new(AutoApprovalPolicy)),
    );
    agent.set_tool_executor(Arc::new(CroppingExecutor {
        calls: AtomicUsize::new(0),
        deferred: Mutex::new(Vec::new()),
    }));
    agent.set_image_history_limit(limit);
    agent.followup("go");
    futures_executor::block_on(agent.run());
    (agent, model)
}

fn images_of(request: &LlmRequest) -> Vec<String> {
    request
        .messages
        .iter()
        .flat_map(|message| message.images.iter().cloned())
        .collect()
}

#[test]
fn without_a_limit_every_deferred_image_is_replayed() {
    let (agent, model) = run(0);
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 4);
    assert_eq!(images_of(&requests[3]).len(), 6, "three calls x two crops");
    assert!(agent.session().events().iter().all(|entry| !matches!(
        &entry.event,
        SessionEvent::CheckResult { check_id, .. } if check_id == "context:image_history"
    )));
}

#[test]
fn a_limit_keeps_the_most_recent_images_and_says_what_went() {
    let (agent, model) = run(3);
    let requests = model.requests.lock().unwrap();
    // Under the limit nothing changes.
    assert_eq!(images_of(&requests[1]).len(), 2);
    assert!(
        requests[1]
            .messages
            .iter()
            .all(|message| !message.content.contains("omitted"))
    );
    // Over the limit: the oldest crops leave the request, newest kept.
    let last = &requests[3];
    assert_eq!(
        images_of(last),
        vec![
            "data:image/png;base64,CROP11".to_string(),
            "data:image/png;base64,CROP20".to_string(),
            "data:image/png;base64,CROP21".to_string(),
        ],
        "the three most recent crops"
    );
    let first_crops = last
        .messages
        .iter()
        .find(|message| message.content.contains("crop 0-0"))
        .expect("the first crop message");
    assert!(
        first_crops.content.contains("2 image(s) omitted")
            && first_crops.content.contains("limited to the 3 most recent"),
        "{}",
        first_crops.content
    );
    assert!(first_crops.images.is_empty());
    // The message that kept one and lost one says so too.
    let second_crops = last
        .messages
        .iter()
        .find(|message| message.content.contains("crop 1-0"))
        .expect("the second crop message");
    assert_eq!(
        second_crops.images,
        vec!["data:image/png;base64,CROP11".to_string()]
    );
    assert!(second_crops.content.contains("1 image(s) omitted"));

    // One check result for the turn, carrying the counts.
    let checks: Vec<_> = agent
        .session()
        .events()
        .into_iter()
        .filter_map(|entry| match entry.event {
            SessionEvent::CheckResult {
                check_id, payload, ..
            } if check_id == "context:image_history" => Some(payload),
            _ => None,
        })
        .collect();
    assert_eq!(checks.len(), 1, "noted once per turn");
    assert_eq!(checks[0].as_ref().unwrap()["limit"], 3);

    // The session log still holds every image: the budget is a projection.
    let logged: Vec<String> = agent
        .session()
        .events()
        .into_iter()
        .filter_map(|entry| match entry.event {
            SessionEvent::UserMessage { images, .. } => Some(images),
            _ => None,
        })
        .flat_map(|images| {
            images
                .into_iter()
                .map(|source| match source {
                    nanobot_session::ImageSource::Url(url) => url,
                    other => panic!("unexpected image source {other:?}"),
                })
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(logged.len(), 6);
}
