//! Motion for connectors: HomeKit's motion sensor, its class sensors and
//! HKSV recording.
//!
//! umfula does not look at the pictures for motion. It takes it from what
//! already does that work:
//!
//! - **camera**: the camera's own object detector. Thingino cameras publish
//!   rvd's boxes over MQTT (`thingino/<camera>/detections`, camdet-pub).
//!   umfula also says it is listening (`thingino/<camera>/consumer/umfula`
//!   = `online`, retained, `offline` as its MQTT will), so the camera
//!   publishes while umfula needs it;
//! - **frigate**: Frigate's tracked objects, from its websocket (`/ws`,
//!   `events`; ws:// or wss:// as the configured address is http or https),
//!   for cameras without a detector of their own.
//!
//! A stream's source is set on its panel: auto (the camera when it
//! publishes, else Frigate), camera, frigate or off; `camera:<name>` and
//! `frigate:<name>` use another name than the stream's.
//!
//! Only objects that move count, so a parked car is not motion. For the
//! camera umfula judges that itself from the boxes: an object moves when
//! the nearest box of its class about a second earlier is 2-25 % of the
//! frame away. The camera's own `moving` flag and track ids are not enough:
//! a parked car's box jitters and gets flagged, and a fast walker gets a new
//! track id in every set. One stray box is never motion (it has no earlier
//! box). A Frigate object counts while Frigate calls it active (not
//! stationary, not a false positive).
//!
//! Nothing runs until a connector asks (`MOTION` on its media socket); the
//! connections close a minute after the last question.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use futures::StreamExt;
use serde_json::{Value, json};
use tracing::{debug, info};

use crate::config::MotionConfig;

/// The classes a connector shows as sensors, in class-id order.
pub const CLASSES: [&str; 3] = ["person", "vehicle", "animal"];
/// Index for moving objects that are none of CLASSES: motion, no class.
const OTHER: usize = CLASSES.len();

/// How long one confirmed sighting counts as "moving now". The camera sends
/// a set every 0.5-1 s; the connector asks every 0.5 s.
const FRESH: Duration = Duration::from_millis(1500);
/// Boxes are compared with a set at least MOVE_AFTER and at most MOVE_WITHIN
/// earlier, so a slow walker has moved far enough to tell from jitter.
const MOVE_AFTER: Duration = Duration::from_millis(800);
const MOVE_WITHIN: Duration = Duration::from_secs(3);
/// Moved this far (fraction of the frame) = moving; farther = another object.
const MIN_MOVE: f32 = 0.02;
const MAX_JUMP: f32 = 0.25;
/// A source that has said nothing for this long is gone.
const STALE: Duration = Duration::from_secs(30);
/// After connecting, a source counts as there while it gets going.
const GRACE: Duration = Duration::from_secs(20);
/// A Frigate object with no news for this long is dropped.
const FRIGATE_HOLD: Duration = Duration::from_secs(60);
/// Connections close this long after the last question.
const IDLE: Duration = Duration::from_secs(60);

/// Maps a detector's label to one of CLASSES (None: OTHER).
pub fn class_of(label: &str) -> Option<usize> {
    match label.to_ascii_lowercase().as_str() {
        "person" | "people" | "pedestrian" => Some(0),
        "vehicle" | "car" | "truck" | "bus" | "motorcycle" | "motorbike" | "bicycle" | "boat" | "van" => Some(1),
        "animal" | "pet" | "dog" | "cat" | "bird" | "horse" | "sheep" | "cow" | "bear" | "deer" | "fox"
        | "raccoon" | "squirrel" | "rabbit" | "goat" => Some(2),
        _ => None,
    }
}

/// A stream's motion source, as set on its panel.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub enum Choice {
    #[default]
    Auto,
    Off,
    Camera(Option<String>),
    Frigate(Option<String>),
}

impl Choice {
    pub fn parse(s: &str) -> Result<Self, String> {
        let s = s.trim();
        let (kind, name) = match s.split_once(':') {
            Some((k, n)) => (k, Some(n.trim())),
            None => (s, None),
        };
        let name = match name {
            None => None,
            Some(n) if !n.is_empty() && n.len() <= 64 && n.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c)) => {
                Some(n.to_string())
            }
            Some(n) => return Err(format!("{n:?} is not a camera name")),
        };
        Ok(match (kind, name) {
            ("" | "auto", None) => Self::Auto,
            ("off", None) => Self::Off,
            ("camera", n) => Self::Camera(n),
            ("frigate", n) => Self::Frigate(n),
            _ => return Err(format!("{s:?}: use auto, camera, frigate or off")),
        })
    }

    pub fn spec(&self) -> String {
        match self {
            Self::Auto => "auto".into(),
            Self::Off => "off".into(),
            Self::Camera(None) => "camera".into(),
            Self::Frigate(None) => "frigate".into(),
            Self::Camera(Some(n)) => format!("camera:{n}"),
            Self::Frigate(Some(n)) => format!("frigate:{n}"),
        }
    }
}

/// What the motion source says now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Reply {
    pub source: &'static str,
    pub motion: bool,
    /// Bit n = CLASSES[n] is moving.
    pub class_mask: u16,
}

#[derive(Default)]
struct Seen {
    /// Last confirmed moving sighting per class (OTHER last).
    hit: [Option<Instant>; CLASSES.len() + 1],
    last_msg: Option<Instant>,
}

impl Seen {
    fn reply(&self, source: &'static str, now: Instant) -> Reply {
        let mut mask = 0u16;
        let mut motion = false;
        for (i, h) in self.hit.iter().enumerate() {
            if h.is_some_and(|t| now.duration_since(t) <= FRESH) {
                motion = true;
                if i < OTHER {
                    mask |= 1 << i;
                }
            }
        }
        Reply { source, motion, class_mask: mask }
    }
}

/// One set of boxes: each box's class and centre (0-1 of the frame).
type Boxes = Vec<(usize, f32, f32)>;

#[derive(Default)]
struct Camera {
    seen: Seen,
    /// Recent sets: when, and each box's class and centre (0-1 of the frame).
    history: VecDeque<(Instant, Boxes)>,
    /// Boxes of the objects confirmed moving lately: when, and x0, y0, x1, y1 (0-1 of the frame). For
    /// connectors that test detection zones (Matter Zone Management).
    moving: VecDeque<(Instant, [f32; 4])>,
}

#[derive(Default)]
struct FrigateCam {
    seen: Seen,
    /// Active objects: event id -> (class index, last news).
    active: HashMap<String, (usize, Instant)>,
}

struct Conn {
    task: tokio::task::AbortHandle,
    wanted: Instant,
    since: Instant,
    connected: bool,
}

#[derive(Default)]
struct State {
    cameras: HashMap<String, Camera>,
    frigate: HashMap<String, FrigateCam>,
    /// MQTT connections by camera name.
    mqtt: HashMap<String, Conn>,
    frigate_conn: Option<Conn>,
    /// Last question per stream, and what it was told (for the page).
    asked: HashMap<String, (Instant, Option<Reply>)>,
}

pub struct Motion {
    cfg: MotionConfig,
    choices: Mutex<BTreeMap<String, Choice>>,
    state: Mutex<State>,
    me: Weak<Motion>,
}

impl Motion {
    pub fn new(cfg: MotionConfig, saved: &BTreeMap<String, String>) -> Arc<Self> {
        let choices = saved
            .iter()
            .filter_map(|(s, c)| Choice::parse(c).ok().map(|c| (s.clone(), c)))
            .collect();
        let m = Arc::new_cyclic(|me| Self { cfg, choices: Mutex::new(choices), state: Mutex::default(), me: me.clone() });
        let weak = Arc::downgrade(&m);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(10)).await;
                let Some(m) = weak.upgrade() else { return };
                m.reap(Instant::now());
            }
        });
        m
    }

    pub fn configured(&self) -> bool {
        self.cfg.mqtt.is_some() || self.cfg.frigate.is_some()
    }

    /// The `[motion] mqtt` broker, also used for the cameras' privacy mode (HomeKit).
    pub fn broker(&self) -> Option<&str> {
        self.cfg.mqtt.as_deref()
    }

    pub fn choice(&self, stream: &str) -> Choice {
        self.choices.lock().unwrap().get(stream).cloned().unwrap_or_default()
    }

    /// Sets a stream's source; returns what to save (None = the default).
    pub fn set_choice(&self, stream: &str, choice: Choice) -> Option<String> {
        let mut c = self.choices.lock().unwrap();
        if choice == Choice::Auto {
            c.remove(stream);
            None
        } else {
            let spec = choice.spec();
            c.insert(stream.to_string(), choice);
            Some(spec)
        }
    }

    fn topic(&self, camera: &str) -> String {
        self.cfg.topic.as_deref().unwrap_or("thingino/{camera}/detections").replace("{camera}", camera)
    }

    /// A connector's question: is there motion on this stream now?
    /// None = the stream has no motion source (the sensor shows as
    /// unavailable).
    pub fn query(&self, stream: &str) -> Option<Reply> {
        let now = Instant::now();
        let choice = self.choice(stream);
        let mut st = self.state.lock().unwrap();
        refresh_frigate(&mut st, now);
        let reply = match &choice {
            Choice::Off => None,
            Choice::Camera(name) => {
                let cam = name.as_deref().unwrap_or(stream);
                self.want_mqtt(&mut st, cam, now);
                Self::camera_reply(&st, cam, now)
            }
            Choice::Frigate(name) => {
                let cam = name.as_deref().unwrap_or(stream);
                self.want_frigate(&mut st, now);
                Self::frigate_reply(&st, cam, now)
            }
            Choice::Auto => {
                self.want_mqtt(&mut st, stream, now);
                let fresh = st.cameras.get(stream).and_then(|c| c.seen.last_msg).is_some_and(|t| now.duration_since(t) < STALE);
                // The camera gets GRACE to speak before Frigate stands in, so a
                // camera that sends sparsely does not start on Frigate.
                let camera_starting = st.mqtt.get(stream).is_some_and(|c| now.duration_since(c.since) < GRACE);
                if fresh {
                    Self::camera_reply(&st, stream, now)
                } else {
                    self.want_frigate(&mut st, now);
                    let frigate_knows = st.frigate.get(stream).and_then(|c| c.seen.last_msg).is_some_and(|t| now.duration_since(t) < STALE);
                    if frigate_knows && !camera_starting {
                        Self::frigate_reply(&st, stream, now)
                    } else if camera_starting || st.frigate_conn.as_ref().is_some_and(|c| now.duration_since(c.since) < GRACE) {
                        // Still finding out which one has it.
                        Some(Reply { source: "starting", motion: false, class_mask: 0 })
                    } else {
                        None
                    }
                }
            }
        };
        let changed = st.asked.get(stream).map(|a| a.1.map(|r| (r.source, r.motion))) != Some(reply.map(|r| (r.source, r.motion)));
        if changed {
            match reply {
                Some(r) => info!(stream, source = r.source, motion = r.motion, classes = r.class_mask, "motion"),
                None => info!(stream, "motion: no source"),
            }
        }
        st.asked.insert(stream.to_string(), (now, reply));
        reply
    }

    /// Where the moving objects are now (x0, y0, x1, y1, 0-1 of the frame), when the camera's own
    /// detections are the source; empty otherwise (Frigate's boxes are not used).
    pub fn moving_boxes(&self, stream: &str) -> Vec<[f32; 4]> {
        let cam = match self.choice(stream) {
            Choice::Camera(name) => name.unwrap_or_else(|| stream.to_string()),
            Choice::Auto => stream.to_string(),
            Choice::Frigate(_) | Choice::Off => return Vec::new(),
        };
        let now = Instant::now();
        let st = self.state.lock().unwrap();
        st.cameras
            .get(&cam)
            .map(|c| c.moving.iter().filter(|(t, _)| now.duration_since(*t) <= FRESH).map(|(_, b)| *b).collect())
            .unwrap_or_default()
    }

    fn camera_reply(st: &State, cam: &str, now: Instant) -> Option<Reply> {
        let c = st.mqtt.get(cam)?;
        let seen = st.cameras.get(cam);
        let fresh = seen.and_then(|c| c.seen.last_msg).is_some_and(|t| now.duration_since(t) < STALE);
        if !fresh && !(c.connected && now.duration_since(c.since) < GRACE) {
            return None;
        }
        Some(seen.map(|c| c.seen.reply("camera", now)).unwrap_or(Reply { source: "camera", motion: false, class_mask: 0 }))
    }

    fn frigate_reply(st: &State, cam: &str, now: Instant) -> Option<Reply> {
        let c = st.frigate_conn.as_ref()?;
        let seen = st.frigate.get(cam);
        let fresh = seen.and_then(|c| c.seen.last_msg).is_some_and(|t| now.duration_since(t) < STALE);
        if !fresh && !(c.connected && now.duration_since(c.since) < GRACE) {
            return None;
        }
        Some(seen.map(|c| c.seen.reply("frigate", now)).unwrap_or(Reply { source: "frigate", motion: false, class_mask: 0 }))
    }

    fn want_mqtt(&self, st: &mut State, cam: &str, now: Instant) {
        let Some(broker) = self.cfg.mqtt.clone() else { return };
        if let Some(c) = st.mqtt.get_mut(cam) {
            c.wanted = now;
            return;
        }
        info!(camera = cam, "motion: listening to the camera's detections");
        let task = tokio::spawn(run_mqtt(self.me.clone(), broker, cam.to_string(), self.topic(cam))).abort_handle();
        st.mqtt.insert(cam.to_string(), Conn { task, wanted: now, since: now, connected: false });
    }

    fn want_frigate(&self, st: &mut State, now: Instant) {
        let Some(base) = self.cfg.frigate.clone() else { return };
        if let Some(c) = st.frigate_conn.as_mut() {
            c.wanted = now;
            return;
        }
        info!("motion: listening to Frigate");
        let task = tokio::spawn(run_frigate(self.me.clone(), base)).abort_handle();
        st.frigate_conn = Some(Conn { task, wanted: now, since: now, connected: false });
    }

    fn reap(&self, now: Instant) {
        let mut st = self.state.lock().unwrap();
        let idle: Vec<String> = st.mqtt.iter().filter(|(_, c)| now.duration_since(c.wanted) > IDLE).map(|(k, _)| k.clone()).collect();
        for cam in idle {
            if let Some(c) = st.mqtt.remove(&cam) {
                c.task.abort();
                st.cameras.remove(&cam);
                info!(camera = cam, "motion: stopped listening to the camera (nobody asks)");
            }
        }
        if st.frigate_conn.as_ref().is_some_and(|c| now.duration_since(c.wanted) > IDLE) {
            if let Some(c) = st.frigate_conn.take() {
                c.task.abort();
            }
            st.frigate.clear();
            info!("motion: stopped listening to Frigate (nobody asks)");
        }
        st.asked.retain(|_, a| now.duration_since(a.0) <= IDLE);
        for f in st.frigate.values_mut() {
            f.active.retain(|_, a| now.duration_since(a.1) <= FRIGATE_HOLD);
        }
    }

    fn set_connected(&self, mqtt_camera: Option<&str>, up: bool) {
        let mut st = self.state.lock().unwrap();
        let conn = match mqtt_camera {
            Some(cam) => st.mqtt.get_mut(cam),
            None => st.frigate_conn.as_mut(),
        };
        if let Some(c) = conn {
            if up && !c.connected {
                c.since = Instant::now();
            }
            c.connected = up;
        }
    }

    /// One set of boxes from the camera.
    fn on_camera(&self, cam: &str, payload: &[u8]) {
        let Ok(v) = serde_json::from_slice::<Value>(payload) else { return };
        let now = Instant::now();
        let mut st = self.state.lock().unwrap();
        let c = st.cameras.entry(cam.to_string()).or_default();
        camera_set(c, &v, now);
    }

    /// One message from Frigate's websocket.
    fn on_frigate(&self, text: &str) {
        let Ok(v) = serde_json::from_str::<Value>(text) else { return };
        let now = Instant::now();
        let mut st = self.state.lock().unwrap();
        frigate_message(&mut st.frigate, &v, now);
    }

    /// For the page: a stream's setting and what its connectors are told now.
    pub fn status(&self, stream: &str) -> Value {
        let now = Instant::now();
        let st = self.state.lock().unwrap();
        let asked = st.asked.get(stream);
        json!({
            "choice": self.choice(stream).spec(),
            "in_use": asked.is_some(),
            "source": asked.and_then(|a| a.1).map(|r| r.source),
            "motion": asked.and_then(|a| a.1).is_some_and(|r| r.motion),
            "classes": asked.and_then(|a| a.1).map(|r| {
                CLASSES.iter().enumerate().filter(|(i, _)| r.class_mask & (1 << i) != 0).map(|(_, n)| *n).collect::<Vec<_>>()
            }),
            "asked_ago": asked.map(|a| now.duration_since(a.0).as_secs()),
        })
    }
}

/// Applies one camera set (rvd `ivs-detections` + camdet-pub's `ts`).
fn camera_set(c: &mut Camera, v: &Value, now: Instant) {
    c.seen.last_msg = Some(now);
    let w = v["width"].as_f64().filter(|w| *w > 0.0).unwrap_or(640.0) as f32;
    let h = v["height"].as_f64().filter(|h| *h > 0.0).unwrap_or(360.0) as f32;
    // The newest set old enough to compare with.
    let before = c
        .history
        .iter()
        .rev()
        .find(|(t, _)| now.duration_since(*t) >= MOVE_AFTER && now.duration_since(*t) <= MOVE_WITHIN)
        .map(|(_, b)| b.clone());
    let mut boxes = Vec::new();
    for d in v["detections"].as_array().into_iter().flatten() {
        let (Some(x0), Some(y0), Some(x1), Some(y1)) = (d["x0"].as_f64(), d["y0"].as_f64(), d["x1"].as_f64(), d["y1"].as_f64()) else {
            continue;
        };
        let class = d["label"].as_str().and_then(class_of).unwrap_or(OTHER);
        let (cx, cy) = ((x0 + x1) as f32 / 2.0 / w, (y0 + y1) as f32 / 2.0 / h);
        boxes.push((class, cx, cy));
        // The camera's "still" is trusted; its "moving" is checked below.
        if d["moving"].as_bool() == Some(false) {
            continue;
        }
        let nearest = before
            .iter()
            .flatten()
            .filter(|(k, _, _)| *k == class)
            .map(|(_, x, y)| ((x - cx).powi(2) + (y - cy).powi(2)).sqrt())
            .fold(f32::INFINITY, f32::min);
        if (MIN_MOVE..=MAX_JUMP).contains(&nearest) {
            c.seen.hit[class] = Some(now);
            c.moving.push_back((now, [x0 as f32 / w, y0 as f32 / h, x1 as f32 / w, y1 as f32 / h].map(|v| v.clamp(0.0, 1.0))));
        }
    }
    while c.moving.front().is_some_and(|(t, _)| now.duration_since(*t) > FRESH) {
        c.moving.pop_front();
    }
    c.history.push_back((now, boxes));
    while c.history.front().is_some_and(|(t, _)| now.duration_since(*t) > MOVE_WITHIN) {
        c.history.pop_front();
    }
}

/// Applies one Frigate websocket message (`{"topic": .., "payload": ..}`).
fn frigate_message(cams: &mut HashMap<String, FrigateCam>, v: &Value, now: Instant) {
    let Some(topic) = v["topic"].as_str() else { return };
    if topic != "events" {
        // "<camera>/status/detect" and "<camera>/motion" say the camera exists.
        if let Some(cam) = topic.strip_suffix("/status/detect").or_else(|| topic.strip_suffix("/motion")) {
            cams.entry(cam.to_string()).or_default().seen.last_msg = Some(now);
        }
        return;
    }
    // The payload is a JSON string.
    let payload = match &v["payload"] {
        Value::String(s) => serde_json::from_str::<Value>(s).unwrap_or(Value::Null),
        other => other.clone(),
    };
    let after = &payload["after"];
    let (Some(cam), Some(id)) = (after["camera"].as_str(), after["id"].as_str()) else { return };
    let f = cams.entry(cam.to_string()).or_default();
    f.seen.last_msg = Some(now);
    let moving = payload["type"].as_str() != Some("end")
        && after["end_time"].is_null()
        && !after["false_positive"].as_bool().unwrap_or(false)
        && after["active"].as_bool().unwrap_or(true)
        && !after["stationary"].as_bool().unwrap_or(false);
    if moving {
        let class = after["label"].as_str().and_then(class_of).unwrap_or(OTHER);
        f.active.insert(id.to_string(), (class, now));
    } else {
        f.active.remove(id);
    }
    f.refresh(now);
}

impl FrigateCam {
    /// Frigate's active objects count as moving for as long as they are
    /// active (Frigate sends news only on changes), up to FRIGATE_HOLD.
    fn refresh(&mut self, now: Instant) {
        self.seen.hit = Default::default();
        for (class, at) in self.active.values() {
            if now.duration_since(*at) <= FRIGATE_HOLD {
                self.seen.hit[*class] = Some(now);
            }
        }
    }

    #[cfg(test)]
    fn moving(&self) -> usize {
        self.active.len()
    }
}

fn refresh_frigate(st: &mut State, now: Instant) {
    for f in st.frigate.values_mut() {
        f.refresh(now);
    }
}

async fn run_mqtt(me: Weak<Motion>, broker: String, cam: String, topic: String) {
    use rumqttc::{AsyncClient, Event, LastWill, MqttOptions, Packet, QoS};
    let consumer = match topic.rsplit_once('/') {
        Some((base, _)) => format!("{base}/consumer/umfula"),
        None => format!("{topic}/consumer/umfula"),
    };
    let Ok(target) = crate::config::MqttBroker::parse(&broker) else { return };
    let mut opts = MqttOptions::new(format!("umfula-{cam}-{}", std::process::id()), target.host, target.port);
    if let Some((user, pass)) = target.login {
        opts.set_credentials(user, pass);
    }
    opts.set_keep_alive(Duration::from_secs(15));
    opts.set_last_will(LastWill::new(&consumer, "offline", QoS::AtLeastOnce, true));
    let (client, mut events) = AsyncClient::new(opts, 16);
    loop {
        match events.poll().await {
            Ok(Event::Incoming(Packet::ConnAck(_))) => {
                debug!(camera = %cam, "motion: MQTT connected");
                let _ = client.try_subscribe(&topic, QoS::AtMostOnce);
                let _ = client.try_publish(&consumer, QoS::AtLeastOnce, true, "online");
                let Some(m) = me.upgrade() else { return };
                m.set_connected(Some(&cam), true);
            }
            Ok(Event::Incoming(Packet::Publish(p))) if p.topic == topic => {
                let Some(m) = me.upgrade() else { return };
                m.on_camera(&cam, &p.payload);
            }
            Ok(_) => {}
            Err(e) => {
                debug!(camera = %cam, "motion: MQTT: {e}");
                let Some(m) = me.upgrade() else { return };
                m.set_connected(Some(&cam), false);
                drop(m);
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

async fn run_frigate(me: Weak<Motion>, base: String) {
    let url = format!("{}/ws", base.trim_end_matches('/').replacen("http", "ws", 1));
    loop {
        match tokio_tungstenite::connect_async(url.as_str()).await {
            Ok((mut ws, _)) => {
                debug!("motion: Frigate connected");
                if let Some(m) = me.upgrade() {
                    m.set_connected(None, true);
                }
                while let Some(msg) = ws.next().await {
                    let Ok(msg) = msg else { break };
                    if let tokio_tungstenite::tungstenite::Message::Text(t) = msg {
                        let Some(m) = me.upgrade() else { return };
                        m.on_frigate(t.as_str());
                    }
                }
            }
            Err(e) => debug!("motion: Frigate {url}: {e}"),
        }
        let Some(m) = me.upgrade() else { return };
        m.set_connected(None, false);
        drop(m);
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A set of boxes: (label, track, moving, centre x, centre y) in a 640x360 frame.
    fn set(dets: &[(&str, u64, bool, f64, f64)]) -> Value {
        json!({
            "width": 640, "height": 360,
            "detections": dets.iter().map(|(l, t, m, x, y)| json!({
                "label": l, "track": t, "moving": m, "x0": x - 20.0, "y0": y - 40.0, "x1": x + 20.0, "y1": y + 40.0
            })).collect::<Vec<_>>()
        })
    }

    fn feed(c: &mut Camera, t0: Instant, ms: u64, dets: &[(&str, u64, bool, f64, f64)]) -> Reply {
        let t = t0 + Duration::from_millis(ms);
        camera_set(c, &set(dets), t);
        c.seen.reply("camera", t)
    }

    #[test]
    fn choices() {
        assert_eq!(Choice::parse("").unwrap(), Choice::Auto);
        assert_eq!(Choice::parse("off").unwrap(), Choice::Off);
        assert_eq!(Choice::parse("camera:entrance-cam").unwrap(), Choice::Camera(Some("entrance-cam".into())));
        assert_eq!(Choice::parse("frigate").unwrap().spec(), "frigate");
        assert!(Choice::parse("camera:a/b").is_err());
        assert!(Choice::parse("pixels").is_err());
        for s in ["auto", "off", "camera", "frigate", "camera:x", "frigate:garage-cam"] {
            assert_eq!(Choice::parse(s).unwrap().spec(), s);
        }
    }

    #[test]
    fn labels() {
        assert_eq!(class_of("Person"), Some(0));
        assert_eq!(class_of("car"), Some(1));
        assert_eq!(class_of("pet"), Some(2));
        assert_eq!(class_of("umbrella"), None);
    }

    #[test]
    fn walking_person_is_motion_even_with_new_track_ids() {
        let t0 = Instant::now();
        let mut c = Camera::default();
        assert!(!feed(&mut c, t0, 0, &[("person", 36, true, 460.0, 110.0)]).motion, "first sighting");
        assert!(!feed(&mut c, t0, 500, &[("person", 37, true, 420.0, 100.0)]).motion, "nothing a second back yet");
        let r = feed(&mut c, t0, 1000, &[("person", 38, true, 380.0, 95.0)]);
        assert!(r.motion);
        assert_eq!(r.class_mask, 1);
        assert!(!c.seen.reply("camera", t0 + Duration::from_millis(3000)).motion, "goes quiet");
    }

    #[test]
    fn moving_objects_keep_their_boxes_for_zones() {
        let t0 = Instant::now();
        let mut c = Camera::default();
        feed(&mut c, t0, 0, &[("person", 36, true, 460.0, 110.0)]);
        assert!(c.moving.is_empty(), "a first sighting is not moving yet");
        feed(&mut c, t0, 1000, &[("person", 38, true, 380.0, 95.0), ("vehicle", 40, false, 100.0, 300.0)]);
        // Only the walker's box, 0-1 of the frame (x 360-400 of 640, y 55-135 of 360).
        assert_eq!(c.moving.len(), 1);
        let b = c.moving[0].1;
        assert!((b[0] - 360.0 / 640.0).abs() < 1e-4 && (b[3] - 135.0 / 360.0).abs() < 1e-4, "{b:?}");
        // Gone once it is no longer fresh.
        feed(&mut c, t0, 3000, &[]);
        assert!(c.moving.is_empty());
    }

    #[test]
    fn jittering_parked_car_is_not_motion() {
        let t0 = Instant::now();
        let mut c = Camera::default();
        for (i, dx) in [0.0, 2.0, -1.0, 1.0, -2.0, 0.0, 2.0].iter().enumerate() {
            let r = feed(&mut c, t0, i as u64 * 500, &[("vehicle", 40, true, 203.0 + dx, 42.0)]);
            assert!(!r.motion, "set {i}: a box that only jitters");
        }
        // A car the camera calls still never counts, even when it is far from the last box.
        assert!(!feed(&mut c, t0, 4000, &[("vehicle", 41, false, 400.0, 42.0)]).motion);
    }

    #[test]
    fn stray_box_and_unrelated_objects_are_not_motion() {
        let t0 = Instant::now();
        let mut c = Camera::default();
        assert!(!feed(&mut c, t0, 0, &[("dog", 1, true, 100.0, 300.0)]).motion);
        // 1 s later a dog on the far side: another object, not this one moving.
        assert!(!feed(&mut c, t0, 1000, &[("dog", 2, true, 600.0, 40.0)]).motion);
        // A moving dog: class bit 2.
        assert_eq!(feed(&mut c, t0, 2000, &[("dog", 2, true, 630.0, 60.0)]).class_mask, 4);
    }

    #[test]
    fn frigate_events() {
        let t0 = Instant::now();
        let mut cams = HashMap::new();
        let ev = |kind: &str, id: &str, label: &str, stationary: bool| {
            json!({"topic": "events", "payload": json!({"type": kind, "after": {
                "id": id, "camera": "garage-cam", "label": label, "active": !stationary, "stationary": stationary,
                "false_positive": false, "end_time": null}}).to_string()})
        };
        frigate_message(&mut cams, &json!({"topic": "garage-cam/status/detect", "payload": "ON"}), t0);
        assert!(cams["garage-cam"].seen.last_msg.is_some());
        frigate_message(&mut cams, &ev("new", "a", "car", true), t0);
        assert_eq!(cams["garage-cam"].moving(), 0, "a stationary car is not motion");
        frigate_message(&mut cams, &ev("update", "b", "person", false), t0);
        let r = cams["garage-cam"].seen.reply("frigate", t0);
        assert!(r.motion);
        assert_eq!(r.class_mask, 1);
        frigate_message(&mut cams, &ev("end", "b", "person", false), t0);
        assert!(!cams["garage-cam"].seen.reply("frigate", t0).motion);
    }

    #[test]
    fn frigate_active_object_stays_moving() {
        let t0 = Instant::now();
        let mut st = State::default();
        let msg = json!({"topic": "events", "payload": json!({"type": "new", "after": {
            "id": "p", "camera": "c", "label": "person", "active": true, "stationary": false,
            "false_positive": false, "end_time": null}}).to_string()});
        frigate_message(&mut st.frigate, &msg, t0);
        let later = t0 + Duration::from_secs(10);
        assert!(!st.frigate["c"].seen.reply("frigate", later).motion, "without a refresh it would lapse");
        refresh_frigate(&mut st, later);
        assert!(st.frigate["c"].seen.reply("frigate", later).motion);
        refresh_frigate(&mut st, t0 + Duration::from_secs(90));
        assert!(!st.frigate["c"].seen.reply("frigate", t0 + Duration::from_secs(90)).motion);
    }

}
