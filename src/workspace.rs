use arx::app::AppState;
use arx::vfs::Location;
use serde::{Deserialize, Serialize};
use std::io;
use std::path::{Path, PathBuf};

/// What Ctrl+S remembers and `arx --restore` brings back.
#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Workspace {
    left: Location,
    right: Location,
    panel_ratio: u16,
}

impl Workspace {
    pub fn apply(self, state: &mut AppState) {
        state.left.location = self.left;
        state.right.location = self.right;
        state.panel_ratio = self.panel_ratio.clamp(10, 90);
    }
}

/// `~/.local/share/arx/workspace.json`
fn workspace_path() -> io::Result<PathBuf> {
    dirs::data_dir()
        .map(|dir| dir.join("arx").join("workspace.json"))
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no data directory"))
}

pub fn save_workspace(state: &AppState) -> io::Result<()> {
    save_to(&workspace_path()?, state)
}

pub fn load_workspace() -> io::Result<Workspace> {
    load_from(&workspace_path()?)
}

fn save_to(path: &Path, state: &AppState) -> io::Result<()> {
    let json = serde_json::to_string_pretty(&Workspace {
        left: state.left.location.clone(),
        right: state.right.location.clone(),
        panel_ratio: state.panel_ratio,
    })?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, json)
}

fn load_from(path: &Path) -> io::Result<Workspace> {
    Ok(serde_json::from_str(&std::fs::read_to_string(path)?)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saved_workspace_comes_back_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("arx/workspace.json");
        assert_eq!(
            load_from(&path).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );

        let mut saved = AppState::default();
        saved.left.location = Location::Archive {
            archive: "/tmp/a b.tgz".into(),
            inner_path: "sub".into(),
        };
        saved.right.location = Location::S3 {
            target: "aws".into(),
            bucket: Some("b".into()),
            prefix: "x//y/".into(),
        };
        saved.panel_ratio = 70;
        save_to(&path, &saved).unwrap();

        let mut state = AppState::default();
        load_from(&path).unwrap().apply(&mut state);
        assert_eq!(state.left.location, saved.left.location);
        assert_eq!(state.right.location, saved.right.location);
        assert_eq!(state.panel_ratio, 70);

        std::fs::write(&path, "{}").unwrap();
        assert!(load_from(&path).is_err());
    }
}
