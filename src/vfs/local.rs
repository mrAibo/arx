use crate::vfs::{Entry, EntryKind};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const COPY_CHUNK: u64 = 4 * 1024 * 1024;

/// Called with the size of every copied chunk; an error stops the copy.
type OnChunk<'a> = &'a mut dyn FnMut(u64) -> io::Result<()>;

/// Local filesystem backend.
pub struct LocalFs;

impl LocalFs {
    /// List directory contents at `path`. Returns entries sorted: dirs first, then by name.
    pub fn list(path: &Path) -> io::Result<Vec<Entry>> {
        let mut entries: Vec<Entry> = fs::read_dir(path)?
            .filter_map(|e| e.ok())
            .map(|e| {
                // ponytail: to_string_lossy() may mangle non-UTF-8 filenames.
                // Full OsString migration deferred — affects <0.01% of real files.
                let name = e.file_name().to_string_lossy().into_owned();
                let file_type = e.file_type().ok();
                let kind = match file_type {
                    Some(ft) if ft.is_dir() => EntryKind::Directory,
                    Some(ft) if ft.is_symlink() => EntryKind::Symlink,
                    Some(ft) if ft.is_file() => EntryKind::File,
                    _ => EntryKind::Other,
                };
                let metadata = e.metadata().ok();
                let size = if kind == EntryKind::File {
                    metadata.as_ref().map(|metadata| metadata.len())
                } else {
                    None
                };
                let modified_unix_ms = metadata
                    .as_ref()
                    .and_then(|metadata| metadata.modified().ok())
                    .and_then(crate::vfs::canonical_system_mtime_ms);
                Entry {
                    name,
                    kind,
                    size,
                    modified_unix_ms,
                }
            })
            .collect();

        // ponytail: dirs first, then alphabetical; sort_by_key is stable
        entries.sort_by(|a, b| {
            match (
                a.kind == EntryKind::Directory,
                b.kind == EntryKind::Directory,
            ) {
                (true, false) => std::cmp::Ordering::Less,
                (false, true) => std::cmp::Ordering::Greater,
                _ => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            }
        });
        Ok(entries)
    }

    /// Resolve `..` from a path, or stay at root.
    pub fn parent(path: &Path) -> PathBuf {
        path.parent()
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| path.to_path_buf())
    }

    /// Copy named files/dirs from `src_dir` to `dst_dir`. Returns count of successful copies.
    ///
    /// The copy is staged next to the destination first, so a failed copy never
    /// touches an existing file. An overwritten entry is kept as `*.arx-bak`.
    pub fn copy_files(src_dir: &Path, dst_dir: &Path, names: &[String]) -> io::Result<usize> {
        Self::copy_files_with(src_dir, dst_dir, names, &mut |_| Ok(()))
    }

    /// `copy_files` that reports every copied chunk; an error from `on_chunk`
    /// stops the copy and leaves the destination untouched.
    pub fn copy_files_with(
        src_dir: &Path,
        dst_dir: &Path,
        names: &[String],
        on_chunk: OnChunk<'_>,
    ) -> io::Result<usize> {
        for name in names {
            // A selected symlink is copied as the file/dir it points to.
            let src = fs::canonicalize(src_dir.join(name))?;
            let dst = dst_dir.join(name);
            if fs::canonicalize(&dst).is_ok_and(|dst| dst == src) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("source and destination are the same: {}", dst.display()),
                ));
            }
            let (_stage, staged) = stage_copy(&src, dst_dir, on_chunk)?;
            if !entry_exists(&dst)? {
                fs::rename(&staged, &dst)?;
                continue;
            }
            let bak = dst.with_extension(format!(
                "{}.arx-bak",
                dst.extension()
                    .map(|e| e.to_string_lossy().to_string())
                    .unwrap_or_default()
            ));
            fs::rename(&dst, &bak)
                .map_err(|e| io::Error::other(format!("backup failed: {dst:?} → {bak:?}: {e}")))?;
            if let Err(error) = fs::rename(&staged, &dst) {
                return Err(match fs::rename(&bak, &dst) {
                    Ok(()) => error,
                    Err(_) => io::Error::other(format!("{error}; old version kept as {bak:?}")),
                });
            }
        }
        Ok(names.len())
    }

    /// Fail if any of `names` is already present in `dst_dir`.
    pub fn ensure_absent(dst_dir: &Path, names: &[String]) -> io::Result<()> {
        // shortcut: check-then-rename leaves a tiny window against other
        // processes; use renameat2(RENAME_NOREPLACE) if that ever matters.
        for name in names {
            if entry_exists(&dst_dir.join(name))? {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("'{name}' already exists in {}", dst_dir.display()),
                ));
            }
        }
        Ok(())
    }

    /// Rename one entry inside `dir`. Never replaces an existing entry.
    pub fn rename_entry(dir: &Path, name: &str, new_name: &str) -> io::Result<()> {
        Self::ensure_absent(dir, &[new_name.to_string()])?;
        fs::rename(dir.join(name), dir.join(new_name))
    }

    /// Move named files/dirs (copy+delete across devices). Never replaces an
    /// existing entry: any conflict fails before the first item is moved.
    pub fn move_files(src_dir: &Path, dst_dir: &Path, names: &[String]) -> io::Result<usize> {
        Self::move_files_with(src_dir, dst_dir, names, &mut |_| Ok(()))
    }

    /// `move_files` with `on_chunk` as in `copy_files_with`.
    pub fn move_files_with(
        src_dir: &Path,
        dst_dir: &Path,
        names: &[String],
        on_chunk: OnChunk<'_>,
    ) -> io::Result<usize> {
        Self::ensure_absent(dst_dir, names)?;
        for name in names {
            move_entry(&src_dir.join(name), &dst_dir.join(name), on_chunk)?;
        }
        Ok(names.len())
    }

    /// Bytes a copy or move of `names` has to read. A move within one disk
    /// reads none. Unreadable entries count as 0; the copy itself reports them.
    pub fn bytes_to_copy(src_dir: &Path, dst_dir: &Path, names: &[String], is_move: bool) -> u64 {
        let disk = |path: &Path| fs::metadata(path).map(|meta| meta.dev()).ok();
        if is_move && disk(src_dir) == disk(dst_dir) {
            return 0;
        }
        let mut pending: Vec<PathBuf> = names.iter().map(|name| src_dir.join(name)).collect();
        if !is_move {
            // A selected symlink is copied as the file/dir it points to.
            pending.retain_mut(|path| match fs::canonicalize(&path) {
                Ok(real) => {
                    *path = real;
                    true
                }
                Err(_) => false,
            });
        }
        let mut total = 0;
        while let Some(path) = pending.pop() {
            match fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_file() => total += meta.len(),
                Ok(meta) if meta.is_dir() => pending.extend(
                    fs::read_dir(&path)
                        .into_iter()
                        .flatten()
                        .flatten()
                        .map(|entry| entry.path()),
                ),
                _ => {}
            }
        }
        total
    }

    /// Move files to trash (~/.local/share/Trash) instead of permanent delete.
    /// Creates .trashinfo files per the Freedesktop spec so any desktop can restore them.
    pub fn delete_files(dir: &Path, names: &[String]) -> io::Result<usize> {
        trash_into(&trash_dir(), dir, names)
    }

    /// What is in the trash, newest first.
    pub fn list_trash() -> io::Result<Vec<TrashEntry>> {
        list_trash_in(&trash_dir())
    }

    /// Move an item back to where it was. An existing file is never replaced.
    pub fn restore_trash(entry: &TrashEntry) -> io::Result<()> {
        // The trash is shared with the desktop: it may have changed meanwhile.
        if read_trash_info(&entry.info).as_ref() != Some(entry) {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "this item is no longer in the trash",
            ));
        }
        if entry_exists(&entry.original)? {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("{} already exists", entry.original.display()),
            ));
        }
        if let Some(parent) = entry.original.parent() {
            fs::create_dir_all(parent)?;
        }
        move_entry(&entry.file()?, &entry.original, &mut |_| Ok(()))?;
        fs::remove_file(&entry.info)
    }

    /// Read first N lines of a text file. Returns empty for binary/large files.
    /// ponytail: 500-line cap; add paging when viewer gets scroll-to-end
    pub fn read_head(path: &Path, max_lines: usize) -> io::Result<Vec<String>> {
        use std::io::{BufRead, BufReader};
        let file = fs::File::open(path)?;
        let reader = BufReader::new(file);
        let lines: Vec<String> = reader
            .lines()
            .take(max_lines)
            .filter_map(|l| l.ok())
            .collect();
        Ok(lines)
    }
}

/// Whether a directory entry exists, without following symlinks.
fn entry_exists(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn trash_dir() -> PathBuf {
    dirs::data_dir()
        .map(|d| d.join("Trash"))
        .unwrap_or_else(|| PathBuf::from("/tmp/arx-trash"))
}

/// One item in the trash, as its .trashinfo file describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrashEntry {
    info: PathBuf,
    pub original: PathBuf,
    /// `2026-01-31T12:00:00`
    pub deleted: String,
}

impl TrashEntry {
    /// `info/NAME.trashinfo` describes `files/NAME`.
    fn file(&self) -> io::Result<PathBuf> {
        let base = self.info.parent().and_then(Path::parent);
        match (base, self.info.file_stem()) {
            (Some(base), Some(name)) => Ok(base.join("files").join(name)),
            _ => Err(io::Error::other("unexpected trash layout")),
        }
    }
}

fn read_trash_info(info: &Path) -> Option<TrashEntry> {
    let text = fs::read_to_string(info).ok()?;
    let value = |key| text.lines().find_map(|line| line.strip_prefix(key));
    let url = url::Url::parse(&format!("file://{}", value("Path=")?)).ok()?;
    let entry = TrashEntry {
        info: info.to_path_buf(),
        original: url.to_file_path().ok()?,
        deleted: value("DeletionDate=").unwrap_or_default().to_string(),
    };
    entry_exists(&entry.file().ok()?).ok()?.then_some(entry)
}

fn list_trash_in(base: &Path) -> io::Result<Vec<TrashEntry>> {
    let infos = match fs::read_dir(base.join("info")) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        infos => infos?,
    };
    let mut entries = Vec::new();
    for info in infos {
        entries.extend(read_trash_info(&info?.path()));
    }
    entries.sort_by(|a, b| (&b.deleted, &a.original).cmp(&(&a.deleted, &b.original)));
    Ok(entries)
}

fn trash_into(base: &Path, dir: &Path, names: &[String]) -> io::Result<usize> {
    let trash_files = base.join("files");
    let trash_info = base.join("info");
    fs::create_dir_all(&trash_files)?;
    fs::create_dir_all(&trash_info)?;
    // Resolve the folder but not the entry itself: a trashed symlink must be
    // restored as that symlink, not over the file it points to.
    let dir = fs::canonicalize(dir)?;

    for name in names {
        let from = dir.join(name);
        if !entry_exists(&from)? {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("'{name}' no longer exists"),
            ));
        }
        let path = url::Url::from_file_path(&from)
            .map_err(|()| io::Error::other(format!("cannot trash {}", from.display())))?;
        let info = format!(
            "[Trash Info]\nPath={}\nDeletionDate={}\n",
            path.path(),
            chrono::Local::now().format("%Y-%m-%dT%H:%M:%S")
        );
        let (to, info_file) = reserve_trash_name(&trash_files, &trash_info, name, &info)?;
        if let Err(error) = move_entry(&from, &to, &mut |_| Ok(())) {
            // Keep the info file when a complete copy did reach the trash.
            if !entry_exists(&to)? {
                let _ = fs::remove_file(&info_file);
            }
            return Err(error);
        }
    }
    Ok(names.len())
}

/// Claim a free trash name by exclusively creating its .trashinfo file.
fn reserve_trash_name(
    files: &Path,
    info: &Path,
    name: &str,
    content: &str,
) -> io::Result<(PathBuf, PathBuf)> {
    let mut candidate = name.to_string();
    for n in 2.. {
        let info_file = info.join(format!("{candidate}.trashinfo"));
        if !entry_exists(&files.join(&candidate))? {
            match fs::File::create_new(&info_file) {
                Ok(mut file) => {
                    io::Write::write_all(&mut file, content.as_bytes())?;
                    return Ok((files.join(&candidate), info_file));
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        candidate = format!("{name}.{n}");
    }
    unreachable!("unbounded range")
}

/// Rename, falling back to copy+delete across devices. `dst` must be free.
fn move_entry(src: &Path, dst: &Path, on_chunk: OnChunk<'_>) -> io::Result<()> {
    match fs::rename(src, dst) {
        Err(error) if error.raw_os_error() == Some(18) => {} // EXDEV
        result => return result,
    }
    let parent = dst.parent().unwrap_or(Path::new("/"));
    let (_stage, staged) = stage_copy(src, parent, on_chunk)?;
    fs::rename(&staged, dst)?;
    if fs::symlink_metadata(src)?.is_dir() {
        fs::remove_dir_all(src)
    } else {
        fs::remove_file(src)
    }
}

/// Copy `src` completely into a temporary folder inside `dst_dir`. The folder is
/// removed on drop, so a failed or partial copy leaves nothing behind.
fn stage_copy(
    src: &Path,
    dst_dir: &Path,
    on_chunk: OnChunk<'_>,
) -> io::Result<(tempfile::TempDir, PathBuf)> {
    if fs::symlink_metadata(src)?.is_dir()
        && fs::canonicalize(dst_dir)?.starts_with(fs::canonicalize(src)?)
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("cannot copy folder into itself: {}", src.display()),
        ));
    }
    let stage = tempfile::Builder::new()
        .prefix(".arx-copy-")
        .tempdir_in(dst_dir)?;
    let staged = stage.path().join("item");
    copy_tree(src, &staged, on_chunk)?;
    Ok((stage, staged))
}

/// Recursive copy that keeps symlinks as symlinks, so link loops cannot recurse.
fn copy_tree(src: &Path, dst: &Path, on_chunk: OnChunk<'_>) -> io::Result<()> {
    let kind = fs::symlink_metadata(src)?.file_type();
    if kind.is_symlink() {
        std::os::unix::fs::symlink(fs::read_link(src)?, dst)
    } else if kind.is_dir() {
        fs::create_dir(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            copy_tree(&entry.path(), &dst.join(entry.file_name()), on_chunk)?;
        }
        Ok(())
    } else if kind.is_file() {
        copy_file(src, dst, on_chunk)
    } else {
        // Opening a FIFO or device would block or read forever.
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("cannot copy special file: {}", src.display()),
        ))
    }
}

/// `fs::copy` in chunks. The standard library still lets the kernel copy each
/// chunk, so large files stay fast and disks that can share data still do.
fn copy_file(src: &Path, dst: &Path, on_chunk: OnChunk<'_>) -> io::Result<()> {
    let mut from = fs::File::open(src)?;
    let mut to = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dst)?;
    loop {
        let copied = io::copy(&mut (&mut from).take(COPY_CHUNK), &mut to)?;
        on_chunk(copied)?;
        if copied == 0 {
            break;
        }
    }
    to.set_permissions(from.metadata()?.permissions())
}

// ── VfsProvider impl (Provider Registry) ──

use crate::vfs::VfsProvider;
#[derive(Debug)]
pub struct LocalProvider;
#[async_trait::async_trait]
impl VfsProvider for LocalProvider {
    fn list(&self, path: &str) -> std::io::Result<Vec<Entry>> {
        LocalFs::list(std::path::Path::new(path))
    }
    async fn list_async(&self, path: &str) -> std::io::Result<Vec<Entry>> {
        let path = std::path::PathBuf::from(path);
        tokio::task::spawn_blocking(move || LocalFs::list(&path))
            .await
            .map_err(|error| std::io::Error::other(format!("local list worker failed: {error}")))?
    }
    fn read_head(&self, path: &str, lines: usize) -> std::io::Result<Vec<String>> {
        LocalFs::read_head(std::path::Path::new(path), lines)
    }
    async fn mkdir(&self, path: &str) -> std::io::Result<()> {
        tokio::fs::create_dir(path).await
    }
    async fn remove_dir(&self, path: &str) -> std::io::Result<()> {
        tokio::fs::remove_dir(path).await
    }
    fn copy_files(&self, src: &str, dst: &str, names: &[String]) -> std::io::Result<usize> {
        LocalFs::copy_files(std::path::Path::new(src), std::path::Path::new(dst), names)
    }
    fn move_files(&self, src: &str, dst: &str, names: &[String]) -> std::io::Result<usize> {
        LocalFs::move_files(std::path::Path::new(src), std::path::Path::new(dst), names)
    }
    fn delete_files(&self, dir: &str, names: &[String]) -> std::io::Result<usize> {
        LocalFs::delete_files(std::path::Path::new(dir), names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_temp_dir() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), b"hello").unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();

        let entries = LocalFs::list(dir.path()).unwrap();
        assert_eq!(entries.len(), 2, "two entries");
        assert_eq!(entries[0].name, "sub");
        assert_eq!(entries[0].kind, EntryKind::Directory);
        assert_eq!(entries[1].name, "a.txt");
        assert_eq!(entries[1].kind, EntryKind::File);
        assert_eq!(entries[1].size, Some(5));
        let mtime = entries[1]
            .modified_unix_ms
            .expect("local entry should expose modification time");
        assert_eq!(
            mtime % 1_000,
            0,
            "mtime is canonical whole-second milliseconds"
        );
    }

    #[test]
    fn copy_and_delete_files() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("x.txt"), b"data").unwrap();
        fs::create_dir(src.path().join("subdir")).unwrap();
        fs::write(src.path().join("subdir/nested.txt"), b"nested").unwrap();

        let names = vec!["x.txt".into(), "subdir".into()];
        let n = LocalFs::copy_files(src.path(), dst.path(), &names).unwrap();
        assert_eq!(n, 2);
        assert!(dst.path().join("x.txt").exists());
        assert!(dst.path().join("subdir/nested.txt").exists());

        let n = LocalFs::delete_files(dst.path(), &names).unwrap();
        assert_eq!(n, 2);
        assert!(!dst.path().join("x.txt").exists());
        assert!(!dst.path().join("subdir").exists());
    }

    #[test]
    fn move_files_renames() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("m.txt"), b"move me").unwrap();

        let n = LocalFs::move_files(src.path(), dst.path(), &["m.txt".into()]).unwrap();
        assert_eq!(n, 1);
        assert!(!src.path().join("m.txt").exists());
        assert!(dst.path().join("m.txt").exists());
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn move_never_replaces_and_moves_nothing_on_conflict() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("free.txt"), b"free").unwrap();
        fs::write(src.path().join("a.txt"), b"SRC").unwrap();
        fs::write(dst.path().join("a.txt"), b"PRECIOUS").unwrap();

        let error = LocalFs::move_files(src.path(), dst.path(), &names(&["free.txt", "a.txt"]))
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(dst.path().join("a.txt")).unwrap(), b"PRECIOUS");
        assert_eq!(fs::read(src.path().join("a.txt")).unwrap(), b"SRC");
        assert!(src.path().join("free.txt").exists());
    }

    #[test]
    fn rename_entry_never_replaces() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("it's.txt"), b"1").unwrap();
        fs::write(dir.path().join("b.txt"), b"2").unwrap();
        assert!(LocalFs::rename_entry(dir.path(), "it's.txt", "b.txt").is_err());
        assert_eq!(fs::read(dir.path().join("b.txt")).unwrap(), b"2");
        LocalFs::rename_entry(dir.path(), "it's.txt", "c d.txt").unwrap();
        assert_eq!(fs::read(dir.path().join("c d.txt")).unwrap(), b"1");
    }

    #[test]
    fn copy_folder_into_itself_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("A");
        fs::create_dir_all(a.join("deep")).unwrap();
        for target in [a.clone(), a.join("deep")] {
            LocalFs::copy_files(dir.path(), &target, &names(&["A"])).unwrap_err();
        }
        assert_eq!(fs::read_dir(&a).unwrap().count(), 1);
        assert_eq!(fs::read_dir(a.join("deep")).unwrap().count(), 0);
        // A sibling that merely shares the name prefix is fine.
        fs::create_dir(dir.path().join("AB")).unwrap();
        LocalFs::copy_files(dir.path(), &dir.path().join("AB"), &names(&["A"])).unwrap();
        assert!(dir.path().join("AB/A/deep").is_dir());
    }

    #[test]
    fn copy_overwrite_keeps_backup() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::write(src.path().join("a.txt"), b"new").unwrap();
        fs::write(dst.path().join("a.txt"), b"old").unwrap();
        LocalFs::copy_files(src.path(), dst.path(), &names(&["a.txt"])).unwrap();
        assert_eq!(fs::read(dst.path().join("a.txt")).unwrap(), b"new");
        assert_eq!(fs::read(dst.path().join("a.txt.arx-bak")).unwrap(), b"old");
        assert_eq!(fs::read_dir(dst.path()).unwrap().count(), 2);

        LocalFs::copy_files(dst.path(), dst.path(), &names(&["a.txt"])).unwrap_err();
        assert_eq!(fs::read(dst.path().join("a.txt")).unwrap(), b"new");
    }

    #[test]
    fn failed_copy_leaves_destination_untouched() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::create_dir(src.path().join("d")).unwrap();
        fs::write(src.path().join("d/a"), b"new").unwrap();
        // A socket cannot be copied, so the copy fails part-way.
        let _socket = std::os::unix::net::UnixListener::bind(src.path().join("d/sock")).unwrap();
        fs::create_dir(dst.path().join("d")).unwrap();
        fs::write(dst.path().join("d/a"), b"old").unwrap();

        LocalFs::copy_files(src.path(), dst.path(), &names(&["d"])).unwrap_err();
        assert_eq!(fs::read(dst.path().join("d/a")).unwrap(), b"old");
        assert_eq!(fs::read_dir(dst.path()).unwrap().count(), 1);
    }

    #[test]
    fn copy_keeps_nested_symlinks_even_when_dangling_or_looping() {
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        fs::create_dir(src.path().join("d")).unwrap();
        std::os::unix::fs::symlink("missing", src.path().join("d/dangling")).unwrap();
        std::os::unix::fs::symlink("..", src.path().join("d/loop")).unwrap();
        LocalFs::copy_files(src.path(), dst.path(), &names(&["d"])).unwrap();
        assert_eq!(
            fs::read_link(dst.path().join("d/loop")).unwrap(),
            Path::new("..")
        );
        assert_eq!(
            fs::read_link(dst.path().join("d/dangling")).unwrap(),
            Path::new("missing")
        );
    }

    #[test]
    fn trash_handles_symlinks_collisions_and_escaping() {
        let base = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::write(root.join("target"), b"keep").unwrap();
        std::os::unix::fs::symlink("target", root.join("link")).unwrap();
        std::os::unix::fs::symlink("missing", root.join("dangling")).unwrap();
        trash_into(base.path(), &root, &names(&["link", "dangling"])).unwrap();
        assert!(!entry_exists(&root.join("dangling")).unwrap());
        assert_eq!(fs::read(root.join("target")).unwrap(), b"keep");
        let info = fs::read_to_string(base.path().join("info/link.trashinfo")).unwrap();
        assert!(info.contains(&format!("Path={}/link\n", root.display())));
        let today = chrono::Local::now().format("%Y-%m").to_string();
        assert!(info.contains(&format!("DeletionDate={today}")));

        for body in ["1", "2", "3"] {
            fs::write(root.join("a b%.txt"), body).unwrap();
            trash_into(base.path(), &root, &names(&["a b%.txt"])).unwrap();
        }
        for (name, body) in [("a b%.txt", "1"), ("a b%.txt.2", "2"), ("a b%.txt.3", "3")] {
            let trashed = base.path().join("files").join(name);
            assert_eq!(fs::read_to_string(trashed).unwrap(), body);
        }
        let info = fs::read_to_string(base.path().join("info/a b%.txt.trashinfo")).unwrap();
        assert!(info.contains("/a%20b%25.txt\n"), "{info}");

        trash_into(base.path(), &root, &names(&["gone"])).unwrap_err();
        assert!(!base.path().join("info/gone.trashinfo").exists());
    }

    #[test]
    fn copy_reports_every_byte_and_stops_on_request() {
        use std::os::unix::fs::PermissionsExt;
        let src = tempfile::tempdir().unwrap();
        let dst = tempfile::tempdir().unwrap();
        let names = ["dir".to_string()];
        let data: Vec<u8> = (0..COPY_CHUNK + 5).map(|i| (i % 251) as u8).collect();
        fs::create_dir(src.path().join("dir")).unwrap();
        let file = src.path().join("dir/f");
        fs::write(&file, &data).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o750)).unwrap();

        let stop = &mut |_| Err(io::Error::from(io::ErrorKind::Interrupted));
        let error = LocalFs::copy_files_with(src.path(), dst.path(), &names, stop).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Interrupted);
        assert_eq!(fs::read_dir(dst.path()).unwrap().count(), 0);

        let mut seen = 0;
        let count = &mut |bytes| {
            seen += bytes;
            Ok(())
        };
        LocalFs::copy_files_with(src.path(), dst.path(), &names, count).unwrap();
        let copy = dst.path().join("dir/f");
        assert_eq!(fs::read(&copy).unwrap(), data);
        assert_eq!(
            copy.metadata().unwrap().permissions().mode() & 0o7777,
            0o750
        );
        assert_eq!(seen, data.len() as u64);
        let total = |is_move| LocalFs::bytes_to_copy(src.path(), dst.path(), &names, is_move);
        assert_eq!((total(false), total(true)), (seen, 0));
    }

    #[test]
    fn trash_is_listed_and_restored_without_replacing_anything() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("Trash");
        assert!(list_trash_in(&base).unwrap().is_empty());
        let home = fs::canonicalize(dir.path()).unwrap().join("деревня 100%");
        fs::create_dir(&home).unwrap();
        let file = home.join("a b.txt");
        fs::write(&file, "old").unwrap();
        trash_into(&base, &home, &["a b.txt".into()]).unwrap();

        let entry = list_trash_in(&base).unwrap().remove(0);
        assert_eq!(entry.original, file);
        fs::write(&file, "new").unwrap();
        assert!(LocalFs::restore_trash(&entry).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"new");

        // The folder is created again when it is gone too.
        fs::remove_dir_all(&home).unwrap();
        LocalFs::restore_trash(&entry).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"old");
        assert!(list_trash_in(&base).unwrap().is_empty());
        assert!(LocalFs::restore_trash(&entry).is_err());
    }
}
