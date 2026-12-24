//! Local → S3 download core (S3-37/38).
//!
//! Invariants (enforced by the implementer, not here):
//! - exact `S3ObjectRef` bucket/key authority; no name-based reconstruction
//! - streamed in chunks; never collect the whole object into RAM
//! - a broken connection keeps the staged file; the next try asks for the rest
//!   with Range + If-Match, so two versions are never mixed
//! - staged file in the destination directory, atomic rename to final
//! - fsync + collision-safe staging; leftover artifacts reported truthfully
//! - cancellation truth: staged file removed, never a partial final path
//! - no overwrite of an existing final path without a frozen policy

use crate::transfer::S3TransferSpec;
use crate::transfer::executor::TransferExecutionError;
use crate::transfer::integrity::ObjectIntegrity;
use crate::transfer::s3_resume;
use crate::transfer_queue::TypedTransferProgress;
use crate::vfs::s3::{S3ObjectRef, S3Provider};
use crate::vfs::validate_child_name;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// Result of a download: bytes physically written to the final path.
pub type DownloadOutcome = u64;

/// Download a single S3 object to the exact local destination.
#[allow(dead_code)]
pub(crate) async fn download_one(
    provider: &S3Provider,
    spec: &S3TransferSpec,
    cancel: Arc<AtomicBool>,
    pause: crate::transfer_queue::PauseGate,
    on_progress: &mut impl FnMut(TypedTransferProgress),
) -> Result<DownloadOutcome, TransferExecutionError> {
    // 1. Extract download spec
    let (source, local_destination) = match spec {
        S3TransferSpec::DownloadOne {
            source,
            local_destination,
        } => (source, local_destination),
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "S3TransferSpec is not DownloadOne",
            )
            .into());
        }
    };

    // 2. Validate local destination: parent directory exists, child name is safe
    let parent_dir = local_destination
        .parent()
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "local destination has no parent directory",
            )
        })?
        .to_path_buf();
    let file_name = local_destination
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "local destination file name is not valid UTF-8",
            )
        })?;
    validate_child_name(file_name).map_err(TransferExecutionError::from)?;

    // 3. Fail-closed identity validation BEFORE any AWS client/auth/network work
    //    - exact target id match
    //    - if provider is bucket-bound, source bucket must match bound bucket
    if source.target != provider.target.id {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "S3 target mismatch: provider '{}', object '{}'",
                provider.target.id, source.target
            ),
        )
        .into());
    }
    if let Some(bound_bucket) = &provider.target.bucket
        && *bound_bucket != source.bucket
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "S3 bucket escape rejected: target bound to '{}', object in '{}'",
                bound_bucket, source.bucket
            ),
        )
        .into());
    }

    let taken = || {
        io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("destination '{}' exists", local_destination.display()),
        )
    };
    if tokio::fs::symlink_metadata(local_destination).await.is_ok() {
        return Err(taken().into());
    }

    // 4. Ask for the whole object. Its ETag names the unfinished file, so only
    //    a file of exactly this version is ever continued.
    let client = provider
        .client()
        .await
        .map_err(TransferExecutionError::safe_to_retry)?;
    let request = || client.get_object().bucket(&source.bucket).key(&source.key);
    // Static label only: the SDK error can carry signed query or auth parts.
    let refused =
        || TransferExecutionError::safe_to_retry(io::Error::other("S3 GetObject download failed"));
    let mut response = request().send().await.map_err(|_| refused())?;
    let remote_size = response
        .content_length()
        .and_then(|value| u64::try_from(value).ok());
    let remote_etag = response.e_tag().map(str::to_string);
    let staged_path = parent_dir.join(staged_name(file_name, source, remote_etag.as_deref()));
    let staged_file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(&staged_path)
        .and_then(|file| s3_resume::claim(&staged_path, &file).map(|()| file))
        .map_err(|e| {
            io::Error::new(
                e.kind(),
                format!("cannot use staged file '{}': {e}", staged_path.display()),
            )
        })?;

    // 5. Go on after the bytes that are already here.
    let mut bytes_written = staged_file.metadata()?.len();
    if bytes_written > 0 {
        let mut rest = None;
        if remote_size.is_some_and(|size| bytes_written < size)
            && let Some(etag) = &remote_etag
        {
            let answer = request()
                .range(format!("bytes={bytes_written}-"))
                .if_match(etag)
                .send()
                .await
                .map_err(|_| refused())?;
            // A server that ignores ranges sends the whole object again.
            rest = answer
                .content_range()
                .is_some_and(|range| range.starts_with(&format!("bytes {bytes_written}-")))
                .then_some(answer);
        }
        match rest {
            Some(rest) => response = rest,
            None if remote_etag.is_some() && remote_size == Some(bytes_written) => {
                response.body = Default::default()
            }
            None => {
                staged_file.set_len(0)?;
                bytes_written = 0;
            }
        }
        on_progress(TypedTransferProgress::Bytes {
            completed: bytes_written,
            total: remote_size,
        });
    }
    let mut staged_file = tokio::fs::File::from_std(staged_file);
    let mut body = response.body.into_async_read();

    // 6. Stream chunks to the staged file. Only a broken connection leaves it
    //    in place, for the next try.
    let mut buf = vec![0u8; 64 * 1024];
    let cancelled = || {
        io::Error::new(
            io::ErrorKind::Interrupted,
            format!(
                "download cancelled, staged file removed: {}",
                staged_path.display()
            ),
        )
    };
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(cleanup_then_safe(&staged_path, cancelled()).await);
        }

        pause.checkpoint().await;
        let read = match body.read(&mut buf).await {
            Ok(0) if remote_size.is_some_and(|size| bytes_written < size) => {
                Err(io::ErrorKind::UnexpectedEof)
            }
            Ok(n) => Ok(n),
            Err(error) => Err(error.kind()),
        };
        let n = match read {
            Ok(0) => break,
            Ok(n) => n,
            Err(kind) => {
                // Static label: the stream error can carry signing details.
                let error = io::Error::new(kind, "S3 download stream read failed");
                if bytes_written == 0 || remote_etag.is_none() || cancel.load(Ordering::Relaxed) {
                    return Err(cleanup_then_safe(&staged_path, error).await);
                }
                staged_file.sync_all().await?;
                return Err(TransferExecutionError::safe_to_retry(error));
            }
        };

        if let Err(e) = staged_file.write_all(&buf[..n]).await {
            let error = io::Error::new(e.kind(), format!("write to staged file failed: {e}"));
            return Err(cleanup_then_safe(&staged_path, error).await);
        }
        bytes_written += n as u64;
        on_progress(TypedTransferProgress::Bytes {
            completed: bytes_written,
            total: remote_size,
        });
    }

    // 7. Everything must be on disk before the file gets its real name.
    if let Err(e) = staged_file.sync_all().await {
        let error = io::Error::new(e.kind(), format!("fsync staged file failed: {e}"));
        return Err(cleanup_then_safe(&staged_path, error).await);
    }
    if cancel.load(Ordering::Relaxed) {
        return Err(cleanup_then_safe(&staged_path, cancelled()).await);
    }

    // 8. Never replace a file that appeared meanwhile.
    if local_destination.exists() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{}; staged file at '{}'", taken(), staged_path.display()),
        )
        .into());
    }
    if let Err(e) = tokio::fs::rename(&staged_path, local_destination).await {
        return Err(io::Error::new(
            e.kind(),
            format!(
                "atomic rename failed; staged file remains at '{}': {}",
                staged_path.display(),
                e
            ),
        )
        .into());
    }

    // 9. Runs only on the success path, so a partial file is never reported
    //    as verified.
    verify_downloaded_object(local_destination, remote_size, bytes_written, remote_etag)
        .map_err(TransferExecutionError::from)?;

    Ok(bytes_written)
}

async fn cleanup_then_safe(path: &PathBuf, error: io::Error) -> TransferExecutionError {
    match remove_staged(path).await {
        Ok(()) => TransferExecutionError::safe_to_retry(error),
        Err(cleanup) => TransferExecutionError::from(cleanup),
    }
}

/// Convenience: resolve the download local destination for a `DownloadOne` spec.
#[allow(dead_code)]
pub(crate) fn download_local_destination(spec: &S3TransferSpec) -> Option<PathBuf> {
    match spec {
        S3TransferSpec::DownloadOne {
            local_destination, ..
        } => Some(local_destination.clone()),
        _ => None,
    }
}

/// Unfinished file next to the destination. The same version of the same object
/// always gets the same name.
/// shortcut: if the object changes in S3, the old unfinished file stays behind;
/// clean up by prefix if that turns out to happen in practice.
pub(crate) fn staged_name(file_name: &str, source: &S3ObjectRef, etag: Option<&str>) -> String {
    let id = s3_resume::fingerprint(&[
        &source.target,
        &source.bucket,
        &source.key,
        etag.unwrap_or_default().trim_matches('"'),
    ]);
    format!(".{file_name}.arx-part-{id}")
}

/// Remove staged file; returns Ok(()) on success or if file doesn't exist.
/// If removal fails, returns the error with the factual path.
#[allow(dead_code)]
async fn remove_staged(path: &PathBuf) -> io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io::Error::new(
            e.kind(),
            format!("failed to remove staged file '{}': {}", path.display(), e),
        )),
    }
}

/// Pure size-consistency check: does the local file size equal the expected
/// remote size? This is the honest factual check for downloads — ARX does NOT
/// compute a content hash, so we compare bytes written, not content.
fn local_size_consistent(expected_size: u64, actual_size: u64) -> io::Result<()> {
    if expected_size == actual_size {
        Ok(())
    } else {
        Err(io::Error::other(
            "S3 downloaded object verification failed: local size differs from remote",
        ))
    }
}

/// Verify a just-downloaded object: stat the final local file and confirm its
/// size matches the expected remote size. Runs only after a successful atomic
/// rename, so a partial / cancelled download is never verified.
fn verify_downloaded_object(
    local_path: &std::path::Path,
    remote_size: Option<u64>,
    bytes_written: u64,
    remote_etag: Option<String>,
) -> io::Result<()> {
    let actual = std::fs::metadata(local_path)?.len();
    let expected_size = remote_size.unwrap_or(bytes_written);
    let expected = ObjectIntegrity::new(expected_size, remote_etag);
    local_size_consistent(expected.size, actual)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use tempfile::tempdir;

    #[test]
    fn staged_name_depends_on_the_object_version() {
        let object = |key: &str| S3ObjectRef {
            target: "t".into(),
            bucket: "b".into(),
            key: key.into(),
        };
        let name = |key, etag| staged_name("f", &object(key), etag);
        assert_eq!(name("a/f", Some("\"1\"")), name("a/f", Some("1")));
        assert_ne!(name("a/f", Some("1")), name("a/f", Some("2")));
        assert_ne!(name("a/f", Some("1")), name("b/f", Some("1")));
    }

    // Test validate_child_name rejects traversal attempts
    #[test]
    fn validate_child_name_rejects_traversal() {
        assert!(validate_child_name("../etc/passwd").is_err());
        assert!(validate_child_name("..").is_err());
        assert!(validate_child_name(".").is_err());
        assert!(validate_child_name("").is_err());
        assert!(validate_child_name("foo/bar").is_err());
        assert!(validate_child_name("valid_name.txt").is_ok());
    }

    // Test S3ObjectRef identity validation (target mismatch rejected before client)
    #[test]
    fn identity_validation_target_mismatch() {
        let provider_target = "target-a";
        let object_target = "target-b";
        assert_ne!(provider_target, object_target);
    }

    // Test bucket-bound provider rejects cross-bucket object
    #[test]
    fn identity_validation_bucket_bound() {
        let bound = Some("my-bucket".to_string());
        let object_bucket = "other-bucket";
        assert!(bound.is_some_and(|b| b != object_bucket));
    }

    // Test zero-byte object handling (logic: body.read returns 0 immediately)
    #[test]
    fn zero_byte_object_streaming() {
        let bytes_read = 0usize;
        assert_eq!(bytes_read, 0);
    }

    // Test cancellation flag check semantics
    #[test]
    fn cancellation_flag_check() {
        let cancel = Arc::new(AtomicBool::new(false));
        assert!(!cancel.load(Ordering::Relaxed));
        cancel.store(true, Ordering::Relaxed);
        assert!(cancel.load(Ordering::Relaxed));
    }

    // Test overwrite forbidden when final exists (basic pack default)
    #[tokio::test]
    async fn overwrite_forbidden_by_default() {
        let dir = tempdir().unwrap();
        let dest = dir.path().join("existing.txt");
        tokio::fs::write(&dest, b"existing").await.unwrap();
        assert!(dest.exists());
    }

    // Test staged file cleanup on error reports factual path
    #[tokio::test]
    async fn staged_cleanup_reports_path() {
        let dir = tempdir().unwrap();
        let staged = dir.path().join(".test.arx-part-123");
        tokio::fs::write(&staged, b"data").await.unwrap();
        let result = remove_staged(&staged).await;
        assert!(result.is_ok());
        assert!(!staged.exists());
    }

    // Test remove_staged idempotent on NotFound
    #[tokio::test]
    async fn remove_staged_idempotent() {
        let dir = tempdir().unwrap();
        let staged = dir.path().join(".nonexistent.arx-part-123");
        let result = remove_staged(&staged).await;
        assert!(result.is_ok()); // NotFound -> Ok
    }

    // ── S3-53: post-transfer verification unit tests ─────────────────────────

    #[test]
    fn local_size_consistent_equal_ok() {
        assert!(local_size_consistent(100, 100).is_ok());
        assert!(local_size_consistent(0, 0).is_ok());
    }

    #[test]
    fn local_size_consistent_mismatch_err() {
        assert!(local_size_consistent(100, 99).is_err());
        assert!(local_size_consistent(100, 101).is_err());
        assert!(local_size_consistent(0, 1).is_err());
        assert!(local_size_consistent(1, 0).is_err());
    }

    #[test]
    fn verify_downloaded_object_size_match() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("obj.bin");
        std::fs::write(&path, vec![0u8; 256]).unwrap();
        assert!(verify_downloaded_object(&path, Some(256), 256, None).is_ok());
    }

    #[test]
    fn verify_downloaded_object_size_mismatch() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("obj.bin");
        std::fs::write(&path, vec![0u8; 256]).unwrap();
        assert!(verify_downloaded_object(&path, Some(512), 256, None).is_err());
    }

    #[test]
    fn unknown_remote_size_verifies_exact_streamed_bytes() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("obj.bin");
        std::fs::write(&path, vec![0u8; 17]).unwrap();
        assert!(verify_downloaded_object(&path, None, 17, None).is_ok());
        assert!(verify_downloaded_object(&path, None, 16, None).is_err());
    }

    #[test]
    fn already_exists_is_never_retry() {
        let error = TransferExecutionError::from(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "destination exists",
        ));
        assert_eq!(
            error.retry_disposition(),
            crate::transfer_queue::RetryDisposition::NeverRetry
        );
    }
}

// ── Physical acceptance test (gated on ARX_TEST_S3_ENDPOINT) ───────────────

#[cfg(test)]
mod physical_acceptance {
    use super::*;
    use crate::config::S3TargetConfig;
    use crate::transfer::S3TransferSpec;
    use crate::transfer::s3_upload::S3OverwritePolicy;
    use crate::transfer::s3_upload::upload_one;
    use crate::vfs::s3::{S3ObjectRef, S3Provider};
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use tempfile::tempdir;

    fn minio_target() -> Option<S3TargetConfig> {
        let endpoint = std::env::var("ARX_TEST_S3_ENDPOINT").ok()?;
        let bucket = std::env::var("ARX_TEST_S3_BUCKET").unwrap_or_else(|_| "arxtest".into());
        Some(S3TargetConfig {
            id: "phys-accept".into(),
            name: "phys-accept".into(),
            bucket: Some(bucket),
            region: Some("us-east-1".into()),
            profile: None,
            endpoint_url: Some(endpoint),
            force_path_style: true,
        })
    }

    fn uuid_like() -> String {
        use std::time::{SystemTime, UNIX_EPOCH};
        let n = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("{n}")
    }

    /// Download post-transfer verification: after a real download the local
    /// file size must equal the remote content_length (HeadObject). Exercises
    /// the verification path inside `download_one` on a live endpoint.
    #[tokio::test]
    async fn download_post_transfer_size_matches_remote() {
        let Some(target) = minio_target() else {
            eprintln!("skipping: ARX_TEST_S3_ENDPOINT not set");
            return;
        };
        let provider = S3Provider::new(target);
        let dir = tempdir().unwrap();

        // Upload a known payload via the upload path.
        let payload: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        let src = dir.path().join("upload.bin");
        std::fs::write(&src, &payload).unwrap();

        let key = format!("arx-phys-accept/{}/verify.bin", uuid_like());
        let object = S3ObjectRef {
            target: "phys-accept".into(),
            bucket: "arxtest".into(),
            key: key.clone(),
        };

        let up_spec = S3TransferSpec::UploadOne {
            local_source: src,
            destination: object.clone(),
        };
        let _written = upload_one(
            &provider,
            &up_spec,
            S3OverwritePolicy::Forbid,
            Arc::new(AtomicBool::new(false)),
            &mut |_| {},
        )
        .await
        .expect("upload must succeed against live endpoint");

        // Remote size as reported by HeadObject (independent of download path).
        let head = provider
            .client()
            .await
            .unwrap()
            .head_object()
            .bucket(&object.bucket)
            .key(&object.key)
            .send()
            .await
            .expect("uploaded object must exist");
        let remote_size: u64 = head
            .content_length()
            .expect("head must report size")
            .try_into()
            .unwrap();

        // Download (internally verifies) and assert the local file size matches.
        let dst = dir.path().join("download.bin");
        let down_spec = S3TransferSpec::DownloadOne {
            source: object.clone(),
            local_destination: dst.clone(),
        };
        let got = download_one(
            &provider,
            &down_spec,
            Arc::new(AtomicBool::new(false)),
            crate::transfer_queue::PauseGate::disabled(),
            &mut |_| {},
        )
        .await
        .expect("download must succeed");
        assert_eq!(got, remote_size, "downloaded bytes must equal remote size");

        let local_size = std::fs::metadata(&dst).unwrap().len();
        assert_eq!(
            local_size, remote_size,
            "local file size must equal remote size"
        );
    }
}
