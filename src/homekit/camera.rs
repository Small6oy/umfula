//! The camera a HomeKit client sees: its services and characteristics, and
//! what reading and writing them does.
//!
//! The instance IDs are the ones umfula's earlier HomeKit connector (rhkd)
//! used, so a camera paired under it keeps working.

use std::net::{IpAddr, SocketAddr, UdpSocket};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

use super::hksv3::{self, Provisioning};
use super::kv::{self, Store};
use super::server::{Accessory, Characteristic as C, Ctx, Event, Picture, Service, status};
use super::stream::{Params, Stream};
use super::tlv;
use crate::clients::ClientConfig;
use crate::hub::Hub;
use crate::motion::{CLASSES, Motion};
use crate::outputs::snapshot::Snapshots;

// Accessory information.
const IDENTIFY: u64 = 2;
const MANUFACTURER: u64 = 3;
const MODEL: u64 = 4;
const NAME: u64 = 5;
const SERIAL: u64 = 6;
const FIRMWARE: u64 = 7;
const HARDWARE: u64 = 8;
const PROTOCOL_VERSION: u64 = 18;
// Camera RTP stream management, twice: offsets from the service's instance ID.
const CAMERA: [u64; 2] = [48, 160];
const STREAMING_STATUS: u64 = 1;
const SUPPORTED_VIDEO: u64 = 2;
const SUPPORTED_AUDIO: u64 = 3;
const SUPPORTED_RTP: u64 = 4;
const SELECTED: u64 = 5;
const SETUP_ENDPOINTS: u64 = 6;
const ACTIVE: u64 = 7;
const MIC_MUTE: u64 = 65;
// Speaker: talk, through the camera's RTSP backchannel.
const SPEAKER: u64 = 72;
const SPEAKER_MUTE: u64 = 73;
const SPEAKER_VOLUME: u64 = 74;
// Motion sensor.
const MOTION: u64 = 80;
const MOTION_DETECTED: u64 = 81;
const MOTION_ACTIVE: u64 = 82;
// Camera operating mode.
const EVENT_SNAPSHOTS: u64 = 97;
const PERIODIC_SNAPSHOTS: u64 = 98;
const HOMEKIT_ACTIVE: u64 = 99;
const THIRD_PARTY_ACTIVE: u64 = 100;
const INDICATOR: u64 = 101;
const NIGHT_VISION: u64 = 102;
// Data stream transport management.
pub const DATA_STREAM: u64 = 112;
const DS_SUPPORTED: u64 = 113;
const DS_SETUP: u64 = 114;
const DS_VERSION: u64 = 115;
// Camera event recording management.
const RECORDING: u64 = 128;
const REC_ACTIVE: u64 = 129;
const REC_SUPPORTED_CAMERA: u64 = 130;
const REC_SUPPORTED_VIDEO: u64 = 131;
const REC_SUPPORTED_AUDIO: u64 = 132;
const REC_SELECTED: u64 = 133;
const REC_AUDIO_ACTIVE: u64 = 134;
/// One motion sensor per class of moving object, 16 instance IDs apart.
const CLASS_BASE: u64 = 1024;

const STATUS_AVAILABLE: u8 = 0;
const STATUS_IN_USE: u8 = 1;
const STATUS_UNAVAILABLE: u8 = 2;
const SETUP_OK: u8 = 0;
const SETUP_BUSY: u8 = 1;
const SETUP_ERROR: u8 = 2;

/// The sizes offered for live view, largest first: width, height, frames per second.
const RESOLUTIONS: [(u16, u16, u8); 11] = [
    (1920, 1080, 30),
    (1280, 960, 30),
    (1280, 720, 30),
    (1024, 768, 30),
    (640, 480, 30),
    (640, 360, 30),
    (480, 360, 30),
    (480, 270, 30),
    (320, 240, 30),
    (320, 240, 15),
    (320, 180, 30),
];

/// Recording: prebuffer 4000 ms, trigger = motion, fMP4 in fragments of 4000 ms.
const REC_CAMERA_CONFIG: [u8; 29] = [
    0x01, 0x04, 0xA0, 0x0F, 0x00, 0x00, 0x02, 0x08, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x03, 0x0B, 0x01, 0x01, 0x00, 0x02,
    0x06, 0x01, 0x04, 0xA0, 0x0F, 0x00, 0x00,
];
/// Recording video: H.264 Main, levels 3.1 and 4; 1080p30, 720p30, 1080p15, 720p15.
const REC_VIDEO_CONFIG: [u8; 76] = [
    0x01, 0x4A, 0x01, 0x01, 0x00, 0x02, 0x0B, 0x01, 0x01, 0x01, 0x02, 0x01, 0x00, 0x00, 0x00, 0x02, 0x01, 0x02, 0x03, 0x0B, 0x01, 0x02,
    0x80, 0x07, 0x02, 0x02, 0x38, 0x04, 0x03, 0x01, 0x1E, 0x00, 0x00, 0x03, 0x0B, 0x01, 0x02, 0x00, 0x05, 0x02, 0x02, 0xD0, 0x02, 0x03,
    0x01, 0x1E, 0x00, 0x00, 0x03, 0x0B, 0x01, 0x02, 0x80, 0x07, 0x02, 0x02, 0x38, 0x04, 0x03, 0x01, 0x0F, 0x00, 0x00, 0x03, 0x0B, 0x01,
    0x02, 0x00, 0x05, 0x02, 0x02, 0xD0, 0x02, 0x03, 0x01, 0x0F,
];
/// Recording audio: AAC-LC, mono, variable bitrate, 16 kHz.
const REC_AUDIO_CONFIG: [u8; 16] = [0x01, 0x0E, 0x01, 0x01, 0x00, 0x02, 0x09, 0x01, 0x01, 0x01, 0x02, 0x01, 0x00, 0x03, 0x01, 0x01];

fn supported_video(max_width: u16) -> Vec<u8> {
    let mut params = tlv::Writer::new();
    // Profiles Baseline, Main, High; levels 3.1, 3.2, 4; packetization: non-interleaved.
    params.u8(1, 0).sep(0).u8(1, 1).sep(0).u8(1, 2);
    params.u8(2, 0).sep(0).u8(2, 1).sep(0).u8(2, 2);
    params.u8(3, 0);
    let mut cfg = tlv::Writer::new();
    cfg.u8(1, 0).put(2, &params.0);
    let mut first = true;
    for (w, h, fps) in RESOLUTIONS.iter().filter(|r| r.0 <= max_width) {
        if !first {
            cfg.sep(0);
        }
        first = false;
        let mut a = tlv::Writer::new();
        a.u16(1, *w).u16(2, *h).u8(3, *fps);
        cfg.put(3, &a.0);
    }
    let mut out = tlv::Writer::new();
    out.put(1, &cfg.0);
    out.done()
}

/// Opus, mono, variable bitrate, 16 kHz; no comfort noise.
fn supported_audio() -> Vec<u8> {
    let mut params = tlv::Writer::new();
    params.u8(1, 1).u8(2, 0).u8(3, 1);
    let mut codec = tlv::Writer::new();
    codec.u8(1, 3).put(2, &params.0);
    let mut out = tlv::Writer::new();
    out.put(1, &codec.0).u8(2, 0);
    out.done()
}

/// The picture height that fits a `width` x `height` box at the source's
/// shape (16:9 when not known yet), even, at least 120.
pub(super) fn fit_height(width: u16, height: u16, source: Option<(u32, u32)>) -> u32 {
    let (sw, sh) = source.unwrap_or((16, 9));
    let (w, h) = (width.max(1) as u32, height.max(1) as u32);
    (h.min(w * sh / sw.max(1)) & !1).max(120)
}

fn b64(bytes: &[u8]) -> Value {
    json!(B64.encode(bytes))
}

fn unb64(v: &Value) -> Result<Vec<u8>, i32> {
    v.as_str().and_then(|s| B64.decode(s).ok()).ok_or(status::INVALID_VALUE)
}

/// A live view that was set up and may be running.
#[derive(Default)]
struct Slot {
    active: bool,
    status: u8,
    /// The answer to the last SetupEndpoints write.
    setup_response: Vec<u8>,
    pending: Option<Pending>,
    /// The Start request, as written.
    selected: Vec<u8>,
    stream: Option<Stream>,
    /// The connection that set up or runs the view: when it goes, so does the view.
    session: Option<u64>,
}

struct Pending {
    video_sock: UdpSocket,
    audio_sock: UdpSocket,
    video_dst: SocketAddr,
    video_key: [u8; 16],
    video_salt: [u8; 14],
    video_ssrc: u32,
    audio_dst: SocketAddr,
    audio_key: [u8; 16],
    audio_salt: [u8; 14],
    audio_ssrc: u32,
    /// The key the controller's own audio (talk) is sealed with: the camera's audio key in the classic
    /// form (the camera answers with the controller's keys), the controller's in HKSV3.
    talk_key: [u8; 16],
    talk_salt: [u8; 14],
}

/// An HKSV3 multi-tier live view: set up by Setup Endpoints, started by RTP Streaming Control.
struct MtSession {
    sid: Vec<u8>,
    session: u64,
    pending: Option<Pending>,
    stream: Option<Stream>,
}

/// At least five at once (the guide).
const MT_SESSIONS: usize = 6;

/// The switches of the Camera Operating Mode service, kept across restarts.
#[derive(Clone, Copy, PartialEq)]
struct OpMode {
    homekit_active: bool,
    event_snapshots: bool,
    periodic_snapshots: bool,
    indicator: bool,
    night_vision: bool,
}

/// Recording switches and the configuration Home selected, kept across restarts.
#[derive(Clone, Default, PartialEq)]
pub struct Recording {
    pub active: bool,
    pub audio_active: bool,
    pub selected: Vec<u8>,
}

struct State {
    slots: [Slot; 2],
    /// Shared with the running live views.
    mic_muted: Arc<std::sync::atomic::AtomicBool>,
    speaker_muted: Arc<std::sync::atomic::AtomicBool>,
    /// Kept for Home; the camera's own speaker volume is set on the camera.
    speaker_volume: u8,
    opmode: OpMode,
    recording: Recording,
    /// None: no motion source answers.
    motion: Option<bool>,
    classes: [bool; CLASSES.len()],
    /// HKSV3: live views, the last answers of its control points, the hub's switches.
    mt: Vec<MtSession>,
    mt_setup_response: Vec<u8>,
    mt_control_response: Vec<u8>,
    switches: hksv3::Switches,
}

pub struct Camera {
    hub: Arc<Hub>,
    cfg: ClientConfig,
    store: Store,
    events: broadcast::Sender<Event>,
    snapshots: Option<Arc<Snapshots>>,
    state: Mutex<State>,
    /// A controller is paired (kept here so the motion loop need not look at the store).
    paired: std::sync::atomic::AtomicBool,
    /// Set once the data stream (recording) part exists.
    pub data_stream: Option<Arc<super::hds::DataStreams>>,
    /// HKSV3: the clip uploads.
    uploads: Option<Arc<super::ingest::Uploads>>,
    /// The classes with a sensor of their own.
    has_class: [bool; CLASSES.len()],
    /// The source camera's privacy mode follows Camera Active (`privacy_topic`): Home's switches go here.
    privacy: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<bool>>,
}

// Where the earlier connector kept these, in its own format.
const KEY_OPMODE: u8 = 0x02;
const KEY_RECORDING: u8 = 0x03;

impl Camera {
    pub fn new(hub: Arc<Hub>, cfg: ClientConfig, store: Store, events: broadcast::Sender<Event>, snapshots: Option<Arc<Snapshots>>, has_class: [bool; CLASSES.len()]) -> Arc<Self> {
        let opmode = match store.get(kv::APP, KEY_OPMODE).as_deref() {
            Some([1, a, b, c, d, e]) => OpMode { homekit_active: *a != 0, event_snapshots: *b != 0, periodic_snapshots: *c != 0, indicator: *d != 0, night_vision: *e != 0 },
            _ => OpMode { homekit_active: true, event_snapshots: true, periodic_snapshots: true, indicator: false, night_vision: true },
        };
        let recording = match store.get(kv::APP, KEY_RECORDING).as_deref() {
            Some([1, active, audio, selected @ ..]) => Recording { active: *active != 0, audio_active: *audio != 0, selected: selected.to_vec() },
            _ => Recording::default(),
        };
        let slot = || Slot { active: true, ..Default::default() };
        let switches = Provisioning::new(&store).switches();
        let state = State {
            slots: [slot(), slot()],
            mic_muted: Arc::default(),
            speaker_muted: Arc::default(),
            speaker_volume: 100,
            opmode,
            recording,
            motion: None,
            classes: [false; CLASSES.len()],
            mt: Vec::new(),
            mt_setup_response: Vec::new(),
            mt_control_response: Vec::new(),
            switches,
        };
        let uploads = cfg.hksv3.then(|| super::ingest::Uploads::new(format!("HomeKit: {}", cfg.name)));
        Arc::new_cyclic(|me: &std::sync::Weak<Camera>| {
            let clips = uploads.as_ref().map(|u| u.clips.clone());
            let data_stream = Some(super::hds::DataStreams::new(me.clone(), format!("HomeKit: {}", cfg.name), clips));
            let paired = std::sync::atomic::AtomicBool::new(store.is_paired());
            Self { hub, cfg, store, events, snapshots, state: Mutex::new(state), paired, data_stream, uploads, has_class, privacy: Default::default() }
        })
    }

    /// The accessory was paired or unpaired.
    pub fn set_paired(&self, paired: bool) {
        self.paired.store(paired, std::sync::atomic::Ordering::Relaxed);
    }

    /// What a stream is, for the HKSV3 tiers.
    fn facts(&self, name: &str) -> hksv3::StreamFacts {
        let state = self.hub.get(name);
        let info = state.as_ref().and_then(|s| s.info_now());
        let video = info.as_ref().and_then(|i| i.tracks.iter().find(|t| t.is_video()).cloned());
        let h265 = video.as_ref().is_some_and(|t| t.codec == crate::hub::Codec::H265);
        let size = video.as_ref().and_then(|t| {
            let fmtp = t.fmtp.as_deref()?;
            if h265 {
                super::h265rtp::params_from_fmtp(fmtp).and_then(|(_, sps, _)| crate::h264::h265_sps_size(&sps))
            } else {
                crate::h264::size_from_fmtp(fmtp)
            }
        });
        let measured = state.as_ref().map(|s| s.measured());
        let size = size.or_else(|| measured.as_ref().and_then(|m| m.height).map(|h| (h * 16 / 9, h)));
        hksv3::StreamFacts {
            name: name.to_string(),
            size: size.map(|(w, h)| (w as u16, h as u16)),
            fps: 25,
            h265,
            kbps: measured.and_then(|m| m.video_kbps),
        }
    }

    /// The HKSV3 live-view tiers: the main stream, and the smaller one when the client has it.
    fn tiers(&self) -> Vec<hksv3::Tier> {
        // A smaller stream not seen yet is taken as 640x360 (what cameras send as their second stream).
        let sub = self.cfg.sub.as_ref().filter(|s| **s != self.cfg.stream).map(|s| {
            let mut f = self.facts(s);
            f.size = f.size.or(Some((640, 360)));
            f
        });
        hksv3::tiers(&self.facts(&self.cfg.stream), sub.as_ref())
    }

    /// What a tier reads: H.265 (converted here unless the stream is H.265 already: then as it is), at the
    /// tier's bitrate, and `audio`.
    fn tier_want(t: &hksv3::Tier, audio: crate::convert::AudioCodec) -> crate::convert::Want {
        crate::convert::Want {
            video: vec![crate::convert::VideoCodec::H265],
            max_kbps: (!t.passthrough).then_some(t.avg_kbps),
            audio: vec![audio],
            ..Default::default()
        }
    }

    /// What the recorder reads: the classic camera's H.264, or HKSV3's H.265 at the top tier with AAC.
    pub fn recording_want(&self) -> crate::convert::Want {
        if !self.cfg.hksv3 {
            return self.cfg.want();
        }
        match self.tiers().first() {
            Some(t) => Self::tier_want(t, crate::convert::AudioCodec::Aac),
            None => crate::convert::Want::video(&[crate::convert::VideoCodec::H265]),
        }
    }

    /// The accessory's pairing identifier (`AA:BB:CC:DD:EE:FF`), the subject of its certificate request.
    fn device_id(&self) -> String {
        self.store
            .get(kv::CONFIG, 0x00)
            .map(|b| b.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(":"))
            .unwrap_or_else(|| self.cfg.id.clone())
    }

    fn raise(&self, iid: u64, except: Option<u64>) {
        let _ = self.events.send(Event { iid, except });
    }

    fn save_opmode(&self, m: &OpMode) {
        let b = [1, m.homekit_active as u8, m.event_snapshots as u8, m.periodic_snapshots as u8, m.indicator as u8, m.night_vision as u8];
        if let Err(e) = self.store.set(kv::APP, KEY_OPMODE, &b) {
            warn!(client = %self.cfg.name, "HomeKit: could not save the camera mode: {e:#}");
        }
    }

    fn save_recording(&self, r: &Recording) {
        let mut b = vec![1, r.active as u8, r.audio_active as u8];
        b.extend(&r.selected);
        if let Err(e) = self.store.set(kv::APP, KEY_RECORDING, &b) {
            warn!(client = %self.cfg.name, "HomeKit: could not save the recording settings: {e:#}");
        }
    }

    /// What Home selected for recordings, and whether recording is on.
    pub fn recording(&self) -> Recording {
        self.state.lock().unwrap().recording.clone()
    }

    pub fn homekit_active(&self) -> bool {
        self.state.lock().unwrap().opmode.homekit_active
    }

    /// From now on Home switching the camera on or off is sent here (privacy off or on).
    pub(super) fn link_privacy(&self, tx: tokio::sync::mpsc::UnboundedSender<bool>) {
        let _ = self.privacy.set(tx);
    }

    /// Switches the camera on or off (Camera Active), with what goes with it: live views and
    /// recordings end when it goes off. `except`: the session that wrote it (Home); None: the
    /// source camera's privacy mode changed, every controller is told. False: it already was.
    pub(super) fn switch_active(&self, on: bool, except: Option<u64>, why: &str) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.opmode.homekit_active == on {
            return false;
        }
        st.opmode.homekit_active = on;
        self.save_opmode(&st.opmode);
        info!(client = %self.cfg.name, "HomeKit: camera switched {} {why}", if on { "on" } else { "off" });
        let ended = format!("the camera was switched off {why}");
        if self.cfg.hksv3 {
            self.raise(hksv3::GOM_ACTIVE, except);
            self.raise(hksv3::MT_STATUS, None);
            if !on {
                st.mt.clear();
            }
        } else {
            self.raise(HOMEKIT_ACTIVE, except);
            if !on {
                for i in 0..CAMERA.len() {
                    self.end_slot(&mut st, i, &ended);
                }
            }
        }
        drop(st);
        if !on && let Some(ds) = &self.data_stream {
            ds.stop_recordings(&ended);
        }
        self.poke_recorder();
        true
    }

    /// Home wrote Camera Active.
    fn home_switched(&self, on: bool, session: u64) {
        if self.switch_active(on, Some(session), "in Home")
            && let Some(tx) = self.privacy.get()
        {
            let _ = tx.send(!on);
        }
    }

    pub fn client(&self) -> &ClientConfig {
        &self.cfg
    }

    pub fn hub(&self) -> &Arc<Hub> {
        &self.hub
    }

    /// Whether something is moving, for the recorder.
    pub fn motion_now(&self) -> Option<bool> {
        self.state.lock().unwrap().motion
    }

    /// Takes what the motion source says now; tells the controllers when it changed.
    pub fn set_motion(&self, motion: Option<bool>, classes: [bool; CLASSES.len()]) {
        let mut st = self.state.lock().unwrap();
        let (was, was_classes) = (st.motion, st.classes);
        st.motion = motion;
        st.classes = classes;
        let recording = st.recording.active;
        drop(st);
        if recording && was.is_some() != motion.is_some() {
            self.poke_recorder();
        }
        if was.unwrap_or(false) != motion.unwrap_or(false) {
            info!(client = %self.cfg.name, "HomeKit: motion {}", if motion == Some(true) { "detected" } else { "cleared" });
            self.raise(MOTION_DETECTED, None);
        }
        if was.is_some() != motion.is_some() {
            self.raise(MOTION_ACTIVE, None);
            for i in self.classes() {
                self.raise(CLASS_BASE + 16 * i as u64 + 2, None);
            }
        }
        for (i, (a, b)) in was_classes.iter().zip(classes).enumerate() {
            if *a != b && self.has_class[i] {
                self.raise(CLASS_BASE + 16 * i as u64 + 1, None);
            }
        }
    }

    /// Recording was switched, or what it depends on changed.
    pub fn poke_recorder(&self) {
        if let Some(ds) = &self.data_stream {
            ds.recorder.poke();
        }
    }

    fn end_slot(&self, st: &mut State, i: usize, why: &str) {
        let slot = &mut st.slots[i];
        if let Some(s) = slot.stream.take() {
            info!(client = %self.cfg.name, "HomeKit live view {i} ended ({why}), {} video packets sent", s.packets());
        }
        slot.pending = None;
        slot.session = None;
        slot.selected.clear();
        if slot.status != STATUS_AVAILABLE {
            slot.status = STATUS_AVAILABLE;
            self.raise(CAMERA[i] + STREAMING_STATUS, None);
        }
    }

    fn streaming_disabled(st: &State, i: usize) -> bool {
        !st.slots[i].active || !st.opmode.homekit_active
    }

    /// What HomeKit Secure Video records: the main stream, scaled down to the
    /// size Home selected and kept under its bitrate when it is bigger
    /// (a 1440p camera records 1080p); as it is when it already fits.
    pub fn recording_target(&self, selected: &[u8]) -> (String, crate::convert::Want) {
        let main = self.cfg.stream.clone();
        let mut want = self.recording_want();
        // HKSV3 records its own H.265 tier.
        if self.cfg.hksv3 {
            return (main, want);
        }
        // Clips carry AAC: other sound (garage-cam's L16 from wyze-bridge) is converted, else they are silent.
        if crate::converter::available() && sound_needs_aac(&want, self.hub.get(&main).and_then(|s| s.info_now()).as_deref()) {
            want.audio = vec![crate::convert::AudioCodec::Aac];
        }
        let Some((w, h, kbps)) = super::recorder::selected_video(selected).filter(|_| crate::converter::available()) else { return (main, want) };
        let fit = fit_height(w, h, self.hub.get(&main).and_then(|s| s.size()));
        want.video = vec![crate::convert::VideoCodec::H264];
        want.max_height = Some(want.max_height.map_or(fit, |o| o.min(fit)));
        if kbps > 0 {
            want.max_kbps = Some(want.max_kbps.map_or(kbps, |o| o.min(kbps)));
        }
        (main, want)
    }

    /// Which umfula stream a live view of this size reads, and in what form.
    ///
    /// With the converter (the usual case) the view gets what it asked for,
    /// as a certified camera does: the picture that fits the asked size at
    /// the camera's shape, H.264, at the controller's bitrate, which then
    /// follows its Reconfigures (`abr`). It is made from the smaller stream
    /// when that is big enough, else from the main one. Views of the same
    /// size share one conversion (at the lower of their bitrates).
    ///
    /// Without the converter: the camera's own streams as they are, the
    /// smaller one when the view is small or its bitrate is low.
    fn live_target(&self, width: u16, height: u16, max_kbps: u16) -> (String, crate::convert::Want) {
        let main = self.cfg.stream.clone();
        let sub = self.cfg.sub.clone().filter(|s| *s != main);
        let mut want = self.cfg.want();
        if !crate::converter::available() {
            let Some(sub) = sub else { return (main, want) };
            let small = width <= 640 || (max_kbps != 0 && max_kbps < 1000);
            let main_kbps = self.hub.get(&main).and_then(|s| s.measured().video_kbps).unwrap_or(0);
            let over_budget = max_kbps != 0 && main_kbps != 0 && (max_kbps as u32) < main_kbps;
            return (if small || over_budget { sub } else { main }, want);
        }
        let size = |name: &str| self.hub.get(name).and_then(|s| s.size());
        let fit = fit_height(width, height, size(&main));
        let fit = want.max_height.map_or(fit, |h| h.min(fit));
        // The smaller stream's height while it is not running: the usual 360.
        let base = match sub {
            Some(sub) if size(&sub).map_or(360, |(_, h)| h) >= fit => sub,
            _ => main,
        };
        want.video = vec![crate::convert::VideoCodec::H264];
        want.max_height = Some(fit);
        want.max_kbps = match (max_kbps, want.max_kbps) {
            (0, own) => own,
            (k, Some(own)) => Some((k as u32).min(own)),
            (k, None) => Some(k as u32),
        };
        want.adaptive = true;
        (base, want)
    }

    /// Setup Endpoints: two UDP sockets, our address and ports, the SRTP keys and SSRCs. Returns the answer,
    /// the prepared live view and a line for the log.
    fn prepare_endpoints(
        &self,
        sid: &[u8],
        addr: &[(u8, Vec<u8>)],
        vsrtp: &[(u8, Vec<u8>)],
        asrtp: &[(u8, Vec<u8>)],
        ctx: &Ctx,
        own_keys: bool,
    ) -> Result<(Vec<u8>, Pending, String), i32> {
        let version = tlv::get_u8(addr, 1).unwrap_or(0);
        let ip: IpAddr = tlv::get(addr, 2).and_then(|b| std::str::from_utf8(b).ok()).and_then(|s| s.parse().ok()).ok_or(status::INVALID_VALUE)?;
        let vport = tlv::get_uint(addr, 3).ok_or(status::INVALID_VALUE)? as u16;
        let aport = tlv::get_uint(addr, 4).unwrap_or(0) as u16;
        let key: [u8; 16] = tlv::get(vsrtp, 2).and_then(|k| k.try_into().ok()).ok_or(status::INVALID_VALUE)?;
        let salt: [u8; 14] = tlv::get(vsrtp, 3).and_then(|k| k.try_into().ok()).ok_or(status::INVALID_VALUE)?;
        if tlv::get_u8(vsrtp, 1) != Some(0) {
            warn!(client = %self.cfg.name, "HomeKit: the controller asked for an SRTP suite other than AES_CM_128_HMAC_SHA1_80");
            return Err(status::INVALID_VALUE);
        }
        // Our address is the one the controller reached us on; ports are picked by the system.
        let local_ip = ctx.local.ip();
        let bind = |ip: IpAddr| -> std::io::Result<UdpSocket> {
            let s = socket2::Socket::new(socket2::Domain::for_address(SocketAddr::new(ip, 0)), socket2::Type::DGRAM, None)?;
            let _ = s.set_send_buffer_size(512 * 1024);
            s.bind(&SocketAddr::new(ip, 0).into())?;
            Ok(s.into())
        };
        let unspecified: IpAddr = if ip.is_ipv4() { std::net::Ipv4Addr::UNSPECIFIED.into() } else { std::net::Ipv6Addr::UNSPECIFIED.into() };
        let (video_sock, audio_sock) = match (bind(unspecified), bind(unspecified)) {
            (Ok(v), Ok(a)) => (v, a),
            _ => return Err(status::UNABLE),
        };
        let (my_vport, my_aport) = (video_sock.local_addr().map(|a| a.port()).unwrap_or(0), audio_sock.local_addr().map(|a| a.port()).unwrap_or(0));
        let (video_ssrc, audio_ssrc): (u32, u32) = (rand::random(), rand::random());
        let my_ip = match local_ip {
            IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(local_ip),
            v4 => v4,
        };
        let mut a = tlv::Writer::new();
        a.u8(1, version).put(2, my_ip.to_string().as_bytes()).u16(3, my_vport).u16(4, my_aport);
        let talk_key: [u8; 16] = tlv::get(asrtp, 2).and_then(|k| k.try_into().ok()).unwrap_or([0; 16]);
        let talk_salt: [u8; 14] = tlv::get(asrtp, 3).and_then(|k| k.try_into().ok()).unwrap_or([0; 14]);
        // The classic camera answers with the controller's own keys; an HKSV3 camera picks its own.
        let (key, salt, audio_key, audio_salt) =
            if own_keys { (rand::random(), rand::random(), rand::random(), rand::random()) } else { (key, salt, talk_key, talk_salt) };
        let mut vs = tlv::Writer::new();
        vs.u8(1, 0).put(2, &key).put(3, &salt);
        let mut aus = tlv::Writer::new();
        aus.u8(1, 0).put(2, &audio_key).put(3, &audio_salt);
        let mut w = tlv::Writer::new();
        w.put(1, sid).u8(2, SETUP_OK).put(3, &a.0).put(4, &vs.0).put(5, &aus.0).u32(6, video_ssrc).u32(7, audio_ssrc);
        // A link-local IPv6 address only means something on one network interface: the one the
        // controller's own connection came in on.
        let scoped = |port: u16| match (ip, ctx.peer) {
            (IpAddr::V6(v6), SocketAddr::V6(peer)) if v6.is_unicast_link_local() => SocketAddr::V6(std::net::SocketAddrV6::new(v6, port, 0, peer.scope_id())),
            _ => SocketAddr::new(ip, port),
        };
        let pending = Pending {
            video_sock,
            audio_sock,
            video_dst: scoped(vport),
            video_key: key,
            video_salt: salt,
            video_ssrc,
            audio_dst: scoped(aport),
            audio_key,
            audio_salt,
            audio_ssrc,
            talk_key,
            talk_salt,
        };
        Ok((w.done(), pending, format!("controller {ip}:{vport} (audio {aport}), us {my_ip}:{my_vport}")))
    }

    fn setup_endpoints(&self, i: usize, req: &[u8], ctx: &Ctx) -> Result<(), i32> {
        let mut st = self.state.lock().unwrap();
        if Self::streaming_disabled(&st, i) {
            info!(client = %self.cfg.name, "HomeKit: live view refused, streaming is off");
            return Err(status::UNABLE);
        }
        let items = tlv::parse(req).ok_or(status::INVALID_VALUE)?;
        let sid = tlv::get(&items, 1).filter(|s| s.len() == 16).ok_or(status::INVALID_VALUE)?.to_vec();
        let addr = tlv::parse(tlv::get(&items, 3).ok_or(status::INVALID_VALUE)?).ok_or(status::INVALID_VALUE)?;
        let vsrtp = tlv::parse(tlv::get(&items, 4).ok_or(status::INVALID_VALUE)?).ok_or(status::INVALID_VALUE)?;
        let asrtp = tlv::parse(tlv::get(&items, 5).ok_or(status::INVALID_VALUE)?).ok_or(status::INVALID_VALUE)?;
        if st.slots[i].stream.as_ref().is_some_and(|s| s.finished()) {
            self.end_slot(&mut st, i, "finished");
        }
        if st.slots[i].stream.is_some() {
            info!(client = %self.cfg.name, "HomeKit: live view {i} is busy");
            let mut w = tlv::Writer::new();
            w.put(1, &sid).u8(2, SETUP_BUSY);
            st.slots[i].setup_response = w.done();
            return Ok(());
        }
        let (response, pending, said) = self.prepare_endpoints(&sid, &addr, &vsrtp, &asrtp, ctx, false)?;
        let slot = &mut st.slots[i];
        slot.setup_response = response;
        slot.pending = Some(pending);
        slot.session = Some(ctx.session);
        info!(client = %self.cfg.name, "HomeKit: live view {i} set up, {said}");
        if slot.status != STATUS_IN_USE {
            slot.status = STATUS_IN_USE;
            self.raise(CAMERA[i] + STREAMING_STATUS, None);
        }
        Ok(())
    }

    fn selected_stream(&self, i: usize, req: &[u8], ctx: &Ctx) -> Result<(), i32> {
        let items = tlv::parse(req).ok_or(status::INVALID_VALUE)?;
        let control = tlv::parse(tlv::get(&items, 1).ok_or(status::INVALID_VALUE)?).ok_or(status::INVALID_VALUE)?;
        let command = tlv::get_u8(&control, 2).ok_or(status::INVALID_VALUE)?;
        let mut st = self.state.lock().unwrap();
        match command {
            // Start
            1 => {
                if Self::streaming_disabled(&st, i) {
                    return Err(status::UNABLE);
                }
                if st.slots[i].stream.is_some() {
                    return Err(status::BUSY);
                }
                let video = tlv::parse(tlv::get(&items, 2).ok_or(status::INVALID_VALUE)?).ok_or(status::INVALID_VALUE)?;
                let attrs = tlv::parse(tlv::get(&video, 3).ok_or(status::INVALID_VALUE)?).ok_or(status::INVALID_VALUE)?;
                let rtp = tlv::parse(tlv::get(&video, 4).ok_or(status::INVALID_VALUE)?).ok_or(status::INVALID_VALUE)?;
                let (width, height, fps) = (tlv::get_uint(&attrs, 1).unwrap_or(0) as u16, tlv::get_uint(&attrs, 2).unwrap_or(0) as u16, tlv::get_u8(&attrs, 3).unwrap_or(0));
                let payload_type = tlv::get_u8(&rtp, 1).unwrap_or(99);
                let max_kbps = tlv::get_uint(&rtp, 3).unwrap_or(0) as u16;
                let Some(p) = st.slots[i].pending.take() else {
                    warn!(client = %self.cfg.name, "HomeKit: Start without a set-up live view");
                    return Err(status::UNABLE);
                };
                let mtu = match tlv::get_uint(&rtp, 5).unwrap_or(0) as u16 {
                    0 if p.video_dst.is_ipv6() => 1228,
                    0 => 1378,
                    m => m,
                };
                let (stream, mut want) = self.live_target(width, height, max_kbps);
                let kbps = want.max_kbps.unwrap_or(0);
                // Sound: HomeKit takes Opus here. The stream's own sound is converted to it, where
                // this build can convert; otherwise the view is silent.
                let mut audio = None;
                if let Some(a) = tlv::get(&items, 3).and_then(tlv::parse) {
                    let codec = tlv::get_u8(&a, 1);
                    let params = tlv::get(&a, 2).and_then(tlv::parse).unwrap_or_default();
                    let artp = tlv::get(&a, 3).and_then(tlv::parse).unwrap_or_default();
                    let clock_hz = match tlv::get_u8(&params, 3) {
                        Some(0) => 8000,
                        Some(2) => 24_000,
                        _ => 16_000,
                    };
                    let packet_ms = tlv::get_u8(&params, 4).unwrap_or(20);
                    let can = codec == Some(3) && p.audio_dst.port() != 0 && !want.no_audio && crate::converter::available();
                    info!(client = %self.cfg.name, "HomeKit: live view {i} sound: codec {codec:?}, {clock_hz} Hz, {packet_ms} ms per packet: {}", if can { "Opus" } else { "silent" });
                    if can {
                        want.audio = vec![crate::convert::AudioCodec::Opus];
                        audio = Some(super::stream::AudioParams {
                            dst: p.audio_dst,
                            key: p.audio_key,
                            salt: p.audio_salt,
                            ssrc: p.audio_ssrc,
                            payload_type: tlv::get_u8(&artp, 1).unwrap_or(110),
                            packet_ms,
                            clock_hz,
                        });
                    }
                }
                // Talk: to the camera the stream comes from, over its backchannel (asked for on the first packet).
                let talk = self.hub.streams().into_iter().find(|s| s.name == stream).map(|s| super::stream::TalkParams {
                    key: p.talk_key,
                    salt: p.talk_salt,
                    talker: crate::talk::Talker::start(s.cfg.source.clone(), format!("HomeKit: {}", self.cfg.name), stream.clone()),
                    muted: st.speaker_muted.clone(),
                });
                info!(client = %self.cfg.name, "HomeKit: live view {i} start, {width}x{height}@{fps}, at most {max_kbps} kbit/s, payload type {payload_type}, MTU {mtu}: {stream} as {}", want.describe());
                let params = Params {
                    stream,
                    want,
                    label: format!("HomeKit: {}", self.cfg.name),
                    kbps,
                    video_sock: p.video_sock,
                    video_dst: p.video_dst,
                    video_key: p.video_key,
                    video_salt: p.video_salt,
                    video_ssrc: p.video_ssrc,
                    payload_type,
                    mtu,
                    audio_sock: p.audio_sock,
                    audio,
                    muted: st.mic_muted.clone(),
                    talk,
                    hevc: false,
                };
                match Stream::start(self.hub.clone(), params) {
                    Ok(s) => {
                        let slot = &mut st.slots[i];
                        slot.stream = Some(s);
                        slot.session = Some(ctx.session);
                        slot.selected = req.to_vec();
                    }
                    Err(e) => {
                        warn!(client = %self.cfg.name, "HomeKit: live view could not start: {e}");
                        self.end_slot(&mut st, i, "could not start");
                        return Err(status::UNABLE);
                    }
                }
            }
            // End
            0 => self.end_slot(&mut st, i, "the controller ended it"),
            // Suspend, Resume
            2 | 3 => {
                if let Some(s) = &st.slots[i].stream {
                    s.set_paused(command == 2);
                }
            }
            // Reconfigure: a new size and bitrate for the running view (Home lowers them when
            // the network gets worse and raises them again).
            4 => {
                let video = tlv::get(&items, 2).and_then(tlv::parse);
                let attrs = video.as_ref().and_then(|v| tlv::get(v, 3)).and_then(tlv::parse).unwrap_or_default();
                let rtp = video.as_ref().and_then(|v| tlv::get(v, 4)).and_then(tlv::parse).unwrap_or_default();
                let (width, height, fps) = (tlv::get_uint(&attrs, 1).unwrap_or(0) as u16, tlv::get_uint(&attrs, 2).unwrap_or(0) as u16, tlv::get_u8(&attrs, 3).unwrap_or(0));
                let max_kbps = tlv::get_uint(&rtp, 3).unwrap_or(0) as u16;
                match &st.slots[i].stream {
                    Some(s) if width > 0 && height > 0 => {
                        let (stream, want) = self.live_target(width, height, max_kbps);
                        info!(client = %self.cfg.name, "HomeKit: live view {i} reconfigure, {width}x{height}@{fps}, at most {max_kbps} kbit/s: {stream} as {}", want.describe());
                        let kbps = want.max_kbps.unwrap_or(0);
                        s.retarget(super::stream::Retarget { stream, want, kbps });
                    }
                    _ => debug!(client = %self.cfg.name, "HomeKit: live view {i} reconfigure without a running view or a size"),
                }
            }
            _ => {}
        }
        Ok(())
    }

    /// HKSV3: whether live view may start (Status Active).
    fn mt_active(st: &State) -> bool {
        st.switches.streaming && st.switches.rtp_streaming && st.opmode.homekit_active
    }

    /// HKSV3 Setup Endpoints on the multi-tier service: the camera's own keys and SSRCs.
    fn mt_setup(&self, req: &[u8], ctx: &Ctx) -> Result<(), i32> {
        let items = tlv::parse(req).ok_or(status::INVALID_VALUE)?;
        let sid = tlv::get(&items, 1).filter(|s| s.len() == 16).ok_or(status::INVALID_VALUE)?.to_vec();
        let mut st = self.state.lock().unwrap();
        if !Self::mt_active(&st) {
            info!(client = %self.cfg.name, "HKSV3: live view refused, streaming is off");
            let mut w = tlv::Writer::new();
            w.put(1, &sid).u8(2, SETUP_ERROR);
            st.mt_setup_response = w.done();
            return Ok(());
        }
        let addr = tlv::parse(tlv::get(&items, 3).ok_or(status::INVALID_VALUE)?).ok_or(status::INVALID_VALUE)?;
        let vsrtp = tlv::parse(tlv::get(&items, 4).ok_or(status::INVALID_VALUE)?).ok_or(status::INVALID_VALUE)?;
        let asrtp = tlv::parse(tlv::get(&items, 5).ok_or(status::INVALID_VALUE)?).ok_or(status::INVALID_VALUE)?;
        st.mt.retain(|m| m.stream.as_ref().is_none_or(|s| !s.finished()) && m.sid != sid);
        if st.mt.len() >= MT_SESSIONS {
            // Set up and never started: the oldest goes.
            if let Some(i) = st.mt.iter().position(|m| m.stream.is_none()) {
                st.mt.remove(i);
            } else {
                let mut w = tlv::Writer::new();
                w.put(1, &sid).u8(2, SETUP_BUSY);
                st.mt_setup_response = w.done();
                return Ok(());
            }
        }
        let (response, pending, said) = self.prepare_endpoints(&sid, &addr, &vsrtp, &asrtp, ctx, true)?;
        st.mt_setup_response = response;
        st.mt.push(MtSession { sid, session: ctx.session, pending: Some(pending), stream: None });
        info!(client = %self.cfg.name, "HKSV3: live view set up, {said}");
        Ok(())
    }

    /// HKSV3 RTP Streaming Control: Start (a video tier and the audio tier) or End.
    fn mt_control(&self, req: &[u8]) -> Result<Vec<u8>, i32> {
        let c = hksv3::parse_control(req).ok_or(status::INVALID_VALUE)?;
        let mut st = self.state.lock().unwrap();
        let Some(i) = st.mt.iter().position(|m| m.sid == c.session) else {
            return Ok(hksv3::control_answer(&c.session, 1));
        };
        let answer = match c.command {
            // End
            1 => {
                let m = st.mt.remove(i);
                let streaming = m.stream.is_some();
                if let Some(s) = m.stream {
                    info!(client = %self.cfg.name, "HKSV3: live view ended (the controller ended it), {} video packets sent", s.packets());
                }
                hksv3::control_answer(&c.session, if streaming { 0 } else { 2 })
            }
            // Start
            2 => {
                let tiers = self.tiers();
                let tier = c.video_tier.and_then(|id| tiers.iter().find(|t| t.id == id).cloned());
                match (tier, st.mt[i].stream.is_some(), Self::mt_active(&st), st.mt[i].pending.take()) {
                    (Some(tier), false, true, Some(p)) => {
                        let mtu = if p.video_dst.is_ipv6() { 1228 } else { 1378 };
                        let sound = c.audio_tier == Some(hksv3::AUDIO_TIER) && p.audio_dst.port() != 0 && crate::converter::available();
                        let audio = sound.then_some(super::stream::AudioParams {
                            dst: p.audio_dst,
                            key: p.audio_key,
                            salt: p.audio_salt,
                            ssrc: p.audio_ssrc,
                            payload_type: hksv3::AUDIO_PT,
                            packet_ms: 20,
                            clock_hz: 48_000,
                        });
                        let talk = self.hub.get(&tier.stream).map(|s| super::stream::TalkParams {
                            key: p.talk_key,
                            salt: p.talk_salt,
                            talker: crate::talk::Talker::start(s.cfg.source.clone(), format!("HomeKit: {}", self.cfg.name), tier.stream.clone()),
                            muted: st.speaker_muted.clone(),
                        });
                        let want = Self::tier_want(&tier, crate::convert::AudioCodec::Opus);
                        info!(
                            client = %self.cfg.name,
                            "HKSV3: live view start, tier {} ({}x{}, {} kbit/s): {}{}",
                            tier.id,
                            tier.width,
                            tier.height,
                            tier.avg_kbps,
                            tier.stream,
                            if tier.passthrough { " (H.265 as it is)" } else { " (converted to H.265)" }
                        );
                        let params = Params {
                            stream: tier.stream.clone(),
                            want,
                            label: format!("HomeKit: {}", self.cfg.name),
                            video_sock: p.video_sock,
                            video_dst: p.video_dst,
                            video_key: p.video_key,
                            video_salt: p.video_salt,
                            video_ssrc: p.video_ssrc,
                            payload_type: hksv3::VIDEO_PT,
                            mtu,
                            audio_sock: p.audio_sock,
                            audio,
                            muted: st.mic_muted.clone(),
                            talk,
                            hevc: true,
                            kbps: 0,
                        };
                        match Stream::start(self.hub.clone(), params) {
                            Ok(s) => {
                                st.mt[i].stream = Some(s);
                                hksv3::control_answer(&c.session, 0)
                            }
                            Err(e) => {
                                warn!(client = %self.cfg.name, "HKSV3: live view could not start: {e}");
                                st.mt.remove(i);
                                hksv3::control_answer(&c.session, 4)
                            }
                        }
                    }
                    (_, true, ..) => hksv3::control_answer(&c.session, 3),
                    (None, ..) => {
                        warn!(client = %self.cfg.name, "HKSV3: Start for an unknown tier {:?}", c.video_tier);
                        hksv3::control_answer(&c.session, 4)
                    }
                    _ => hksv3::control_answer(&c.session, 4),
                }
            }
            _ => hksv3::control_answer(&c.session, 4),
        };
        st.mt_control_response = answer.clone();
        Ok(answer)
    }

    /// HKSV3 Buffer Upload Command: Start uploads a clip from the fragment it names, Stop ends it.
    fn buffer_upload(&self, req: &[u8]) -> Result<Vec<u8>, i32> {
        let cmd = hksv3::parse_upload(req).ok_or(status::INVALID_VALUE)?;
        let uploads = self.uploads.as_ref().ok_or(status::UNABLE)?;
        let prov = Provisioning::new(&self.store);
        if matches!(cmd.command, 1 | 2) {
            let Some(creds) = prov.credentials() else {
                warn!(client = %self.cfg.name, "HKSV3: the hub asked for a clip, but the camera has no upload credentials yet");
                return Err(status::UNABLE);
            };
            let start = cmd.start.ok_or(status::INVALID_VALUE)?;
            let folder = prov.next_folder();
            info!(client = %self.cfg.name, "HKSV3: upload clip {} from {}", cmd.session, hksv3::iso8601(hksv3::from_ntp(start)));
            uploads.start(cmd.session, start, folder, creds);
        }
        if matches!(cmd.command, 2 | 3) {
            let stop = cmd.stop.ok_or(status::INVALID_VALUE)?;
            info!(client = %self.cfg.name, "HKSV3: stop clip {} at {}", cmd.session, hksv3::iso8601(hksv3::from_ntp(stop)));
            uploads.stop(cmd.session, stop, cmd.stop_action != Some(1));
        }
        Ok(hksv3::clip_id_tlv(cmd.session))
    }

    /// The HKSV3 accessory: no classic stream services; the services of the 2026 guide.
    fn services_hksv3(&self) -> Vec<Service> {
        const RW: &[&str] = &["pr", "pw", "ev"];
        const RWT: &[&str] = &["pr", "pw", "ev", "tw"];
        const CP: &[&str] = &["pr", "pw", "wr"];
        let mut motion = Self::motion_service(MOTION, "Motion");
        motion.characteristics.push(C::new(hksv3::MOTION_ENABLED, "8087", "bool", RWT));
        let mut s = vec![
            Service {
                iid: 1,
                ty: "3E",
                primary: false,
                linked: vec![],
                characteristics: vec![
                    C::new(IDENTIFY, "14", "bool", &["pw"]),
                    C::new(MANUFACTURER, "20", "string", &["pr"]),
                    C::new(MODEL, "21", "string", &["pr"]),
                    C::new(NAME, "23", "string", &["pr"]),
                    C::new(SERIAL, "30", "string", &["pr"]),
                    C::new(FIRMWARE, "52", "string", &["pr"]),
                    C::new(HARDWARE, "53", "string", &["pr"]),
                ],
            },
            Service { iid: 16, ty: "A2", primary: false, linked: vec![], characteristics: vec![C::new(PROTOCOL_VERSION, "37", "string", &["pr"])] },
            Service {
                iid: hksv3::CAPS,
                ty: "8010",
                primary: false,
                linked: vec![],
                characteristics: vec![C::new(hksv3::CAPS_VERSION, "37", "string", &["pr"]), C::new(hksv3::CAPS_VALUE, "8011", "tlv8", &["pr"])],
            },
            Service {
                iid: hksv3::GOM,
                ty: "8032",
                primary: false,
                linked: vec![],
                characteristics: vec![
                    C::new(hksv3::GOM_ACTIVE, "21B", "uint8", RW).range(0, 1, 1),
                    C::new(hksv3::GOM_STREAMING, "8041", "bool", RWT),
                    C::new(hksv3::GOM_INDICATOR, "21D", "uint8", RW).range(0, 1, 1),
                    C::new(hksv3::GOM_NIGHT, "11B", "bool", RW),
                ],
            },
            Service {
                iid: hksv3::MT,
                ty: "8031",
                primary: true,
                linked: vec![],
                characteristics: vec![
                    C::new(hksv3::MT_STREAMING, "8041", "bool", RWT),
                    C::new(hksv3::MT_STATUS, "75", "bool", &["pr", "ev"]),
                    C::new(hksv3::MT_VIDEO_TIERS, "8043", "tlv8", &["pr", "ev"]),
                    C::new(hksv3::MT_AUDIO_TIERS, "8044", "tlv8", &["pr", "ev"]),
                    C::new(hksv3::MT_RTP_CONFIG, "116", "tlv8", &["pr"]),
                    C::new(hksv3::MT_SETUP, "118", "tlv8", &["pr", "pw"]),
                    C::new(hksv3::MT_CONTROL, "8045", "tlv8", CP),
                    C::new(hksv3::MT_SENSOR, "805B", "data", &["pr"]),
                ],
            },
            Service { iid: 64, ty: "112", primary: false, linked: vec![], characteristics: vec![C::new(MIC_MUTE, "11A", "bool", RW)] },
            Service {
                iid: SPEAKER,
                ty: "113",
                primary: false,
                linked: vec![],
                characteristics: vec![C::new(SPEAKER_MUTE, "11A", "bool", RW), C::new(SPEAKER_VOLUME, "119", "uint8", RW).range(0, 100, 1)],
            },
            motion,
            Service {
                iid: DATA_STREAM,
                ty: "129",
                primary: false,
                linked: vec![],
                characteristics: vec![
                    C::new(DS_SUPPORTED, "130", "tlv8", &["pr"]),
                    C::new(DS_SETUP, "131", "tlv8", &["pr", "pw", "wr"]),
                    C::new(DS_VERSION, "37", "string", &["pr"]),
                ],
            },
            Service {
                iid: RECORDING,
                ty: "204",
                primary: false,
                linked: vec![DATA_STREAM, MOTION],
                characteristics: vec![
                    C::new(REC_ACTIVE, "B0", "uint8", &["pr", "pw", "ev", "tw"]).range(0, 1, 1),
                    C::new(REC_AUDIO_ACTIVE, "226", "uint8", &["pr", "pw", "ev", "tw"]).range(0, 1, 1),
                ],
            },
            Service {
                iid: hksv3::BUF,
                ty: "8000",
                primary: false,
                linked: vec![],
                characteristics: vec![
                    C::new(hksv3::BUF_UPLOAD, "8013", "tlv8", CP),
                    C::new(hksv3::BUF_ACTIVITY, "8017", "tlv8", &["pw"]),
                    C::new(hksv3::BUF_EVENT, "8014", "tlv8", CP),
                    C::new(hksv3::BUF_SEQ, "8015", "uint32", &["pr", "ev"]),
                    C::new(hksv3::BUF_POINT, "8016", "tlv8", &["pr", "pw"]),
                ],
            },
            Service {
                iid: hksv3::KEYS,
                ty: "8050",
                primary: false,
                linked: vec![],
                characteristics: vec![C::new(hksv3::KEY, "8051", "tlv8", &["pw", "tw"]), C::new(hksv3::KEY_ID, "8052", "tlv8", &["pr", "ev"])],
            },
            Service {
                iid: hksv3::CERTS,
                ty: "8080",
                primary: false,
                linked: vec![],
                characteristics: vec![
                    C::new(hksv3::CSR, "8081", "tlv8", CP),
                    C::new(hksv3::CERT, "8082", "tlv8", &["pr", "pw", "tw"]),
                    C::new(hksv3::CERT_STATUS, "8083", "tlv8", &["pr", "ev"]),
                ],
            },
        ];
        for i in self.classes() {
            s.push(Self::motion_service(CLASS_BASE + 16 * i as u64, &Self::class_name(i)));
        }
        s
    }

    /// HKSV3 reads; None: not an HKSV3 characteristic.
    fn read_hksv3(&self, iid: u64) -> Option<Result<Value, i32>> {
        let prov = Provisioning::new(&self.store);
        let st = self.state.lock().unwrap();
        Some(Ok(match iid {
            hksv3::CAPS_VERSION => json!(hksv3::SPEC_VERSION),
            hksv3::CAPS_VALUE => {
                drop(st);
                let tiers = self.tiers();
                let sensor = tiers.first().map_or((1920, 1080), |t| (t.width, t.height));
                b64(&hksv3::capabilities_tlv(&self.cfg.id, sensor, &tiers))
            }
            hksv3::GOM_ACTIVE => json!(st.opmode.homekit_active as u8),
            hksv3::GOM_STREAMING => json!(st.switches.streaming),
            hksv3::GOM_INDICATOR => json!(st.opmode.indicator as u8),
            hksv3::GOM_NIGHT => json!(st.opmode.night_vision),
            hksv3::MT_STREAMING => json!(st.switches.rtp_streaming),
            hksv3::MT_STATUS => json!(Self::mt_active(&st)),
            hksv3::MT_VIDEO_TIERS => {
                drop(st);
                b64(&hksv3::video_tiers_tlv(&self.tiers()))
            }
            hksv3::MT_AUDIO_TIERS => b64(&hksv3::audio_tiers_tlv()),
            // SRTP suite AES_CM_128_HMAC_SHA1_80
            hksv3::MT_RTP_CONFIG => b64(&[2, 1, 0]),
            hksv3::MT_SETUP => b64(&st.mt_setup_response),
            hksv3::MT_CONTROL => b64(&st.mt_control_response),
            hksv3::MT_SENSOR => b64(&hksv3::uuid(&self.cfg.id, "sensor")),
            hksv3::MOTION_ENABLED => json!(st.switches.motion_enabled),
            hksv3::BUF_UPLOAD | hksv3::BUF_EVENT => json!(""),
            hksv3::BUF_SEQ => json!(0),
            hksv3::BUF_POINT => b64(&prov.publishing_point()),
            hksv3::KEY_ID => b64(&prov.key_id_tlv()),
            hksv3::CERT => b64(&prov.certificate()),
            hksv3::CERT_STATUS => b64(&prov.status_tlv()),
            _ => return None,
        }))
    }

    /// HKSV3 writes; None: not an HKSV3 characteristic.
    fn write_hksv3(&self, iid: u64, value: &Value, ctx: &Ctx) -> Option<Result<Option<Value>, i32>> {
        let on = || value.as_bool().or_else(|| value.as_i64().map(|n| n != 0)).ok_or(status::INVALID_VALUE);
        let prov = Provisioning::new(&self.store);
        let tlv8 = || unb64(value);
        let provisioned = |what: &str, r: anyhow::Result<()>| -> Result<Option<Value>, i32> {
            match r {
                Ok(()) => {
                    info!(client = %self.cfg.name, "HKSV3: {what}");
                    self.raise(hksv3::CERT_STATUS, None);
                    Ok(None)
                }
                Err(e) => {
                    warn!(client = %self.cfg.name, "HKSV3: {what} refused: {e:#}");
                    Err(status::INVALID_VALUE)
                }
            }
        };
        Some(match iid {
            hksv3::GOM_STREAMING | hksv3::MT_STREAMING | hksv3::MOTION_ENABLED => (|| {
                let v = on()?;
                let mut st = self.state.lock().unwrap();
                let before = st.switches;
                match iid {
                    hksv3::GOM_STREAMING => st.switches.streaming = v,
                    hksv3::MT_STREAMING => st.switches.rtp_streaming = v,
                    _ => st.switches.motion_enabled = v,
                }
                if st.switches != before {
                    let _ = prov.set_switches(st.switches);
                    self.raise(iid, Some(ctx.session));
                    self.raise(hksv3::MT_STATUS, None);
                    if !Self::mt_active(&st) {
                        st.mt.clear();
                    }
                }
                Ok(None)
            })(),
            hksv3::GOM_ACTIVE => on().map(|v| {
                self.home_switched(v, ctx.session);
                None
            }),
            hksv3::GOM_INDICATOR | hksv3::GOM_NIGHT => (|| {
                let v = on()?;
                let mut st = self.state.lock().unwrap();
                let before = st.opmode;
                match iid {
                    hksv3::GOM_INDICATOR => st.opmode.indicator = v,
                    _ => st.opmode.night_vision = v,
                }
                if st.opmode != before {
                    self.save_opmode(&st.opmode);
                    self.raise(iid, Some(ctx.session));
                    self.raise(hksv3::MT_STATUS, None);
                }
                Ok(None)
            })(),
            hksv3::MT_SETUP => tlv8().and_then(|v| self.mt_setup(&v, ctx)).map(|_| None),
            hksv3::MT_CONTROL => tlv8().and_then(|v| self.mt_control(&v)).map(|a| Some(b64(&a))),
            hksv3::CSR => (|| {
                let v = tlv8()?;
                let nonce = tlv::parse(&v).and_then(|i| tlv::get(&i, 1).map(<[u8]>::to_vec)).ok_or(status::INVALID_VALUE)?;
                match prov.csr(&nonce, &self.device_id()) {
                    Ok(answer) => {
                        info!(client = %self.cfg.name, "HKSV3: certificate request made (P-256)");
                        Ok(Some(b64(&answer)))
                    }
                    Err(e) => {
                        warn!(client = %self.cfg.name, "HKSV3: certificate request failed: {e:#}");
                        Err(status::INVALID_VALUE)
                    }
                }
            })(),
            hksv3::CERT => tlv8().and_then(|v| provisioned(if v.is_empty() { "certificate cleared" } else { "client certificate received" }, prov.set_certificate(&v))),
            hksv3::KEY => tlv8().and_then(|v| {
                let r = prov.set_camera_key(&v).map(|n| {
                    self.raise(hksv3::KEY_ID, None);
                    debug!(client = %self.cfg.name, "HKSV3: Camera Key number {n}");
                });
                provisioned("Camera Key received", r)
            }),
            hksv3::BUF_POINT => tlv8().and_then(|v| provisioned(if v.is_empty() { "publishing point cleared" } else { "publishing point received" }, prov.set_publishing_point(&v))),
            hksv3::BUF_UPLOAD => tlv8().and_then(|v| self.buffer_upload(&v)).map(|a| Some(b64(&a))),
            hksv3::BUF_ACTIVITY => tlv8().map(|v| {
                if let Some((start, ms, record)) = hksv3::parse_activity(&v) {
                    debug!(client = %self.cfg.name, "HKSV3: verdict {} for {ms} ms from {}", if record { "record" } else { "do not record" }, hksv3::iso8601(hksv3::from_ntp(start)));
                }
                None
            }),
            // No events are queued here: hubs have not been seen to read the queue.
            hksv3::BUF_EVENT => Ok(Some(json!(""))),
            _ => return None,
        })
    }

    fn motion_service(iid: u64, _name: &str) -> Service {
        Service {
            iid,
            ty: "85",
            primary: false,
            linked: vec![],
            characteristics: vec![
                C::new(iid + 1, "22", "bool", &["pr", "ev"]),
                C::new(iid + 2, "75", "bool", &["pr", "ev"]),
                C::new(iid + 3, "23", "string", &["pr"]),
                C::new(iid + 4, "E3", "string", &["pr", "pw", "ev"]),
            ],
        }
    }

    fn classes(&self) -> impl Iterator<Item = usize> + use<> {
        let has = self.has_class;
        (0..has.len()).filter(move |i| has[*i])
    }

    fn class_name(i: usize) -> String {
        let n = CLASSES[i];
        n[..1].to_uppercase() + &n[1..]
    }
}

impl Accessory for Camera {
    fn services(&self) -> Vec<Service> {
        if self.cfg.hksv3 {
            return self.services_hksv3();
        }
        const RW: &[&str] = &["pr", "pw", "ev"];
        let camera = |iid: u64, primary: bool| Service {
            iid,
            ty: "110",
            primary,
            linked: vec![],
            characteristics: vec![
                C::new(iid + STREAMING_STATUS, "120", "tlv8", &["pr", "ev"]),
                C::new(iid + SUPPORTED_VIDEO, "114", "tlv8", &["pr"]),
                C::new(iid + SUPPORTED_AUDIO, "115", "tlv8", &["pr"]),
                C::new(iid + SUPPORTED_RTP, "116", "tlv8", &["pr"]),
                C::new(iid + SELECTED, "117", "tlv8", &["pr", "pw"]),
                C::new(iid + SETUP_ENDPOINTS, "118", "tlv8", &["pr", "pw"]),
                C::new(iid + ACTIVE, "B0", "uint8", RW).range(0, 1, 1),
            ],
        };
        let mut s = vec![
            Service {
                iid: 1,
                ty: "3E",
                primary: false,
                linked: vec![],
                characteristics: vec![
                    C::new(IDENTIFY, "14", "bool", &["pw"]),
                    C::new(MANUFACTURER, "20", "string", &["pr"]),
                    C::new(MODEL, "21", "string", &["pr"]),
                    C::new(NAME, "23", "string", &["pr"]),
                    C::new(SERIAL, "30", "string", &["pr"]),
                    C::new(FIRMWARE, "52", "string", &["pr"]),
                    C::new(HARDWARE, "53", "string", &["pr"]),
                ],
            },
            Service { iid: 16, ty: "A2", primary: false, linked: vec![], characteristics: vec![C::new(PROTOCOL_VERSION, "37", "string", &["pr"])] },
            camera(CAMERA[0], true),
            camera(CAMERA[1], false),
            Service { iid: 64, ty: "112", primary: false, linked: vec![], characteristics: vec![C::new(MIC_MUTE, "11A", "bool", RW)] },
            Service {
                iid: SPEAKER,
                ty: "113",
                primary: false,
                linked: vec![],
                characteristics: vec![C::new(SPEAKER_MUTE, "11A", "bool", RW), C::new(SPEAKER_VOLUME, "119", "uint8", RW).range(0, 100, 1)],
            },
            Self::motion_service(MOTION, "Motion"),
            Service {
                iid: 96,
                ty: "21A",
                primary: false,
                linked: vec![],
                characteristics: vec![
                    C::new(EVENT_SNAPSHOTS, "223", "uint8", RW).range(0, 1, 1),
                    C::new(PERIODIC_SNAPSHOTS, "225", "uint8", RW).range(0, 1, 1),
                    C::new(HOMEKIT_ACTIVE, "21B", "uint8", RW).range(0, 1, 1),
                    C::new(THIRD_PARTY_ACTIVE, "21C", "uint8", &["pr", "ev"]).range(0, 1, 1),
                    C::new(INDICATOR, "21D", "uint8", RW).range(0, 1, 1),
                    C::new(NIGHT_VISION, "11B", "bool", RW),
                ],
            },
            Service {
                iid: DATA_STREAM,
                ty: "129",
                primary: false,
                linked: vec![],
                characteristics: vec![
                    C::new(DS_SUPPORTED, "130", "tlv8", &["pr"]),
                    C::new(DS_SETUP, "131", "tlv8", &["pr", "pw", "wr"]),
                    C::new(DS_VERSION, "37", "string", &["pr"]),
                ],
            },
            Service {
                iid: RECORDING,
                ty: "204",
                primary: false,
                linked: vec![DATA_STREAM, MOTION],
                characteristics: vec![
                    C::new(REC_ACTIVE, "B0", "uint8", &["pr", "pw", "ev", "tw"]).range(0, 1, 1),
                    C::new(REC_SUPPORTED_CAMERA, "205", "tlv8", &["pr", "ev"]),
                    C::new(REC_SUPPORTED_VIDEO, "206", "tlv8", &["pr", "ev"]),
                    C::new(REC_SUPPORTED_AUDIO, "207", "tlv8", &["pr", "ev"]),
                    C::new(REC_SELECTED, "209", "tlv8", RW),
                    C::new(REC_AUDIO_ACTIVE, "226", "uint8", &["pr", "pw", "ev", "tw"]).range(0, 1, 1),
                ],
            },
        ];
        for i in self.classes() {
            s.push(Self::motion_service(CLASS_BASE + 16 * i as u64, &Self::class_name(i)));
        }
        s
    }

    fn read(&self, iid: u64, _ctx: &Ctx) -> Result<Value, i32> {
        if self.cfg.hksv3 {
            if let Some(r) = self.read_hksv3(iid) {
                return r;
            }
            // The classic stream and operating-mode characteristics are not there.
            if (CAMERA[0]..CAMERA[0] + 16).contains(&iid) || (CAMERA[1]..CAMERA[1] + 16).contains(&iid) || (96..=102).contains(&iid) || (130..=133).contains(&iid) {
                return Err(status::NOT_FOUND);
            }
        }
        let st = self.state.lock().unwrap();
        for (i, base) in CAMERA.iter().enumerate() {
            if !(base + 1..=base + 7).contains(&iid) {
                continue;
            }
            let slot = &st.slots[i];
            return Ok(match iid - base {
                STREAMING_STATUS => b64(&[1, 1, if slot.active { slot.status } else { STATUS_UNAVAILABLE }]),
                SUPPORTED_VIDEO => b64(&supported_video(if i == 0 { 1920 } else { 1280 })),
                SUPPORTED_AUDIO => b64(&supported_audio()),
                // SRTP suite AES_CM_128_HMAC_SHA1_80
                SUPPORTED_RTP => b64(&[2, 1, 0]),
                // While streaming is off: "suspended", as Apple's own cameras answer.
                SELECTED if Self::streaming_disabled(&st, i) => b64(&[1, 3, 2, 1, 2]),
                SELECTED => b64(&slot.selected),
                SETUP_ENDPOINTS if Self::streaming_disabled(&st, i) => b64(&[2, 1, SETUP_ERROR]),
                SETUP_ENDPOINTS => b64(&slot.setup_response),
                _ => json!(slot.active as u8),
            });
        }
        if iid >= CLASS_BASE {
            let (i, field) = (((iid - CLASS_BASE) / 16) as usize, (iid - CLASS_BASE) % 16);
            if !self.has_class.get(i).is_some_and(|has| *has) {
                return Err(status::NOT_FOUND);
            }
            return Ok(match field {
                1 => json!(st.classes[i] as u8),
                2 => json!(st.motion.is_some() as u8),
                _ => json!(Self::class_name(i)),
            });
        }
        Ok(match iid {
            MANUFACTURER => json!("umfula"),
            MODEL => json!("umfula HomeKit camera"),
            NAME => json!(self.cfg.name),
            SERIAL => json!(self.cfg.id),
            FIRMWARE => json!(env!("CARGO_PKG_VERSION")),
            HARDWARE => json!("1"),
            PROTOCOL_VERSION => json!("1.1.0"),
            MIC_MUTE => json!(st.mic_muted.load(std::sync::atomic::Ordering::Relaxed) as u8),
            SPEAKER_MUTE => json!(st.speaker_muted.load(std::sync::atomic::Ordering::Relaxed) as u8),
            SPEAKER_VOLUME => json!(st.speaker_volume),
            MOTION_DETECTED => json!(st.motion.unwrap_or(false) as u8),
            MOTION_ACTIVE => json!(st.motion.is_some() as u8),
            83 | 84 => json!("Motion"),
            EVENT_SNAPSHOTS => json!(st.opmode.event_snapshots as u8),
            PERIODIC_SNAPSHOTS => json!(st.opmode.periodic_snapshots as u8),
            HOMEKIT_ACTIVE => json!(st.opmode.homekit_active as u8),
            THIRD_PARTY_ACTIVE => json!(1),
            INDICATOR => json!(st.opmode.indicator as u8),
            NIGHT_VISION => json!(st.opmode.night_vision as u8),
            // HomeKit Data Stream over TCP.
            DS_SUPPORTED => b64(&[1, 3, 1, 1, 0]),
            DS_SETUP => b64(&[]),
            DS_VERSION => json!("1.0"),
            REC_ACTIVE => json!(st.recording.active as u8),
            REC_SUPPORTED_CAMERA => b64(&REC_CAMERA_CONFIG),
            REC_SUPPORTED_VIDEO => b64(&REC_VIDEO_CONFIG),
            REC_SUPPORTED_AUDIO => b64(&REC_AUDIO_CONFIG),
            REC_SELECTED => b64(&st.recording.selected),
            REC_AUDIO_ACTIVE => json!(st.recording.audio_active as u8),
            _ => return Err(status::NOT_FOUND),
        })
    }

    fn write(&self, iid: u64, value: &Value, ctx: &Ctx) -> Result<Option<Value>, i32> {
        if self.cfg.hksv3 {
            if let Some(r) = self.write_hksv3(iid, value, ctx) {
                return r;
            }
            if (CAMERA[0]..CAMERA[0] + 16).contains(&iid) || (CAMERA[1]..CAMERA[1] + 16).contains(&iid) || (96..=102).contains(&iid) || (130..=133).contains(&iid) {
                return Err(status::NOT_FOUND);
            }
        }
        let on = || value.as_bool().or_else(|| value.as_i64().map(|n| n != 0)).ok_or(status::INVALID_VALUE);
        for (i, base) in CAMERA.iter().enumerate() {
            match iid.checked_sub(*base) {
                Some(SETUP_ENDPOINTS) => return self.setup_endpoints(i, &unb64(value)?, ctx).map(|_| None),
                Some(SELECTED) => return self.selected_stream(i, &unb64(value)?, ctx).map(|_| None),
                Some(ACTIVE) => {
                    let active = on()?;
                    let mut st = self.state.lock().unwrap();
                    if st.slots[i].active != active {
                        st.slots[i].active = active;
                        if !active {
                            self.end_slot(&mut st, i, "streaming was switched off");
                        }
                        self.raise(iid, Some(ctx.session));
                        self.raise(base + STREAMING_STATUS, None);
                    }
                    return Ok(None);
                }
                _ => {}
            }
        }
        let mut st = self.state.lock().unwrap();
        match iid {
            IDENTIFY => info!(client = %self.cfg.name, "HomeKit: identify"),
            MIC_MUTE => {
                let v = on()?;
                if st.mic_muted.swap(v, std::sync::atomic::Ordering::Relaxed) != v {
                    self.raise(iid, Some(ctx.session));
                }
            }
            SPEAKER_MUTE => {
                let v = on()?;
                if st.speaker_muted.swap(v, std::sync::atomic::Ordering::Relaxed) != v {
                    self.raise(iid, Some(ctx.session));
                }
            }
            SPEAKER_VOLUME => {
                let v = value.as_u64().filter(|v| *v <= 100).ok_or(status::INVALID_VALUE)? as u8;
                if st.speaker_volume != v {
                    st.speaker_volume = v;
                    self.raise(iid, Some(ctx.session));
                }
            }
            // Names are kept by the controller; accept the write.
            84 => {}
            _ if iid >= CLASS_BASE && (iid - CLASS_BASE) % 16 == 4 => {}
            HOMEKIT_ACTIVE => {
                let v = on()?;
                drop(st);
                self.home_switched(v, ctx.session);
                return Ok(None);
            }
            EVENT_SNAPSHOTS | PERIODIC_SNAPSHOTS | INDICATOR | NIGHT_VISION => {
                let v = on()?;
                let before = st.opmode;
                match iid {
                    EVENT_SNAPSHOTS => st.opmode.event_snapshots = v,
                    PERIODIC_SNAPSHOTS => st.opmode.periodic_snapshots = v,
                    INDICATOR => st.opmode.indicator = v,
                    _ => st.opmode.night_vision = v,
                }
                if st.opmode != before {
                    self.save_opmode(&st.opmode);
                    self.raise(iid, Some(ctx.session));
                }
            }
            REC_ACTIVE | REC_AUDIO_ACTIVE => {
                let v = on()?;
                let before = st.recording.clone();
                if iid == REC_ACTIVE {
                    st.recording.active = v;
                } else {
                    st.recording.audio_active = v;
                }
                if st.recording != before {
                    info!(client = %self.cfg.name, "HomeKit: recording {} switched {}", if iid == REC_ACTIVE { "" } else { "audio" }, if v { "on" } else { "off" });
                    self.save_recording(&st.recording);
                    self.raise(iid, Some(ctx.session));
                    drop(st);
                    if iid == REC_ACTIVE && !v && let Some(ds) = &self.data_stream {
                        ds.stop_recordings("recording was switched off");
                    }
                    self.poke_recorder();
                    return Ok(None);
                }
            }
            REC_SELECTED => {
                st.recording.selected = unb64(value)?;
                let r = st.recording.clone();
                self.save_recording(&r);
                info!(client = %self.cfg.name, "HomeKit: recording configuration selected ({} bytes)", r.selected.len());
                self.raise(iid, Some(ctx.session));
                drop(st);
                self.poke_recorder();
                return Ok(None);
            }
            DS_SETUP => {
                drop(st);
                let ds = self.data_stream.as_ref().ok_or(status::UNABLE)?;
                return ds.setup(&unb64(value)?, ctx).map(|resp| Some(b64(&resp)));
            }
            _ => return Err(status::NOT_FOUND),
        }
        Ok(None)
    }

    fn session_closed(&self, session: u64) {
        let mut st = self.state.lock().unwrap();
        for i in 0..CAMERA.len() {
            if st.slots[i].session == Some(session) {
                self.end_slot(&mut st, i, "its connection closed");
            }
        }
        st.mt.retain(|m| m.session != session);
        drop(st);
        if let Some(ds) = &self.data_stream {
            ds.session_closed(session);
        }
    }

    fn snapshot(&self, width: u32, _height: u32, reason: i32) -> Picture<'_> {
        Box::pin(async move {
            {
                let st = self.state.lock().unwrap();
                let m = &st.opmode;
                let switched_off = !m.homekit_active || (!self.cfg.hksv3 && ((!m.event_snapshots && (reason < 0 || reason == 1)) || (!m.periodic_snapshots && reason <= 0)));
                if switched_off {
                    return Err("snapshots are switched off in Home".to_string());
                }
            }
            let snapshots = self.snapshots.as_ref().ok_or("snapshots are not available in this build")?;
            // A small picture comes from the smaller stream when the client has one.
            let name = match &self.cfg.sub {
                Some(sub) if width != 0 && width <= 640 => sub,
                _ => &self.cfg.stream,
            };
            snapshots.get(name, width.min(1920), 75).await.map(|b| b.to_vec()).map_err(|e| e.1)
        })
    }

    fn unpaired(&self) {
        let mut st = self.state.lock().unwrap();
        for i in 0..CAMERA.len() {
            self.end_slot(&mut st, i, "the camera was removed from Home");
        }
        st.recording = Recording::default();
        st.mt.clear();
        let r = st.recording.clone();
        drop(st);
        self.save_recording(&r);
        Provisioning::new(&self.store).clear();
        if let Some(ds) = &self.data_stream {
            ds.stop_recordings("the camera was removed from Home");
        }
    }
}

/// Follows the motion source while the camera is paired: on after 2 sightings
/// within 3 s, off after 10 s without one (what the earlier connector did).
pub async fn follow_motion(cam: Arc<Camera>, motion: Arc<Motion>) {
    const WINDOW: Duration = Duration::from_secs(3);
    const HOLD: Duration = Duration::from_secs(10);
    #[derive(Default)]
    struct Debounce {
        hits: Vec<Instant>,
        last: Option<Instant>,
        on: bool,
    }
    impl Debounce {
        fn feed(&mut self, hit: bool, available: bool, now: Instant) -> bool {
            if hit {
                self.last = Some(now);
                self.hits.push(now);
            }
            self.hits.retain(|t| now.duration_since(*t) <= WINDOW);
            if !self.on && self.hits.len() >= 2 {
                self.on = true;
            } else if self.on && (!available || self.last.is_none_or(|t| now.duration_since(t) >= HOLD)) {
                self.on = false;
            }
            self.on
        }
    }
    let mut main = Debounce::default();
    let mut classes: [Debounce; CLASSES.len()] = Default::default();
    let mut tick = tokio::time::interval(Duration::from_millis(500));
    loop {
        tick.tick().await;
        // Nobody to tell: do not wake the motion source.
        if !cam.paired.load(std::sync::atomic::Ordering::Relaxed) {
            continue;
        }
        let reply = motion.query(&cam.cfg.stream);
        let now = Instant::now();
        let available = reply.is_some();
        let (hit, mask) = reply.map(|r| (r.motion, r.class_mask)).unwrap_or((false, 0));
        let on = main.feed(hit, available, now);
        let mut cls = [false; CLASSES.len()];
        for (i, d) in classes.iter_mut().enumerate() {
            cls[i] = d.feed(hit && mask & (1 << i) != 0, available, now);
        }
        cam.set_motion(available.then_some(on), cls);
    }
}

/// Whether a classic HKSV recording of this stream has to ask for AAC: it has sound, none of it AAC, and the
/// client did not already choose its sound.
fn sound_needs_aac(want: &crate::convert::Want, info: Option<&crate::hub::StreamInfo>) -> bool {
    use crate::hub::Codec;
    let Some(info) = info else { return false };
    let mut audio = info.tracks.iter().filter(|t| !t.is_video()).peekable();
    !want.no_audio && want.audio.is_empty() && audio.peek().is_some() && audio.all(|t| t.codec != Codec::Aac)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_camera(tag: &str, hksv3: bool) -> (Arc<Camera>, broadcast::Receiver<Event>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("umfula-hk-privacy-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        test_camera_in(&dir, hksv3)
    }

    /// A camera on the pairing store in `dir` (kept, so a second one is the first after a restart).
    fn test_camera_in(dir: &std::path::Path, hksv3: bool) -> (Arc<Camera>, broadcast::Receiver<Event>, std::path::PathBuf) {
        let dir = dir.to_path_buf();
        let hub = Hub::start(&crate::config::Config::parse("").unwrap(), &Default::default(), &Default::default());
        let mut c = ClientConfig::for_stream("pan-cam", "homekit");
        c.hksv3 = hksv3;
        let (tx, rx) = broadcast::channel(64);
        (Camera::new(hub, c, Store::new(&dir), tx, None, [true; CLASSES.len()]), rx, dir)
    }

    fn raised(rx: &mut broadcast::Receiver<Event>) -> Vec<(u64, Option<u64>)> {
        let mut v = Vec::new();
        while let Ok(e) = rx.try_recv() {
            v.push((e.iid, e.except));
        }
        v
    }

    /// A camera paired in one form and switched to the other keeps its pairing, so an instance ID both forms use
    /// must be the same thing in both.
    #[tokio::test]
    async fn the_two_forms_share_no_instance_id_for_different_things() {
        let ids = |form: bool| {
            let (cam, _rx, dir) = test_camera(if form { "ids-hksv3" } else { "ids-classic" }, form);
            let mut ids = std::collections::BTreeMap::new();
            for s in cam.services() {
                assert!(ids.insert(s.iid, s.ty).is_none(), "{} twice", s.iid);
                for c in s.characteristics {
                    assert!(ids.insert(c.iid, c.ty).is_none(), "{} twice", c.iid);
                }
            }
            std::fs::remove_dir_all(&dir).unwrap();
            ids
        };
        let (classic, hksv3) = (ids(false), ids(true));
        let clash: Vec<_> = classic.iter().filter_map(|(i, a)| hksv3.get(i).filter(|b| *b != a).map(|b| (i, a, b))).collect();
        assert!(clash.is_empty(), "{clash:?}");
    }

    #[tokio::test]
    async fn camera_active_follows_home_and_the_cameras_privacy() {
        for form in [false, true] {
            let (cam, mut rx, dir) = test_camera(if form { "hksv3" } else { "classic" }, form);
            let iid = if form { hksv3::GOM_ACTIVE } else { HOMEKIT_ACTIVE };
            let (tx, mut privacy) = tokio::sync::mpsc::unbounded_channel();
            cam.link_privacy(tx);
            assert!(cam.homekit_active());
            // Switched off in Home: privacy on goes to the camera; the other controllers are told.
            cam.home_switched(false, 7);
            assert!(!cam.homekit_active());
            assert_eq!(privacy.try_recv().ok(), Some(true));
            assert!(raised(&mut rx).contains(&(iid, Some(7))));
            // The camera's state coming back: nothing changes, nothing is sent, nobody is told.
            assert!(!cam.switch_active(false, None, "by the camera's privacy mode"));
            assert!(raised(&mut rx).is_empty());
            assert!(privacy.try_recv().is_err());
            // The same write again in Home: no command.
            cam.home_switched(false, 7);
            assert!(privacy.try_recv().is_err());
            // Privacy switched off on the camera itself: every controller is told, nothing goes back.
            assert!(cam.switch_active(true, None, "as the camera's privacy mode ended"));
            assert!(cam.homekit_active());
            assert!(raised(&mut rx).contains(&(iid, None)));
            assert!(privacy.try_recv().is_err());
            // Kept across restarts like a write from Home.
            assert!(cam.switch_active(false, None, "by the camera's privacy mode"));
            drop(cam);
            let (again, _, _) = test_camera_in(&dir, form);
            assert!(!again.homekit_active());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn class_sensors_only_where_there_is_support() {
        for hksv3 in [false, true] {
            let hub = Hub::start(&crate::config::Config::parse("").unwrap(), &Default::default(), &Default::default());
            let dir = std::env::temp_dir().join(format!("umfula-hk-classes-{hksv3}-{}", std::process::id()));
            let mut c = ClientConfig::for_stream("pan-cam", "homekit");
            c.hksv3 = hksv3;
            let cam = Camera::new(hub, c, Store::new(&dir), broadcast::channel(4).0, None, [true, false, true]);
            let sensors: Vec<u64> = cam.services().iter().map(|s| s.iid).filter(|i| *i >= CLASS_BASE).collect();
            assert_eq!(sensors, [CLASS_BASE, CLASS_BASE + 32], "a sensor keeps its id whatever others there are");
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    /// Against a real broker, with a fake camera that answers `<base>/set` with a retained `<base>/state`
    /// like Thingino's add-on does. `UMFULA_TEST_MQTT=mqtt://127.0.0.1:1883 cargo test privacy_over_mqtt -- --ignored`
    #[tokio::test]
    #[ignore = "needs an MQTT broker in UMFULA_TEST_MQTT"]
    async fn privacy_over_mqtt() {
        use rumqttc::{AsyncClient, Event as Mq, MqttOptions, Packet, QoS};
        let broker = std::env::var("UMFULA_TEST_MQTT").expect("UMFULA_TEST_MQTT=mqtt://host:port");
        let base = format!("umfula-test/privacy-{}", std::process::id());
        let (state, set) = (format!("{base}/state"), format!("{base}/set"));
        let target = crate::config::MqttBroker::parse(&broker).unwrap();
        let (fake, mut ev) = AsyncClient::new(MqttOptions::new(format!("umfula-test-cam-{}", std::process::id()), target.host, target.port), 16);
        let (got_tx, mut got) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (subscribed_tx, subscribed) = tokio::sync::oneshot::channel();
        {
            let (fake, state, set) = (fake.clone(), state.clone(), set.clone());
            let mut subscribed_tx = Some(subscribed_tx);
            tokio::spawn(async move {
                loop {
                    match ev.poll().await {
                        Ok(Mq::Incoming(Packet::ConnAck(_))) => {
                            let _ = fake.try_subscribe(&set, QoS::AtLeastOnce);
                        }
                        Ok(Mq::Incoming(Packet::SubAck(_))) => {
                            if let Some(t) = subscribed_tx.take() {
                                let _ = t.send(());
                            }
                        }
                        Ok(Mq::Incoming(Packet::Publish(p))) if p.topic == set => {
                            let v = String::from_utf8_lossy(&p.payload).to_string();
                            let _ = fake.try_publish(&state, QoS::AtLeastOnce, true, v.clone());
                            let _ = got_tx.send(v);
                        }
                        Ok(_) => {}
                        Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
                    }
                }
            });
        }
        tokio::time::timeout(Duration::from_secs(5), subscribed).await.expect("broker").unwrap();
        async fn until(what: &str, f: impl Fn() -> bool) {
            for _ in 0..100 {
                if f() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!("{what}: not within 5 s");
        }
        // Privacy is on at the camera before umfula starts (retained): the camera wins.
        fake.publish(&state, QoS::AtLeastOnce, true, "ON").await.unwrap();
        let (cam, mut rx, dir) = test_camera("mqtt", false);
        let (tx, commands) = tokio::sync::mpsc::unbounded_channel();
        cam.link_privacy(tx);
        let task = tokio::spawn(super::super::privacy::follow(cam.clone(), broker.clone(), base.clone(), commands));
        until("retained ON switches the camera off", || !cam.homekit_active()).await;
        assert_eq!(raised(&mut rx), vec![(HOMEKIT_ACTIVE, None)]);

        // Switched on in Home: OFF goes out, the camera confirms, nothing flips back.
        cam.home_switched(true, 7);
        assert_eq!(tokio::time::timeout(Duration::from_secs(5), got.recv()).await.unwrap().as_deref(), Some("OFF"));
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(cam.homekit_active());
        assert_eq!(raised(&mut rx), vec![(HOMEKIT_ACTIVE, Some(7))]);

        // Off and on again quickly in Home: the late confirmation of the first is not applied.
        cam.home_switched(false, 7);
        cam.home_switched(true, 7);
        let mut sent = Vec::new();
        for _ in 0..2 {
            sent.push(tokio::time::timeout(Duration::from_secs(5), got.recv()).await.unwrap().unwrap());
        }
        assert_eq!(sent, ["ON", "OFF"]);
        tokio::time::sleep(Duration::from_secs(1)).await;
        assert!(cam.homekit_active());
        assert_eq!(raised(&mut rx), vec![(HOMEKIT_ACTIVE, Some(7)), (HOMEKIT_ACTIVE, Some(7))], "no flip from the camera's answers");

        // Privacy on from elsewhere (the camera's web UI): off in Home, every controller told, no command back.
        fake.publish(&state, QoS::AtLeastOnce, true, "ON").await.unwrap();
        until("privacy ON from the camera", || !cam.homekit_active()).await;
        assert_eq!(raised(&mut rx), vec![(HOMEKIT_ACTIVE, None)]);
        assert!(tokio::time::timeout(Duration::from_secs(1), got.recv()).await.is_err(), "nothing sent back");

        task.abort();
        fake.publish(&state, QoS::AtLeastOnce, true, "").await.unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn recordings_ask_for_aac_only_when_the_sound_is_something_else() {
        use crate::convert::{AudioCodec, Want};
        use crate::hub::{Codec, StreamInfo, Track};
        let t = |media: &str, codec: Codec, rtpmap: &str| Track {
            media: media.into(),
            codec,
            payload_type: 96,
            clock_rate: 16000,
            rtpmap: Some(rtpmap.into()),
            fmtp: None,
        };
        let video = t("video", Codec::H264, "H264/90000");
        let l16 = StreamInfo { tracks: vec![video.clone(), t("audio", Codec::Passthrough, "L16/16000/1")] };
        let aac = StreamInfo { tracks: vec![video.clone(), t("audio", Codec::Aac, "mpeg4-generic/16000/1")] };
        let silent = StreamInfo { tracks: vec![video] };
        assert!(sound_needs_aac(&Want::default(), Some(&l16)), "garage-cam: L16 gets converted");
        assert!(!sound_needs_aac(&Want::default(), Some(&aac)), "AAC cameras stay as they are");
        assert!(!sound_needs_aac(&Want::default(), Some(&silent)), "no sound, nothing to convert");
        assert!(!sound_needs_aac(&Want::default(), None), "not running yet: as it is");
        assert!(!sound_needs_aac(&Want { no_audio: true, ..Default::default() }, Some(&l16)));
        assert!(!sound_needs_aac(&Want { audio: vec![AudioCodec::Opus], ..Default::default() }, Some(&l16)));
    }

    #[test]
    fn live_view_size_fits_the_asked_box_at_the_camera_shape() {
        let v4 = Some((2560, 1440));
        assert_eq!(fit_height(1920, 1080, v4), 1080);
        assert_eq!(fit_height(1280, 720, v4), 720);
        // 4:3 boxes: the 16:9 picture that fits inside.
        assert_eq!(fit_height(640, 480, v4), 360);
        assert_eq!(fit_height(1280, 960, v4), 720);
        assert_eq!(fit_height(320, 240, v4), 180);
        assert_eq!(fit_height(480, 270, None), 270);
        assert_eq!(fit_height(320, 180, None), 180);
        // 4:3 camera: the height is the limit.
        assert_eq!(fit_height(1280, 720, Some((1280, 960))), 720);
        assert_eq!(fit_height(0, 0, None), 120);
    }

    /// The values the earlier connector (rhkd, HomeKit ADK) served, read with
    /// a HomeKit controller: Home has cached these for cameras paired under it.
    #[test]
    fn stream_configurations_match_the_earlier_connector() {
        assert_eq!(
            B64.encode(supported_video(1920)),
            "AcUBAQACHQEBAAAAAQEBAAABAQICAQAAAAIBAQAAAgECAwEAAwsBAoAHAgI4BAMBHgAAAwsBAgAFAgLAAwMBHgAAAwsBAgAFAgLQAgMBHgAAAwsBAgAEAgIAAwMBHgAAAwsBAoACAgLgAQMBHgAAAwsBAoACAgJoAQMBHgAAAwsBAuABAgJoAQMBHgAAAwsBAuABAgIOAQMBHgAAAwsBAkABAgLwAAMBHgAAAwsBAkABAgLwAAMBDwAAAwsBAkABAgK0AAMBHg=="
        );
        assert_eq!(
            B64.encode(supported_video(1280)),
            "AbYBAQACHQEBAAAAAQEBAAABAQICAQAAAAIBAQAAAgECAwEAAwsBAgAFAgLAAwMBHgAAAwsBAgAFAgLQAgMBHgAAAwsBAgAEAgIAAwMBHgAAAwsBAoACAgLgAQMBHgAAAwsBAoACAgJoAQMBHgAAAwsBAuABAgJoAQMBHgAAAwsBAuABAgIOAQMBHgAAAwsBAkABAgLwAAMBHgAAAwsBAkABAgLwAAMBDwAAAwsBAkABAgK0AAMBHg=="
        );
        assert_eq!(B64.encode(supported_audio()), "AQ4BAQMCCQEBAQIBAAMBAQIBAA==");
        assert_eq!(B64.encode(REC_CAMERA_CONFIG), "AQSgDwAAAggBAAAAAAAAAAMLAQEAAgYBBKAPAAA=");
        assert_eq!(B64.encode(REC_VIDEO_CONFIG), "AUoBAQACCwEBAQIBAAAAAgECAwsBAoAHAgI4BAMBHgAAAwsBAgAFAgLQAgMBHgAAAwsBAoAHAgI4BAMBDwAAAwsBAgAFAgLQAgMBDw==");
        assert_eq!(B64.encode(REC_AUDIO_CONFIG), "AQ4BAQACCQEBAQIBAAMBAQ==");
    }
}
