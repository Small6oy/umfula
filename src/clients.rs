//! Clients added from the status page: a stream plus the output a client
//! needs (RTSP today; HomeKit and Matter next).
//!
//! Resource rule: an output costs nothing until a client of that kind is
//! added. RTSP is served by the built-in server, so it starts nothing.
//! HomeKit (and later Matter) runs as a child process per client, started
//! when the client is added and stopped when it is removed; with no such
//! client there is no process, no socket and no stream subscription.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tracing::info;

use crate::convert::{AudioCodec, VideoCodec, Want};
use crate::homekit::HomeKit;
use crate::matter::Matter;
use crate::outputs::Outputs;

const FILE: &str = "clients.json";

/// One kind of client output.
pub struct Output {
    pub id: &'static str,
    pub label: &'static str,
    pub summary: &'static str,
    /// False while the connector is still being built: shown, not selectable.
    pub available: bool,
    pub note: &'static str,
    /// A link every stream has (a URL or page any number of viewers use),
    /// not a device that is added and set up.
    pub link: bool,
}

/// Every output the page offers. A new connector is one more entry here
/// plus its `start` arm below; the page builds its choices from this list.
pub const OUTPUTS: &[Output] = &[
    Output {
        id: "rtsp",
        label: "RTSP",
        summary: "A play URL for Frigate, Scrypted, VLC, ffmpeg or any RTSP player.",
        available: true,
        note: "Every stream has one, shared by as many clients as you like. Served by umfula's own RTSP server; a client shows on the map when it connects.",
        link: true,
    },
    Output {
        id: "homekit",
        label: "Apple HomeKit",
        summary: "The stream as a camera in Apple Home, paired with a setup code.",
        available: true,
        note: "Live view with sound, a motion sensor and recordings (HomeKit Secure Video). Video goes out as the camera sends it when that is H.264, converted otherwise.",
        link: false,
    },
    Output {
        id: "webrtc",
        label: "WebRTC (browser)",
        summary: "A live view page for any browser, and a WHEP URL for WHEP players.",
        available: true,
        note: "Every stream has one. Costs nothing until someone opens the page: then one small task per viewer. Video as the camera sends it; sound only when it is G.711 or Opus. Needs UDP from the viewer to umfula (LAN or VPN).",
        link: true,
    },
    Output {
        id: "hls",
        label: "HLS (browser, iPhone, TV)",
        summary: "Live view over plain HTTP: a player page, and an .m3u8 playlist for Safari, Apple TV, VLC or any HLS player.",
        available: true,
        note: "Every stream has one. Costs nothing until someone opens it: then one muxer shared by everyone watching, stopped 30 s after the last request. Works through proxies and without UDP, one to a few seconds behind live. H.264 only; sound when it is AAC.",
        link: true,
    },
    Output {
        id: "onvif",
        label: "ONVIF camera",
        summary: "The stream as an ONVIF camera, for NVRs that add cameras over ONVIF (UniFi Protect, Home Assistant, Synology, Blue Iris).",
        available: true,
        note: "Found by ONVIF discovery, with its own port and login. Video still flows as RTSP from umfula; snapshots come from umfula's page. No PTZ or events.",
        link: false,
    },
    Output {
        id: "matter",
        label: "Matter",
        summary: "The stream as a Matter 1.5 camera (Home Assistant 2026.11+, SmartThings), commissioned with a QR code.",
        available: true,
        note: "Live view over WebRTC with sound (Opus) and snapshots; the picture goes out as the camera sends it (H.264 only). Runs umfula-matter (Rust) for this client only.",
        link: false,
    },
];

pub fn output(id: &str) -> Option<&'static Output> {
    OUTPUTS.iter().find(|o| o.id == id)
}



#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ClientConfig {
    pub id: String,
    /// What the owner calls it, e.g. "Frigate".
    pub name: String,
    pub stream: String,
    pub output: String,
    /// The client's IP address, if known. Only used to show on the page
    /// whether that client is connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// HomeKit and Matter: a smaller stream of the same camera, for live view
    /// on a small screen or a slow link.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sub: Option<String>,
    /// What the client accepts (`convert::Want::spec`, e.g. `h265.aac`);
    /// none = the stream as the camera sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub format: Option<String>,
    /// HomeKit: HomeKit Secure Video 3 (iOS/tvOS 27): H.265 live view in tiers and recordings the camera
    /// uploads itself. Off = the classic HomeKit camera. H.264 streams are converted to H.265 on this
    /// machine; an H.265 stream goes as it is.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hksv3: bool,
    /// HomeKit: the source camera's privacy mode over MQTT (Thingino's Home Assistant topics, e.g.
    /// `cameras/<camera>/privacy`: `<base>/set` and `<base>/state`, `ON` / `OFF`), kept the same as
    /// Camera Active in Home: off in Home = privacy on, and the other way. None = not linked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privacy_topic: Option<String>,
    /// Seconds since 1970.
    pub created: u64,
}

/// One side of a live-view pairing: the device its stream comes from
/// (`device_of` in http.rs) and its picture height (0 = not known yet).
pub struct LiveViewSide {
    pub device: String,
    pub height: u32,
}

/// A privacy base topic as typed: blank = none; otherwise a plain MQTT topic
/// without wildcards (`/set` and `/state` are added to it).
pub fn check_privacy_topic(topic: Option<&str>) -> Result<Option<String>, String> {
    let Some(t) = topic.map(str::trim).filter(|t| !t.is_empty()) else { return Ok(None) };
    let t = t.trim_end_matches('/');
    for end in ["/set", "/state"] {
        if t.ends_with(end) {
            return Err(format!("give the base topic, without {end} (umfula adds /set and /state)"));
        }
    }
    if t.is_empty() || t.len() > 200 || t.contains(['#', '+']) || t.chars().any(char::is_control) {
        return Err(format!("{t:?} is not an MQTT topic (no # or +, up to 200 characters)"));
    }
    Ok(Some(t.to_string()))
}

/// HomeKit, Matter and ONVIF: the smaller live-view stream has to be the
/// same camera's other stream, never another camera (the controller would
/// show one camera in its tile and another in live view), and not a bigger
/// picture than the main one.
pub fn check_live_view_sub(main: &str, m: &LiveViewSide, sub: &str, s: &LiveViewSide) -> Result<(), String> {
    if sub == main {
        return Err(format!("{sub} is the stream itself: choose None"));
    }
    if m.device != s.device {
        return Err(format!("{sub} is another camera's stream: live view has to come from the camera of {main}"));
    }
    if m.height > 0 && s.height >= m.height {
        return Err(format!("{sub} ({}p) is not smaller than {main} ({}p)", s.height, m.height));
    }
    Ok(())
}

impl ClientConfig {
    /// The stand-in for a stream's own link (`/play/<stream>`,
    /// `/hls/<stream>`): named after the stream, never saved.
    pub fn for_stream(stream: &str, output: &str) -> Self {
        Self {
            id: stream.to_string(),
            name: stream.to_string(),
            stream: stream.to_string(),
            output: output.to_string(),
            address: None,
            sub: None,
            format: None,
            hksv3: false,
            privacy_topic: None,
            created: 0,
        }
    }

    /// What the owner chose for this client.
    pub fn own_want(&self) -> Want {
        self.format.as_deref().and_then(|f| Want::parse(f).ok()).unwrap_or_default()
    }

    /// What this client gets: its output's fixed needs with the owner's choice.
    pub fn want(&self) -> Want {
        let mut own = self.own_want();
        // HLS: H.265 unless the owner chose H.264 for this client.
        if self.output == "hls" && own.video.is_empty() {
            own.video = vec![VideoCodec::H265];
        }
        Want::merge(&output_want(&self.output), &own)
    }
}

/// What an output can take at all. WebRTC decides per viewer, from what the
/// browser offers.
pub fn output_want(output: &str) -> Want {
    match output {
        // HomeKit and the Matter camera app take H.264 only.
        "homekit" | "matter" => Want::video(&[VideoCodec::H264]),
        // HLS plays H.264 or H.265 (hvc1); which one is the client's choice, H.265 by default (see want).
        "hls" => Want { video: vec![VideoCodec::H264, VideoCodec::H265], audio: vec![AudioCodec::Aac], ..Default::default() },
        _ => Want::default(),
    }
}

pub struct Clients {
    dir: Option<PathBuf>,
    list: Mutex<Vec<ClientConfig>>,
    homekit: Option<Arc<HomeKit>>,
    matter: Option<Arc<Matter>>,
    /// WebRTC, HLS and ONVIF, which run inside umfula.
    outputs: Option<Arc<Outputs>>,
}

impl Clients {
    /// Loads the saved clients and starts what their outputs need. Must run
    /// inside the tokio runtime when `homekit` is given.
    pub fn load(
        dir: Option<&Path>,
        homekit: Option<Arc<HomeKit>>,
        matter: Option<Arc<Matter>>,
        outputs: Option<Arc<Outputs>>,
    ) -> anyhow::Result<Self> {
        let list = match dir {
            Some(d) => load(d)?,
            None => Vec::new(),
        };
        let this = Self { dir: dir.map(Path::to_path_buf), list: Mutex::new(list), homekit, matter, outputs };
        for c in this.list() {
            this.start(&c);
        }
        Ok(this)
    }

    fn output_ready(&self, o: &Output) -> bool {
        o.available
            && match o.id {
                "homekit" => self.homekit.as_ref().is_some_and(|h| h.available()),
                "matter" => self.matter.as_ref().is_some_and(|m| m.available()),
                "webrtc" | "hls" | "onvif" => self.outputs.is_some(),
                _ => true,
            }
    }

    pub fn outputs_json(&self) -> Value {
        Value::Array(
            OUTPUTS
                .iter()
                .map(|o| {
                    let ready = self.output_ready(o);
                    json!({
                        "id": o.id, "label": o.label, "summary": o.summary,
                        "available": ready,
                        "link": o.link,
                        "note": if o.available && !ready { "Not installed in this build of umfula." } else { o.note },
                    })
                })
                .collect(),
        )
    }

    /// A HomeKit client's pairing QR code as SVG.
    pub fn homekit_qr(&self, id: &str) -> Option<String> {
        self.homekit.as_ref()?.qr_svg(id)
    }

    /// A client's pairing or commissioning QR code (HomeKit or Matter) as SVG.
    pub fn setup_qr(&self, id: &str) -> Option<String> {
        self.homekit_qr(id).or_else(|| self.matter.as_ref()?.qr_svg(id))
    }

    /// The saved clients with what the page shows about their connectors.
    pub fn list_json(&self) -> Value {
        Value::Array(
            self.list()
                .into_iter()
                .map(|c| {
                    let mut v = serde_json::to_value(&c).unwrap_or_default();
                    if c.output == "homekit"
                        && let Some(h) = &self.homekit
                    {
                        v["homekit"] = h.status(&c.id);
                    }
                    if c.output == "matter"
                        && let Some(m) = &self.matter
                    {
                        v["matter"] = m.status(&c.id);
                    }
                    if let Some(o) = &self.outputs
                        && let Some(s) = o.status(&c)
                    {
                        v[c.output.as_str()] = s;
                    }
                    v
                })
                .collect(),
        )
    }

    /// Added RTSP and ONVIF clients that asked for a format, by id (their
    /// play URLs carry `?client=<id>`).
    pub fn tag_wants(&self) -> Vec<(String, Want)> {
        self.list()
            .into_iter()
            .filter(|c| matches!(c.output.as_str(), "rtsp" | "onvif"))
            .map(|c| (c.id.clone(), c.want()))
            .filter(|(_, w)| !w.is_any())
            .collect()
    }

    pub fn enabled(&self) -> bool {
        self.dir.is_some()
    }

    pub fn list(&self) -> Vec<ClientConfig> {
        self.list.lock().unwrap().clone()
    }

    pub fn on_stream(&self, stream: &str) -> Vec<String> {
        self.list
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.stream == stream || c.sub.as_deref() == Some(stream))
            .map(|c| c.name.clone())
            .collect()
    }

    /// Adds a client and saves the list. The caller has checked the stream.
    pub fn add(
        &self,
        name: &str,
        stream: &str,
        output_id: &str,
        address: Option<String>,
        sub: Option<String>,
    ) -> Result<ClientConfig, String> {
        let Some(dir) = &self.dir else {
            return Err("adding clients is off: set data_dir in the config file".into());
        };
        let name = name.trim();
        if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
            return Err("give the client a name (up to 64 characters)".into());
        }
        let Some(out) = output(output_id) else {
            return Err(format!("unknown output {output_id:?}"));
        };
        if !self.output_ready(out) {
            return Err(format!("{} is not available in this build", out.label));
        }
        if let Some(a) = &address
            && a.parse::<std::net::IpAddr>().is_err()
        {
            return Err(format!("{a:?} is not an IP address"));
        }
        let mut list = self.list.lock().unwrap();
        if list.iter().any(|c| c.name.eq_ignore_ascii_case(name)) {
            return Err(format!("a client named {name} already exists"));
        }
        let c = ClientConfig {
            id: new_id(&list),
            name: name.to_string(),
            stream: stream.to_string(),
            output: out.id.to_string(),
            // The address matches an RTSP-playing client to its connection on the page.
            address: if matches!(out.id, "rtsp" | "onvif") { address } else { None },
            sub: if matches!(out.id, "homekit" | "matter" | "onvif") { sub.filter(|s| s != stream) } else { None },
            format: None,
            hksv3: false,
            privacy_topic: None,
            created: SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs()),
        };
        let mut next = list.clone();
        next.push(c.clone());
        save(dir, &next).map_err(|e| format!("not saved: {e:#}"))?;
        *list = next;
        drop(list);
        if c.output == "homekit"
            && let Some(h) = &self.homekit
            && let Err(e) = h.provision(&c.id)
        {
            tracing::warn!(client = %c.name, "HomeKit setup code: {e:#}");
        }
        if c.output == "matter"
            && let Some(m) = &self.matter
            && let Err(e) = m.provision(&c.id)
        {
            tracing::warn!(client = %c.name, "Matter setup: {e:#}");
        }
        self.start(&c);
        info!(client = %c.name, stream = %c.stream, output = %c.output, "client added");
        Ok(c)
    }

    /// Changes an added client. Only what makes sense for every output can
    /// change: its name, the stream it gets, and its address. The output
    /// itself cannot (remove the client and add it again).
    #[allow(clippy::too_many_arguments)]
    pub fn update(
        &self,
        id: &str,
        name: Option<&str>,
        stream: Option<&str>,
        address: Option<Option<String>>,
        format: Option<Option<String>>,
        hksv3: Option<bool>,
        privacy_topic: Option<Option<String>>,
    ) -> Result<ClientConfig, String> {
        let Some(dir) = &self.dir else {
            return Err("adding clients is off: set data_dir in the config file".into());
        };
        let mut list = self.list.lock().unwrap();
        let Some(pos) = list.iter().position(|c| c.id == id) else {
            return Err(format!("no client {id}"));
        };
        let old = list[pos].clone();
        let mut new = old.clone();
        if let Some(name) = name {
            let name = name.trim();
            if name.is_empty() || name.len() > 64 || name.chars().any(char::is_control) {
                return Err("give the client a name (up to 64 characters)".into());
            }
            if list.iter().any(|c| c.id != id && c.name.eq_ignore_ascii_case(name)) {
                return Err(format!("a client named {name} already exists"));
            }
            new.name = name.to_string();
        }
        if let Some(stream) = stream {
            new.stream = stream.to_string();
        }
        if let Some(address) = address {
            if let Some(a) = &address
                && a.parse::<std::net::IpAddr>().is_err()
            {
                return Err(format!("{a:?} is not an IP address"));
            }
            new.address = address;
        }
        if let Some(format) = format {
            new.format = match format.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
                None => None,
                Some(f) => {
                    let w = Want::parse(f)?;
                    (!w.is_any()).then(|| w.spec())
                }
            };
        }
        if let Some(on) = hksv3 {
            if on && new.output != "homekit" {
                return Err("HKSV3 is a HomeKit option".into());
            }
            new.hksv3 = on;
        }
        if let Some(topic) = privacy_topic {
            let topic = check_privacy_topic(topic.as_deref())?;
            if topic.is_some() && new.output != "homekit" {
                return Err("the privacy topic is a HomeKit option".into());
            }
            new.privacy_topic = topic;
        }
        if new == old {
            return Ok(new);
        }
        let mut next = list.clone();
        next[pos] = new.clone();
        save(dir, &next).map_err(|e| format!("not saved: {e:#}"))?;
        *list = next;
        if new.stream != old.stream || new.name != old.name || new.format != old.format || new.hksv3 != old.hksv3 || new.privacy_topic != old.privacy_topic {
            self.restart(&old, &new);
        }
        info!(client = %new.name, stream = %new.stream, "client changed");
        Ok(new)
    }

    /// Points every client of a renamed stream at its new name.
    pub fn rename_stream(&self, old_name: &str, new_name: &str) -> Result<(), String> {
        let Some(dir) = &self.dir else { return Ok(()) };
        let mut list = self.list.lock().unwrap();
        let uses = |c: &ClientConfig| c.stream == old_name || c.sub.as_deref() == Some(old_name);
        if !list.iter().any(uses) {
            return Ok(());
        }
        let mut next = list.clone();
        let mut changed = Vec::new();
        for c in next.iter_mut().filter(|c| uses(c)) {
            let before = c.clone();
            if c.stream == old_name {
                c.stream = new_name.to_string();
            }
            if c.sub.as_deref() == Some(old_name) {
                c.sub = Some(new_name.to_string());
            }
            changed.push((before, c.clone()));
        }
        save(dir, &next).map_err(|e| format!("not saved: {e:#}"))?;
        *list = next;
        for (before, after) in &changed {
            self.restart(before, after);
        }
        Ok(())
    }

    pub fn remove(&self, id: &str) -> Result<ClientConfig, String> {
        let Some(dir) = &self.dir else {
            return Err("adding clients is off: set data_dir in the config file".into());
        };
        let mut list = self.list.lock().unwrap();
        let Some(pos) = list.iter().position(|c| c.id == id) else {
            return Err(format!("no client {id}"));
        };
        let mut next = list.clone();
        let gone = next.remove(pos);
        save(dir, &next).map_err(|e| format!("not saved: {e:#}"))?;
        *list = next;
        drop(list);
        self.stop(&gone, true);
        info!(client = %gone.name, "client removed");
        Ok(gone)
    }
}

impl Clients {
    /// Starts whatever the client's output needs. RTSP needs nothing.
    fn start(&self, c: &ClientConfig) {
        match c.output.as_str() {
            "rtsp" => {}
            "homekit" => match &self.homekit {
                Some(h) => h.start(c),
                None => tracing::warn!(client = %c.name, "HomeKit is off (no data_dir)"),
            },
            "matter" => match &self.matter {
                Some(m) => m.start(c),
                None => tracing::warn!(client = %c.name, "Matter is off (no data_dir)"),
            },
            "webrtc" | "hls" | "onvif" => match &self.outputs {
                Some(o) => {
                    o.start(c);
                }
                None => tracing::warn!(client = %c.name, "{} is off (no data_dir)", c.output),
            },
            other => tracing::warn!(client = %c.name, output = other, "no connector for this output"),
        }
    }

    /// Stops what `start` started; `forget` also drops its saved state (the
    /// HomeKit pairing). RTSP clients keep an open connection until they hang
    /// up, as before.
    fn stop(&self, c: &ClientConfig, forget: bool) {
        if let Some(o) = &self.outputs {
            o.stop(c, forget);
        }
        if c.output == "homekit"
            && let Some(h) = &self.homekit
        {
            h.stop(&c.id, forget);
        }
        if c.output == "matter"
            && let Some(m) = &self.matter
        {
            m.stop(&c.id, forget);
        }
    }

    /// For a changed client (new name or stream): the connector restarts
    /// with the new settings and keeps its pairing.
    fn restart(&self, old: &ClientConfig, new: &ClientConfig) {
        self.stop(old, false);
        self.start(new);
    }
}

fn new_id(list: &[ClientConfig]) -> String {
    loop {
        let id = format!("{:08x}", rand::random::<u32>());
        if !list.iter().any(|c| c.id == id) {
            return id;
        }
    }
}

fn load(dir: &Path) -> anyhow::Result<Vec<ClientConfig>> {
    let path = dir.join(FILE);
    match std::fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).with_context(|| format!("reading {}", path.display()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

fn save(dir: &Path, list: &[ClientConfig]) -> anyhow::Result<()> {
    crate::store::write_private(dir, FILE, &serde_json::to_vec_pretty(list)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hls_is_h265_unless_the_client_chose_h264() {
        let mut c = ClientConfig::for_stream("cam", "hls");
        assert_eq!(c.want().video, [VideoCodec::H265]);
        c.format = Some("h264".into());
        assert_eq!(c.want().video, [VideoCodec::H264]);
        c.format = Some("h265.720p".into());
        assert_eq!((c.want().video, c.want().max_height), (vec![VideoCodec::H265], Some(720)));
        // Other outputs keep taking the stream as it is.
        assert!(ClientConfig::for_stream("cam", "rtsp").want().video.is_empty());
    }

    #[test]
    fn live_view_sub_is_the_same_cameras_smaller_stream() {
        let side = |d: &str, h| LiveViewSide { device: d.into(), height: h };
        let cam4 = "camera:ing-wyze-cam4-450f";
        assert!(check_live_view_sub("entrance", &side(cam4, 1440), "entrance_sub", &side(cam4, 360)).is_ok());
        // Not known yet (an idle on-demand stream): the same camera is enough.
        assert!(check_live_view_sub("entrance", &side(cam4, 1440), "entrance_sub", &side(cam4, 0)).is_ok());
        assert!(check_live_view_sub("entrance", &side(cam4, 0), "entrance_sub", &side(cam4, 360)).is_ok());
        // Another camera, the main stream as the "smaller" one, or the stream itself.
        assert!(check_live_view_sub("entrance", &side(cam4, 1440), "yard_sub", &side("camera:ing-wyze-cam3-d7a7", 360)).is_err());
        assert!(check_live_view_sub("entrance_sub", &side(cam4, 360), "entrance", &side(cam4, 1440)).is_err());
        assert!(check_live_view_sub("entrance", &side(cam4, 1440), "entrance", &side(cam4, 1440)).is_err());
        assert!(check_live_view_sub("garage", &side("host:192.0.2.5", 1080), "entrance_sub", &side(cam4, 360)).is_err());
    }

    fn temp(tag: &str) -> PathBuf {
        std::env::temp_dir().join(format!("umfula-clients-{tag}-{}", std::process::id()))
    }

    #[test]
    fn add_remove_round_trip() {
        let dir = temp("rt");
        let c = Clients::load(Some(&dir), None, None, None).unwrap();
        let a = c.add("Frigate", "cam", "rtsp", Some("192.0.2.9".into()), None).unwrap();
        assert_eq!(a.output, "rtsp");
        let again = Clients::load(Some(&dir), None, None, None).unwrap();
        assert_eq!(again.list(), vec![a.clone()]);
        assert_eq!(again.on_stream("cam"), vec!["Frigate".to_string()]);
        again.remove(&a.id).unwrap();
        assert!(Clients::load(Some(&dir), None, None, None).unwrap().list().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refuses_bad_input() {
        let dir = temp("bad");
        let c = Clients::load(Some(&dir), None, None, None).unwrap();
        assert!(c.add("", "cam", "rtsp", None, None).is_err());
        assert!(c.add("x", "cam", "nope", None, None).is_err());
        assert!(c.add("x", "cam", "homekit", None, None).is_err(), "no HomeKit without a HomeKit manager");
        assert!(c.add("x", "cam", "rtsp", Some("not-an-ip".into()), None).is_err());
        c.add("x", "cam", "rtsp", None, None).unwrap();
        assert!(c.add("X", "cam2", "rtsp", None, None).is_err(), "names are unique");
        assert!(Clients::load(None, None, None, None).unwrap().add("y", "cam", "rtsp", None, None).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn privacy_topic_forms() {
        assert_eq!(check_privacy_topic(None), Ok(None));
        assert_eq!(check_privacy_topic(Some("  ")), Ok(None), "blank clears it");
        assert_eq!(check_privacy_topic(Some(" cameras/cam/privacy/ ")), Ok(Some("cameras/cam/privacy".into())));
        assert!(check_privacy_topic(Some("cameras/cam/privacy/set")).unwrap_err().contains("/set"));
        assert!(check_privacy_topic(Some("cameras/cam/privacy/state")).is_err());
        assert!(check_privacy_topic(Some("cameras/+/privacy")).is_err());
        assert!(check_privacy_topic(Some("cameras/#")).is_err());
        assert!(check_privacy_topic(Some("/")).is_err());
    }

    #[test]
    fn privacy_topic_is_homekit_only_and_saved() {
        let dir = temp("privacy");
        let c = Clients::load(Some(&dir), None, None, None).unwrap();
        let a = c.add("Frigate", "cam", "rtsp", None, None).unwrap();
        assert!(c.update(&a.id, None, None, None, None, None, Some(Some("cameras/cam/privacy".into()))).is_err());
        // Clearing is fine for any output.
        assert!(c.update(&a.id, None, None, None, None, None, Some(None)).is_ok());
        // A saved HomeKit client with the topic loads with it, and old files without it load as before.
        let mut hk = ClientConfig::for_stream("pan-cam", "homekit");
        hk.privacy_topic = Some("cameras/ing-wyze-campan3-bd8d/privacy".into());
        let json = serde_json::to_string(&hk).unwrap();
        assert!(json.contains(r#""privacy_topic":"cameras/ing-wyze-campan3-bd8d/privacy""#), "{json}");
        assert_eq!(serde_json::from_str::<ClientConfig>(&json).unwrap(), hk);
        let plain = serde_json::to_string(&ClientConfig::for_stream("pan-cam", "homekit")).unwrap();
        assert!(!plain.contains("privacy"), "{plain}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
