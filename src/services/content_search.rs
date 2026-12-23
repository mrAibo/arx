use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::process::Stdio;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;

use crate::app::PickTarget;
use crate::vfs::CancellationFlag;

const MAX_MATCHES: usize = 1000;

pub struct ContentSearch;

impl ContentSearch {
    /// Every line below `dir` that contains `text`, ignoring case. `text` is
    /// plain text, not a pattern; binary files are skipped. The flag says that
    /// the list was cut.
    pub async fn run(
        dir: &Path,
        text: &str,
        cancel: &CancellationFlag,
    ) -> io::Result<(Vec<(String, PickTarget)>, bool)> {
        let mut child = Command::new("grep")
            .args(["-rnIiF", "--null", "-e", text, "--", "."])
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("grep output was not piped"))?;
        let mut stdout = BufReader::new(stdout);
        let mut rows = Vec::new();
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = tokio::select! {
                read = stdout.read_until(b'\n', &mut line) => read?,
                () = cancel.cancelled() => return Ok((rows, true)),
            };
            if read == 0 {
                break;
            }
            if rows.len() == MAX_MATCHES {
                return Ok((rows, true));
            }
            rows.extend(parse_match(dir, &line));
        }
        // 1 is "nothing found"; 2 also covers single unreadable files.
        match child.wait().await?.code() {
            Some(0 | 1) => Ok((rows, false)),
            _ if !rows.is_empty() => Ok((rows, false)),
            _ => Err(io::Error::other("grep could not search this folder")),
        }
    }
}

/// `./path\0line:text\n`
fn parse_match(dir: &Path, line: &[u8]) -> Option<(String, PickTarget)> {
    let end = line.iter().position(|byte| *byte == 0)?;
    let path = line[..end].strip_prefix(b"./").unwrap_or(&line[..end]);
    let path = Path::new(OsStr::from_bytes(path));
    let shown: String = String::from_utf8_lossy(&line[end + 1..])
        .trim_end()
        .chars()
        .take(200)
        .collect();
    let label = format!("{}:{shown}", path.display());
    Some((label, PickTarget::Show(dir.join(path))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn finds_plain_text_in_nested_files_only() {
        let dir = tempfile::tempdir().unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("a:1 b.txt"), "x\nhere is A.B (really)\n").unwrap();
        std::fs::write(dir.path().join("no.txt"), "aXb").unwrap();
        std::fs::write(dir.path().join("bin"), b"\0a.b").unwrap();

        let cancel = CancellationFlag::default();
        let found = ContentSearch::run(dir.path(), "a.b (", &cancel).await;
        let row = (
            "sub/a:1 b.txt:2:here is A.B (really)".to_string(),
            PickTarget::Show(sub.join("a:1 b.txt")),
        );
        assert_eq!(found.unwrap(), (vec![row], false));

        // Text that looks like an option is still text.
        let none = ContentSearch::run(dir.path(), "--help", &cancel).await;
        assert_eq!(none.unwrap(), (vec![], false));
    }

    #[tokio::test]
    async fn a_long_result_is_cut_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "x\n".repeat(MAX_MATCHES + 1)).unwrap();
        let cancel = CancellationFlag::default();
        let (rows, cut) = ContentSearch::run(dir.path(), "x", &cancel).await.unwrap();
        assert_eq!((rows.len(), cut), (MAX_MATCHES, true));
    }
}
