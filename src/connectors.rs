//! Where umfula finds its helper programs (`umfula-snap`, `umfula-matter`, `umfula-conv`).
//!
//! In this order:
//! 1. `UMFULA_CONNECTORS=<folder>`, when set (for `umfula-snap` also `UMFULA_SNAP=<file>`, see
//!    `outputs/snapshot.rs`);
//! 2. the folder `umfula` itself is in, when the helper is there (the release archives unpack all
//!    programs into one folder);
//! 3. `/usr/local/libexec/umfula/bin` (the Docker image and the documented Linux install).

use std::path::{Path, PathBuf};

/// Where the Docker image and a Linux install keep the helpers.
pub const DEFAULT_DIR: &str = "/usr/local/libexec/umfula/bin";

/// The helper `name` (without `.exe`): the file to start, which may not exist (the helper is optional).
pub fn path(name: &str) -> PathBuf {
    let exe_dir = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf));
    find(name, std::env::var_os("UMFULA_CONNECTORS").map(PathBuf::from), exe_dir)
}

fn find(name: &str, env_dir: Option<PathBuf>, exe_dir: Option<PathBuf>) -> PathBuf {
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    if let Some(dir) = env_dir {
        return dir.join(file);
    }
    if let Some(p) = exe_dir.map(|d| d.join(&file)).filter(|p| p.is_file()) {
        return p;
    }
    Path::new(DEFAULT_DIR).join(file)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_wins_then_exe_dir_then_default() {
        let dir = std::env::temp_dir().join(format!("umfula-connectors-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = format!("umfula-snap{}", std::env::consts::EXE_SUFFIX);
        std::fs::write(dir.join(&file), b"").unwrap();

        assert_eq!(find("umfula-snap", Some("/x".into()), Some(dir.clone())), Path::new("/x").join(&file));
        assert_eq!(find("umfula-snap", None, Some(dir.clone())), dir.join(&file));
        // Not next to umfula: the default folder, even though the file is missing there.
        let matter = format!("umfula-matter{}", std::env::consts::EXE_SUFFIX);
        assert_eq!(find("umfula-matter", None, Some(dir.clone())), Path::new(DEFAULT_DIR).join(&matter));

        std::fs::remove_dir_all(&dir).unwrap();
    }
}
