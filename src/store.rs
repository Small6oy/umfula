//! Saves what was set up from the status page, so it survives a restart.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::Context;
use serde::{Deserialize, Serialize};

use crate::config::StreamConfig;

const FILE: &str = "adopted.json";

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Saved {
    /// Adopted streams by name.
    #[serde(default)]
    pub streams: BTreeMap<String, StreamConfig>,
    /// Adopted streams that took over a name from the config file. Removing
    /// one brings the config-file stream back.
    #[serde(default)]
    pub replaced: BTreeSet<String>,
    /// Streams known to show a discovered camera through another route
    /// (a restreamer): stream name -> camera instance name.
    #[serde(default)]
    pub links: BTreeMap<String, String>,
}

pub fn load(dir: &Path) -> anyhow::Result<Saved> {
    let path = dir.join(FILE);
    match std::fs::read(&path) {
        Ok(bytes) => {
            // 0.2 wrote just the streams, as a bare map.
            if let Ok(streams) = serde_json::from_slice::<BTreeMap<String, StreamConfig>>(&bytes) {
                return Ok(Saved { streams, ..Saved::default() });
            }
            serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Saved::default()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Writes everything. The file holds camera passwords, so it is created
/// readable by the owner only.
pub fn save(dir: &Path, saved: &Saved) -> anyhow::Result<()> {
    write_private(dir, FILE, &serde_json::to_vec_pretty(saved)?)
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
        assert!(load(&dir).unwrap().streams.is_empty());
        let mut saved = Saved::default();
        saved
            .streams
            .insert("cam".into(), StreamConfig::with_source("rtsp://u:p@192.0.2.1:554/ch0".into()));
        saved.replaced.insert("cam".into());
        saved.links.insert("old".into(), "camera-1".into());
        save(&dir, &saved).unwrap();
        let back = load(&dir).unwrap();
        assert_eq!(back.streams["cam"].source, "rtsp://u:p@192.0.2.1:554/ch0");
        assert!(back.streams["cam"].on_demand);
        assert!(back.replaced.contains("cam"));
        assert_eq!(back.links["old"], "camera-1");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
