//! Where providers keep payloads that a later request must send back unchanged.

use std::sync::Arc;

use oms_contracts::SessionId;
use oms_runtime::SqliteReplayPayloadStore;
use oms_security_runtime::StreamingLiteralRedactor;
use oms_storage_sqlite::SqliteSessionStore;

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
