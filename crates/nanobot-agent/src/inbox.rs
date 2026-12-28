//! Inbox: dual-queue message buffer for the agent (design-harness 10.5).
//!
//! The inbox maintains two queues:
//! - `next_turn`: messages that start a new turn
//! - `next_step`: messages that inject into the current step (steering)
//!
//! One turn claims one next-turn message plus all pending next-step
//! messages. This ensures steering messages are processed before the
//! next turn begins.

use std::collections::VecDeque;
use std::sync::Mutex;

use nanobot_session::ImageSource;

/// One user-role input message: text plus zero or more images.
///
/// Used for turn-starting messages and for step-level steering/deferred
/// messages (a tool's injected notice or image attachment). Images are
/// durable attachment references or inline data URLs, in order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnMessage {
    /// The text content.
    pub content: String,
    /// Images carried by the message, in order.
    pub images: Vec<ImageSource>,
}

impl TurnMessage {
    /// A text-only turn message.
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            images: Vec::new(),
        }
    }

    /// A text message carrying images (attachment refs or inline URLs).
    pub fn with_images(content: impl Into<String>, images: Vec<ImageSource>) -> Self {
        Self {
            content: content.into(),
            images,
        }
    }

    /// A text message carrying one inline image URL/data URL.
    pub fn with_image(content: impl Into<String>, image: impl Into<String>) -> Self {
        Self::with_images(content, vec![ImageSource::url(image)])
    }
}

impl From<String> for TurnMessage {
    fn from(content: String) -> Self {
        Self::text(content)
    }
}

impl From<&str> for TurnMessage {
    fn from(content: &str) -> Self {
        Self::text(content)
    }
}

/// Dual-queue message buffer for agent input.
#[derive(Default)]
pub struct Inbox {
    next_turn: Mutex<VecDeque<TurnMessage>>,
    next_step: Mutex<VecDeque<TurnMessage>>,
}

impl Inbox {
    /// Create an empty inbox.
    pub fn new() -> Self {
        Self::default()
    }

    /// Push a message that will start a new turn.
    pub fn push_turn(&self, message: impl Into<TurnMessage>) {
        self.next_turn.lock().unwrap().push_back(message.into());
    }

    /// Push a text message that will inject into the current step (steering).
    pub fn push_step(&self, message: impl Into<String>) {
        self.push_step_message(TurnMessage::text(message));
    }

    /// Push a step message carrying text and images.
    pub fn push_step_message(&self, message: TurnMessage) {
        self.next_step.lock().unwrap().push_back(message);
    }

    /// Pop the next turn message, if any.
    pub fn pop_turn(&self) -> Option<TurnMessage> {
        self.next_turn.lock().unwrap().pop_front()
    }

    /// Pop the next step message, if any, keeping its images.
    pub fn pop_step_message(&self) -> Option<TurnMessage> {
        self.next_step.lock().unwrap().pop_front()
    }

    /// Drain every pending step message in FIFO order.
    pub fn drain_steps(&self) -> Vec<TurnMessage> {
        self.next_step.lock().unwrap().drain(..).collect()
    }

    /// Pop the next step message's text, if any.
    pub fn pop_step(&self) -> Option<String> {
        self.pop_step_message().map(|message| message.content)
    }

    /// Check whether there are pending step messages.
    pub fn has_step(&self) -> bool {
        !self.next_step.lock().unwrap().is_empty()
    }
}
