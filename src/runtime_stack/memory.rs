//! Connects the configured memory backend and loads the contribution text it froze.

use std::{path::Path, sync::Arc};

use oms_contracts::{BlobRef, SessionId};
use oms_memory_local::LocalMemorySystem;
use oms_runtime::{ContributionBlobLoader, SessionCoordinatorBuilder};
use oms_sdk::{MemorySystem, SdkError};
use oms_storage_sqlite::{SqliteSessionStore, session_blob_scope};

#[cfg(feature = "middleware-core")]
use super::middleware::MiddlewareBlobResolvers;
use crate::config::{MemoryBackendChoice, OmsResult};

/// A runtime builder with the chosen memory backend connected.
pub(super) struct ConnectedMemory {
    pub(super) builder: SessionCoordinatorBuilder,
    /// Loads the blobs that belong to the backend.
    pub(super) blob_loader: Option<Arc<dyn ContributionBlobLoader>>,
    pub(super) label: String,
    /// Tells the user that another backend than the configured one is active.
    pub(super) notice: Option<String>,
}

#[cfg(feature = "memory-mnemopi")]
struct MnemopiContributionBlobLoader {
    memory: Arc<oms_memory_mnemopi::MnemopiMemorySystem>,
}

#[cfg(feature = "memory-mnemopi")]
impl ContributionBlobLoader for MnemopiContributionBlobLoader {
    fn load_bytes(&self, blob_ref: &BlobRef) -> Result<Vec<u8>, SdkError> {
        self.memory
            .load_contribution_bytes(blob_ref)
            .map_err(SdkError::from)
    }
}

/// Resolves mode-gate contribution blobs (delegating to `ModeGateMiddleware::load_contribution_bytes`
/// when `middleware-core` is compiled), memory-backend blobs, and session-scoped SQLite blobs
/// cleanly across all memory/middleware feature combos.
pub(super) struct CompositeContributionBlobLoader {
    #[cfg(feature = "middleware-core")]
    pub(super) mode_gate: Option<Arc<oms_middleware_core::ModeGateMiddleware>>,
    pub(super) inner: Option<Arc<dyn ContributionBlobLoader>>,
    #[cfg(feature = "middleware-core")]
    pub(super) middleware_blobs: MiddlewareBlobResolvers,
    pub(super) session_store: SqliteSessionStore,
    pub(super) session_id: SessionId,
}

impl ContributionBlobLoader for CompositeContributionBlobLoader {
    fn load_bytes(&self, blob_ref: &BlobRef) -> Result<Vec<u8>, SdkError> {
        #[cfg(feature = "middleware-core")]
        if let Some(ref gate) = self.mode_gate {
            match gate.load_contribution_bytes(blob_ref) {
                Ok(bytes) => return Ok(bytes),
                Err(SdkError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }
        }
        #[cfg(feature = "middleware-core")]
        if let Some(bytes) = self.middleware_blobs.resolve(blob_ref) {
            return Ok(bytes);
        }
        let raw = blob_ref.as_str();
        if raw.starts_with("blob:mode:plan:") {
            return Ok(
                b"Active mode: PLAN. Only read-only exploration tools are permitted; write and exec tools are denied."
                    .to_vec(),
            );
        }
        if raw.starts_with("blob:mode:prewalk-ready:") {
            return Ok(b"Active mode: PREWALK (checklist ready; ready to transition).".to_vec());
        }
        if raw.starts_with("blob:mode:prewalk:") {
            return Ok(
                b"Active mode: PREWALK. Explore read-only and create a plan checklist before mutating state."
                    .to_vec(),
            );
        }
        if raw.starts_with("blob:mode:goal:") {
            return Ok(
                b"Active mode: GOAL. Execute autonomously until the user's goal and verification criteria are fully satisfied."
                    .to_vec(),
            );
        }

        if let Some(ref inner) = self.inner {
            match inner.load_bytes(blob_ref) {
                Ok(bytes) => return Ok(bytes),
                Err(SdkError::NotFound(_)) => {}
                Err(err) => return Err(err),
            }
        }

        self.session_store
            .load_blob_scoped(blob_ref, &session_blob_scope(self.session_id))
    }
}

/// Open the memory backend `choice` in `data_dir` and connect it to `builder`.
pub(super) fn connect_memory(
    builder: SessionCoordinatorBuilder,
    choice: MemoryBackendChoice,
    data_dir: &Path,
) -> OmsResult<ConnectedMemory> {
    match choice {
        MemoryBackendChoice::Mnemopi => {
            #[cfg(feature = "memory-mnemopi")]
            {
                let mem = Arc::new(
                    oms_memory_mnemopi::MnemopiMemorySystem::open(data_dir.join("mnemopi.sqlite"))
                        .map_err(|error| format!("failed opening mnemopi.sqlite: {error}"))?,
                );
                let mnemopi_loader: Arc<dyn ContributionBlobLoader> =
                    Arc::new(MnemopiContributionBlobLoader {
                        memory: Arc::clone(&mem),
                    });
                Ok(ConnectedMemory {
                    builder: builder.with_memory(mem as Arc<dyn MemorySystem>, None),
                    blob_loader: Some(mnemopi_loader),
                    label: "mnemopi".to_owned(),
                    notice: None,
                })
            }
            #[cfg(not(feature = "memory-mnemopi"))]
            {
                let local_mem = Arc::new(
                    LocalMemorySystem::open(data_dir.join("memory.sqlite")).map_err(|error| {
                        format!("failed opening fallback memory.sqlite: {error}")
                    })?,
                );
                let local_loader: Arc<dyn ContributionBlobLoader> = Arc::clone(&local_mem) as _;
                Ok(ConnectedMemory {
                    builder: builder.with_memory(local_mem as Arc<dyn MemorySystem>, None),
                    blob_loader: Some(local_loader),
                    label: "local (mnemopi fallback)".to_owned(),
                    notice: Some(format!(
                        "Memory backend `mnemopi` is not compiled in this lean build; fell back to `local` memory.\n{}",
                        crate::modules::format_enable_hint("memory-mnemopi", None)
                    )),
                })
            }
        }
        MemoryBackendChoice::Local => {
            let local_mem = Arc::new(
                LocalMemorySystem::open(data_dir.join("memory.sqlite"))
                    .map_err(|error| format!("failed opening memory.sqlite: {error}"))?,
            );
            let local_loader: Arc<dyn ContributionBlobLoader> = Arc::clone(&local_mem) as _;
            Ok(ConnectedMemory {
                builder: builder.with_memory(local_mem as Arc<dyn MemorySystem>, None),
                blob_loader: Some(local_loader),
                label: "local".to_owned(),
                notice: None,
            })
        }
        MemoryBackendChoice::Off => Ok(ConnectedMemory {
            builder,
            blob_loader: None,
            label: "off".to_owned(),
            notice: None,
        }),
    }
}
