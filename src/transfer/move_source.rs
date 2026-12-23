//! The delete half of a move between different places: copy, check, delete.
//!
//! The source is recorded before the copy and compared again after it. Only
//! what was recorded is deleted, so a file that appeared or changed meanwhile
//! is never lost.

use crate::transfer::S3TransferSpec;
use crate::transfer::executor::TransferExecutionError;
use crate::vfs::s3::{S3ObjectInfo, S3PrefixRef, S3Provider};
use crate::vfs::{EntryKind, VfsProvider};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

/// Path, whether it is a folder, and everything that changes with a write.
type LocalItem = (PathBuf, bool, [i64; 7]);

pub(crate) enum MoveSource {
    /// Parents before their children.
    Local(Vec<LocalItem>),
    S3(S3PrefixRef, Vec<S3ObjectInfo>),
}

fn kept(reason: impl std::fmt::Display) -> TransferExecutionError {
    io::Error::other(format!(
        "copied, but the original was not removed: {reason}"
    ))
    .into()
}

fn record_local(root: &Path) -> io::Result<Vec<LocalItem>> {
    let mut items = Vec::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = std::fs::symlink_metadata(&path)?;
        if !meta.is_dir() && !meta.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("S3 cannot store links or special files: {}", path.display()),
            ));
        }
        if meta.is_dir() {
            let mut children = std::fs::read_dir(&path)?
                .map(|entry| entry.map(|entry| entry.path()))
                .collect::<io::Result<Vec<_>>>()?;
            children.sort();
            pending.extend(children);
        }
        let stamp = [
            meta.dev() as i64,
            meta.ino() as i64,
            meta.len() as i64,
            meta.mtime(),
            meta.mtime_nsec(),
            meta.ctime(),
            meta.ctime_nsec(),
        ];
        items.push((path, meta.is_dir(), stamp));
    }
    Ok(items)
}

fn delete_local(items: &[LocalItem]) -> Result<(), TransferExecutionError> {
    let Some((root, ..)) = items.first() else {
        return Ok(());
    };
    if record_local(root).map_err(kept)? != items {
        return Err(kept("it changed during the copy"));
    }
    for (path, is_dir, _) in items.iter().rev() {
        // remove_dir takes empty folders only: a file created just now survives.
        let removed = if *is_dir {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        };
        removed.map_err(|error| kept(format!("{}: {error}", path.display())))?;
    }
    Ok(())
}

async fn record_s3(
    provider: &S3Provider,
    source: &S3PrefixRef,
    cancel: &AtomicBool,
) -> io::Result<Vec<S3ObjectInfo>> {
    // A single object is listed by its own key, which sorts before every
    // longer key that starts with it.
    let single = !source.prefix.ends_with('/');
    let limit = if single { 1 } else { usize::MAX };
    let mut objects = provider.list_keys(source, limit, cancel).await?;
    if single {
        objects.retain(|object| object.key == source.prefix);
    }
    Ok(objects)
}

impl MoveSource {
    pub(crate) async fn record(
        provider: &S3Provider,
        spec: &S3TransferSpec,
        cancel: &AtomicBool,
    ) -> Result<Self, TransferExecutionError> {
        let source = match spec {
            S3TransferSpec::UploadOne { local_source, .. }
            | S3TransferSpec::UploadTree { local_source, .. } => {
                let root = local_source.clone();
                let items = tokio::task::spawn_blocking(move || record_local(&root))
                    .await
                    .map_err(|error| TransferExecutionError::Worker(error.to_string()))??;
                return Ok(Self::Local(items));
            }
            S3TransferSpec::DownloadOne { source, .. } => S3PrefixRef {
                target: source.target.clone(),
                bucket: source.bucket.clone(),
                prefix: source.key.clone(),
            },
            S3TransferSpec::DownloadTree { source, .. } => source.clone(),
        };
        let objects = record_s3(provider, &source, cancel).await?;
        Ok(Self::S3(source, objects))
    }

    /// Call only after the copy is complete and verified.
    pub(crate) async fn delete(
        self,
        provider: &S3Provider,
        cancel: &AtomicBool,
    ) -> Result<(), TransferExecutionError> {
        if cancel.load(Ordering::Acquire) {
            return Err(kept("the move was cancelled"));
        }
        match self {
            Self::Local(items) => tokio::task::spawn_blocking(move || delete_local(&items))
                .await
                .map_err(|error| TransferExecutionError::Worker(error.to_string()))?,
            Self::S3(source, objects) => {
                let now = record_s3(provider, &source, &AtomicBool::new(false))
                    .await
                    .map_err(kept)?;
                if objects.is_empty() || now != objects {
                    return Err(kept("it changed during the copy"));
                }
                let keys: Vec<String> = objects.into_iter().map(|object| object.key).collect();
                for batch in keys.chunks(S3Provider::DELETE_BATCH) {
                    let failed = provider
                        .delete_keys(&source.bucket, batch)
                        .await
                        .map_err(kept)?;
                    if failed > 0 {
                        return Err(kept(format!("S3 refused to delete {failed} object(s)")));
                    }
                }
                Ok(())
            }
        }
    }
}

/// Remove the folders rsync emptied. rsync removes moved files, never folders.
pub(crate) async fn remove_emptied_folders(
    provider: &dyn VfsProvider,
    parent: &str,
    names: &[String],
) -> Result<(), TransferExecutionError> {
    let join = super::sftp_copy::remote_join;
    let mut folders: Vec<String> = provider
        .list_async(parent)
        .await
        .map_err(kept)?
        .into_iter()
        .filter(|entry| entry.kind == EntryKind::Directory && names.contains(&entry.name))
        .map(|entry| join(parent, &entry.name))
        .collect();
    let mut next = 0;
    while next < folders.len() {
        let folder = folders[next].clone();
        for entry in provider.list_async(&folder).await.map_err(kept)? {
            let path = join(&folder, &entry.name);
            if entry.kind != EntryKind::Directory {
                return Err(kept(format!("{path} was not moved")));
            }
            folders.push(path);
        }
        next += 1;
    }
    for folder in folders.iter().rev() {
        provider.remove_dir(folder).await.map_err(kept)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::local::LocalProvider;
    use std::fs;

    #[test]
    fn only_an_unchanged_local_source_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("src");
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::write(root.join("a/b/f"), "1").unwrap();

        let before = record_local(&root).unwrap();
        fs::write(root.join("a/new"), "2").unwrap();
        assert!(delete_local(&before).is_err());
        assert!(root.join("a/b/f").exists() && root.join("a/new").exists());

        let before = record_local(&root).unwrap();
        delete_local(&before).unwrap();
        assert!(!root.exists() && dir.path().exists());

        std::os::unix::fs::symlink("x", &root).unwrap();
        assert!(record_local(&root).is_err());
    }

    #[tokio::test]
    async fn emptied_folders_go_and_a_leftover_file_stops_it() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().to_str().unwrap();
        fs::create_dir_all(dir.path().join("moved/x/y")).unwrap();
        fs::create_dir_all(dir.path().join("other/z")).unwrap();
        let names = ["moved".to_string()];
        remove_emptied_folders(&LocalProvider, parent, &names)
            .await
            .unwrap();
        assert!(!dir.path().join("moved").exists());
        assert!(dir.path().join("other/z").exists());

        fs::write(dir.path().join("other/z/late"), "1").unwrap();
        let result = remove_emptied_folders(&LocalProvider, parent, &["other".to_string()]).await;
        assert!(result.is_err());
        assert!(dir.path().join("other/z/late").exists());
    }
}
