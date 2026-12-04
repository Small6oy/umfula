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
    /// Config-file streams that are set aside because a page-managed stream
    /// stands in for them (replaced by a camera, or edited on the page):
    /// config name -> the page stream's name. Removing the page stream brings
    /// the config-file one back.
    #[serde(default, deserialize_with = "replaced_compat")]
    pub replaced: BTreeMap<String, String>,
    /// Streams adopted from a discovered camera: stream name -> camera
    /// instance. Their address comes from the camera, so it is not editable.
    #[serde(default)]
    pub origins: BTreeMap<String, String>,
    /// Names given on the page to RTSP sources: host -> label.
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    /// Names given on the page to clients that just connect: address and
    /// program (`ip\nuser agent`) -> label.
    #[serde(default)]
    pub client_labels: BTreeMap<String, String>,
    /// What clients that just connect accept (`ip\nuser agent` -> format
    /// spec such as `h265.aac`); missing = the stream as it is.
    #[serde(default)]
    pub client_formats: BTreeMap<String, String>,
    /// The same for one stream of such a client (`ip\nuser agent\nstream`
    /// -> format spec). It wins over `client_formats`; an empty spec means
    /// this stream goes out as it is whatever the client-wide choice says.
    #[serde(default)]
    pub client_stream_formats: BTreeMap<String, String>,
    /// Groups of added clients on the page (client id -> group name), e.g. every
    /// Matter camera that Home Assistant uses under "Home Assistant". Display only:
    /// each client keeps its own output and pairing.
    #[serde(default)]
    pub client_groups: BTreeMap<String, String>,
    /// Streams known to show a discovered camera through another route
    /// (a restreamer): stream name -> camera instance name.
    #[serde(default)]
    pub links: BTreeMap<String, String>,
    /// Motion source per stream (`motion::Choice::spec`); missing = auto.
    #[serde(default)]
    pub motion: BTreeMap<String, String>,
}

/// A client key (address and program, with or without a stream) and what it accepts.
pub type PeerWants = Vec<(String, crate::convert::Want)>;

impl Saved {
    /// What clients that just connect accept, for `Hub::set_wants`: per
    /// client, and per client and stream.
    pub fn peer_wants(&self) -> (PeerWants, PeerWants) {
        let read = |m: &BTreeMap<String, String>| {
            m.iter().filter_map(|(k, f)| crate::convert::Want::parse(f).ok().map(|w| (k.clone(), w))).collect()
        };
        (read(&self.client_formats), read(&self.client_stream_formats))
    }
}

/// 0.3 and 0.4 saved `replaced` as a list of names (same name on both sides).
fn replaced_compat<'de, D: serde::Deserializer<'de>>(d: D) -> Result<BTreeMap<String, String>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Either {
        List(BTreeSet<String>),
        Map(BTreeMap<String, String>),
    }
    Ok(match Either::deserialize(d)? {
        Either::List(names) => names.into_iter().map(|n| (n.clone(), n)).collect(),
        Either::Map(map) => map,
    })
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
        saved.replaced.insert("cam".into(), "cam2".into());
        saved.links.insert("old".into(), "camera-1".into());
        save(&dir, &saved).unwrap();
        let back = load(&dir).unwrap();
        assert_eq!(back.streams["cam"].source, "rtsp://u:p@192.0.2.1:554/ch0");
        assert!(back.streams["cam"].on_demand);
        assert_eq!(back.replaced["cam"], "cam2");
        assert_eq!(back.links["old"], "camera-1");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn loads_older_formats() {
        let old: Saved = serde_json::from_str(r#"{"streams":{},"replaced":["a","b"],"links":{}}"#).unwrap();
        assert_eq!(old.replaced["a"], "a");
        assert_eq!(old.replaced.len(), 2);
        assert!(old.origins.is_empty());
    }
}
