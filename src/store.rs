//! Saves the streams adopted from the status page, so they survive a restart.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Context;

use crate::config::StreamConfig;

const FILE: &str = "adopted.json";

pub fn load(dir: &Path) -> anyhow::Result<BTreeMap<String, StreamConfig>> {
    let path = dir.join(FILE);
    match std::fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Writes the whole set. The file holds camera passwords, so it is created
/// readable by the owner only.
pub fn save(dir: &Path, streams: &BTreeMap<String, StreamConfig>) -> anyhow::Result<()> {
    write_private(dir, FILE, &serde_json::to_vec_pretty(streams)?)
}

/// Writes `dir/file` readable by the owner only, replaced in one step.
pub fn write_private(dir: &Path, file: &str, bytes: &[u8]) -> anyhow::Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dir.join(format!("{file}.tmp"));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut f = options.open(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, dir.join(file))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let dir = std::env::temp_dir().join(format!("umfula-store-{}", std::process::id()));
        assert!(load(&dir).unwrap().is_empty());
        let mut m = BTreeMap::new();
        m.insert("cam".to_string(), StreamConfig::with_source("rtsp://u:p@192.0.2.1:554/ch0".into()));
        save(&dir, &m).unwrap();
        let back = load(&dir).unwrap();
        assert_eq!(back["cam"].source, "rtsp://u:p@192.0.2.1:554/ch0");
        assert!(back["cam"].on_demand);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
