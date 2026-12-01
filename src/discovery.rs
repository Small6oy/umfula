//! Finds Thingino cameras on the local network.
//!
//! Thingino cameras announce the mDNS service `_thingino._tcp` (the same one
//! the firmware's own "Cameras on LAN" page browses), with the model, firmware
//! version and streamer in the TXT record. mDNS only reaches the local network
//! segment, so in Docker this needs host networking.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{info, warn};

const SERVICE: &str = "_thingino._tcp.local.";
pub const RTSP_PORT: u16 = 554;

#[derive(Debug, Clone)]
pub struct Camera {
    /// The mDNS instance name, normally the camera's hostname.
    pub instance: String,
    pub host: String,
    pub ip: IpAddr,
    /// The port the camera announces: its web interface.
    pub web_port: u16,
    pub txt: BTreeMap<String, String>,
    /// Whether something answers RTSP on port 554. `None` until checked.
    pub rtsp: Option<bool>,
}

pub struct Discovery {
    pub enabled: bool,
    cameras: Mutex<BTreeMap<String, Camera>>,
    error: Mutex<Option<String>>,
}

impl Discovery {
    pub fn start(enabled: bool) -> Arc<Self> {
        let this = Arc::new(Self {
            enabled,
            cameras: Mutex::new(BTreeMap::new()),
            error: Mutex::new(None),
        });
        if enabled {
            tokio::spawn(browse(this.clone()));
            tokio::spawn(recheck(this.clone()));
        }
        this
    }

    pub fn list(&self) -> Vec<Camera> {
        self.cameras.lock().unwrap().values().cloned().collect()
    }

    pub fn get(&self, instance: &str) -> Option<Camera> {
        self.cameras.lock().unwrap().get(instance).cloned()
    }

    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap().clone()
    }
}

async fn browse(this: Arc<Discovery>) {
    let events = ServiceDaemon::new().and_then(|d| d.browse(SERVICE).map(|rx| (d, rx)));
    let (_daemon, events) = match events {
        Ok(v) => v,
        Err(e) => {
            warn!("camera discovery is off: {e}");
            *this.error.lock().unwrap() = Some(e.to_string());
            return;
        }
    };
    info!("looking for Thingino cameras ({SERVICE})");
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
                };
                let is_new = {
                    let mut cams = this.cameras.lock().unwrap();
                    let old = cams.insert(instance.clone(), camera);
                    // Keep the last check result across re-announcements.
                    if let Some(old) = &old
                        && old.ip == ip
                    {
                        cams.get_mut(&instance).expect("just inserted").rtsp = old.rtsp;
                    }
                    old.is_none()
                };
                if is_new {
                    info!(camera = %instance, %ip, "camera found");
                    tokio::spawn(check_one(this.clone(), instance, ip));
                }
            }
            ServiceEvent::ServiceRemoved(_, fullname) => {
                let instance = instance_name(&fullname);
                if this.cameras.lock().unwrap().remove(&instance).is_some() {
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

/// Re-checks every camera's RTSP port once a minute.
async fn recheck(this: Arc<Discovery>) {
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    loop {
        tick.tick().await;
        for cam in this.list() {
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
}
