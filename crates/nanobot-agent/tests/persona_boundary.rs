//! Framework default persona stays domain-neutral; products install theirs.

use std::sync::Arc;

use nanobot_agent::Agent;
use nanobot_llm::LlmRuntime;
use nanobot_session::Session;
use nanobot_tools::{AutoApprovalPolicy, ToolPipeline, ToolRegistry};

#[test]
fn default_persona_is_domain_neutral_and_product_persona_overrides() {
    let pipeline = ToolPipeline::new(
        Arc::new(ToolRegistry::new()),
        Arc::new(AutoApprovalPolicy),
    );
    let agent = Agent::new(Session::new("persona"), LlmRuntime::new(), pipeline);
    let prompt = agent.system_prompt();
    let lowered = prompt.to_ascii_lowercase();
    assert!(!lowered.contains("harn"), "{prompt}");
    assert!(!lowered.contains("cad"), "{prompt}");
    assert!(lowered.contains("tools"), "{prompt}");

    agent.set_persona("You are harn, a CAD design agent working on one open part document.");
    assert!(agent
        .system_prompt()
        .starts_with("You are harn, a CAD design agent"));
}
