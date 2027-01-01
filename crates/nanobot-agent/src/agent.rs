//! Agent handle and turn/step driver.
//!
//! The `Agent` handle is the primary interface for driving the agent loop.
//! It owns the session, LLM runtime, tool pipeline, inbox, and cancellation
//! token. The `run` method drives the turn/step loop.
//!
//! ## Turn/step loop
//!
//! ```text
//! turn/start -> pre-step waterfall -> step/start -> user/message
//!   -> assemble system+tools -> agent/request waterfall -> stream chunks
//!   -> assistant/message -> dispatch tools -> step/end
//!   -> (if tool debt or steering) next step
//!   -> (else) turn/end
//! ```
//!
//! ## Plan state machine
//!
//! The agent loop drives the plan lifecycle:
//! ```text
//! Proposed -> Executing -> Verifying -> Settled
//!                                \-> Contingent
//! ```
//!
//! A `propose_plan` tool call creates a plan in `Proposed`. When execution
//! tool calls follow, the plan auto-accepts to `Executing`. Before a turn is
//! allowed to end, the gate evaluates the declared intent against the
//! engine snapshot. Pass -> `Settled`. Fail -> the failing measurements go
//! back to the model as a steering message and the plan stays `Executing`;
//! once `MAX_VERIFY_RETRIES` is spent it becomes `Contingent`.

use crate::inbox::{Inbox, TurnMessage};
use crate::plan::{Plan, PlanState};
use nanobot_llm::{
    BlockAssembler, LlmRequest, LlmRuntime, Message, ToolCallRef, ToolDefinition,
};
use nanobot_session::{
    AttachmentRef, AttachmentStore, ImageSource, ProjectedMessage, Session, SessionEvent,
    TurnEndReason, derive_messages,
};
use nanobot_telemetry::{NoopTelemetryContext, SpanKind, SpanOptions, TelemetryContext};
use nanobot_tools::ToolPipeline;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

/// A product-defined restore point: the executor's own snapshot type, carried
/// opaquely so the framework can roll a plan or a rejected write back without
/// knowing what the engine captured.
pub trait RestorePoint: Send + Sync {
    /// Downcast support so the product can recover its own checkpoint type
    /// (the framework carries it opaquely).
    fn as_any(&self) -> &dyn std::any::Any;
    /// Moves the value out, for the product to consume on restore.
    fn into_any(self: Box<Self>) -> Box<dyn std::any::Any>;
}

/// One structural check the write gate recorded.
#[derive(Debug, Clone)]
pub struct WriteCheck {
    /// Stable invariant name (`adds_one_feature`, `document_unchanged`, ...).
    pub invariant: String,
    /// Whether the invariant held.
    pub passed: bool,
    /// Human-readable detail for the model.
    pub detail: String,
}

/// The result of a tool call that went through the write gate.
#[derive(Debug, Clone)]
pub struct WriteOutcome {
    /// The tool's own reply (the JSON string logged as `tool/result`).
    pub reply: String,
    /// Whether the write stood: verified, or no gate applies.
    pub accepted: bool,
    /// The structural checks the gate recorded.
    pub checks: Vec<WriteCheck>,
}

impl WriteOutcome {
    /// An ungated outcome: the tool ran and nothing was verified.
    pub fn ungated(reply: String) -> Self {
        Self { reply, accepted: true, checks: Vec::new() }
    }

    /// The checks that did not hold, in recorded order.
    pub fn failures(&self) -> impl Iterator<Item = &WriteCheck> {
        self.checks.iter().filter(|c| !c.passed)
    }

    /// One-line summary for the check panel and the audit trail.
    pub fn summary(&self) -> String {
        let passed = self.checks.iter().filter(|c| c.passed).count();
        format!("{}/{} write invariants held", passed, self.checks.len())
    }
}

/// Grades a plan's declared intent against the post-execution state.
///
/// The plan-verifier's verdict: the prose notes, the raw measurements the
/// checks recorded, and the scorer version that graded them — the regrade
/// surface: events carry the numbers, not just an
/// aggregate count.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct GradeVerdict {
    /// Advisory notes on an accepted grade; the failure prose on a rejected
    /// one.
    pub notes: Vec<String>,
    /// The raw per-check measurements (mm^3, IoU, ...), stamped onto the
    /// session's check_result event.
    pub measurements: std::collections::BTreeMap<String, f64>,
    /// The scorer version that produced the measurements, when the checks
    /// carry a versioned scoring contract.
    pub scorer_version: Option<String>,
}

impl GradeVerdict {
    /// A verdict carrying only prose (no measurements, no scorer stamp).
    pub fn from_notes(notes: Vec<String>) -> Self {
        GradeVerdict {
            notes,
            measurements: Default::default(),
            scorer_version: None,
        }
    }
}

/// The intent is the agent's own declaration (opaque to the framework — the
/// product parses it into whatever it needs). `Err` carries the failing
/// verdict, handed back to the model so it can act on what went wrong
/// rather than on an aggregate count.
pub trait PlanVerifier: Send + Sync {
    /// `Ok(verdict)` accepts (the notes are advisory); `Err(verdict)` rejects
    /// with the failing verdict.
    fn grade(&self, intent: &serde_json::Value) -> Result<GradeVerdict, GradeVerdict>;
}

/// A user-role message a tool asks the harness to append after its result:
/// a service notice or an image attachment. The agent queues it for the next
/// step, so it reaches both the transcript and the model without breaking the
/// tool-call/tool-result pairing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeferredContext {
    /// Text shown to the model and the user.
    pub content: String,
    /// Images carried by the message, in order: durable attachment references
    /// (preferred, resolved through the host's store) or inline data URLs.
    pub images: Vec<ImageSource>,
}

impl DeferredContext {
    /// A text-only deferred message.
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            images: Vec::new(),
        }
    }

    /// A deferred message carrying one inline image data URL (compatibility).
    pub fn with_image(content: impl Into<String>, image: impl Into<String>) -> Self {
        Self::with_images(content, vec![ImageSource::url(image)])
    }

    /// A deferred message carrying images (attachment refs or inline URLs).
    pub fn with_images(content: impl Into<String>, images: Vec<ImageSource>) -> Self {
        Self {
            content: content.into(),
            images,
        }
    }

    /// A deferred message carrying one durable attachment reference.
    pub fn with_attachment(content: impl Into<String>, attachment: AttachmentRef) -> Self {
        Self::with_images(content, vec![ImageSource::Attachment(attachment)])
    }
}

/// Trait for tool execution backends.
///
/// The agent logs tool calls to the session, then calls the executor
/// to run them. The executor returns the result string that gets logged
/// as a `ToolResult` event.
pub trait ToolExecutor: Send + Sync {
    /// Execute a tool call and return the result as a JSON string.
    fn execute(&self, name: &str, arguments: &serde_json::Value) -> String;

    /// A description of the subject this executor operates on, injected into
    /// the system prompt so the model knows what it is working with (for
    /// example, a product engine's current state and key measurements). `None`
    /// when there is nothing to describe.
    fn describe_subject(&self) -> Option<String> {
        let _ = self;
        None
    }

    /// Run a tool call under the write gate.
    ///
    /// The default bypasses the gate, which is correct for executors that
    /// cannot roll a write back. An executor that holds the subject can verify
    /// the tool kept its own promises and restore when it did not.
    fn apply(&self, name: &str, arguments: &serde_json::Value) -> WriteOutcome {
        WriteOutcome::ungated(self.execute(name, arguments))
    }

    /// Capture a restore point so a plan (or a rejected write) can be rolled
    /// back. `None` when the executor has no rollback-capable backend.
    fn checkpoint(&self) -> Option<Box<dyn RestorePoint>> {
        let _ = self;
        None
    }

    /// Restore a checkpoint captured by [`ToolExecutor::checkpoint`].
    ///
    /// The default is a no-op, which is correct for executors that cannot
    /// roll back.
    fn restore(&self, checkpoint: Box<dyn RestorePoint>) {
        let _ = checkpoint;
    }

    /// Context messages the last tool call wants appended after its result
    /// (service notices, screenshots/image attachments). The agent drains this
    /// after each execution and injects the messages as the next step's user
    /// message. Executors without deferred context answer an empty list.
    fn take_deferred_context(&self) -> Vec<DeferredContext> {
        Vec::new()
    }
}

/// The current state of the agent.
#[derive(Debug, Clone, PartialEq)]
pub enum AgentState {
    Idle,
    Running { turn: u32, step: u32 },
    AwaitingApproval,
    Cancelled,
}

/// What happened when a crash-interrupted call was replayed.
#[derive(Debug, Clone, PartialEq)]
pub enum ReplayOutcome {
    /// The call ran again. `success` is what the tool reported.
    Replayed {
        /// Whether the tool reported success.
        success: bool,
        /// The tool's reply.
        output: String,
    },
    /// The call could not be replayed (no executor, or the pipeline refused
    /// it). Its outcome is recorded as unknown so the session is still a valid
    /// turn.
    Unknown,
}

/// The agent handle: primary interface for driving the agent loop.
///
/// `Agent` is `Clone` (Arc internals). It is `Send + Sync`.
#[derive(Clone)]
pub struct Agent {
    inner: Arc<AgentInner>,
}

/// The `prompt/assemble` bridge: system prompt in, assembled system prompt out.
type PromptAssembler = Arc<dyn Fn(String) -> String + Send + Sync>;

struct AgentInner {
    session: Session,
    /// Swapped whole when the routes change, so a request in flight keeps the
    /// runtime it started with.
    llm: Mutex<Arc<LlmRuntime>>,
    tools: ToolPipeline,
    inbox: Inbox,
    turn_counter: AtomicU32,
    state: Mutex<AgentState>,
    tool_executor: Mutex<Option<Arc<dyn ToolExecutor>>>,
    /// The host's attachment store: user messages carrying references resolve
    /// them into image URLs for the model through it.
    attachment_store: Mutex<Option<Arc<dyn AttachmentStore>>>,
    current_plan: Mutex<Option<Plan>>,
    /// Document state at the moment the current plan began executing, so a
    /// rejection can roll the work back.
    plan_checkpoint: Mutex<Option<Box<dyn RestorePoint>>>,
    /// Session seq at the moment the current plan began executing; a rejection
    /// rewinds the log to it so the rolled-back work leaves the model history.
    plan_start_seq: Mutex<Option<u32>>,
    /// Hook the app layer uses to run the `prompt/assemble` waterfall, so
    /// skills can append their persona sections. The
    /// agent stays free of any plugin type.
    prompt_assembler: Mutex<Option<PromptAssembler>>,
    /// The product's standing instructions (the persona section of the system
    /// prompt). Absent -> [`PERSONA`], the built-in default. A product sets
    /// this so the framework carries no domain identity of its own.
    persona: Mutex<Option<String>>,
    /// The wire model id sent to the provider and recorded on `RequestHeader`.
    /// Absent -> `"default"`, which is also the adapter key: a product that
    /// talks to a real provider sets the real id so the record is truthful and
    /// the accounting can be attributed.
    model: Mutex<Option<String>>,
    /// The product's plan grader: grades the declared intent against the
    /// post-execution state. Absent -> a plan with an
    /// intent passes (nothing to check against).
    plan_verifier: Mutex<Option<Arc<dyn PlanVerifier>>>,
    /// The telemetry context the loop emits its spans through. The default
    /// records nothing, so instrumentation stays a *choice*: the kernel never
    /// drags a tracing backend into a consumer that did not ask for one.
    telemetry: Mutex<Arc<dyn TelemetryContext>>,
    /// The projected history above which the older turns are compacted.
    ///
    /// The projected history is what the model's context window sees, and a
    /// long negotiation grows it without bound. `0` disables compaction.
    compaction_threshold: Mutex<usize>,
    /// How many of the most recent images the model-visible history keeps.
    ///
    /// Every image a tool defers stays in the projected history and is sent
    /// again on each later request, so a long tool loop grows the request
    /// without bound. `0` (the default) keeps every image.
    image_history_limit: Mutex<usize>,
    /// Wall-clock deadline for one tool call, when the host set one.
    ///
    /// The turn timeout is a cooperative deadline on the agent's own thread:
    /// a tool whose call never returns (a wedged kernel operation) would
    /// block it forever. With a deadline set, the call runs on a worker
    /// thread and the agent stops waiting at the limit, records a structured
    /// `tool_timeout` result and continues; the abandoned call is left
    /// behind. `None` (the default) waits as long as the tool takes.
    tool_timeout: Mutex<Option<std::time::Duration>>,
}

/// The model id the agent uses when the product sets none: the
/// [`nanobot_llm::DEFAULT_PROVIDER`] adapter key, so a harness that registers
/// one adapter under `"default"` keeps working without a catalog.
const DEFAULT_MODEL: &str = nanobot_llm::DEFAULT_PROVIDER;

/// The log position of the first event of the earliest turn to keep.
///
/// Walks the turns newest-first, keeping them while they fit in
/// `keep_messages`, and returns the start of the oldest kept turn. `None` when
/// there is only one turn — compaction has nothing to split at.
///
/// Turn-aligned on purpose: a split inside a turn could leave a tool call
/// without its result in the kept half.
fn compaction_split(entries: &[nanobot_session::LogEntry], keep_messages: usize) -> Option<u32> {
    let turns = turn_message_counts(entries);
    if turns.len() < 2 {
        return None;
    }

    let mut kept = 0usize;
    let mut split = None;
    for (start, count) in turns.iter().rev() {
        // Always keep at least the newest turn, even if it alone is over budget.
        if kept > 0 && kept + count > keep_messages {
            break;
        }
        kept += count;
        split = Some(*start);
    }
    split
}

/// Projected message count per turn, oldest first: `(turn start seq, count)`.
fn turn_message_counts(entries: &[nanobot_session::LogEntry]) -> Vec<(u32, usize)> {
    let mut turns: Vec<(u32, usize)> = Vec::new();
    for entry in entries {
        if matches!(entry.event, SessionEvent::TurnStart { .. }) {
            turns.push((entry.seq, 0));
        }
        if let Some((_, count)) = turns.last_mut() {
            if projects_to_message(&entry.event) {
                *count += 1;
            }
        }
    }
    turns
}

/// Whether an event projects to a model-visible message.
fn projects_to_message(event: &SessionEvent) -> bool {
    matches!(
        event,
        SessionEvent::UserMessage { .. }
            | SessionEvent::AssistantMessage { .. }
            | SessionEvent::ToolCall { .. }
            | SessionEvent::ToolResult { .. }
            | SessionEvent::PlanRejected { .. }
    )
}

/// The first log position no live compaction already covers.
fn next_uncovered_seq(entries: &[nanobot_session::LogEntry]) -> u32 {
    entries
        .iter()
        .filter_map(|entry| match &entry.event {
            SessionEvent::CompactionEntry { to_seq, .. } => Some(*to_seq + 1),
            _ => None,
        })
        .max()
        .unwrap_or(0)
}

/// Project the messages of a log range.
fn derive_messages_in(
    entries: &[nanobot_session::LogEntry],
    from_seq: u32,
    to_seq: u32,
) -> Vec<ProjectedMessage> {
    derive_messages(
        &entries
            .iter()
            .filter(|entry| entry.seq >= from_seq && entry.seq <= to_seq)
            .cloned()
            .collect::<Vec<_>>(),
    )
}

/// Render projected messages as text for the summarizer.
fn render_messages(messages: &[ProjectedMessage]) -> String {
    messages
        .iter()
        .map(|message| match message {
            ProjectedMessage::System(text) => format!("[system] {text}"),
            ProjectedMessage::User { content, .. } => format!("[user] {content}"),
            ProjectedMessage::Assistant { content, .. } => format!("[assistant] {content}"),
            ProjectedMessage::ToolCall {
                name, arguments, ..
            } => format!("[tool call] {name} {arguments}"),
            ProjectedMessage::ToolResult { output, .. } => format!("[tool result] {output}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Carry the session's neutral reasoning blocks into the provider request.
fn to_llm_reasoning(blocks: &[nanobot_session::ReasoningBlock]) -> Vec<nanobot_llm::ReasoningBlock> {
    blocks
        .iter()
        .map(|block| nanobot_llm::ReasoningBlock {
            text: block.text.clone(),
            redacted: block.redacted,
            native: block.native.clone(),
        })
        .collect()
}

/// Parse a provider tool-call argument string. Models commonly emit an empty
/// string (or explicit `null`) for a no-argument tool; treating that as `{}`
/// lets the schema validate the call normally (zero-arg tools run, required
/// fields report `missing required property` instead of a root type error).
fn parse_tool_arguments(raw: &str) -> serde_json::Value {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "null" {
        return serde_json::Value::Object(serde_json::Map::new());
    }
    serde_json::from_str(trimmed).unwrap_or(serde_json::Value::Null)
}

/// Carry the provider's reasoning blocks into the session's neutral form.
fn to_session_reasoning(blocks: &[nanobot_llm::ReasoningBlock]) -> Vec<nanobot_session::ReasoningBlock> {
    blocks
        .iter()
        .map(|block| nanobot_session::ReasoningBlock {
            text: block.text.clone(),
            redacted: block.redacted,
            native: block.native.clone(),
        })
        .collect()
}

/// Fold consecutive tool calls and their results into an assistant message.
/// One provider response's calls are logged interleaved with their results;
/// collecting them here preserves the call order and lets them travel as one
/// assistant turn with the reasoning attached once.
fn drain_tool_run(
    iter: &mut std::iter::Peekable<std::vec::IntoIter<ProjectedMessage>>,
    assistant: &mut Message,
    results: &mut Vec<Message>,
) {
    while let Some(next) = iter.peek() {
        match next {
            ProjectedMessage::ToolCall {
                id,
                name,
                arguments,
                ..
            } => {
                assistant.tool_calls.push(ToolCallRef {
                    id: id.clone(),
                    name: name.clone(),
                    arguments: arguments.to_string(),
                });
                iter.next();
            }
            ProjectedMessage::ToolResult { id, output, .. } => {
                results.push(Message::tool_result(id.clone(), output.clone()));
                iter.next();
            }
            _ => break,
        }
    }
}

/// Convert the wire accounting type into the session's.
///
/// The two types are separate on purpose: `nanobot-llm` owns the provider
/// vocabulary (and must stay below `nanobot-session` in the dependency order),
/// while `nanobot-session` owns the neutral, provider-free event vocabulary.
/// The conversion therefore lives here, in the one crate that depends on both.
fn to_session_usage(usage: nanobot_llm::Usage) -> nanobot_session::Usage {
    nanobot_session::Usage {
        prompt_tokens: usage.prompt_tokens,
        completion_tokens: usage.completion_tokens,
        total_tokens: usage.total_tokens,
    }
}

/// How many steps one turn may take before it is cut off.
///
/// A model that keeps emitting tool calls must not be able to hang the
/// session; the turn ends with [`TurnEndReason::MaxSteps`] instead.
const MAX_STEPS: u32 = 50;

/// How many times a failed plan verification is handed back to the model
/// before the plan is left `Contingent` for a human.
const MAX_VERIFY_RETRIES: u32 = 2;

/// The projected history above which the older turns are compacted, by default.
///
/// Generous on purpose: compaction trades detail for a bounded context, so it
/// should only engage on a genuinely long session. A product tunes it with
/// [`Agent::set_compaction_threshold`].
pub const DEFAULT_COMPACTION_THRESHOLD: usize = 400;

/// The instruction the summarizer gets.
const COMPACT_PROMPT: &str = "You are compressing an earlier part of a work \
session. Write a compact but complete summary of the goal, the decisions made, \
the assumptions recorded and the verification results so far. Preserve \
concrete values and anything still open. Do not add new decisions.";

/// How many tokens the summary may take.
const COMPACT_MAX_TOKENS: u32 = 1024;

/// What the plan gate decided at the end of a step.
#[derive(Debug, Clone)]
enum PlanVerdict {
    /// No plan was awaiting verification.
    NoPlan,
    /// The plan's criteria held; it is settled and closed.
    Passed,
    /// The plan's criteria did not hold.
    Failed {
        /// The failing measurements, one line each.
        diagnostics: Vec<String>,
        /// Whether the plan was left `Executing` for another attempt.
        retry_allowed: bool,
    },
}

/// The built-in persona, used when the product supplies none.
///
/// This is deliberately domain-neutral: a harness product installs its own
/// standing instructions with [`Agent::set_persona`], because the domain
/// identity belongs to the product.
const PERSONA: &str = "\
You are an agent working on the user's task through the provided tools.
Change the environment only by calling tools, and never invent results you
did not observe. Inspect before you write; a tool that fails returns an error
describing why — read it and act on it rather than repeating the same call.
";

/// The `propose_plan` tool definition the agent advertises to the model.
///
/// The agent loop owns this tool (it never reaches the engine), so the agent
/// also owns its advertisement: without it the model cannot discover the tool
/// and the plan state machine would be unreachable.
fn plan_tool_definition() -> nanobot_tools::ToolDefinition {
    nanobot_tools::ToolDefinition {
        name: "propose_plan".to_string(),
        description: "Propose a plan before executing it. Declare the steps and, \
                      optionally, the design intent the finished result must satisfy."
            .to_string(),
        parameters_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "plan_id": {"type": "string"},
                "summary": {"type": "string"},
                "steps": {"type": "array", "items": {"type": "object"}},
                "clarify": {"type": "boolean"},
                "questions": {"type": "array", "items": {"type": "string"}},
                "intent": {
                    "type": "object",
                    "properties": {
                        "intent": {"type": "string"},
                        "acceptance": {"type": "array", "items": {"type": "object"}}
                    },
                    "required": ["intent", "acceptance"]
                }
            },
            "required": ["summary"]
        }),
        requires_approval: false,
        contract: nanobot_tools::ToolContract::ReadOnly,
        validate_args: false,
    }
}

impl Agent {
    /// Create a new agent with the given session, LLM runtime, and tool pipeline.
    pub fn new(session: Session, llm: LlmRuntime, tools: ToolPipeline) -> Self {
        // Advertise the agent-owned `propose_plan` tool so the model can emit
        // it. A duplicate registration is ignored: the caller may have already
        // registered its own definition.
        let _ = tools.registry().register(plan_tool_definition());

        Self {
            inner: Arc::new(AgentInner {
                session,
                llm: Mutex::new(Arc::new(llm)),
                tools,
                inbox: Inbox::new(),
                turn_counter: AtomicU32::new(0),
                state: Mutex::new(AgentState::Idle),
                tool_executor: Mutex::new(None),
                attachment_store: Mutex::new(None),
                current_plan: Mutex::new(None),
                plan_checkpoint: Mutex::new(None),
                plan_start_seq: Mutex::new(None),
                prompt_assembler: Mutex::new(None),
                persona: Mutex::new(None),
                model: Mutex::new(None),
                plan_verifier: Mutex::new(None),
                telemetry: Mutex::new(Arc::new(NoopTelemetryContext)),
                compaction_threshold: Mutex::new(DEFAULT_COMPACTION_THRESHOLD),
                image_history_limit: Mutex::new(0),
                tool_timeout: Mutex::new(None),
            }),
        }
    }

    /// Install the `prompt/assemble` hook.
    ///
    /// The hook receives the assembled system prompt and returns it with the
    /// plugin sections appended. The app layer bridges this to the
    /// `nanobot-cordis` waterfall so skill manifests contribute (design 14.2);
    /// the agent itself knows nothing about skills.
    pub fn set_prompt_assembler<F>(&self, assembler: F)
    where
        F: Fn(String) -> String + Send + Sync + 'static,
    {
        *self.inner.prompt_assembler.lock().unwrap() = Some(Arc::new(assembler));
    }

    /// Set the product's standing instructions (the persona section).
    ///
    /// The persona is the *first* section of the system prompt: the domain
    /// identity ("you are a chip design agent working on one open design"),
    /// followed by what the product wants the model to treat as its job.
    /// Unset, the built-in default ([`PERSONA`]) is used. Skills and the
    /// prompt assembler still append after it, so this replaces the identity
    /// only — it does not disable plugin contributions.
    pub fn set_persona(&self, persona: impl Into<String>) {
        *self.inner.persona.lock().unwrap() = Some(persona.into());
    }

    /// Set the model id the agent routes.
    ///
    /// The id is resolved through the runtime's [`ModelCatalog`]: a catalog
    /// entry wins (routing to its provider, asking it for its wire model);
    /// without one, the id is the wire model and routes to the `default`
    /// adapter. Unset, the agent asks for [`DEFAULT_MODEL`] — the adapter key
    /// a harness registers its single adapter under.
    pub fn set_model(&self, model: impl Into<String>) {
        *self.inner.model.lock().unwrap() = Some(model.into());
    }

    /// The model id requests are made with (the configured id, or the default).
    fn model_id(&self) -> String {
        self.inner
            .model
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| DEFAULT_MODEL.to_string())
    }

    /// The wire model id: what the provider is actually asked for, and what
    /// `RequestHeader` records.
    ///
    /// A catalog route may name a different wire model than the id the agent
    /// was given (an alias), so the runtime's resolution is the truth.
    fn wire_model(&self) -> String {
        let id = self.model_id();
        self.llm().resolve(&id).map(|route| route.model).unwrap_or(id)
    }

    /// The runtime requests are routed through, as it is now.
    fn llm(&self) -> Arc<LlmRuntime> {
        self.inner.llm.lock().unwrap().clone()
    }

    /// Changes the runtime's adapters and routes after assembly: how a model
    /// the user configured while the agent was alive becomes routable. A
    /// request already in flight finishes on the runtime it started with.
    pub fn update_llm(&self, change: impl FnOnce(&mut LlmRuntime)) {
        let mut slot = self.inner.llm.lock().unwrap();
        let mut next = LlmRuntime::clone(&slot);
        change(&mut next);
        *slot = Arc::new(next);
    }

    /// Set the plan verifier (the product's intent grader). Without one, a
    /// plan that declares an intent passes — there is nothing to check against.
    pub fn set_plan_verifier(&self, verifier: Arc<dyn PlanVerifier>) {
        *self.inner.plan_verifier.lock().unwrap() = Some(verifier);
    }

    /// Set the telemetry context the loop emits its spans through.
    ///
    /// The default is the no-op context: `agent.turn`, `agent.step`,
    /// `tool.execute` and `provider.request` spans are then dropped on the
    /// floor. A consumer that wants them implements [`TelemetryContext`]
    /// (bridging into its own tracing stack) and installs it here.
    pub fn set_telemetry(&self, telemetry: Arc<dyn TelemetryContext>) {
        *self.inner.telemetry.lock().unwrap() = telemetry;
    }

    /// The telemetry context, cloned so the loop can hold it across an `.await`
    /// without keeping the lock guard alive.
    fn telemetry(&self) -> Arc<dyn TelemetryContext> {
        self.inner.telemetry.lock().unwrap().clone()
    }

    /// The system prompt the model receives this turn.
    ///
    /// Exposed so a caller can show or assert on the context the model is
    /// given; the loop builds it once per turn from the same function.
    pub fn system_prompt(&self) -> String {
        self.build_system_prompt()
    }

    /// Assemble the turn's system prompt.
    ///
    /// The subject section is what the model would otherwise have no way to
    /// know: the product's current state and key measurements. The check
    /// section carries the latest verdicts so the model can see what already
    /// failed.
    fn build_system_prompt(&self) -> String {
        // The persona comes from the product when it set one; the built-in
        // default is a fallback, not a framework opinion about the domain.
        let mut prompt = self
            .inner
            .persona
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| PERSONA.to_string());

        let executor = self.inner.tool_executor.lock().unwrap().clone();
        if let Some(subject) = executor.as_ref().and_then(|e| e.describe_subject()) {
            prompt.push_str("\n## Current subject\n");
            prompt.push_str(&subject);
            prompt.push('\n');
        }

        // The latest verdict per check, so a failure is not silently repeated.
        let mut checks: Vec<(String, String)> = Vec::new();
        for entry in self.inner.session.events() {
            if let SessionEvent::CheckResult {
                check_id,
                passed,
                details,
                ..
            } = &entry.event
            {
                let verdict = format!(
                    "- {check_id}: {} ({details})",
                    if *passed { "pass" } else { "FAIL" }
                );
                match checks.iter_mut().find(|(id, _)| id == check_id) {
                    Some(existing) => existing.1 = verdict,
                    None => checks.push((check_id.clone(), verdict)),
                }
            }
        }
        if !checks.is_empty() {
            prompt.push_str("\n## Latest checks\n");
            for (_, verdict) in &checks {
                prompt.push_str(verdict);
                prompt.push('\n');
            }
        }

        match self.inner.prompt_assembler.lock().unwrap().clone() {
            Some(assembler) => assembler(prompt),
            None => prompt,
        }
    }

    /// Set the tool executor (called after construction to avoid circular deps).
    pub fn set_tool_executor(&self, executor: Arc<dyn ToolExecutor>) {
        *self.inner.tool_executor.lock().unwrap() = Some(executor);
    }

    /// Inject the host's attachment store. User messages carrying durable
    /// attachment references resolve them through it when projected into a
    /// model request; without a store those references are skipped.
    pub fn set_attachment_store(&self, store: Arc<dyn AttachmentStore>) {
        *self.inner.attachment_store.lock().unwrap() = Some(store);
    }

    /// The attachment store currently injected, if any.
    pub fn attachment_store(&self) -> Option<Arc<dyn AttachmentStore>> {
        self.inner.attachment_store.lock().unwrap().clone()
    }

    /// Get the session.
    pub fn session(&self) -> &Session {
        &self.inner.session
    }

    /// Get the current agent state.
    pub fn state(&self) -> AgentState {
        self.inner.state.lock().unwrap().clone()
    }

    /// Send a followup message that will start a new turn.
    pub fn followup(&self, message: impl Into<String>) {
        self.inner.inbox.push_turn(message.into());
    }

    /// Send a followup message carrying an image, which starts a new turn.
    ///
    /// The image is a data URL (`data:image/png;base64,...`); the model sees it
    /// as a multi-part user message, which is how an image reaches the agent.
    pub fn followup_with_image(
        &self,
        message: impl Into<String>,
        image: impl Into<String>,
    ) {
        self.followup_with_images(message, vec![ImageSource::url(image)]);
    }

    /// Send a followup message carrying several images (attachment references
    /// or inline URLs), which starts a new turn.
    pub fn followup_with_images(
        &self,
        message: impl Into<String>,
        images: Vec<ImageSource>,
    ) {
        self.inner
            .inbox
            .push_turn(crate::inbox::TurnMessage::with_images(message, images));
    }

    /// Resolve a projected user message's images into model-consumable URLs
    /// through the injected attachment store.
    fn project_user_message(&self, content: String, images: Vec<ImageSource>) -> Message {
        let store = self.inner.attachment_store.lock().unwrap().clone();
        let mut urls = Vec::new();
        for image in images {
            match image {
                ImageSource::Url(url) => urls.push(url),
                ImageSource::Attachment(reference) => {
                    let Some(store) = store.as_ref() else {
                        continue;
                    };
                    if let Ok(Some(url)) = store.url(&reference) {
                        urls.push(url);
                    }
                }
            }
        }
        if urls.is_empty() {
            Message::user(content)
        } else {
            Message::user_with_images(content, urls)
        }
    }

    /// Convert projected session history into provider messages.
    ///
    /// The session projection emits one `ToolCall` entry per call, carrying
    /// the response's reasoning on each, so UI and tests can read calls
    /// individually. The provider wire expects one assistant message holding
    /// all calls of a response, its reasoning replayed once, followed by the
    /// results. Coalesce each assistant/tool run so parallel calls stay
    /// parallel and reasoning is not duplicated per call.
    fn project_llm_messages(&self, projected: Vec<ProjectedMessage>) -> Vec<Message> {
        let mut messages = Vec::new();
        let mut iter = projected.into_iter().peekable();
        while let Some(message) = iter.next() {
            match message {
                ProjectedMessage::User { content, images } => {
                    messages.push(self.project_user_message(content, images));
                }
                ProjectedMessage::System(content) => messages.push(Message::system(content)),
                ProjectedMessage::Assistant { content, reasoning } => {
                    let mut assistant = Message::assistant(content)
                        .with_reasoning(to_llm_reasoning(&reasoning));
                    if matches!(iter.peek(), Some(ProjectedMessage::ToolCall { .. })) {
                        let mut results = Vec::new();
                        drain_tool_run(&mut iter, &mut assistant, &mut results);
                        messages.push(assistant);
                        messages.extend(results);
                    } else {
                        messages.push(assistant);
                    }
                }
                ProjectedMessage::ToolCall {
                    id,
                    name,
                    arguments,
                    reasoning,
                } => {
                    // A reasoning-only response has no projected Assistant
                    // entry; its reasoning rides the first call.
                    let mut assistant = Message::assistant("")
                        .with_reasoning(to_llm_reasoning(&reasoning));
                    assistant.tool_calls.push(ToolCallRef {
                        id,
                        name,
                        arguments: arguments.to_string(),
                    });
                    let mut results = Vec::new();
                    drain_tool_run(&mut iter, &mut assistant, &mut results);
                    messages.push(assistant);
                    messages.extend(results);
                }
                ProjectedMessage::ToolResult { id, output, .. } => {
                    messages.push(Message::tool_result(id, output));
                }
            }
        }
        messages
    }

    /// Send a steering message that will inject into the current step.
    pub fn steer(&self, message: impl Into<String>) {
        self.inner.inbox.push_step(message.into());
    }

    /// Cancel the current turn.
    pub fn cancel(&self) {
        *self.inner.state.lock().unwrap() = AgentState::Cancelled;
    }

    /// Propose a plan: create it in `Proposed` state, emit `PlanProposed`,
    /// and store it as the current plan.
    ///
    /// Called when the model emits a `propose_plan` tool call.
    pub fn propose_plan(
        &self,
        plan_id: impl Into<String>,
        summary: impl Into<String>,
        steps: serde_json::Value,
        intent: Option<serde_json::Value>,
    ) {
        let mut plan = Plan::new(plan_id, summary, steps);
        if let Some(intent) = intent {
            plan = Plan::with_intent(
                plan.plan_id.clone(),
                plan.summary.clone(),
                plan.steps.clone(),
                intent,
            );
        }

        let proposal = nanobot_session::PlanProposal {
            plan_id: plan.plan_id.clone(),
            summary: plan.summary.clone(),
        };

        self.inner
            .session
            .append(SessionEvent::PlanProposed { plan: proposal });

        *self.inner.current_plan.lock().unwrap() = Some(plan);
    }

    /// Request clarification: create a plan in `Clarify` state, emit
    /// `PlanClarify`, and store it as the current plan (design 14.3).
    ///
    /// Called when the model needs more information before proposing.
    pub fn clarify_plan(&self, plan_id: impl Into<String>, questions: &[String]) {
        let plan_id = plan_id.into();
        let mut plan = Plan::new(plan_id.clone(), "", serde_json::Value::Null);
        plan.request_clarification();

        self.inner.session.append(SessionEvent::PlanClarify {
            plan_id: plan_id.clone(),
            questions: questions.to_vec(),
        });

        *self.inner.current_plan.lock().unwrap() = Some(plan);
    }

    /// Accept the current plan: close it and record the acceptance
    /// (the decision bar's Accept).
    ///
    /// Returns whether a plan was open.
    pub fn accept_plan(&self) -> bool {
        let plan_id = {
            let mut guard = self.inner.current_plan.lock().unwrap();
            match guard.as_mut() {
                Some(p) => {
                    let id = p.plan_id.clone();
                    *guard = None;
                    id
                }
                None => return false,
            }
        };

        self.inner
            .session
            .append(SessionEvent::PlanAccepted { plan_id });
        *self.inner.plan_checkpoint.lock().unwrap() = None;
        *self.inner.plan_start_seq.lock().unwrap() = None;
        true
    }

    /// Reject the current plan: roll the work back and close the plan
    /// (the decision bar's Reject).
    ///
    /// The document is restored to the plan's starting checkpoint and the log
    /// is rewound to the plan's starting seq, so the rolled-back work leaves
    /// the model's projected history too. Emits `PlanRejected`, which *is*
    /// model-visible — the model needs to know the plan was rejected and why.
    ///
    /// Returns whether a plan was open.
    pub fn reject_plan(&self, reason: impl Into<String>) -> bool {
        let plan_id = {
            let mut guard = self.inner.current_plan.lock().unwrap();
            match guard.as_mut() {
                Some(p) => {
                    let id = p.plan_id.clone();
                    *guard = None;
                    id
                }
                None => return false,
            }
        };

        // Rewind the document first, then the log: the truncation drops the
        // tool-call events whose effects the restore just undid.
        if let Some(checkpoint) = self.inner.plan_checkpoint.lock().unwrap().take() {
            if let Some(executor) = self.inner.tool_executor.lock().unwrap().as_ref() {
                executor.restore(checkpoint);
            }
        }
        if let Some(seq) = self.inner.plan_start_seq.lock().unwrap().take() {
            self.inner.session.truncate_to(seq);
        }

        self.inner.session.append(SessionEvent::PlanRejected {
            plan_id,
            reason: reason.into(),
        });
        true
    }

    /// Send the current plan back to `Drafting`, keeping its context
    /// (the decision bar's Modify).
    ///
    /// The next `propose_plan` replaces it. Returns whether a plan was open.
    pub fn modify_plan(&self) -> bool {
        let mut guard = self.inner.current_plan.lock().unwrap();
        match guard.as_mut() {
            Some(p) => {
                p.restart_drafting();
                true
            }
            None => false,
        }
    }

    /// Handle a `propose_plan` tool call: parse arguments and create a plan.
    ///
    /// Returns the synthetic tool result string.
    fn handle_propose_plan(&self, args: &serde_json::Value) -> String {
        let plan_id = args
            .get("plan_id")
            .and_then(|v| v.as_str())
            .unwrap_or("plan_0")
            .to_string();
        let summary = args
            .get("summary")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let steps = args
            .get("steps")
            .cloned()
            .unwrap_or(serde_json::Value::Null);

        // The intent is the agent's own declaration, carried as an opaque JSON
        // value: the product's plan verifier parses it into its own checks.
        let intent = args.get("intent").cloned();

        // Check for clarification request (design 14.3: Drafting-stage Clarify).
        let clarify = args
            .get("clarify")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        if clarify {
            let questions: Vec<String> = args
                .get("questions")
                .and_then(|q| q.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(String::from))
                        .collect()
                })
                .unwrap_or_default();
            self.clarify_plan(plan_id, &questions);
            return serde_json::json!({
                "ok": true,
                "plan_status": "clarify",
                "questions": questions
            })
            .to_string();
        }

        self.propose_plan(plan_id, summary, steps, intent);

        serde_json::json!({
            "ok": true,
            "plan_status": "proposed"
        })
        .to_string()
    }

    /// Log a tool call that never executed, and why.
    ///
    /// A refused call is still an event: the model has to know the call did
    /// not happen, and the audit trail has to carry the refusal.
    fn log_unexecuted_call(
        &self,
        id: &str,
        name: &str,
        args: &serde_json::Value,
        seq: u32,
        code: &str,
        detail: &str,
    ) {
        self.inner.session.append(SessionEvent::ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: args.clone(),
            seq,
        });
        self.inner.session.append(SessionEvent::ToolResult {
            id: id.to_string(),
            success: false,
            output: serde_json::json!({
                "ok": false,
                "error": {"code": code, "detail": detail}
            })
            .to_string(),
        });
    }

    /// Run a tool call that cleared the gate, and log the call and its result.
    ///
    /// Shared by the turn loop and by crash-recovery replay, so a replayed call
    /// is logged exactly like one the model just asked for.
    fn execute_and_log(
        &self,
        executor: &Arc<dyn ToolExecutor>,
        id: &str,
        name: &str,
        args: &serde_json::Value,
        seq: u32,
    ) -> (bool, String) {
        // Announce the check, then execute the tool call under its contract. A
        // rejected write has already been rolled back, so the document carries
        // no trace of it.
        let check_id = format!("write:{name}");
        self.inner
            .session
            .append(SessionEvent::CheckRun { check_id: check_id.clone() });

        let outcome = match self.tool_timeout() {
            None => executor.apply(name, args),
            Some(limit) => {
                let (tx, rx) = std::sync::mpsc::channel();
                let worker = Arc::clone(executor);
                let call_name = name.to_string();
                let call_args = args.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(worker.apply(&call_name, &call_args));
                });
                match rx.recv_timeout(limit) {
                    Ok(outcome) => outcome,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => WriteOutcome {
                        reply: serde_json::json!({
                            "ok": false,
                            "error": {
                                "code": "tool_timeout",
                                "detail": format!(
                                    "tool `{name}` did not return within {}s and was abandoned;                                      its result is unknown — verify the state before relying on it",
                                    limit.as_secs_f64()
                                ),
                            }
                        })
                        .to_string(),
                        accepted: false,
                        checks: Vec::new(),
                    },
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => WriteOutcome {
                        reply: serde_json::json!({
                            "ok": false,
                            "error": {
                                "code": "tool_panicked",
                                "detail": format!("tool `{name}` ended without a result"),
                            }
                        })
                        .to_string(),
                        accepted: false,
                        checks: Vec::new(),
                    },
                }
            }
        };
        self.inner.session.append(SessionEvent::ToolCall {
            id: id.to_string(),
            name: name.to_string(),
            arguments: args.clone(),
            seq,
        });

        let success = outcome.accepted && !outcome.reply.contains("\"ok\":false");
        // Post-execute waterfall (design 14.1): lightweight verification hook
        // after the tool has run.
        let post = self.inner.tools.post_execute(name, &outcome.reply);
        let (output, check_details) = if outcome.accepted {
            match post {
                nanobot_tools::PostExecuteResult::Accept => {
                    (outcome.reply.clone(), outcome.summary())
                }
                nanobot_tools::PostExecuteResult::Block(reason) => (
                    serde_json::json!({"ok":false,"error":{"code":"post_blocked","detail":reason}})
                        .to_string(),
                    outcome.summary(),
                ),
            }
        } else {
            let failures: Vec<String> = outcome
                .failures()
                .map(|f| format!("{}: {}", f.invariant, f.detail))
                .collect();
            let output = if failures.is_empty() {
                // The executor refused the call without recording a gate
                // invariant (a tool error or a human rejection): its own
                // structured reply is the model-visible explanation and must
                // not be overwritten with an empty write_rejected.
                outcome.reply.clone()
            } else {
                // The write was rolled back; tell the model why.
                let detail = failures.join("; ");
                serde_json::json!({
                    "ok": false,
                    "error": { "code": "write_rejected", "detail": detail }
                })
                .to_string()
            };
            (output, outcome.summary())
        };
        self.inner.session.append(SessionEvent::ToolResult {
            id: id.to_string(),
            success,
            output: output.clone(),
        });

        // The verdict lands in the check panel (the app projects `CheckResult`
        // into its check items).
        self.inner.session.append(SessionEvent::CheckResult {
            check_id,
            passed: outcome.accepted,
            // The write gate carries no versioned scoring contract, so the
            // regrade surface stays empty here.
            measurements: std::collections::BTreeMap::new(),
            scorer_version: None,
            // The invariants the gate recorded, in full: this is what lets a
            // check panel or an agent filter on the failing invariant instead of
            // reading the summary.
            payload: Some(serde_json::json!({
                "invariants": outcome
                    .checks
                    .iter()
                    .map(|check| serde_json::json!({
                        "invariant": check.invariant,
                        "passed": check.passed,
                        "detail": check.detail,
                    }))
                    .collect::<Vec<_>>(),
            })),
            details: check_details,
        });

        (success, output)
    }

    /// Re-execute a tool call the log recorded but never answered.
    ///
    /// Crash recovery: a call whose result was lost to a crash is re-run when
    /// the harness judged it safe to replay, and its answer is appended so the
    /// session is a valid turn again. The call goes through the same gate as a
    /// live one, so a refusal is logged rather than silently skipped.
    pub fn replay_call(
        &self,
        id: &str,
        name: &str,
        arguments: &serde_json::Value,
    ) -> ReplayOutcome {
        let seq = self.inner.session.next_seq();
        match self.inner.tools.pre_execute(name, arguments) {
            nanobot_tools::PreExecuteResult::Allow(args) => {
                let executor = self.inner.tool_executor.lock().unwrap().clone();
                let Some(executor) = executor else {
                    self.log_unexecuted_call(
                        id,
                        name,
                        arguments,
                        seq,
                        "no_executor",
                        "no tool executor is wired",
                    );
                    return ReplayOutcome::Unknown;
                };
                let (success, output) = self.execute_and_log(&executor, id, name, &args, seq);
                ReplayOutcome::Replayed { success, output }
            }
            nanobot_tools::PreExecuteResult::Deny(reason) => {
                self.log_unexecuted_call(id, name, arguments, seq, "tool_denied", &reason);
                ReplayOutcome::Unknown
            }
        }
    }

    /// The projected history above which the older turns are compacted.
    ///
    /// `0` disables compaction. See [`Agent::compact_history`].
    pub fn compaction_threshold(&self) -> usize {
        *self.inner.compaction_threshold.lock().unwrap()
    }

    /// Set the projected-history threshold for compaction.
    ///
    /// `0` disables it. The default is [`DEFAULT_COMPACTION_THRESHOLD`].
    pub fn set_compaction_threshold(&self, max_messages: usize) {
        *self.inner.compaction_threshold.lock().unwrap() = max_messages;
    }

    /// How many of the most recent images the model-visible history keeps.
    ///
    /// `0` (the default) keeps every image. See
    /// [`Agent::set_image_history_limit`].
    pub fn image_history_limit(&self) -> usize {
        *self.inner.image_history_limit.lock().unwrap()
    }

    /// Bound the images the model's context window carries to the `limit`
    /// most recent ones.
    ///
    /// Every image a tool defers (a crop, a render) stays in the projected
    /// history and is sent again on each later request of the turn, so a
    /// long tool loop grows the request without bound. With a limit set,
    /// the oldest images beyond it leave the request; the user message that
    /// carried them says how many went, so the model knows what it can no
    /// longer see, and one `context:image_history` check result records the
    /// omission per turn. The session log keeps every image — this is a
    /// projection budget, like compaction, not a rewrite — and nothing
    /// changes while the history is under the limit.
    pub fn set_image_history_limit(&self, limit: usize) {
        *self.inner.image_history_limit.lock().unwrap() = limit;
    }

    /// The per-tool-call wall-clock deadline, when one is set.
    pub fn tool_timeout(&self) -> Option<std::time::Duration> {
        *self.inner.tool_timeout.lock().unwrap()
    }

    /// Bound one tool call to `timeout` (the default, `None`, waits for the
    /// tool). The call runs on a worker thread; past the limit the agent
    /// records a `tool_timeout` error result and continues, leaving the
    /// abandoned thread behind. This is the one deadline that can cut a tool
    /// which never returns, since the turn timeout only runs between steps.
    pub fn set_tool_timeout(&self, timeout: Option<std::time::Duration>) {
        *self.inner.tool_timeout.lock().unwrap() = timeout;
    }

    /// Apply [`Agent::set_image_history_limit`] to a request: drop the
    /// oldest images beyond the limit, oldest message first, and note the
    /// omission on each user message that lost some. Returns how many
    /// images went.
    fn apply_image_history_limit(&self, messages: &mut [Message]) -> usize {
        let limit = self.image_history_limit();
        if limit == 0 {
            return 0;
        }
        let total: usize = messages.iter().map(|message| message.images.len()).sum();
        let mut to_drop = total.saturating_sub(limit);
        if to_drop == 0 {
            return 0;
        }
        let omitted = to_drop;
        for message in messages.iter_mut() {
            if to_drop == 0 {
                break;
            }
            let drop = message.images.len().min(to_drop);
            if drop == 0 {
                continue;
            }
            message.images.drain(..drop);
            to_drop -= drop;
            if message.role == nanobot_llm::Role::User {
                message.content.push_str(&format!(
                    "\n\n[{drop} image(s) omitted: the image history is limited to the {limit} most \
                     recent]"
                ));
            }
        }
        omitted
    }

    /// Compact the older turns of the model history into a `CompactionEntry`.
    ///
    /// The projected history is what the model's context window sees, and a
    /// long negotiation grows it without bound. Compaction asks the model to
    /// summarize the older turns and records that summary as a
    /// [`SessionEvent::CompactionEntry`], which [`Session::derive_messages`]
    /// then emits in place of the covered events. The log keeps every event —
    /// compaction is a projection record, not a rewrite — so the audit trail
    /// and the UI replay are unaffected.
    ///
    /// Returns whether a compaction was recorded. Nothing happens when the
    /// history is under the threshold, when there is no turn boundary to split
    /// at, or when the summarizer returns nothing.
    pub async fn compact_history(&self) -> bool {
        let threshold = self.compaction_threshold();
        if threshold == 0 {
            return false;
        }

        let entries = self.inner.session.events();
        if derive_messages(&entries).len() <= threshold {
            return false;
        }

        // Keep the newest turns that fit in half the threshold, so a session
        // always has room to grow before the next compaction.
        let Some(split) = compaction_split(&entries, threshold / 2) else {
            return false;
        };
        let from_seq = next_uncovered_seq(&entries);
        if from_seq >= split {
            // Everything up to the split is already covered.
            return false;
        }
        let to_seq = split - 1;

        let older = derive_messages_in(&entries, from_seq, to_seq);
        if older.is_empty() {
            return false;
        }
        let Some(summary) = self.summarize(&older).await else {
            return false;
        };

        self.inner.session.append(SessionEvent::CompactionEntry {
            from_seq,
            to_seq,
            summary,
        });
        true
    }

    /// Ask the model to summarize `older` into one message.
    async fn summarize(&self, older: &[ProjectedMessage]) -> Option<String> {
        let model_id = self.model_id();
        let request = LlmRequest {
            model: self.wire_model(),
            messages: vec![
                Message::system(COMPACT_PROMPT),
                Message::user(render_messages(older)),
            ],
            tools: vec![],
            temperature: None,
            max_tokens: Some(COMPACT_MAX_TOKENS),
        };

        let llm = self.llm();
        let mut stream = llm.stream_model(&model_id, request);
        let mut assembler = BlockAssembler::new();
        use futures_util::StreamExt;
        while let Some(item) = stream.next().await {
            match item {
                Ok(chunk) => {
                    assembler.push(chunk);
                }
                Err(_) => return None,
            }
        }
        assembler
            .finish()
            .map(|block| block.text)
            .filter(|text| !text.trim().is_empty())
    }

    /// Grade the plan awaiting verification and finalize it.
    ///
    /// The verdict lands in the check panel as `CheckRun`/`CheckResult`
    /// (`check_id: "plan:intent"`), the same shape the write gate uses.
    ///
    /// - No plan in `Executing` -> [`PlanVerdict::NoPlan`].
    /// - Criteria met -> the plan settles and closes.
    /// - Criteria missed with `allow_retry` -> the plan goes back to
    ///   `Executing` and the failing measurements come back for the model.
    /// - Criteria missed without `allow_retry` -> `Contingent`: the plan stays
    ///   alive so a reviewer can still accept, reject or modify it.
    fn grade_and_finalize_plan(&self, allow_retry: bool) -> PlanVerdict {
        let plan = {
            let guard = self.inner.current_plan.lock().unwrap();
            match guard.as_ref() {
                Some(p) if p.state == PlanState::Executing => p.clone(),
                _ => return PlanVerdict::NoPlan,
            }
        };

        let verifier = self.inner.plan_verifier.lock().unwrap().clone();
        let report = plan
            .intent
            .as_ref()
            .and_then(|intent| verifier.as_ref().map(|v| v.grade(intent)));

        // No verifier, or no intent declared: nothing to check against, so the
        // plan passes on its own terms rather than failing vacuously.
        let passed = report.as_ref().map(|r| r.is_ok()).unwrap_or(true);
        let verdict = report.as_ref().map(|r| match r {
            Ok(verdict) if verdict.notes.is_empty() => GradeVerdict {
                notes: vec!["every acceptance check passed".to_string()],
                ..verdict.clone()
            },
            Ok(verdict) => GradeVerdict {
                notes: vec![format!("passed with notes: {}", verdict.notes.join("; "))],
                ..verdict.clone()
            },
            Err(verdict) => verdict.clone(),
        });
        let detail = verdict
            .as_ref()
            .map(|v| v.notes.join("; "))
            .unwrap_or_else(|| "no intent declared".to_string());
        let (measurements, scorer_version) = verdict
            .as_ref()
            .map(|v| (v.measurements.clone(), v.scorer_version.clone()))
            .unwrap_or_default();

        self.inner.session.append(SessionEvent::CheckRun {
            check_id: "plan:intent".to_string(),
        });
        self.inner.session.append(SessionEvent::CheckResult {
            check_id: "plan:intent".to_string(),
            passed,
            details: detail.clone(),
            measurements,
            scorer_version,
            // The graded measurements, structured: a UI can list what held and
            // what did not without re-parsing the summary line.
            payload: Some(serde_json::json!({
                "verdict": if passed { "passed" } else { "failed" },
                "detail": detail,
            })),
        });

        if passed {
            let plan_id = {
                let mut guard = self.inner.current_plan.lock().unwrap();
                let Some(p) = guard.as_mut() else {
                    return PlanVerdict::NoPlan;
                };
                p.settle();
                let plan_id = p.plan_id.clone();
                *guard = None;
                plan_id
            };
            self.inner
                .session
                .append(SessionEvent::PlanAccepted { plan_id });
            // The plan is closed; its rollback point is no longer needed.
            *self.inner.plan_checkpoint.lock().unwrap() = None;
            *self.inner.plan_start_seq.lock().unwrap() = None;
            return PlanVerdict::Passed;
        }

        let diagnostics = report
            .as_ref()
            .map(|r| match r {
                Ok(v) => v.notes.clone(),
                Err(v) => v.notes.clone(),
            })
            .unwrap_or_default();

        let plan_id = {
            let mut guard = self.inner.current_plan.lock().unwrap();
            let Some(p) = guard.as_mut() else {
                return PlanVerdict::NoPlan;
            };
            let plan_id = p.plan_id.clone();
            if allow_retry {
                // The model gets the measurements and another step; the plan
                // stays live so the next grade can settle it.
                p.begin_execution();
            } else {
                p.mark_contingent();
            }
            plan_id
        };

        if !allow_retry {
            self.inner.session.append(SessionEvent::PlanContingent {
                plan_id,
                condition: detail,
            });
        }

        PlanVerdict::Failed {
            diagnostics,
            retry_allowed: allow_retry,
        }
    }

    /// Run the agent loop until the inbox is empty or the agent is cancelled.
    ///
    /// Drives the turn/step cycle:
    /// ```text
    /// turn/start -> [ step/start -> user/message -> LLM -> step/end ]* -> turn/end
    /// ```
    ///
    /// A step continues when there is tool debt (tool calls were made) or
    /// steering (next-step message in the inbox). Otherwise the turn ends.
    pub async fn run(&self) {
        loop {
            // Check cancellation. A cancellation applies to the run that
            // observed it; consume it before returning so a later turn (a
            // retry, or the next user message) can run instead of wedging the
            // agent in the cancelled state forever.
            if *self.inner.state.lock().unwrap() == AgentState::Cancelled {
                *self.inner.state.lock().unwrap() = AgentState::Idle;
                return;
            }

            // Get next turn message.
            let message = match self.inner.inbox.pop_turn() {
                Some(m) => m,
                None => return, // No more turns.
            };

            let turn = self.inner.turn_counter.fetch_add(1, Ordering::SeqCst);
            *self.inner.state.lock().unwrap() = AgentState::Running { turn, step: 0 };

            // turn/start
            self.inner.session.append(SessionEvent::TurnStart { turn });

            // The turn span stays open until the turn returns (completion,
            // cancellation, max steps or a provider error), so its duration is
            // the turn's. Dropped on every exit path, including the early
            // `return`s below.
            let _turn_span = self
                .telemetry()
                .start_span(SpanOptions::new("agent.turn", SpanKind::AgentTurn));

            // The system prompt is assembled once per turn (design 14.2): it is
            // a turn-level view of the document, not a per-step one.
            let system_prompt = self.build_system_prompt();

            // Step loop
            let mut step: u32 = 0;
            let mut verify_retries: u32 = 0;
            let mut turn_reason = TurnEndReason::Completed;
            let mut modality_noted = false;
            let mut image_history_noted = false;
            loop {
                // Tool debt is evaluated per step: a step continues only if
                // *this* step produced tool calls (or a steering message is
                // pending). Without the reset the turn could never end once
                // any tool call had run.
                let mut has_tool_calls = false;

                // Check cancellation.
                if *self.inner.state.lock().unwrap() == AgentState::Cancelled {
                    self.inner.session.append(SessionEvent::TurnEnd {
                        turn,
                        reason: TurnEndReason::Cancelled,
                    });
                    *self.inner.state.lock().unwrap() = AgentState::Idle;
                    return;
                }

                // step/start
                self.inner
                    .session
                    .append(SessionEvent::StepStart { turn, step });

                // One span per step: it ends when the step does (the loop body
                // ends, breaks, or returns), so it measures the model request
                // plus the tool dispatch it triggered.
                let _step_span = self
                    .telemetry()
                    .start_span(SpanOptions::new("agent.step", SpanKind::AgentStep));

                // Get next step message (steering or tool-deferred context).
                // The first step starts from the turn message; every step then
                // drains queued step messages (steering, tool-deferred context,
                // host notices) into the same user turn. Every message keeps
                // all its images, in order.
                let (step_message, step_images) = {
                    let mut content = if step == 0 {
                        message.content.clone()
                    } else {
                        String::new()
                    };
                    let mut images = if step == 0 {
                        message.images.clone()
                    } else {
                        Vec::new()
                    };
                    for next in self.inner.inbox.drain_steps() {
                        if !next.content.is_empty() {
                            if !content.is_empty() {
                                content.push_str("\n\n");
                            }
                            content.push_str(&next.content);
                        }
                        images.extend(next.images);
                    }
                    (content, images)
                };

                // user/message
                self.inner
                    .session
                    .append(SessionEvent::user_message_with_images(
                        step_message,
                        step_images,
                    ));

                // Derive messages from session. Compaction runs first: the
                // projected history is what the context window sees, and a long
                // negotiation must not grow it without bound. It is a no-op
                // under the threshold.
                self.compact_history().await;
                let projected = self.inner.session.derive_messages();
                let mut messages: Vec<Message> = vec![Message::system(system_prompt.clone())];
                messages.extend(self.project_llm_messages(projected));

                // Build tool definitions.
                let tool_defs: Vec<ToolDefinition> = self
                    .inner
                    .tools
                    .list_tools()
                    .into_iter()
                    .map(|t| ToolDefinition {
                        name: t.name,
                        description: t.description,
                        parameters_schema: t.parameters_schema,
                    })
                    .collect();

                // Build LLM request. The model *id* goes to the runtime, which
                // resolves it through the catalog (provider + wire model); the
                // request carries the wire model, which is what the provider is
                // asked for and what `RequestHeader` records.
                let model_id = self.model_id();
                let llm = self.llm();
                let mut messages = messages;
                // Modality gate: a model whose route declares its accepted
                // input modalities and does not include images never receives
                // an image part. The images are omitted with an inline note
                // (and one check result for the turn) instead of failing at
                // the provider. An undeclared route places no restriction.
                if !llm.supports_modality(&model_id, nanobot_llm::InputModality::Image) {
                    let mut omitted = 0usize;
                    for message in &mut messages {
                        if message.images.is_empty() {
                            continue;
                        }
                        let count = message.images.len();
                        message.images.clear();
                        omitted += count;
                        if message.role == nanobot_llm::Role::User {
                            message.content.push_str(&format!(
                                "\n\n[{count} image(s) omitted: model `{model_id}` does not accept image input]"
                            ));
                        }
                    }
                    if omitted > 0 && !modality_noted {
                        modality_noted = true;
                        self.inner.session.append(SessionEvent::CheckResult {
                            check_id: "model:input_modalities".to_string(),
                            passed: false,
                            details: format!(
                                "model `{model_id}` does not accept image input; {omitted} image(s) omitted"
                            ),
                            measurements: Default::default(),
                            scorer_version: None,
                            payload: Some(serde_json::json!({
                                "model": model_id,
                                "missing": "image",
                                "omitted": omitted,
                            })),
                        });
                    }
                }
                // Image history budget: applied after the modality gate so
                // it counts what is actually sent. One check result per turn
                // records that the context was trimmed.
                let omitted = self.apply_image_history_limit(&mut messages);
                if omitted > 0 && !image_history_noted {
                    image_history_noted = true;
                    self.inner.session.append(SessionEvent::CheckResult {
                        check_id: "context:image_history".to_string(),
                        passed: false,
                        details: format!(
                            "{omitted} image(s) omitted: the image history is limited to the {} \
                             most recent",
                            self.image_history_limit()
                        ),
                        measurements: Default::default(),
                        scorer_version: None,
                        payload: Some(serde_json::json!({
                            "limit": self.image_history_limit(),
                            "omitted": omitted,
                        })),
                    });
                }
                let wire_model = self.wire_model();
                let request = LlmRequest {
                    model: wire_model.clone(),
                    messages,
                    tools: tool_defs,
                    temperature: None,
                    max_tokens: None,
                };

                // Stream from LLM.
                let mut stream = llm.stream_model(&model_id, request);
                let mut assembler = BlockAssembler::new();
                let mut stream_error: Option<String> = None;

                use futures_util::StreamExt;
                while let Some(item) = stream.next().await {
                    // Check cancellation.
                    if *self.inner.state.lock().unwrap() == AgentState::Cancelled {
                        self.inner.session.append(SessionEvent::TurnEnd {
                            turn,
                            reason: TurnEndReason::Cancelled,
                        });
                        *self.inner.state.lock().unwrap() = AgentState::Idle;
                        return;
                    }

                    // Feed every chunk (Text, Reasoning, ToolCall) into the assembler.
                    match item {
                        Ok(chunk) => {
                            assembler.push(chunk);
                        }
                        // A provider failure is not an empty response. Swallowing
                        // it would leave the turn silently ending with whatever
                        // had accumulated.
                        Err(error) => {
                            stream_error = Some(error.to_string());
                            break;
                        }
                    }
                }

                if let Some(detail) = stream_error {
                    // The check panel is where failures surface (check events
                    // are not model-visible), so a transport failure lands
                    // there rather than vanishing.
                    self.inner.session.append(SessionEvent::CheckResult {
                        check_id: "llm:stream".to_string(),
                        passed: false,
                        payload: Some(serde_json::json!({
                            "error": detail,
                            "kind": "stream",
                        })),
                        details: detail,
                        measurements: std::collections::BTreeMap::new(),
                        scorer_version: None,
                    });
                    turn_reason = TurnEndReason::Error;
                    break;
                }

                // Process any remaining text from the assembler.
                if let Some(block) = assembler.finish() {
                    // Record the request itself: which model answered and what
                    // it cost. This is the only event carrying token usage, so
                    // dropping it would make the session unbillable.
                    self.inner.session.append(SessionEvent::RequestHeader {
                        model: wire_model,
                        usage: block.usage.map(to_session_usage),
                    });

                    if !block.text.is_empty() || !block.reasoning.is_empty() {
                        let reasoning = to_session_reasoning(&block.reasoning);
                        self.inner.session.append(SessionEvent::AssistantMessage {
                            content: block.text.clone(),
                            reasoning,
                        });
                    }

                    // A response the provider cut off at the token limit is an
                    // incomplete message: the text may stop mid-sentence and
                    // the tool arguments mid-JSON. Recorded so the check panel
                    // and the trace both show why the calls below were refused.
                    let truncated = block.stop_reason.map(|reason| reason.is_truncated()).unwrap_or(false);
                    if truncated {
                        self.inner.session.append(SessionEvent::CheckResult {
                            check_id: "llm:truncated".to_string(),
                            passed: false,
                            payload: Some(serde_json::json!({
                                "stop_reason": format!("{:?}", block.stop_reason),
                                "tool_calls": block.tool_calls.len(),
                            })),
                            details: "the provider cut the response off at the token limit; \
                                      its tool calls were not executed"
                                .to_string(),
                            measurements: std::collections::BTreeMap::new(),
                            scorer_version: None,
                        });
                    }

                    // Log tool calls and execute them under the write gate.
                    for tc in &block.tool_calls {
                        has_tool_calls = true;

                        // A response the provider cut off at the token limit
                        // asked for these tools with an incomplete message.
                        // Acting on them would run a half-formed intent, so
                        // every call in the block is failed rather than
                        // executed; the model sees the refusal and can re-ask.
                        if truncated {
                            self.log_unexecuted_call(
                                &tc.id,
                                &tc.name,
                                &parse_tool_arguments(&tc.arguments),
                                self.inner.session.next_seq(),
                                "truncated",
                                "the response was cut off at the token limit, so this \
                                 call was not executed; re-issue it in full",
                            );
                            continue;
                        }

                        // Per-call span: it ends when the call is dispatched
                        // (including the `continue`s for a denied or
                        // executor-less call), so it measures the whole
                        // pre-execute -> execute -> post-execute path.
                        let _tool_span = self
                            .telemetry()
                            .start_span(SpanOptions::new("tool.execute", SpanKind::Tool));

                        let mut args: serde_json::Value = parse_tool_arguments(&tc.arguments);

                        let seq = self.inner.session.next_seq();

                        // Intercept `propose_plan` — handled by the agent loop itself.
                        if tc.name == "propose_plan" {
                            let output = self.handle_propose_plan(&args);
                            self.inner.session.append(SessionEvent::ToolCall {
                                id: tc.id.clone(),
                                name: tc.name.clone(),
                                arguments: args.clone(),
                                seq,
                            });
                            self.inner.session.append(SessionEvent::ToolResult {
                                id: tc.id.clone(),
                                success: true,
                                output,
                            });
                            continue;
                        }

                        // --- pre-execute waterfall (design 14.1 / 14.5) ---
                        // The whitelist, the parameter check and the approval
                        // decision all happen here, before anything reaches the
                        // engine: an unregistered tool is refused, not run.
                        let denial = match self.inner.tools.pre_execute(&tc.name, &args) {
                            // The pipeline validated and coerced the arguments;
                            // the coerced value is what runs, so a numeric string
                            // the model wrote for a numeric field reaches the
                            // executor as a number.
                            nanobot_tools::PreExecuteResult::Allow(coerced) => {
                                args = coerced;
                                None
                            }
                            nanobot_tools::PreExecuteResult::Deny(reason) => Some(reason),
                        };

                        if let Some(reason) = denial {
                            self.log_unexecuted_call(
                                &tc.id,
                                &tc.name,
                                &args,
                                seq,
                                "tool_denied",
                                &reason,
                            );
                            continue;
                        }

                        let executor = self.inner.tool_executor.lock().unwrap().clone();
                        let Some(executor) = executor else {
                            self.log_unexecuted_call(
                                &tc.id,
                                &tc.name,
                                &args,
                                seq,
                                "no_executor",
                                "no tool executor is wired",
                            );
                            continue;
                        };

                        // Auto-accept: the first call that actually executes
                        // transitions the plan from Proposed to Executing, and
                        // captures the plan's starting point (document + log
                        // position) so a rejection can roll the whole plan back.
                        {
                            let mut guard = self.inner.current_plan.lock().unwrap();
                            if let Some(p) = guard.as_mut() {
                                if p.state == PlanState::Proposed {
                                    p.begin_execution();
                                    *self.inner.plan_checkpoint.lock().unwrap() =
                                        executor.checkpoint();
                                    *self.inner.plan_start_seq.lock().unwrap() = Some(
                                        self.inner
                                            .session
                                            .events()
                                            .last()
                                            .map(|e| e.seq)
                                            .unwrap_or(0),
                                    );
                                }
                            }
                        }

                        let _ = self.execute_and_log(&executor, &tc.id, &tc.name, &args, seq);
                        // Context a tool deferred (a notice or an image
                        // attachment) joins the next step's user message, so
                        // the model and the transcript both see it.
                        for context in executor.take_deferred_context() {
                            self.inner.inbox.push_step_message(TurnMessage {
                                content: context.content,
                                images: context.images,
                            });
                        }
                    }
                }

                // step/end
                self.inner
                    .session
                    .append(SessionEvent::StepEnd { turn, step });

                // Step continuation: tool debt or steering.
                let mut continue_step = has_tool_calls || self.inner.inbox.has_step();

                // Before the turn ends, grade the plan. A failure with retry
                // budget left becomes a steering message, so the turn corrects
                // the result instead of ending on a wrong one.
                if !continue_step {
                    let allow_retry = verify_retries < MAX_VERIFY_RETRIES;
                    if let PlanVerdict::Failed {
                        diagnostics,
                        retry_allowed: true,
                        ..
                    } = self.grade_and_finalize_plan(allow_retry)
                    {
                        verify_retries += 1;
                        self.inner
                            .inbox
                            .push_step(verification_feedback(&diagnostics));
                        continue_step = true;
                    }
                }

                if continue_step {
                    step += 1;
                    if step >= MAX_STEPS {
                        // The model is looping; cut the turn off rather than
                        // let it run without bound.
                        turn_reason = TurnEndReason::MaxSteps;
                        break;
                    }
                    *self.inner.state.lock().unwrap() = AgentState::Running { turn, step };
                } else {
                    break;
                }
            }

            // A turn that ended early (max steps, provider error) still has to
            // finalize a plan left in Executing. Paths that graded already
            // return NoPlan here, so this never double-counts.
            self.grade_and_finalize_plan(false);

            // turn/end
            self.inner.session.append(SessionEvent::TurnEnd {
                turn,
                reason: turn_reason,
            });
            *self.inner.state.lock().unwrap() = AgentState::Idle;
        }
    }
}

/// It names each failing measurement rather than the aggregate count, so the
/// model can act on what actually went wrong.
fn verification_feedback(diagnostics: &[String]) -> String {
    let mut message = String::from(
        "The plan's acceptance checks did not pass. Correct the result; do not repeat the same call unchanged.\n\nFailing checks:",
    );
    if diagnostics.is_empty() {
        message.push_str("\n- (no check detail was recorded)");
    } else {
        for diagnostic in diagnostics {
            message.push_str("\n- ");
            message.push_str(diagnostic);
        }
    }
    message
}
