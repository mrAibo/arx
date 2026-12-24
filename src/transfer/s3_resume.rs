//! What an interrupted S3 transfer needs to go on later.
//!
//! A download keeps its unfinished file next to the destination. An upload
//! keeps a small log of what it already stored: S3 itself cannot tell an
//! object of ours from one that somebody else put there.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Everything about a local file that changes when it is written.
pub(crate) type Stamp = [i64; 7];

pub(crate) fn stamp(meta: &Metadata) -> Stamp {
    [
        meta.dev() as i64,
        meta.ino() as i64,
        meta.len() as i64,
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec(),
    ]
}

/// Short stable file name for a list of values.
pub(crate) fn fingerprint(values: &[&str]) -> String {
    let mut hash = Sha256::new();
    for value in values {
        hash.update((value.len() as u64).to_le_bytes());
        hash.update(value);
    }
    let digest = hash.finalize();
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// Take an existing unfinished file or folder for this transfer alone.
///
/// Its name can be guessed, so in a shared folder somebody else may have put
/// it there: links and things owned by other users are refused. The system
/// drops the lock with the file handle, also after a crash.
pub(crate) fn claim(path: &Path, file: &File) -> io::Result<()> {
    let refuse = |reason: &str| {
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{}: {reason}", path.display()),
        ))
    };
    let open = file.metadata()?;
    // shortcut: no lock and no owner check outside Linux; ARX has no libc there.
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        // SAFETY: flock only reads the descriptor, which `file` keeps open.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            let error = io::Error::last_os_error();
            return match error.kind() {
                io::ErrorKind::WouldBlock => refuse("the same transfer is already running"),
                _ => Err(error),
            };
        }
        // SAFETY: geteuid has no preconditions and cannot fail.
        if open.uid() != unsafe { libc::geteuid() } {
            return refuse("belongs to another user");
        }
    }
    let named = std::fs::symlink_metadata(path)?;
    if (named.dev(), named.ino()) != (open.dev(), open.ino())
        || (open.is_file() && open.nlink() != 1)
    {
        return refuse("is a link or was just replaced");
    }
    Ok(())
}

#[derive(Serialize, Deserialize)]
enum Event {
    /// An object with this key is about to be created.
    Started { key: String },
    Multipart {
        key: String,
        upload_id: String,
        stamp: Stamp,
    },
    Done {
        key: String,
        etag: String,
        stamp: Stamp,
    },
}

/// Append-only, one JSON event per line, one file per folder or large file.
/// A folder download uses it too, for the files that are already complete.
#[derive(Debug)]
pub(crate) struct ResumeLog {
    path: PathBuf,
    file: File,
    pub started: BTreeSet<String>,
    /// ETag of the stored object and stamp of the local file it came from.
    pub done: BTreeMap<String, (String, Stamp)>,
    /// Upload id and stamp of the local file.
    pub multipart: BTreeMap<String, (String, Stamp)>,
}

impl ResumeLog {
    pub(crate) fn open(
        target: &str,
        bucket: &str,
        key: &str,
        local: &Path,
    ) -> io::Result<ResumeLog> {
        let dir = dirs::data_dir()
            .ok_or_else(|| io::Error::other("no user data folder"))?
            .join("arx")
            .join("s3-uploads");
        let local = local.to_string_lossy();
        Self::open_in(&dir, &fingerprint(&[target, bucket, key, &local]))
    }

    pub(crate) fn open_in(dir: &Path, name: &str) -> io::Result<ResumeLog> {
        std::fs::create_dir_all(dir)?;
        let path = dir.join(name);
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .create(true)
            .open(&path)?;
        claim(&path, &file)?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        let mut log = ResumeLog {
            path,
            file,
            started: BTreeSet::new(),
            done: BTreeMap::new(),
            multipart: BTreeMap::new(),
        };
        // A crash can leave half a line at the end; it is skipped.
        for line in text.split(|byte| *byte == b'\n') {
            if let Ok(event) = serde_json::from_slice(line) {
                log.apply(event);
            }
        }
        if !text.is_empty() && !text.ends_with(b"\n") {
            log.file.write_all(b"\n")?;
        }
        Ok(log)
    }

    fn apply(&mut self, event: Event) {
        match event {
            Event::Started { key } => {
                self.done.remove(&key);
                self.started.insert(key);
            }
            Event::Multipart {
                key,
                upload_id,
                stamp,
            } => {
                self.multipart.insert(key, (upload_id, stamp));
            }
            Event::Done { key, etag, stamp } => {
                self.multipart.remove(&key);
                self.done.insert(key, (etag, stamp));
            }
        }
    }

    fn write(&mut self, event: Event) -> io::Result<()> {
        let mut line = serde_json::to_vec(&event)?;
        line.push(b'\n');
        self.file.write_all(&line)?;
        self.apply(event);
        Ok(())
    }

    pub(crate) fn start(&mut self, key: &str) -> io::Result<()> {
        self.write(Event::Started { key: key.into() })
    }

    pub(crate) fn multipart(&mut self, key: &str, upload_id: &str, stamp: Stamp) -> io::Result<()> {
        self.write(Event::Multipart {
            key: key.into(),
            upload_id: upload_id.into(),
            stamp,
        })
    }

    pub(crate) fn finish(&mut self, key: &str, etag: &str, stamp: Stamp) -> io::Result<()> {
        self.write(Event::Done {
            key: key.into(),
            etag: etag.into(),
            stamp,
        })
    }

    /// The upload is complete or fully undone.
    pub(crate) fn remove(self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_survives_a_crash_and_is_used_once_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let mut log = ResumeLog::open_in(dir.path(), "x").unwrap();
        log.start("a").unwrap();
        log.finish("a", "e1", [1; 7]).unwrap();
        log.start("b\n").unwrap();
        log.multipart("b\n", "id", [2; 7]).unwrap();
        assert!(ResumeLog::open_in(dir.path(), "x").is_err(), "locked");
        log.file.write_all(b"{\"Done\":{\"key\":\"b").unwrap();
        drop(log);

        let mut log = ResumeLog::open_in(dir.path(), "x").unwrap();
        assert_eq!(log.done["a"], ("e1".into(), [1; 7]));
        assert_eq!(log.multipart["b\n"], ("id".into(), [2; 7]));
        // Written again: the old result no longer counts.
        log.start("a").unwrap();
        drop(log);
        let log = ResumeLog::open_in(dir.path(), "x").unwrap();
        assert!(log.done.is_empty() && log.started.len() == 2);
        log.remove();
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn a_planted_link_is_not_continued() {
        let dir = tempfile::tempdir().unwrap();
        let (real, link) = (dir.path().join("real"), dir.path().join("link"));
        std::fs::write(&real, "mine").unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert!(claim(&link, &File::open(&link).unwrap()).is_err());
        assert!(claim(&real, &File::open(&real).unwrap()).is_ok());
        std::fs::hard_link(&real, dir.path().join("hard")).unwrap();
        assert!(claim(&real, &File::open(&real).unwrap()).is_err());
    }
}
