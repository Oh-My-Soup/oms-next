//! Where providers keep replay payloads and load session-scoped image blobs.

use std::sync::Arc;

use oms_contracts::{BlobRef, SessionId};
use oms_provider_support::media::{ImagePayloadLookup, ImagePayloadResolver};
use oms_runtime::SqliteReplayPayloadStore;
use oms_security_runtime::StreamingLiteralRedactor;
use oms_storage_sqlite::{SqliteSessionStore, session_blob_scope};

/// The payloads of `session_id` in the session database. A payload that holds a secret of
/// `redactor` is only kept in memory.
pub(super) fn session_replay_store(
    store: &SqliteSessionStore,
    session_id: SessionId,
    redactor: &StreamingLiteralRedactor,
) -> Arc<SqliteReplayPayloadStore> {
    Arc::new(
        SqliteReplayPayloadStore::new(store.clone(), session_id).with_redactor(redactor.clone()),
    )
}

/// Shared session-scoped image blob resolver loading multimodal `ImageRef` bytes from
/// [`SqliteSessionStore`] under `session_blob_scope(session_id)` for all providers.
pub(super) struct SessionImageBlobAdapter {
    store: SqliteSessionStore,
    session_id: SessionId,
}

impl SessionImageBlobAdapter {
    pub(super) fn new(store: SqliteSessionStore, session_id: SessionId) -> Self {
        Self { store, session_id }
    }
}

impl ImagePayloadResolver for SessionImageBlobAdapter {
    fn resolve_image_bytes(
        &self,
        blob_ref: &BlobRef,
        _media_type: &str,
        max_bytes: usize,
    ) -> ImagePayloadLookup {
        let scope = session_blob_scope(self.session_id);
        match self.store.load_blob_scoped(blob_ref, &scope) {
            Ok(bytes) if bytes.len() > max_bytes => ImagePayloadLookup::TooLarge {
                byte_len: bytes.len(),
            },
            Ok(bytes) => ImagePayloadLookup::Found(bytes),
            Err(_) => ImagePayloadLookup::Missing,
        }
    }
}

#[cfg(feature = "provider-bedrock")]
impl oms_provider_bedrock::ImageBlobResolver for SessionImageBlobAdapter {
    fn resolve_image(&self, blob_ref: &BlobRef, _media_type: &str) -> Option<Vec<u8>> {
        let scope = session_blob_scope(self.session_id);
        self.store.load_blob_scoped(blob_ref, &scope).ok()
    }
}

/// Build the shared session-scoped [`ImagePayloadResolver`] for `session_id`.
#[cfg(any(
    feature = "provider-anthropic",
    feature = "provider-azure",
    feature = "provider-copilot",
    feature = "provider-google",
    feature = "provider-ollama",
    feature = "provider-openai",
    feature = "provider-openrouter",
    feature = "provider-vertex",
    feature = "provider-xai",
))]
pub(crate) fn session_image_resolver(
    store: &SqliteSessionStore,
    session_id: SessionId,
) -> Arc<dyn ImagePayloadResolver> {
    Arc::new(SessionImageBlobAdapter::new(store.clone(), session_id))
}
