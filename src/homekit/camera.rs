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
}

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
}

// Where the earlier connector kept these, in its own format.
const KEY_OPMODE: u8 = 0x02;
const KEY_RECORDING: u8 = 0x03;

impl Camera {
    pub fn new(hub: Arc<Hub>, cfg: ClientConfig, store: Store, events: broadcast::Sender<Event>, snapshots: Option<Arc<Snapshots>>) -> Arc<Self> {
        let opmode = match store.get(kv::APP, KEY_OPMODE).as_deref() {
            Some([1, a, b, c, d, e]) => OpMode { homekit_active: *a != 0, event_snapshots: *b != 0, periodic_snapshots: *c != 0, indicator: *d != 0, night_vision: *e != 0 },
            _ => OpMode { homekit_active: true, event_snapshots: true, periodic_snapshots: true, indicator: false, night_vision: true },
        };
        let recording = match store.get(kv::APP, KEY_RECORDING).as_deref() {
            Some([1, active, audio, selected @ ..]) => Recording { active: *active != 0, audio_active: *audio != 0, selected: selected.to_vec() },
            _ => Recording::default(),
        };
        let slot = || Slot { active: true, ..Default::default() };
        let state = State { slots: [slot(), slot()], mic_muted: Arc::default(), speaker_muted: Arc::default(), speaker_volume: 100, opmode, recording, motion: None, classes: [false; CLASSES.len()] };
        Arc::new_cyclic(|me: &std::sync::Weak<Camera>| {
            let data_stream = Some(super::hds::DataStreams::new(me.clone(), format!("HomeKit: {}", cfg.name)));
            let paired = std::sync::atomic::AtomicBool::new(store.is_paired());
            Self { hub, cfg, store, events, snapshots, state: Mutex::new(state), paired, data_stream }
        })
    }

    /// The accessory was paired or unpaired.
    pub fn set_paired(&self, paired: bool) {
        self.paired.store(paired, std::sync::atomic::Ordering::Relaxed);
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
            for i in 0..CLASSES.len() as u64 {
                self.raise(CLASS_BASE + 16 * i + 2, None);
            }
        }
        for (i, (a, b)) in was_classes.iter().zip(classes).enumerate() {
            if *a != b {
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

    /// Which umfula stream a live view of this size reads: the smaller one
    /// when the client has it and the view is small or its bit rate is low,
    /// unless the other view already uses it.
    fn choose_stream(&self, st: &State, i: usize, width: u16, max_kbps: u16) -> String {
        let Some(sub) = self.cfg.sub.as_ref().filter(|s| **s != self.cfg.stream) else { return self.cfg.stream.clone() };
        let small = width <= 640 || (max_kbps != 0 && max_kbps < 1000);
        let main_kbps = self.hub.get(&self.cfg.stream).and_then(|s| s.measured().video_kbps).unwrap_or(0);
        let over_budget = max_kbps != 0 && main_kbps != 0 && (max_kbps as u32) < main_kbps;
        let _ = (st, i);
        if small || over_budget { sub.clone() } else { self.cfg.stream.clone() }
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
        let version = tlv::get_u8(&addr, 1).unwrap_or(0);
        let ip: IpAddr = tlv::get(&addr, 2).and_then(|b| std::str::from_utf8(b).ok()).and_then(|s| s.parse().ok()).ok_or(status::INVALID_VALUE)?;
        let vport = tlv::get_uint(&addr, 3).ok_or(status::INVALID_VALUE)? as u16;
        let aport = tlv::get_uint(&addr, 4).unwrap_or(0) as u16;
        let key: [u8; 16] = tlv::get(&vsrtp, 2).and_then(|k| k.try_into().ok()).ok_or(status::INVALID_VALUE)?;
        let salt: [u8; 14] = tlv::get(&vsrtp, 3).and_then(|k| k.try_into().ok()).ok_or(status::INVALID_VALUE)?;
        if tlv::get_u8(&vsrtp, 1) != Some(0) {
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
        let mut vs = tlv::Writer::new();
        vs.u8(1, 0).put(2, &key).put(3, &salt);
        let audio_key: [u8; 16] = tlv::get(&asrtp, 2).and_then(|k| k.try_into().ok()).unwrap_or([0; 16]);
        let audio_salt: [u8; 14] = tlv::get(&asrtp, 3).and_then(|k| k.try_into().ok()).unwrap_or([0; 14]);
        let mut aus = tlv::Writer::new();
        aus.u8(1, 0).put(2, &audio_key).put(3, &audio_salt);
        let mut w = tlv::Writer::new();
        w.put(1, &sid).u8(2, SETUP_OK).put(3, &a.0).put(4, &vs.0).put(5, &aus.0).u32(6, video_ssrc).u32(7, audio_ssrc);
        let slot = &mut st.slots[i];
        slot.setup_response = w.done();
        // A link-local IPv6 address only means something on one network interface: the one the
        // controller's own connection came in on.
        let scoped = |port: u16| match (ip, ctx.peer) {
            (IpAddr::V6(v6), SocketAddr::V6(peer)) if v6.is_unicast_link_local() => SocketAddr::V6(std::net::SocketAddrV6::new(v6, port, 0, peer.scope_id())),
            _ => SocketAddr::new(ip, port),
        };
        slot.pending = Some(Pending {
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
        });
        slot.session = Some(ctx.session);
        info!(client = %self.cfg.name, "HomeKit: live view {i} set up, controller {ip}:{vport} (audio {aport}), us {my_ip}:{my_vport}");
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
                let stream = self.choose_stream(&st, i, width, max_kbps);
                // Sound: HomeKit takes Opus here. The stream's own sound is converted to it, where
                // this build can convert; otherwise the view is silent.
                let mut want = self.cfg.want();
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
                    key: p.audio_key,
                    salt: p.audio_salt,
                    talker: crate::talk::Talker::start(s.cfg.source.clone(), format!("HomeKit: {}", self.cfg.name), stream.clone()),
                    muted: st.speaker_muted.clone(),
                });
                info!(client = %self.cfg.name, "HomeKit: live view {i} start, {width}x{height}@{fps}, at most {max_kbps} kbit/s, payload type {payload_type}, MTU {mtu}: {stream}");
                let params = Params {
                    stream,
                    want,
                    label: format!("HomeKit: {}", self.cfg.name),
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
            // Reconfigure: the stream is sent as the camera makes it, so there is nothing to change.
            4 => debug!(client = %self.cfg.name, "HomeKit: live view {i} reconfigure (kept as is)"),
            _ => {}
        }
        Ok(())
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

    fn class_name(i: usize) -> String {
        let n = CLASSES[i];
        n[..1].to_uppercase() + &n[1..]
    }
}

impl Accessory for Camera {
    fn services(&self) -> Vec<Service> {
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
        for i in 0..CLASSES.len() {
            s.push(Self::motion_service(CLASS_BASE + 16 * i as u64, &Self::class_name(i)));
        }
        s
    }

    fn read(&self, iid: u64, _ctx: &Ctx) -> Result<Value, i32> {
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
            if i >= CLASSES.len() {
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
            EVENT_SNAPSHOTS | PERIODIC_SNAPSHOTS | HOMEKIT_ACTIVE | INDICATOR | NIGHT_VISION => {
                let v = on()?;
                let before = st.opmode;
                match iid {
                    EVENT_SNAPSHOTS => st.opmode.event_snapshots = v,
                    PERIODIC_SNAPSHOTS => st.opmode.periodic_snapshots = v,
                    HOMEKIT_ACTIVE => st.opmode.homekit_active = v,
                    INDICATOR => st.opmode.indicator = v,
                    _ => st.opmode.night_vision = v,
                }
                if st.opmode != before {
                    self.save_opmode(&st.opmode);
                    self.raise(iid, Some(ctx.session));
                    if iid == HOMEKIT_ACTIVE {
                        info!(client = %self.cfg.name, "HomeKit: camera switched {}", if v { "on" } else { "off" });
                        if !v {
                            for i in 0..CAMERA.len() {
                                self.end_slot(&mut st, i, "the camera was switched off");
                            }
                        }
                        drop(st);
                        if !v && let Some(ds) = &self.data_stream {
                            ds.stop_recordings("the camera was switched off");
                        }
                        self.poke_recorder();
                        return Ok(None);
                    }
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
                if !m.homekit_active || (!m.event_snapshots && (reason < 0 || reason == 1)) || (!m.periodic_snapshots && reason <= 0) {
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
        let r = st.recording.clone();
        drop(st);
        self.save_recording(&r);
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

#[cfg(test)]
mod tests {
    use super::*;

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
