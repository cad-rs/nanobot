//! Durable attachment references and the host-side storage seam.
//!
//! A user message carries images as [`ImageSource`] values: either an inline
//! URL/data URL (legacy logs, or a host with no store) or an [`AttachmentRef`]
//! the host resolves through an injected [`AttachmentStore`]. The session log
//! stores only references, so large images never bloat `events.jsonl`; the
//! model request and the UI resolve each reference when they need the bytes.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// A durable reference to an attachment stored by the host.
///
/// `id` is opaque to the framework; the host maps it to a file or object.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    /// Store-scoped attachment id (safe to persist).
    pub id: String,
    /// MIME type, e.g. `image/png`.
    pub media_type: String,
    /// Original file name, when the producer had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Byte length, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

impl AttachmentRef {
    /// A reference with just its id and media type.
    pub fn new(id: impl Into<String>, media_type: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            media_type: media_type.into(),
            name: None,
            bytes: None,
        }
    }

    /// Attach the original file name.
    pub fn with_name(mut self, name: impl Into<String>) -> Self {
        self.name = Some(name.into());
        self
    }

    /// Attach the byte length.
    pub fn with_bytes(mut self, bytes: u64) -> Self {
        self.bytes = Some(bytes);
        self
    }
}

/// One image attached to a user message.
///
/// Untagged on the wire: a string is an inline URL/data URL, an object is a
/// durable [`AttachmentRef`]. Old logs carry only the legacy single-image
/// field, which projection folds into an [`ImageSource::Url`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ImageSource {
    /// An inline URL or data URL (`data:image/png;base64,...`).
    Url(String),
    /// A durable attachment reference.
    Attachment(AttachmentRef),
}

impl ImageSource {
    /// An inline URL/data URL.
    pub fn url(url: impl Into<String>) -> Self {
        Self::Url(url.into())
    }

    /// A durable attachment reference.
    pub fn attachment(reference: AttachmentRef) -> Self {
        Self::Attachment(reference)
    }
}

impl From<String> for ImageSource {
    fn from(url: String) -> Self {
        Self::Url(url)
    }
}

impl From<&str> for ImageSource {
    fn from(url: &str) -> Self {
        Self::Url(url.to_string())
    }
}

impl From<AttachmentRef> for ImageSource {
    fn from(reference: AttachmentRef) -> Self {
        Self::Attachment(reference)
    }
}

/// Encode raw bytes as a base64 data URL.
pub fn data_url(media_type: &str, bytes: &[u8]) -> String {
    use base64::Engine as _;
    format!(
        "data:{media_type};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// The host storage seam: turns raw bytes into an [`AttachmentRef`] and
/// resolves references back into bytes or a consumable URL.
///
/// A host injects one implementation; session events, projected messages, the
/// agent loop and the UI all carry references and ask the store to resolve
/// them. The framework never assumes a filesystem layout.
pub trait AttachmentStore: Send + Sync {
    /// Persist raw bytes and return the durable reference.
    fn save(
        &self,
        bytes: &[u8],
        media_type: &str,
        name: Option<&str>,
    ) -> Result<AttachmentRef, String>;

    /// Load an attachment's bytes. `Ok(None)` when the id is unknown.
    fn load(&self, reference: &AttachmentRef) -> Result<Option<Vec<u8>>, String>;

    /// Resolve a reference into a URL the model or UI can consume. The
    /// default encodes the stored bytes as a base64 data URL.
    fn url(&self, reference: &AttachmentRef) -> Result<Option<String>, String> {
        let Some(bytes) = self.load(reference)? else {
            return Ok(None);
        };
        Ok(Some(data_url(&reference.media_type, &bytes)))
    }
}

/// A simple in-memory [`AttachmentStore`] for tests and headless hosts.
#[derive(Default)]
pub struct MemoryAttachmentStore {
    next: AtomicU64,
    entries: Mutex<HashMap<String, (String, Vec<u8>)>>,
}

impl MemoryAttachmentStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl AttachmentStore for MemoryAttachmentStore {
    fn save(
        &self,
        bytes: &[u8],
        media_type: &str,
        name: Option<&str>,
    ) -> Result<AttachmentRef, String> {
        let id = format!("att-{}", self.next.fetch_add(1, Ordering::SeqCst));
        self.entries
            .lock()
            .unwrap()
            .insert(id.clone(), (media_type.to_string(), bytes.to_vec()));
        let mut reference = AttachmentRef::new(id, media_type).with_bytes(bytes.len() as u64);
        if let Some(name) = name {
            reference = reference.with_name(name);
        }
        Ok(reference)
    }

    fn load(&self, reference: &AttachmentRef) -> Result<Option<Vec<u8>>, String> {
        Ok(self
            .entries
            .lock()
            .unwrap()
            .get(&reference.id)
            .map(|(_, bytes)| bytes.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_memory_store_round_trips_bytes_and_resolves_a_data_url() {
        let store = MemoryAttachmentStore::new();
        let reference = store
            .save(b"hello", "image/png", Some("drawing.png"))
            .unwrap();
        assert_eq!(reference.media_type, "image/png");
        assert_eq!(reference.name.as_deref(), Some("drawing.png"));
        assert_eq!(reference.bytes, Some(5));
        assert_eq!(store.load(&reference).unwrap().as_deref(), Some(&b"hello"[..]));
        assert_eq!(
            store.url(&reference).unwrap().as_deref(),
            Some("data:image/png;base64,aGVsbG8=")
        );
        assert_eq!(store.load(&AttachmentRef::new("missing", "image/png")).unwrap(), None);
    }

    #[test]
    fn image_sources_serialize_as_unambiguous_json() {
        let inline = ImageSource::url("data:image/png;base64,AAAA");
        let reference = ImageSource::attachment(
            AttachmentRef::new("att-1", "image/png").with_name("a.png"),
        );
        assert_eq!(
            serde_json::to_value(&inline).unwrap(),
            serde_json::json!("data:image/png;base64,AAAA")
        );
        assert_eq!(
            serde_json::from_value::<ImageSource>(serde_json::json!("data:image/png;base64,AAAA"))
                .unwrap(),
            inline
        );
        let json = serde_json::to_value(&reference).unwrap();
        assert_eq!(json["id"], "att-1");
        assert_eq!(serde_json::from_value::<ImageSource>(json).unwrap(), reference);
    }
}
