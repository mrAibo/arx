//! Whole-folder Local <-> S3 copy.
//!
//! Both directions refuse an existing destination and leave nothing half done:
//! a download is staged next to its destination and renamed when complete, an
//! upload that fails or is cancelled deletes the objects it created.

use crate::transfer::S3TransferSpec;
use crate::transfer::executor::{TransferExecutionError, classify_upload_error};
use crate::transfer::{s3_download, s3_upload};
use crate::transfer_queue::{
    MAX_TOTAL_TRANSFER_ATTEMPTS, PauseGate, RetryDisposition, TypedTransferProgress,
};
use crate::transfer_retry::retry_backoff;
use crate::vfs::local::LocalFs;
use crate::vfs::s3::{S3ObjectInfo, S3ObjectRef, S3PrefixRef, S3Provider};
use crate::vfs::validate_child_name;
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn check_cancelled(cancel: &AtomicBool) -> Result<(), TransferExecutionError> {
    if cancel.load(Ordering::Acquire) {
        return Err(TransferExecutionError::Cancelled { completed: 0 });
    }
    Ok(())
}

/// Reject a wrong server or bucket before any network request.
fn check_identity(provider: &S3Provider, folder: &S3PrefixRef) -> io::Result<()> {
    s3_upload::validate_upload_identity(
        &provider.target.id,
        &provider.target.bucket,
        &object_in(folder, ""),
    )
}

fn object_in(folder: &S3PrefixRef, relative: &str) -> S3ObjectRef {
    S3ObjectRef {
        target: folder.target.clone(),
        bucket: folder.bucket.clone(),
        key: format!("{}{relative}", folder.prefix),
    }
}

/// Name the file an error belongs to, keeping its kind and retry class.
fn in_file(relative: &str, error: TransferExecutionError) -> TransferExecutionError {
    match error {
        TransferExecutionError::Io {
            source,
            disposition,
        } => TransferExecutionError::Io {
            source: io::Error::new(source.kind(), format!("{relative}: {source}")),
            disposition,
        },
        other => other,
    }
}

/// What a listing of S3 keys becomes on disk.
#[derive(Debug, Default, PartialEq)]
struct DownloadTree {
    /// Relative folders, parents before children.
    folders: BTreeSet<String>,
    /// Relative path and size; the key is the folder prefix plus the path.
    files: Vec<(String, u64)>,
}

/// S3 keys are free text. Anything that is not a plain relative path, or that
/// needs one name to be both a file and a folder, fails before a byte is read.
fn plan_download(prefix: &str, objects: &[S3ObjectInfo]) -> io::Result<DownloadTree> {
    let mut tree = DownloadTree::default();
    for S3ObjectInfo { key, size, .. } in objects {
        let bad = || invalid(format!("S3 object {key:?} cannot be a local file"));
        let relative = key.strip_prefix(prefix).ok_or_else(bad)?;
        // A zero-byte key ending in `/` only marks a folder.
        let folder = match relative.strip_suffix('/') {
            _ if relative.is_empty() && *size == 0 => continue,
            Some(folder) if *size == 0 => Some(folder),
            _ => None,
        };
        let path = folder.unwrap_or(relative);
        for part in path.split('/') {
            validate_child_name(part).map_err(|_| bad())?;
        }
        for (end, _) in path.match_indices('/') {
            tree.folders.insert(path[..end].to_string());
        }
        match folder {
            Some(folder) => {
                tree.folders.insert(folder.to_string());
            }
            None => tree.files.push((relative.to_string(), *size)),
        }
    }
    match tree.files.iter().find(|(f, _)| tree.folders.contains(f)) {
        Some((name, _)) => Err(invalid(format!(
            "{name:?} is both a file and a folder in S3; a local disk cannot hold both"
        ))),
        None => Ok(tree),
    }
}

/// Download every object below `source` into the new folder `destination`.
/// Returns the number of files.
pub(crate) async fn download_tree(
    provider: &S3Provider,
    source: &S3PrefixRef,
    destination: &Path,
    cancel: Arc<AtomicBool>,
    pause: PauseGate,
    on_progress: &mut impl FnMut(TypedTransferProgress),
) -> Result<usize, TransferExecutionError> {
    check_identity(provider, source)?;
    let (Some(parent), Some(name)) = (
        destination.parent(),
        destination.file_name().and_then(|name| name.to_str()),
    ) else {
        return Err(invalid("local destination has no usable name".into()).into());
    };
    let name = [name.to_string()];
    LocalFs::ensure_absent(parent, &name)?;

    let keys = provider
        .list_keys(source, usize::MAX, &cancel)
        .await
        .map_err(TransferExecutionError::safe_to_retry)?;
    check_cancelled(&cancel)?;
    if keys.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "S3 folder no longer exists").into());
    }
    let tree = plan_download(&source.prefix, &keys)?;
    let total: u64 = tree.files.iter().map(|(_, size)| size).sum();

    // Removed on drop, so every early return below cleans up.
    let stage = tempfile::Builder::new()
        .prefix(".arx-copy-")
        .tempdir_in(parent)?;
    let root = stage.path().join("item");
    std::fs::create_dir(&root)?;
    for folder in &tree.folders {
        std::fs::create_dir(root.join(folder))?;
    }

    let mut done = 0u64;
    for (relative, _) in &tree.files {
        let spec = S3TransferSpec::DownloadOne {
            source: object_in(source, relative),
            local_destination: root.join(relative),
        };
        let mut attempt = 1;
        let bytes = loop {
            pause.checkpoint().await;
            check_cancelled(&cancel)?;
            let result = s3_download::download_one(
                provider,
                &spec,
                cancel.clone(),
                pause.clone(),
                &mut |event| {
                    on_progress(TypedTransferProgress::Bytes {
                        completed: done + event.completed(),
                        total: Some(total),
                    })
                },
            )
            .await;
            check_cancelled(&cancel)?;
            match result {
                Ok(bytes) => break bytes,
                Err(error) => {
                    attempt += 1;
                    // Retry the one file here; restarting the whole folder
                    // would download everything again.
                    let delay = (error.retry_disposition() == RetryDisposition::SafeToRetry)
                        .then(|| retry_backoff(attempt, MAX_TOTAL_TRANSFER_ATTEMPTS))
                        .flatten();
                    let Some(delay) = delay else {
                        return Err(
                            in_file(relative, error).with_disposition(RetryDisposition::NeverRetry)
                        );
                    };
                    tokio::time::sleep(delay).await;
                }
            }
        };
        done += bytes;
    }

    LocalFs::ensure_absent(parent, &name)?;
    std::fs::rename(&root, destination)?;
    Ok(tree.files.len())
}

/// Relative S3 path, local path and size of every file, plus empty folders.
#[derive(Debug, Default, PartialEq)]
struct UploadTree {
    files: Vec<(String, PathBuf, u64)>,
    empty_folders: Vec<String>,
}

/// S3 has no links, pipes or devices: refuse them up front instead of
/// uploading a folder with parts missing.
fn plan_upload(root: &Path) -> io::Result<UploadTree> {
    if !std::fs::symlink_metadata(root)?.is_dir() {
        return Err(invalid(format!("{} is not a folder", root.display())));
    }
    let mut tree = UploadTree::default();
    let mut pending = vec![(String::new(), root.to_path_buf())];
    while let Some((folder, path)) = pending.pop() {
        let mut empty = true;
        for entry in std::fs::read_dir(&path)? {
            let entry = entry?;
            empty = false;
            let name = entry.file_name().into_string().map_err(|_| {
                invalid(format!(
                    "name is not valid UTF-8: {}",
                    entry.path().display()
                ))
            })?;
            let relative = format!("{folder}{name}");
            let meta = entry.metadata()?; // does not follow a link
            if meta.is_dir() {
                pending.push((format!("{relative}/"), entry.path()));
            } else if meta.is_file() {
                tree.files.push((relative, entry.path(), meta.len()));
            } else {
                return Err(invalid(format!(
                    "S3 cannot store links or special files: {}",
                    entry.path().display()
                )));
            }
        }
        if empty {
            tree.empty_folders.push(folder);
        }
    }
    tree.files.sort();
    Ok(tree)
}

/// Upload the folder `source` as the new S3 folder `destination`.
/// Returns the number of files.
pub(crate) async fn upload_tree(
    provider: &S3Provider,
    source: &Path,
    destination: &S3PrefixRef,
    cancel: Arc<AtomicBool>,
    pause: PauseGate,
    on_progress: &mut impl FnMut(TypedTransferProgress),
) -> Result<usize, TransferExecutionError> {
    check_identity(provider, destination)?;
    let root = source.to_path_buf();
    let tree = tokio::task::spawn_blocking(move || plan_upload(&root))
        .await
        .map_err(|error| TransferExecutionError::Worker(error.to_string()))??;
    pause.checkpoint().await;
    check_cancelled(&cancel)?;
    if !provider
        .list_keys(destination, 1, &cancel)
        .await?
        .is_empty()
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("S3 folder {:?} already exists", destination.prefix),
        )
        .into());
    }

    let mut created = Vec::new();
    let result = upload_all(
        provider,
        &tree,
        destination,
        &cancel,
        &pause,
        &mut created,
        on_progress,
    )
    .await;
    let Err(error) = result else {
        return Ok(tree.files.len());
    };

    // Delete only what this job created, then look at what is really left: a
    // failed request may still have stored its object.
    let count = created.len();
    for object in &created {
        if provider.delete_object_exact(object).await.is_err() {
            break;
        }
    }
    let never = AtomicBool::new(false);
    match provider.list_keys(destination, 1, &never).await {
        Ok(left) if left.is_empty() => Err(error),
        _ => Err(TransferExecutionError::Io {
            source: io::Error::other(format!(
                "{error}; cleanup is incomplete, up to {} object(s) may remain in S3 folder {:?}",
                count + 1,
                destination.prefix
            )),
            disposition: RetryDisposition::RecoveryRequired,
        }),
    }
}

async fn upload_all(
    provider: &S3Provider,
    tree: &UploadTree,
    destination: &S3PrefixRef,
    cancel: &Arc<AtomicBool>,
    pause: &PauseGate,
    created: &mut Vec<S3ObjectRef>,
    on_progress: &mut impl FnMut(TypedTransferProgress),
) -> Result<(), TransferExecutionError> {
    for folder in &tree.empty_folders {
        pause.checkpoint().await;
        check_cancelled(cancel)?;
        let marker = object_in(destination, folder);
        let path = marker.key.trim_end_matches('/');
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        provider
            .create_prefix_marker(&marker.bucket, parent, name)
            .await?;
        created.push(marker);
    }

    let total: u64 = tree.files.iter().map(|(_, _, size)| size).sum();
    let mut done = 0u64;
    for (relative, path, size) in &tree.files {
        pause.checkpoint().await;
        check_cancelled(cancel)?;
        let object = object_in(destination, relative);
        let spec = S3TransferSpec::UploadOne {
            local_source: path.clone(),
            destination: object.clone(),
        };
        let result = s3_upload::upload_one(
            provider,
            &spec,
            s3_upload::S3OverwritePolicy::Forbid,
            cancel.clone(),
            &mut |event| {
                // Large files report equal-sized parts, not bytes.
                let parts = event.total().unwrap_or(1).max(1);
                let bytes = u128::from(*size) * u128::from(event.completed()) / u128::from(parts);
                on_progress(TypedTransferProgress::Bytes {
                    completed: done + bytes as u64,
                    total: Some(total),
                });
            },
        )
        .await
        .map_err(classify_upload_error);
        match result {
            Ok(_) => created.push(object),
            Err(error) => {
                if error.retry_disposition() != RetryDisposition::RecoveryRequired {
                    check_cancelled(cancel)?;
                }
                return Err(in_file(relative, error));
            }
        }
        done += size;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(keys: &[(&str, u64)]) -> io::Result<DownloadTree> {
        let keys: Vec<_> = keys
            .iter()
            .map(|(key, size)| S3ObjectInfo {
                key: key.to_string(),
                size: *size,
                etag: None,
            })
            .collect();
        plan_download("p/dir/", &keys)
    }

    #[test]
    fn keys_become_files_and_folders() {
        let tree = plan(&[
            ("p/dir/", 0),
            ("p/dir/a.txt", 3),
            ("p/dir/empty/", 0),
            ("p/dir/x/y/b", 4),
        ])
        .unwrap();
        assert_eq!(tree.files, [("a.txt".into(), 3), ("x/y/b".into(), 4)]);
        assert_eq!(
            tree.folders.into_iter().collect::<Vec<_>>(),
            ["empty", "x", "x/y"]
        );
    }

    #[test]
    fn keys_that_are_not_safe_paths_are_refused() {
        for key in [
            "p/dir/../../etc/passwd",
            "p/dir//absolute",
            "p/dir/a//b",
            "p/dir/./a",
            "p/dir/..",
            "p/dir/../",
            "other/a",
        ] {
            assert!(plan(&[(key, 1)]).is_err(), "{key}");
            assert!(plan(&[(key, 0)]).is_err(), "{key}");
        }
        assert!(plan(&[("p/dir/has-data/", 5)]).is_err());
        assert!(plan(&[("p/dir/a", 1), ("p/dir/a/b", 1)]).is_err());
    }

    #[test]
    fn upload_lists_files_and_empty_folders_and_refuses_links() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("x/empty")).unwrap();
        std::fs::write(root.join("x/b"), "22").unwrap();
        std::fs::write(root.join("a"), "1").unwrap();
        let tree = plan_upload(root).unwrap();
        assert_eq!(
            tree.files,
            [
                ("a".into(), root.join("a"), 1),
                ("x/b".into(), root.join("x/b"), 2)
            ]
        );
        assert_eq!(tree.empty_folders, ["x/empty/"]);

        std::os::unix::fs::symlink("a", root.join("link")).unwrap();
        assert!(plan_upload(root).is_err());
        assert!(plan_upload(&root.join("link")).is_err());
    }
}
