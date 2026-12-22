//! The source camera's privacy mode and the HomeKit camera's Camera Active,
//! kept the same both ways over MQTT (the client's `privacy_topic`).
//!
//! The topics are those of Thingino's Home Assistant add-on: the camera takes
//! `<base>/set` (`ON` / `OFF`) and publishes `<base>/state`, retained.
//! Privacy on = the camera is off in Home (Camera Active 0), and the other way.
//!
//! The camera is the truth: its retained state wins at start and after a
//! reconnect. A state the HomeKit camera already has changes nothing, so our
//! own command coming back as the camera's new state is a no-op. While a
//! command of ours is on its way, an older state that disagrees is not
//! applied (Home switched twice quickly); if the camera never confirms it,
//! the camera's last state is put back.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedReceiver;
use tracing::{debug, info, warn};

use super::camera::Camera;

/// How long the camera has to confirm a command (a pan camera parks its lens first).
const CONFIRM: Duration = Duration::from_secs(20);

/// `ON` / `OFF` (and the usual other spellings): privacy on or off.
pub(super) fn parse_state(payload: &[u8]) -> Option<bool> {
    let s = std::str::from_utf8(payload).ok()?.trim();
    match s.to_ascii_lowercase().as_str() {
        "on" | "true" | "1" => Some(true),
        "off" | "false" | "0" => Some(false),
        _ => None,
    }
}

pub(super) fn payload(privacy: bool) -> &'static str {
    if privacy { "ON" } else { "OFF" }
}

/// Which way the camera's state and our commands go. Answers are what
/// Camera Active should become (true = on = privacy off); the camera applies
/// them only when they differ from what it has.
#[derive(Default)]
pub(super) struct Link {
    /// The last privacy state the camera published.
    camera: Option<bool>,
    /// Our last command and when it went out, until the camera confirms it.
    pending: Option<(bool, Instant)>,
}

impl Link {
    /// The camera published its privacy state.
    pub fn on_state(&mut self, privacy: bool, now: Instant) -> Option<bool> {
        self.camera = Some(privacy);
        if let Some((sent, at)) = self.pending {
            if sent != privacy && now.duration_since(at) < CONFIRM {
                // Older than our command: wait for the camera to follow it.
                return None;
            }
            self.pending = None;
        }
        Some(!privacy)
    }

    /// Home switched the camera: privacy goes to the camera.
    pub fn on_command(&mut self, privacy: bool, now: Instant) {
        self.pending = Some((privacy, now));
    }

    /// The camera did not confirm in time: what it last said wins again.
    pub fn on_tick(&mut self, now: Instant) -> Option<bool> {
        let (sent, at) = self.pending?;
        if now.duration_since(at) < CONFIRM {
            return None;
        }
        self.pending = None;
        match self.camera {
            Some(c) if c != sent => Some(!c),
            _ => None,
        }
    }

    pub fn waiting(&self) -> Option<bool> {
        self.pending.map(|(p, _)| p)
    }
}

/// Follows `<base>/state` and sends Home's switches to `<base>/set`, for as long as the client runs.
pub(super) async fn follow(cam: Arc<Camera>, broker: String, base: String, mut commands: UnboundedReceiver<bool>) {
    use rumqttc::{AsyncClient, Event, MqttOptions, Packet, QoS};
    let name = cam.client().name.clone();
    let target = match crate::config::MqttBroker::parse(&broker) {
        Ok(t) => t,
        Err(e) => {
            warn!(client = %name, "HomeKit privacy: broker {broker}: {e}");
            return;
        }
    };
    let (state_topic, set_topic) = (format!("{base}/state"), format!("{base}/set"));
    let mut opts = MqttOptions::new(format!("umfula-privacy-{}-{}", cam.client().id, std::process::id()), target.host, target.port);
    if let Some((user, pass)) = target.login {
        opts.set_credentials(user, pass);
    }
    opts.set_keep_alive(Duration::from_secs(15));
    let (client, mut events) = AsyncClient::new(opts, 16);
    let mut link = Link::default();
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut down = false;
    let apply = |active: Option<bool>, why: &str| {
        if let Some(on) = active {
            cam.switch_active(on, None, why);
        }
    };
    loop {
        tokio::select! {
            ev = events.poll() => match ev {
                Ok(Event::Incoming(Packet::ConnAck(_))) => {
                    info!(client = %name, "HomeKit privacy: following {state_topic}");
                    down = false;
                    let _ = client.try_subscribe(&state_topic, QoS::AtLeastOnce);
                }
                Ok(Event::Incoming(Packet::Publish(p))) if p.topic == state_topic => match parse_state(&p.payload) {
                    Some(privacy) => {
                        debug!(client = %name, "HomeKit privacy: camera says {}", payload(privacy));
                        apply(link.on_state(privacy, Instant::now()), if privacy { "by the camera's privacy mode" } else { "as the camera's privacy mode ended" });
                    }
                    None => debug!(client = %name, "HomeKit privacy: {state_topic}: {:?} is not ON or OFF", String::from_utf8_lossy(&p.payload)),
                },
                Ok(_) => {}
                Err(e) => {
                    if !down {
                        warn!(client = %name, "HomeKit privacy: MQTT: {e}");
                        down = true;
                    }
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            },
            Some(privacy) = commands.recv() => {
                info!(client = %name, "HomeKit privacy: {set_topic} {}", payload(privacy));
                link.on_command(privacy, Instant::now());
                if let Err(e) = client.try_publish(&set_topic, QoS::AtLeastOnce, false, payload(privacy)) {
                    warn!(client = %name, "HomeKit privacy: not sent: {e}");
                }
            }
            _ = tick.tick() => {
                let waited = link.waiting();
                if let Some(on) = link.on_tick(Instant::now()) {
                    warn!(client = %name, "HomeKit privacy: the camera did not take privacy {}: back to what it says", waited.map_or("?", payload));
                    apply(Some(on), "as the camera kept its privacy mode");
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payloads() {
        assert_eq!(parse_state(b"ON"), Some(true));
        assert_eq!(parse_state(b"OFF\n"), Some(false));
        assert_eq!(parse_state(b"on"), Some(true));
        assert_eq!(parse_state(b"1"), Some(true));
        assert_eq!(parse_state(b"false"), Some(false));
        assert_eq!(parse_state(b"maybe"), None);
        assert_eq!(parse_state(&[0xff, 0xfe]), None);
        assert_eq!(payload(true), "ON");
        assert_eq!(payload(false), "OFF");
    }

    #[test]
    fn camera_state_maps_to_camera_active() {
        let t = Instant::now();
        let mut l = Link::default();
        // Retained state at start: the camera wins.
        assert_eq!(l.on_state(true, t), Some(false), "privacy on = switched off in Home");
        assert_eq!(l.on_state(false, t), Some(true), "privacy off = on in Home");
    }

    #[test]
    fn our_command_coming_back_changes_nothing() {
        let t = Instant::now();
        let mut l = Link::default();
        l.on_state(false, t);
        // Home switched the camera off: privacy ON goes out; the camera confirms.
        l.on_command(true, t);
        assert_eq!(l.on_state(true, t + Duration::from_secs(2)), Some(false), "the same as Home's: a no-op in the camera");
        assert_eq!(l.waiting(), None);
        assert_eq!(l.on_tick(t + Duration::from_secs(60)), None);
    }

    #[test]
    fn stale_state_while_a_command_is_on_its_way_is_ignored() {
        let t = Instant::now();
        let mut l = Link::default();
        l.on_state(false, t);
        // Off then on again quickly in Home.
        l.on_command(true, t);
        l.on_command(false, t + Duration::from_millis(300));
        // The camera's confirmation of the first command arrives late: not applied.
        assert_eq!(l.on_state(true, t + Duration::from_secs(1)), None);
        assert_eq!(l.on_state(false, t + Duration::from_secs(2)), Some(true));
        assert_eq!(l.on_tick(t + Duration::from_secs(60)), None);
    }

    #[test]
    fn unconfirmed_command_falls_back_to_the_camera() {
        let t = Instant::now();
        let mut l = Link::default();
        l.on_state(false, t);
        l.on_command(true, t);
        assert_eq!(l.on_tick(t + Duration::from_secs(5)), None, "still waiting");
        assert_eq!(l.on_tick(t + CONFIRM), Some(true), "camera kept privacy off: back on in Home");
        assert_eq!(l.on_tick(t + CONFIRM * 2), None, "once");
        // No state ever seen: nothing to go back to.
        let mut l = Link::default();
        l.on_command(true, t);
        assert_eq!(l.on_tick(t + CONFIRM), None);
    }

    #[test]
    fn privacy_from_elsewhere_follows_after_a_confirmed_command() {
        let t = Instant::now();
        let mut l = Link::default();
        l.on_command(false, t);
        assert_eq!(l.on_state(false, t), Some(true));
        // Someone switches privacy on in the camera's web UI.
        assert_eq!(l.on_state(true, t + Duration::from_secs(1)), Some(false));
        // A stale disagreeing state after the confirm window is applied too.
        l.on_command(false, t + Duration::from_secs(2));
        assert_eq!(l.on_state(true, t + Duration::from_secs(2) + CONFIRM), Some(false));
    }
}
