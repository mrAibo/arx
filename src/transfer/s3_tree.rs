//! Whole-folder Local <-> S3 copy.
//!
//! Both directions refuse an existing destination. A cancelled copy leaves
//! nothing behind. A failed one keeps what is complete, and the same copy
//! started again goes on from there: a download is staged next to its
//! destination and renamed when complete, an upload has a [`ResumeLog`].

use crate::transfer::S3TransferSpec;
use crate::transfer::executor::{TransferExecutionError, classify_upload_error};
use crate::transfer::s3_resume::{self, ResumeLog, stamp};
use crate::transfer::s3_upload::{CONTINUE_HINT, locked};
use crate::transfer::{s3_download, s3_upload};
use crate::transfer_queue::{
    MAX_TOTAL_TRANSFER_ATTEMPTS, PauseGate, RetryDisposition, TypedTransferProgress,
};
use crate::transfer_retry::retry_backoff;
use crate::vfs::local::LocalFs;
use crate::vfs::s3::{S3ObjectInfo, S3ObjectRef, S3PrefixRef, S3Provider};
use crate::vfs::validate_child_name;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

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

/// Run `work` for every index, four at a time. After a failure the files that
/// are already running still finish, so their work is not lost.
async fn for_each_file<W: Future<Output = Result<(), TransferExecutionError>>>(
    count: usize,
    cancel: &AtomicBool,
    pause: &PauseGate,
    work: impl Fn(usize) -> W,
) -> Result<(), TransferExecutionError> {
    let (next, failed) = (AtomicUsize::new(0), AtomicBool::new(false));
    let worker = async || {
        while !failed.load(Ordering::Acquire) {
            pause.checkpoint().await;
            let index = next.fetch_add(1, Ordering::Relaxed);
            if index >= count {
                break;
            }
            let mut result = check_cancelled(cancel);
            if result.is_ok() {
                // Boxed: four large futures side by side would fill the stack.
                result = Box::pin(work(index)).await;
            }
            if result.is_err() {
                failed.store(true, Ordering::Release);
                return result;
            }
        }
        Ok(())
    };
    let (a, b, c, d) = tokio::join!(worker(), worker(), worker(), worker());
    a.and(b).and(c).and(d)?;
    // Cancelled while the last files were running: still nothing is kept.
    check_cancelled(cancel)
}

/// One byte count for files that are copied side by side.
struct FolderProgress<'a, F> {
    total: u64,
    state: Mutex<(Vec<u64>, &'a mut F)>,
}

impl<'a, F: FnMut(TypedTransferProgress)> FolderProgress<'a, F> {
    fn new(files: usize, total: u64, report: &'a mut F) -> Self {
        Self {
            total,
            state: Mutex::new((vec![0; files], report)),
        }
    }

    /// A file that starts again never moves the bar back.
    fn set(&self, file: usize, bytes: u64) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let (files, report) = &mut *state;
        files[file] = files[file].max(bytes);
        report(TypedTransferProgress::Bytes {
            completed: files.iter().sum(),
            total: Some(self.total),
        });
    }

    fn any(&self) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.0.iter().any(|bytes| *bytes > 0)
    }
}

/// The error of a copy that can go on later.
fn unfinished(error: TransferExecutionError, done: usize, of: usize) -> TransferExecutionError {
    let disposition = match error.retry_disposition() {
        RetryDisposition::RecoveryRequired => RetryDisposition::RecoveryRequired,
        _ => RetryDisposition::NeverRetry,
    };
    TransferExecutionError::Io {
        source: io::Error::other(format!(
            "{error}; {done} of {of} files are complete, {CONTINUE_HINT}"
        )),
        disposition,
    }
}

/// What a listing of S3 keys becomes on disk.
#[derive(Debug, Default, PartialEq)]
struct DownloadTree {
    /// Relative folders, parents before children.
    folders: BTreeSet<String>,
    /// Relative path, size and ETag; the key is the folder prefix plus the path.
    files: Vec<(String, u64, Option<String>)>,
}

/// S3 keys are free text. Anything that is not a plain relative path, or that
/// needs one name to be both a file and a folder, fails before a byte is read.
fn plan_download(prefix: &str, objects: &[S3ObjectInfo]) -> io::Result<DownloadTree> {
    let mut tree = DownloadTree::default();
    for S3ObjectInfo { key, size, etag } in objects {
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
            None => tree.files.push((relative.to_string(), *size, etag.clone())),
        }
    }
    match tree.files.iter().find(|(f, ..)| tree.folders.contains(f)) {
        Some((name, ..)) => Err(invalid(format!(
            "{name:?} is both a file and a folder in S3; a local disk cannot hold both"
        ))),
        None => Ok(tree),
    }
}

/// The hidden folder a download is collected in.
struct Stage {
    dir: PathBuf,
    /// The future destination folder.
    item: PathBuf,
    /// Which files in `item` are complete.
    log: Mutex<ResumeLog>,
}

impl Stage {
    fn open(parent: &Path, source: &S3PrefixRef, name: &str) -> io::Result<Self> {
        let id = s3_resume::fingerprint(&[&source.target, &source.bucket, &source.prefix, name]);
        let dir = parent.join(format!(".arx-copy-{id}"));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)?;
        // The lock on the log is the one that lasts.
        s3_resume::claim(&dir, &std::fs::File::open(&dir)?)?;
        let item = dir.join("item");
        std::fs::DirBuilder::new().recursive(true).create(&item)?;
        Ok(Self {
            log: Mutex::new(ResumeLog::open_in(&dir, "log")?),
            dir,
            item,
        })
    }

    /// Bring what an earlier try left in line with today's listing. Returns
    /// the files that are complete.
    fn prepare(&self, source: &S3PrefixRef, tree: &DownloadTree) -> io::Result<Vec<bool>> {
        let log = locked(&self.log);
        let mut keep = BTreeSet::new();
        let mut ready = Vec::new();
        for (relative, _, etag) in &tree.files {
            let path = self.item.join(relative);
            let complete = log.done.get(relative).is_some_and(|(old, written)| {
                Some(old) == etag.as_ref()
                    && std::fs::symlink_metadata(&path).is_ok_and(|now| stamp(&now) == *written)
            });
            let name = relative.rsplit('/').next().unwrap_or(relative);
            keep.insert(if complete {
                path
            } else {
                let object = object_in(source, relative);
                path.with_file_name(s3_download::staged_name(name, &object, etag.as_deref()))
            });
            ready.push(complete);
        }
        let mut pending = vec![self.item.clone()];
        while let Some(folder) = pending.pop() {
            for entry in std::fs::read_dir(folder)? {
                let entry = entry?;
                let path = entry.path();
                let relative = path.strip_prefix(&self.item).unwrap_or(&path);
                if !entry.file_type()?.is_dir() {
                    if !keep.contains(&path) {
                        std::fs::remove_file(path)?;
                    }
                } else if relative.to_str().is_some_and(|r| tree.folders.contains(r)) {
                    pending.push(path);
                } else {
                    std::fs::remove_dir_all(path)?;
                }
            }
        }
        for folder in &tree.folders {
            std::fs::DirBuilder::new()
                .recursive(true)
                .create(self.item.join(folder))?;
        }
        Ok(ready)
    }
}

/// Download every object below `source` into the new folder `destination`.
/// Returns the number of files. Without `resume` a failure leaves nothing.
pub(crate) async fn download_tree(
    provider: &S3Provider,
    source: &S3PrefixRef,
    destination: &Path,
    resume: bool,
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
    let names = [name.to_string()];
    LocalFs::ensure_absent(parent, &names)?;

    let keys = provider
        .list_keys(source, usize::MAX, &cancel)
        .await
        .map_err(TransferExecutionError::safe_to_retry)?;
    check_cancelled(&cancel)?;
    if keys.is_empty() {
        return Err(io::Error::new(io::ErrorKind::NotFound, "S3 folder no longer exists").into());
    }
    let tree = plan_download(&source.prefix, &keys)?;
    let total: u64 = tree.files.iter().map(|(_, size, _)| size).sum();

    let stage = Stage::open(parent, source, name)?;
    let progress = FolderProgress::new(tree.files.len(), total, on_progress);
    let result = async {
        let ready = stage.prepare(source, &tree)?;
        for_each_file(tree.files.len(), &cancel, &pause, |index| {
            let (relative, size, etag) = &tree.files[index];
            let (stage, progress, cancel, pause) = (&stage, &progress, &cancel, &pause);
            let ready = ready[index];
            async move {
                if !ready {
                    let object = object_in(source, relative);
                    let to = stage.item.join(relative);
                    let report = |bytes| progress.set(index, bytes);
                    download_file(provider, object, &to, cancel, pause, report)
                        .await
                        .map_err(|error| in_file(relative, error))?;
                    let written = stamp(&std::fs::symlink_metadata(&to)?);
                    let etag = etag.as_deref().unwrap_or_default();
                    locked(&stage.log).finish(relative, etag, written)?;
                }
                progress.set(index, *size);
                Ok(())
            }
        })
        .await?;
        LocalFs::ensure_absent(parent, &names)?;
        std::fs::rename(&stage.item, destination)?;
        Ok(tree.files.len())
    }
    .await;

    let cancelled = check_cancelled(&cancel);
    if cancelled.is_ok()
        && resume
        && progress.any()
        && let Err(error) = result
    {
        let done = locked(&stage.log).done.len();
        return Err(unfinished(error, done, tree.files.len()));
    }
    let removed = std::fs::remove_dir_all(&stage.dir);
    let count = result.map_err(|error| {
        cancelled
            .err()
            .unwrap_or(error)
            .with_disposition(RetryDisposition::NeverRetry)
    })?;
    // The copy is complete; an empty hidden folder is no reason to fail it.
    drop(removed);
    Ok(count)
}

/// One file of a folder. Restarting the whole folder for a hiccup would be a
/// waste, so the file is tried again here.
async fn download_file(
    provider: &S3Provider,
    source: S3ObjectRef,
    to: &Path,
    cancel: &Arc<AtomicBool>,
    pause: &PauseGate,
    report: impl Fn(u64),
) -> Result<(), TransferExecutionError> {
    let spec = S3TransferSpec::DownloadOne {
        source,
        local_destination: to.to_path_buf(),
    };
    let mut attempt = 1;
    loop {
        pause.checkpoint().await;
        check_cancelled(cancel)?;
        let result = s3_download::download_one(
            provider,
            &spec,
            cancel.clone(),
            pause.clone(),
            &mut |event| report(event.completed()),
        )
        .await;
        check_cancelled(cancel)?;
        let Err(error) = result else {
            return Ok(());
        };
        attempt += 1;
        let delay = (error.retry_disposition() == RetryDisposition::SafeToRetry)
            .then(|| retry_backoff(attempt, MAX_TOTAL_TRANSFER_ATTEMPTS))
            .flatten();
        match delay {
            Some(delay) => tokio::time::sleep(delay).await,
            None => return Err(error),
        }
    }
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
/// Returns the number of files. Without `resume` a failure leaves nothing.
pub(crate) async fn upload_tree(
    provider: &S3Provider,
    source: &Path,
    destination: &S3PrefixRef,
    resume: bool,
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
    let log = ResumeLog::open(
        &destination.target,
        &destination.bucket,
        &destination.prefix,
        source,
    )?;
    let fresh = log.started.is_empty();
    let limit = if fresh { 1 } else { usize::MAX };
    let existing = provider.list_keys(destination, limit, &cancel).await?;
    check_cancelled(&cancel)?;
    if fresh && !existing.is_empty() {
        log.remove();
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("S3 folder {:?} already exists", destination.prefix),
        )
        .into());
    }

    let log = Mutex::new(log);
    let result = upload_all(
        provider,
        &tree,
        destination,
        existing,
        &log,
        &cancel,
        &pause,
        on_progress,
    )
    .await;
    let log = log.into_inner().unwrap_or_else(|p| p.into_inner());
    let Err(error) = result else {
        log.remove();
        return Ok(tree.files.len());
    };
    let cancelled = check_cancelled(&cancel);
    if cancelled.is_ok() && resume && !(log.done.is_empty() && log.multipart.is_empty()) {
        let done = tree
            .files
            .iter()
            .filter(|(relative, ..)| log.done.contains_key(&object_in(destination, relative).key));
        return Err(unfinished(error, done.count(), tree.files.len()));
    }
    let error = match error.retry_disposition() {
        RetryDisposition::RecoveryRequired => error,
        _ => cancelled.err().unwrap_or(error),
    };

    // Delete only what this copy created, then look at what is really left: a
    // failed request may still have stored its object.
    let object = |key: &str| object_in(destination, &key[destination.prefix.len()..]);
    for (key, (upload_id, _)) in &log.multipart {
        if s3_upload::abort_logged(provider, &object(key), upload_id)
            .await
            .is_err()
        {
            break;
        }
    }
    for key in log.done.keys() {
        if provider.delete_object_exact(&object(key)).await.is_err() {
            break;
        }
    }
    let count = log.started.len();
    log.remove();
    let never = AtomicBool::new(false);
    match provider.list_keys(destination, 1, &never).await {
        Ok(left) if left.is_empty() => Err(error),
        _ => Err(TransferExecutionError::Io {
            source: io::Error::other(format!(
                "{error}; cleanup is incomplete, up to {count} object(s) may remain in S3 folder {:?}",
                destination.prefix
            )),
            disposition: RetryDisposition::RecoveryRequired,
        }),
    }
}

/// Keys that are in S3 already and still equal to their local file. A file
/// that changed since an earlier try is deleted in S3, but only if the object
/// there is the one ARX stored.
async fn reuse_stored(
    provider: &S3Provider,
    tree: &UploadTree,
    destination: &S3PrefixRef,
    existing: Vec<S3ObjectInfo>,
    log: &Mutex<ResumeLog>,
) -> Result<BTreeSet<String>, TransferExecutionError> {
    let folders = tree
        .empty_folders
        .iter()
        .map(|folder| (object_in(destination, folder).key, None));
    let files = tree
        .files
        .iter()
        .map(|(relative, path, _)| (object_in(destination, relative).key, Some(path)));
    let wanted: BTreeMap<_, _> = folders.chain(files).collect();
    let plain = |etag: &str| etag.trim_matches('"').to_string();
    let mut reused = BTreeSet::new();
    for object in existing {
        let Some((etag, written)) = locked(log).done.get(&object.key).cloned() else {
            continue;
        };
        let ours = object.etag.as_deref().map(plain) == Some(plain(&etag));
        let current = match wanted.get(&object.key) {
            Some(Some(path)) => stamp(&std::fs::symlink_metadata(path)?) == written,
            Some(None) => true,
            None => false,
        };
        if current && (ours || etag.is_empty()) {
            reused.insert(object.key);
        } else if ours {
            let relative = &object.key[destination.prefix.len()..];
            provider
                .delete_object_exact(&object_in(destination, relative))
                .await?;
        }
    }
    Ok(reused)
}

#[allow(clippy::too_many_arguments)]
async fn upload_all(
    provider: &S3Provider,
    tree: &UploadTree,
    destination: &S3PrefixRef,
    existing: Vec<S3ObjectInfo>,
    log: &Mutex<ResumeLog>,
    cancel: &Arc<AtomicBool>,
    pause: &PauseGate,
    on_progress: &mut impl FnMut(TypedTransferProgress),
) -> Result<(), TransferExecutionError> {
    let reused = reuse_stored(provider, tree, destination, existing, log).await?;
    for folder in &tree.empty_folders {
        pause.checkpoint().await;
        check_cancelled(cancel)?;
        let marker = object_in(destination, folder);
        if reused.contains(&marker.key) {
            continue;
        }
        let path = marker.key.trim_end_matches('/');
        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
        locked(log).start(&marker.key)?;
        provider
            .create_prefix_marker(&marker.bucket, parent, name)
            .await?;
        locked(log).finish(&marker.key, "", [0; 7])?;
    }

    let total: u64 = tree.files.iter().map(|(_, _, size)| size).sum();
    let progress = FolderProgress::new(tree.files.len(), total, on_progress);
    for_each_file(tree.files.len(), cancel, pause, |index| {
        let (relative, path, size) = &tree.files[index];
        let object = object_in(destination, relative);
        let reused = reused.contains(&object.key);
        let progress = &progress;
        async move {
            if !reused {
                let spec = S3TransferSpec::UploadOne {
                    local_source: path.clone(),
                    destination: object,
                };
                s3_upload::upload_logged(
                    provider,
                    &spec,
                    s3_upload::S3OverwritePolicy::Forbid,
                    Some(log),
                    cancel.clone(),
                    &mut |event| {
                        // Large files report equal-sized parts, not bytes.
                        let parts = event.total().unwrap_or(1).max(1);
                        let bytes =
                            u128::from(*size) * u128::from(event.completed()) / u128::from(parts);
                        progress.set(index, bytes as u64);
                    },
                )
                .await
                .map_err(|error| in_file(relative, classify_upload_error(error)))?;
            }
            progress.set(index, *size);
            Ok(())
        }
    })
    .await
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
        assert_eq!(
            tree.files,
            [("a.txt".into(), 3, None), ("x/y/b".into(), 4, None)]
        );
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
