//! HomeKit output: each added HomeKit client is a camera in Apple Home.
//!
//! All of it is in this module, in Rust: pairing, the encrypted accessory
//! protocol, live view over SRTP, the motion sensor and recordings. (Until
//! 0.13 a separate program did this, rhkd, our Thingino camera daemon built
//! on Apple's HomeKit ADK. The pairing store has the same layout, so cameras
//! paired then stay paired.)
//!
//! Resource rule: nothing here runs until a HomeKit client is added. Each
//! added client is one listening socket and its pairing store
//! (`data_dir/clients/<id>/`); removing the client closes it and deletes the
//! store. The mDNS responder starts with the first HomeKit client. Video
//! flows only while Home is watching or recording, and the motion source is
//! asked only while the camera is paired.

mod camera;
mod h265rtp;
mod hds;
mod hksv3;
mod ingest;
mod kv;
mod opack;
mod pairing;
mod privacy;
mod recorder;
mod server;
mod setup;
mod srp;
mod srtp;
mod stream;
mod tlv;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use anyhow::Context;
use base64::Engine;
use mdns_sd::{ServiceDaemon, ServiceInfo};
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::broadcast;
use tracing::{debug, info, warn};

use crate::clients::ClientConfig;
use crate::hub::Hub;
use crate::outputs::snapshot::Snapshots;

/// Goes up when the services or characteristics in `camera.rs` change, so
/// controllers read them again.
const DATABASE_VERSION: u8 = 4;
/// The same for the HKSV3 form (the client's `hksv3` option): switching form raises the configuration number.
const DATABASE_VERSION_HKSV3: u8 = 0x80 | 2;

/// The version of a camera's set of services: bits 4-6 are the class sensors it does not have.
fn database_version(hksv3: bool, classes: [bool; crate::motion::CLASSES.len()]) -> u8 {
    let form = if hksv3 { DATABASE_VERSION_HKSV3 } else { DATABASE_VERSION };
    classes.iter().enumerate().fold(form, |v, (i, has)| if *has { v } else { v | 0x10 << i })
}
/// Where the store remembers which database version it last served.
const KEY_DATABASE: u8 = 0x04;

/// On the first start with this set of services (also: the first after the earlier connector) the configuration
/// number goes up, so controllers read them again. A camera nobody has paired yet keeps its number.
fn note_database(store: &kv::Store, version: u8) -> anyhow::Result<()> {
    if store.get(kv::APP, KEY_DATABASE).as_deref() == Some(&[version]) {
        return Ok(());
    }
    if store.get(kv::CONFIG, 0x20).is_some() || store.is_paired() {
        store.set_config_number(store.config_number() % 65535 + 1)?;
    }
    store.set(kv::APP, KEY_DATABASE, &[version])
}

#[derive(Default, Clone)]
struct Status {
    running: bool,
    port: Option<u16>,
    last_error: Option<String>,
}

struct Running {
    tasks: Vec<tokio::task::JoinHandle<()>>,
    status: Arc<Mutex<Status>>,
    dir: PathBuf,
    /// The mDNS name to withdraw when the client stops.
    advertised: Arc<Mutex<Option<String>>>,
}

pub struct HomeKit {
    hub: Arc<Hub>,
    data_dir: Option<PathBuf>,
    running: Mutex<HashMap<String, Running>>,
    mdns: OnceLock<Option<ServiceDaemon>>,
    motion: Arc<crate::motion::Motion>,
    snapshots: Option<Arc<Snapshots>>,
}

impl HomeKit {
    pub fn new(hub: Arc<Hub>, data_dir: Option<PathBuf>, motion: Arc<crate::motion::Motion>, snapshots: Option<Arc<Snapshots>>) -> Arc<Self> {
        Arc::new(Self { hub, data_dir, running: Mutex::new(HashMap::new()), mdns: OnceLock::new(), motion, snapshots })
    }

    /// HomeKit clients need a place for their pairing.
    pub fn available(&self) -> bool {
        self.data_dir.is_some()
    }

    fn mdns(&self) -> Option<&ServiceDaemon> {
        self.mdns
            .get_or_init(|| match crate::mdns::daemon("HomeKit") {
                Ok(d) => Some(d),
                Err(e) => {
                    warn!("HomeKit: cannot start the mDNS responder: {e}");
                    None
                }
            })
            .as_ref()
    }

    fn client_dir(&self, id: &str) -> Option<PathBuf> {
        Some(self.data_dir.as_ref()?.join("clients").join(id))
    }

    /// Creates the pairing store and setup code if the client has none yet.
    pub fn provision(&self, id: &str) -> anyhow::Result<()> {
        let dir = self.client_dir(id).context("no data_dir")?;
        setup::provision(&dir, &kv::Store::new(&dir.join("store")))
    }

    /// Starts the client's camera: from now on it can be found and paired.
    pub fn start(self: &Arc<Self>, c: &ClientConfig) {
        let Some(dir) = self.client_dir(&c.id) else {
            warn!(client = %c.name, "HomeKit needs data_dir");
            return;
        };
        // A restart (the client was edited): the old one goes first, so its mDNS record is
        // withdrawn before the new one is announced under the same name.
        if let Some(old) = self.running.lock().unwrap().remove(&c.id) {
            self.halt(old);
        }
        let status = Arc::new(Mutex::new(Status::default()));
        let advertised = Arc::new(Mutex::new(None));
        let tasks = match self.start_tasks(c, &dir, &status, &advertised) {
            Ok(tasks) => tasks,
            Err(e) => {
                warn!(client = %c.name, "HomeKit: {e:#}");
                status.lock().unwrap().last_error = Some(format!("{e:#}"));
                Vec::new()
            }
        };
        self.running.lock().unwrap().insert(c.id.clone(), Running { tasks, status, dir, advertised });
    }

    fn start_tasks(
        self: &Arc<Self>,
        c: &ClientConfig,
        dir: &std::path::Path,
        status: &Arc<Mutex<Status>>,
        advertised: &Arc<Mutex<Option<String>>>,
    ) -> anyhow::Result<Vec<tokio::task::JoinHandle<()>>> {
        let store = kv::Store::new(&dir.join("store"));
        setup::provision(dir, &store)?;
        let identity = pairing::Identity::load(&store)?;
        let classes = self.motion.classes(&c.stream);
        let version = database_version(c.hksv3, classes);
        note_database(&store, version)?;
        // Both IPv4 and IPv6: Apple devices often come over IPv6.
        let std_listener = std::net::TcpListener::bind("[::]:0").or_else(|_| std::net::TcpListener::bind("0.0.0.0:0")).context("opening a port")?;
        std_listener.set_nonblocking(true)?;
        let port = std_listener.local_addr()?.port();
        let listener = TcpListener::from_std(std_listener)?;

        let (events, _) = broadcast::channel(64);
        let cam = camera::Camera::new(self.hub.clone(), c.clone(), store.clone(), events.clone(), self.snapshots.clone(), classes);
        let advertise = {
            let (this, c, store, device_id, advertised) = (Arc::downgrade(self), c.clone(), store.clone(), identity.device_id.clone(), advertised.clone());
            let cam = Arc::downgrade(&cam);
            move || {
                if let Some(cam) = cam.upgrade() {
                    cam.set_paired(store.is_paired());
                }
                if let Some(this) = this.upgrade() {
                    this.advertise(&c, &store, &device_id, port, &advertised);
                }
            }
        };
        advertise();
        let server = server::Server::new(store, identity, cam.clone(), events, Box::new(advertise));
        {
            let mut st = status.lock().unwrap();
            st.running = true;
            st.port = Some(port);
        }
        info!(client = %c.name, port, "HomeKit camera started");
        // Recording was left on: start keeping the prebuffer.
        if cam.recording().active {
            cam.poke_recorder();
        }
        let mut tasks = vec![tokio::spawn(server.serve(listener)), tokio::spawn(camera::follow_motion(cam.clone(), self.motion.clone()))];
        if let Some(base) = &c.privacy_topic {
            match self.motion.broker() {
                Some(broker) => {
                    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
                    cam.link_privacy(tx);
                    tasks.push(tokio::spawn(privacy::follow(cam.clone(), broker.to_string(), base.clone(), rx)));
                }
                None => {
                    let e = format!("privacy topic {base}: needs an MQTT broker ([motion] mqtt in the config file)");
                    warn!(client = %c.name, "HomeKit {e}");
                    status.lock().unwrap().last_error = Some(e);
                }
            }
        }
        if c.hksv3 {
            // HKSV3 tiers state each stream's size and bitrate: learn the ones never seen yet, once.
            let (hub, label) = (self.hub.clone(), format!("HomeKit: {} (checking)", c.name));
            let names: Vec<String> = std::iter::once(c.stream.clone()).chain(c.sub.clone()).collect();
            tasks.push(tokio::spawn(async move {
                for name in names {
                    if hub.get(&name).and_then(|s| s.info_now()).is_none()
                        && let Some(mut sub) = hub.subscribe(&name, std::net::SocketAddr::from(([0, 0, 0, 0], 0)), &label)
                    {
                        let _ = sub.wait_info(Duration::from_secs(12)).await;
                    }
                }
            }));
        }
        Ok(tasks)
    }

    /// Puts the camera's record on the network, or updates it (paired or not).
    fn advertise(&self, c: &ClientConfig, store: &kv::Store, device_id: &str, port: u16, advertised: &Mutex<Option<String>>) {
        let Some(daemon) = self.mdns() else { return };
        let mut props: HashMap<String, String> = HashMap::new();
        props.insert("c#".into(), store.config_number().to_string());
        props.insert("ff".into(), "0".into());
        props.insert("id".into(), device_id.to_string());
        props.insert("md".into(), "umfula HomeKit camera".into());
        props.insert("pv".into(), "1.1".into());
        props.insert("s#".into(), "1".into());
        props.insert("sf".into(), if store.is_paired() { "0" } else { "1" }.into());
        props.insert("ci".into(), setup::CATEGORY.to_string());
        if let Some(setup_id) = store.setup_id() {
            props.insert("sh".into(), base64::engine::general_purpose::STANDARD.encode(setup::setup_hash(&setup_id, device_id)));
        }
        let host = format!("umfula-hk-{}.local.", c.id);
        match ServiceInfo::new("_hap._tcp.local.", &c.name, &host, "", port, props) {
            Ok(info) => {
                let info = info.enable_addr_auto();
                let full = info.get_fullname().to_string();
                match daemon.register(info) {
                    Ok(()) => {
                        debug!(client = %c.name, "mDNS {full} port {port}");
                        *advertised.lock().unwrap() = Some(full);
                    }
                    Err(e) => warn!(client = %c.name, "mDNS register failed: {e}"),
                }
            }
            Err(e) => warn!(client = %c.name, "mDNS record: {e}"),
        }
    }

    fn halt(&self, r: Running) {
        for t in &r.tasks {
            t.abort();
        }
        if let (Some(full), Some(d)) = (r.advertised.lock().unwrap().take(), self.mdns()) {
            let _ = d.unregister(&full);
        }
    }

    /// Stops the client's camera. With `forget`, also deletes its pairing store.
    pub fn stop(&self, id: &str, forget: bool) {
        let Some(r) = self.running.lock().unwrap().remove(id) else { return };
        let dir = r.dir.clone();
        self.halt(r);
        if forget {
            tokio::spawn(async move {
                // Let its tasks end first.
                tokio::time::sleep(Duration::from_secs(1)).await;
                if let Err(e) = tokio::fs::remove_dir_all(&dir).await {
                    warn!("could not delete {}: {e}", dir.display());
                }
            });
        }
    }

    /// The pairing QR code (the setup payload, `X-HM://...`) as SVG.
    pub fn qr_svg(&self, id: &str) -> Option<String> {
        let dir = self.running.lock().unwrap().get(id)?.dir.clone();
        qr_svg_for(&setup::read(&dir)?.payload)
    }

    /// What the page shows for a HomeKit client.
    pub fn status(&self, id: &str) -> Value {
        let running = self.running.lock().unwrap();
        let Some(r) = running.get(id) else { return json!({ "running": false }) };
        let st = r.status.lock().unwrap().clone();
        let setup = setup::read(&r.dir);
        json!({
            "running": st.running,
            "port": st.port,
            "restarts": 0,
            "last_error": st.last_error,
            "paired": kv::Store::new(&r.dir.join("store")).is_paired(),
            "setup_code": setup.as_ref().map(|s| s.code.clone()),
            "setup_payload": setup.as_ref().map(|s| s.payload.clone()),
        })
    }
}

/// A setup payload (HomeKit `X-HM://...`, Matter `MT:...`) as a black-on-white QR code.
pub fn qr_svg_for(payload: &str) -> Option<String> {
    let code = qrcode::QrCode::with_error_correction_level(payload, qrcode::EcLevel::Q).ok()?;
    Some(
        code.render::<qrcode::render::svg::Color>()
            .min_dimensions(200, 200)
            .quiet_zone(true)
            .dark_color(qrcode::render::svg::Color("#000000"))
            .light_color(qrcode::render::svg::Color("#ffffff"))
            .build(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_set_of_services_has_its_own_version() {
        let mut seen = std::collections::HashSet::new();
        for n in 0..16u8 {
            assert!(seen.insert(database_version(n & 8 != 0, [n & 1 != 0, n & 2 != 0, n & 4 != 0])));
        }
        // With every class it is what it always was: paired cameras do not change.
        assert_eq!(database_version(false, [true; 3]), DATABASE_VERSION);
        assert_eq!(database_version(true, [true; 3]), DATABASE_VERSION_HKSV3);
    }

    /// A camera paired on its first version has no stored number yet: it must still go up.
    #[test]
    fn a_new_database_raises_the_number_of_a_paired_camera() {
        let dir = std::env::temp_dir().join(format!("umfula-database-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = kv::Store::new(&dir);
        note_database(&store, 1).unwrap();
        note_database(&store, 2).unwrap();
        assert_eq!(store.config_number(), 1, "not paired yet");
        store.save_pairing(&kv::Pairing { id: b"controller".to_vec(), key: [1; 32], admin: true }).unwrap();
        note_database(&store, 2).unwrap();
        assert_eq!(store.config_number(), 1, "nothing changed");
        note_database(&store, 3).unwrap();
        assert_eq!(store.config_number(), 2);
        note_database(&store, 4).unwrap();
        assert_eq!(store.config_number(), 3);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Everything that reads bytes a controller sent must cope with nonsense:
    /// cut-off, random and hostile input may be refused but never panics.
    #[test]
    fn parsers_survive_random_input() {
        let mut state = 0x2545_F491_4F6C_DD1Du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        // Real messages to mangle, so the input gets past the first byte.
        let seeds: Vec<Vec<u8>> = vec![
            opack::Value::dict(vec![("protocol", opack::Value::Str("dataSend".into())), ("id", opack::Value::Int(70000)), ("d", opack::Value::Data(vec![1; 40]))]).encode(),
            vec![0xEF, 0x41, b'a', 0xDF, 0x09, 0xA0, 0x03, 0x03],
            {
                let mut w = tlv::Writer::new();
                w.u8(6, 1).put(3, &[9; 300]).put(1, b"id").sep(0xFF).u16(4, 7);
                w.done()
            },
            b"PUT /characteristics HTTP/1.1\r\nContent-Length: 5\r\n\r\n{\"a\"}".to_vec(),
        ];
        for round in 0..20_000 {
            let mut buf = seeds[round % seeds.len()].clone();
            match next() % 4 {
                0 => buf.truncate(next() as usize % (buf.len() + 1)),
                1 => {
                    for _ in 0..1 + next() % 4 {
                        let i = next() as usize % buf.len();
                        buf[i] = next() as u8;
                    }
                }
                2 => buf = (0..next() % 64).map(|_| next() as u8).collect(),
                _ => {
                    let i = next() as usize % buf.len();
                    buf.insert(i, next() as u8);
                }
            }
            let _ = tlv::parse(&buf);
            let _ = opack::decode(&buf);
            let _ = recorder::selected_lengths(&buf);
            let _ = server::take_request(&mut buf.clone());
            let _ = hds::split(&buf);
            if let Some(items) = tlv::parse(&buf) {
                let _ = tlv::get_uint(&items, 3);
            }
        }
    }
}
