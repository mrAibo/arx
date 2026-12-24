use std::ffi::OsString;
use std::io;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::io::AsyncReadExt;

use crate::remote::openssh_sftp::{connect_failure, drain_stderr};
use crate::vfs::s3::S3Provider;
use crate::vfs::{Location, ProviderRegistry, local::LocalFs, webdav::WebDavProvider};

use super::archive_extract;
use super::move_source::{MoveSource, remove_emptied_folders};
use super::s3_download;
use super::s3_tree;
use super::s3_upload;
use super::webdav_move::{MoveTreeFailure, move_tree as webdav_move_tree};
use super::webdav_transfer::{
    CopyTreeFailure, TreeCleanupFailure, UploadTreeCleanupFailure, UploadTreeRootAmbiguous,
    WebDavOverwritePolicy, copy_tree as webdav_copy_tree, download_one as webdav_download_one,
    download_tree as webdav_download_tree, upload_one as webdav_upload_one,
    upload_tree as webdav_upload_tree,
};
use super::{S3TransferSpec, TransferIntent, TransferMethod, TransferPlan, WebDavTransferSpec};
use crate::transfer::s3_resume::ResumeLog;
use crate::transfer::sftp_copy;
use crate::transfer_queue::TypedTransferProgress;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TransferOutcome {
    pub completed: usize,
    pub total: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum TransferExecutionError {
    #[error("transfer was cancelled after {completed} item(s)")]
    Cancelled { completed: usize },
    #[error("invalid transfer plan for {method:?}: {reason}")]
    InvalidPlan {
        method: TransferMethod,
        reason: String,
    },
    #[error("rsync: {reason}")]
    RsyncFailed { reason: String },
    #[error("transfer worker failed: {0}")]
    Worker(String),
    #[error("transfer I/O failed: {source}")]
    Io {
        #[source]
        source: io::Error,
        /// Explicit mutation-certainty classification. The executor attaches
        /// this at the operation boundary; a raw `?` from a provider defaults
        /// to `NeverRetry` so we never silently replay an ambiguous mutation.
        disposition: crate::transfer_queue::RetryDisposition,
    },
}

impl TransferExecutionError {
    /// A remote write/commit whose outcome may already be partially applied on
    /// the server. Never auto-replayed: exactly one attempt.
    pub fn ambiguous(source: io::Error) -> Self {
        Self::Io {
            source,
            disposition: crate::transfer_queue::RetryDisposition::AmbiguousMutation,
        }
    }

    /// A read-side or staged-local failure where no remote mutation was
    /// committed (or a local staged destination was not finalized). Safe to
    /// replay because restart is idempotent at the local boundary.
    pub fn safe_to_retry(source: io::Error) -> Self {
        Self::Io {
            source,
            disposition: crate::transfer_queue::RetryDisposition::SafeToRetry,
        }
    }

    /// Mutation-certainty classification consumed by the queue runtime.
    pub fn retry_disposition(&self) -> crate::transfer_queue::RetryDisposition {
        match self {
            // Cancelled is terminal; do not retry under any policy.
            Self::Cancelled { .. } => crate::transfer_queue::RetryDisposition::NeverRetry,
            Self::InvalidPlan { .. } => crate::transfer_queue::RetryDisposition::NeverRetry,
            Self::RsyncFailed { .. } => crate::transfer_queue::RetryDisposition::NeverRetry,
            Self::Worker(_) => crate::transfer_queue::RetryDisposition::NeverRetry,
            Self::Io { disposition, .. } => *disposition,
        }
    }

    /// Remap the mutation-certainty disposition of an already-built error
    /// (used at operation boundaries where the caller knows the phase).
    pub fn with_disposition(
        mut self,
        disposition: crate::transfer_queue::RetryDisposition,
    ) -> Self {
        if let Self::Io {
            disposition: slot, ..
        } = &mut self
        {
            *slot = disposition;
        }
        self
    }
}

impl From<io::Error> for TransferExecutionError {
    fn from(source: io::Error) -> Self {
        Self::Io {
            source,
            disposition: crate::transfer_queue::RetryDisposition::NeverRetry,
        }
    }
}

/// Preserve a typed disposition already carried inside the io::Error (e.g.
/// RecoveryRequired from a failed multipart abort). Genuine io errors stay
/// fail-closed as AmbiguousMutation (never blind-replayed).
pub(crate) fn classify_upload_error(error: io::Error) -> TransferExecutionError {
    let typed = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<TransferExecutionError>())
        .map(TransferExecutionError::retry_disposition);
    match typed {
        Some(disposition) => TransferExecutionError::Io {
            source: error,
            disposition,
        },
        None => TransferExecutionError::ambiguous(error),
    }
}

fn classify_webdav_upload_tree_error(error: io::Error) -> TransferExecutionError {
    if error.kind() == io::ErrorKind::Interrupted {
        TransferExecutionError::Cancelled { completed: 0 }
    } else if error.get_ref().is_some_and(|inner| {
        inner.downcast_ref::<UploadTreeCleanupFailure>().is_some()
            || inner.downcast_ref::<UploadTreeRootAmbiguous>().is_some()
    }) {
        TransferExecutionError::Io {
            source: error,
            disposition: crate::transfer_queue::RetryDisposition::RecoveryRequired,
        }
    } else {
        TransferExecutionError::Io {
            source: error,
            disposition: crate::transfer_queue::RetryDisposition::NeverRetry,
        }
    }
}

fn classify_webdav_copy_tree_error(error: io::Error) -> TransferExecutionError {
    if error.kind() == io::ErrorKind::Interrupted {
        return TransferExecutionError::Cancelled { completed: 0 };
    }
    match error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<CopyTreeFailure>())
    {
        Some(CopyTreeFailure::RootAmbiguous { .. } | CopyTreeFailure::CleanupFailure { .. }) => {
            TransferExecutionError::Io {
                source: error,
                disposition: crate::transfer_queue::RetryDisposition::RecoveryRequired,
            }
        }
        Some(CopyTreeFailure::AmbiguousMutation { .. }) => TransferExecutionError::Io {
            source: error,
            // #275: destination mutation certainty is lost even when best-effort
            // owned-root cleanup succeeds. Require operator recovery evidence;
            // never let the queue auto-replay this remote mutation.
            disposition: crate::transfer_queue::RetryDisposition::RecoveryRequired,
        },
        None => TransferExecutionError::Io {
            source: error,
            disposition: crate::transfer_queue::RetryDisposition::NeverRetry,
        },
    }
}

fn classify_webdav_move_tree_error(error: io::Error) -> TransferExecutionError {
    if error.kind() == io::ErrorKind::Interrupted {
        return TransferExecutionError::Cancelled { completed: 0 };
    }

    if let Some(failure) = error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<MoveTreeFailure>())
    {
        return match failure {
            MoveTreeFailure::CancelledBeforeSourceDelete { completed, .. } => {
                TransferExecutionError::Cancelled {
                    completed: *completed,
                }
            }
            MoveTreeFailure::DestinationChanged { .. }
            | MoveTreeFailure::CleanupFailure { .. }
            | MoveTreeFailure::RecoveryRequired { .. } => TransferExecutionError::Io {
                source: error,
                disposition: crate::transfer_queue::RetryDisposition::RecoveryRequired,
            },
            MoveTreeFailure::PartialSourceDelete { .. } => TransferExecutionError::Io {
                source: error,
                disposition: crate::transfer_queue::RetryDisposition::NeverRetry,
            },
        };
    }

    // The Move copy phase deliberately reuses the already accepted CopyTree
    // executor. Preserve its typed ambiguity/recovery semantics verbatim.
    if error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<CopyTreeFailure>())
        .is_some()
    {
        return classify_webdav_copy_tree_error(error);
    }

    TransferExecutionError::Io {
        source: error,
        disposition: crate::transfer_queue::RetryDisposition::NeverRetry,
    }
}

fn classify_webdav_tree_error(error: io::Error) -> TransferExecutionError {
    if error.kind() == io::ErrorKind::Interrupted {
        TransferExecutionError::Cancelled { completed: 0 }
    } else if error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<TreeCleanupFailure>().is_some())
    {
        TransferExecutionError::Io {
            source: error,
            disposition: crate::transfer_queue::RetryDisposition::RecoveryRequired,
        }
    } else {
        TransferExecutionError::Io {
            source: error,
            disposition: crate::transfer_queue::RetryDisposition::NeverRetry,
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("WebDAV batch root '{item}' failed after {completed} of {total} completed: {source}")]
struct WebDavBatchFailure {
    item: String,
    completed: usize,
    total: usize,
    #[source]
    source: Box<TransferExecutionError>,
}

fn webdav_batch_failure_disposition(
    error: &TransferExecutionError,
) -> crate::transfer_queue::RetryDisposition {
    match error.retry_disposition() {
        crate::transfer_queue::RetryDisposition::RecoveryRequired => {
            crate::transfer_queue::RetryDisposition::RecoveryRequired
        }
        crate::transfer_queue::RetryDisposition::AmbiguousMutation => {
            crate::transfer_queue::RetryDisposition::AmbiguousMutation
        }
        _ => crate::transfer_queue::RetryDisposition::NeverRetry,
    }
}

async fn execute_webdav_batch_item(
    provider: &WebDavProvider,
    spec: &WebDavTransferSpec,
    cancel: Arc<AtomicBool>,
    pause: crate::transfer_queue::PauseGate,
) -> Result<(), TransferExecutionError> {
    let mut discard_progress = |_| {};
    match spec {
        WebDavTransferSpec::UploadOne { .. } => {
            webdav_upload_one(
                provider,
                spec,
                WebDavOverwritePolicy::Forbid,
                cancel,
                &mut discard_progress,
            )
            .await
            .map_err(classify_upload_error)?;
        }
        WebDavTransferSpec::UploadTree { .. } => {
            webdav_upload_tree(provider, spec, cancel, pause, &mut discard_progress)
                .await
                .map_err(classify_webdav_upload_tree_error)?;
        }
        WebDavTransferSpec::DownloadOne { .. } => {
            webdav_download_one(
                provider,
                spec,
                WebDavOverwritePolicy::Forbid,
                cancel,
                pause,
                &mut discard_progress,
            )
            .await
            .map_err(TransferExecutionError::from)?;
        }
        WebDavTransferSpec::DownloadTree { .. } => {
            webdav_download_tree(provider, spec, cancel, pause, &mut discard_progress)
                .await
                .map_err(classify_webdav_tree_error)?;
        }
        WebDavTransferSpec::CopyTree { .. } | WebDavTransferSpec::MoveTree { .. } => {
            return Err(TransferExecutionError::InvalidPlan {
                method: TransferMethod::WebDav,
                reason: "WebDAV remote tree transaction cannot be nested in a batch".into(),
            });
        }
        WebDavTransferSpec::Batch { .. } => {
            return Err(TransferExecutionError::InvalidPlan {
                method: TransferMethod::WebDav,
                reason: "nested WebDAV transfer batch".into(),
            });
        }
    }
    Ok(())
}

async fn execute_webdav_batch(
    provider: &WebDavProvider,
    target: &str,
    items: &[WebDavTransferSpec],
    names: &[String],
    cancel: Arc<AtomicBool>,
    pause: crate::transfer_queue::PauseGate,
    on_progress: &mut impl FnMut(TypedTransferProgress),
) -> Result<TransferOutcome, TransferExecutionError> {
    if items.len() < 2 || names.len() != items.len() {
        return Err(TransferExecutionError::InvalidPlan {
            method: TransferMethod::WebDav,
            reason: "WebDAV batch requires matching root specs and names".into(),
        });
    }
    if items.iter().any(|item| {
        matches!(
            item,
            WebDavTransferSpec::Batch { .. }
                | WebDavTransferSpec::CopyTree { .. }
                | WebDavTransferSpec::MoveTree { .. }
        ) || item.target() != target
    }) {
        return Err(TransferExecutionError::InvalidPlan {
            method: TransferMethod::WebDav,
            reason: "WebDAV batch contains a nested/remote transaction or mixed-target root".into(),
        });
    }

    let total = items.len();
    let mut completed = 0usize;
    for (index, item) in items.iter().enumerate() {
        pause.checkpoint().await;
        ensure_not_cancelled(&cancel, completed)?;
        match execute_webdav_batch_item(provider, item, cancel.clone(), pause.clone()).await {
            Ok(()) => {
                completed += 1;
                on_progress(TypedTransferProgress::Items {
                    completed: completed as u64,
                    total: Some(total as u64),
                });
            }
            Err(TransferExecutionError::Cancelled { .. }) => {
                return Err(TransferExecutionError::Cancelled { completed });
            }
            Err(error) => {
                let disposition = webdav_batch_failure_disposition(&error);
                return Err(TransferExecutionError::Io {
                    source: io::Error::other(WebDavBatchFailure {
                        item: names[index].clone(),
                        completed,
                        total,
                        source: Box::new(error),
                    }),
                    disposition,
                });
            }
        }
    }

    Ok(TransferOutcome { completed, total })
}

/// Execute a previously validated transfer plan without blocking the async TUI.
///
/// Native filesystem work runs on Tokio's blocking pool. External processes use
/// Tokio process I/O. Remote async executors can therefore plug into the same
/// contract without `block_on` bridges.
pub async fn execute_transfer(
    plan: &TransferPlan,
    names: &[String],
    registry: &ProviderRegistry,
    cancel: Arc<AtomicBool>,
    pause: crate::transfer_queue::PauseGate,
    mut on_progress: impl FnMut(TypedTransferProgress),
) -> Result<TransferOutcome, TransferExecutionError> {
    match plan.method {
        TransferMethod::Native => {
            execute_native(plan, names, cancel, pause, &mut on_progress).await
        }
        TransferMethod::Rsync => {
            execute_rsync(plan, names, registry, cancel, &mut on_progress).await
        }
        TransferMethod::Sftp => {
            // Fail closed until the SFTP implementation exposes the actual
            // transfer/commit phase on every failure. `Copy` is not enough to
            // prove restart safety: uploads have remote stage/backup/rename
            // boundaries and downloads have local finalization boundaries.
            // Raw provider/executor errors therefore keep their own typed
            // disposition; unclassified I/O remains NeverRetry.
            sftp_copy::execute_sftp_copy(plan, names, cancel, pause, &mut on_progress).await
        }
        TransferMethod::Scp => Err(TransferExecutionError::InvalidPlan {
            method: plan.method,
            reason: "SCP executor is not implemented".into(),
        }),
        TransferMethod::Archive => {
            let spec =
                plan.archive_spec
                    .as_ref()
                    .ok_or_else(|| TransferExecutionError::InvalidPlan {
                        method: plan.method,
                        reason: "archive transfer plan missing frozen spec".into(),
                    })?;
            let (Location::Archive { archive, .. }, Location::Local(destination_root)) =
                (&plan.source, &plan.destination)
            else {
                return Err(TransferExecutionError::InvalidPlan {
                    method: plan.method,
                    reason: "archive extraction requires Archive source and Local destination"
                        .into(),
                });
            };
            if plan.intent != TransferIntent::Copy
                || names.len() != 1
                || spec.local_destination.parent() != Some(destination_root.as_path())
            {
                return Err(TransferExecutionError::InvalidPlan {
                    method: plan.method,
                    reason:
                        "archive extraction requires one frozen member in the Local destination"
                            .into(),
                });
            }
            archive_extract::extract_one(archive, spec, cancel, pause, &mut on_progress).await?;
            Ok(TransferOutcome {
                completed: 1,
                total: 1,
            })
        }
        TransferMethod::S3 => {
            let spec =
                plan.s3_spec
                    .as_ref()
                    .ok_or_else(|| TransferExecutionError::InvalidPlan {
                        method: plan.method,
                        reason: "S3 transfer plan missing frozen spec".into(),
                    })?;
            let provider = registry
                .s3_provider_for_transfer(spec.target())
                .map_err(|e| TransferExecutionError::InvalidPlan {
                    method: TransferMethod::S3,
                    reason: e.to_string(),
                })?;
            if [&plan.source, &plan.destination]
                .iter()
                .any(|side| matches!(side, Location::Sftp { .. }))
            {
                return Box::pin(s3_over_ssh(
                    &provider,
                    plan,
                    spec,
                    names,
                    registry,
                    cancel,
                    pause,
                    &mut on_progress,
                ))
                .await;
            }
            let source = if plan.intent == TransferIntent::Move {
                Some(MoveSource::record(&provider, spec, &cancel).await?)
            } else {
                None
            };
            let stop = cancel.clone();
            let files = Box::pin(copy_s3(
                &provider,
                spec,
                true,
                cancel,
                pause,
                &mut on_progress,
            ))
            .await?;
            if let Some(source) = source {
                source.delete(&provider, &stop).await?;
            }
            Ok(TransferOutcome {
                completed: files,
                total: files,
            })
        }
        TransferMethod::WebDav => {
            let spec =
                plan.webdav_spec
                    .as_ref()
                    .ok_or_else(|| TransferExecutionError::InvalidPlan {
                        method: plan.method,
                        reason: "WebDAV transfer plan missing frozen spec".into(),
                    })?;
            if let WebDavTransferSpec::CopyTree {
                source,
                destination_root,
            } = spec
            {
                let source_provider = registry
                    .webdav_provider_for_transfer(&source.target)
                    .map_err(|error| TransferExecutionError::InvalidPlan {
                        method: TransferMethod::WebDav,
                        reason: error.to_string(),
                    })?;
                let destination_provider = registry
                    .webdav_provider_for_transfer(&destination_root.target)
                    .map_err(|error| TransferExecutionError::InvalidPlan {
                        method: TransferMethod::WebDav,
                        reason: error.to_string(),
                    })?;
                let items = webdav_copy_tree(
                    &source_provider,
                    &destination_provider,
                    spec,
                    cancel.clone(),
                    pause,
                    &mut on_progress,
                )
                .await
                .map_err(classify_webdav_copy_tree_error)?;
                return Ok(TransferOutcome {
                    completed: items,
                    total: items,
                });
            }
            if let WebDavTransferSpec::MoveTree {
                source,
                destination_root,
            } = spec
            {
                if plan.intent != TransferIntent::Move {
                    return Err(TransferExecutionError::InvalidPlan {
                        method: TransferMethod::WebDav,
                        reason: "WebDAV MoveTree requires TransferIntent::Move".into(),
                    });
                }
                let source_provider = registry
                    .webdav_provider_for_transfer(&source.target)
                    .map_err(|error| TransferExecutionError::InvalidPlan {
                        method: TransferMethod::WebDav,
                        reason: error.to_string(),
                    })?;
                let destination_provider = registry
                    .webdav_provider_for_transfer(&destination_root.target)
                    .map_err(|error| TransferExecutionError::InvalidPlan {
                        method: TransferMethod::WebDav,
                        reason: error.to_string(),
                    })?;
                let items = webdav_move_tree(
                    source_provider,
                    destination_provider,
                    spec,
                    cancel.clone(),
                    pause,
                    &mut on_progress,
                )
                .await
                .map_err(classify_webdav_move_tree_error)?;
                return Ok(TransferOutcome {
                    completed: items,
                    total: items,
                });
            }

            let target = spec.target();
            let provider = registry.webdav_provider_for_transfer(target).map_err(|e| {
                TransferExecutionError::InvalidPlan {
                    method: TransferMethod::WebDav,
                    reason: e.to_string(),
                }
            })?;
            match spec {
                WebDavTransferSpec::UploadOne { .. } => {
                    webdav_upload_one(
                        &provider,
                        spec,
                        WebDavOverwritePolicy::Forbid,
                        cancel.clone(),
                        &mut on_progress,
                    )
                    .await
                    .map_err(classify_upload_error)?;
                }
                WebDavTransferSpec::UploadTree { .. } => {
                    let items = webdav_upload_tree(
                        &provider,
                        spec,
                        cancel.clone(),
                        pause,
                        &mut on_progress,
                    )
                    .await
                    .map_err(classify_webdav_upload_tree_error)?;
                    return Ok(TransferOutcome {
                        completed: items,
                        total: items,
                    });
                }
                WebDavTransferSpec::DownloadOne { .. } => {
                    // As with S3 download, plain io::Error currently crosses
                    // both staged-read and local persist/post-commit phases.
                    // Keep it NeverRetry until the phase itself is encoded in
                    // the error rather than inferred from the operation name.
                    webdav_download_one(
                        &provider,
                        spec,
                        WebDavOverwritePolicy::Forbid,
                        cancel.clone(),
                        pause,
                        &mut on_progress,
                    )
                    .await
                    .map_err(TransferExecutionError::from)?;
                }
                WebDavTransferSpec::DownloadTree { .. } => {
                    let items = webdav_download_tree(
                        &provider,
                        spec,
                        cancel.clone(),
                        pause,
                        &mut on_progress,
                    )
                    .await
                    .map_err(classify_webdav_tree_error)?;
                    // Stable item semantics: selected root + every manifest
                    // descendant. Full completion is reported only here.
                    return Ok(TransferOutcome {
                        completed: items,
                        total: items,
                    });
                }
                WebDavTransferSpec::CopyTree { .. } | WebDavTransferSpec::MoveTree { .. } => {
                    unreachable!(
                        "remote tree transactions are handled before the single-provider WebDAV executor"
                    )
                }
                WebDavTransferSpec::Batch { target, items } => {
                    return execute_webdav_batch(
                        &provider,
                        target,
                        items,
                        names,
                        cancel.clone(),
                        pause,
                        &mut on_progress,
                    )
                    .await;
                }
            }
            Ok(TransferOutcome {
                completed: 1,
                total: 1,
            })
        }
    }
}

async fn execute_native(
    plan: &TransferPlan,
    names: &[String],
    cancel: Arc<AtomicBool>,
    pause: crate::transfer_queue::PauseGate,
    on_progress: &mut impl FnMut(TypedTransferProgress),
) -> Result<TransferOutcome, TransferExecutionError> {
    let (Location::Local(src), Location::Local(dst)) = (&plan.source, &plan.destination) else {
        return Err(TransferExecutionError::InvalidPlan {
            method: TransferMethod::Native,
            reason: "native executor currently requires local source and destination".into(),
        });
    };

    let src = src.clone();
    let dst = dst.clone();
    let intent = plan.intent;
    if intent == TransferIntent::Synchronize {
        return Err(TransferExecutionError::InvalidPlan {
            method: TransferMethod::Native,
            reason: "native synchronization is not implemented".into(),
        });
    }
    let worker = |error: tokio::task::JoinError| TransferExecutionError::Worker(error.to_string());

    // Bytes to copy, or 0 when there are none: a move within one disk is a
    // rename. One job must keep one progress unit, so this is decided first.
    let total_bytes = {
        let (src, dst, names) = (src.clone(), dst.clone(), names.to_vec());
        tokio::task::spawn_blocking(move || -> io::Result<u64> {
            if intent == TransferIntent::Move {
                // Report any conflict before the first item moves.
                LocalFs::ensure_absent(&dst, &names)?;
            }
            Ok(LocalFs::bytes_to_copy(
                &src,
                &dst,
                &names,
                intent == TransferIntent::Move,
            ))
        })
        .await
        .map_err(worker)??
    };

    let total = names.len();
    let mut completed = 0;
    let copied = Arc::new(AtomicU64::new(0));
    let bytes = |copied: &AtomicU64| {
        let done = copied.load(Ordering::Relaxed);
        TypedTransferProgress::Bytes {
            completed: done,
            // Files may grow while they are being copied.
            total: Some(total_bytes.max(done)),
        }
    };

    let mut tick = tokio::time::interval(Duration::from_millis(200));
    for name in names {
        pause.checkpoint().await;
        ensure_not_cancelled(&cancel, completed)?;
        let (src, dst, one) = (src.clone(), dst.clone(), [name.clone()]);
        let runtime = tokio::runtime::Handle::current();
        let (pause, stop, count) = (pause.clone(), cancel.clone(), copied.clone());
        let mut work = tokio::task::spawn_blocking(move || {
            // Runs after every chunk: count it, then honour pause and cancel.
            let mut on_chunk = |bytes| {
                count.fetch_add(bytes, Ordering::Relaxed);
                runtime.block_on(pause.checkpoint());
                if stop.load(Ordering::Acquire) {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
                }
                Ok(())
            };
            if intent == TransferIntent::Move {
                LocalFs::move_files_with(&src, &dst, &one, &mut on_chunk)
            } else {
                LocalFs::copy_files_with(&src, &dst, &one, &mut on_chunk)
            }
        });
        let result = loop {
            tokio::select! {
                result = &mut work => break result.map_err(worker)?,
                _ = tick.tick(), if total_bytes > 0 => on_progress(bytes(&copied)),
            }
        };
        if let Err(error) = result {
            if error.kind() == io::ErrorKind::Interrupted {
                ensure_not_cancelled(&cancel, completed)?;
            }
            return Err(error.into());
        }

        completed += 1;
        on_progress(if total_bytes > 0 {
            bytes(&copied)
        } else {
            TypedTransferProgress::Items {
                completed: completed as u64,
                total: Some(total as u64),
            }
        });
    }

    Ok(TransferOutcome { completed, total })
}

/// Local <-> S3 copy of one frozen item. Returns the number of files.
/// `resume`: a failure keeps what is there, and the same copy continues it.
async fn copy_s3(
    provider: &S3Provider,
    spec: &S3TransferSpec,
    resume: bool,
    cancel: Arc<AtomicBool>,
    pause: crate::transfer_queue::PauseGate,
    on_progress: &mut impl FnMut(TypedTransferProgress),
) -> Result<usize, TransferExecutionError> {
    // Boxed: these futures are large, and a worker thread has 2 MiB of stack.
    let mut files = 1;
    match spec {
        S3TransferSpec::UploadOne {
            local_source,
            destination,
        } => {
            let log = resume
                .then(|| {
                    let object = destination;
                    ResumeLog::open(&object.target, &object.bucket, &object.key, local_source)
                })
                .transpose()?
                .map(Mutex::new);
            let result = Box::pin(s3_upload::upload_logged(
                provider,
                spec,
                s3_upload::S3OverwritePolicy::Forbid,
                log.as_ref(),
                cancel.clone(),
                on_progress,
            ))
            .await;
            if let Some(log) = log.and_then(|log| log.into_inner().ok())
                && (result.is_ok() || cancel.load(Ordering::Acquire) || log.started.is_empty())
            {
                log.remove();
            }
            result.map_err(classify_upload_error)?;
        }
        S3TransferSpec::DownloadOne { .. } => {
            // Only failures before the final rename are typed SafeToRetry.
            let mut started = false;
            let result = Box::pin(s3_download::download_one(
                provider,
                spec,
                cancel,
                pause,
                &mut |event| {
                    started |= event.completed() > 0;
                    on_progress(event);
                },
            ))
            .await;
            result.map_err(|error| match error {
                TransferExecutionError::Io {
                    source,
                    disposition: disposition @ crate::transfer_queue::RetryDisposition::SafeToRetry,
                } if resume && started => TransferExecutionError::Io {
                    source: io::Error::new(
                        source.kind(),
                        format!("{source}; {}", s3_upload::CONTINUE_HINT),
                    ),
                    disposition,
                },
                other => other,
            })?;
        }
        S3TransferSpec::UploadTree {
            local_source,
            destination,
        } => {
            files = Box::pin(s3_tree::upload_tree(
                provider,
                local_source,
                destination,
                resume,
                cancel,
                pause,
                on_progress,
            ))
            .await?;
        }
        S3TransferSpec::DownloadTree {
            source,
            local_destination,
        } => {
            files = Box::pin(s3_tree::download_tree(
                provider,
                source,
                local_destination,
                resume,
                cancel,
                pause,
                on_progress,
            ))
            .await?;
        }
    }
    Ok(files)
}

/// S3 <-> SFTP copy through a private temporary folder on this computer, which
/// is always removed. The local side of `spec` is the bare item name.
/// shortcut: needs local disk space for one item at a time; stream single files
/// directly if that ever gets in the way.
#[allow(clippy::too_many_arguments)]
async fn s3_over_ssh(
    provider: &S3Provider,
    plan: &TransferPlan,
    spec: &S3TransferSpec,
    names: &[String],
    registry: &ProviderRegistry,
    cancel: Arc<AtomicBool>,
    pause: crate::transfer_queue::PauseGate,
    on_progress: &mut impl FnMut(TypedTransferProgress),
) -> Result<TransferOutcome, TransferExecutionError> {
    let cache = dirs::cache_dir().unwrap_or_else(std::env::temp_dir);
    std::fs::create_dir_all(&cache)?;
    let stage = tempfile::Builder::new()
        .prefix("arx-s3-ssh-")
        .tempdir_in(cache)?;
    let here = Location::Local(stage.path().to_path_buf());
    let mut spec = spec.clone();
    let (local, folder, upload) = match &mut spec {
        S3TransferSpec::UploadOne { local_source, .. } => (local_source, false, true),
        S3TransferSpec::UploadTree { local_source, .. } => (local_source, true, true),
        S3TransferSpec::DownloadOne {
            local_destination, ..
        } => (local_destination, false, false),
        S3TransferSpec::DownloadTree {
            local_destination, ..
        } => (local_destination, true, false),
    };
    *local = stage.path().join(&*local);

    let mut ssh = plan.clone();
    ssh.s3_spec = None;
    // The SFTP executor copies single files only.
    ssh.method = if folder {
        TransferMethod::Rsync
    } else {
        TransferMethod::Sftp
    };
    if upload {
        ssh.destination = here;
    } else {
        ssh.source = here;
        refuse_existing(plan, names, registry).await?;
    }

    // One bar for both halves: every byte travels twice.
    let mut size = 0;
    let first = &mut |event: TypedTransferProgress| {
        if let Some(total) = event.total() {
            size = total;
            on_progress(TypedTransferProgress::Bytes {
                completed: event.completed(),
                total: Some(total * 2),
            });
        }
    };
    if upload {
        copy_over_ssh(&ssh, names, registry, cancel.clone(), pause.clone(), first).await?;
    } else {
        copy_s3(provider, &spec, false, cancel.clone(), pause.clone(), first).await?;
    }
    let second = &mut |event: TypedTransferProgress| {
        let total = event.total().unwrap_or(1).max(1);
        let done = u128::from(size) * u128::from(event.completed()) / u128::from(total);
        on_progress(TypedTransferProgress::Bytes {
            completed: size + done as u64,
            total: Some(size * 2),
        });
    };
    if upload {
        copy_s3(provider, &spec, false, cancel, pause, second).await?;
    } else {
        refuse_existing(plan, names, registry).await?;
        copy_over_ssh(&ssh, names, registry, cancel, pause, second).await?;
    }
    Ok(TransferOutcome {
        completed: 1,
        total: 1,
    })
}

async fn copy_over_ssh(
    plan: &TransferPlan,
    names: &[String],
    registry: &ProviderRegistry,
    cancel: Arc<AtomicBool>,
    pause: crate::transfer_queue::PauseGate,
    on_progress: &mut impl FnMut(TypedTransferProgress),
) -> Result<TransferOutcome, TransferExecutionError> {
    if plan.method == TransferMethod::Rsync {
        execute_rsync(plan, names, registry, cancel, on_progress).await
    } else {
        sftp_copy::execute_sftp_copy(plan, names, cancel, pause, on_progress).await
    }
}

async fn execute_rsync(
    plan: &TransferPlan,
    names: &[String],
    registry: &ProviderRegistry,
    cancel: Arc<AtomicBool>,
    on_progress: &mut impl FnMut(TypedTransferProgress),
) -> Result<TransferOutcome, TransferExecutionError> {
    if matches!(
        (&plan.source, &plan.destination),
        (Location::Sftp { .. }, Location::Sftp { .. })
    ) {
        return Err(TransferExecutionError::InvalidPlan {
            method: TransferMethod::Rsync,
            reason: "remote-to-remote rsync is not supported".into(),
        });
    }

    // One process for the whole selection, so progress has one honest total.
    // shortcut: names go on the command line; use --files-from if selections
    // ever outgrow the OS argument limit (rsync then fails to start).
    ensure_not_cancelled(&cancel, 0)?;
    let args = build_rsync_args(plan, names)?;
    let moving = plan.intent == TransferIntent::Move;
    if moving {
        refuse_existing(plan, names, registry).await?;
    }
    run_rsync(&args, remote_alias(plan), &cancel, on_progress).await?;
    if moving {
        remove_moved(plan, names, registry, args, &cancel).await?;
    }

    let total = if plan.intent == TransferIntent::Synchronize {
        1
    } else {
        names.len()
    };
    Ok(TransferOutcome {
        completed: total,
        total,
    })
}

/// A move never replaces anything, unlike a copy, which keeps a backup.
async fn refuse_existing(
    plan: &TransferPlan,
    names: &[String],
    registry: &ProviderRegistry,
) -> Result<(), TransferExecutionError> {
    let (provider, path) = registry.provider_for_location(&plan.destination)?;
    let existing = provider.list_async(&path).await?;
    match existing.iter().find(|entry| names.contains(&entry.name)) {
        Some(entry) => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists at the destination", entry.name),
        )
        .into()),
        None => Ok(()),
    }
}

/// Second rsync run: compare every file by checksum and delete the originals
/// that match. A file that changed since the first run is copied again first.
async fn remove_moved(
    plan: &TransferPlan,
    names: &[String],
    registry: &ProviderRegistry,
    mut args: Vec<OsString>,
    cancel: &AtomicBool,
) -> Result<(), TransferExecutionError> {
    args.insert(0, "--checksum".into());
    args.insert(0, "--remove-source-files".into());
    match run_rsync(&args, remote_alias(plan), cancel, &mut |_| {}).await {
        Ok(()) => {}
        Err(TransferExecutionError::Cancelled { .. }) => {
            return Err(io::Error::other(
                "copied; cancelled while removing the originals, some may remain",
            )
            .into());
        }
        Err(error) => {
            return Err(io::Error::other(format!(
                "copied, but not every original was removed: {error}"
            ))
            .into());
        }
    }
    let (provider, path) = registry.provider_for_location(&plan.source)?;
    remove_emptied_folders(provider.as_ref(), &path, names).await
}

fn remote_alias(plan: &TransferPlan) -> Option<&str> {
    [&plan.source, &plan.destination]
        .into_iter()
        .find_map(|location| match location {
            Location::Sftp { host, .. } => Some(host.as_str()),
            _ => None,
        })
}

fn build_rsync_args(
    plan: &TransferPlan,
    names: &[String],
) -> Result<Vec<OsString>, TransferExecutionError> {
    let suffix = backup_suffix();
    let mut args = vec![
        OsString::from("--archive"),
        OsString::from("--partial"),
        OsString::from("--protect-args"),
        OsString::from("--backup"),
        OsString::from(format!("--suffix={suffix}")),
        // Whole-transfer progress: plain byte counts against a total known upfront.
        OsString::from("--info=progress2"),
        OsString::from("--no-human-readable"),
        OsString::from("--no-inc-recursive"),
        OsString::from("--"),
    ];
    if plan.intent == TransferIntent::Synchronize {
        args.push(endpoint_arg(&plan.source, None, true)?);
    } else {
        for name in names {
            args.push(endpoint_arg(&plan.source, Some(name), false)?);
        }
    }
    args.push(endpoint_arg(&plan.destination, None, false)?);
    Ok(args)
}

fn endpoint_arg(
    location: &Location,
    item: Option<&str>,
    sync_contents: bool,
) -> Result<OsString, TransferExecutionError> {
    match location {
        Location::Local(path) => {
            let path = match item {
                Some(name) => path.join(name),
                None if sync_contents => path.join("."),
                None => path.clone(),
            };
            Ok(path.into_os_string())
        }
        Location::Sftp { host, path } => {
            // An empty path means the login directory, which is not the root.
            let base = match path.trim_end_matches('/') {
                "" if path.starts_with('/') => "/".to_string(),
                "" => String::new(),
                base => format!("{base}/"),
            };
            let remote_path = match item {
                Some(name) => format!("{base}{name}"),
                None if sync_contents => format!("{base}."),
                None => base,
            };
            Ok(OsString::from(format!("{host}:{remote_path}")))
        }
        Location::Archive { .. } => Err(TransferExecutionError::InvalidPlan {
            method: TransferMethod::Rsync,
            reason: "rsync cannot address archive locations directly".into(),
        }),
        // ponytail: rsync cannot address S3; explicit typed rejection, no s3:// encode
        Location::S3 { .. } => Err(TransferExecutionError::InvalidPlan {
            method: TransferMethod::Rsync,
            reason: "rsync cannot address S3 locations directly".into(),
        }),
        Location::WebDav { .. } => Err(TransferExecutionError::InvalidPlan {
            method: TransferMethod::Rsync,
            reason: "rsync cannot address WebDAV locations directly".into(),
        }),
    }
}

async fn run_rsync(
    args: &[OsString],
    alias: Option<&str>,
    cancel: &AtomicBool,
    on_progress: &mut impl FnMut(TypedTransferProgress),
) -> Result<(), TransferExecutionError> {
    let mut command = tokio::process::Command::new("rsync");
    if std::env::var_os("RSYNC_RSH").is_none() {
        // ssh must report a missing key instead of prompting behind the TUI.
        let mut ssh = "ssh -oBatchMode=yes".to_string();
        for arg in alias
            .map(crate::remote::login::session_args)
            .unwrap_or_default()
        {
            ssh = format!("{ssh} {arg}");
        }
        command.env("RSYNC_RSH", ssh);
    }
    let mut child = command
        .args(args)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let (Some(mut stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(io::Error::other("rsync output was not piped").into());
    };
    let captured = Arc::new(Mutex::new(Vec::new()));
    let mut drain = tokio::spawn(drain_stderr(stderr, captured.clone()));

    let mut buffer = [0_u8; 4096];
    let mut line = Vec::new();
    let mut stdout_open = true;
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            let _ = child.kill().await;
            return Err(TransferExecutionError::Cancelled { completed: 0 });
        }
        tokio::select! {
            read = stdout.read(&mut buffer), if stdout_open => {
                let read = read?;
                stdout_open = read > 0;
                for &byte in &buffer[..read] {
                    if byte != b'\r' && byte != b'\n' {
                        line.push(byte);
                        continue;
                    }
                    if let Some(progress) = parse_rsync_progress(&line) {
                        on_progress(progress);
                    }
                    line.clear();
                }
            }
            status = child.wait(), if !stdout_open => break status?,
            _ = tokio::time::sleep(Duration::from_millis(50)) => {}
        }
    };
    if status.success() {
        drain.abort();
        return Ok(());
    }
    // A ControlPersist master may keep stderr open; do not wait for it.
    let _ = tokio::time::timeout(Duration::from_millis(500), &mut drain).await;
    drain.abort();
    let stderr = captured
        .lock()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    Err(TransferExecutionError::RsyncFailed {
        reason: rsync_failure(alias, &stderr, status.code()),
    })
}

/// One `--info=progress2` line: `  1234567  45%  10.00MB/s  0:00:01 (...)`.
fn parse_rsync_progress(line: &[u8]) -> Option<TypedTransferProgress> {
    let mut fields = std::str::from_utf8(line).ok()?.split_whitespace();
    // rsync 3.5 appends the unit: `1234567B`.
    let completed: u64 = fields.next()?.trim_end_matches('B').parse().ok()?;
    let percent: u64 = fields.next()?.strip_suffix('%')?.parse().ok()?;
    Some(TypedTransferProgress::Bytes {
        completed,
        // rsync prints no total, only a whole percentage of it.
        total: completed.saturating_mul(100).checked_div(percent),
    })
}

/// The line that names the cause; rsync's own closing lines only repeat the code.
fn rsync_failure(alias: Option<&str>, stderr: &str, code: Option<i32>) -> String {
    let cause: Vec<&str> = stderr
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with("rsync error:")
                && !line.contains("connection unexpectedly closed")
        })
        .collect();
    let exit = code.map_or_else(
        || "rsync was killed".to_string(),
        |code| format!("exit code {code}"),
    );
    // rsync reports a failed login as 255 or 12, so go by what ssh printed.
    let from_ssh = cause.iter().any(|line| {
        line.starts_with("ssh: ")
            || line.contains("Host key verification failed")
            || line.contains("Permission denied (publickey")
            || line.contains("Permission denied (password")
            || line.contains("Permission denied (keyboard")
    });
    match (alias, cause.last()) {
        (Some(alias), _) if from_ssh => connect_failure(alias, &cause.join("\n"), &exit),
        (_, Some(line)) => {
            let line: String = line.chars().filter(|c| !c.is_control()).collect();
            format!("{} ({exit})", line.trim_start_matches("rsync: "))
        }
        (_, None) => exit,
    }
}

fn ensure_not_cancelled(
    cancel: &AtomicBool,
    completed: usize,
) -> Result<(), TransferExecutionError> {
    if cancel.load(Ordering::Relaxed) {
        Err(TransferExecutionError::Cancelled { completed })
    } else {
        Ok(())
    }
}

fn backup_suffix() -> String {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    format!(".arx-bak-{stamp}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::S3TargetConfig;
    use crate::vfs::S3ObjectRef;
    use std::fs;
    use std::path::PathBuf;

    fn local(path: PathBuf) -> Location {
        Location::Local(path)
    }

    fn sftp(host: &str, path: &str) -> Location {
        Location::Sftp {
            host: host.into(),
            path: path.into(),
        }
    }

    #[test]
    fn recursive_upload_recovery_classification() {
        let ambiguous = io::Error::other(UploadTreeRootAmbiguous {
            target: "dav".into(),
            logical_path: "/root".into(),
            reason: "timeout".into(),
        });
        assert_eq!(
            classify_webdav_upload_tree_error(ambiguous).retry_disposition(),
            crate::transfer_queue::RetryDisposition::RecoveryRequired
        );
        let cleanup = io::Error::other(UploadTreeCleanupFailure {
            target: "dav".into(),
            logical_path: "/root".into(),
            original: "PUT failed".into(),
            cleanup: "DELETE timeout".into(),
        });
        assert_eq!(
            classify_webdav_upload_tree_error(cleanup).retry_disposition(),
            crate::transfer_queue::RetryDisposition::RecoveryRequired
        );
        assert!(matches!(
            classify_webdav_upload_tree_error(io::Error::new(
                io::ErrorKind::Interrupted,
                "cancelled"
            )),
            TransferExecutionError::Cancelled { completed: 0 }
        ));
    }

    #[test]
    fn webdav_move_terminal_states_are_never_blindly_retried() {
        let cancelled = classify_webdav_move_tree_error(io::Error::other(
            MoveTreeFailure::CancelledBeforeSourceDelete {
                completed: 7,
                total: 14,
            },
        ));
        assert!(matches!(
            cancelled,
            TransferExecutionError::Cancelled { completed: 7 }
        ));

        let partial = classify_webdav_move_tree_error(io::Error::other(
            MoveTreeFailure::PartialSourceDelete {
                completed: 2,
                total: 7,
                reason: "locked".into(),
            },
        ));
        assert_eq!(
            partial.retry_disposition(),
            crate::transfer_queue::RetryDisposition::NeverRetry
        );

        let recovery =
            classify_webdav_move_tree_error(io::Error::other(MoveTreeFailure::RecoveryRequired {
                completed: 2,
                total: 7,
                reason: "ambiguous delete".into(),
            }));
        assert_eq!(
            recovery.retry_disposition(),
            crate::transfer_queue::RetryDisposition::RecoveryRequired
        );
    }

    #[test]
    fn recursive_cleanup_failure_is_recovery_required_r20() {
        let error = io::Error::other(TreeCleanupFailure {
            root: std::path::PathBuf::from("/tmp/partial-tree"),
            original: "GET failed".into(),
            cleanup: "permission denied".into(),
        });
        let classified = classify_webdav_tree_error(error);
        assert_eq!(
            classified.retry_disposition(),
            crate::transfer_queue::RetryDisposition::RecoveryRequired
        );
        assert!(classified.to_string().contains("/tmp/partial-tree"));
        assert_eq!(
            classify_webdav_tree_error(io::Error::other("ordinary tree failure"))
                .retry_disposition(),
            crate::transfer_queue::RetryDisposition::NeverRetry
        );
        let cancelled =
            classify_webdav_tree_error(io::Error::new(io::ErrorKind::Interrupted, "cancelled"));
        assert!(matches!(
            &cancelled,
            TransferExecutionError::Cancelled { completed: 0 }
        ));
        assert_eq!(
            cancelled.retry_disposition(),
            crate::transfer_queue::RetryDisposition::NeverRetry
        );
    }

    #[tokio::test]
    async fn cancelling_inside_a_large_local_copy_leaves_nothing() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        // Sparse, so the size costs no disk space on the source side.
        let size = 2 * 1024 * 1024 * 1024;
        let file = fs::File::create(src.path().join("big")).unwrap();
        file.set_len(size).unwrap();

        let plan = TransferPlan {
            source: local(src.path().to_path_buf()),
            destination: local(dst.path().to_path_buf()),
            intent: TransferIntent::Copy,
            method: TransferMethod::Native,
            archive_spec: None,
            s3_spec: None,
            webdav_spec: None,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let result = execute_transfer(
            &plan,
            &["big".to_string()],
            &ProviderRegistry::new(),
            cancel,
            crate::transfer_queue::PauseGate::disabled(),
            // The first report comes before the copy can finish.
            move |event| {
                assert_eq!(event.total(), Some(size));
                stop.store(true, Ordering::Release);
            },
        )
        .await;
        assert!(matches!(
            result,
            Err(TransferExecutionError::Cancelled { completed: 0 })
        ));
        assert_eq!(fs::read_dir(dst.path()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn native_copy_executes_and_reports_progress() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("a.txt"), b"a").unwrap();
        fs::write(src.path().join("b.txt"), b"b").unwrap();

        let plan = TransferPlan {
            source: local(src.path().to_path_buf()),
            destination: local(dst.path().to_path_buf()),
            intent: TransferIntent::Copy,
            method: TransferMethod::Native,
            archive_spec: None,
            s3_spec: None,
            webdav_spec: None,
        };
        let cancel = Arc::new(AtomicBool::new(false));
        let mut progress = Vec::new();
        let outcome = execute_transfer(
            &plan,
            &["a.txt".into(), "b.txt".into()],
            &ProviderRegistry::new(),
            cancel,
            crate::transfer_queue::PauseGate::disabled(),
            |event| progress.push(event),
        )
        .await
        .unwrap();

        assert_eq!(outcome.completed, 2);
        assert_eq!(progress.last().unwrap().completed(), 2);
        assert!(dst.path().join("a.txt").exists());
        assert!(dst.path().join("b.txt").exists());
    }

    #[tokio::test]
    async fn native_executor_honors_pre_cancel() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("a.txt"), b"a").unwrap();

        let plan = TransferPlan {
            source: local(src.path().to_path_buf()),
            destination: local(dst.path().to_path_buf()),
            intent: TransferIntent::Move,
            method: TransferMethod::Native,
            archive_spec: None,
            s3_spec: None,
            webdav_spec: None,
        };
        let cancel = Arc::new(AtomicBool::new(true));
        let error = execute_transfer(
            &plan,
            &["a.txt".into()],
            &ProviderRegistry::new(),
            cancel,
            crate::transfer_queue::PauseGate::disabled(),
            |_| {},
        )
        .await
        .unwrap_err();

        assert!(matches!(
            error,
            TransferExecutionError::Cancelled { completed: 0 }
        ));
        assert!(src.path().join("a.txt").exists());
        assert!(!dst.path().join("a.txt").exists());
    }

    #[test]
    fn rsync_args_are_non_destructive_and_use_backup() {
        let plan = TransferPlan {
            source: local(PathBuf::from("/src")),
            destination: sftp("prod", "/dst"),
            intent: TransferIntent::Copy,
            method: TransferMethod::Rsync,
            archive_spec: None,
            s3_spec: None,
            webdav_spec: None,
        };
        let args = build_rsync_args(&plan, &["file.txt".into()]).unwrap();
        let rendered = args
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>();

        assert!(rendered.iter().any(|arg| arg.as_ref() == "--backup"));
        assert!(
            rendered
                .iter()
                .any(|arg| arg.starts_with("--suffix=.arx-bak-"))
        );
        assert!(!rendered.iter().any(|arg| arg.as_ref() == "--delete"));
        assert!(rendered.iter().any(|arg| arg.as_ref() == "prod:/dst/"));
    }

    #[test]
    fn rsync_progress_line_becomes_bytes_with_a_total() {
        assert_eq!(
            parse_rsync_progress(b"     32768000  50%   31.17MB/s    0:00:01  "),
            Some(TypedTransferProgress::Bytes {
                completed: 32_768_000,
                total: Some(65_536_000),
            })
        );
        assert_eq!(
            parse_rsync_progress(b"  400000B 100% 367232000B/s    0:00:00 (xfr#2, to-chk=0/2)"),
            Some(TypedTransferProgress::Bytes {
                completed: 400_000,
                total: Some(400_000),
            })
        );
        assert_eq!(
            parse_rsync_progress(b"  0   0%    0.00kB/s    0:00:00"),
            Some(TypedTransferProgress::Bytes {
                completed: 0,
                total: None,
            })
        );
        assert_eq!(parse_rsync_progress(b"sending incremental file list"), None);
    }

    #[test]
    fn rsync_failure_names_the_cause() {
        let denied = "rsync: [sender] send_files failed to open \"/a\": Permission denied (13)\nrsync error: some files/attrs were not transferred (code 23) at main.c(1338) [sender=3.2.7]\n";
        assert_eq!(
            rsync_failure(Some("Prod"), denied, Some(23)),
            "[sender] send_files failed to open \"/a\": Permission denied (13) (exit code 23)"
        );
        let missing = "bash: line 1: rsync: command not found\nrsync: connection unexpectedly closed (0 bytes received so far) [sender]\nrsync error: remote command not found (code 127) at io.c(232)\n";
        assert!(
            rsync_failure(Some("Prod"), missing, Some(127)).contains("rsync: command not found")
        );
        let key = "Host key verification failed.\r\nrsync: connection unexpectedly closed (0 bytes received so far) [sender]\nrsync error: unexplained error (code 255) at io.c(232)\n";
        assert!(rsync_failure(Some("Prod"), key, Some(12)).contains("log in to Prod"));
        assert_eq!(rsync_failure(None, "", Some(12)), "exit code 12");
        assert_eq!(rsync_failure(None, "", None), "rsync was killed");
    }

    #[tokio::test]
    async fn rsync_copies_the_selection_with_progress_and_reports_missing_files() {
        let dir = tempfile::tempdir().unwrap();
        let (src, dst) = (dir.path().join("src"), dir.path().join("dst"));
        fs::create_dir(&src).unwrap();
        fs::create_dir(&dst).unwrap();
        fs::write(src.join("a"), vec![1; 300_000]).unwrap();
        fs::write(src.join("b c"), vec![2; 100_000]).unwrap();
        let plan = TransferPlan {
            source: local(src),
            destination: local(dst.clone()),
            intent: TransferIntent::Copy,
            method: TransferMethod::Rsync,
            archive_spec: None,
            s3_spec: None,
            webdav_spec: None,
        };
        let run = async |names: &[String], seen: &mut Vec<TypedTransferProgress>| {
            execute_transfer(
                &plan,
                names,
                &ProviderRegistry::new(),
                Arc::new(AtomicBool::new(false)),
                crate::transfer_queue::PauseGate::disabled(),
                |progress| seen.push(progress),
            )
            .await
        };

        let mut seen = Vec::new();
        let outcome = run(&["a".into(), "b c".into()], &mut seen).await.unwrap();
        assert_eq!((outcome.completed, outcome.total), (2, 2));
        assert_eq!(fs::read(dst.join("b c")).unwrap().len(), 100_000);
        assert_eq!(
            seen.last(),
            Some(&TypedTransferProgress::Bytes {
                completed: 400_000,
                total: Some(400_000),
            })
        );

        let error = run(&["gone".into()], &mut seen).await.unwrap_err();
        assert!(
            error.to_string().contains("No such file or directory"),
            "{error}"
        );
    }

    #[test]
    fn byte_progress_saturates_instead_of_overflowing() {
        let progress = crate::jobs::Progress::Bytes {
            done: u64::MAX,
            total: Some(u64::MAX),
            rate: 1,
        };
        assert_eq!(progress.percent(), Some(100));
    }

    #[tokio::test]
    async fn remote_to_remote_rsync_is_rejected() {
        let plan = TransferPlan {
            source: sftp("a", "/src"),
            destination: sftp("b", "/dst"),
            intent: TransferIntent::Copy,
            method: TransferMethod::Rsync,
            archive_spec: None,
            s3_spec: None,
            webdav_spec: None,
        };
        let cancel = Arc::new(AtomicBool::new(false));

        assert!(matches!(
            execute_transfer(
                &plan,
                &["x".into()],
                &ProviderRegistry::new(),
                cancel,
                crate::transfer_queue::PauseGate::disabled(),
                |_| {}
            )
            .await,
            Err(TransferExecutionError::InvalidPlan { .. })
        ));
    }

    #[test]
    fn remote_root_is_not_the_login_directory() {
        let arg = |path, item| endpoint_arg(&sftp("h", path), item, false).unwrap();
        assert_eq!(arg("/", None), "h:/");
        assert_eq!(arg("/", Some("etc")), "h:/etc");
        assert_eq!(arg("/srv/", Some("a")), "h:/srv/a");
        assert_eq!(arg("", Some("a")), "h:a");
    }

    #[test]
    fn endpoint_arg_rejects_s3_location() {
        let loc = Location::S3 {
            target: "aws".into(),
            bucket: Some("bucket".into()),
            prefix: "prefix".into(),
        };
        let res = endpoint_arg(&loc, None, false);
        assert!(matches!(
            res,
            Err(TransferExecutionError::InvalidPlan {
                method: TransferMethod::Rsync,
                ..
            })
        ));
    }

    // ── S3-36/39: executor routing & fail-closed paths ──

    fn s3_plan(method: TransferMethod, s3_spec: Option<S3TransferSpec>) -> TransferPlan {
        TransferPlan {
            source: local(PathBuf::from("/src")),
            destination: local(PathBuf::from("/dst")),
            intent: TransferIntent::Copy,
            method,
            s3_spec,
            archive_spec: None,
            webdav_spec: None,
        }
    }

    fn s3_upload_spec(target: &str, bucket: &str) -> S3TransferSpec {
        S3TransferSpec::UploadOne {
            local_source: PathBuf::from("/nonexistent/arx/upload/source.txt"),
            destination: S3ObjectRef {
                target: target.into(),
                bucket: bucket.into(),
                key: "a.txt".into(),
            },
        }
    }

    fn s3_target_config(id: &str, bucket: &str) -> S3TargetConfig {
        S3TargetConfig {
            id: id.into(),
            name: id.into(),
            bucket: Some(bucket.into()),
            region: None,
            profile: None,
            endpoint_url: None,
            force_path_style: false,
        }
    }

    #[tokio::test]
    async fn s3_without_frozen_spec_is_invalid_plan() {
        let plan = s3_plan(TransferMethod::S3, None);
        let registry = ProviderRegistry::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let err = execute_transfer(
            &plan,
            &[],
            &registry,
            cancel,
            crate::transfer_queue::PauseGate::disabled(),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            TransferExecutionError::InvalidPlan {
                method: TransferMethod::S3,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn s3_unknown_target_is_invalid_plan() {
        let plan = s3_plan(TransferMethod::S3, Some(s3_upload_spec("ghost", "bk")));
        let registry = ProviderRegistry::new();
        let cancel = Arc::new(AtomicBool::new(false));
        let err = execute_transfer(
            &plan,
            &[],
            &registry,
            cancel,
            crate::transfer_queue::PauseGate::disabled(),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            TransferExecutionError::InvalidPlan {
                method: TransferMethod::S3,
                ..
            }
        ));
    }

    // Routing proof: a registered target resolves to the S3Provider and the S3
    // arm dispatches into upload_one, which fails locally (missing source) before
    // any AWS network work — proving the executor reached the core.
    #[tokio::test]
    async fn s3_upload_arm_dispatches_to_upload_core() {
        let registry = ProviderRegistry::new();
        registry.register_s3_targets(&[s3_target_config("tgt", "bk")]);
        let plan = s3_plan(TransferMethod::S3, Some(s3_upload_spec("tgt", "bk")));
        let cancel = Arc::new(AtomicBool::new(false));
        let err = execute_transfer(
            &plan,
            &[],
            &registry,
            cancel,
            crate::transfer_queue::PauseGate::disabled(),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(err, TransferExecutionError::Io { .. }));
    }

    // Routing proof for download: registered target resolves; the S3 arm
    // dispatches into download_one, which fails locally (nonexistent destination
    // parent) before any GetObject network work. The typed provider phase proves
    // no finalization occurred, so the local stage-create failure is retryable.
    #[tokio::test]
    async fn s3_download_arm_dispatches_to_download_core() {
        let registry = ProviderRegistry::new();
        registry.register_s3_targets(&[s3_target_config("tgt", "bk")]);
        let spec = S3TransferSpec::DownloadOne {
            source: S3ObjectRef {
                target: "tgt".into(),
                bucket: "bk".into(),
                key: "a.txt".into(),
            },
            local_destination: PathBuf::from("/nonexistent-arx-dst/a.txt"),
        };
        let plan = s3_plan(TransferMethod::S3, Some(spec));
        let cancel = Arc::new(AtomicBool::new(false));
        let err = execute_transfer(
            &plan,
            &[],
            &registry,
            cancel,
            crate::transfer_queue::PauseGate::disabled(),
            |_| {},
        )
        .await
        .unwrap_err();
        assert!(matches!(&err, TransferExecutionError::Io { .. }));
        assert_eq!(
            err.retry_disposition(),
            crate::transfer_queue::RetryDisposition::SafeToRetry
        );
    }
}
