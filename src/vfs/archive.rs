use super::{
    BoundedRead, Entry, EntryIdentity, EntryKind, ListedEntry, Location, ProviderContinuation,
    ProviderListingPage,
};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

/// Archive filesystem backend. Uses system `tar` / `unzip` for listing.
pub struct ArchiveFs;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchiveMemberRef {
    /// Files: the exact name stored in the archive, which tar needs to find the
    /// member again. Directories: the clean path used for browsing.
    pub member_path: String,
}

/// `tar czf x.tgz .` stores every name as `./name`; that prefix has no meaning.
fn without_dot_prefix(mut path: &str) -> &str {
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    path
}

/// Relative and traversal-free, apart from tar's leading `./`.
pub(crate) fn is_safe_member_path(path: &str) -> bool {
    let path = without_dot_prefix(path);
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
}

impl ArchiveFs {
    fn validated_member(path: &str) -> io::Result<&str> {
        if is_safe_member_path(path) {
            Ok(path)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "archive member path must be relative and traversal-free",
            ))
        }
    }

    fn read_prefix(archive: &Path, path: &str, max_bytes: usize) -> io::Result<BoundedRead> {
        let member = Self::validated_member(path)?;
        let is_zip = archive
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".zip"));
        let mut command = if is_zip {
            let mut command = std::process::Command::new("unzip");
            command.args(["-p", &archive.to_string_lossy(), member]);
            command
        } else {
            let mut command = std::process::Command::new("tar");
            command.args(["xOf", &archive.to_string_lossy(), "--", member]);
            command
        };
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let mut bytes = Vec::with_capacity(max_bytes.min(64 * 1024) + 1);
        child
            .stdout
            .take()
            .expect("piped archive stdout")
            .take(max_bytes.saturating_add(1) as u64)
            .read_to_end(&mut bytes)?;
        let truncated = bytes.len() > max_bytes;
        bytes.truncate(max_bytes);
        if truncated {
            let _ = child.kill();
        }
        let status = child.wait()?;
        if !truncated && !status.success() {
            return Err(io::Error::other("archive member extraction failed"));
        }
        Ok(BoundedRead {
            bytes,
            truncated,
            unix_mode: None,
            unix_uid: None,
            unix_gid: None,
        })
    }

    /// List entries inside an archive at `inner_path` (empty = root).
    /// Supported: .tar, .tar.gz, .tgz, .tar.bz2, .tar.xz, .zip.
    /// ponytail: shell-based listing; replace with libarchive when perf matters.
    pub fn list(archive: &Path, inner_path: &str) -> io::Result<Vec<ListedEntry>> {
        let name = archive.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let is_zip = name.ends_with(".zip");

        let output = if is_zip {
            std::process::Command::new("unzip")
                .args(["-Z", "-1", &archive.to_string_lossy()])
                .output()
        } else {
            std::process::Command::new("tar")
                .args(["tf", &archive.to_string_lossy()])
                .output()
        };

        let stdout = match output {
            Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
            _ => {
                return Err(io::Error::other(
                    "archive command failed — is tar/unzip installed?",
                ));
            }
        };

        let prefix = if inner_path.is_empty() {
            String::new()
        } else if inner_path.ends_with('/') {
            inner_path.to_string()
        } else {
            format!("{inner_path}/")
        };

        let mut seen = std::collections::BTreeSet::new();
        let mut result = Vec::new();

        for raw in stdout.lines() {
            // `unzip -Z -1` and `tar tf` both emit one full member path per
            // line, preserving spaces and Unicode. No column parsing needed.
            // Only entries under the current inner_path:
            let Some(relative) = without_dot_prefix(raw).strip_prefix(&prefix) else {
                continue;
            };
            let (entry, member_path) = match relative.split_once('/') {
                // A deeper member or a "dir/" marker: show the directory once.
                Some((directory, _)) => (
                    Entry {
                        name: directory.to_string(),
                        kind: EntryKind::Directory,
                        size: None,
                        modified_unix_ms: None,
                    },
                    format!("{prefix}{directory}"),
                ),
                None => (
                    Entry {
                        name: relative.to_string(),
                        // ponytail: tar doesn't distinguish; assume all are files
                        kind: EntryKind::File,
                        size: None,
                        modified_unix_ms: None,
                    },
                    raw.to_string(),
                ),
            };
            if !entry.name.is_empty() && seen.insert(entry.name.clone()) {
                result.push(ListedEntry {
                    entry,
                    identity: EntryIdentity::ArchiveMember(ArchiveMemberRef { member_path }),
                });
            }
        }

        // Sort dirs first
        result.sort_by(|a, b| {
            match (
                a.entry.kind == EntryKind::Directory,
                b.entry.kind == EntryKind::Directory,
            ) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => a
                    .entry
                    .name
                    .to_lowercase()
                    .cmp(&b.entry.name.to_lowercase()),
            }
        });

        Ok(result)
    }
}
/// Registry-backed archive provider. Each archive file is a distinct provider
/// instance; the path argument is the inner archive path only.
#[derive(Debug)]
pub struct ArchiveProvider {
    pub archive: PathBuf,
}

#[async_trait::async_trait]
impl super::VfsProvider for ArchiveProvider {
    fn list(&self, path: &str) -> io::Result<Vec<Entry>> {
        Ok(ArchiveFs::list(&self.archive, path)?
            .into_iter()
            .map(|listed| listed.entry)
            .collect())
    }

    async fn list_async(&self, path: &str) -> io::Result<Vec<Entry>> {
        let archive = self.archive.clone();
        let path = path.to_string();
        tokio::task::spawn_blocking(move || ArchiveProvider { archive }.list(&path))
            .await
            .map_err(|error| io::Error::other(format!("archive worker failed: {error}")))?
    }

    async fn list_page(
        &self,
        location: &Location,
        continuation: Option<&ProviderContinuation>,
    ) -> io::Result<ProviderListingPage> {
        if continuation.is_some() {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "archive listing is not paginated",
            ));
        }
        let Location::Archive { inner_path, .. } = location else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "archive provider requires an archive location",
            ));
        };
        let archive = self.archive.clone();
        let inner_path = inner_path.trim_matches('/').to_string();
        let entries = tokio::task::spawn_blocking(move || ArchiveFs::list(&archive, &inner_path))
            .await
            .map_err(|error| io::Error::other(format!("archive worker failed: {error}")))??;
        Ok(ProviderListingPage {
            entries,
            continuation: None,
        })
    }

    async fn read_prefix_bytes(&self, path: &str, max_bytes: usize) -> io::Result<BoundedRead> {
        let archive = self.archive.clone();
        let path = path.to_string();
        tokio::task::spawn_blocking(move || ArchiveFs::read_prefix(&archive, &path, max_bytes))
            .await
            .map_err(|error| io::Error::other(format!("archive worker failed: {error}")))?
    }

    async fn read_listed_prefix_bytes(
        &self,
        _location: &Location,
        listed: &ListedEntry,
        max_bytes: usize,
    ) -> io::Result<BoundedRead> {
        let EntryIdentity::ArchiveMember(member) = &listed.identity else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "archive preview requires exact member identity",
            ));
        };
        self.read_prefix_bytes(&member.member_path, max_bytes).await
    }

    fn read_head(&self, _path: &str, _lines: usize) -> io::Result<Vec<String>> {
        Err(io::Error::other("archive read_head not implemented"))
    }

    fn copy_files(&self, _src: &str, _dst: &str, _names: &[String]) -> io::Result<usize> {
        Err(io::Error::other(
            "archive copy is handled by transfer/extract services",
        ))
    }

    fn move_files(&self, _src: &str, _dst: &str, _names: &[String]) -> io::Result<usize> {
        Err(io::Error::other("archive move is unsupported"))
    }

    fn delete_files(&self, _dir: &str, _names: &[String]) -> io::Result<usize> {
        Err(io::Error::other("archive delete is unsupported"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::VfsProvider;

    #[tokio::test]
    async fn bounded_preview_reads_archive_member_and_reports_truncation() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("README.md");
        std::fs::write(&source, b"archive preview content").unwrap();
        let archive = temp.path().join("fixture.tar");
        assert!(
            std::process::Command::new("tar")
                .args(["cf", archive.to_str().unwrap(), "README.md"])
                .current_dir(temp.path())
                .status()
                .unwrap()
                .success()
        );

        let provider = ArchiveProvider { archive };
        let read = provider.read_prefix_bytes("README.md", 7).await.unwrap();
        assert_eq!(read.bytes, b"archive");
        assert!(read.truncated);
    }

    #[tokio::test]
    async fn zip_list_preserves_member_names_with_spaces() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("file with spaces.txt");
        std::fs::write(&source, b"payload").unwrap();
        let archive = temp.path().join("fixture.zip");
        assert!(
            std::process::Command::new("zip")
                .args([archive.to_str().unwrap(), "file with spaces.txt"])
                .current_dir(temp.path())
                .status()
                .unwrap()
                .success()
        );

        let entries = ArchiveFs::list(&archive, "").unwrap();
        assert!(
            entries
                .iter()
                .any(|e| e.entry.name == "file with spaces.txt")
        );
    }

    #[tokio::test]
    async fn tar_of_current_directory_can_be_browsed_and_read() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        std::fs::create_dir_all(source.join("sub/empty")).unwrap();
        std::fs::write(source.join("top.txt"), b"top").unwrap();
        std::fs::write(source.join("sub/deep.txt"), b"deep").unwrap();
        let archive = temp.path().join("fixture.tgz");
        assert!(
            std::process::Command::new("tar")
                .args(["czf", archive.to_str().unwrap(), "."])
                .current_dir(&source)
                .status()
                .unwrap()
                .success()
        );
        let names = |entries: &[ListedEntry]| -> Vec<(String, EntryKind)> {
            entries
                .iter()
                .map(|listed| (listed.entry.name.clone(), listed.entry.kind))
                .collect()
        };

        let root = ArchiveFs::list(&archive, "").unwrap();
        assert_eq!(
            names(&root),
            [
                ("sub".into(), EntryKind::Directory),
                ("top.txt".into(), EntryKind::File)
            ]
        );
        let sub = ArchiveFs::list(&archive, "sub").unwrap();
        assert_eq!(
            names(&sub),
            [
                ("empty".into(), EntryKind::Directory),
                ("deep.txt".into(), EntryKind::File)
            ]
        );

        let location = Location::Archive {
            archive: archive.clone(),
            inner_path: "sub".into(),
        };
        let read = ArchiveProvider { archive }
            .read_listed_prefix_bytes(&location, &sub[1], 100)
            .await
            .unwrap();
        assert_eq!(read.bytes, b"deep");
    }

    #[test]
    fn dot_prefix_does_not_open_a_way_out() {
        assert!(is_safe_member_path("./a/b"));
        for path in ["", "./", "./../a", ".//etc/passwd", "a/../b", "/a"] {
            assert!(!is_safe_member_path(path), "{path}");
        }
    }
}
