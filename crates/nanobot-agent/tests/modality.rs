//! Model input modalities: a route that declares text-only input gets images
//! omitted with an inline note and one check result instead of an unsupported
//! provider request; an undeclared or image-capable route keeps them.

use std::sync::{Arc, Mutex};

use futures_util::stream;
use nanobot_agent::Agent;
use nanobot_llm::adapter::AdapterStream;
use nanobot_llm::{
    InputModality, LlmAdapter, LlmRequest, LlmRuntime, StreamChunk, DEFAULT_PROVIDER,
};
use nanobot_session::{Session, SessionEvent};
use nanobot_tools::{AutoApprovalPolicy, ToolPipeline, ToolRegistry};

struct RecordingModel {
    requests: Mutex<Vec<LlmRequest>>,
}

impl LlmAdapter for RecordingModel {
    fn stream(&self, request: LlmRequest) -> AdapterStream<'_> {
        self.requests.lock().unwrap().push(request);
        Box::pin(stream::iter(vec![Ok(StreamChunk::Text("ok".into()))]))
    }
}

fn run_with_turn(modalities: Vec<InputModality>) -> (Agent, Arc<RecordingModel>) {
    let model = Arc::new(RecordingModel {
        requests: Mutex::new(Vec::new()),
    });
    let mut runtime = LlmRuntime::new();
    runtime.register(DEFAULT_PROVIDER, model.clone());
    runtime.register_model_capabilities("look", DEFAULT_PROVIDER, "wire-look", modalities);
    let registry = Arc::new(ToolRegistry::new());
    let agent = Agent::new(
        Session::new("sess-modality"),
        runtime,
        ToolPipeline::new(registry, Arc::new(AutoApprovalPolicy)),
    );
    agent.set_model("look");
    agent.followup_with_image("describe this", "data:image/png;base64,AAAA");
    futures_executor::block_on(agent.run());
    (agent, model)
}

#[test]
fn a_text_only_route_omits_images_with_a_note_and_check() {
    let (agent, model) = run_with_turn(vec![InputModality::Text]);
    let requests = model.requests.lock().unwrap();
    assert_eq!(requests.len(), 1);
    let user = requests[0]
        .messages
        .iter()
        .find(|message| message.role == nanobot_llm::Role::User)
        .expect("user message");
    assert!(user.images.is_empty(), "the unsupported image part is omitted");
    assert!(
        user.content.contains("1 image(s) omitted")
            && user.content.contains("does not accept image input"),
        "the model is told the image was omitted: {}",
        user.content
    );

    let check = agent
        .session()
        .events()
        .into_iter()
        .find_map(|entry| match entry.event {
            SessionEvent::CheckResult {
                check_id,
                passed,
                details,
                payload,
                ..
            } if check_id == "model:input_modalities" => Some((passed, details, payload)),
            _ => None,
        })
        .expect("the modality check result");
    assert!(!check.0);
    assert!(check.1.contains("1 image(s) omitted"), "{}", check.1);
    assert_eq!(check.2.unwrap()["missing"], "image");
}

#[test]
fn an_image_capable_route_keeps_the_image() {
    let (_agent, model) = run_with_turn(vec![InputModality::Text, InputModality::Image]);
    let requests = model.requests.lock().unwrap();
    let user = requests[0]
        .messages
        .iter()
        .find(|message| message.role == nanobot_llm::Role::User)
        .expect("user message");
    assert_eq!(user.images, vec!["data:image/png;base64,AAAA".to_string()]);
    assert!(!user.content.contains("omitted"));
}

#[test]
fn an_undeclared_route_places_no_restriction() {
    let (agent, model) = run_with_turn(Vec::new());
    let requests = model.requests.lock().unwrap();
    let user = requests[0]
        .messages
        .iter()
        .find(|message| message.role == nanobot_llm::Role::User)
        .expect("user message");
    assert_eq!(user.images.len(), 1);
    assert!(agent
        .session()
        .events()
        .iter()
        .all(|entry| !matches!(
            &entry.event,
            SessionEvent::CheckResult { check_id, .. } if check_id == "model:input_modalities"
        )));
}
