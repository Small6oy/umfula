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
//! - **sensors**: any MQTT topics that say on or off, or count objects
//!   (`[motion.sensors]`, `[motion.cameras.<name>]`), as recorders and camera
//!   bridges publish them. What they say is taken as it is.
//!
//! A stream's source is set on its panel: auto (the camera's detections
//! under the stream's name), camera, off, or `camera:<name>` for another
//! name than the stream's.
//!
//! Only objects that move count, so a parked car is not motion. For the
//! camera umfula judges that itself from the boxes: an object moves when
//! the nearest box of its class about a second earlier is 2-25 % of the
//! frame away. The camera's own `moving` flag and track ids are not enough:
//! a parked car's box jitters and gets flagged, and a fast walker gets a new
//! track id in every set. One stray box is never motion (it has no earlier
//! box).
//!
//! Nothing runs until a connector asks (`MOTION` on its media socket); the
//! connections close a minute after the last question.

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tracing::{debug, info, warn};

use crate::config::{MotionConfig, SensorTopics};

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
            _ => return Err(format!("{s:?}: use auto, camera or off")),
        })
    }

    /// The camera's name for a stream with this choice.
    fn camera<'a>(&'a self, stream: &'a str) -> &'a str {
        match self {
            Self::Camera(Some(n)) => n,
            _ => stream,
        }
    }

    pub fn spec(&self) -> String {
        match self {
            Self::Auto => "auto".into(),
            Self::Off => "off".into(),
            Self::Camera(None) => "camera".into(),
            Self::Camera(Some(n)) => format!("camera:{n}"),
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
    sensors: Sensors,
    /// The last message on the boxes topic was something else.
    not_boxes: bool,
}

/// What a camera's on/off topics said last.
#[derive(Default)]
struct Sensors {
    /// By topic. None = the publisher does not know, or it is not on or off.
    said: HashMap<String, Option<bool>>,
    /// The `available` topics that say it is gone.
    gone: HashSet<String>,
}

impl Sensors {
    /// Applies one message; false when it is not understood.
    fn message(&mut self, topics: &SensorTopics, topic: &str, payload: &str) -> bool {
        if topics.available.list().iter().any(|t| t == topic) {
            if says_gone(payload) {
                self.gone.insert(topic.to_string());
                // Its last "on" may never get its "off".
                self.said.clear();
            } else {
                self.gone.remove(topic);
            }
            return true;
        }
        let on = on_or_off(payload);
        self.said.insert(topic.to_string(), on);
        on.is_some() || says_gone(payload)
    }

    fn reply(&self, topics: &SensorTopics) -> Option<Reply> {
        let lost = !self.said.is_empty() && self.said.values().all(Option::is_none);
        if lost || !self.gone.is_empty() {
            return None;
        }
        // Per class, then motion.
        let on = topics.sensors().map(|ts| ts.iter().any(|t| self.said.get(t) == Some(&Some(true))));
        let class_mask = (0..CLASSES.len()).filter(|i| on[*i]).fold(0, |m, i| m | 1 << i);
        Some(Reply { source: "sensors", motion: on.contains(&true), class_mask })
    }
}

/// `ON`/`OFF`, `true`/`false` (any case) or a number, where above 0 is on.
fn on_or_off(payload: &str) -> Option<bool> {
    match payload.trim().to_ascii_lowercase().as_str() {
        "on" | "true" => Some(true),
        "off" | "false" => Some(false),
        n => n.parse::<f64>().ok().filter(|n| n.is_finite()).map(|n| n > 0.0),
    }
}

/// The words publishers use for "not there"; anything else means it is.
fn says_gone(payload: &str) -> bool {
    matches!(
        payload.trim().to_ascii_lowercase().as_str(),
        "offline" | "stopped" | "disconnected" | "unavailable" | "unknown" | "disabled" | "off" | "false" | "0"
    )
}

struct Conn {
    task: tokio::task::AbortHandle,
    wanted: Instant,
    since: Instant,
    connected: bool,
    /// Why it is not connected.
    error: Option<String>,
}

#[derive(Default)]
struct State {
    cameras: HashMap<String, Camera>,
    /// MQTT connections by camera name.
    mqtt: HashMap<String, Conn>,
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
        self.cfg.mqtt.is_some()
    }

    /// The `[motion] mqtt` broker, also used for the cameras' privacy mode (HomeKit).
    pub fn broker(&self) -> Option<&str> {
        self.cfg.mqtt.as_deref()
    }

    /// Which of CLASSES a stream has a sensor for: with on/off topics, those
    /// that have one; a camera that publishes boxes may send any.
    pub fn classes(&self, stream: &str) -> [bool; CLASSES.len()] {
        match self.cfg.sensors_for(self.choice(stream).camera(stream)) {
            Some(t) => std::array::from_fn(|i| !t.sensors()[i].is_empty()),
            None => [true; CLASSES.len()],
        }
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
        let reply = match &choice {
            Choice::Off => None,
            _ if let Some(topics) = self.cfg.sensors_for(choice.camera(stream)) => {
                let cam = choice.camera(stream);
                self.want_mqtt(&mut st, cam, now);
                Self::sensor_reply(&st, &topics, cam, now)
            }
            Choice::Camera(name) => {
                let cam = name.as_deref().unwrap_or(stream);
                self.want_mqtt(&mut st, cam, now);
                Self::camera_reply(&st, cam, now)
            }
            Choice::Auto => {
                self.want_mqtt(&mut st, stream, now);
                let fresh = st.cameras.get(stream).and_then(|c| c.seen.last_msg).is_some_and(|t| now.duration_since(t) < STALE);
                // The camera gets GRACE to speak, so a camera that sends sparsely
                // does not start as "no source".
                let camera_starting = st.mqtt.get(stream).is_some_and(|c| now.duration_since(c.since) < GRACE);
                if fresh {
                    Self::camera_reply(&st, stream, now)
                } else if camera_starting {
                    // Still finding out whether the camera has it.
                    Some(Reply { source: "starting", motion: false, class_mask: 0 })
                } else {
                    None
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
    /// detections are the source; empty otherwise.
    pub fn moving_boxes(&self, stream: &str) -> Vec<[f32; 4]> {
        let cam = match self.choice(stream) {
            Choice::Camera(name) => name.unwrap_or_else(|| stream.to_string()),
            Choice::Auto => stream.to_string(),
            Choice::Off => return Vec::new(),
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

    /// On/off topics speak only when something changes, so silence is not
    /// "gone" as it is for boxes: the connection and `available` tell.
    fn sensor_reply(st: &State, topics: &SensorTopics, cam: &str, now: Instant) -> Option<Reply> {
        let c = st.mqtt.get(cam)?;
        if !c.connected {
            return (now.duration_since(c.since) < GRACE).then_some(Reply { source: "starting", motion: false, class_mask: 0 });
        }
        match st.cameras.get(cam) {
            Some(c) => c.sensors.reply(topics),
            None => Sensors::default().reply(topics),
        }
    }

    fn want_mqtt(&self, st: &mut State, cam: &str, now: Instant) {
        let Some(broker) = self.cfg.mqtt.clone() else { return };
        if let Some(c) = st.mqtt.get_mut(cam) {
            c.wanted = now;
            return;
        }
        let listen = match self.cfg.sensors_for(cam) {
            Some(t) => {
                info!(camera = cam, "motion: listening to the camera's sensor topics");
                Listen::Sensors(t)
            }
            None => {
                info!(camera = cam, "motion: listening to the camera's detections");
                Listen::Boxes(self.topic(cam))
            }
        };
        let task = tokio::spawn(run_mqtt(self.me.clone(), broker, cam.to_string(), listen)).abort_handle();
        st.mqtt.insert(cam.to_string(), Conn { task, wanted: now, since: now, connected: false, error: None });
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
        st.asked.retain(|_, a| now.duration_since(a.0) <= IDLE);
    }

    fn set_connected(&self, cam: &str, error: Option<String>) {
        let up = error.is_none();
        let mut st = self.state.lock().unwrap();
        if let Some(c) = st.mqtt.get_mut(cam) {
            c.error = error;
            if up && !c.connected {
                c.since = Instant::now();
            }
            c.connected = up;
        }
        if !up && let Some(c) = st.cameras.get_mut(cam) {
            // An "off" may be missed meanwhile; retained topics come again.
            c.sensors = Sensors::default();
        }
    }

    /// One message on a camera's on/off topics; false when it is not understood.
    fn on_sensor(&self, cam: &str, topics: &SensorTopics, topic: &str, payload: &[u8]) -> bool {
        let mut st = self.state.lock().unwrap();
        let c = st.cameras.entry(cam.to_string()).or_default();
        c.sensors.message(topics, topic, &String::from_utf8_lossy(payload))
    }

    /// One set of boxes from the camera.
    fn on_camera(&self, cam: &str, payload: &[u8]) -> bool {
        let v = serde_json::from_slice::<Value>(payload).ok().filter(Value::is_object);
        let now = Instant::now();
        let mut st = self.state.lock().unwrap();
        let c = st.cameras.entry(cam.to_string()).or_default();
        c.not_boxes = v.is_none();
        if let Some(v) = v {
            camera_set(c, &v, now);
        }
        !c.not_boxes
    }

    /// For the page: what is in the way of a camera's motion, or worth knowing.
    fn note(&self, st: &State, cam: &str) -> Option<String> {
        let conn = st.mqtt.get(cam)?;
        if let Some(e) = &conn.error {
            return Some(format!("The MQTT broker does not answer: {e}."));
        }
        if !conn.connected {
            return None;
        }
        let c = st.cameras.get(cam);
        let Some(topics) = self.cfg.sensors_for(cam) else {
            let topic = self.topic(cam);
            return match c {
                Some(c) if c.not_boxes => Some(format!("{topic} does not carry boxes. Topics that say on or off go in [motion.sensors].")),
                Some(c) if c.seen.last_msg.is_some() => None,
                _ => Some(format!("Nothing received on {topic}.")),
            };
        };
        let sensors = c.map(|c| &c.sensors);
        if let Some(t) = sensors.and_then(|s| topics.available.list().iter().find(|t| s.gone.contains(*t))) {
            return Some(format!("{t} says it is offline."));
        }
        let said = |t: &&String| sensors.and_then(|s| s.said.get(*t));
        let all: Vec<&String> = topics.sensors().into_iter().flatten().collect();
        if let Some(t) = all.iter().find(|t| said(t) == Some(&None)) {
            return Some(format!("{t} says neither on nor off."));
        }
        // One topic that speaks is enough: a camera may never see a bus.
        if all.iter().any(|t| said(t).is_some()) {
            return None;
        }
        // The motion topic, when there is one: it speaks first.
        let more = if all.len() > 1 { format!(" and {} more", all.len() - 1) } else { String::new() };
        Some(format!("Nothing yet on {}{more}. That is normal until something moves.", all.last()?))
    }

    /// For the page: a stream's setting and what its connectors are told now.
    pub fn status(&self, stream: &str) -> Value {
        let now = Instant::now();
        let choice = self.choice(stream);
        let st = self.state.lock().unwrap();
        let asked = st.asked.get(stream);
        json!({
            "choice": choice.spec(),
            "note": asked.and_then(|_| self.note(&st, choice.camera(stream))),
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

/// What one camera's MQTT connection listens to.
enum Listen {
    /// The camera's boxes, on this topic.
    Boxes(String),
    Sensors(SensorTopics),
}

async fn run_mqtt(me: Weak<Motion>, broker: String, cam: String, listen: Listen) {
    use rumqttc::{AsyncClient, Event, LastWill, MqttOptions, Packet, QoS, SubscribeFilter};
    // Only a camera that publishes boxes waits to hear that someone listens.
    let consumer = match &listen {
        Listen::Boxes(topic) => Some(format!("{}/consumer/umfula", topic.rsplit_once('/').map_or(topic.as_str(), |(base, _)| base))),
        Listen::Sensors(_) => None,
    };
    let Ok(target) = crate::config::MqttBroker::parse(&broker) else { return };
    let mut opts = MqttOptions::new(format!("umfula-{cam}-{}", std::process::id()), target.host, target.port);
    if let Some((user, pass)) = target.login {
        opts.set_credentials(user, pass);
    }
    opts.set_keep_alive(Duration::from_secs(15));
    if let Some(consumer) = &consumer {
        opts.set_last_will(LastWill::new(consumer, "offline", QoS::AtLeastOnce, true));
    }
    let (client, mut events) = AsyncClient::new(opts, 16);
    // Say a problem once, not every 5 s or with every message.
    let (mut down, mut puzzled) = (false, false);
    loop {
        match events.poll().await {
            Ok(Event::Incoming(Packet::ConnAck(_))) => {
                debug!(camera = %cam, "motion: MQTT connected");
                down = false;
                match &listen {
                    Listen::Boxes(topic) => {
                        let _ = client.try_subscribe(topic, QoS::AtMostOnce);
                    }
                    // A lost "off" would leave the sensor on.
                    Listen::Sensors(t) => {
                        let _ = client.try_subscribe_many(t.all().map(|topic| SubscribeFilter::new(topic.clone(), QoS::AtLeastOnce)));
                    }
                }
                if let Some(consumer) = &consumer {
                    let _ = client.try_publish(consumer, QoS::AtLeastOnce, true, "online");
                }
                let Some(m) = me.upgrade() else { return };
                m.set_connected(&cam, None);
            }
            Ok(Event::Incoming(Packet::Publish(p))) => {
                let Some(m) = me.upgrade() else { return };
                let (understood, wanted) = match &listen {
                    Listen::Boxes(topic) if p.topic == *topic => (m.on_camera(&cam, &p.payload), "boxes (on/off topics go in [motion.sensors])"),
                    Listen::Boxes(_) => continue,
                    Listen::Sensors(t) => (m.on_sensor(&cam, t, &p.topic, &p.payload), "ON/OFF, true/false or a number"),
                };
                if !understood && !puzzled {
                    puzzled = true;
                    warn!(camera = %cam, topic = %p.topic, "motion: the message is not {wanted}");
                }
            }
            Ok(_) => {}
            Err(e) => {
                if down {
                    debug!(camera = %cam, "motion: MQTT: {e}");
                } else {
                    down = true;
                    warn!(camera = %cam, "motion: MQTT: {e}; trying again every 5 s");
                }
                let Some(m) = me.upgrade() else { return };
                m.set_connected(&cam, Some(e.to_string()));
                drop(m);
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Topics;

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
        assert!(Choice::parse("frigate").is_err(), "Frigate is no longer a source");
        assert!(Choice::parse("frigate:garage-cam").is_err());
        assert!(Choice::parse("camera:a/b").is_err());
        assert!(Choice::parse("pixels").is_err());
        for s in ["auto", "off", "camera", "camera:x"] {
            assert_eq!(Choice::parse(s).unwrap().spec(), s);
        }
    }

    fn many(topics: &[&str]) -> Topics {
        serde_json::from_value(json!(topics)).unwrap()
    }

    fn one(topic: &str) -> Topics {
        many(&[topic])
    }

    fn topics() -> SensorTopics {
        SensorTopics {
            motion: one("c/motion"),
            person: one("c/person"),
            vehicle: many(&["c/car", "c/bus"]),
            available: many(&["nvr/available", "c/available"]),
            ..Default::default()
        }
    }

    #[test]
    fn on_off_messages() {
        for s in ["ON", "on", "true", "True", "1", "3", " ON\n"] {
            assert_eq!(on_or_off(s), Some(true), "{s:?}");
        }
        for s in ["OFF", "off", "false", "0", "0.0"] {
            assert_eq!(on_or_off(s), Some(false), "{s:?}");
        }
        for s in ["", "unknown", "{\"motion\":true}", "NaN", "inf"] {
            assert_eq!(on_or_off(s), None, "{s:?}");
        }
    }

    #[test]
    fn sensor_topics_say_motion_and_class() {
        let (t, mut s) = (topics(), Sensors::default());
        assert!(!s.reply(&t).unwrap().motion, "nothing said yet");
        assert!(s.message(&t, "c/person", "2"));
        let r = s.reply(&t).unwrap();
        assert!(r.motion, "a person is motion without the motion topic");
        assert_eq!(r.class_mask, 1);
        s.message(&t, "c/person", "0");
        s.message(&t, "c/motion", "ON");
        let r = s.reply(&t).unwrap();
        assert_eq!((r.motion, r.class_mask), (true, 0));
        s.message(&t, "c/motion", "OFF");
        assert!(!s.reply(&t).unwrap().motion);
        // Any of a class's topics is enough.
        s.message(&t, "c/car", "1");
        s.message(&t, "c/bus", "1");
        s.message(&t, "c/car", "0");
        assert_eq!(s.reply(&t).unwrap().class_mask, 2);
        s.message(&t, "c/bus", "0");
        assert!(!s.reply(&t).unwrap().motion);
    }

    #[test]
    fn sensor_that_is_gone_is_not_motion() {
        let (t, mut s) = (topics(), Sensors::default());
        s.message(&t, "c/person", "1");
        s.message(&t, "c/available", "offline");
        s.message(&t, "nvr/available", "online");
        assert_eq!(s.reply(&t), None, "every available topic has to say so");
        s.message(&t, "c/available", "online");
        assert!(!s.reply(&t).unwrap().motion, "the old person does not come back");
        assert!(s.message(&t, "c/motion", "unknown"), "a publisher that lost its camera");
        assert_eq!(s.reply(&t), None);
        assert!(!s.message(&t, "c/motion", "{\"motion\":true}"), "not understood");
        assert_eq!(s.reply(&t), None);
        s.message(&t, "c/motion", "off");
        assert!(s.reply(&t).is_some());
    }

    #[tokio::test]
    async fn sensors_stay_available_when_quiet() {
        let cfg = MotionConfig { mqtt: Some("192.0.2.5".into()), sensors: Some(SensorTopics { person: one("{camera}/person"), ..Default::default() }), ..Default::default() };
        let m = Motion::new(cfg.clone(), &BTreeMap::from([("yard_sub".into(), "camera:yard".into())]));
        let t = cfg.sensors_for("yard").unwrap();
        assert_eq!(m.classes("yard_sub"), [true, false, false], "only what has a topic");
        assert_eq!(Motion::new(MotionConfig::default(), &BTreeMap::new()).classes("yard"), [true; 3]);
        assert_eq!(m.query("yard").unwrap().source, "starting");
        m.set_connected("yard", None);
        // Long past every time limit for boxes.
        let long_ago = Instant::now().checked_sub(STALE * 4).unwrap();
        m.state.lock().unwrap().mqtt.get_mut("yard").unwrap().since = long_ago;
        assert_eq!(m.query("yard"), Some(Reply { source: "sensors", motion: false, class_mask: 0 }));
        assert!(m.on_sensor("yard", &t, "yard/person", b"1"));
        assert!(m.query("yard").unwrap().motion);
        assert!(m.query("yard_sub").unwrap().motion, "another stream of the same camera");
        m.set_connected("yard", Some("refused".into()));
        assert_eq!(m.query("yard"), None);
        m.set_connected("yard", None);
        assert!(!m.query("yard").unwrap().motion, "forgotten with the connection");
    }

    /// `UMFULA_TEST_MQTT=mqtt://user:password@host cargo test sensors_over_mqtt -- --ignored`
    #[tokio::test]
    #[ignore = "needs an MQTT broker in UMFULA_TEST_MQTT"]
    async fn sensors_over_mqtt() {
        use rumqttc::{AsyncClient, MqttOptions, QoS};
        let url = std::env::var("UMFULA_TEST_MQTT").unwrap();
        let broker = crate::config::MqttBroker::parse(&url).unwrap();
        let base = format!("umfula-test-{}", std::process::id());
        let t = |name: &str| format!("{base}/{{camera}}/{name}");
        let sensors = SensorTopics {
            person: one(&t("person")),
            vehicle: many(&[&t("car"), &t("bus")]),
            available: one(&format!("{base}/available")),
            ..Default::default()
        };
        let cfg = MotionConfig { mqtt: Some(url), topic: Some(t("boxes")), sensors: Some(sensors), cameras: BTreeMap::from([("boxes".into(), SensorTopics { person: many(&[]), vehicle: many(&[]), ..Default::default() })]) };
        let m = Motion::new(cfg, &BTreeMap::new());

        let mut opts = MqttOptions::new(format!("{base}-publisher"), broker.host, broker.port);
        if let Some((user, pass)) = broker.login {
            opts.set_credentials(user, pass);
        }
        let (publisher, mut events) = AsyncClient::new(opts, 16);
        tokio::spawn(async move { while events.poll().await.is_ok() {} });
        let say = async |topic: &str, retain: bool, payload: &str| publisher.publish(format!("{base}/{topic}"), QoS::AtLeastOnce, retain, payload).await.unwrap();
        // Until the stream's motion and note are these, 10 s at most.
        let until = async |cam: &str, want: Option<(bool, u16)>, note: &str| {
            for _ in 0..100 {
                let got = m.query(cam).filter(|r| r.source != "starting").map(|r| (r.motion, r.class_mask));
                if got == want && m.status(cam)["note"].as_str().unwrap_or("").contains(note) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            panic!("{cam}: want {want:?} {note:?}, got {:?} {}", m.query(cam), m.status(cam));
        };
        say("available", true, "online").await;
        until("yard", Some((false, 0)), "Nothing yet on").await;
        say("yard/person", false, "2").await;
        until("yard", Some((true, 1)), "").await;
        say("yard/bus", false, "ON").await;
        until("yard", Some((true, 3)), "").await;
        until("porch", Some((false, 0)), "Nothing yet on").await;
        say("available", true, "offline").await;
        until("yard", None, "available says it is offline").await;
        say("available", true, "online").await;
        until("yard", Some((false, 0)), "").await;
        say("yard/car", false, "{}").await;
        until("yard", None, "yard/car says neither").await;
        // On/off on a boxes topic: the page says where it belongs.
        m.query("boxes");
        for _ in 0..50 {
            say("boxes/boxes", false, "ON").await;
            if m.status("boxes")["note"].as_str().unwrap_or("").contains("[motion.sensors]") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(m.status("boxes")["note"].as_str().unwrap().contains("[motion.sensors]"));
        say("available", true, "").await;
        tokio::time::sleep(Duration::from_millis(300)).await;
    }

    #[tokio::test]
    async fn the_page_says_what_is_wrong() {
        let cfg = MotionConfig {
            mqtt: Some("192.0.2.5".into()),
            topic: Some("nvr/{camera}/motion".into()),
            cameras: BTreeMap::from([("yard".into(), topics())]),
            ..Default::default()
        };
        let m = Motion::new(cfg, &BTreeMap::new());
        let note = |cam: &str| m.status(cam)["note"].as_str().unwrap_or("").to_string();
        assert_eq!(note("yard"), "", "nobody asks");
        m.query("yard");
        m.set_connected("yard", Some("refused".into()));
        assert!(note("yard").contains("refused"));
        m.set_connected("yard", None);
        assert!(note("yard").contains("c/motion and 3 more"), "nothing at all, maybe mistyped");
        m.on_sensor("yard", &topics(), "c/person", b"0");
        assert_eq!(note("yard"), "", "it works, whether or not a car ever comes");
        m.on_sensor("yard", &topics(), "c/car", b"{}");
        assert!(note("yard").contains("c/car"));
        m.on_sensor("yard", &topics(), "nvr/available", b"offline");
        assert!(note("yard").contains("nvr/available"));
        // On/off messages where boxes belong.
        m.query("porch");
        m.set_connected("porch", None);
        assert!(!m.on_camera("porch", b"ON"));
        assert!(note("porch").contains("[motion.sensors]"));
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
}
