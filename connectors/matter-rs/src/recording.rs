//! Push AV Stream Transport recording: clips as CMAF/DASH, uploaded over HTTPS to the controller's server.
//!
//! A transport (AllocatePushTransport) names a TLS endpoint (tls.rs), an https URL ending in '/', the video
//! and audio streams, and when to push: Continuous (while Active), Command (ManuallyTriggerTransport) or
//! Motion. A push is one CMAF session: `session_<n>/index.mpd`, then per track `session_<n>/<track>/<track>.init`
//! and `session_<n>/<track>/segment_<1001+>.m4s`, then the final static `index.mpd` with a SegmentTimeline,
//! uploaded in that order with HTTP PUT, as connectedhomeip's camera example and its push AV server do.
//!
//! The picture is the camera's own H.264 from umfula's media socket, the sound its audio as Opus; a push
//! starts from umfula's key-frame cache, so it holds the seconds before the trigger (pre-roll). One recorder
//! thread per running push (writes the files with `umfula_cmaf`), one uploader thread behind it.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use log::{info, warn};
use rs_matter::dm::clusters::app::cam_av_stream::{AudioStream, StreamUsageEnum, VideoStream};
use rs_matter::dm::clusters::app::push_av_stream::{
    AllocatePushTransportRequest, ContainerFormatEnum, IngestMethodsEnum, ModifyPushTransportRequest, PushAvError,
    PushAvStreamHooks, TransportMotionTriggerTimeControlStruct, TransportOptionsStruct, TransportStatusEnum,
    TransportTriggerTypeEnum, TriggerActivationReasonEnum,
};
use rs_matter::dm::FabricIndex;

use crate::media::{Frame, Media};
use crate::tls::{TlsStore, upload_config};

/// Push AV Stream Transport status codes (StatusCodeEnum).
const INVALID_TLS_ENDPOINT: u8 = 2;
const INVALID_STREAM: u8 = 3;
const INVALID_URL: u8 = 4;
const INVALID_COMBINATION: u8 = 6;
const INVALID_TRIGGER_TYPE: u8 = 7;
const INVALID_TRANSPORT_STATUS: u8 = 8;
const INVALID_OPTIONS: u8 = 9;
const INVALID_STREAM_USAGE: u8 = 10;
const INVALID_PRE_ROLL_LENGTH: u8 = 12;

/// A soft privacy mode covers pushes of this usage (recordings, or live streaming).
fn private(usage: StreamUsageEnum) -> bool {
    match usage {
        StreamUsageEnum::Recording => crate::media::PRIVATE_RECORDING.load(Ordering::Relaxed),
        StreamUsageEnum::LiveView => crate::media::PRIVATE_LIVESTREAM.load(Ordering::Relaxed),
        _ => false,
    }
}

/// A Continuous push starts a new CMAF session after this long (segment numbers stop at 9999).
const MAX_SESSION: Duration = Duration::from_secs(60 * 60);
/// Without time control in the options or the trigger: 10 s, extended by 5 s per trigger, at most 30 s.
const DEFAULT_TIME: TimeControl = TimeControl { initial_s: 10, augmentation_s: 5, max_s: 30, blind_s: 0 };

#[derive(Clone, Copy, Debug)]
struct TimeControl {
    initial_s: u32,
    augmentation_s: u32,
    max_s: u32,
    blind_s: u32,
}

impl TimeControl {
    fn from(t: &TransportMotionTriggerTimeControlStruct<'_>) -> Option<Self> {
        Some(TimeControl {
            initial_s: t.initial_duration().ok()? as u32,
            augmentation_s: t.augmentation_duration().ok()? as u32,
            max_s: t.max_duration().ok()?,
            blind_s: t.blind_duration().ok()? as u32,
        })
    }
}

/// What a transport's options say, as the recorder needs it.
#[derive(Clone, Debug)]
struct Options {
    trigger: TransportTriggerTypeEnum,
    tls_endpoint: u16,
    url: String,
    usage: StreamUsageEnum,
    /// (stream id, track name)
    video: Option<(u16, String)>,
    audio: Option<(u16, String)>,
    segment_ms: u32,
    chunk_ms: u32,
    time: Option<TimeControl>,
    /// The motion zones as asked, and the zones they come to (None: anywhere; zones.rs).
    zone_list: crate::zones::ZoneList,
    zones: crate::zones::MotionZones,
    /// The streams were named the old way (VideoStreamID / AudioStreamID) only.
    single_ids: bool,
    /// The streams were named one way (lists or IDs), as an allocation must.
    one_way: bool,
    /// MaxPreRollLen (ms), if given.
    pre_roll_ms: Option<u16>,
}

/// An https URL ending in '/': (host, port, path).
fn split_url(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("https://")?;
    if !url.ends_with('/') || url.contains(['?', '#']) {
        return None;
    }
    let (authority, path) = rest.split_once('/').map(|(a, p)| (a, format!("/{p}")))?;
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if !h.ends_with(']') || h.starts_with('[') => (h.trim_matches(['[', ']']).to_string(), p.parse().ok()?),
        _ => (authority.to_string(), 443),
    };
    (!host.is_empty()).then_some((host, port, path))
}

fn parse_options(o: &TransportOptionsStruct<'_>) -> Result<Options, PushAvError> {
    let bad = |_| PushAvError::DynamicConstraint;
    let trigger_options = o.trigger_options().map_err(bad)?;
    let trigger = trigger_options.trigger_type().map_err(bad)?;
    let time = trigger_options.motion_time_control().map_err(bad)?.as_ref().and_then(TimeControl::from);
    let zone_list = crate::zones::motion_options(&trigger_options)?;
    // Streams as lists (VideoStreams / AudioStreams) or as single IDs (checked on allocation: one way, not
    // both, not neither; stored options read back carry both).
    let lists = o.video_streams().map_err(bad)?.is_some() || o.audio_streams().map_err(bad)?.is_some();
    let ids = o.video_stream_id().map_err(bad)?.is_some() || o.audio_stream_id().map_err(bad)?.is_some();
    let mut video = None;
    let mut audio = None;
    if let Some(list) = o.video_streams().map_err(bad)?
        && let Some(v) = list.iter().next()
    {
        let v = v.map_err(bad)?;
        video = Some((v.video_stream_id().map_err(bad)?, v.video_stream_name().map_err(bad)?.to_string()));
    }
    if video.is_none()
        && let Some(id) = o.video_stream_id().map_err(bad)?
    {
        video = Some((id.into_option().unwrap_or(u16::MAX), "video".to_string()));
    }
    if let Some(list) = o.audio_streams().map_err(bad)?
        && let Some(a) = list.iter().next()
    {
        let a = a.map_err(bad)?;
        audio = Some((a.audio_stream_id().map_err(bad)?, a.audio_stream_name().map_err(bad)?.to_string()));
    }
    if audio.is_none()
        && let Some(id) = o.audio_stream_id().map_err(bad)?
    {
        audio = Some((id.into_option().unwrap_or(u16::MAX), "audio".to_string()));
    }
    let container = o.container_options().map_err(bad)?;
    // CMAF options go with CMAF only; segments 500-65500 ms, chunks at most half a segment; no
    // metadata (the Metadata feature is off), as the connectedhomeip cluster checks them.
    let is_cmaf = container.container_type().map_err(bad)? == ContainerFormatEnum::CMAF;
    let (segment_ms, chunk_ms) = match (is_cmaf, container.cmaf_container_options().map_err(bad)?) {
        (true, Some(c)) => {
            let (segment, chunk) = (c.segment_duration().map_err(bad)?, c.chunk_duration().map_err(bad)?);
            if !(500..=65500).contains(&segment) || chunk > segment / 2 {
                return Err(PushAvError::DynamicConstraint);
            }
            if c.metadata_enabled().map_err(bad)?.is_some() {
                return Err(PushAvError::InvalidCommand);
            }
            (segment as u32, chunk as u32)
        }
        (false, None) => (4000, 0),
        _ => return Err(PushAvError::InvalidCommand),
    };
    if !is_cmaf || o.ingest_method().map_err(bad)? != IngestMethodsEnum::CMAFIngest {
        return Err(PushAvError::Status(INVALID_COMBINATION));
    }
    Ok(Options {
        trigger,
        tls_endpoint: o.tls_endpoint_id().map_err(bad)?,
        url: o.url().map_err(bad)?.to_string(),
        usage: o.stream_usage().map_err(bad)?,
        video,
        audio,
        segment_ms: segment_ms.max(500),
        chunk_ms,
        time,
        zone_list,
        zones: None,
        single_ids: ids && !lists,
        one_way: lists != ids,
        pre_roll_ms: trigger_options.max_pre_roll_len().map_err(bad)?,
    })
}

/// Something for the Matter side to report (the PushTransportBegin / End events).
pub enum RecEvent {
    Started { connection: u16, trigger: TransportTriggerTypeEnum, session: u64 },
    Ended { connection: u16, session: u64 },
    /// The camera's motion now, and where the moving objects are (0-1 of the frame; empty when the
    /// source does not say).
    Motion { on: bool, boxes: Vec<[f32; 4]> },
    /// Motion in this zone (the SDK tests' app pipe).
    Zone(u16),
}

/// A running push, as its transport sees it.
struct Clip {
    stop: Arc<AtomicBool>,
    /// How long the push lasts, from its start (s); extended by triggers. 0: until stopped.
    duration_s: Arc<AtomicU32>,
    done: Arc<AtomicBool>,
    started: Instant,
    session: u64,
}

struct Transport {
    fabric: FabricIndex,
    opts: Options,
    active: bool,
    session: u64,
    clip: Option<Clip>,
    /// When the last push's time ends: triggers in the blind time after it are ignored (motion only).
    blind_until: Option<Instant>,
    augmented: bool,
    /// Its motion (anywhere, or in its zones) was on at the last report.
    motion_was: bool,
}

/// The camera's allocated streams, read from the Camera AV Stream Management handler.
///
/// That handler is not  (single-thread mutexes); these are only called from the hooks, which run on
/// the Matter thread, never from the recorder threads.
pub struct Streams {
    pub videos: Box<dyn Fn() -> Vec<VideoStream>>,
    pub audios: Box<dyn Fn() -> Vec<AudioStream>>,
}
// SAFETY: called only on the Matter thread (see above).
unsafe impl Send for Streams {}
unsafe impl Sync for Streams {}

pub struct PushHooks {
    transports: Mutex<HashMap<u16, Transport>>,
    tls: &'static TlsStore,
    media: Option<Media>,
    streams: Streams,
    events: async_channel::Sender<RecEvent>,
    work_dir: PathBuf,
    /// An active Motion transport exists: the motion watcher runs (`watch_motion`).
    motion_wanted: Arc<AtomicBool>,
    motion_running: Arc<AtomicBool>,
    /// Zones with triggers exist: follow motion for their ZoneTriggered events too.
    zones_wanted: AtomicBool,
    /// When motion was last seen: anywhere (None) and per zone, for transports that become active
    /// while it goes on.
    last_motion: Mutex<HashMap<Option<u16>, Instant>>,
}

impl PushHooks {
    pub fn new(
        tls: &'static TlsStore,
        media: Option<Media>,
        streams: Streams,
        events: async_channel::Sender<RecEvent>,
        work_dir: PathBuf,
    ) -> Self {
        Self {
            transports: Mutex::new(HashMap::new()),
            tls,
            media,
            streams,
            events,
            work_dir,
            motion_wanted: Arc::default(),
            motion_running: Arc::default(),
            zones_wanted: AtomicBool::new(false),
            last_motion: Mutex::default(),
        }
    }

    /// Options that refer to things this camera has: the TLS endpoint, the streams, the URL.
    fn check(&self, fabric: FabricIndex, o: &mut Options) -> Result<(), PushAvError> {
        if self.tls.endpoint_tls(fabric, o.tls_endpoint).is_none() {
            return Err(PushAvError::Status(INVALID_TLS_ENDPOINT));
        }
        if split_url(&o.url).is_none() {
            return Err(PushAvError::Status(INVALID_URL));
        }
        if !matches!(o.usage, StreamUsageEnum::Recording | StreamUsageEnum::LiveView | StreamUsageEnum::Analysis) {
            return Err(PushAvError::Status(INVALID_STREAM_USAGE));
        }
        // A named stream must be allocated; "null" (u16::MAX here) means one of the usage, or any.
        if let Some((id, _)) = o.video.as_mut() {
            let videos = (self.streams.videos)();
            if *id == u16::MAX {
                // Null: the stream of this usage; none allocated = nothing to push (INVALID_IN_STATE).
                *id = videos
                    .iter()
                    .find(|v| v.stream_usage == o.usage)
                    .map(|v| v.video_stream_id)
                    .ok_or(PushAvError::InvalidInState)?;
            } else if !videos.iter().any(|v| v.video_stream_id == *id) {
                return Err(PushAvError::Status(INVALID_STREAM));
            }
        }
        if let Some((id, _)) = o.audio.as_mut() {
            let audios = (self.streams.audios)();
            if *id == u16::MAX {
                // Null: the stream of this usage; none allocated = nothing to push (INVALID_IN_STATE).
                *id = audios
                    .iter()
                    .find(|a| a.stream_usage == o.usage)
                    .map(|a| a.audio_stream_id)
                    .ok_or(PushAvError::InvalidInState)?;
            } else if !audios.iter().any(|a| a.audio_stream_id == *id) {
                return Err(PushAvError::Status(INVALID_STREAM));
            }
        }
        if o.video.is_none() && o.audio.is_none() {
            return Err(PushAvError::Status(INVALID_STREAM));
        }
        // A video stream named by ID: segments a whole number of its key-frame intervals (InvalidOptions),
        // and a pre-roll of at least one (InvalidPreRollLength), as the connectedhomeip camera app.
        if o.single_ids
            && let Some((id, _)) = &o.video
            && let Some(v) = (self.streams.videos)().iter().find(|v| v.video_stream_id == *id)
            && v.key_frame_interval > 0
        {
            if !o.segment_ms.is_multiple_of(v.key_frame_interval as u32) {
                return Err(PushAvError::Status(INVALID_OPTIONS));
            }
            if o.pre_roll_ms.is_some_and(|p| p != 0 && p < v.key_frame_interval) {
                return Err(PushAvError::Status(INVALID_PRE_ROLL_LENGTH));
            }
        }
        o.zones = crate::zones::check_zone_list(&o.zone_list, crate::zones::zone_known)?;
        Ok(())
    }

    /// Starts a push for transport `id` (a new CMAF session), lasting `duration_s` (0: until stopped).
    fn start_clip(&self, id: u16, t: &mut Transport, duration_s: u32) {
        let Some(media) = self.media.as_ref().map(Media::for_recording) else {
            warn!("umfula-matter: push {id}: no media socket");
            return;
        };
        let Some(tls) = self.tls.endpoint_tls(t.fabric, t.opts.tls_endpoint) else {
            warn!("umfula-matter: push {id}: its TLS endpoint is gone");
            return;
        };
        t.session += 1;
        let clip = Clip {
            stop: Arc::new(AtomicBool::new(false)),
            duration_s: Arc::new(AtomicU32::new(duration_s)),
            done: Arc::new(AtomicBool::new(false)),
            started: Instant::now(),
            session: t.session,
        };
        let job = Job {
            connection: id,
            session: t.session,
            opts: t.opts.clone(),
            tls,
            media,
            dir: self.work_dir.join(format!("conn{id}")).join(format!("session_{}", t.session)),
            stop: clip.stop.clone(),
            duration_s: clip.duration_s.clone(),
            done: clip.done.clone(),
            events: self.events.clone(),
        };
        info!(
            "umfula-matter: push {id} session {} starts ({:?}, {}), to {}",
            t.session,
            t.opts.trigger,
            if duration_s == 0 { "until stopped".to_string() } else { format!("{duration_s} s") },
            t.opts.url
        );
        std::thread::spawn(move || job.run());
        t.clip = Some(clip);
    }

    fn stop_clip(t: &mut Transport) {
        if let Some(c) = t.clip.take() {
            c.stop.store(true, Ordering::Relaxed);
        }
    }

    fn running(t: &Transport) -> Option<&Clip> {
        t.clip.as_ref().filter(|c| !c.done.load(Ordering::Relaxed))
    }

    /// A trigger (command or motion): a new push, or a longer one (augmentation, up to the maximum).
    /// A push that motion started is followed by its blind time, in which motion starts nothing; a
    /// command's push is not (as the connectedhomeip camera app, TC_PAVST_2_13).
    fn trigger(&self, id: u16, t: &mut Transport, time: TimeControl, manual: bool) -> bool {
        let now = Instant::now();
        let extended = Self::running(t).and_then(|c| {
            let elapsed = c.started.elapsed().as_secs() as u32;
            let dur = c.duration_s.load(Ordering::Relaxed);
            (dur != 0 && elapsed < dur).then(|| {
                let longer = (dur + time.augmentation_s).min(time.max_s.max(time.initial_s));
                c.duration_s.store(longer, Ordering::Relaxed);
                info!("umfula-matter: push {id} session {} extended to {longer} s", c.session);
                c.started + Duration::from_secs(longer as u64 + time.blind_s as u64)
            })
        });
        if let Some(blind_until) = extended {
            t.augmented = true;
            if t.blind_until.is_some() {
                t.blind_until = Some(blind_until);
            }
            return true;
        }
        if !manual && t.blind_until.is_some_and(|b| now < b) {
            info!("umfula-matter: push {id}: trigger in the blind time, ignored");
            return false;
        }
        let dur = time.initial_s.min(time.max_s.max(1)).max(1);
        t.augmented = false;
        self.start_clip(id, t, dur);
        t.blind_until = (!manual).then(|| now + Duration::from_secs(dur as u64 + time.blind_s as u64));
        true
    }

    /// Follows the camera's motion (umfula's motion source) while an active Motion transport exists: a thread
    /// that turns "motion on" into RecEvent::Motion, stopping once no Motion transport is active.
    fn watch_motion(&self, ts: &HashMap<u16, Transport>) {
        let wanted = self.zones_wanted.load(Ordering::Relaxed)
            || ts.values().any(|t| t.active && t.opts.trigger == TransportTriggerTypeEnum::Motion);
        self.motion_wanted.store(wanted, Ordering::Relaxed);
        if !wanted || self.motion_running.swap(true, Ordering::Relaxed) {
            return;
        }
        let Some(media) = self.media.clone() else {
            self.motion_running.store(false, Ordering::Relaxed);
            return;
        };
        let (want, running, events) = (self.motion_wanted.clone(), self.motion_running.clone(), self.events.clone());
        std::thread::spawn(move || {
            info!("umfula-matter: following the motion of {}", media.stream);
            while want.load(Ordering::Relaxed) {
                let r = media.follow_motion(
                    |state, boxes| {
                        let _ = events.try_send(RecEvent::Motion { on: state == Some(true), boxes });
                        want.load(Ordering::Relaxed)
                    },
                    || want.load(Ordering::Relaxed),
                );
                if let Err(e) = r {
                    warn!("umfula-matter: motion: {e}");
                    std::thread::sleep(Duration::from_secs(10));
                }
            }
            info!("umfula-matter: stopped following motion");
            running.store(false, Ordering::Relaxed);
        });
    }

    /// Follow motion also while zones have triggers (their ZoneTriggered events), not only for transports.
    pub fn watch_zones(&self, on: bool) {
        if self.zones_wanted.swap(on, Ordering::Relaxed) != on {
            self.watch_motion(&self.transports.lock().unwrap());
        }
    }

    /// Motion (from umfula's motion source) now, and the zones with motion now: a trigger for each active
    /// Motion transport whose motion (anywhere, or in one of its zones) has just come on.
    pub fn motion(&self, on: bool, zones: &[u16]) {
        if on {
            let now = Instant::now();
            let mut last = self.last_motion.lock().unwrap();
            last.insert(None, now);
            for z in zones {
                last.insert(Some(*z), now);
            }
        }
        let mut ts = self.transports.lock().unwrap();
        let mut ids = Vec::new();
        for (id, t) in ts.iter_mut() {
            let hit = on
                && match &t.opts.zones {
                    None => true,
                    Some(mine) => mine.iter().any(|z| zones.contains(z)),
                };
            if hit && !t.motion_was {
                ids.push(*id);
            }
            t.motion_was = hit;
        }
        self.trigger_motion(&mut ts, ids);
    }

    /// Motion in zone `zone` (the SDK tests' app pipe): a trigger for each active Motion transport that
    /// follows it.
    pub fn zone_motion(&self, zone: u16) {
        {
            let now = Instant::now();
            let mut last = self.last_motion.lock().unwrap();
            last.insert(None, now);
            last.insert(Some(zone), now);
        }
        let mut ts = self.transports.lock().unwrap();
        let ids = ts
            .iter()
            .filter(|(_, t)| t.opts.zones.as_ref().is_none_or(|z| z.contains(&zone)))
            .map(|(id, _)| *id)
            .collect();
        self.trigger_motion(&mut ts, ids);
    }

    fn trigger_motion(&self, ts: &mut HashMap<u16, Transport>, ids: Vec<u16>) {
        let ids: Vec<u16> = ids
            .into_iter()
            .filter(|id| ts.get(id).is_some_and(|t| t.active && t.opts.trigger == TransportTriggerTypeEnum::Motion && !private(t.opts.usage)))
            .collect();
        for id in ids {
            let t = ts.get_mut(&id).unwrap();
            let time = t.opts.time.unwrap_or(DEFAULT_TIME);
            let session_before = t.session;
            if self.trigger(id, t, time, false) && t.session != session_before {
                let _ = self.events.try_send(RecEvent::Started { connection: id, trigger: TransportTriggerTypeEnum::Motion, session: t.session });
            }
        }
    }

    /// Continuous pushes start a new session now and then.
    pub fn tick(&self) {
        let mut ts = self.transports.lock().unwrap();
        let ids: Vec<u16> = ts
            .iter()
            .filter(|(_, t)| t.active && t.opts.trigger == TransportTriggerTypeEnum::Continuous)
            .filter(|(_, t)| t.clip.as_ref().is_none_or(|c| c.done.load(Ordering::Relaxed) || c.started.elapsed() > MAX_SESSION))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            let t = ts.get_mut(&id).unwrap();
            Self::stop_clip(t);
            self.start_clip(id, t, 0);
            let _ = self.events.try_send(RecEvent::Started { connection: id, trigger: TransportTriggerTypeEnum::Continuous, session: t.session });
        }
    }
}

impl PushAvStreamHooks for PushHooks {
    async fn on_allocate(&self, connection_id: u16, fabric_index: FabricIndex, request: &AllocatePushTransportRequest<'_>) -> Result<(), PushAvError> {
        let o = request.transport_options().map_err(|_| PushAvError::DynamicConstraint)?;
        let mut opts = parse_options(&o)?;
        if !opts.one_way {
            return Err(PushAvError::InvalidCommand);
        }
        self.check(fabric_index, &mut opts)?;
        self.tls.add_ref(fabric_index, opts.tls_endpoint, 1);
        info!("umfula-matter: push transport {connection_id} allocated: {:?} {:?} to {}", opts.trigger, opts.usage, opts.url);
        self.transports.lock().unwrap().insert(
            connection_id,
            Transport { fabric: fabric_index, opts, active: false, session: 0, clip: None, blind_until: None, augmented: false, motion_was: false },
        );
        Ok(())
    }

    async fn on_deallocate(&self, connection_id: u16) -> Result<(), PushAvError> {
        if let Some(mut t) = self.transports.lock().unwrap().remove(&connection_id) {
            Self::stop_clip(&mut t);
            self.tls.add_ref(t.fabric, t.opts.tls_endpoint, -1);
            info!("umfula-matter: push transport {connection_id} deallocated");
        }
        self.watch_motion(&self.transports.lock().unwrap());
        Ok(())
    }

    async fn on_modify(&self, connection_id: u16, request: &ModifyPushTransportRequest<'_>) -> Result<(), PushAvError> {
        let o = request.transport_options().map_err(|_| PushAvError::DynamicConstraint)?;
        let mut opts = parse_options(&o)?;
        let mut ts = self.transports.lock().unwrap();
        let t = ts.get_mut(&connection_id).ok_or(PushAvError::NotFound)?;
        self.check(t.fabric, &mut opts)?;
        if opts.tls_endpoint != t.opts.tls_endpoint {
            self.tls.add_ref(t.fabric, t.opts.tls_endpoint, -1);
            self.tls.add_ref(t.fabric, opts.tls_endpoint, 1);
        }
        Self::stop_clip(t);
        t.opts = opts;
        info!("umfula-matter: push transport {connection_id} modified");
        self.watch_motion(&ts);
        Ok(())
    }

    async fn on_set_status(&self, connection_id: Option<u16>, status: TransportStatusEnum) -> Result<(), PushAvError> {
        let active = status == TransportStatusEnum::Active;
        let mut ts = self.transports.lock().unwrap();
        let ids: Vec<u16> = match connection_id {
            Some(id) => vec![id],
            None => ts.keys().copied().collect(),
        };
        // Not while a privacy mode covers the push (recording or live streaming).
        if active && ids.iter().any(|id| ts.get(id).is_some_and(|t| private(t.opts.usage))) {
            return Err(PushAvError::InvalidInState);
        }
        let mut recent_ids = Vec::new();
        for id in ids {
            let Some(t) = ts.get_mut(&id) else { continue };
            if t.active == active {
                continue;
            }
            t.active = active;
            info!("umfula-matter: push transport {id} {}", if active { "active" } else { "inactive" });
            if active {
                if t.opts.trigger == TransportTriggerTypeEnum::Continuous {
                    self.start_clip(id, t, 0);
                    let _ = self.events.try_send(RecEvent::Started { connection: id, trigger: TransportTriggerTypeEnum::Continuous, session: t.session });
                }
                // Motion still going on (within the first push's time) starts a push now.
                if t.opts.trigger == TransportTriggerTypeEnum::Motion {
                    let within = Duration::from_secs(t.opts.time.unwrap_or(DEFAULT_TIME).initial_s as u64);
                    let last = self.last_motion.lock().unwrap();
                    let recent = |k: Option<u16>| last.get(&k).is_some_and(|at| at.elapsed() < within);
                    let going_on = match &t.opts.zones {
                        None => recent(None),
                        Some(zones) => zones.iter().any(|z| recent(Some(*z))),
                    };
                    if going_on {
                        recent_ids.push(id);
                        t.motion_was = true;
                    }
                }
            } else {
                // The handler reports PushTransportEnd for it.
                Self::stop_clip(t);
            }
        }
        self.trigger_motion(&mut ts, recent_ids);
        self.watch_motion(&ts);
        Ok(())
    }

    async fn on_manually_trigger(
        &self,
        connection_id: u16,
        _activation_reason: TriggerActivationReasonEnum,
        time_control: Option<TransportMotionTriggerTimeControlStruct<'_>>,
        _user_defined: Option<&[u8]>,
    ) -> Result<(), PushAvError> {
        let mut ts = self.transports.lock().unwrap();
        let t = ts.get_mut(&connection_id).ok_or(PushAvError::NotFound)?;
        if !t.active {
            return Err(PushAvError::Status(INVALID_TRANSPORT_STATUS));
        }
        if private(t.opts.usage) {
            return Err(PushAvError::InvalidInState);
        }
        if t.opts.trigger == TransportTriggerTypeEnum::Continuous {
            return Err(PushAvError::Status(INVALID_TRIGGER_TYPE));
        }
        // A Command transport is told how long to push each time.
        if t.opts.trigger == TransportTriggerTypeEnum::Command && time_control.is_none() {
            return Err(PushAvError::DynamicConstraintError);
        }
        let time = time_control.as_ref().and_then(TimeControl::from).or(t.opts.time).unwrap_or(DEFAULT_TIME);
        self.trigger(connection_id, t, time, true);
        Ok(())
    }

    fn resolved_streams(&self, connection_id: u16) -> (Option<u16>, Option<u16>) {
        let ts = self.transports.lock().unwrap();
        match ts.get(&connection_id) {
            Some(t) if t.opts.single_ids => (t.opts.video.as_ref().map(|v| v.0), t.opts.audio.as_ref().map(|a| a.0)),
            _ => (None, None),
        }
    }

    async fn on_update_motion_zones(&self, connection_id: u16, options: &TransportOptionsStruct<'_>) -> Result<(), PushAvError> {
        let zone_list = crate::zones::motion_options(&options.trigger_options().map_err(|_| PushAvError::InvalidCommand)?)?;
        let zones = crate::zones::check_zone_list(&zone_list, crate::zones::zone_known)?;
        let mut ts = self.transports.lock().unwrap();
        let t = ts.get_mut(&connection_id).ok_or(PushAvError::NotFound)?;
        info!("umfula-matter: push transport {connection_id}: motion zones now {zones:?}");
        t.opts.zone_list = zone_list;
        t.opts.zones = zones;
        t.motion_was = false;
        Ok(())
    }

    fn cmaf_session_number(&self, connection_id: u16) -> Option<u64> {
        self.transports.lock().unwrap().get(&connection_id).map(|t| t.session).filter(|s| *s > 0)
    }
}

// ---------------------------------------------------------------------------------------------
// One push: recorder + uploader
// ---------------------------------------------------------------------------------------------

struct Job {
    connection: u16,
    session: u64,
    opts: Options,
    tls: crate::tls::EndpointTls,
    media: Media,
    dir: PathBuf,
    stop: Arc<AtomicBool>,
    duration_s: Arc<AtomicU32>,
    done: Arc<AtomicBool>,
    events: async_channel::Sender<RecEvent>,
}

/// A file to PUT: local path (None: `body` given) and the path under the URL.
struct Put {
    local: Option<PathBuf>,
    body: Vec<u8>,
    remote: String,
    content_type: &'static str,
}

/// Files of the writer that are complete (written as `.tmp`, then renamed).
fn ready(p: &Path) -> bool {
    p.exists() && !p.with_file_name(format!("{}.tmp", p.file_name().unwrap_or_default().to_string_lossy())).exists()
}

/// The writer's MPD with the names the server expects: `<track>/<track>.init`, `<track>/segment_$Number$.m4s`
/// from 1001.
fn rename_mpd(mpd: &str, names: &[String]) -> String {
    const PAT: &str = r##"initialization="#__$RepresentationID$__#.init" media="#__$RepresentationID$__#segment_$Number%04d$.m4s" startNumber=""##;
    let mut out = String::with_capacity(mpd.len());
    let mut rest = mpd;
    let mut i = 0;
    while let Some(pos) = rest.find(PAT) {
        let Some(name) = names.get(i) else { break };
        out.push_str(&rest[..pos]);
        let after = &rest[pos + PAT.len()..];
        let end = after.find('"').map(|e| e + 1).unwrap_or(0);
        out.push_str(&format!(r#"initialization="{name}/{name}.init" media="{name}/segment_$Number$.m4s" startNumber="1001""#));
        rest = &after[end..];
        i += 1;
    }
    out.push_str(rest);
    out
}

/// The final MPD: each SegmentTemplate gets a SegmentTimeline of its `count` segments of its duration.
fn add_timeline(mpd: &str, counts: &[u32]) -> String {
    let mut out = String::new();
    let mut i = 0;
    let mut lines = mpd.lines().peekable();
    while let Some(line) = lines.next() {
        if let Some(start) = line.find("<SegmentTemplate") {
            let indent = &line[..start];
            let duration = line.split("duration=\"").nth(1).and_then(|d| d.split('"').next()).unwrap_or("0");
            let count = counts.get(i).copied().unwrap_or(0).max(1);
            i += 1;
            let s = if count == 1 {
                format!("{indent}    <S t=\"0\" d=\"{duration}\" />")
            } else {
                format!("{indent}    <S t=\"0\" d=\"{duration}\" r=\"{}\" />", count - 1)
            };
            let timeline = format!("{indent}<SegmentTimeline>\n{s}\n{indent}</SegmentTimeline>");
            if line.trim_end().ends_with("/>") {
                out.push_str(&line.trim_end()[..line.trim_end().len() - 2].trim_end().to_string());
                out.push_str(">\n");
                out.push_str(&timeline);
                out.push('\n');
                out.push_str(&format!("{indent}</SegmentTemplate>\n"));
            } else {
                out.push_str(line);
                out.push('\n');
                out.push_str(&timeline);
                out.push('\n');
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

impl Job {
    fn run(self) {
        let id = self.connection;
        let session = self.session;
        let names: Vec<String> = self.opts.video.iter().chain(self.opts.audio.iter()).map(|(_, n)| n.clone()).collect();
        let (host, port, base) = split_url(&self.opts.url).unwrap_or_default();
        let prefix = format!("{base}session_{session}/");
        let cfg = match upload_config(&self.tls) {
            Ok(c) => c,
            Err(e) => {
                warn!("umfula-matter: push {id}: {e}");
                return self.finish(false);
            }
        };
        let (up_tx, up_rx) = std::sync::mpsc::channel::<Put>();
        let uploader = std::thread::spawn(move || upload_all(up_rx, cfg, &host, port));

        let natural = self.record(&names, &prefix, &up_tx);
        drop(up_tx);
        let (ok, failed) = uploader.join().unwrap_or((0, 1));
        info!("umfula-matter: push {id} session {session} ended: {ok} files uploaded, {failed} failed");
        let _ = std::fs::remove_dir_all(&self.dir);
        self.finish(natural);
    }

    fn finish(&self, natural: bool) {
        self.done.store(true, Ordering::Relaxed);
        // Stopped by the controller (Inactive, Deallocate): the handler reports the end itself.
        if natural && !self.stop.load(Ordering::Relaxed) {
            let _ = self.events.try_send(RecEvent::Ended { connection: self.connection, session: self.session });
        }
    }

    /// Writes the clip and queues its files; true when it ended on its own (its time was up).
    fn record(&self, names: &[String], prefix: &str, up: &std::sync::mpsc::Sender<Put>) -> bool {
        let id = self.connection;
        let has_video = self.opts.video.is_some();
        let has_audio = self.opts.audio.is_some();
        let (w, h) = self.media.info().ok().as_deref().and_then(crate::media::size).unwrap_or((1920, 1080));
        let cfg = umfula_cmaf::dash::Config {
            has_video,
            has_audio,
            width: w as u32,
            height: h as u32,
            frame_rate: 25,
            video_bitrate: if self.media.kbps > 0 { self.media.kbps.saturating_mul(1000) } else { 2_000_000 },
            audio_rate: 48_000,
            audio_channels: 1,
            audio_bitrate: 32_000,
            segment_ms: self.opts.segment_ms,
            chunk_ms: self.opts.chunk_ms,
        };
        let _ = std::fs::remove_dir_all(&self.dir);
        let mut writer = match umfula_cmaf::dash::Writer::new(&self.dir, cfg) {
            Ok(w) => w,
            Err(e) => {
                warn!("umfula-matter: push {id}: {e}");
                return false;
            }
        };
        let (vtx, vrx) = async_channel::bounded::<Frame>(256);
        let (atx, arx) = async_channel::bounded::<Frame>(256);
        if has_video {
            self.media.play(vtx, false);
        }
        if has_audio {
            self.media.play(atx, true);
        }
        let mut pump = Pump::new(&self.dir, names, prefix);
        let mut t0: Option<i64> = None;
        let mut video_ok = !has_video;
        let mut last_pts_ms = 0i64;
        let mut natural = false;
        let started = Instant::now();
        loop {
            if self.stop.load(Ordering::Relaxed) {
                break;
            }
            if private(self.opts.usage) {
                info!("umfula-matter: push {id}: privacy mode on, the push ends");
                natural = true;
                break;
            }
            let dur = self.duration_s.load(Ordering::Relaxed);
            // Time is counted from the first written frame: the clip holds its pre-roll plus its duration.
            if dur != 0 && t0.is_some() && last_pts_ms >= dur as i64 * 1000 {
                natural = true;
                break;
            }
            if t0.is_none() && started.elapsed() > Duration::from_secs(20) {
                warn!("umfula-matter: push {id}: no picture from the camera in 20 s");
                break;
            }
            // Video first (it decides where the clip starts), sound as it comes.
            let mut wrote = false;
            while let Ok(f) = vrx.try_recv() {
                if !video_ok {
                    if !f.key {
                        continue;
                    }
                    video_ok = true;
                }
                let base = *t0.get_or_insert(f.ts_us);
                let pts = (f.ts_us - base).max(0) * 9 / 100;
                last_pts_ms = last_pts_ms.max(pts / 90);
                if let Err(e) = writer.write(true, &f.data, pts, f.key) {
                    warn!("umfula-matter: push {id}: {e}");
                    return false;
                }
                wrote = true;
            }
            while let Ok(f) = arx.try_recv() {
                let Some(base) = t0.or((!has_video).then_some(f.ts_us)) else { continue };
                t0 = Some(base);
                if f.ts_us < base {
                    continue;
                }
                let pts = (f.ts_us - base) * 48 / 1000;
                if !has_video {
                    last_pts_ms = last_pts_ms.max(pts / 48);
                }
                if let Err(e) = writer.write(false, &f.data, pts, false) {
                    warn!("umfula-matter: push {id}: {e}");
                    return false;
                }
                wrote = true;
            }
            if wrote {
                pump.run(up, false);
            } else {
                std::thread::sleep(Duration::from_millis(10));
            }
            if vrx.is_closed() && arx.is_closed() && vrx.is_empty() && arx.is_empty() {
                warn!("umfula-matter: push {id}: the stream ended");
                break;
            }
        }
        // Closing the receivers stops the media in umfula.
        vrx.close();
        arx.close();
        if let Err(e) = writer.finish() {
            warn!("umfula-matter: push {id}: {e}");
        }
        pump.run(up, true);
        natural
    }
}

/// Queues the writer's files in the order the server takes them (MPD, inits, segments, final MPD).
struct Pump {
    dir: PathBuf,
    names: Vec<String>,
    prefix: String,
    started: bool,
    mpd_sent: bool,
    init_sent: Vec<bool>,
    next: Vec<u32>,
}

impl Pump {
    fn new(dir: &Path, names: &[String], prefix: &str) -> Self {
        Pump {
            dir: dir.to_path_buf(),
            names: names.to_vec(),
            prefix: prefix.to_string(),
            started: false,
            mpd_sent: false,
            init_sent: vec![false; names.len()],
            next: vec![1; names.len()],
        }
    }

    fn segment(&self, i: usize, n: u32) -> PathBuf {
        self.dir.join(format!("#__{i}__#segment_{n:04}.m4s"))
    }

    fn run(&mut self, up: &std::sync::mpsc::Sender<Put>, last: bool) {
        if !self.started {
            self.started = (0..self.names.len()).any(|i| ready(&self.segment(i, 1)));
            if !self.started {
                return;
            }
        }
        let mpd = self.dir.join("index.mpd");
        if !self.mpd_sent {
            let Ok(text) = std::fs::read_to_string(&mpd) else { return };
            // The first MPD is the dynamic one (a static one = the clip already ended: send the dynamic form).
            let text = if text.contains("type=\"static\"") { text.replace("type=\"static\"", "type=\"dynamic\"") } else { text };
            let _ = up.send(Put { local: None, body: rename_mpd(&text, &self.names).into_bytes(), remote: format!("{}index.mpd", self.prefix), content_type: "application/dash+xml" });
            self.mpd_sent = true;
        }
        for i in 0..self.names.len() {
            if !self.init_sent[i] {
                let p = self.dir.join(format!("#__{i}__#.init"));
                if !ready(&p) {
                    return;
                }
                let n = &self.names[i];
                let _ = up.send(Put { local: Some(p), body: Vec::new(), remote: format!("{}{n}/{n}.init", self.prefix), content_type: "video/mp4" });
                self.init_sent[i] = true;
            }
        }
        for i in 0..self.names.len() {
            loop {
                let p = self.segment(i, self.next[i]);
                if !ready(&p) {
                    break;
                }
                let n = &self.names[i];
                let _ = up.send(Put {
                    local: Some(p),
                    body: Vec::new(),
                    remote: format!("{}{n}/segment_{}.m4s", self.prefix, 1000 + self.next[i]),
                    content_type: "video/iso.segment",
                });
                self.next[i] += 1;
            }
        }
        if last {
            if let Ok(text) = std::fs::read_to_string(&mpd) {
                let counts: Vec<u32> = self.next.iter().map(|n| n - 1).collect();
                let text = add_timeline(&rename_mpd(&text, &self.names), &counts);
                let _ = up.send(Put { local: None, body: text.into_bytes(), remote: format!("{}index.mpd", self.prefix), content_type: "application/dash+xml" });
            }
        }
    }
}

/// PUTs the files in order; (uploaded, failed).
fn upload_all(rx: std::sync::mpsc::Receiver<Put>, cfg: Arc<rustls::ClientConfig>, host: &str, port: u16) -> (u32, u32) {
    let (mut ok, mut failed) = (0, 0);
    while let Ok(p) = rx.recv() {
        let body = match &p.local {
            Some(path) => match std::fs::read(path) {
                Ok(b) => b,
                Err(e) => {
                    warn!("umfula-matter: upload {}: {e}", p.remote);
                    failed += 1;
                    continue;
                }
            },
            None => p.body,
        };
        // Two tries: a server may close an idle connection.
        let mut result = put(&cfg, host, port, &p.remote, p.content_type, &body);
        if result.is_err() {
            result = put(&cfg, host, port, &p.remote, p.content_type, &body);
        }
        match result {
            Ok(code) if (200..300).contains(&code) => {
                ok += 1;
                log::debug!("umfula-matter: uploaded {} ({} bytes): {code}", p.remote, body.len());
            }
            Ok(code) => {
                failed += 1;
                warn!("umfula-matter: upload {} answered {code}", p.remote);
            }
            Err(e) => {
                failed += 1;
                warn!("umfula-matter: upload {}: {e}", p.remote);
            }
        }
        if let Some(path) = &p.local {
            let _ = std::fs::remove_file(path);
        }
    }
    (ok, failed)
}

/// One HTTP/1.1 PUT over TLS; the status code.
fn put(cfg: &Arc<rustls::ClientConfig>, host: &str, port: u16, path: &str, content_type: &str, body: &[u8]) -> Result<u16, String> {
    use std::net::ToSocketAddrs;
    let addr = (host, port).to_socket_addrs().map_err(|e| e.to_string())?.next().ok_or("no address")?;
    let tcp = std::net::TcpStream::connect_timeout(&addr, Duration::from_secs(5)).map_err(|e| e.to_string())?;
    tcp.set_read_timeout(Some(Duration::from_secs(20))).ok();
    tcp.set_write_timeout(Some(Duration::from_secs(20))).ok();
    let name = rustls::pki_types::ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
    let conn = rustls::ClientConnection::new(cfg.clone(), name).map_err(|e| e.to_string())?;
    let mut s = rustls::StreamOwned::new(conn, tcp);
    let head = format!(
        "PUT {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    s.write_all(head.as_bytes()).map_err(|e| e.to_string())?;
    s.write_all(body).map_err(|e| e.to_string())?;
    s.flush().map_err(|e| e.to_string())?;
    let mut resp = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match s.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                resp.extend_from_slice(&buf[..n]);
                if resp.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(e) if resp.is_empty() => return Err(e.to_string()),
            Err(_) => break,
        }
    }
    let line = String::from_utf8_lossy(&resp);
    line.split_whitespace().nth(1).and_then(|c| c.parse().ok()).ok_or_else(|| format!("no HTTP answer: {:?}", line.lines().next()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        assert_eq!(split_url("https://192.168.1.5:1234/streams/1/"), Some(("192.168.1.5".into(), 1234, "/streams/1/".into())));
        assert_eq!(split_url("https://host/"), Some(("host".into(), 443, "/".into())));
        assert_eq!(split_url("http://host/"), None);
        assert_eq!(split_url("https://host/a"), None);
        assert_eq!(split_url("https://host/a/?x=1"), None);
    }

    #[test]
    fn mpd_names_and_timeline() {
        let w = r##"<SegmentTemplate timescale="1000000" duration="4000000" initialization="#__$RepresentationID$__#.init" media="#__$RepresentationID$__#segment_$Number%04d$.m4s" startNumber="1">
</SegmentTemplate>
<SegmentTemplate timescale="1000000" duration="4000000" initialization="#__$RepresentationID$__#.init" media="#__$RepresentationID$__#segment_$Number%04d$.m4s" startNumber="1">"##;
        let r = rename_mpd(w, &["video".into(), "audio".into()]);
        assert!(r.contains(r#"initialization="video/video.init" media="video/segment_$Number$.m4s" startNumber="1001""#));
        assert!(r.contains(r#"initialization="audio/audio.init" media="audio/segment_$Number$.m4s" startNumber="1001""#));
        let t = add_timeline(&r, &[3, 1]);
        assert!(t.contains(r#"<S t="0" d="4000000" r="2" />"#), "{t}");
        assert!(t.contains(r#"<S t="0" d="4000000" />"#));
    }
}
