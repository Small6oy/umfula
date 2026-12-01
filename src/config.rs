//! Configuration file (TOML).

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, bail};
use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub rtsp: RtspConfig,
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub streams: BTreeMap<String, StreamConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RtspConfig {
    /// Address the RTSP server listens on.
    #[serde(default = "default_rtsp_listen")]
    pub listen: String,
    /// A client that accepts no data for this long is dropped.
    #[serde(default = "default_write_timeout")]
    pub write_timeout_secs: u64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    /// Address of the status page and JSON API. Empty turns it off.
    #[serde(default = "default_http_listen")]
    pub listen: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StreamConfig {
    /// Source RTSP URL. May hold `user:password@`; they are never logged.
    pub source: String,
    /// Connect to the source only while a client is watching.
    #[serde(default = "default_true")]
    pub on_demand: bool,
    /// How long an on-demand source stays connected after the last client left.
    #[serde(default = "default_idle")]
    pub idle_secs: u64,
    /// `tcp` (default) or `udp` towards the source.
    #[serde(default = "default_transport")]
    pub transport: String,
    /// Reconnect when the source sends nothing for this long.
    #[serde(default = "default_stall")]
    pub stall_secs: u64,
    /// Frames buffered per client before a slow client starts losing frames.
    #[serde(default = "default_queue")]
    pub queue_frames: usize,
}

fn default_rtsp_listen() -> String {
    "0.0.0.0:8554".into()
}
fn default_http_listen() -> String {
    "0.0.0.0:8555".into()
}
fn default_write_timeout() -> u64 {
    10
}
fn default_true() -> bool {
    true
}
fn default_idle() -> u64 {
    15
}
fn default_transport() -> String {
    "tcp".into()
}
fn default_stall() -> u64 {
    10
}
fn default_queue() -> usize {
    256
}

impl Default for RtspConfig {
    fn default() -> Self {
        Self {
            listen: default_rtsp_listen(),
            write_timeout_secs: default_write_timeout(),
        }
    }
}

impl Default for HttpConfig {
    fn default() -> Self {
        Self {
            listen: default_http_listen(),
        }
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("in config {}", path.display()))
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let cfg: Config = toml::from_str(text)?;
        for (name, s) in &cfg.streams {
            if name.is_empty()
                || !name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
            {
                bail!("stream name {name:?}: use letters, digits, '-', '_' and '.' only");
            }
            let url = url::Url::parse(&s.source)
                .with_context(|| format!("stream {name}: source is not a URL"))?;
            if url.scheme() != "rtsp" {
                bail!("stream {name}: source must be an rtsp:// URL");
            }
            if !matches!(s.transport.as_str(), "tcp" | "udp") {
                bail!("stream {name}: transport must be \"tcp\" or \"udp\"");
            }
            if s.queue_frames < 16 {
                bail!("stream {name}: queue_frames must be at least 16");
            }
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_streams() {
        let cfg = Config::parse(
            r#"
            [streams.front]
            source = "rtsp://user:pw@192.0.2.1/ch0"
            [streams.back]
            source = "rtsp://192.0.2.2/ch0"
            on_demand = false
            "#,
        )
        .unwrap();
        assert_eq!(cfg.rtsp.listen, "0.0.0.0:8554");
        assert!(cfg.streams["front"].on_demand);
        assert!(!cfg.streams["back"].on_demand);
    }

    #[test]
    fn rejects_bad_names_and_urls() {
        assert!(Config::parse("[streams.\"a/b\"]\nsource = \"rtsp://h/x\"").is_err());
        assert!(Config::parse("[streams.a]\nsource = \"http://h/x\"").is_err());
        assert!(Config::parse("[streams.a]\nsource = \"rtsp://h/x\"\nbogus = 1").is_err());
    }
}
