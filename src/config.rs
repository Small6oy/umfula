//! Configuration file (TOML).

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, bail};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub rtsp: RtspConfig,
    #[serde(default)]
    pub http: HttpConfig,
    #[serde(default)]
    pub discovery: DiscoveryConfig,
    /// A writable folder. Streams adopted from the status page are saved
    /// here; without it, adopting is turned off.
    #[serde(default)]
    pub data_dir: Option<std::path::PathBuf>,
    #[serde(default)]
    pub streams: BTreeMap<String, StreamConfig>,
    /// Where motion comes from for HomeKit (see `motion.rs`).
    #[serde(default)]
    pub motion: MotionConfig,
}

/// `[motion]`: where umfula takes motion from. Nothing connects until a
/// connector asks for motion.
#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct MotionConfig {
    /// MQTT broker the cameras publish their detections on:
    /// `mqtt://[user:password@]host[:port]` (user and password percent-encoded
    /// like in an rtsp:// URL), or the older `host:port`, which logs in anonymously.
    #[serde(default)]
    pub mqtt: Option<String>,
    /// The detections topic, `{camera}` = the camera's name
    /// (default `thingino/{camera}/detections`).
    #[serde(default)]
    pub topic: Option<String>,
    /// Frigate's API without login: `http://<frigate>:5000`, or an https
    /// proxy in front of it (`https://frigate.example`; its CA must be trusted,
    /// e.g. through SSL_CERT_FILE).
    #[serde(default)]
    pub frigate: Option<String>,
}

/// Where `[motion] mqtt` points: host, port and the optional login.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MqttBroker {
    pub host: String,
    pub port: u16,
    pub login: Option<(String, String)>,
}

impl MqttBroker {
    /// `mqtt://[user[:password]@]host[:port]`, or the older bare `host[:port]`
    /// (no login; a port that doesn't parse means 1883, as it always did).
    pub fn parse(s: &str) -> Result<Self, String> {
        const USAGE: &str = "use mqtt://[user:password@]host[:port]";
        if !s.contains("://") {
            let (host, port) = match s.rsplit_once(':') {
                Some((h, p)) => (h, p.parse().unwrap_or(1883)),
                None => (s, 1883),
            };
            if host.is_empty() {
                return Err(USAGE.into());
            }
            return Ok(Self { host: host.into(), port, login: None });
        }
        let url = url::Url::parse(s).map_err(|_| USAGE.to_string())?;
        match url.scheme() {
            "mqtt" => {}
            "mqtts" => return Err("mqtts:// (TLS) is not supported; use mqtt://".into()),
            _ => return Err(USAGE.into()),
        }
        let host = url.host_str().filter(|h| !h.is_empty()).ok_or_else(|| USAGE.to_string())?;
        let login = (!url.username().is_empty()).then(|| {
            (
                crate::rtspc::urlencoding_decode(url.username()),
                crate::rtspc::urlencoding_decode(url.password().unwrap_or("")),
            )
        });
        Ok(Self { host: host.trim_matches(['[', ']']).into(), port: url.port().unwrap_or(1883), login })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryConfig {
    /// Look for cameras on the local network: Thingino cameras over mDNS
    /// (`_thingino._tcp`), and ONVIF cameras when `onvif` is on too.
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Also look for ONVIF cameras (WS-Discovery).
    #[serde(default = "default_true")]
    pub onvif: bool,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self { enabled: true, onvif: true }
    }
}

impl StreamConfig {
    /// A stream with default settings.
    pub fn with_source(source: String) -> Self {
        Self {
            source,
            on_demand: default_true(),
            idle_secs: default_idle(),
            transport: default_transport(),
            stall_secs: default_stall(),
            queue_frames: default_queue(),
            key_frame_cache: default_true(),
            key_frame_cache_max_secs: default_key_cache_age(),
            request_key_frames: default_true(),
        }
    }
}

/// True for names umfula accepts for a stream.
pub fn valid_stream_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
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
    /// The RTSP port clients use, when it differs from `listen` (a Docker
    /// port mapping). Only used to show play URLs on the status page.
    #[serde(default)]
    pub public_port: Option<u16>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HttpConfig {
    /// Address of the status page and JSON API. Empty turns it off.
    #[serde(default = "default_http_listen")]
    pub listen: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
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
    /// Keep the video since the last key frame, so a new client gets a
    /// picture at once instead of waiting for the camera's next key frame.
    #[serde(default = "default_true")]
    pub key_frame_cache: bool,
    /// The oldest cached key frame a new live client is started from, in
    /// seconds. Past this it waits for the next key frame instead, so a live
    /// view starts at most this far behind (players pace by timestamps and do
    /// not catch up). 0 = no limit. HLS always takes the cache (it makes the
    /// first segment at once).
    #[serde(default = "default_key_cache_age")]
    pub key_frame_cache_max_secs: f64,
    /// When a new client would have to wait for the camera's next key frame,
    /// ask the camera for one now: a short session of its own (PLAY), which
    /// Thingino cameras answer with a key frame. Stops by itself for a camera
    /// that does not answer that way.
    /// Written only when off, so a saved stream still loads in a version
    /// without this setting.
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub request_key_frames: bool,
}

impl StreamConfig {
    /// `key_frame_cache_max_secs` as a limit; None = no limit.
    pub fn key_cache_max_age(&self) -> Option<Duration> {
        let s = self.key_frame_cache_max_secs;
        (s.is_finite() && s > 0.0).then(|| Duration::from_secs_f64(s))
    }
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
fn is_true(b: &bool) -> bool {
    *b
}

fn default_key_cache_age() -> f64 {
    4.0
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
            public_port: None,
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

impl RtspConfig {
    /// The port to show in play URLs.
    pub fn shown_port(&self) -> u16 {
        self.public_port
            .or_else(|| self.listen.rsplit(':').next()?.parse().ok())
            .unwrap_or(8554)
    }
}

impl Config {
    pub fn load(path: &Path) -> anyhow::Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        let mut cfg = Self::parse(&text).with_context(|| format!("in config {}", path.display()))?;
        cfg.data_dir = cfg.data_dir.map(|d| absolute_data_dir(path, d)).transpose()?;
        Ok(cfg)
    }

    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let cfg: Config = toml::from_str(text)?;
        if let Some(m) = &cfg.motion.mqtt {
            MqttBroker::parse(m).map_err(|e| anyhow::anyhow!("motion.mqtt: {e}"))?;
        }
        for (name, s) in &cfg.streams {
            if !valid_stream_name(name) {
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

/// A relative `data_dir` (`data_dir = "data"`, as in the release archives) is relative to the config file's folder,
/// made absolute here: helper programs run in their client's own folder, and a service may start umfula elsewhere.
fn absolute_data_dir(config: &Path, dir: std::path::PathBuf) -> anyhow::Result<std::path::PathBuf> {
    if dir.is_absolute() {
        return Ok(dir);
    }
    let base = config.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    std::path::absolute(base.join(&dir)).with_context(|| format!("data_dir {}", dir.display()))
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
    fn mqtt_broker_forms() {
        let b = |h: &str, p, l: Option<(&str, &str)>| MqttBroker {
            host: h.into(),
            port: p,
            login: l.map(|(u, w)| (u.into(), w.into())),
        };
        // The older forms keep their meaning.
        assert_eq!(MqttBroker::parse("192.0.2.5:1884").unwrap(), b("192.0.2.5", 1884, None));
        assert_eq!(MqttBroker::parse("broker.lan").unwrap(), b("broker.lan", 1883, None));
        assert_eq!(MqttBroker::parse("broker.lan:abc").unwrap(), b("broker.lan", 1883, None));
        // URLs, with and without a login.
        assert_eq!(MqttBroker::parse("mqtt://h").unwrap(), b("h", 1883, None));
        assert_eq!(MqttBroker::parse("mqtt://u:p%40w@h:1884").unwrap(), b("h", 1884, Some(("u", "p@w"))));
        assert_eq!(MqttBroker::parse("mqtt://u@h").unwrap(), b("h", 1883, Some(("u", ""))));
        assert!(MqttBroker::parse("mqtts://h").unwrap_err().contains("TLS"));
        assert!(MqttBroker::parse("http://h").is_err());
        assert!(MqttBroker::parse("mqtt://").is_err());
        assert!(Config::parse("[motion]\nmqtt = \"mqtt://u:p@h\"").is_ok());
        assert!(Config::parse("[motion]\nmqtt = \"192.0.2.5:1883\"").is_ok());
        assert!(Config::parse("[motion]\nmqtt = \"mqtts://h\"").is_err());
    }

    #[test]
    fn rejects_bad_names_and_urls() {
        assert!(Config::parse("[streams.\"a/b\"]\nsource = \"rtsp://h/x\"").is_err());
        assert!(Config::parse("[streams.a]\nsource = \"http://h/x\"").is_err());
        assert!(Config::parse("[streams.a]\nsource = \"rtsp://h/x\"\nbogus = 1").is_err());
    }

    #[test]
    fn request_key_frames_is_saved_only_when_off() {
        let mut c = StreamConfig::with_source("rtsp://cam/ch0".into());
        assert!(!serde_json::to_string(&c).unwrap().contains("request_key_frames"));
        c.request_key_frames = false;
        let s = serde_json::to_string(&c).unwrap();
        assert!(s.contains("\"request_key_frames\":false"));
        assert!(!serde_json::from_str::<StreamConfig>(&s).unwrap().request_key_frames);
    }

    #[test]
    fn relative_data_dir_is_beside_the_config() {
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(absolute_data_dir(Path::new("umfula.toml"), "data".into()).unwrap(), cwd.join("data"));
        assert_eq!(absolute_data_dir(Path::new("conf/umfula.toml"), "data".into()).unwrap(), cwd.join("conf").join("data"));
        let abs = cwd.join("elsewhere");
        assert_eq!(absolute_data_dir(Path::new("conf/umfula.toml"), abs.clone()).unwrap(), abs);
    }
}
