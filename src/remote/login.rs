//! Password login. OpenSSH itself asks in the user's terminal, for a password,
//! a key passphrase, a one-time code or a new host key, and keeps the connection
//! open in the background. ARX never sees the secret: its later `ssh` calls
//! only reuse that connection.

use std::collections::BTreeSet;
use std::io;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;

use crate::process::ProcessService;

struct Logins {
    /// Private folder (mode 0700) with one socket per connection.
    dir: tempfile::TempDir,
    aliases: BTreeSet<String>,
}

static LOGINS: Mutex<Option<Logins>> = Mutex::new(None);

fn socket(dir: &std::path::Path) -> String {
    format!("-oControlPath={}/%C", dir.display())
}

/// Options that reuse the connection of a login made here. Empty for every
/// other host, so the user's own ControlPath setting stays in force.
pub(crate) fn session_args(alias: &str) -> Vec<String> {
    let logins = LOGINS.lock().unwrap_or_else(|e| e.into_inner());
    match logins.as_ref() {
        Some(logins) if logins.aliases.contains(alias) => {
            vec!["-oControlMaster=no".into(), socket(logins.dir.path())]
        }
        _ => Vec::new(),
    }
}

/// Log in to `alias`. The caller must have released the terminal.
pub async fn login(alias: &str) -> io::Result<bool> {
    super::validate_ssh_alias(alias)?;
    let dir: PathBuf = {
        let mut logins = LOGINS.lock().unwrap_or_else(|e| e.into_inner());
        match logins.as_ref() {
            Some(logins) => logins.dir.path().into(),
            None => {
                // Not TMPDIR: a socket path may only be about 100 bytes long.
                let dir = tempfile::Builder::new()
                    .prefix("arx-ssh-")
                    .tempdir_in("/tmp")?;
                let path = dir.path().into();
                let aliases = BTreeSet::new();
                *logins = Some(Logins { dir, aliases });
                path
            }
        }
    };
    // Ctrl+C at the prompt reaches the whole process group; it must stop ssh,
    // not ARX.
    let _ctrl_c = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())?;
    let args = [
        "-fN",
        "-oControlMaster=yes",
        // Ends by itself an hour after the last use if ARX was killed.
        "-oControlPersist=1h",
        "-oConnectTimeout=10",
        &socket(&dir),
        alias,
    ]
    .map(String::from);
    let done = ProcessService::status("ssh", &args, None).await?.success();
    if done && let Some(logins) = LOGINS.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        logins.aliases.insert(alias.to_string());
    }
    Ok(done)
}

/// Close every connection opened by [`login`].
pub fn close_logins() {
    let Some(logins) = LOGINS.lock().unwrap_or_else(|e| e.into_inner()).take() else {
        return;
    };
    for alias in &logins.aliases {
        let _ = Command::new("ssh")
            .args(["-O", "exit", &socket(logins.dir.path()), alias])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}
