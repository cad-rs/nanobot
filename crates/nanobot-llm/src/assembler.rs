//! BlockAssembler: reassembles a StreamChunk stream into complete response
//! blocks (design-harness 10.5).
//!
//! The accumulator is fed chunks one at a time (e.g. from a
//! `Stream<Item = Result<StreamChunk, LlmError>>`).
//!
//! The chunk vocabulary carries no completion signal, so a block boundary is
//! the **end of the stream**: [`BlockAssembler::push`] always absorbs, and
//! [`BlockAssembler::finish`] yields the one block. Supporting several blocks
//! per stream would need a completion chunk first (a provider that emits more
//! than one message per stream).

use crate::adapter::{ReasoningBlock, Usage};
use crate::chunk::{StopReason, StreamChunk, ToolCallDelta};
use serde::{Deserialize, Serialize};

/// A fully assembled response block, ready for the agent loop to consume.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ResponseBlock {
    /// Concatenated response text.
    pub text: String,
    /// Reasoning blocks the provider returned alongside the answer.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reasoning: Vec<ReasoningBlock>,
    /// Assembled tool calls (index-ordered).
    pub tool_calls: Vec<AssembledToolCall>,
    /// Token accounting the provider reported for this response, if any.
    ///
    /// Providers that support it send it in the final chunk; a consumer uses it
    /// to bill, budget and record the request (see the `RequestHeader` session
    /// event).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
    /// Why the response stream ended, when the provider said.
    ///
    /// A `length` stop means the model was cut off at the token limit, so any
    /// tool call in this block was requested by an incomplete message. The
    /// agent refuses those rather than acting on them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<StopReason>,
}

/// A fully assembled tool call with complete arguments.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AssembledToolCall {
    pub index: u32,
    pub id: String,
    pub name: String,
    /// Fully assembled JSON-encoded arguments string.
    pub arguments: String,
}

/// Accumulates `StreamChunk` deltas into `ResponseBlock` values.
///
/// Feed chunks via [`BlockAssembler::push`]. When the assembler detects a
/// block boundary it returns the completed block; otherwise it returns
/// `None` (the chunk was absorbed into the current block).
#[derive(Debug, Default)]
pub struct BlockAssembler {
    text: String,
    reasoning: Vec<ReasoningBlock>,
    tool_calls: Vec<AssembledToolCall>,
    /// Token accounting reported by the provider, when it reports any.
    usage: Option<Usage>,
    /// Why the stream ended, when the provider said.
    stop_reason: Option<StopReason>,
}

impl BlockAssembler {
    /// Create a new, empty assembler.
    pub fn new() -> Self {
        Self::default()
    }

    /// Feed one chunk into the accumulator.
    ///
    /// No chunk in the vocabulary marks a boundary, so the block is yielded by
    /// [`BlockAssembler::finish`] at end of stream.
    pub fn push(&mut self, chunk: StreamChunk) {
        match chunk {
            StreamChunk::Text(delta) => {
                self.text.push_str(&delta);
            }
            StreamChunk::Reasoning(block) => {
                self.reasoning.push(block);
            }
            StreamChunk::ToolCall(delta) => {
                self.push_tool_call(delta);
            }
            StreamChunk::Usage(usage) => {
                self.usage = Some(usage);
            }
            StreamChunk::Stop(reason) => {
                self.stop_reason = Some(reason);
            }
        }
    }

    /// Signal end-of-stream: yield whatever has been accumulated.
    ///
    /// A stream that carried only usage still yields a block: the accounting is
    /// the point of that response, and dropping it would lose the numbers. The
    /// same goes for a stop reason on an otherwise empty stream.
    pub fn finish(mut self) -> Option<ResponseBlock> {
        if self.text.is_empty()
            && self.reasoning.is_empty()
            && self.tool_calls.is_empty()
            && self.usage.is_none()
            && self.stop_reason.is_none()
        {
            None
        } else {
            Some(self.take_block())
        }
    }

    // -- internal --

    fn push_tool_call(&mut self, delta: ToolCallDelta) {
        // Find or create the tool call at the given index.
        if let Some(tc) = self
            .tool_calls
            .iter_mut()
            .find(|tc| tc.index == delta.index)
        {
            if let Some(id) = delta.id {
                tc.id = id;
            }
            if let Some(name) = delta.name {
                tc.name = name;
            }
            tc.arguments.push_str(&delta.arguments_fragment);
        } else {
            self.tool_calls.push(AssembledToolCall {
                index: delta.index,
                id: delta.id.unwrap_or_default(),
                name: delta.name.unwrap_or_default(),
                arguments: delta.arguments_fragment,
            });
        }
        // Keep tool_calls sorted by index.
        self.tool_calls.sort_by_key(|tc| tc.index);
    }

    fn take_block(&mut self) -> ResponseBlock {
        ResponseBlock {
            text: std::mem::take(&mut self.text),
            reasoning: std::mem::take(&mut self.reasoning),
            tool_calls: std::mem::take(&mut self.tool_calls),
            usage: self.usage.take(),
            stop_reason: self.stop_reason.take(),
        }
    }
}


#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn usage_is_collected_into_the_block() {
        let mut assembler = BlockAssembler::new();
        assembler.push(StreamChunk::Text("hi".to_string()));
        assembler.push(StreamChunk::Usage(Usage {
            prompt_tokens: 3,
            completion_tokens: 4,
            total_tokens: 7,
        }));
        let block = assembler.finish().expect("a block");
        assert_eq!(block.text, "hi");
        assert!(block.usage.is_some());
    }

    #[test]
    fn the_stop_reason_is_collected_into_the_block() {
        let mut assembler = BlockAssembler::new();
        assembler.push(StreamChunk::Text("hi".to_string()));
        assembler.push(StreamChunk::Stop(StopReason::Length));
        let block = assembler.finish().expect("a block");
        assert_eq!(block.stop_reason, Some(StopReason::Length));
    }

    #[test]
    fn a_stop_only_stream_still_yields_a_block() {
        // The provider cut the response off before any content. Dropping the
        // block would lose the truncation signal entirely.
        let mut assembler = BlockAssembler::new();
        assembler.push(StreamChunk::Stop(StopReason::Length));
        let block = assembler.finish().expect("a block");
        assert_eq!(block.stop_reason, Some(StopReason::Length));
        assert!(block.text.is_empty());
    }

    #[test]
    fn a_stream_without_a_stop_reason_reports_none() {
        let mut assembler = BlockAssembler::new();
        assembler.push(StreamChunk::Text("hi".to_string()));
        let block = assembler.finish().expect("a block");
        assert_eq!(block.stop_reason, None);
    }
}

#[cfg(test)]
mod stop_reason_tests {
    use super::*;

    #[test]
    fn wire_finish_reasons_map_onto_the_vocabulary() {
        assert_eq!(StopReason::from_wire("stop"), StopReason::Stop);
        assert_eq!(StopReason::from_wire("tool_calls"), StopReason::ToolUse);
        assert_eq!(StopReason::from_wire("length"), StopReason::Length);
        assert_eq!(StopReason::from_wire("content_filter"), StopReason::ContentFilter);
        // A provider inventing a reason must not break the stream.
        assert_eq!(StopReason::from_wire("something_new"), StopReason::Other);
    }

    #[test]
    fn only_length_counts_as_truncated() {
        assert!(StopReason::Length.is_truncated());
        for reason in [StopReason::Stop, StopReason::ToolUse, StopReason::ContentFilter, StopReason::Other] {
            assert!(!reason.is_truncated(), "{reason:?} must not be treated as truncated");
        }
    }
}
