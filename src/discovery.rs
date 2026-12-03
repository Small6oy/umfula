//! Finds cameras on the local network.
//!
//! Two ways, merged by IP address:
//! - mDNS `_thingino._tcp`: Thingino cameras (the same service the firmware's
//!   own "Cameras on LAN" page browses), with the model, firmware version and
//!   streamer in the TXT record.
//! - ONVIF WS-Discovery: most other IP cameras, and Thingino too. See
//!   [`crate::onvif`].
//!
//! Both only reach the local network segment, so in Docker this needs host
//! networking.

use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use tracing::{debug, info, warn};

use crate::onvif;

const SERVICE: &str = "_thingino._tcp.local.";
pub const RTSP_PORT: u16 = 554;

/// Seconds after start at which ONVIF probes go out, then every `PROBE_EVERY`.
const PROBE_START: [u64; 3] = [0, 3, 15];
const PROBE_EVERY: Duration = Duration::from_secs(60);
/// An ONVIF device that has not answered for this long is dropped.
const ONVIF_FORGET: Duration = Duration::from_secs(300);
/// Discovery only serves the status page and API, so it runs only while they
/// are in use: it stops this long after the last request that looked at the
/// cameras, and starts again with the next one.
const WATCH_IDLE: Duration = Duration::from_secs(60);
/// After discovery starts again, a camera that mDNS has not announced again
/// within this long is taken as gone.
const RESUME_GRACE: Duration = Duration::from_secs(30);

#[derive(Debug, Clone)]
pub struct Camera {
    /// The mDNS instance name (normally the camera's hostname), or for a
    /// camera found by ONVIF only, a name made from its ONVIF name or address.
    pub instance: String,
    pub host: String,
    pub ip: IpAddr,
    /// The port of the camera's web interface.
    pub web_port: u16,
    pub txt: BTreeMap<String, String>,
    /// Whether something answers RTSP on port 554. `None` until checked.
    pub rtsp: Option<bool>,
    /// Found through mDNS (a Thingino camera).
    pub mdns: bool,
    /// Found through ONVIF WS-Discovery.
    pub onvif: Option<OnvifSeen>,
}

#[derive(Debug, Clone)]
pub struct OnvifSeen {
    pub endpoint: String,
    /// Device service address, always pointing at `Camera::ip`.
    pub xaddr: String,
    pub name: String,
    pub hardware: String,
    pub last_seen: Instant,
}

pub struct Discovery {
    pub enabled: bool,
    pub onvif_enabled: bool,
    cameras: Mutex<BTreeMap<String, Camera>>,
    error: Mutex<Option<String>>,
    onvif_error: Mutex<Option<String>>,
    /// When the status page or API last looked at the cameras.
    last_use: Mutex<Option<Instant>>,
    wake: Notify,
    running: AtomicBool,
    /// Cameras mDNS announced since discovery last started.
    fresh: Mutex<HashSet<String>>,
}

impl Discovery {
    pub fn start(enabled: bool, onvif_enabled: bool) -> Arc<Self> {
        let this = Arc::new(Self {
            enabled,
            onvif_enabled: enabled && onvif_enabled,
            cameras: Mutex::new(BTreeMap::new()),
            error: Mutex::new(None),
            onvif_error: Mutex::new(None),
            last_use: Mutex::new(None),
            wake: Notify::new(),
            running: AtomicBool::new(false),
            fresh: Mutex::new(HashSet::new()),
        });
        if enabled {
            tokio::spawn(supervise(this.clone()));
        }
        this
    }

    /// The cameras found, for the status page and API. Asking keeps
    /// discovery running; while it is stopped this is the last known list.
    pub fn list(&self) -> Vec<Camera> {
        self.touch();
        self.snapshot()
    }

    pub fn get(&self, instance: &str) -> Option<Camera> {
        self.touch();
        self.cameras.lock().unwrap().get(instance).cloned()
    }

    /// True while discovery is looking for cameras.
    pub fn running(&self) -> bool {
        self.running.load(Ordering::Relaxed)
    }

    fn snapshot(&self) -> Vec<Camera> {
        self.cameras.lock().unwrap().values().cloned().collect()
    }

    fn touch(&self) {
        *self.last_use.lock().unwrap() = Some(Instant::now());
        if !self.running() {
            self.wake.notify_one();
        }
    }

    fn in_use(&self) -> bool {
        self.last_use.lock().unwrap().is_some_and(|t| t.elapsed() < WATCH_IDLE)
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }

    pub fn onvif_error(&self) -> Option<String> {
        self.onvif_error.lock().unwrap().clone()
    }

    /// Records an mDNS answer. Returns true for a camera not seen before.
    fn mdns_found(&self, mut camera: Camera) -> bool {
        let mut cams = self.cameras.lock().unwrap();
        // A camera ONVIF found first moves under its mDNS name.
        let onvif_key = cams
            .iter()
            .find(|(k, c)| **k != camera.instance && !c.mdns && c.ip == camera.ip)
            .map(|(k, _)| k.clone());
        let mut seen_before = false;
        if let Some(k) = onvif_key
            && let Some(old) = cams.remove(&k)
        {
            camera.onvif = old.onvif;
            camera.rtsp = old.rtsp;
            seen_before = true;
        }
        if let Some(old) = cams.get(&camera.instance) {
            camera.onvif = camera.onvif.take().or_else(|| old.onvif.clone());
            // Keep the last check result across re-announcements.
            if old.ip == camera.ip {
                camera.rtsp = camera.rtsp.or(old.rtsp);
            }
            seen_before = seen_before || old.mdns;
        }
        self.fresh.lock().unwrap().insert(camera.instance.clone());
        cams.insert(camera.instance.clone(), camera);
        !seen_before
    }

    /// Records an mDNS removal. A camera ONVIF still sees stays.
    fn mdns_gone(&self, instance: &str) -> bool {
        let mut cams = self.cameras.lock().unwrap();
        match cams.get_mut(instance) {
            Some(c) if c.onvif.is_some() => {
                c.mdns = false;
                false
            }
            Some(_) => cams.remove(instance).is_some(),
            None => false,
        }
    }

    /// Records an ONVIF answer from `ip`. Returns the instance name when the
    /// camera is new.
    fn onvif_found(&self, ip: IpAddr, m: &onvif::ProbeMatch) -> Option<String> {
        // Use the address the answer came from; a device cannot point umfula
        // (and the login it is given) at another host.
        let xaddr = m
            .xaddrs
            .iter()
            .filter_map(|a| url::Url::parse(a).ok())
            .find(|u| u.scheme() == "http")
            .map(|mut u| {
                let _ = u.set_ip_host(ip);
                u.to_string()
            })
            .unwrap_or_else(|| format!("http://{ip}/onvif/device_service"));
        let seen = OnvifSeen {
            endpoint: m.endpoint.clone(),
            xaddr,
            name: m.name.clone(),
            hardware: m.hardware.clone(),
            last_seen: Instant::now(),
        };
        let mut cams = self.cameras.lock().unwrap();
        if let Some(c) = cams.values_mut().find(|c| c.ip == ip) {
            c.onvif = Some(seen);
            return None;
        }
        let mut instance = onvif_instance(&m.name, ip);
        if cams.contains_key(&instance) {
            instance = onvif_instance("", ip);
        }
        let web_port = url::Url::parse(&seen.xaddr).ok().and_then(|u| u.port()).unwrap_or(80);
        cams.insert(
            instance.clone(),
            Camera {
                instance: instance.clone(),
                host: ip.to_string(),
                ip,
                web_port,
                txt: BTreeMap::new(),
                rtsp: None,
                mdns: false,
                onvif: Some(seen),
            },
        );
        Some(instance)
    }

    /// Forgets ONVIF devices that stopped answering.
    fn onvif_expire(&self) {
        let mut cams = self.cameras.lock().unwrap();
        let old = |c: &Camera| c.onvif.as_ref().is_some_and(|o| o.last_seen.elapsed() > ONVIF_FORGET);
        cams.retain(|k, c| {
            if old(c) && !c.mdns {
                info!(camera = %k, "ONVIF camera gone");
                return false;
            }
            true
        });
        for c in cams.values_mut() {
            if old(c) {
                c.onvif = None;
            }
        }
    }
}

/// A name for a camera ONVIF found and mDNS did not: its ONVIF name made safe
/// to use as a stream name, or one made from its address.
fn onvif_instance(name: &str, ip: IpAddr) -> String {
    let clean: String = name
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if !clean.is_empty() && clean.len() <= 48 {
        clean
    } else {
        format!("onvif-{}", ip.to_string().replace([':', '.'], "-"))
    }
}

/// Runs the discovery tasks while the status page or API is in use, and
/// stops them (and the mDNS thread) when nobody has asked for a while.
async fn supervise(this: Arc<Discovery>) {
    loop {
        loop {
            let woken = this.wake.notified();
            if this.in_use() {
                break;
            }
            woken.await;
        }
        info!("camera discovery started: the status page is in use");
        this.fresh.lock().unwrap().clear();
        this.running.store(true, Ordering::Relaxed);
        let mut tasks = tokio::task::JoinSet::new();
        tasks.spawn(browse(this.clone()));
        tasks.spawn(recheck(this.clone()));
        tasks.spawn(forget_unannounced(this.clone()));
        if this.onvif_enabled {
            tasks.spawn(onvif_probe(this.clone()));
        }
        while this.in_use() {
            tokio::time::sleep(Duration::from_secs(5)).await;
        }
        // Dropping the tasks ends them; `StopDaemon` ends the mDNS thread.
        drop(tasks);
        this.running.store(false, Ordering::Relaxed);
        info!("camera discovery stopped: nobody is using the status page");
    }
}

/// Ends the mDNS daemon's thread when the browse task ends.
struct StopDaemon(ServiceDaemon);

impl Drop for StopDaemon {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}

/// The list survives a stop, so the page has cameras at once when it is
/// opened again. This drops the ones that went away in the meantime.
async fn forget_unannounced(this: Arc<Discovery>) {
    tokio::time::sleep(RESUME_GRACE).await;
    let stale: Vec<String> = {
        let fresh = this.fresh.lock().unwrap();
        this.snapshot().into_iter().filter(|c| c.mdns && !fresh.contains(&c.instance)).map(|c| c.instance).collect()
    };
    for instance in stale {
        if this.mdns_gone(&instance) {
            info!(camera = %instance, "camera gone");
        }
    }
}

async fn browse(this: Arc<Discovery>) {
    let events = crate::mdns::daemon("discovery").and_then(|d| d.browse(SERVICE).map(|rx| (StopDaemon(d), rx)));
    let (_daemon, events) = match events {
        Ok(v) => v,
        Err(e) => {
            warn!("camera discovery is off: {e}");
            *this.error.lock().unwrap() = Some(e.to_string());
            return;
        }
    };
    debug!("looking for Thingino cameras ({SERVICE})");
    while let Ok(event) = events.recv_async().await {
        match event {
            ServiceEvent::ServiceResolved(svc) => {
                let instance = instance_name(&svc.fullname);
                // Cameras are reached over IPv4; skip link-local-only replies.
                let mut ips: Vec<IpAddr> = svc.addresses.iter().map(|a| a.to_ip_addr()).collect();
                ips.sort();
                let Some(ip) = ips.iter().find(|a| a.is_ipv4()).copied() else {
                    continue;
                };
                let txt = svc
                    .txt_properties
                    .iter()
                    .map(|p| (p.key().to_string(), p.val_str().to_string()))
                    .collect();
                let camera = Camera {
                    instance: instance.clone(),
                    host: svc.host.trim_end_matches('.').to_string(),
                    ip,
                    web_port: svc.port,
                    txt,
                    rtsp: None,
                    mdns: true,
                    onvif: None,
                };
                if this.mdns_found(camera) {
                    info!(camera = %instance, %ip, "camera found");
                    tokio::spawn(check_one(this.clone(), instance, ip));
                }
            }
            ServiceEvent::ServiceRemoved(_, fullname) => {
                let instance = instance_name(&fullname);
                if this.mdns_gone(&instance) {
                    info!(camera = %instance, "camera gone");
                }
            }
            _ => {}
        }
    }
}

fn instance_name(fullname: &str) -> String {
    fullname
        .strip_suffix(SERVICE)
        .unwrap_or(fullname)
        .trim_end_matches('.')
        .to_string()
}

/// Sends ONVIF probes now and then and records the answers.
///
/// Each round goes to the multicast group twice and straight to every ONVIF
/// device already known: over Wi-Fi a multicast probe or its answer is often
/// lost, and a camera that is known should not drop off for that.
async fn onvif_probe(this: Arc<Discovery>) {
    let sock = match tokio::net::UdpSocket::bind("0.0.0.0:0").await {
        Ok(s) => s,
        Err(e) => {
            warn!("ONVIF discovery is off: {e}");
            *this.onvif_error.lock().unwrap() = Some(e.to_string());
            return;
        }
    };
    let group: SocketAddr = onvif::MULTICAST.parse().expect("valid address");
    debug!("looking for ONVIF cameras (WS-Discovery)");
    let started = tokio::time::Instant::now();
    let mut round = 0usize;
    let mut buf = vec![0u8; 65536];
    loop {
        let next = match PROBE_START.get(round) {
            Some(s) => started + Duration::from_secs(*s),
            None => started + Duration::from_secs(PROBE_START[PROBE_START.len() - 1]) + PROBE_EVERY * (round - PROBE_START.len() + 1) as u32,
        };
        tokio::select! {
            _ = tokio::time::sleep_until(next) => {
                round += 1;
                // Not in the first rounds: after a stop every device looks old.
                if round > PROBE_START.len() {
                    this.onvif_expire();
                }
                let known: Vec<IpAddr> = this.snapshot().iter().filter(|c| c.onvif.is_some()).map(|c| c.ip).collect();
                let mut targets = vec![group, group];
                targets.extend(known.into_iter().map(|ip| SocketAddr::new(ip, group.port())));
                let mut failed = None;
                for t in targets {
                    // Each probe has its own message id, as the standard asks.
                    if let Err(e) = sock.send_to(onvif::probe_message().as_bytes(), t).await {
                        failed = Some(format!("{t}: {e}"));
                    }
                }
                if let Some(e) = &failed {
                    debug!("ONVIF probe not sent to {e}");
                }
                *this.onvif_error.lock().unwrap() = failed.filter(|e| e.starts_with(&group.to_string()));
            }
            got = sock.recv_from(&mut buf) => {
                let Ok((n, from)) = got else { continue };
                let text = String::from_utf8_lossy(&buf[..n]);
                // umfula's own ONVIF output (and other umfula instances) are not cameras.
                for m in onvif::parse_probe_matches(&text).iter().filter(|m| m.hardware != "umfula") {
                    if let Some(instance) = this.onvif_found(from.ip(), m) {
                        info!(camera = %instance, ip = %from.ip(), "ONVIF camera found");
                        tokio::spawn(check_one(this.clone(), instance, from.ip()));
                    }
                }
            }
        }
    }
}

/// Re-checks every camera's RTSP port once a minute.
async fn recheck(this: Arc<Discovery>) {
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    loop {
        tick.tick().await;
        for cam in this.snapshot() {
            check_one(this.clone(), cam.instance, cam.ip).await;
        }
    }
}

async fn check_one(this: Arc<Discovery>, instance: String, ip: IpAddr) {
    let ok = answers_rtsp(ip, RTSP_PORT).await;
    if let Some(cam) = this.cameras.lock().unwrap().get_mut(&instance)
        && cam.ip == ip
    {
        cam.rtsp = Some(ok);
    }
}

/// True when the host answers an RTSP OPTIONS request (any status).
async fn answers_rtsp(ip: IpAddr, port: u16) -> bool {
    let attempt = async {
        let mut s = tokio::net::TcpStream::connect((ip, port)).await.ok()?;
        let req = format!("OPTIONS rtsp://{ip}:{port}/ RTSP/1.0\r\nCSeq: 1\r\nUser-Agent: umfula\r\n\r\n");
        s.write_all(req.as_bytes()).await.ok()?;
        let mut buf = [0u8; 8];
        s.read_exact(&mut buf).await.ok()?;
        Some(buf.starts_with(b"RTSP/1."))
    };
    matches!(
        tokio::time::timeout(Duration::from_secs(3), attempt).await,
        Ok(Some(true))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_names() {
        assert_eq!(instance_name("ing-wyze-cam4-450f._thingino._tcp.local."), "ing-wyze-cam4-450f");
        assert_eq!(instance_name("odd"), "odd");
    }

    #[test]
    fn onvif_instance_names() {
        let ip: IpAddr = "192.0.2.7".parse().unwrap();
        assert_eq!(onvif_instance("Front Door (2)", ip), "Front-Door-2");
        assert_eq!(onvif_instance("", ip), "onvif-192-0-2-7");
        assert_eq!(onvif_instance("  ", ip), "onvif-192-0-2-7");
    }

    fn mdns_cam(instance: &str, ip: &str) -> Camera {
        Camera {
            instance: instance.into(),
            host: format!("{instance}.local"),
            ip: ip.parse().unwrap(),
            web_port: 80,
            txt: BTreeMap::new(),
            rtsp: None,
            mdns: true,
            onvif: None,
        }
    }

    fn probe(xaddr: &str) -> onvif::ProbeMatch {
        onvif::ProbeMatch {
            endpoint: "urn:uuid:1".into(),
            xaddrs: vec![xaddr.into()],
            name: String::new(),
            hardware: String::new(),
        }
    }

    #[test]
    fn mdns_and_onvif_merge_by_address() {
        let d = Discovery::start(false, false);
        let ip: IpAddr = "192.0.2.10".parse().unwrap();
        // ONVIF first: a new camera named after its address. The device
        // address always points at where the answer came from.
        assert_eq!(d.onvif_found(ip, &probe("http://10.9.9.9:8080/onvif/device_service")).as_deref(), Some("onvif-192-0-2-10"));
        assert_eq!(d.get("onvif-192-0-2-10").unwrap().onvif.unwrap().xaddr, "http://192.0.2.10:8080/onvif/device_service");
        // mDNS then names it; nothing new, and the ONVIF part is kept.
        assert!(!d.mdns_found(mdns_cam("cam-a", "192.0.2.10")));
        assert_eq!(d.list().len(), 1);
        assert!(d.get("cam-a").unwrap().onvif.is_some());
        // Seen again by ONVIF: same camera.
        assert_eq!(d.onvif_found(ip, &probe("http://192.0.2.10/onvif/device_service")), None);
        // mDNS loses it, ONVIF still has it.
        assert!(!d.mdns_gone("cam-a"));
        assert!(!d.get("cam-a").unwrap().mdns);
        // mDNS only: found, then gone.
        assert!(d.mdns_found(mdns_cam("cam-b", "192.0.2.11")));
        assert!(!d.mdns_found(mdns_cam("cam-b", "192.0.2.11")));
        assert!(d.mdns_gone("cam-b"));
        assert_eq!(d.list().len(), 1);
    }
}
